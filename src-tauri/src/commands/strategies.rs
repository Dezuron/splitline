use super::*;

#[tauri::command]
pub fn set_strategy(state: State<'_, AppState>, name: String) -> AppResult<()> {
    ensure_idle(&state)?;
    let previous = lock_config(&state).last_strategy.clone();
    let was_running = current_running(&state);
    let game_filter = lock_config(&state).game_filter;
    let youtube_ws = lock_config(&state).youtube_ws_mode();
    // Resolve before persisting: a typo must not survive as `last_strategy`.
    let (resolved, _args, _) = resolve_strategy(&name, game_filter, youtube_ws)?;
    {
        let mut cfg = lock_config(&state);
        cfg.last_strategy = resolved.clone();
        config::save_config(&cfg).map_err(|e| e.to_string())?;
    }
    // If running, restart with the new strategy. A failure must not leave the
    // machine without a bypass: restore the config and the previous service.
    if was_running {
        if let Err(err) = start_inner(&state, Some(&resolved)) {
            {
                let mut cfg = lock_config(&state);
                cfg.last_strategy = previous.clone();
                let _ = config::save_config(&cfg);
            }
            let restore = if previous.is_empty() {
                Ok(())
            } else {
                start_inner(&state, Some(&previous))
            };
            return Err(with_restore_error(err, &previous, restore).into());
        }
    }
    Ok(())
}

/// Resolves a strategy name to its winws arguments. Experimental strategies live
/// in `generated.json`, official ones in the runtime `.bat` files. The bool says
/// whether the strategy is experimental (and therefore needs validation).
fn resolve_strategy(
    name: &str,
    game_filter: GameFilter,
    youtube_ws: YoutubeWsMode,
) -> Result<(String, Vec<String>, bool), String> {
    let dir = config::runtime_dir();
    if let Some(found) = strategy::discover_strategies(&dir, game_filter, youtube_ws)
        .into_iter()
        .find(|s| s.name == name || s.file_name == name)
    {
        return Ok((found.name, found.args, false));
    }
    if let Some(generated) = generator::find_generated(name) {
        return Ok((generated.name, generated.args, true));
    }
    Err(format!(
        "Стратегия \"{name}\" не найдена. Сначала обновите runtime."
    ))
}

/// Final arguments for the service. The Lua engine only validates its command
/// line at startup, so the exact list is dry-run first; when only the injected
/// Flashscore profiles are rejected, the parsed strategy is used instead of
/// leaving the user without a bypass.
fn checked_args(
    injected: &[String],
    base: &[String],
    injected_active: bool,
    name: &str,
    mut verify: impl FnMut(&[String]) -> Result<(), String>,
) -> Result<Vec<String>, String> {
    match verify(injected) {
        Ok(()) => Ok(injected.to_vec()),
        Err(err) if injected_active => {
            eprintln!("flashscore: движок отклонил профили ({err}), остаётся базовая стратегия");
            verify(base).map_err(|base_err| {
                format!("Движок обхода отклонил стратегию «{name}»: {base_err}")
            })?;
            Ok(base.to_vec())
        }
        Err(err) => Err(format!("Движок обхода отклонил стратегию «{name}»: {err}")),
    }
}

