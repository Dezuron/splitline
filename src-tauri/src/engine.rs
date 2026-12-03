use crate::registry;
use crate::sys;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::Duration;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Registry::HKEY_LOCAL_MACHINE;
use windows_sys::Win32::System::Services::{
    CloseServiceHandle, ControlService, OpenSCManagerW, OpenServiceW, QueryServiceStatusEx,
    SC_MANAGER_CONNECT, SC_STATUS_PROCESS_INFO, SERVICE_CONTROL_STOP, SERVICE_QUERY_STATUS,
    SERVICE_RUNNING, SERVICE_STATUS, SERVICE_STATUS_PROCESS, SERVICE_STOP, SERVICE_STOPPED,
};

const SERVICE_NAME: &str = "zapret";

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// The `binPath=` fragment for `sc.exe create`. Two quoting layers are required:
/// arguments are quoted the way `Command::args` quotes them (`--name=Domain Quic`
/// stays one argument), then every quote in that value is escaped so
/// `CommandLineToArgvW` hands `sc.exe` exactly the intended string. Without the
/// second layer `sc` sees `--name=Domain` plus a stray `Quic`, refuses the line,
/// and the service is never created.
fn service_bin_path(exe: &str, args: &[String]) -> String {
    let mut command = format!("\"{exe}\"");
    for arg in args {
        command.push(' ');
        command.push_str(&quote_arg(arg));
    }
    format!("\"{}\"", command.replace('"', "\\\""))
}

