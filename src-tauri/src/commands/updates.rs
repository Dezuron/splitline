use super::*;
use crate::AppResult;

/// Shipped with every release since 1.x; used to restore the bypass when the
/// strategy saved before the update disappeared from the new runtime.
const DEFAULT_STRATEGY: &str = "general";

#[tauri::command]
pub fn set_check_app_updates(state: State<'_, AppState>, enabled: bool) -> AppResult<()> {
    let mut cfg = lock_config(&state);
    cfg.check_app_updates = enabled;
    Ok(config::save_config(&cfg).map_err(|e| e.to_string())?)
}

#[tauri::command]
pub async fn check_app_update() -> AppResult<Option<updater::UpdateInfo>> {
    Ok(tauri::async_runtime::spawn_blocking(updater::check)
        .await
        .map_err(|e| e.to_string())??)
}

#[tauri::command]
pub async fn apply_app_update(app: tauri::AppHandle, state: State<'_, AppState>) -> AppResult<()> {
    ensure_idle(&state)?;
    let flag = state.update_running.clone();
    if flag.swap(true, Ordering::SeqCst) {
        return Err("Обновление уже выполняется.".into());
    }
    let _guard = OperationGuard(flag);

    let app_handle = app.clone();
    tauri::async_runtime::spawn_blocking(move || updater::apply_latest(&app_handle))
        .await
        .map_err(|e| e.to_string())??;

    // The updater spawned the new exe with --wait-for-pid; it will start after
    // this process exits. Give the command response a moment to leave the IPC.
    std::thread::sleep(Duration::from_millis(300));
    app.exit(0);
    Ok(())
}

#[tauri::command]
pub fn open_external(url: String) -> AppResult<()> {
    if !url.starts_with("https://") {
        return Err("Разрешены только https-ссылки.".into());
    }
    Ok(crate::sys::open_path(std::path::Path::new(&url))?)
}

#[tauri::command]
pub async fn check_update() -> AppResult<UpdateInfo> {
    let release = tauri::async_runtime::spawn_blocking(runtime::fetch_latest_release)
        .await
        .map_err(|e| e.to_string())??;
    let installed = runtime::installed_version(&config::runtime_dir());

    let asset = runtime::find_zip_asset(&release)
        .map(|a| a.size)
        .unwrap_or(0);

    let update_available = runtime::is_update_available(installed.as_deref(), &release.tag_name);

    Ok(UpdateInfo {
        installed,
        latest: release.tag_name.clone(),
        update_available,
        changelog: release.body,
        download_size: asset,
    })
}

#[tauri::command]
pub async fn apply_update(
    state: State<'_, AppState>,
    app: tauri::AppHandle,
) -> AppResult<Option<String>> {
    ensure_idle(&state)?;
    let flag = state.update_running.clone();
    if flag.swap(true, Ordering::SeqCst) {
        return Err("Обновление уже выполняется.".into());
    }
    let _guard = OperationGuard(flag);
    let was_running = current_running(&state);
    let old_strategy = {
        let cfg = lock_config(&state);
        cfg.last_strategy.clone()
    };

    let app_handle = app.clone();
    let old_strategy_clone = old_strategy.clone();
    let joined = tauri::async_runtime::spawn_blocking(move || {
        apply_update_blocking(&app_handle, was_running, &old_strategy_clone)
    })
    .await
    .map_err(|e| e.to_string())?;

    match joined {
        Ok(outcome) => {
            // If it was running and not restarted inside, restart it now.
            if was_running && !outcome.restarted && !old_strategy.is_empty() {
                start_inner(&state, Some(&old_strategy))?;
            }
            Ok(outcome.notice)
        }
        Err(err) => {
            // The update stops the bypass before swapping files. Restore it only
            // if the update actually stopped it (a network failure happens while
            // the old service is still running and must not restart it).
            if was_running && !old_strategy.is_empty() && !current_running(&state) {
                let restore = start_inner(&state, Some(&old_strategy));
                return Err(with_restore_error(err, &old_strategy, restore).into());
            }
            Err(err.into())
        }
    }
}

/// What the blocking part of an update did, so the UI can tell the user when the
/// saved strategy had to be replaced.
struct UpdateOutcome {
    /// The bypass was already restarted inside the blocking call.
    restarted: bool,
    /// User-facing note about a strategy that the new release no longer has.
    notice: Option<String>,
}

