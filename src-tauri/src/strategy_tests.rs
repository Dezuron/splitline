#[cfg(test)]
mod tests {
    use crate::config::GameFilter;
    use crate::config::YoutubeWsMode;
    use crate::strategy;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    const GENERAL_BAT: &str = r#"@echo off
chcp 65001 > nul
cd /d "%~dp0"
set "BIN=%~dp0bin\"
set "LISTS=%~dp0lists\"
cd /d %BIN%
start "zapret: %~n0" /min "%BIN%winws.exe" --wf-tcp=80,443,%GameFilterTCP% --wf-udp=443,%GameFilterUDP% ^
--filter-udp=443 --hostlist="%LISTS%list-general.txt" --hostlist="%LISTS%list-general-user.txt" ^
--filter-tcp=80,443 --hostlist="%LISTS%list-general.txt" --dpi-desync=multisplit --dpi-desync-split-seqovl=568 --dpi-desync-split-pos=1 --dpi-desync-split-seqovl-pattern="%BIN%tls_clienthello_4pda_to.bin"
"#;

    const ZAPRET_2_BAT: &str = r#"@echo off
chcp 65001 > nul
cd /d "%~dp0"
set "BIN=%~dp0bin\"
set "LISTS=%~dp0lists\"
set "LUA=%~dp0lua\"
start "zapret: %~n0" /min "%BIN%winws2.exe" --wf-tcp-out=80,443,%GameFilterTCP% --wf-udp-out=443,%GameFilterUDP% %YoutubeWSOptions% ^

--lua-init=@"%LUA%blobs.lua" ^
--lua-init=@"%LUA%zapret-lib.lua" ^
--template=i ^
--ipset-exclude="%LISTS%ipset-exclude.txt" --new ^
--template=h --hostlist-exclude="%LISTS%list-exclude.txt" --import=i --new ^
%YoutubeWSProfile% ^
--name="Domain TLS" --filter-tcp=80,443 --hostlist="%LISTS%list-general.txt" --lua-desync=multisplit:pos=1
"#;

    const SERVICE_BAT: &str = r#"@echo off
set "LOCAL_VERSION=1.10.1"
echo menu
"#;