/// Quotes one argument for the service `binPath` the way `CommandLineToArgvW`
/// parses it: arguments with spaces or tabs are wrapped, backslashes before a
/// quote are doubled, and a trailing backslash cannot escape the closing quote.
/// `Command::args` uses the same rules, so a dry-run and the installed service
/// receive identical arguments.
fn quote_arg(arg: &str) -> String {
    if !arg.contains([' ', '\t']) {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => {
                backslashes += 1;
                out.push('\\');
            }
            '"' => {
                out.push_str(&"\\".repeat(backslashes + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                backslashes = 0;
                out.push(ch);
            }
        }
    }
    out.push_str(&"\\".repeat(backslashes));
    out.push('"');
    out
}

/// Current state of a service, read through the Service Control Manager.
/// `None` means the service does not exist (or cannot be queried).
///
/// The UI polls this every few seconds, so it must not spawn `sc.exe`: during
/// Windows shutdown a spawned console tool fails to start with `0xc0000142` and
/// Windows shows a "taskkill.exe/sc.exe — Ошибка приложения" dialog.
fn service_state(name: &str) -> Option<u32> {
    let name = wide(name);
    unsafe {
        let manager = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
        if manager.is_null() {
            return None;
        }
        let service = OpenServiceW(manager, name.as_ptr(), SERVICE_QUERY_STATUS);
        CloseServiceHandle(manager);
        if service.is_null() {
            return None;
        }
        let mut status: SERVICE_STATUS_PROCESS = std::mem::zeroed();
        let mut needed = 0u32;
        let queried = QueryServiceStatusEx(
            service,
            SC_STATUS_PROCESS_INFO,
            &mut status as *mut _ as *mut u8,
            std::mem::size_of::<SERVICE_STATUS_PROCESS>() as u32,
            &mut needed,
        );
        CloseServiceHandle(service);
        (queried != 0).then_some(status.dwCurrentState)
    }
}

fn image_of(entry: &PROCESSENTRY32W) -> String {
    let name: Vec<u16> = entry
        .szExeFile
        .iter()
        .take_while(|unit| **unit != 0)
        .copied()
        .collect();
    String::from_utf16_lossy(&name)
}

/// Asks the SCM to stop a service and waits briefly for it to reach STOPPED.
/// A missing service is not an error: there is simply nothing to stop.
fn stop_service_named(name: &str) -> Result<(), String> {
    let name = wide(name);
    unsafe {
        let manager = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
        if manager.is_null() {
            return Err("Не удалось открыть менеджер служб.".into());
        }
        let service = OpenServiceW(manager, name.as_ptr(), SERVICE_STOP | SERVICE_QUERY_STATUS);
        CloseServiceHandle(manager);
        if service.is_null() {
            // Not installed (or already gone): nothing to stop.
            return Ok(());
        }

        let mut status: SERVICE_STATUS = std::mem::zeroed();
        ControlService(service, SERVICE_CONTROL_STOP, &mut status);
        // Even when ControlService reports "already stopping", wait for STOPPED.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut stopped = false;
        while std::time::Instant::now() < deadline {
            let mut current: SERVICE_STATUS_PROCESS = std::mem::zeroed();
            let mut needed = 0u32;
            let queried = QueryServiceStatusEx(
                service,
                SC_STATUS_PROCESS_INFO,
                &mut current as *mut _ as *mut u8,
                std::mem::size_of::<SERVICE_STATUS_PROCESS>() as u32,
                &mut needed,
            );
            if queried != 0 && current.dwCurrentState == SERVICE_STOPPED {
                stopped = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        CloseServiceHandle(service);
        if stopped {
            Ok(())
        } else {
            Err("Служба zapret не остановилась за 2 секунды.".into())
        }
    }
}

/// Whether a process with this image name is running, read from a Toolhelp
/// snapshot instead of spawning `tasklist.exe` (same shutdown reasoning as
/// [`service_state`]).
pub(crate) fn image_running(image: &str) -> bool {
    unsafe {
        let snapshot: HANDLE = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE || snapshot.is_null() {
            return false;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut found = false;
        let mut next = Process32FirstW(snapshot, &mut entry);
        while next != 0 {
            if image_of(&entry).eq_ignore_ascii_case(image) {
                found = true;
                break;
            }
            next = Process32NextW(snapshot, &mut entry);
        }
        CloseHandle(snapshot);
        found
    }
}

/// Result of one `--dry-run` attempt.
enum Check {
    /// The engine rejected the command line and said why.
    Rejected(String),
    /// The process ended without printing a verdict (loader/antivirus glitch).
    NoVerdict(String),
}

/// One `winws2 --dry-run` attempt: the engine exits in milliseconds, so a hang is
/// capped instead of blocking the synchronous command that started it.
fn verify_once(exe: &str, args: &[String]) -> Result<(), Check> {
    let mut cmd = Command::new(exe);
    // `--wf-dup-check=0`: the engine refuses to start when another instance uses the
    // same WinDivert filter. That is exactly the case when the app verifies the next
    // strategy while the current one is still running, so the check is meaningless
    // for a dry run — every official strategy shares the same filter.
    cmd.arg("--dry-run")
        .arg("--debug=0")
        .arg("--wf-dup-check=0")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    sys::hidden(&mut cmd);

    let mut child = cmd
        .spawn()
        .map_err(|e| Check::Rejected(format!("Не удалось проверить аргументы движка: {e}")))?;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(Check::Rejected(
                    "Движок обхода не ответил за 10 секунд — проверка аргументов прервана."
                        .to_string(),
                ));
            }
            Err(e) => {
                return Err(Check::Rejected(format!(
                    "Не удалось проверить аргументы движка: {e}"
                )))
            }
        }
    }

    let output = child
        .wait_with_output()
        .map_err(|e| Check::NoVerdict(format!("не удалось прочитать ответ: {e}")))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let text = if stderr.trim().is_empty() {
        stdout
    } else {
        stderr
    };
    match text.lines().map(str::trim).rfind(|line| !line.is_empty()) {
        Some(detail) => Err(Check::Rejected(detail.to_string())),
        None => Err(Check::NoVerdict(format!("код выхода {}", output.status))),
    }
}

/// Manages the DPI bypass as the Windows service `zapret` — the same principle as
/// service.bat "Install Service" / "Remove Services".
pub struct Engine;

impl Engine {
    fn quiet(mut cmd: Command) -> Command {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd
    }

    /// Runs a System32 tool quietly and reports whether it exited successfully.
    fn run(name: &str, args: &[&str]) -> bool {
        Self::quiet(sys::command(name))
            .args(args)
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }

    /// Install the engine (1.x `winws.exe` or 2.0.0 `winws2.exe`) as the `zapret`
    /// Windows service (start=auto) and start it. Mirrors service.bat:
    /// cleanup -> sc create -> sc start -> remember strategy.
    pub fn install(exe: &str, args: &[String], strategy: &str) -> Result<(), String> {
        // `sc.exe`/`netsh.exe` cannot start while the session is ending: the
        // loader fails with 0xc0000142 and Windows shows an error dialog.
        if sys::session_ending() {
            return Err("Windows завершает сеанс — обход включится при следующем входе.".into());
        }
        // Clean any previous service/driver state first.
        let _ = Self::remove();

        // Enable TCP timestamps (same as service.bat :tcp_enable).
        let _ = Self::run(
            "netsh.exe",
            &["interface", "tcp", "set", "global", "timestamps=enabled"],
        );

        let bin_path = service_bin_path(exe, args);

        // `sc delete` is asynchronous: the service is only "marked for deletion"
        // until its last handle closes, so `sc create` can briefly fail with 1072.
        let mut created = false;
        for attempt in 0..3 {
            let mut cmd = Self::quiet(sys::command("sc.exe"));
            cmd.arg("create")
                .arg(SERVICE_NAME)
                .arg("binPath=")
                .raw_arg(&bin_path)
                .arg("DisplayName=")
                .arg("zapret")
                .arg("start=")
                .arg("auto");
            if cmd.status().map(|s| s.success()).unwrap_or(false) {
                created = true;
                break;
            }
            if attempt < 2 {
                std::thread::sleep(Duration::from_millis(400));
            }
        }
        if !created {
            return Err("Не удалось создать службу zapret.".into());
        }

        let _ = Self::run(
            "sc.exe",
            &["description", SERVICE_NAME, "Zapret DPI bypass software"],
        );

        if !Self::run("sc.exe", &["start", SERVICE_NAME]) {
            return Err("Не удалось запустить службу zapret.".into());
        }

        // Remember the strategy in the service registry key (like the bat).
        // Written directly: spawning `reg.exe` during logon/logoff fails with
        // 0xc0000142, the same way `sc.exe` and `taskkill.exe` did.
        let _ = registry::write_string(
            HKEY_LOCAL_MACHINE,
            r"System\CurrentControlSet\Services\zapret",
            "zapret-discord-youtube",
            strategy,
        );
        Ok(())
    }

    /// Stop and remove the service, kill orphaned winws, and remove the WinDivert
    /// driver service (mirrors service.bat "Remove Services").
    pub fn remove() -> Result<(), String> {
        let _ = Self::run("net.exe", &["stop", SERVICE_NAME]);
        let _ = Self::run("sc.exe", &["delete", SERVICE_NAME]);

        Self::kill_by_image();

        for svc in ["WinDivert", "WinDivert14"] {
            let _ = Self::run("net.exe", &["stop", svc]);
            let _ = Self::run("sc.exe", &["delete", svc]);
        }

        // `sc delete` is asynchronous: wait until the service is really gone
        // so Stop can report failure instead of claiming success.
        for _ in 0..12 {
            if !Self::is_installed() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(150));
        }
        if Self::is_installed() {
            return Err("Не удалось удалить службу zapret (она ещё останавливается).".into());
        }
        Ok(())
    }

    /// Whether the `zapret` service exists (running or stopped).
    ///
    /// Answered through the Service Control Manager instead of spawning
    /// `sc.exe`: the UI polls this every few seconds, and during Windows
    /// shutdown a spawned tool fails with `0xc0000142`.
    pub fn is_installed() -> bool {
        service_state(SERVICE_NAME).is_some()
    }

    /// Whether the `zapret` service is installed and running.
    pub fn is_running() -> bool {
        service_state(SERVICE_NAME) == Some(SERVICE_RUNNING)
    }

    /// Stops the bypass on application exit without removing the service.
    ///
    /// Done through the SCM instead of `sc stop`: spawning a console tool while
    /// the session is shutting down is exactly what produced the
    /// "taskkill.exe/sc.exe — 0xc0000142" dialog. If the service is missing,
    /// already stopped or stopping, the call is a no-op.
    pub fn stop_service() {
        if !Self::is_running() {
            return;
        }
        let _ = stop_service_named(SERVICE_NAME);
    }

    /// Kill any engine process by image name (fallback for orphaned processes).
    /// Both names are covered: 1.x runs `winws.exe`, 2.0.0 runs `winws2.exe`, and
    /// a stale process of either one holds WinDivert and blocks the next start.
    /// Runs synchronously: the bench has to be sure the previous candidate is gone
    /// before the next one starts.
    pub fn kill_by_image() {
        let _ = Self::run(
            "taskkill.exe",
            &[
                "/IM",
                crate::runtime::LEGACY_ENGINE,
                "/IM",
                crate::runtime::LUA_ENGINE,
                "/F",
            ],
        );
    }

    /// Dry-runs the engine with the given arguments. Only the Lua engine supports
    /// `--dry-run`; it verifies options, profiles and Lua initialisation without
    /// touching WinDivert, so a rejected profile is caught before a service is
    /// created (a service that dies on start looks like a broken bypass).
    ///
    /// A rejected command line always comes with a message from the engine. When
    /// the process dies without printing anything (the Cygwin loader occasionally
    /// fails with `0xC0000142` under load), that is not a verdict on the arguments:
    /// the check is retried and then given up, letting the service report its own
    /// failure instead of refusing a strategy that may be fine.
    pub fn verify_args(exe: &str, args: &[String]) -> Result<(), String> {
        let mut last = String::new();
        for attempt in 0..3 {
            match verify_once(exe, args) {
                Ok(()) => return Ok(()),
                Err(Check::Rejected(message)) => return Err(message),
                Err(Check::NoVerdict(message)) => {
                    last = message;
                    if attempt < 2 {
                        std::thread::sleep(Duration::from_millis(150));
                    }
                }
            }
        }
        eprintln!("dry-run: движок не сообщил результат ({last}), аргументы не проверены");
        Ok(())
    }

    /// Start the engine as an invisible child process with the given arguments.
    /// Used by the bench, which runs candidates without touching the service:
    /// recreating the service (and the WinDivert driver) for every candidate
    /// would be slow and fragile.
    pub fn spawn_transient(exe: &str, args: &[String]) -> Result<(), String> {
        let mut cmd = Command::new(exe);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        sys::hidden(&mut cmd);
        if let Some(dir) = std::path::Path::new(exe).parent() {
            cmd.current_dir(dir);
        }
        let child = cmd.spawn().map_err(|e| {
            let name = std::path::Path::new(exe)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| exe.to_string());
            format!("Не удалось запустить {name}: {e}")
        })?;
        // Dies with the app even if it is terminated during shutdown.
        crate::job::adopt(&child);
        Ok(())
    }

    /// Wait until an engine process appears, or the timeout elapses.
    pub fn wait_winws_ready(timeout: Duration) -> bool {
        let started = std::time::Instant::now();
        while started.elapsed() < timeout {
            if Self::is_any_winws_running() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        false
    }

    /// Whether any engine process is running (snapshot fallback: the bench spawns
    /// transient processes that are not a service, and 2.0.0 uses another image).
    pub fn is_any_winws_running() -> bool {
        image_running(crate::runtime::LEGACY_ENGINE) || image_running(crate::runtime::LUA_ENGINE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parses a command line the way Windows hands it to a process, so the quoting
    /// of `service_bin_path` is checked by the real parser, not by an assertion
    /// that repeats its own rules.
    fn parse_command_line(command: &str) -> Vec<String> {
        use windows_sys::Win32::Foundation::LocalFree;
        use windows_sys::Win32::UI::Shell::CommandLineToArgvW;

        let wide: Vec<u16> = command.encode_utf16().chain(std::iter::once(0)).collect();
        let mut count = 0i32;
        unsafe {
            let argv = CommandLineToArgvW(wide.as_ptr(), &mut count);
            assert!(!argv.is_null(), "CommandLineToArgvW failed");
            let mut out = Vec::with_capacity(count.max(0) as usize);
            for index in 0..count {
                let ptr = *argv.add(index as usize);
                let mut len = 0usize;
                while *ptr.add(len) != 0 {
                    len += 1;
                }
                out.push(String::from_utf16_lossy(std::slice::from_raw_parts(
                    ptr, len,
                )));
            }
            LocalFree(argv as *mut core::ffi::c_void);
            out
        }
    }

    #[test]
    fn service_state_comes_from_the_scm() {
        // `EventLog` ships with Windows and is always running.
        assert_eq!(service_state("EventLog"), Some(SERVICE_RUNNING));
        assert_eq!(service_state("zapret-ui-nonexistent-service"), None);
    }

    #[test]
    fn image_scan_finds_a_running_process() {
        let own = std::env::current_exe()
            .expect("current exe")
            .file_name()
            .expect("file name")
            .to_string_lossy()
            .to_string();
        assert!(image_running(&own), "own image {own} must be visible");
        assert!(!image_running("zapret-ui-nonexistent-image.exe"));
    }

    #[test]
    fn stopping_a_missing_service_is_not_an_error() {
        // The test must not touch the real `zapret` service: stopping it would
        // disable the user's bypass.
        assert!(stop_service_named("zapret-ui-nonexistent-service").is_ok());
    }

    #[test]
    fn service_command_line_survives_both_quoting_layers() {
        let exe = r"C:\rt with space\bin\winws2.exe";
        let args = vec![
            "--filter-tcp=443".to_string(),
            "--name=Domain Quic".to_string(),
            r"--hostlist=C:\rt with space\lists\list-general.txt".to_string(),
        ];
        let fragment = service_bin_path(exe, &args);

        // `sc.exe` receives `binPath= <fragment>`; emulate that exact command line
        // (a leading program name matters: Windows parses argv[0] differently).
        let argv = parse_command_line(&format!("sc.exe binPath= {fragment}"));
        assert_eq!(argv.len(), 3, "sc must see one binPath value: {argv:?}");
        assert_eq!(argv[1], "binPath=");

        // The service then splits that value into the exe and the original args.
        assert_eq!(
            parse_command_line(&argv[2]),
            vec![
                exe.to_string(),
                "--filter-tcp=443".to_string(),
                "--name=Domain Quic".to_string(),
                r"--hostlist=C:\rt with space\lists\list-general.txt".to_string(),
            ]
        );

        // And `sc.exe` itself must accept the line. 1060 is "service does not
        // exist": the parameters were parsed, nothing was created. Broken quoting
        // returns 1639 (invalid parameters) instead.
        let status = Command::new("sc.exe")
            .arg("config")
            .arg("zapret-ui-nonexistent-service")
            .arg("binPath=")
            .raw_arg(&fragment)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("run sc.exe");
        assert_eq!(
            status.code(),
            Some(1060),
            "sc.exe rejected the binPath quoting: {status}"
        );
    }

    #[test]
    fn arguments_with_spaces_are_quoted_for_the_service() {
        // 2.0.0 profiles are named `--name=Domain Quic`: unquoted, the engine would
        // see two arguments and name the profile `Domain`.
        assert_eq!(quote_arg("--filter-tcp=443"), "--filter-tcp=443");
        assert_eq!(quote_arg("--name=Domain Quic"), r#""--name=Domain Quic""#);
        assert_eq!(
            quote_arg(r"C:\rt with space\lua\blobs.lua"),
            r#""C:\rt with space\lua\blobs.lua""#
        );
        // A trailing backslash must not escape the closing quote.
        assert_eq!(quote_arg(r"dir with space\"), r#""dir with space\\""#);
        // Quotes inside an argument are escaped, not closed.
        assert_eq!(quote_arg(r#"say "hi" now"#), r#""say \"hi\" now""#);
    }
}
