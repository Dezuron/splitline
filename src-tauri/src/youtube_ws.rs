//! YouTube-over-WebSocket profiles introduced by flowseal-zapret 2.0.0.
//!
//! Google serves googlevideo.com over WebSocket for part of the traffic, and the
//! DPI drops those flows by their window sizes. A plain TLS/QUIC desync does not
//! help there, so upstream ships a dedicated profile for `googlevideo.com` that
//! adjusts the TCP window (`lua/wssize-compensate.lua`, `lua/wssize-retry.lua`).
//!
//! `general.bat` in 2.0.0 does not spell the profile out: it references
//! `%YoutubeWSOptions%` and `%YoutubeWSProfile%`, which `service.bat` builds from
//! `utils\youtube_ws.enabled` (menu item "YouTube WS"). The app parses `.bat`
//! directly, so it builds the same values from the mode stored in its config and
//! mirrors that mode back into the runtime file for the upstream menu.
//!
//! Mode names and arguments are copied from `service.bat` (`:youtube_ws_status`)
//! of release 2.0.0; keep them in sync when the runtime changes them.

use crate::config::YoutubeWsMode;
use std::fs;
use std::path::Path;

const SETTINGS_FILE: &str = "youtube_ws.enabled";

/// Global options required by both YouTube WS Lua scripts.
const WS_OPTIONS: &str = "--wf-tcp-empty=1 --ipcache-hostname=1";

/// Everything before the mode-specific desync actions.
const WS_PROFILE_HEAD: &str = "--name=GooglevideoWS --filter-tcp=443 \
--hostlist-domains=googlevideo.com --payload=all --in-range=-s1 \
--lua-desync=wssize_first_retry --lua-desync=wssize_compensate --in-range=x \
--lua-desync=wssize:wsize=1:scale=1 --payload=tls_client_hello";

pub struct YoutubeArgs {
    /// Value for `%YoutubeWSOptions%` (global options, empty when disabled).
    pub options: String,
    /// Value for `%YoutubeWSProfile%` (a whole profile, empty when disabled).
    pub profile: String,
}

/// Mode saved by the runtime's own menu. A missing file means the runtime never
/// wrote one, and `service.bat` then defaults to `ws-disorder`; an unreadable or
/// unknown value means "disabled" there.
pub fn read_mode(runtime_dir: &Path) -> YoutubeWsMode {
    let Ok(text) = fs::read_to_string(runtime_dir.join("utils").join(SETTINGS_FILE)) else {
        return YoutubeWsMode::Disorder;
    };
    for line in text.lines() {
        let line = line.trim().trim_start_matches('\u{feff}');
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        // `findstr /i` matches the key and the value case-insensitively.
        if !key.trim().eq_ignore_ascii_case("mode") {
            continue;
        }
        let value = value.trim().to_ascii_lowercase();
        // Same shape as `findstr /r /x /c:"mode=[a-z][a-z0-9-]*"`.
        let valid = value
            .chars()
            .next()
            .map(|c| c.is_ascii_lowercase())
            .unwrap_or(false)
            && value
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        if !valid {
            continue;
        }
        return YoutubeWsMode::parse(&value).unwrap_or(YoutubeWsMode::Disabled);
    }
    // A file without a usable `mode=` line ends as `disabled` in service.bat too.
    YoutubeWsMode::Disabled
}

/// Writes the mode in the format `service.bat` reads, so its menu shows the same
/// state as the app. Failure is not fatal: the app parses strategies from its own
/// config and does not depend on this file.
pub fn write_mode(runtime_dir: &Path, mode: YoutubeWsMode) -> Result<(), String> {
    let dir = runtime_dir.join("utils");
    fs::create_dir_all(&dir)
        .map_err(|e| format!("Не удалось создать папку настроек runtime: {e}"))?;
    fs::write(
        dir.join(SETTINGS_FILE),
        format!("mode={}\r\n", mode.as_str()),
    )
    .map_err(|e| format!("Не удалось сохранить настройку YouTube WS: {e}"))
}