pub(crate) fn start_inner(state: &AppState, name: Option<&str>) -> Result<(), String> {
    let cfg = lock_config(state);
    let strategy_name = name
        .map(|s| s.to_string())
        .unwrap_or_else(|| cfg.last_strategy.clone());
    let game_filter = game_filter_of(&cfg);
    let youtube_ws = cfg.youtube_ws_mode();
    let flashscore_bypass = cfg.flashscore_bypass;
    drop(cfg);

    let dir = config::runtime_dir();
    let (resolved_name, strategy_args, is_generated) =
        resolve_strategy(&strategy_name, game_filter, youtube_ws)?;

    // 2.0.0 ships `winws2.exe`; 1.x keeps `winws.exe` as the rollback path.
    let Some(engine_path) = runtime::engine_binary(&dir) else {
        return Err(
            "Движок обхода не найден в папке flowseal-zapret. Сначала обновите runtime.".into(),
        );
    };
    let engine_exe = engine_path.to_string_lossy().to_string();

    // Keep the runtime's own menu in sync with the app's choice (best effort:
    // the app parses strategies from its config, so a failure is not fatal).
    if runtime::is_lua_engine(&dir) {
        if let Err(err) = crate::youtube_ws::write_mode(&dir, youtube_ws) {
            eprintln!("youtube-ws: {err}");
        }
    }

    // Make sure the user-list files exist (the engine exits if a referenced list is missing).
    ensure_user_lists(&dir);

    // generated.json is user-writable; re-validate it at apply time instead of
    // trusting what was written when the candidate was created.
    if is_generated {
        generator::validate_args(&strategy_args).map_err(|e| {
            format!("Экспериментальная стратегия «{resolved_name}» повреждена: {e}")
        })?;
    }

    let args = if flashscore_bypass {
        strategy::with_flashscore_section(&strategy_args, &dir)
    } else {
        strategy_args.clone()
    };

    // The Lua engine only reports bad arguments at startup, and a rejected
    // profile means a service that dies immediately. `--dry-run` catches that
    // before the service exists; a rejected Flashscore injection must not take
    // the whole bypass down, so the parsed strategy is the fallback.
    let args = if runtime::is_lua_engine(&dir) {
        checked_args(
            &args,
            &strategy_args,
            flashscore_bypass,
            &resolved_name,
            |candidate| engine::Engine::verify_args(&engine_exe, candidate),
        )?
    } else {
        args
    };

    // Install and start the engine as the "zapret" Windows service (like service.bat).
    engine::Engine::install(&engine_exe, &args, &resolved_name)?;

    {
        let mut cfg = lock_config(state);
        cfg.last_strategy = resolved_name;
        cfg.session_zapret = true;
        let _ = config::save_config(&cfg);
    }
    Ok(())
}

#[tauri::command]
pub fn start(state: State<'_, AppState>) -> AppResult<()> {
    ensure_idle(&state)?;
    Ok(start_inner(&state, None)?)
}

#[tauri::command]
pub fn stop(state: State<'_, AppState>) -> AppResult<()> {
    ensure_idle(&state)?;
    // Stop the service and clean up the WinDivert driver (like service.bat "Remove Services").
    engine::Engine::remove()?;
    {
        let mut cfg = lock_config(&state);
        cfg.session_zapret = false;
        let _ = config::save_config(&cfg);
    }
    Ok(())
}

/// Choosing and starting the bypass strategy.
pub fn strategies_commands() -> CommandSet {
    command_set![set_strategy, start, stop]
}

#[cfg(test)]
mod tests {
    use super::checked_args;

    #[test]
    fn rejected_flashscore_falls_back_to_the_parsed_strategy() {
        let injected = vec!["--filter-tcp=80,443".to_string(), "--bad".to_string()];
        let base = vec!["--filter-tcp=80,443".to_string()];
        let args = checked_args(&injected, &base, true, "general", |candidate| {
            if candidate == base.as_slice() {
                Ok(())
            } else {
                Err("unknown option --bad".into())
            }
        })
        .unwrap();
        assert_eq!(args, base);
    }

    #[test]
    fn a_rejected_strategy_is_reported_with_its_name() {
        let base = vec!["--bad".to_string()];
        let err = checked_args(&base, &base, false, "general", |_| {
            Err("unknown option --bad".into())
        })
        .unwrap_err();
        assert!(err.contains("general"), "{err}");
        assert!(err.contains("unknown option --bad"), "{err}");
    }

    #[test]
    fn valid_arguments_are_installed_unchanged() {
        let args = vec!["--filter-tcp=443".to_string()];
        assert_eq!(
            checked_args(&args, &args, true, "general", |_| Ok(())).unwrap(),
            args
        );
    }
}