/// Restarts the bypass after an update. A release can rename or drop strategy
/// files; leaving the machine without a bypass is worse than switching to the
/// default one — but the user has to be told, otherwise the choice would look
/// ignored.
fn restart_after_update(
    previous: &str,
    mut start: impl FnMut(&str) -> Result<(), String>,
) -> Result<(bool, Option<String>), String> {
    match start(previous) {
        Ok(()) => Ok((true, None)),
        Err(err) => {
            if previous == DEFAULT_STRATEGY {
                return Err(err);
            }
            match start(DEFAULT_STRATEGY) {
                Ok(()) => Ok((
                    true,
                    Some(format!(
                        "Не удалось включить «{previous}» после обновления — включена \
                         «{DEFAULT_STRATEGY}»."
                    )),
                )),
                Err(fallback) => Err(format!(
                    "{err} (не удалось включить «{DEFAULT_STRATEGY}»: {fallback})"
                )),
            }
        }
    }
}

/// Picks `general` when the strategy saved before the update no longer exists in
/// the new runtime. Generated strategies live in `generated.json` and survive the
/// swap, so they count as present.
fn ensure_saved_strategy(runtime_dir: &std::path::Path, cfg: &mut AppConfig) -> Option<String> {
    let saved = cfg.last_strategy.trim().to_string();
    if saved.is_empty() {
        return None;
    }
    let strategies =
        strategy::discover_strategies(runtime_dir, cfg.game_filter, cfg.youtube_ws_mode());
    let still_there = strategies
        .iter()
        .any(|found| found.name == saved || found.file_name == saved)
        || generator::find_generated(&saved).is_some();
    if still_there {
        return None;
    }
    if !strategies
        .iter()
        .any(|found| found.name == DEFAULT_STRATEGY)
    {
        return None;
    }
    cfg.last_strategy = DEFAULT_STRATEGY.to_string();
    Some(format!(
        "Стратегии «{saved}» больше нет в новой версии — выбрана «{DEFAULT_STRATEGY}»."
    ))
}

fn apply_update_blocking(
    app: &tauri::AppHandle,
    was_running: bool,
    old_strategy: &str,
) -> Result<UpdateOutcome, String> {
    let release = runtime::fetch_latest_release()?;
    let Some(asset) = runtime::find_zip_asset(&release) else {
        return Err("В последнем релизе нет zip-архива с runtime.".into());
    };

    let base = runtime::runtime_tmp_dir();
    runtime::default_cleanup_old_tmp(&base);
    let tmp = runtime::next_tmp_dir(&base);
    let url = asset.browser_download_url.clone();
    let digest = asset.digest.clone();

    let _ = app.emit_to("main", "update-progress", "Скачивание релиза…");

    let zip_path = runtime::download_to_temp(app, &url, &tmp)?;

    if let Some(digest) = digest.as_deref() {
        if let Err(err) = runtime::verify_digest(&zip_path, digest) {
            let _ = std::fs::remove_file(&zip_path);
            return Err(err);
        }
    }

    let _ = app.emit_to("main", "update-progress", "Распаковка…");
    runtime::extract_zip(&zip_path, &tmp)?;
    std::fs::remove_file(&zip_path).map_err(|e| e.to_string())?;

    if !runtime::is_runtime_valid(&tmp) {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err("Скачанный архив не содержит корректный runtime.".into());
    }

    let runtime_dir = config::runtime_dir();

    // Preserve user lists
    let user_lists = preserve_user_lists(&runtime_dir);

    // Stop the bypass (service + winws + driver) before replacing files
    engine::Engine::remove()?;
    std::thread::sleep(std::time::Duration::from_millis(500));

    let _ = app.emit_to("main", "update-progress", "Замена runtime…");

    // Swap: old -> .bak, new -> runtime
    let bak = runtime_dir.with_file_name("runtime.bak");
    if bak.exists() {
        let _ = std::fs::remove_dir_all(&bak);
    }
    if runtime_dir.exists() {
        std::fs::rename(&runtime_dir, &bak).map_err(|e| e.to_string())?;
    }
    std::fs::rename(&tmp, &runtime_dir).map_err(|e| {
        // rollback
        if !runtime_dir.exists() && bak.exists() {
            let _ = std::fs::rename(&bak, &runtime_dir);
        }
        e.to_string()
    })?;

    // Restore user lists, and ensure the templates exist (winws exits if a
    // referenced list is missing).
    restore_user_lists(&runtime_dir, user_lists);
    ensure_user_lists(&runtime_dir);

    // Preserve custom strategy .bat files (user-created, e.g. DYF.bat) across
    // the update: copy any *.bat from the backup that is missing in the new
    // runtime. Official strategies are replaced by the new release instead.
    preserve_custom_strategies(&bak, &runtime_dir);

    // Cleanup backup
    let _ = std::fs::remove_dir_all(&bak);

    // Update installed version
    let mut cfg = config::load_config();
    if let Some(v) = runtime::installed_version(&runtime_dir) {
        cfg.runtime_version = v;
    }
    // When the bypass is off it is not restarted, so the saved strategy still has
    // to be checked here: the next "Enable" would otherwise fail with "strategy
    // not found" after a release that renamed it.
    let mut notice = None;
    if !(was_running && !old_strategy.is_empty()) {
        notice = ensure_saved_strategy(&runtime_dir, &mut cfg);
    }
    config::save_config(&cfg).map_err(|e| e.to_string())?;

    // Mirror the app's YouTube WS choice into the new runtime, whose own menu
    // reads `utils\youtube_ws.enabled` (the fresh archive has no such file).
    if runtime::is_lua_engine(&runtime_dir) {
        if let Err(err) = crate::youtube_ws::write_mode(&runtime_dir, cfg.youtube_ws_mode()) {
            eprintln!("youtube-ws: {err}");
        }
    }

    // Sync in-memory state with the new config
    {
        let state = app.state::<AppState>();
        let mut mem = lock_config(&state);
        *mem = cfg.clone();
    }

    let _ = app.emit_to("main", "update-progress", "Готово");

    // Restart strategy if it was running
    if was_running && !old_strategy.is_empty() {
        let state = app.state::<AppState>();
        let (restarted, notice) =
            restart_after_update(old_strategy, |name| start_inner(&state, Some(name)))?;
        return Ok(UpdateOutcome { restarted, notice });
    }
    Ok(UpdateOutcome {
        restarted: false,
        notice,
    })
}