pub fn args(runtime_dir: &Path, mode: YoutubeWsMode) -> YoutubeArgs {
    let (actions, extra) = match mode {
        YoutubeWsMode::Disabled => return disabled(),
        YoutubeWsMode::Fake => (
            "--lua-desync=fake:blob=gz:tcp_seq=-10000:tcp_ack=-66000:ip_id=zero:repeats=5 \
--lua-desync=multidisorder:pos=1,midsld:ip_id=zero",
            Some("--blob=gz:0x00000000"),
        ),
        YoutubeWsMode::Disorder => ("--lua-desync=multidisorder:pos=1,midsld-1:ip_id=zero", None),
        YoutubeWsMode::Disorder2 => (
            "--lua-desync=multidisorder:pos=1,sld+2,midsld+2,endhost-3:ip_id=zero",
            None,
        ),
    };

    // `service.bat` writes `..\lua\...` because both launch paths change the
    // working directory to bin\. The app passes absolute paths instead.
    let lua = runtime_dir.join("lua");
    let mut options = format!(
        "{WS_OPTIONS} --lua-init=@{} --lua-init=@{}",
        lua.join("wssize-compensate.lua").to_string_lossy(),
        lua.join("wssize-retry.lua").to_string_lossy()
    );
    if let Some(extra) = extra {
        options.push(' ');
        options.push_str(extra);
    }

    YoutubeArgs {
        options,
        profile: format!("{WS_PROFILE_HEAD} {actions} --new"),
    }
}

fn disabled() -> YoutubeArgs {
    YoutubeArgs {
        options: String::new(),
        profile: String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_runtime(name: &str) -> PathBuf {
        let uniq = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("zapret-ui-ws-{name}-{uniq}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("utils")).unwrap();
        dir
    }

    fn write_mode_text(dir: &Path, text: &str) {
        fs::write(dir.join("utils").join(SETTINGS_FILE), text).unwrap();
    }

    #[test]
    fn missing_settings_default_to_ws_disorder() {
        let dir = temp_runtime("default");
        assert_eq!(read_mode(&dir), YoutubeWsMode::Disorder);
        let args = args(&dir, YoutubeWsMode::Disorder);
        assert!(args.profile.contains("--filter-tcp=443"));
        assert!(args.profile.contains("multidisorder:pos=1,midsld-1"));
        assert!(args.options.contains("wssize-compensate.lua"));
        assert!(args.options.contains(&dir.to_string_lossy().to_string()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn settings_round_trip_through_the_runtime_file() {
        let dir = temp_runtime("roundtrip");
        for mode in [
            YoutubeWsMode::Disabled,
            YoutubeWsMode::Fake,
            YoutubeWsMode::Disorder,
            YoutubeWsMode::Disorder2,
        ] {
            write_mode(&dir, mode).unwrap();
            assert_eq!(
                read_mode(&dir),
                mode,
                "mode {} must round trip",
                mode.as_str()
            );
            let text = fs::read_to_string(dir.join("utils").join(SETTINGS_FILE)).unwrap();
            assert_eq!(text.trim(), format!("mode={}", mode.as_str()));
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn disabled_mode_removes_the_profile() {
        let dir = temp_runtime("disabled");
        write_mode_text(&dir, "mode=disabled\n");
        let args = args(&dir, read_mode(&dir));
        assert!(args.profile.is_empty());
        assert!(args.options.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_mode_behaves_like_service_bat() {
        let dir = temp_runtime("unknown");
        write_mode_text(&dir, "mode=ws-unknown\n");
        assert_eq!(read_mode(&dir), YoutubeWsMode::Disabled);

        // A file without a usable mode line also ends as disabled.
        write_mode_text(&dir, "garbage\n");
        assert_eq!(read_mode(&dir), YoutubeWsMode::Disabled);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ws_fake_adds_the_zero_blob() {
        let dir = temp_runtime("fake");
        write_mode_text(&dir, "mode=ws-fake\n");
        let args = args(&dir, read_mode(&dir));
        assert!(args.options.contains("--blob=gz:0x00000000"));
        assert!(args.profile.contains("--lua-desync=fake:blob=gz"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mode_line_is_matched_exactly() {
        let dir = temp_runtime("exact");
        write_mode_text(&dir, "[settings]\nmode=ws-disorder2\nextra=1\n");
        assert_eq!(read_mode(&dir), YoutubeWsMode::Disorder2);
        assert!(args(&dir, YoutubeWsMode::Disorder2)
            .profile
            .contains("sld+2"));

        // `findstr /i` in service.bat accepts another case.
        write_mode_text(&dir, "MODE=WS-FAKE\n");
        assert_eq!(read_mode(&dir), YoutubeWsMode::Fake);
        let _ = fs::remove_dir_all(&dir);
    }
}