    fn fixture_runtime() -> std::path::PathBuf {
        let uniq = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("zapret-ui-strategy-test-{uniq}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("bin")).unwrap();
        fs::create_dir_all(dir.join("lists")).unwrap();
        fs::write(dir.join("general.bat"), GENERAL_BAT).unwrap();
        fs::write(dir.join("service.bat"), SERVICE_BAT).unwrap();
        dir
    }

    #[test]
    fn parse_general_bat() {
        let runtime = fixture_runtime();
        let args = strategy::parse_strategy_args(
            &runtime.join("general.bat"),
            &runtime,
            GameFilter::Disabled,
            YoutubeWsMode::Disabled,
        )
        .expect("parse");
        assert!(args.len() > 5, "expected many args, got {}", args.len());
        // first arg should be --wf-tcp with the game filter port 12 appended
        assert!(args[0].starts_with("--wf-tcp="), "got {}", args[0]);
        assert!(args[0].ends_with(",12"), "got {}", args[0]);
        // there should be exactly one --hostlist pointing into runtime lists
        let hl = args
            .iter()
            .find(|a| a.starts_with("--hostlist="))
            .expect("hostlist");
        assert!(hl.contains("list-general.txt"), "got {}", hl);
        assert!(
            hl.contains(&runtime.to_string_lossy().to_string()),
            "got {}",
            hl
        );
        // no stray quotes
        for a in &args {
            assert!(!a.contains('"'), "quote left in arg: {a}");
        }
        // winws should not appear in args
        assert!(!args.iter().any(|a| a.contains("winws")));
        let _ = fs::remove_dir_all(&runtime);
    }

    #[test]
    fn parse_substitutes_game_filter_all() {
        let runtime = fixture_runtime();
        let args = strategy::parse_strategy_args(
            &runtime.join("general.bat"),
            &runtime,
            GameFilter::All,
            YoutubeWsMode::Disabled,
        )
        .expect("parse");
        assert!(args[0].ends_with("1024-65535"), "got {}", args[0]);
        assert!(args[1].ends_with("1024-65535"), "got {}", args[1]);
        let _ = fs::remove_dir_all(&runtime);
    }

    fn fixture_runtime_v2() -> std::path::PathBuf {
        let uniq = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("zapret-ui-strategy-v2-{uniq}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("bin")).unwrap();
        fs::create_dir_all(dir.join("lists")).unwrap();
        fs::create_dir_all(dir.join("lua")).unwrap();
        fs::write(dir.join("bin").join("winws2.exe"), b"exe").unwrap();
        fs::write(dir.join("lua").join("blobs.lua"), b"local blobs = {}\n").unwrap();
        fs::write(dir.join("general.bat"), ZAPRET_2_BAT).unwrap();
        fs::write(dir.join("service.bat"), SERVICE_BAT).unwrap();
        dir
    }

    #[test]
    fn parse_zapret_2_bat_expands_lua_and_ws_variables() {
        let runtime = fixture_runtime_v2();
        let args = strategy::parse_strategy_args(
            &runtime.join("general.bat"),
            &runtime,
            GameFilter::Disabled,
            YoutubeWsMode::Disorder,
        )
        .expect("parse");

        assert!(args[0].starts_with("--wf-tcp-out="), "got {}", args[0]);
        assert!(args[0].ends_with(",12"), "got {}", args[0]);

        let lua_init = args
            .iter()
            .find(|a| a.starts_with("--lua-init=@") && a.contains("blobs.lua"))
            .expect("lua init");
        assert!(lua_init.contains("blobs.lua"), "got {lua_init}");
        assert!(
            lua_init.contains(&runtime.to_string_lossy().to_string()),
            "lua path must point into the runtime: {lua_init}"
        );
        assert!(
            args.iter().any(|a| a == "--name=GooglevideoWS"),
            "YouTube WS profile missing: {args:?}"
        );
        assert!(args
            .iter()
            .any(|a| a.contains("--lua-desync=multidisorder:pos=1,midsld-1")));
        assert!(
            !args.iter().any(|a| a.contains('%')),
            "placeholder left: {args:?}"
        );
        assert!(
            !args.iter().any(|a| a.contains('"')),
            "quote left in arg: {args:?}"
        );
        // A blank line after `start ... ^` must not cut the command: every profile
        // and every Lua initialiser has to survive.
        assert!(
            args.iter().filter(|a| a.starts_with("--filter-")).count() >= 2,
            "profiles lost: {args:?}"
        );
        assert!(
            args.iter()
                .filter(|a| a.starts_with("--lua-init=@"))
                .count()
                >= 3,
            "lua init lost: {args:?}"
        );
        assert!(args.len() > 20, "command truncated: {args:?}");

        // Disabled keeps the strategy free of the WS profile entirely.
        let plain = strategy::parse_strategy_args(
            &runtime.join("general.bat"),
            &runtime,
            GameFilter::Disabled,
            YoutubeWsMode::Disabled,
        )
        .expect("parse");
        assert!(
            !plain
                .iter()
                .any(|a| a.starts_with("--name=GooglevideoWS") || a.contains("wssize")),
            "disabled WS must not inject its profile: {plain:?}"
        );
        let _ = fs::remove_dir_all(&runtime);
    }

    /// End-to-end check against a real 2.0.0 runtime: parses every `.bat` and asks
    /// the engine to verify the arguments.
    /// Manual run (needs the unpacked release):
    /// `$env:ZAPRET_RUNTIME_2="...\zapret-discord-youtube-2.0.0"; cargo test real_2_0 -- --ignored`
    #[test]
    #[ignore]
    fn real_2_0_strategies_pass_the_engine_dry_run() {
        let Ok(dir) = std::env::var("ZAPRET_RUNTIME_2") else {
            eprintln!("ZAPRET_RUNTIME_2 is not set");
            return;
        };
        let runtime = std::path::PathBuf::from(dir);
        let engine = crate::runtime::engine_binary(&runtime).expect("2.0.0 engine");
        // The app creates these before every start; a fresh archive does not have
        // them and the engine refuses a missing ipset/hostlist file.
        let lists = runtime.join("lists");
        for name in [
            "list-general-user.txt",
            "list-exclude-user.txt",
            "ipset-exclude-user.txt",
        ] {
            let path = lists.join(name);
            if !path.exists() {
                fs::write(path, "").unwrap();
            }
        }
        let strategies =
            strategy::discover_strategies(&runtime, GameFilter::Disabled, YoutubeWsMode::Disorder);
        assert!(strategies.len() >= 10, "expected a full strategy list");

        for found in &strategies {
            let args = &found.args;
            assert!(
                !args.iter().any(|a| a.starts_with("--dpi-desync")),
                "{}: legacy option leaked",
                found.name
            );
            // Without those, the args look plausible to `--dry-run` but the service
            // runs without a single profile (a blank line used to cut the command).
            assert!(
                args.iter().any(|a| a.starts_with("--filter-")),
                "{}: no profile parsed: {args:?}",
                found.name
            );
            assert!(
                args.iter()
                    .filter(|a| a.starts_with("--lua-init=@"))
                    .count()
                    >= 3,
                "{}: lua initialisers lost: {args:?}",
                found.name
            );
            crate::engine::Engine::verify_args(&engine.to_string_lossy(), args)
                .unwrap_or_else(|err| panic!("{}: {err}\n{args:?}", found.name));
        }
    }

    #[test]
    fn a_commented_engine_name_does_not_shift_the_arguments() {
        let runtime = fixture_runtime_v2();
        let bat = ZAPRET_2_BAT.replace(
            "@echo off",
            "@echo off\r\n:: winws2.exe runs the bypass\r\n:: do not run winws.exe here",
        );
        fs::write(runtime.join("commented.bat"), bat).unwrap();

        let args = strategy::parse_strategy_args(
            &runtime.join("commented.bat"),
            &runtime,
            GameFilter::Disabled,
            YoutubeWsMode::Disabled,
        )
        .expect("parse");
        assert_eq!(args[0], "--wf-tcp-out=80,443,12", "got {:?}", args[0]);
        assert!(
            !args.iter().any(|a| a.contains("start")),
            "the launch command leaked into the arguments: {args:?}"
        );
        let _ = fs::remove_dir_all(&runtime);
    }

    #[test]
    fn discover_skips_service_and_sorts() {
        let runtime = fixture_runtime();
        fs::write(
            runtime.join("general (ALT).bat"),
            GENERAL_BAT
                .replace("%GameFilterTCP%", "12")
                .replace("%GameFilterUDP%", "12"),
        )
        .unwrap();
        fs::write(
            runtime.join("general (ALT2).bat"),
            GENERAL_BAT
                .replace("%GameFilterTCP%", "12")
                .replace("%GameFilterUDP%", "12"),
        )
        .unwrap();

        let list =
            strategy::discover_strategies(&runtime, GameFilter::Disabled, YoutubeWsMode::Disabled);
        // service.bat must be skipped
        assert!(
            !list.iter().any(|s| s.name == "service"),
            "service.bat must not be listed"
        );
        assert!(list.iter().any(|s| s.name == "general"));
        // natural sort: general (ALT) before general (ALT2)
        assert_eq!(list[0].name, "general");
        assert_eq!(list[1].name, "general (ALT)");
        assert_eq!(list[2].name, "general (ALT2)");
        let _ = fs::remove_dir_all(&runtime);
    }
}