#[tauri::command]
pub fn open_runtime_folder() -> AppResult<()> {
    let dir = config::runtime_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(crate::sys::open_path(&dir)?)
}

/// Application and bypass-runtime updates.
pub fn updates_commands() -> CommandSet {
    command_set![
        set_check_app_updates,
        check_app_update,
        apply_app_update,
        open_external,
        check_update,
        apply_update,
        open_runtime_folder,
    ]
}

// ---------- strategy checks ----------

#[cfg(test)]
mod tests {
    use super::{ensure_saved_strategy, restart_after_update, DEFAULT_STRATEGY};
    use crate::config::AppConfig;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let uniq = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("zapret-ui-update-{name}-{uniq}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("bin")).unwrap();
        dir
    }

    fn general_bat() -> &'static str {
        "@echo off\nstart \"zapret\" /min \"%BIN%winws.exe\" --filter-tcp=443\n"
    }

    #[test]
    fn a_missing_saved_strategy_is_replaced_when_the_bypass_is_off() {
        let dir = temp_dir("saved-missing");
        fs::write(dir.join("general.bat"), general_bat()).unwrap();
        let mut cfg = AppConfig {
            last_strategy: "custom".into(),
            ..AppConfig::default()
        };

        let notice = ensure_saved_strategy(&dir, &mut cfg).expect("notice");
        assert_eq!(cfg.last_strategy, DEFAULT_STRATEGY);
        assert!(notice.contains("custom"), "{notice}");
        assert!(notice.contains(DEFAULT_STRATEGY), "{notice}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_existing_saved_strategy_is_left_alone() {
        let dir = temp_dir("saved-present");
        fs::write(dir.join("general.bat"), general_bat()).unwrap();
        let mut cfg = AppConfig {
            last_strategy: "general".into(),
            ..AppConfig::default()
        };

        assert!(ensure_saved_strategy(&dir, &mut cfg).is_none());
        assert_eq!(cfg.last_strategy, "general");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_working_strategy_is_restarted_silently() {
        let (restarted, notice) = restart_after_update("general (ALT2)", |_| Ok(())).unwrap();
        assert!(restarted);
        assert!(notice.is_none(), "nothing to tell the user");
    }

    #[test]
    fn a_missing_strategy_falls_back_to_general_with_a_notice() {
        let mut tried = Vec::new();
        let (restarted, notice) = restart_after_update("general (ALT1)", |name| {
            tried.push(name.to_string());
            if name == DEFAULT_STRATEGY {
                Ok(())
            } else {
                Err("стратегия не найдена".into())
            }
        })
        .unwrap();

        assert!(restarted);
        assert_eq!(
            tried,
            vec!["general (ALT1)".to_string(), DEFAULT_STRATEGY.to_string()]
        );
        let notice = notice.expect("the user must be told about the switch");
        assert!(notice.contains("general (ALT1)"), "{notice}");
        assert!(notice.contains(DEFAULT_STRATEGY), "{notice}");
    }

    #[test]
    fn a_missing_default_strategy_is_an_error() {
        let err = restart_after_update(DEFAULT_STRATEGY, |_| Err("нет такой".into())).unwrap_err();
        assert!(err.contains("нет такой"), "{err}");

        let err = restart_after_update("custom", |_| Err("нет такой".into())).unwrap_err();
        assert!(err.contains("нет такой"), "{err}");
        assert!(err.contains(DEFAULT_STRATEGY), "{err}");
    }
}
