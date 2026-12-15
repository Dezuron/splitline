//! Xray-core supervisor for a VPN subscription.
//!
//! The subscription endpoint returns ready-made Xray configs (one per location):
//! SOCKS/HTTP inbounds, a VLESS outbound over Reality, plus the routing rules
//! the provider wants (RU traffic direct, `geoip:telegram` through the tunnel).
//! This module owns the core: download, start/stop, port rewriting, logs, pings.
//!
//! The core is downloaded from the official `XTLS/Xray-core` releases and is
//! never taken from another vendor's installation.

use crate::config;
use crate::geo;
use crate::lock_config;
use crate::registry;
use crate::supervisor::{RestartDecision, RestartPolicy, RESTART_DELAYS_SECS};
use crate::sys;
use crate::AppState;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager};

const CORE_REPO: &str = "XTLS/Xray-core";
const CORE_ASSET: &str = "Xray-windows-64.zip";
const BINARY_IMAGE: &str = "xray.exe";
/// Shown for a core unpacked from a user-picked zip: the release tag is unknown.
const MANUAL_CORE_VERSION: &str = "из файла";
/// Xray reads these next to the executable (`current_dir` is the xray folder).
const GEOSITE_FILE: &str = "geosite.dat";
const GEOSITE_INDEX: &str = "geosite-index.json";
/// Community domain lists, merged into one `geosite.dat` on update.
const BASE_SOURCES: &[(&str, &str)] = &[
    (
        "v2fly",
        "https://github.com/v2fly/domain-list-community/releases/latest/download/dlc.dat",
    ),
    (
        "loyalsoldier",
        "https://github.com/Loyalsoldier/v2ray-rules-dat/releases/latest/download/geosite.dat",
    ),
];
const LOG_LINES: usize = 300;
const LOG_MAX_BYTES: u64 = 5 * 1024 * 1024;
const START_GRACE: Duration = Duration::from_millis(900);
/// How many times the core is started before the failure is reported. The
/// second attempt exists only for a port lost between the probe and `listen`.
const START_ATTEMPTS: u8 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum XrayState {
    Stopped,
    Starting,
    Running,
    Stopping,
    Error,
    NotInstalled,
}

#[derive(Debug, Clone, Serialize)]
pub struct XrayStatus {
    pub state: XrayState,
    pub pid: Option<u32>,
    pub last_error: Option<String>,
    pub installed_version: String,
    pub binary_present: bool,
    pub socks_port: u16,
    pub http_port: u16,
    pub selected: usize,
    pub profile_name: String,
    /// Established sessions on the SOCKS port: Telegram has switched to it.
    pub client_connections: u64,
    /// The Windows system proxy currently points at our HTTP inbound.
    pub system_proxy: bool,
    /// When the subscription was last downloaded (unix seconds), 0 when never.
    pub fetched_at: u64,
    /// Remaining quota from the `subscription-userinfo` header, 0 when absent.
    pub subscription_upload: u64,
    pub subscription_download: u64,
    pub subscription_total: u64,
    pub subscription_expire: u64,
    /// Provider's account page, shown as a link when present.
    pub subscription_page: String,
    /// A previous subscription is stored and can be restored.
    pub has_previous: bool,
}

/// Cumulative counters from the core's Stats API. The UI turns them into speeds.
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct TrafficStats {
    pub up: u64,
    pub down: u64,
}

/// Port of the local Stats API inbound. Chosen from the OS on every start and
/// `0` until then: a fixed number can fall inside a range Windows reserved for
/// Hyper-V, Docker or WSL, and the core then dies on `bind` with `WSAEACCES`.
static STATS_PORT: AtomicU16 = AtomicU16::new(0);

/// Generation of the proxy guard: every start bumps it, and a guard thread
/// whose number no longer matches retires. Without it a guard that was asleep
/// during a restart woke up, saw a newer flag and kept working next to the new
/// one, so either could switch the other off on exit.
static PROXY_GUARD: AtomicU64 = AtomicU64::new(0);

/// One entry of the subscription, as shown in the UI.
#[derive(Debug, Clone, Serialize)]
pub struct XrayProfile {
    pub index: usize,
    pub name: String,
    pub host: String,
    pub port: u16,
    /// `VLESS / TCP / REALITY` style summary.
    pub scheme: String,
    /// TCP round-trip to the server, `None` when it does not answer.
    pub ping_ms: Option<u64>,
}

pub struct Xray {
    child: Mutex<Option<Child>>,
    status: Mutex<XrayStatus>,
    logs: Mutex<VecDeque<String>>,
    op: Mutex<()>,
    /// Last downloaded subscription; kept in memory and on disk so the UI works
    /// before (and without) a fresh fetch.
    profiles: Mutex<Vec<Value>>,
    /// The user wants the tunnel up. An unexpected exit is only restarted while
    /// this is set; a manual stop clears it.
    desired: AtomicBool,
    /// One recovery loop at a time: the watcher can notice the same exit twice.
    recovering: AtomicBool,
    /// Restart budget of the current episode, shared with its recovery loop.
    restarts: Mutex<RestartPolicy>,
}

impl Default for Xray {
    fn default() -> Self {
        Self::new()
    }
}

impl Xray {
    pub fn new() -> Self {
        Self {
            child: Mutex::new(None),
            status: Mutex::new(XrayStatus {
                state: XrayState::Stopped,
                pid: None,
                last_error: None,
                installed_version: String::new(),
                binary_present: false,
                socks_port: config::XrayConfig::default().socks_port,
                http_port: config::XrayConfig::default().http_port,
                selected: 0,
                profile_name: String::new(),
                client_connections: 0,
                system_proxy: false,
                fetched_at: 0,
                subscription_upload: 0,
                subscription_download: 0,
                subscription_total: 0,
                subscription_expire: 0,
                subscription_page: String::new(),
                has_previous: false,
            }),
            logs: Mutex::new(VecDeque::new()),
            op: Mutex::new(()),
            profiles: Mutex::new(Vec::new()),
            desired: AtomicBool::new(false),
            recovering: AtomicBool::new(false),
            restarts: Mutex::new(RestartPolicy::new()),
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    crate::lock_unpoisoned(mutex)
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// ---------- paths ----------

pub fn dir() -> PathBuf {
    config::app_dir().join("xray")
}

pub fn binary_path() -> PathBuf {
    dir().join(BINARY_IMAGE)
}

pub fn geosite_path() -> PathBuf {
    dir().join(GEOSITE_FILE)
}

fn index_path() -> PathBuf {
    dir().join(GEOSITE_INDEX)
}

fn config_path() -> PathBuf {
    dir().join("config.json")
}

fn subscription_path() -> PathBuf {
    dir().join("subscription.json")
}

fn previous_subscription_path() -> PathBuf {
    dir().join("subscription.prev.json")
}

// ---------- config access ----------

fn load_cfg(app: &AppHandle) -> config::XrayConfig {
    let state = app.state::<AppState>();
    let cfg = lock_config(&state);
    cfg.xray.clone()
}

fn save_cfg(app: &AppHandle, patch: impl FnOnce(&mut config::XrayConfig)) -> Result<(), String> {
    let state = app.state::<AppState>();
    let mut cfg = lock_config(&state);
    patch(&mut cfg.xray);
    config::save_config(&cfg)
}

// ---------- status ----------

/// Established TCP sessions on the local SOCKS port.
///
/// Telegram keeps several connections open once it switches to the proxy, so a
/// non-zero count is the honest "it is actually in use" signal — unlike a
/// button having been pressed once.
pub fn client_connections(port: u16) -> u64 {
    let Ok(output) = sys::command("netstat.exe").args(["-ano"]).output() else {
        return 0;
    };
    let text = String::from_utf8_lossy(&output.stdout);
    let local = format!("127.0.0.1:{port}");
    text.lines()
        .filter(|line| line.contains("ESTABLISHED"))
        .filter(|line| {
            let columns: Vec<&str> = line.split_whitespace().collect();
            columns.len() >= 4 && columns[1] == local
        })
        .count() as u64
}

pub fn status(app: &AppHandle) -> XrayStatus {
    let cfg = load_cfg(app);
    let state = app.state::<AppState>();
    let mut snapshot = lock(&state.xray.status).clone();
    snapshot.binary_present = binary_path().exists();
    snapshot.socks_port = cfg.socks_port;
    snapshot.http_port = cfg.http_port;
    snapshot.selected = cfg.selected;
    snapshot.installed_version = cfg.installed_version.clone();
    snapshot.subscription_upload = cfg.subscription_upload;
    snapshot.subscription_download = cfg.subscription_download;
    snapshot.subscription_total = cfg.subscription_total;
    snapshot.subscription_expire = cfg.subscription_expire;
    snapshot.subscription_page = cfg.subscription_page.clone();
    snapshot.client_connections = if snapshot.state == XrayState::Running {
        client_connections(cfg.socks_port)
    } else {
        0
    };
    snapshot.system_proxy = system_proxy_enabled();
    snapshot.has_previous = previous_subscription_path().exists();
    let profiles = lock(&state.xray.profiles);
    snapshot.profile_name = profiles
        .get(cfg.selected)
        .and_then(profile_name)
        .unwrap_or_default();
    if !snapshot.binary_present
        && !matches!(
            snapshot.state,
            XrayState::Running | XrayState::Starting | XrayState::Stopping
        )
    {
        snapshot.state = XrayState::NotInstalled;
    }
    snapshot
}

/// Cumulative traffic counters from the core's Stats API.
///
/// Called by the UI every couple of seconds while the tunnel is up; the counters
/// reset when the core restarts, which the frontend handles by clamping deltas.
pub fn traffic(app: &AppHandle) -> Result<TrafficStats, String> {
    let state = app.state::<AppState>();
    let running = lock(&state.xray.status).state == XrayState::Running;
    if !running {
        return Ok(TrafficStats::default());
    }
    let port = STATS_PORT.load(Ordering::Relaxed);
    if port == 0 {
        // Nothing has been started yet: there is no API to ask.
        return Ok(TrafficStats::default());
    }
    let output = Command::new(binary_path())
        .args(["api", "statsquery", &format!("--server=127.0.0.1:{port}")])
        .creation_flags(crate::sys::CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("Не удалось прочитать статистику: {e}"))?;
    if !output.status.success() {
        return Ok(TrafficStats::default());
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut stats = TrafficStats::default();
    if let Ok(value) = serde_json::from_str::<Value>(&text) {
        if let Some(items) = value.get("stat").and_then(Value::as_array) {
            for item in items {
                let name = item.get("name").and_then(Value::as_str).unwrap_or_default();
                if !name.starts_with("inbound>>>") {
                    continue;
                }
                let raw = item
                    .get("value")
                    .and_then(|value| {
                        value
                            .as_str()
                            .map(str::to_string)
                            .or_else(|| value.as_u64().map(|number| number.to_string()))
                    })
                    .and_then(|value| value.parse::<u64>().ok())
                    .unwrap_or(0);
                if name.ends_with(">>>uplink") {
                    stats.up += raw;
                } else if name.ends_with(">>>downlink") {
                    stats.down += raw;
                }
            }
        }
    }
    Ok(stats)
}

fn set_status(app: &AppHandle, patch: impl FnOnce(&mut XrayStatus)) -> XrayStatus {
    let state = app.state::<AppState>();
    let snapshot = {
        let mut status = lock(&state.xray.status);
        patch(&mut status);
        status.clone()
    };
    let _ = app.emit("xray-status", &snapshot);
    snapshot
}

fn mark_failed(app: &AppHandle, message: impl Into<String>) -> String {
    let message = message.into();
    set_status(app, |s| {
        s.state = if binary_path().exists() {
            XrayState::Error
        } else {
            XrayState::NotInstalled
        };
        s.pid = None;
        s.last_error = Some(message.clone());
    });
    message
}

// ---------- machine id ----------

/// The identifier the subscription provider binds a device to.
///
/// Windows keeps it in `HKLM\SOFTWARE\Microsoft\Cryptography\MachineGuid`, and
/// that is exactly what a stock client sends, so reusing it keeps this machine's
/// existing device slot instead of consuming a new one.
pub fn machine_hwid() -> Option<String> {
    let guid = registry::read_string(
        windows_sys::Win32::System::Registry::HKEY_LOCAL_MACHINE,
        r"SOFTWARE\Microsoft\Cryptography",
        "MachineGuid",
    )?;
    let guid = guid.trim();
    (guid.len() == 36 && guid.matches('-').count() == 4).then(|| guid.to_string())
}

// ---------- subscription ----------

fn http_client() -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .user_agent("Happ/2.9.1")
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(|e| e.to_string())
}

/// Downloads the subscription. The provider answers with a JSON array of full
/// Xray configs; a plain text answer means the endpoint rejected the device id,
/// and that message is shown to the user as is.
pub fn fetch_subscription(app: &AppHandle) -> Result<Vec<Value>, String> {
    let cfg = load_cfg(app);
    let url = cfg.subscription_url.trim();
    if url.is_empty() {
        return Err("Укажите ссылку на подписку.".into());
    }
    let hwid = machine_hwid().ok_or("Не удалось прочитать MachineGuid устройства.")?;

    let client = http_client()?;
    let response = client
        .get(url)
        .header("x-hwid", &hwid)
        .send()
        .map_err(|e| format!("Не удалось скачать подписку: {e}"))?;
    if !response.status().is_success() {
        return Err(format!("Подписка ответила кодом {}.", response.status()));
    }
    let userinfo = response
        .headers()
        .get("subscription-userinfo")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let page = response
        .headers()
        .get("profile-web-page-url")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let interval = response
        .headers()
        .get("profile-update-interval")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    push_log(
        app,
        format!(
            "Подписка: userinfo={:?}, profile-update-interval={:?}, profile-web-page-url={:?}",
            userinfo.as_deref().unwrap_or(""),
            interval,
            page
        ),
    );
    let text = response
        .text()
        .map_err(|e| format!("Не удалось прочитать подписку: {e}"))?;

    let usable = crate::subscription::parse_response(&text)?;
    let (upload, download, total, expire) = userinfo
        .as_deref()
        .map(parse_userinfo)
        .unwrap_or((0, 0, 0, 0));

    // Keep one previous set so a bad refresh can be undone.
    if let Ok(previous) = fs::read_to_string(subscription_path()) {
        if let Ok(previous_profiles) = serde_json::from_str::<Vec<Value>>(&previous) {
            if previous_profiles != usable {
                let _ = fs::copy(subscription_path(), previous_subscription_path());
            }
        }
    }

    {
        let state = app.state::<AppState>();
        *lock(&state.xray.profiles) = usable.clone();
        set_status(app, |s| {
            s.fetched_at = now_secs();
            s.subscription_upload = upload;
            s.subscription_download = download;
            s.subscription_total = total;
            s.subscription_expire = expire;
            s.subscription_page = page.clone();
            s.has_previous = previous_subscription_path().exists();
        });
    }
    let _ = save_cfg(app, |cfg| {
        cfg.subscription_upload = upload;
        cfg.subscription_download = download;
        cfg.subscription_total = total;
        cfg.subscription_expire = expire;
        cfg.subscription_page = page.clone();
    });
    persist_subscription(&usable);
    Ok(usable)
}

/// `upload=...; download=...; total=...; expire=...` from the provider header.
fn parse_userinfo(value: &str) -> (u64, u64, u64, u64) {
    let mut upload = 0;
    let mut download = 0;
    let mut total = 0;
    let mut expire = 0;
    for part in value.split(';') {
        let Some((key, raw)) = part.trim().split_once('=') else {
            continue;
        };
        let number = raw.trim().parse::<u64>().unwrap_or(0);
        match key.trim() {
            "upload" => upload = number,
            "download" => download = number,
            "total" => total = number,
            "expire" => expire = number,
            _ => {}
        }
    }
    (upload, download, total, expire)
}

/// Restores the previous subscription set (one step back).
pub fn restore_previous(app: &AppHandle) -> Result<usize, String> {
    let text = fs::read_to_string(previous_subscription_path())
        .map_err(|_| "Предыдущая подписка не найдена.".to_string())?;
    let profiles: Vec<Value> =
        serde_json::from_str(&text).map_err(|e| format!("Предыдущая подписка повреждена: {e}"))?;
    if profiles.is_empty() {
        return Err("Предыдущая подписка пуста.".into());
    }
    {
        let state = app.state::<AppState>();
        *lock(&state.xray.profiles) = profiles.clone();
        set_status(app, |s| {
            s.fetched_at = now_secs();
            s.has_previous = false;
        });
    }
    persist_subscription(&profiles);
    let _ = fs::remove_file(previous_subscription_path());
    Ok(profiles.len())
}

fn persist_subscription(profiles: &[Value]) {
    let path = subscription_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(text) = serde_json::to_string(profiles) {
        let _ = fs::write(path, text);
    }
}

fn hydrate_subscription(app: &AppHandle) {
    let state = app.state::<AppState>();
    if !lock(&state.xray.profiles).is_empty() {
        return;
    }
    let Ok(text) = fs::read_to_string(subscription_path()) else {
        return;
    };
    if let Ok(profiles) = serde_json::from_str::<Vec<Value>>(&text) {
        *lock(&state.xray.profiles) = profiles;
        if let Ok(meta) = fs::metadata(subscription_path()).and_then(|m| m.modified()) {
            let at = meta
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            set_status(app, |s| s.fetched_at = at);
        }
    }
}

pub fn ensure_profiles(app: &AppHandle) -> Result<Vec<Value>, String> {
    hydrate_subscription(app);
    let state = app.state::<AppState>();
    let cached = lock(&state.xray.profiles).clone();
    if !cached.is_empty() {
        return Ok(cached);
    }
    fetch_subscription(app)
}

fn profile_name(cfg: &Value) -> Option<String> {
    cfg.get("remarks")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Primary outbound of a config: the one tagged `proxy`, otherwise the first
/// `vless` one.
fn primary_outbound(cfg: &Value) -> Option<&Value> {
    let outbounds = cfg.get("outbounds")?.as_array()?;
    outbounds
        .iter()
        .find(|o| o.get("tag").and_then(Value::as_str) == Some("proxy"))
        .or_else(|| {
            outbounds
                .iter()
                .find(|o| o.get("protocol").and_then(Value::as_str) != Some("freedom"))
        })
}

fn outbound_endpoint(cfg: &Value) -> Option<(String, u16)> {
    let outbound = primary_outbound(cfg)?;
    let vnext = outbound
        .get("settings")
        .and_then(|s| s.get("vnext"))
        .and_then(Value::as_array)
        .and_then(|v| v.first());
    if let Some(v) = vnext {
        let host = v.get("address").and_then(Value::as_str)?.to_string();
        let port = v.get("port").and_then(Value::as_u64).unwrap_or(443) as u16;
        return Some((host, port));
    }
    let server = outbound
        .get("settings")
        .and_then(|s| s.get("servers"))
        .and_then(Value::as_array)
        .and_then(|v| v.first())?;
    let host = server.get("address").and_then(Value::as_str)?.to_string();
    let port = server.get("port").and_then(Value::as_u64).unwrap_or(443) as u16;
    Some((host, port))
}

fn outbound_scheme(cfg: &Value) -> String {
    let Some(outbound) = primary_outbound(cfg) else {
        return String::new();
    };
    let protocol = outbound
        .get("protocol")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_uppercase();
    let stream = outbound.get("streamSettings");
    let network = stream
        .and_then(|s| s.get("network"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_uppercase();
    let security = stream
        .and_then(|s| s.get("security"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_uppercase();
    [protocol, network, security]
        .iter()
        .filter(|part| !part.is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join(" / ")
}

fn tcp_ping(host: &str, port: u16, timeout: Duration) -> Option<u64> {
    use std::net::ToSocketAddrs;
    let address = format!("{host}:{port}");
    let socket_addr = address.to_socket_addrs().ok()?.next()?;
    let started = Instant::now();
    match std::net::TcpStream::connect_timeout(&socket_addr, timeout) {
        Ok(stream) => {
            let _ = stream.set_nodelay(true);
            Some(started.elapsed().as_millis() as u64)
        }
        Err(_) => None,
    }
}

pub fn profiles(app: &AppHandle, with_ping: bool) -> Result<Vec<XrayProfile>, String> {
    let list = ensure_profiles(app)?;
    let endpoints: Vec<(String, u16)> = list
        .iter()
        .map(|cfg| outbound_endpoint(cfg).unwrap_or_default())
        .collect();
    // Ping every server in parallel: sequential checks against a hostile network
    // would stall for `profiles * timeout` when most locations are blocked.
    let pings: Vec<Option<u64>> = if with_ping {
        std::thread::scope(|scope| {
            let handles: Vec<_> = endpoints
                .iter()
                .map(|(host, port)| {
                    let host = host.clone();
                    let port = *port;
                    scope.spawn(move || {
                        if host.is_empty() {
                            None
                        } else {
                            tcp_ping(&host, port, Duration::from_millis(2500))
                        }
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap_or(None))
                .collect()
        })
    } else {
        vec![None; endpoints.len()]
    };
    let mut out = Vec::with_capacity(list.len());
    for (index, cfg) in list.iter().enumerate() {
        let (host, port) = endpoints[index].clone();
        out.push(XrayProfile {
            index,
            name: profile_name(cfg).unwrap_or_else(|| format!("Профиль {}", index + 1)),
            host,
            port,
            scheme: outbound_scheme(cfg),
            ping_ms: pings[index],
        });
    }
    Ok(out)
}

/// Round-trip to one profile, for the background latency refresh.
pub fn ping_profile(app: &AppHandle, index: usize) -> Result<Option<u64>, String> {
    let list = ensure_profiles(app)?;
    let cfg = list
        .get(index)
        .ok_or_else(|| format!("Профиль {index} не найден в подписке."))?;
    let (host, port) = outbound_endpoint(cfg).unwrap_or_default();
    if host.is_empty() {
        return Ok(None);
    }
    Ok(tcp_ping(&host, port, Duration::from_millis(2500)))
}

/// One request through the tunnel: the honest "does this location work" check.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct TunnelProbe {
    pub ok: bool,
    pub ms: u64,
}

pub fn probe_tunnel(app: &AppHandle) -> Result<TunnelProbe, String> {
    let (running, socks_port) = {
        let state = app.state::<AppState>();
        let status = lock(&state.xray.status);
        (status.state == XrayState::Running, status.socks_port)
    };
    if !running {
        return Ok(TunnelProbe { ok: false, ms: 0 });
    }
    let output = sys::command("curl.exe")
        .args([
            "--silent",
            "--output",
            "NUL",
            "--write-out",
            "%{http_code} %{time_total}",
            "--max-time",
            "5",
            "--proxy",
            &format!("socks5h://127.0.0.1:{socks_port}"),
            "https://www.youtube.com/generate_204",
        ])
        .output()
        .map_err(|e| format!("Проверка туннеля не запустилась: {e}"))?;
    let text = String::from_utf8_lossy(&output.stdout);
    let mut parts = text.split_whitespace();
    let code = parts
        .next()
        .and_then(|value| value.parse::<u16>().ok())
        .unwrap_or(0);
    let seconds = parts
        .next()
        .and_then(|value| value.parse::<f64>().ok())
        .unwrap_or(0.0);
    Ok(TunnelProbe {
        ok: matches!(code, 200 | 204 | 301 | 302),
        ms: (seconds * 1000.0).round() as u64,
    })
}

/// Persisted toggle for automatic location switching.
pub fn set_auto_switch(app: &AppHandle, enabled: bool) -> Result<(), String> {
    save_cfg(app, |cfg| cfg.auto_switch = enabled)
}

// ---------- core binary ----------
#[derive(Debug, Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    /// `sha256:<hex>` published by GitHub for every uploaded asset.
    #[serde(default)]
    digest: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GhRelease {
    tag_name: String,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

fn fetch_core_release() -> Result<GhRelease, String> {
    let client = http_client()?;
    let response = client
        .get(format!(
            "https://api.github.com/repos/{CORE_REPO}/releases/latest"
        ))
        .header("Accept", "application/vnd.github+json")
        .send()
        .map_err(|e| format!("Не удалось проверить релиз Xray: {e}"))?;
    if !response.status().is_success() {
        return Err(format!("GitHub ответил кодом {}.", response.status()));
    }
    response
        .json::<GhRelease>()
        .map_err(|e| format!("Некорректный ответ GitHub: {e}"))
}

/// The core archive is ~17 MB, so it gets its own client: the shared client caps
/// the whole request at 60 s, which cut slow downloads mid-body and surfaced as
/// the unhelpful "error decoding response body". Ten minutes covers a link that
/// trickles at 30 KB/s.
fn download_client() -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .user_agent("Splitline")
        .connect_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(600))
        .build()
        .map_err(|e| describe_error(&e))
}

/// Walks the error chain: reqwest's own text is often only "error decoding
/// response body", while the reason (timeout, reset, TLS) sits one level down.
fn describe_error(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let cause_text = cause.to_string();
        if !text.contains(&cause_text) {
            text.push_str(" — ");
            text.push_str(&cause_text);
        }
        source = cause.source();
    }
    text
}

/// Streams the archive straight to disk, retrying: release downloads do break
/// on flaky links, and a second attempt usually lands on a better edge node.
fn download_file(
    app: &AppHandle,
    id: &str,
    label: &str,
    url: &str,
    target: &Path,
) -> Result<u64, String> {
    let client = download_client()?;
    let mut last_error = String::from("неизвестная ошибка");
    for attempt in 1..=3 {
        let result = (|| -> Result<u64, String> {
            let mut response = client
                .get(url)
                .send()
                .and_then(reqwest::blocking::Response::error_for_status)
                .map_err(|e| describe_error(&e))?;
            let total = response.content_length().unwrap_or(0);
            let mut file = fs::File::create(target).map_err(|e| describe_error(&e))?;
            let mut buffer = [0u8; 64 * 1024];
            let mut received = 0u64;
            let mut throttle = crate::progress::Throttle::new();
            crate::progress::update(app, id, label, 0, total);
            loop {
                // `Response: Read` converts body failures into `io::Error`, and
                // the chain keeps the original reason.
                let read = response.read(&mut buffer).map_err(|e| describe_error(&e))?;
                if read == 0 {
                    break;
                }
                file.write_all(&buffer[..read])
                    .map_err(|e| describe_error(&e))?;
                received += read as u64;
                if throttle.ready() {
                    crate::progress::update(app, id, label, received, total);
                }
            }
            crate::progress::finish(app, id, label, received);
            Ok(received)
        })();
        match result {
            Ok(size) => return Ok(size),
            Err(error) => {
                last_error = error;
                if attempt < 3 {
                    std::thread::sleep(Duration::from_secs(2 * attempt));
                }
            }
        }
    }
    crate::progress::fail(app, id, label, &last_error);
    Err(last_error)
}

/// Unpacks a core archive over the installed binary.
///
/// `remove_archive` is true for the downloaded copy (deleted once unpacked) and
/// false for a file the user picked, which must stay where it is.
fn unpack_core(archive: &Path, remove_archive: bool) -> Result<(), String> {
    let staging = dir().join("staging");
    let _ = fs::remove_dir_all(&staging);
    let extracted_ok = crate::runtime::extract_zip(archive, &staging);
    if remove_archive {
        let _ = fs::remove_file(archive);
    }
    extracted_ok?;

    let extracted = staging.join(BINARY_IMAGE);
    if !extracted.exists() {
        let _ = fs::remove_dir_all(&staging);
        return Err("В архиве не оказалось xray.exe.".into());
    }
    let target = binary_path();
    let _ = fs::remove_file(&target);
    fs::rename(&extracted, &target).map_err(|e| format!("Не удалось установить ядро: {e}"))?;
    let _ = fs::remove_dir_all(&staging);
    Ok(())
}

/// Marks the core as installed and keeps the reported version in one place.
fn remember_core_version(app: &AppHandle, version: &str) -> Result<(), String> {
    save_cfg(app, |cfg| cfg.installed_version = version.to_string())?;
    set_status(app, |s| {
        s.binary_present = true;
        s.installed_version = version.to_string();
        if s.state == XrayState::NotInstalled {
            s.state = XrayState::Stopped;
        }
    });
    Ok(())
}

pub fn install_core(app: &AppHandle) -> Result<String, String> {
    let state = app.state::<AppState>();
    let _guard = lock(&state.xray.op);
    install_core_locked(app)
}

/// Installs the core without taking the operation lock.
///
/// `start_locked` already holds it, and `std::sync::Mutex` is not reentrant:
/// locking twice on the first run (when the binary is missing) deadlocked the
/// command until the app was killed.
fn install_core_locked(app: &AppHandle) -> Result<String, String> {
    let release = fetch_core_release()?;
    let asset = release
        .assets
        .iter()
        .find(|a| a.name == CORE_ASSET)
        .ok_or_else(|| format!("В релизе {} нет файла {CORE_ASSET}.", release.tag_name))?;

    fs::create_dir_all(dir()).map_err(|e| format!("Не удалось создать папку ядра: {e}"))?;
    let archive = dir().join("xray.zip");
    let size = download_file(
        app,
        "xray-core",
        "Скачивание ядра Xray",
        &asset.browser_download_url,
        &archive,
    )
    .map_err(|e| format!("Не удалось скачать Xray: {e}"))?;
    if size < 1024 * 1024 {
        return Err("Скачанный архив Xray подозрительно мал.".into());
    }
    // The core runs elevated, so a tampered archive must never be unpacked.
    if let Some(digest) = asset.digest.as_deref() {
        if let Err(error) = crate::runtime::verify_digest(&archive, digest) {
            let _ = fs::remove_file(&archive);
            return Err(format!("Проверка архива Xray не прошла: {error}"));
        }
    }
    unpack_core(&archive, true)?;

    let version = release.tag_name.trim_start_matches('v').to_string();
    remember_core_version(app, &version)?;
    Ok(version)
}

/// Escape hatch for networks where GitHub is unreachable: the user downloads
/// `Xray-windows-64.zip` by hand and points the app at it.
pub fn install_core_from_archive(app: &AppHandle, archive: &Path) -> Result<String, String> {
    let state = app.state::<AppState>();
    let _guard = lock(&state.xray.op);
    if !archive.is_file() {
        return Err("Файл не найден.".into());
    }
    fs::create_dir_all(dir()).map_err(|e| format!("Не удалось создать папку ядра: {e}"))?;
    unpack_core(archive, false)?;
    remember_core_version(app, MANUAL_CORE_VERSION)?;
    Ok(MANUAL_CORE_VERSION.into())
}

// ---------- domain lists (geosite) ----------

#[derive(Debug, Clone, Serialize)]
pub struct BasesSummary {
    pub categories: usize,
    pub domains: usize,
    pub updated_at: u64,
}

/// Downloads both community lists and merges them into one `geosite.dat`.
///
/// Running core keeps the file it loaded, so the change lands on the next start.
pub fn update_bases(app: &AppHandle) -> Result<BasesSummary, String> {
    let state = app.state::<AppState>();
    let _guard = lock(&state.xray.op);
    fs::create_dir_all(dir()).map_err(|e| format!("Не удалось создать папку ядра: {e}"))?;

    let mut sources = Vec::new();
    for (name, url) in BASE_SOURCES {
        let target = dir().join(format!("{name}.dat"));
        let size = download_file(
            app,
            &format!("bases-{name}"),
            &format!("Списки доменов: {name}"),
            url,
            &target,
        )
        .map_err(|e| format!("Не удалось скачать список {name}: {e}"))?;
        if size < 100 * 1024 {
            return Err(format!("Список {name} скачался подозрительно малым."));
        }
        sources.push(geo::read(&target)?);
        let _ = fs::remove_file(&target);
    }

    let merged = geo::merge(sources);
    if merged.is_empty() {
        return Err("Списки доменов пусты.".into());
    }
    geo::write(&geosite_path(), &merged)?;
    let index = geo::index(&merged);
    fs::write(
        index_path(),
        serde_json::to_vec(&index).map_err(|e| e.to_string())?,
    )
    .map_err(|e| format!("Не удалось записать индекс списков: {e}"))?;

    let updated_at = index.updated_at;
    save_cfg(app, move |cfg| cfg.bases_updated_at = updated_at)?;
    let domains: usize = index
        .categories
        .iter()
        .map(|category| category.domains)
        .sum();
    Ok(BasesSummary {
        categories: index.categories.len(),
        domains,
        updated_at,
    })
}

pub fn load_index() -> Option<geo::GeoIndex> {
    let text = fs::read(index_path()).ok()?;
    serde_json::from_slice(&text).ok()
}

/// Validates a `geosite:` category against the downloaded lists.
fn check_category(code: &str) -> Result<(), String> {
    let Some(index) = load_index() else {
        return Err("Базы доменов не загружены. Нажмите «Обновить базы».".into());
    };
    if index.get(code).is_none() {
        return Err(format!(
            "В базах нет категории «{code}». Обновите базы и попробуйте снова."
        ));
    }
    Ok(())
}

fn ensure_core_locked(app: &AppHandle) -> Result<(), String> {
    if binary_path().exists() {
        // A config written before the version was known (reinstall, config reset)
        // leaves `installed_version` empty and the UI says "не установлено"
        // while the core runs. Read it from the binary once.
        if load_cfg(app).installed_version.is_empty() {
            if let Some(version) = probe_core_version(&binary_path()) {
                remember_core_version(app, &version)?;
            }
        }
        return Ok(());
    }
    install_core_locked(app).map(|_| ())
}

/// `xray -version` prints `Xray 26.11.9 (Xray, Penetrates Everything.) ...`.
fn probe_core_version(binary: &Path) -> Option<String> {
    let output = Command::new(binary).arg("-version").output().ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text.lines().next()?.trim();
    let mut parts = line.split_whitespace();
    match parts.next() {
        Some("Xray") => parts.next().map(str::to_string),
        _ => None,
    }
}

pub fn ensure_core(app: &AppHandle) -> Result<(), String> {
    let state = app.state::<AppState>();
    let _guard = lock(&state.xray.op);
    ensure_core_locked(app)
}

// ---------- config generation ----------

/// Writes the selected profile with the ports the user configured.
///
/// Everything else (outbounds, routing rules, DNS) is kept exactly as the
/// provider shipped it: the routing rules are the "which sites go through the
/// tunnel" policy, and rewriting them would silently change behaviour.
/// Telegram ranges: the client talks to these addresses directly, so they stay
/// on the tunnel side even though the whitelist sends everything else direct.
const TELEGRAM_CIDRS: &[&str] = &[
    "91.105.192.0/23",
    "91.108.4.0/22",
    "91.108.8.0/22",
    "91.108.12.0/22",
    "91.108.16.0/22",
    "91.108.20.0/22",
    "91.108.56.0/22",
    "95.161.76.0/23",
    "149.154.160.0/20",
    "185.76.151.0/24",
];

/// Local networks and the router itself never belong on the tunnel.
const DIRECT_CIDRS: &[&str] = &[
    "0.0.0.0/8",
    "10.0.0.0/8",
    "100.64.0.0/10",
    "127.0.0.0/8",
    "169.254.0.0/16",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "224.0.0.0/4",
    "255.255.255.255/32",
];

/// Well-known sights that need more than one domain.
///
/// A page is rarely served from a single host: Instagram pulls CSS, JS and
/// images from `cdninstagram.com` and `fbcdn.net`, TikTok from its CDN hosts,
/// Discord from `discordapp.net`. Whitelisting only the "main" domain leaves the
/// page without its assets, and it looks like the site does not open at all.
pub const SITE_GROUPS: &[(&str, &[&str])] = &[
    (
        "Instagram",
        &["instagram.com", "cdninstagram.com", "fbcdn.net"],
    ),
    (
        "TikTok",
        &[
            "tiktok.com",
            "tiktokcdn.com",
            "tiktokv.com",
            "byteoversea.com",
            "ibytedtos.com",
        ],
    ),
    (
        "Discord",
        &[
            "discord.com",
            "discord.gg",
            "discordapp.com",
            "discordapp.net",
            "discord.media",
        ],
    ),
    ("Facebook", &["facebook.com", "fbcdn.net", "fb.com"]),
    ("X (Twitter)", &["x.com", "twitter.com", "twimg.com"]),
    (
        "YouTube",
        &[
            "youtube.com",
            "youtu.be",
            "ytimg.com",
            "googlevideo.com",
            "ggpht.com",
        ],
    ),
    (
        "Rutracker",
        &["rutracker.org", "rutracker.cc", "rutracker.net"],
    ),
    (
        "ChatGPT",
        &[
            "chatgpt.com",
            "openai.com",
            "oaistatic.com",
            "oaiusercontent.com",
        ],
    ),
    ("BBC", &["bbc.com", "bbc.co.uk", "bbci.co.uk"]),
];

/// Ready-made service bundles: one `geosite:` category each, so a service can be
/// added without listing every CDN domain it happens to use.
const SITE_BUNDLES: &[(&str, &str)] = &[
    ("Instagram", "meta"),
    ("Discord", "discord"),
    ("TikTok", "tiktok"),
    ("YouTube", "youtube"),
    ("Twitter / X", "twitter"),
    ("Facebook", "facebook"),
    ("ChatGPT", "openai"),
    ("Rutracker", "rutracker"),
    ("Telegram", "telegram"),
    ("WhatsApp", "whatsapp"),
    ("Reddit", "reddit"),
    ("Spotify", "spotify"),
    ("LinkedIn", "linkedin"),
];

#[derive(Debug, Clone, Serialize)]
pub struct SiteBundle {
    pub name: String,
    pub category: String,
    pub domains: usize,
    /// False until the domain lists are downloaded and contain the category.
    pub available: bool,
    /// What the proxy cannot carry for this service, if anything.
    pub note: Option<String>,
}

pub fn site_bundles() -> Vec<SiteBundle> {
    let index = load_index();
    SITE_BUNDLES
        .iter()
        .map(|(name, code)| {
            let info = index
                .as_ref()
                .and_then(|index| index.get(code))
                .map(|category| category.domains);
            SiteBundle {
                name: (*name).to_string(),
                category: (*code).to_string(),
                domains: info.unwrap_or(0),
                available: info.is_some(),
                note: bundle_note(code).map(str::to_string),
            }
        })
        .collect()
}

/// Some traffic of a service never reaches the proxy: Discord voice is raw UDP
/// to an address the client got from the API, and the Windows system proxy only
/// carries TCP. Zapret handles exactly that case, so the app points at it.
fn bundle_note(category: &str) -> Option<&'static str> {
    match category {
        "discord" => Some(
            "Голос Discord идёт по UDP мимо прокси: для звонков и голосовых каналов нужен \
             включённый zapret. Переписка при этом работает через VPN.",
        ),
        _ => None,
    }
}

/// Turns a hand-typed site into the form Xray expects.
///
/// Users paste `https://example.com/path`, `example.com:443`, `www.example.com`
/// or a bare domain; only the host survives. `www.` is dropped on purpose:
/// Xray's `domain:` matcher already covers the bare host *and* its subdomains,
/// while `domain:www.example.com` would cover only `www.` — and a browser that
/// opens `example.com` first would then leave the tunnel and get blocked.
/// An already prefixed value (`domain:`, `full:`, `regexp:`) is kept as is so
/// power users can use Xray's own matchers.
pub fn normalize_site(value: &str) -> Option<String> {
    let raw = value.trim();
    if raw.is_empty() {
        return None;
    }
    // Xray's own matchers: `full:`/`regexp:` are kept verbatim, `geosite:` is a
    // category from the downloaded domain lists.
    for prefix in ["full:", "regexp:", "geosite:"] {
        if let Some(rest) = raw.strip_prefix(prefix) {
            let rest = rest.trim();
            if rest.is_empty() {
                return None;
            }
            if prefix == "geosite:" {
                let code = rest.to_ascii_lowercase();
                let valid = code
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '!'));
                return valid.then(|| format!("geosite:{code}"));
            }
            return Some(format!("{prefix}{rest}"));
        }
    }
    // A stored `domain:www.example.com` (saved by an older build) must be
    // cleaned too, so the prefix is dropped and re-applied later.
    let raw = raw.strip_prefix("domain:").unwrap_or(raw);
    let without_scheme = raw
        .trim_start_matches("https://")
        .trim_start_matches("http://");
    let host = without_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .trim();
    let host = host.rsplit_once(':').map_or(host, |(left, right)| {
        if right.chars().all(|c| c.is_ascii_digit()) {
            left
        } else {
            host
        }
    });
    let host = host
        .to_ascii_lowercase()
        .trim_start_matches("*.")
        .trim_start_matches("www.")
        .trim_end_matches('.')
        .to_string();
    if host.is_empty() || !host.contains('.') || host.contains(' ') {
        return None;
    }
    Some(format!("domain:{host}"))
}

/// Where the whitelisted traffic has to go.
///
/// Most providers ship a balancer that picks a working outbound (`auto-sni` in
/// the subscription used here), but a plain config has none. Falling back to the
/// `proxy` outbound keeps a different provider from failing to start with
/// "unknown balancer".
fn proxy_target(cfg: &Value) -> (String, String) {
    if let Some(tag) = cfg
        .pointer("/routing/balancers/0/tag")
        .and_then(Value::as_str)
        .filter(|tag| !tag.is_empty())
    {
        return ("balancerTag".into(), tag.to_string());
    }
    let tagged = cfg
        .get("outbounds")
        .and_then(Value::as_array)
        .and_then(|outbounds| {
            outbounds
                .iter()
                .find(|o| o.get("tag").and_then(Value::as_str) == Some("proxy"))
                .or_else(|| {
                    outbounds
                        .iter()
                        .find(|o| o.get("protocol").and_then(Value::as_str) != Some("freedom"))
                })
        })
        .and_then(|o| o.get("tag"))
        .and_then(Value::as_str)
        .unwrap_or("proxy");
    ("outboundTag".into(), tagged.to_string())
}

/// Whitelist routing.
///
/// Replaces the provider's policy (which tunnels a long list of social networks
/// and keeps RU domains direct) with an explicit one: only `proxy_sites` and
/// Telegram leave through the tunnel, everything else is direct.
pub fn build_rules(
    proxy_sites: &[String],
    telegram_vpn: bool,
    target: (&str, &str),
    direct: &str,
) -> Value {
    let list = |items: &[&str]| Value::Array(items.iter().map(|item| Value::from(*item)).collect());
    let with_route = |extra: Value| {
        let mut rule = extra;
        rule[target.0] = Value::from(target.1);
        rule
    };
    let mut rules = vec![
        json!({ "ip": list(DIRECT_CIDRS), "outboundTag": direct }),
        json!({ "ip": ["77.88.8.8"], "outboundTag": direct }),
    ];
    if telegram_vpn {
        rules.push(with_route(json!({ "ip": list(TELEGRAM_CIDRS) })));
    }
    let domains: Vec<Value> = proxy_sites
        .iter()
        .filter_map(|site| normalize_site(site))
        .map(Value::from)
        .collect();
    if !domains.is_empty() {
        rules.push(with_route(json!({ "domain": domains })));
    }
    // Nothing else gets out through the tunnel.
    rules.push(json!({ "network": "tcp,udp", "outboundTag": direct }));
    Value::Array(rules)
}

/// Tag of the outbound that sends traffic straight out.
///
/// A hardcoded `direct` breaks on subscriptions that name it differently:
/// Xray only logs a warning and falls back to the first outbound, which is the
/// tunnel — the whitelist would silently turn into "everything through VPN".
fn direct_tag(value: &Value) -> Option<String> {
    let outbounds = value.get("outbounds").and_then(Value::as_array)?;
    if outbounds
        .iter()
        .any(|outbound| outbound.get("tag").and_then(Value::as_str) == Some("direct"))
    {
        return Some("direct".into());
    }
    outbounds
        .iter()
        .find(|outbound| {
            outbound.get("protocol").and_then(Value::as_str) == Some("freedom")
                && outbound.get("tag").and_then(Value::as_str).is_some()
        })
        .and_then(|outbound| outbound.get("tag").and_then(Value::as_str))
        .map(str::to_string)
}

/// Ports the config already listens on, so the Stats API never takes one of them.
fn stats_reserved_ports(value: &Value) -> Vec<u16> {
    value
        .get("inbounds")
        .and_then(Value::as_array)
        .map(|inbounds| {
            inbounds
                .iter()
                .filter_map(|inbound| inbound.get("port").and_then(Value::as_u64))
                .filter_map(|port| u16::try_from(port).ok())
                .collect()
        })
        .unwrap_or_default()
}

/// A free loopback port for the local Stats API.
///
/// The number comes from the OS, not from this code: Windows reserves whole port
/// ranges for Hyper-V, Docker and WSL (`netsh interface ipv4 show
/// excludedportrange`), and a listener inside such a range fails with
/// `WSAEACCES` — that is what killed the core right after start. An ephemeral
/// bind never lands there, and the probe also rules out a number that another
/// application is already listening on.
fn pick_stats_port(reserved: &[u16]) -> Option<u16> {
    for _ in 0..8 {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).ok()?;
        let port = listener.local_addr().ok()?.port();
        drop(listener);
        if port >= 1024 && !reserved.contains(&port) {
            return Some(port);
        }
    }
    None
}

fn write_config(app: &AppHandle, index: usize) -> Result<PathBuf, String> {
    let list = ensure_profiles(app)?;
    let cfg = list
        .get(index)
        .ok_or_else(|| format!("Профиль {index} не найден в подписке."))?;
    let ports = load_cfg(app);
    let mut value = cfg.clone();

    if let Some(inbounds) = value.get_mut("inbounds").and_then(Value::as_array_mut) {
        for inbound in inbounds.iter_mut() {
            let protocol = inbound
                .get("protocol")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let port = match protocol.as_str() {
                "socks" => ports.socks_port,
                "http" => ports.http_port,
                _ => continue,
            };
            inbound["port"] = Value::from(port);
            inbound["listen"] = Value::from("127.0.0.1");
        }
    }

    // A `geosite:` rule without the file stops the core from starting, so the
    // check happens here, where the user still gets a readable reason.
    let uses_geosite = ports
        .proxy_sites
        .iter()
        .filter_map(|site| normalize_site(site))
        .any(|site| site.starts_with("geosite:"));
    if uses_geosite && !geosite_path().exists() {
        return Err(
            "В списке есть наборы, но базы доменов не загружены. Нажмите «Обновить базы».".into(),
        );
    }

    // Stats API: live counters for the UI. The port is taken from the OS on
    // every start, because a fixed number can sit inside a range Windows has
    // reserved for Hyper-V/Docker/WSL and the core then cannot bind at all.
    let reserved = stats_reserved_ports(&value);
    let Some(stats_port) = pick_stats_port(&reserved) else {
        return Err("Не удалось подобрать свободный порт для служебного API статистики.".into());
    };
    value["stats"] = json!({});
    if !value.get("policy").map(Value::is_object).unwrap_or(false) {
        value["policy"] = json!({});
    }
    if let Some(policy) = value.get_mut("policy").and_then(Value::as_object_mut) {
        let system = policy.entry("system").or_insert_with(|| json!({}));
        if let Some(system) = system.as_object_mut() {
            system.insert("statsInboundUplink".into(), Value::Bool(true));
            system.insert("statsInboundDownlink".into(), Value::Bool(true));
            system.insert("statsOutboundUplink".into(), Value::Bool(true));
            system.insert("statsOutboundDownlink".into(), Value::Bool(true));
        }
    }
    value["api"] = json!({ "tag": "api", "services": ["StatsService"] });
    if let Some(inbounds) = value.get_mut("inbounds").and_then(Value::as_array_mut) {
        inbounds.retain(|inbound| inbound.get("tag").and_then(Value::as_str) != Some("api"));
        inbounds.push(json!({
            "tag": "api",
            "listen": "127.0.0.1",
            "port": stats_port,
            "protocol": "dokodemo-door",
            "settings": { "address": "127.0.0.1" }
        }));
    }
    STATS_PORT.store(stats_port, Ordering::Relaxed);

    // The routing rules are the "which sites go through the tunnel" policy, so
    // they are replaced by our whitelist instead of the provider's list.
    let (kind, tag) = proxy_target(&value);
    let Some(direct) = direct_tag(&value) else {
        return Err(
            "В подписке нет outbound'а для прямого трафика — белый список работать не будет."
                .into(),
        );
    };
    // A provider without routing (or with a routing script) would ignore our
    // rules entirely; both cases are normalised here.
    if !value.get("routing").map(Value::is_object).unwrap_or(false) {
        value["routing"] = json!({});
    }
    if let Some(routing) = value.get_mut("routing").and_then(Value::as_object_mut) {
        routing.remove("script");
        let mut rules = build_rules(
            &ports.proxy_sites,
            ports.telegram_vpn,
            (&kind, &tag),
            &direct,
        );
        if let Some(list) = rules.as_array_mut() {
            // The Stats API handler must never fall through to the whitelist.
            list.insert(
                0,
                json!({ "type": "field", "inboundTag": ["api"], "outboundTag": "api" }),
            );
        }
        routing.insert("rules".into(), rules);
        // `AsIs`: the domain is already known from the HTTP/SOCKS request, and
        // `IPOnDemand` resolved it again for every new host before routing.
        routing.insert("domainStrategy".into(), Value::from("AsIs"));
    }

    let path = config_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    // Xray rejects a UTF-8 BOM, so the file is written as plain bytes.
    let text = serde_json::to_vec(&value).map_err(|e| e.to_string())?;
    fs::write(&path, text).map_err(|e| format!("Не удалось записать конфиг ядра: {e}"))?;
    Ok(path)
}

// ---------- logs ----------

fn push_log(app: &AppHandle, line: String) {
    let state = app.state::<AppState>();
    {
        let mut logs = lock(&state.xray.logs);
        if logs.len() >= LOG_LINES {
            logs.pop_front();
        }
        logs.push_back(line.clone());
    }
    append_log_file(&line);
    let _ = app.emit("xray-log", &line);
}

fn append_log_file(line: &str) {
    let path = dir().join("xray.log");
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if fs::metadata(&path)
        .map(|m| m.len() > LOG_MAX_BYTES)
        .unwrap_or(false)
    {
        let _ = fs::remove_file(path.with_extension("log.1"));
        let _ = fs::rename(&path, path.with_extension("log.1"));
    }
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(file, "{line}");
    }
}

fn spawn_reader(app: AppHandle, stream: impl Read + Send + 'static) {
    std::thread::spawn(move || {
        let reader = BufReader::new(stream);
        for line in reader.lines().map_while(Result::ok) {
            push_log(&app, line);
        }
    });
}

pub fn logs(app: &AppHandle) -> Vec<String> {
    let state = app.state::<AppState>();
    let logs = lock(&state.xray.logs);
    logs.iter().cloned().collect()
}

fn log_tail(app: &AppHandle, count: usize) -> String {
    let state = app.state::<AppState>();
    let logs = lock(&state.xray.logs);
    let start = logs.len().saturating_sub(count);
    logs.iter()
        .skip(start)
        .cloned()
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------- process ----------

/// What happened to a loopback port when we tried to take it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PortState {
    Free,
    /// Another socket holds it.
    Busy,
    /// Windows does not allow the bind at all: the port sits inside a range
    /// reserved for Hyper-V, Docker or WSL (`WSAEACCES`, 10013).
    Reserved,
}

fn port_state(port: u16) -> PortState {
    match std::net::TcpListener::bind(("127.0.0.1", port)) {
        Ok(_) => PortState::Free,
        Err(error) => match error.raw_os_error() {
            // WSAEACCES: the bind is forbidden by policy, not by a listener.
            Some(10013) => PortState::Reserved,
            _ => PortState::Busy,
        },
    }
}

/// Readable reason for a port the tunnel cannot have.
fn port_hint(port: u16, state: PortState) -> String {
    if state == PortState::Reserved {
        return format!(
            "Порт {port} недоступен: его зарезервировала Windows (Hyper-V, Docker или WSL). \
             Выберите другой порт в настройках VPN."
        );
    }
    match port_owner(port) {
        // Never kill by image name: another client's xray.exe may be running.
        Some(pid) => format!(
            "Порт {port} занят программой (PID {pid}). Закройте её или выберите другой порт."
        ),
        None => {
            format!("Порт {port} занят другой программой. Закройте её или выберите другой порт.")
        }
    }
}

pub fn validate_port(port: u16) -> Result<u16, String> {
    if (1024..=65535).contains(&port) {
        Ok(port)
    } else {
        Err("Порт должен быть в диапазоне 1024–65535.".into())
    }
}

/// PID listening on a loopback port, when netstat can tell.
fn port_owner(port: u16) -> Option<u32> {
    let output = sys::command("netstat.exe").args(["-ano"]).output().ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let local = format!("127.0.0.1:{port}");
    text.lines()
        .filter(|line| line.contains("LISTENING") && line.contains(&local))
        .filter_map(|line| line.split_whitespace().last())
        .find_map(|pid| pid.parse().ok())
}

pub fn start(app: &AppHandle) -> Result<(), String> {
    let state = app.state::<AppState>();
    let _guard = lock(&state.xray.op);
    // A manual start begins a fresh restart budget.
    lock(&state.xray.restarts).reset();
    start_locked(app)
}

pub fn stop(app: &AppHandle) -> Result<(), String> {
    let state = app.state::<AppState>();
    let _guard = lock(&state.xray.op);
    lock(&state.xray.restarts).reset();
    stop_locked(app)
}

pub fn restart(app: &AppHandle) -> Result<(), String> {
    let state = app.state::<AppState>();
    let _guard = lock(&state.xray.op);
    lock(&state.xray.restarts).reset();
    stop_locked(app)?;
    std::thread::sleep(Duration::from_millis(300));
    start_locked(app)
}

fn start_locked(app: &AppHandle) -> Result<(), String> {
    if sys::session_ending() {
        return Err("Windows завершает сеанс — VPN запустится при следующем входе.".into());
    }
    {
        let state = app.state::<AppState>();
        if lock(&state.xray.child).is_some() {
            return Ok(());
        }
    }
    ensure_core_locked(app).map_err(|error| fail_start(app, error))?;

    let cfg = load_cfg(app);
    let socks = port_state(cfg.socks_port);
    let http = port_state(cfg.http_port);
    if socks != PortState::Free || http != PortState::Free {
        let (busy, state) = if socks != PortState::Free {
            (cfg.socks_port, socks)
        } else {
            (cfg.http_port, http)
        };
        return Err(fail_start(app, port_hint(busy, state)));
    }

    set_status(app, |s| {
        s.state = XrayState::Starting;
        s.pid = None;
        s.last_error = None;
    });

    // The OS reservation can change between the probe above and the core's own
    // `listen`, and another process can grab the Stats port in that window. One
    // retry with a freshly chosen number is cheaper than sending the user to
    // look at ports, so the start is attempted twice.
    let mut message = String::new();
    for attempt in 1..=START_ATTEMPTS {
        let config_file = match write_config(app, cfg.selected) {
            Ok(path) => path,
            Err(error) => return Err(fail_start(app, error)),
        };
        let (pid, exited) = match launch_core(app, &config_file) {
            Ok(result) => result,
            Err(error) => return Err(fail_start(app, error)),
        };
        let Some(reason) = exited else {
            finish_start(app, &cfg, pid);
            return Ok(());
        };
        // The stderr reader is another thread: give it a moment so a bind error
        // is in the tail before the retry decision is made.
        std::thread::sleep(Duration::from_millis(150));
        let tail = log_tail(app, 3);
        message = if tail.is_empty() {
            format!("Xray завершился сразу после запуска ({reason}).")
        } else {
            format!("Xray завершился сразу после запуска ({reason}). {tail}")
        };
        if attempt < START_ATTEMPTS && mentions_bind_failure(&tail) {
            push_log(app, format!("Служебный порт занят — пробую другой. {tail}"));
            continue;
        }
        break;
    }
    Err(fail_start(app, message))
}

/// Reports a start failure: status for the page, line for the log on disk.
fn fail_start(app: &AppHandle, message: impl Into<String>) -> String {
    let message = message.into();
    push_log(app, message.clone());
    mark_failed(app, message)
}

/// Starts the core on an already written config and waits out the grace period.
///
/// Returns the pid and the exit reason when the process died within
/// [`START_GRACE`]: that is how a bind failure or a broken config looks.
fn launch_core(app: &AppHandle, config_file: &Path) -> Result<(u32, Option<String>), String> {
    let mut cmd = Command::new(binary_path());
    cmd.arg("-c")
        .arg(config_file)
        .current_dir(dir())
        // Xray looks for geosite.dat next to its executable; pin the resource
        // directory to ours so a moved binary still finds the lists.
        .env("XRAY_LOCATION_ASSET", dir())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    sys::hidden(&mut cmd);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Не удалось запустить Xray: {e}"))?;
    let pid = child.id();
    crate::job::adopt(&child);
    if let Some(stdout) = child.stdout.take() {
        spawn_reader(app.clone(), stdout);
    }
    if let Some(stderr) = child.stderr.take() {
        spawn_reader(app.clone(), stderr);
    }
    {
        let state = app.state::<AppState>();
        *lock(&state.xray.child) = Some(child);
    }

    std::thread::sleep(START_GRACE);
    let exited = {
        let state = app.state::<AppState>();
        let mut guard = lock(&state.xray.child);
        match guard.as_mut() {
            Some(child) => match child.try_wait() {
                Ok(Some(code)) => Some(format!("код {code}")),
                _ => None,
            },
            None => Some("процесс не запустился".to_string()),
        }
    };
    if exited.is_some() {
        let state = app.state::<AppState>();
        *lock(&state.xray.child) = None;
    }
    Ok((pid, exited))
}

/// Whether a short exit looks like a port the core was not allowed to bind.
fn mentions_bind_failure(tail: &str) -> bool {
    tail.contains("failed to listen") || tail.contains("bind:")
}

/// Marks a successful start: status, remembered session, system proxy, watcher.
fn finish_start(app: &AppHandle, cfg: &config::XrayConfig, pid: u32) {
    let state = app.state::<AppState>();
    state.xray.desired.store(true, Ordering::SeqCst);
    set_status(app, |s| {
        s.state = XrayState::Running;
        s.pid = Some(pid);
        s.last_error = None;
    });
    // Remember the state so the next launch can restore it.
    let _ = save_cfg(app, |cfg| cfg.session_running = true);
    // Browsers follow the same whitelist through the HTTP inbound.
    if cfg.system_proxy {
        let ports = own_ports(cfg);
        if let Err(error) = apply_system_proxy(cfg.http_port, &ports) {
            push_log(app, format!("Системный прокси не применён: {error}"));
        }
    }
    spawn_watcher(app.clone(), pid);
    spawn_proxy_guard(app.clone());
}

fn spawn_watcher(app: AppHandle, pid: u32) {
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(2));
        let exited = {
            let state = app.state::<AppState>();
            let mut guard = lock(&state.xray.child);
            match guard.as_mut() {
                Some(child) if child.id() == pid => match child.try_wait() {
                    Ok(Some(status)) => {
                        guard.take();
                        Some(status.to_string())
                    }
                    _ => None,
                },
                _ => return,
            }
        };
        let Some(code) = exited else {
            continue;
        };
        let tail = log_tail(&app, 3);
        let message = if tail.is_empty() {
            format!("Xray завершился неожиданно ({code}).")
        } else {
            format!("Xray завершился неожиданно ({code}). {tail}")
        };
        // The inbound is gone: a leftover WinINET proxy would break every browser.
        // Bumping the generation retires the guard of this tunnel.
        PROXY_GUARD.fetch_add(1, Ordering::SeqCst);
        restore_system_proxy(&app);
        set_status(&app, |s| s.system_proxy = false);
        push_log(&app, format!("supervisor: {message}"));
        recover(&app, &message);
        return;
    });
}

/// Brings the core back after an unexpected exit, following [`RestartPolicy`].
///
/// A VPN that stays silently off until the user notices is the worst failure
/// mode of this app, so the watcher does not stop at "failed": it waits out the
/// backoff and starts the core again. A manual stop, the end of the Windows
/// session or a spent budget ends the loop.
fn recover(app: &AppHandle, reason: &str) {
    let state = app.state::<AppState>();
    // Another watch may be finishing its own recovery right now; its last act is
    // clearing the flag, so a death seen in that gap must not be dropped: wait
    // for the slot to free up and take over.
    if !take_recovery(&state) {
        return;
    }

    let mut cause = reason.to_string();
    loop {
        if sys::session_ending() {
            mark_failed(
                app,
                "Windows завершает сеанс — VPN запустится при следующем входе.",
            );
            break;
        }
        // A manual stop during the backoff cancels the restart.
        if !state.xray.desired.load(Ordering::SeqCst) {
            break;
        }

        // The guard is dropped before the decision is acted upon: `give_up`
        // and `start_locked` touch other locks.
        let decision = lock(&state.xray.restarts).next_attempt(now_secs());
        let (attempt, delay) = match decision {
            RestartDecision::GiveUp { attempts } => {
                give_up(app, attempts, &cause);
                break;
            }
            RestartDecision::Retry { attempt, delay } => (attempt, delay),
        };

        mark_restarting(app, attempt, delay, &cause);
        if !sleep_unless_stopped(app, delay) {
            break;
        }

        let running = {
            let _guard = lock(&state.xray.op);
            if !state.xray.desired.load(Ordering::SeqCst) || lock(&state.xray.child).is_some() {
                break;
            }
            match start_locked(app) {
                Ok(()) => true,
                Err(error) => {
                    cause = error;
                    false
                }
            }
        };

        if running {
            push_log(
                app,
                format!(
                    "supervisor: VPN снова работает (попытка {attempt} из {}).",
                    RESTART_DELAYS_SECS.len()
                ),
            );
            break;
        }
    }

    state.xray.recovering.store(false, Ordering::SeqCst);
}

/// Status while the supervisor waits out the backoff: `starting`, never
/// `error`, so the page shows a reconnect instead of a dead switch.
fn mark_restarting(app: &AppHandle, attempt: u32, delay: Duration, cause: &str) {
    let message = format!(
        "VPN перезапускается (попытка {attempt} из {}), через {} с. {cause}",
        RESTART_DELAYS_SECS.len(),
        delay.as_secs()
    );
    set_status(app, |s| {
        s.state = XrayState::Starting;
        s.pid = None;
        s.last_error = Some(message.clone());
    });
    push_log(app, format!("supervisor: {message}"));
}

/// The budget is spent: say why in plain language and stop trying.
///
/// `session_running` stays set on purpose: the port reservation may change
/// after a reboot, so the next app start still tries to bring the tunnel back.
fn give_up(app: &AppHandle, attempts: u32, cause: &str) {
    let state = app.state::<AppState>();
    state.xray.desired.store(false, Ordering::SeqCst);
    let message = format!("VPN не запускается после {attempts} попыток. {cause}");
    push_log(app, format!("supervisor: {message}"));
    mark_failed(app, message);
}

/// Waits `delay` in small steps so a manual stop during the backoff is instant.
fn sleep_unless_stopped(app: &AppHandle, delay: Duration) -> bool {
    let state = app.state::<AppState>();
    let step = Duration::from_millis(200);
    let mut left = delay;
    while left > Duration::ZERO {
        let slice = left.min(step);
        std::thread::sleep(slice);
        left -= slice;
        if !state.xray.desired.load(Ordering::SeqCst) || sys::session_ending() {
            return false;
        }
    }
    true
}

/// Takes the single recovery slot, waiting out a loop that is just finishing.
fn take_recovery(state: &AppState) -> bool {
    for _ in 0..20 {
        if !state.xray.recovering.swap(true, Ordering::SeqCst) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

/// Keeps the Windows system proxy pointed at us while the tunnel is up.
///
/// Some tools rewrite the WinINET settings on boot or on update; the browsers
/// then silently stop using the tunnel. The guard re-applies our proxy once per
/// half a minute and gives up after three failures in a row.
fn spawn_proxy_guard(app: AppHandle) {
    // A new guard retires the previous one: it checks its generation after
    // every sleep and leaves without touching the shared value.
    let generation = PROXY_GUARD.fetch_add(1, Ordering::SeqCst) + 1;
    std::thread::spawn(move || {
        let alive = || PROXY_GUARD.load(Ordering::SeqCst) == generation;
        let mut failures = 0u8;
        let mut restored = false;
        while alive() {
            std::thread::sleep(Duration::from_secs(30));
            if !alive() {
                return;
            }
            let running = {
                let state = app.state::<AppState>();
                let status = lock(&state.xray.status);
                status.state == XrayState::Running
            };
            let cfg = load_cfg(&app);
            if !running || !cfg.system_proxy {
                failures = 0;
                continue;
            }
            if proxy_points_at(cfg.http_port) {
                failures = 0;
                continue;
            }
            let ports = own_ports(&cfg);
            if apply_system_proxy(cfg.http_port, &ports).is_ok() {
                failures = 0;
                if !restored {
                    restored = true;
                    let _ = app.emit(
                        "proxy-guard-restored",
                        "Системный прокси возвращён: его сняло другое приложение.",
                    );
                }
                continue;
            }
            failures += 1;
            if failures >= 3 {
                let _ = app.emit(
                    "proxy-guard",
                    "Системный прокси снят другим приложением. Включите «VPN для сайтов» заново.",
                );
                return;
            }
        }
    });
}

fn stop_locked(app: &AppHandle) -> Result<(), String> {
    // Retire the guard: a pending re-apply must not outlive the tunnel.
    PROXY_GUARD.fetch_add(1, Ordering::SeqCst);
    {
        // The user asked for "off": a pending recovery must not bring it back.
        let state = app.state::<AppState>();
        state.xray.desired.store(false, Ordering::SeqCst);
    }
    let _ = save_cfg(app, |cfg| cfg.session_running = false);
    let taken = {
        let state = app.state::<AppState>();
        let mut guard = lock(&state.xray.child);
        guard.take()
    };
    let Some(mut child) = taken else {
        set_status(app, |s| {
            s.state = if binary_path().exists() {
                XrayState::Stopped
            } else {
                XrayState::NotInstalled
            };
            s.pid = None;
        });
        return Ok(());
    };
    set_status(app, |s| s.state = XrayState::Stopping);
    let pid = child.id();
    let _ = sys::command("taskkill.exe")
        .args(["/F", "/T", "/PID", &pid.to_string()])
        .status();
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if matches!(child.try_wait(), Ok(Some(_))) {
            break;
        }
        std::thread::sleep(Duration::from_millis(80));
    }
    let _ = child.kill();
    let _ = child.wait();
    // The HTTP inbound is gone, so a leftover system proxy would break browsers.
    restore_system_proxy(app);
    set_status(app, |s| {
        s.state = XrayState::Stopped;
        s.pid = None;
        s.system_proxy = false;
    });
    Ok(())
}

pub fn stop_on_exit(app: &AppHandle) {
    // Retire the guard first: its pending re-apply must not race the restore
    // and leave WinINET pointing at a tunnel that is about to exit.
    PROXY_GUARD.fetch_add(1, Ordering::SeqCst);
    // Restore WinINET even when the core was already stopped: a crash during
    // shutdown must not leave the machine pointed at a dead local proxy.
    restore_system_proxy(app);
    let taken = {
        let state = app.state::<AppState>();
        state.xray.desired.store(false, Ordering::SeqCst);
        let mut guard = lock(&state.xray.child);
        guard.take()
    };
    if taken.is_none() {
        return;
    }
    crate::job::terminate_all();
}

// ---------- Windows system proxy ----------

const WININET_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Internet Settings";

/// What WinINET had before we touched it, so the user's setup can be restored.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct SystemProxyBackup {
    #[serde(default)]
    proxy_enable: Option<String>,
    #[serde(default)]
    proxy_server: Option<String>,
    #[serde(default)]
    auto_config: Option<String>,
}

fn backup_path() -> PathBuf {
    dir().join("system-proxy-backup.json")
}

fn wininet_read_string(name: &str) -> Option<String> {
    registry::read_string(
        windows_sys::Win32::System::Registry::HKEY_CURRENT_USER,
        WININET_KEY,
        name,
    )
}

fn wininet_read_dword(name: &str) -> Option<u32> {
    registry::read_dword(
        windows_sys::Win32::System::Registry::HKEY_CURRENT_USER,
        WININET_KEY,
        name,
    )
}

fn wininet_write_dword(name: &str, value: u32) -> Result<(), String> {
    registry::write_dword(
        windows_sys::Win32::System::Registry::HKEY_CURRENT_USER,
        WININET_KEY,
        name,
        value,
    )
    .map_err(|e| format!("{name}: {e}"))
}

fn wininet_write_string(name: &str, value: &str) -> Result<(), String> {
    registry::write_string(
        windows_sys::Win32::System::Registry::HKEY_CURRENT_USER,
        WININET_KEY,
        name,
        value,
    )
    .map_err(|e| format!("{name}: {e}"))
}

fn wininet_delete(name: &str) {
    registry::delete_value(
        windows_sys::Win32::System::Registry::HKEY_CURRENT_USER,
        WININET_KEY,
        name,
    );
}

fn system_proxy_active() -> bool {
    wininet_read_dword("ProxyEnable").is_some_and(|value| value != 0)
}

/// Our own value next to the WinINET settings.
///
/// It tells the next run which port was ours even after the port changed: a
/// proxy left behind by a crash must never be mistaken for the user's setup.
const PROXY_MARKER: &str = "SplitlineProxyPort";

fn marked_proxy_port() -> Option<u16> {
    wininet_read_dword(PROXY_MARKER).and_then(|value| u16::try_from(value).ok())
}

fn delete_marker() {
    wininet_delete(PROXY_MARKER);
}

/// True when a WinINET `ProxyServer` value routes through loopback `port`.
///
/// Windows writes `host:port`, and the same value may serve several protocols
/// as `http=host:port;https=host:port`.
fn refers_to_port(server: &str, port: u16) -> bool {
    let direct = format!("127.0.0.1:{port}");
    let named = format!("localhost:{port}");
    server
        .split([';', ','])
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .any(|part| {
            let host = part.rsplit('=').next().unwrap_or(part).trim();
            host.eq_ignore_ascii_case(&direct) || host.eq_ignore_ascii_case(&named)
        })
}

/// True when WinINET points at one of our inbounds — including a leftover from
/// a run that used a different port (recognised by [`PROXY_MARKER`]).
fn is_own_proxy(server: Option<&str>, ports: &[u16]) -> bool {
    let Some(server) = server else {
        return false;
    };
    marked_proxy_port().is_some_and(|port| refers_to_port(server, port))
        || ports.iter().any(|port| refers_to_port(server, *port))
}

/// True when WinINET is enabled and points at our own HTTP inbound.
fn proxy_points_at(port: u16) -> bool {
    system_proxy_active()
        && wininet_read_string("ProxyServer").is_some_and(|value| refers_to_port(&value, port))
}

/// Ports that belong to Splitline even before the current run marks them: the
/// configured inbounds plus the historical defaults. A system proxy pointing at
/// any of them is our leftover, not the user's setup.
const DEFAULT_SOCKS_PORT: u16 = 17808;
const DEFAULT_HTTP_PORT: u16 = 17809;

fn own_ports(cfg: &config::XrayConfig) -> Vec<u16> {
    let mut ports = vec![
        cfg.http_port,
        cfg.socks_port,
        DEFAULT_HTTP_PORT,
        DEFAULT_SOCKS_PORT,
    ];
    ports.sort_unstable();
    ports.dedup();
    ports
}

/// Snapshot of WinINET taken before we point it at our inbound.
///
/// A proxy that already points at our inbound is a leftover of a previous run
/// (a crash, a kill or a shutdown that skipped cleanup), not a user setting.
/// Recording it would make every later restore put the dead port back, so such
/// a leftover is remembered as "no proxy". A PAC set by the user is still kept.
fn capture_backup(
    enable: Option<u32>,
    server: Option<String>,
    auto_config: Option<String>,
    own: bool,
) -> SystemProxyBackup {
    if own {
        return SystemProxyBackup {
            proxy_enable: Some("0".into()),
            proxy_server: None,
            auto_config,
        };
    }
    SystemProxyBackup {
        proxy_enable: enable.map(|value| value.to_string()),
        proxy_server: server,
        auto_config,
    }
}

/// What WinINET should look like after we let go of it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RestorePlan {
    enable: u32,
    server: Option<String>,
    auto_config: Option<String>,
}

/// Settings to write back. Our own inbound is never restored: the tunnel it
/// pointed at is gone by then, so "restoring" it only breaks every browser.
fn restore_plan(backup: &SystemProxyBackup, ports: &[u16], marked: Option<u16>) -> RestorePlan {
    let own = |value: &str| {
        marked.is_some_and(|port| refers_to_port(value, port))
            || ports.iter().any(|port| refers_to_port(value, *port))
    };
    let poisoned = backup.proxy_server.as_deref().is_some_and(own);
    RestorePlan {
        enable: if poisoned {
            0
        } else {
            match backup.proxy_enable.as_deref() {
                Some("0x1") | Some("1") => 1,
                _ => 0,
            }
        },
        server: if poisoned {
            None
        } else {
            backup
                .proxy_server
                .clone()
                .filter(|value| !value.is_empty())
        },
        auto_config: backup.auto_config.clone().filter(|value| !value.is_empty()),
    }
}

/// Writes the backup atomically: a half-written file must never make the next
/// run forget the user's settings.
fn write_backup(backup: &SystemProxyBackup) -> Result<(), String> {
    fs::create_dir_all(dir()).map_err(|e| e.to_string())?;
    let text = serde_json::to_string(backup).map_err(|e| e.to_string())?;
    let path = backup_path();
    let temporary = path.with_extension("json.tmp");
    fs::write(&temporary, text)
        .map_err(|e| format!("Не удалось сохранить настройки прокси перед изменением: {e}"))?;
    if let Err(error) = fs::rename(&temporary, &path) {
        let _ = fs::remove_file(&temporary);
        return Err(format!(
            "Не удалось сохранить настройки прокси перед изменением: {error}"
        ));
    }
    Ok(())
}

/// Points WinINET at the local HTTP inbound.
///
/// PAC is removed while we are in charge: when `AutoConfigURL` is set, Windows
/// ignores `ProxyServer`, and the user would silently keep the old rules.
pub fn apply_system_proxy(port: u16, own: &[u16]) -> Result<(), String> {
    if !backup_path().exists() {
        let enable = wininet_read_dword("ProxyEnable");
        let server = wininet_read_string("ProxyServer");
        let own = enable.is_some_and(|value| value != 0) && is_own_proxy(server.as_deref(), own);
        let backup = capture_backup(enable, server, wininet_read_string("AutoConfigURL"), own);
        // Without a backup the original settings cannot be restored, so never
        // touch the registry until it is safely on disk.
        write_backup(&backup)?;
    }
    wininet_write_dword("ProxyEnable", 1)?;
    wininet_write_string("ProxyServer", &format!("127.0.0.1:{port}"))?;
    wininet_delete("AutoConfigURL");
    // Best effort: the backup above is what keeps the settings recoverable.
    let _ = wininet_write_dword(PROXY_MARKER, u32::from(port));
    Ok(())
}

/// Turns off a proxy that points at a tunnel which is not running any more.
///
/// A backup from an older run may be missing or unreadable; leaving WinINET on
/// a dead loopback port takes every browser offline.
fn clear_stale_system_proxy(ports: &[u16]) {
    if !system_proxy_active() || !is_own_proxy(wininet_read_string("ProxyServer").as_deref(), ports)
    {
        // The marker describes our proxy only; a disabled or foreign one means
        // it outlived its purpose.
        delete_marker();
        return;
    }
    match wininet_write_dword("ProxyEnable", 0) {
        Ok(()) => {
            wininet_delete("ProxyServer");
            delete_marker();
            append_log_file("Системный прокси указывал на выключенный туннель — выключен.");
        }
        Err(error) => append_log_file(&format!(
            "Не удалось выключить устаревший системный прокси: {error}"
        )),
    }
}

/// Puts the previous WinINET settings back. Safe to call when nothing was set.
pub fn restore_system_proxy(app: &AppHandle) {
    let cfg = load_cfg(app);
    let ports = own_ports(&cfg);
    let Ok(text) = fs::read_to_string(backup_path()) else {
        clear_stale_system_proxy(&ports);
        return;
    };
    let Ok(backup) = serde_json::from_str::<SystemProxyBackup>(&text) else {
        let _ = fs::remove_file(backup_path());
        clear_stale_system_proxy(&ports);
        return;
    };
    let plan = restore_plan(&backup, &ports, marked_proxy_port());
    let mut errors: Vec<String> = Vec::new();
    let mut apply = |result: Result<(), String>| {
        if let Err(error) = result {
            errors.push(error);
        }
    };
    apply(wininet_write_dword("ProxyEnable", plan.enable));
    match plan.server.as_deref() {
        Some(server) => {
            apply(wininet_write_string("ProxyServer", server));
        }
        None => wininet_delete("ProxyServer"),
    }
    match plan.auto_config.as_deref() {
        Some(pac) => {
            apply(wininet_write_string("AutoConfigURL", pac));
        }
        None => wininet_delete("AutoConfigURL"),
    }
    if errors.is_empty() {
        let _ = fs::remove_file(backup_path());
        delete_marker();
    } else {
        // Keep the backup: the next start or exit will retry with it.
        append_log_file(&format!(
            "Не удалось восстановить системный прокси: {}",
            errors.join("; ")
        ));
    }
}

pub fn system_proxy_enabled() -> bool {
    backup_path().exists() && system_proxy_active()
}

// ---------- settings ----------

pub fn update_settings(
    app: &AppHandle,
    patch: impl FnOnce(&mut config::XrayConfig),
) -> Result<(), String> {
    let state = app.state::<AppState>();
    let _guard = lock(&state.xray.op);
    save_cfg(app, patch)?;
    if status(app).state == XrayState::Running {
        // `stop_locked` restores WinINET before the inbound disappears and
        // `start_locked` applies it again, so browsers never point at a dead
        // port while the core is restarting.
        stop_locked(app)?;
        std::thread::sleep(Duration::from_millis(300));
        start_locked(app)?;
    }
    Ok(())
}

/// Saves a setting that the running core does not read (autostart, UI flags).
///
/// Restarting the tunnel for these dropped every connection for nothing.
pub fn update_settings_hot(
    app: &AppHandle,
    patch: impl FnOnce(&mut config::XrayConfig),
) -> Result<(), String> {
    let state = app.state::<AppState>();
    let _guard = lock(&state.xray.op);
    save_cfg(app, patch)
}

pub fn select_profile(app: &AppHandle, index: usize) -> Result<(), String> {
    let list = ensure_profiles(app)?;
    if index >= list.len() {
        return Err(format!("Профиль {index} не найден."));
    }
    update_settings(app, move |cfg| cfg.selected = index)
}

/// Replaces the whitelist of sites that go through the tunnel.
///
/// Values are normalised here (a pasted URL becomes a bare domain) so the same
/// list can be compared and rendered without surprises.
pub fn set_proxy_sites(app: &AppHandle, sites: Vec<String>) -> Result<Vec<String>, String> {
    let mut cleaned: Vec<String> = Vec::new();
    for raw in sites {
        if let Some(site) = normalize_site(&raw) {
            if let Some(code) = site.strip_prefix("geosite:") {
                check_category(code)?;
            }
            if !cleaned
                .iter()
                .any(|known| known.eq_ignore_ascii_case(&site))
            {
                cleaned.push(site);
            }
        }
    }
    let saved = cleaned.clone();
    update_settings(app, move |cfg| cfg.proxy_sites = cleaned)?;
    Ok(saved)
}

/// Routes Telegram through the tunnel or leaves it direct.
///
/// A running tunnel is restarted so the routing table follows the switch;
/// Telegram keeps using its local SOCKS proxy either way.
pub fn set_telegram_vpn(app: &AppHandle, enabled: bool) -> Result<(), String> {
    update_settings(app, move |cfg| cfg.telegram_vpn = enabled)
}

/// Hosts that never belong to the site itself: counters, analytics, fonts and
/// plain social links that a page happens to reference.
const NOISE_HOSTS: &[&str] = &[
    "yadro.ru",
    "liveinternet.ru",
    "google-analytics.com",
    "googletagmanager.com",
    "googlesyndication.com",
    "doubleclick.net",
    "adservice.google.com",
    "mc.yandex.ru",
    "yandex.ru",
    "vk.com",
    "ok.ru",
    "mail.ru",
    "t.me",
    "telegram.org",
    "fonts.googleapis.com",
    "fonts.gstatic.com",
    "ajax.googleapis.com",
    "cdn.jsdelivr.net",
    "unpkg.com",
    "jquery.com",
    "cloudflare.com",
];

/// Second-level label of a domain: `static.rutracker.cc` → `rutracker`.
fn site_token(domain: &str) -> String {
    let labels: Vec<&str> = domain.split('.').filter(|part| !part.is_empty()).collect();
    match labels.len() {
        0 => String::new(),
        1 => labels[0].to_string(),
        _ => labels[labels.len() - 2].to_string(),
    }
}

fn group_for(domain: &str) -> Option<&'static [&'static str]> {
    let token = site_token(domain);
    SITE_GROUPS
        .iter()
        .find(|(_, domains)| {
            domains
                .iter()
                .any(|candidate| *candidate == domain || site_token(candidate) == token)
        })
        .map(|(_, domains)| *domains)
}

fn is_noise(host: &str) -> bool {
    NOISE_HOSTS
        .iter()
        .any(|noise| host == *noise || host.ends_with(&format!(".{noise}")))
}

/// A host the page references, with how often it appears.
///
/// `hits` is the poor man's DevTools: resources are referenced dozens of times,
/// while a plain link appears once, so frequency separates assets from links.
#[derive(Debug, Clone, Serialize)]
pub struct SiteCandidate {
    pub host: String,
    pub hits: usize,
    /// Same service, a known bundle member, or referenced heavily.
    pub strong: bool,
}

/// Extracts every host the page references, keeping the ones that are not the
/// site itself and not obvious noise.
fn related_hosts(domain: &str, html: &str) -> Vec<SiteCandidate> {
    let token = site_token(domain);
    let group = group_for(domain);
    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for marker in ["https://", "http://"] {
        let mut rest = html;
        while let Some(index) = rest.find(marker) {
            rest = &rest[index + marker.len()..];
            let host: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-')
                .collect();
            let host = host
                .trim_end_matches('.')
                .trim_start_matches("www.")
                .to_ascii_lowercase();
            if host.is_empty() || !host.contains('.') {
                continue;
            }
            if host == domain || host.ends_with(&format!(".{domain}")) || is_noise(&host) {
                continue;
            }
            *counts.entry(host).or_insert(0) += 1;
        }
    }

    let mut hosts: Vec<SiteCandidate> = counts
        .into_iter()
        .map(|(host, hits)| {
            let by_name = site_token(&host) == token;
            let by_bundle = group
                .map(|domains| {
                    domains.iter().any(|candidate| {
                        host == *candidate || host.ends_with(&format!(".{candidate}"))
                    })
                })
                .unwrap_or(false);
            SiteCandidate {
                strong: by_name || by_bundle || hits >= 20,
                host,
                hits,
            }
        })
        .collect();
    // Strong matches first, then the most referenced ones.
    hosts.sort_by(|a, b| {
        b.strong
            .cmp(&a.strong)
            .then_with(|| b.hits.cmp(&a.hits))
            .then_with(|| a.host.cmp(&b.host))
    });
    hosts.truncate(12);
    hosts
}

/// Loads the site through the tunnel, retrying while the core comes back up.
///
/// Adding a site restarts the tunnel, and the first request can hit the inbound
/// before it is listening. reqwest's own text for that is only "error sending
/// request for url (...)"; the chain is unwrapped so the real reason is shown.
fn fetch_page(client: &reqwest::blocking::Client, domain: &str) -> Result<String, String> {
    let mut last_error = String::from("неизвестная ошибка");
    for attempt in 1..=3 {
        let result = client
            .get(format!("https://{domain}/"))
            .send()
            .map_err(|e| describe_error(&e))
            .and_then(|response| {
                if response.status().is_success() {
                    response.text().map_err(|e| describe_error(&e))
                } else {
                    Err(format!("сервер ответил {}", response.status()))
                }
            });
        match result {
            Ok(html) => return Ok(html),
            Err(error) => {
                last_error = error;
                if attempt < 3 {
                    std::thread::sleep(Duration::from_millis(700));
                }
            }
        }
    }
    Err(format!("Не удалось загрузить {domain}: {last_error}"))
}

/// Suggests the extra domains a site needs, by loading its page through the
/// tunnel and looking at what hosts it references.
pub fn discover_sites(app: &AppHandle, site: &str) -> Result<Vec<SiteCandidate>, String> {
    let cfg = load_cfg(app);
    if status(app).state != XrayState::Running {
        return Err("Сначала включите VPN: страница загружается через туннель.".into());
    }
    let domain = normalize_site(site)
        .and_then(|normalized| normalized.strip_prefix("domain:").map(str::to_string))
        .ok_or("Некорректный домен.")?;

    let proxy = reqwest::Proxy::http(format!("http://127.0.0.1:{}", cfg.http_port))
        .map_err(|e| e.to_string())?;
    let client = reqwest::blocking::Client::builder()
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) Splitline")
        .proxy(proxy)
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(25))
        .build()
        .map_err(|e| e.to_string())?;
    let html = fetch_page(&client, &domain)?;

    let known: Vec<String> = load_cfg(app)
        .proxy_sites
        .iter()
        .filter_map(|site| normalize_site(site))
        .collect();
    Ok(related_hosts(&domain, &html)
        .into_iter()
        .filter(|candidate| {
            !known
                .iter()
                .any(|site| *site == format!("domain:{}", candidate.host))
        })
        .collect())
}

/// Imports a domain list from a text file (one entry per line, `#` comments).
pub fn import_sites(app: &AppHandle, path: &str) -> Result<Vec<String>, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("Не удалось прочитать файл: {e}"))?;
    let mut merged = load_cfg(app).proxy_sites;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with("//") {
            continue;
        }
        // Accept plain hostnames as well as full URLs and Xray prefixes.
        merged.push(line.to_string());
    }
    set_proxy_sites(app, merged)
}

/// Writes the whitelist as a plain domain list, one per line.
///
/// The file has exactly the shape [`import_sites`] reads back, so a list can be
/// moved between machines (comments and blank lines are ignored on import).
pub fn export_sites(app: &AppHandle, path: &str) -> Result<usize, String> {
    let mut domains: Vec<String> = Vec::new();
    for site in load_cfg(app).proxy_sites {
        let Some(normalized) = normalize_site(&site) else {
            continue;
        };
        let domain = normalized
            .strip_prefix("domain:")
            .unwrap_or(&normalized)
            .to_string();
        if !domains
            .iter()
            .any(|known| known.eq_ignore_ascii_case(&domain))
        {
            domains.push(domain);
        }
    }
    if domains.is_empty() {
        return Err("Список пуст — выгружать нечего.".into());
    }
    let mut text = String::from("# Splitline: домены через VPN, по одному в строке\n");
    for domain in &domains {
        text.push_str(domain);
        text.push('\n');
    }
    fs::write(path, text).map_err(|e| format!("Не удалось записать файл: {e}"))?;
    Ok(domains.len())
}

/// Turns the Windows system proxy on or off without recreating the core.
pub fn set_system_proxy(app: &AppHandle, enabled: bool) -> Result<(), String> {
    let state = app.state::<AppState>();
    let _guard = lock(&state.xray.op);
    save_cfg(app, move |cfg| cfg.system_proxy = enabled)?;
    let cfg = load_cfg(app);
    if enabled {
        if status(app).state == XrayState::Running {
            let ports = own_ports(&cfg);
            apply_system_proxy(cfg.http_port, &ports)?;
        }
    } else {
        restore_system_proxy(app);
    }
    set_status(app, |s| s.system_proxy = enabled && system_proxy_active());
    Ok(())
}

/// `tg://socks` link: Telegram Desktop understands it and opens its own
/// "add proxy" dialog, so the user only confirms one button.
pub fn telegram_link(socks_port: u16) -> String {
    format!("tg://socks?server=127.0.0.1&port={socks_port}")
}

pub fn open_in_telegram(app: &AppHandle) -> Result<(), String> {
    let cfg = load_cfg(app);
    let link = telegram_link(cfg.socks_port);
    let path = Path::new(&link);
    sys::open_path(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample() -> Value {
        json!({
            "remarks": "🇩🇪 Германия №2",
            "inbounds": [
                { "protocol": "socks", "listen": "127.0.0.1", "port": 10808 },
                { "protocol": "http", "listen": "127.0.0.1", "port": 10809 }
            ],
            "outbounds": [
                {
                    "tag": "proxy",
                    "protocol": "vless",
                    "settings": { "vnext": [{ "address": "176.100.36.187", "port": 443 }] },
                    "streamSettings": { "network": "tcp", "security": "reality" }
                },
                { "tag": "direct", "protocol": "freedom" }
            ]
        })
    }

    #[test]
    fn profile_name_comes_from_remarks() {
        assert_eq!(profile_name(&sample()).as_deref(), Some("🇩🇪 Германия №2"));
        assert_eq!(profile_name(&json!({})), None);
    }

    #[test]
    fn primary_outbound_is_the_proxy_one() {
        let (host, port) = outbound_endpoint(&sample()).expect("endpoint");
        assert_eq!(host, "176.100.36.187");
        assert_eq!(port, 443);
        assert_eq!(outbound_scheme(&sample()), "VLESS / TCP / REALITY");
    }

    #[test]
    fn direct_outbound_is_found_by_tag() {
        assert_eq!(direct_tag(&sample()).as_deref(), Some("direct"));
    }

    #[test]
    fn direct_outbound_falls_back_to_any_freedom() {
        let cfg = json!({
            "outbounds": [
                { "tag": "proxy", "protocol": "vless" },
                { "tag": "freedom-out", "protocol": "freedom" }
            ]
        });
        assert_eq!(direct_tag(&cfg).as_deref(), Some("freedom-out"));
    }

    #[test]
    fn direct_outbound_is_missing_without_freedom() {
        let cfg = json!({ "outbounds": [{ "tag": "proxy", "protocol": "vless" }] });
        assert_eq!(direct_tag(&cfg), None);
    }

    #[test]
    fn telegram_ranges_cover_media_dcs() {
        for cidr in ["91.108.4.0/22", "91.108.56.0/22", "95.161.76.0/23"] {
            assert!(TELEGRAM_CIDRS.contains(&cidr), "missing {cidr}");
        }
    }

    #[test]
    fn telegram_link_is_a_socks_link() {
        assert_eq!(
            telegram_link(17808),
            "tg://socks?server=127.0.0.1&port=17808"
        );
    }

    #[test]
    fn sites_are_normalised_to_domains() {
        assert_eq!(
            normalize_site("https://Example.com/path?x=1"),
            Some("domain:example.com".into())
        );
        assert_eq!(
            normalize_site("example.com:443"),
            Some("domain:example.com".into())
        );
        // `www.` is dropped: `domain:example.com` already covers the bare host
        // and every subdomain, while `domain:www.example.com` would not.
        assert_eq!(
            normalize_site("https://www.instagram.com/direct/"),
            Some("domain:instagram.com".into())
        );
        assert_eq!(
            normalize_site("WWW.Example.COM"),
            Some("domain:example.com".into())
        );
        assert_eq!(
            normalize_site("full:cdn.example.com"),
            Some("full:cdn.example.com".into())
        );
        // A bundle is a category from the downloaded lists, not a host.
        assert_eq!(
            normalize_site("geosite:Discord"),
            Some("geosite:discord".into())
        );
        assert_eq!(
            normalize_site("geosite:geolocation-!cn"),
            Some("geosite:geolocation-!cn".into())
        );
        assert_eq!(normalize_site("geosite:"), None);
        assert_eq!(normalize_site("geosite:has space"), None);
        assert_eq!(normalize_site("   "), None);
        assert_eq!(normalize_site("localhost"), None);
    }

    #[test]
    fn whitelist_routing_keeps_telegram_and_sends_the_rest_direct() {
        let rules = build_rules(
            &["example.com".into()],
            true,
            ("balancerTag", "auto-sni"),
            "direct",
        );
        let list = rules.as_array().expect("rules");
        // Last rule is the default: everything else stays outside the tunnel.
        let last = list.last().expect("default rule");
        assert_eq!(last["outboundTag"], "direct");
        // Telegram must stay on the tunnel side, otherwise the SOCKS proxy
        // would send Telegram into the blocked direct route.
        assert!(
            list.iter().any(|rule| rule["ip"]
                .as_array()
                .map(|ips| ips.iter().any(|ip| ip == "149.154.160.0/20"))
                .unwrap_or(false)
                && rule["balancerTag"] == "auto-sni"),
            "telegram ranges must be routed through the tunnel"
        );
        assert!(
            list.iter().any(|rule| rule["domain"]
                .as_array()
                .map(|domains| domains.iter().any(|d| d == "domain:example.com"))
                .unwrap_or(false)),
            "the whitelisted site must be routed through the tunnel"
        );
    }

    #[test]
    fn telegram_can_stay_direct_while_sites_use_the_tunnel() {
        let rules = build_rules(
            &["example.com".into()],
            false,
            ("balancerTag", "auto-sni"),
            "direct",
        );
        let list = rules.as_array().expect("rules");
        assert!(
            !list.iter().any(|rule| rule["ip"]
                .as_array()
                .map(|ips| ips.iter().any(|ip| ip == "149.154.160.0/20"))
                .unwrap_or(false)),
            "telegram ranges must stay direct when Telegram VPN is off"
        );
        assert!(
            list.iter().any(|rule| rule["domain"]
                .as_array()
                .map(|domains| domains.iter().any(|d| d == "domain:example.com"))
                .unwrap_or(false)
                && rule["balancerTag"] == "auto-sni"),
            "whitelisted sites still go through the tunnel"
        );
    }

    #[test]
    fn stored_domain_prefix_is_cleaned_too() {
        // Saved by a build that did not strip `www.` yet.
        assert_eq!(
            normalize_site("domain:www.tiktok.com"),
            Some("domain:tiktok.com".into())
        );
        assert_eq!(
            normalize_site("domain:www.instagram.com"),
            Some("domain:instagram.com".into())
        );
    }

    #[test]
    fn bundles_cover_the_services_the_user_picked() {
        let bundles = site_bundles();
        assert_eq!(bundles.len(), 13);
        let names: Vec<&str> = bundles.iter().map(|bundle| bundle.name.as_str()).collect();
        for expected in [
            "Instagram",
            "Discord",
            "TikTok",
            "YouTube",
            "Twitter / X",
            "Facebook",
            "ChatGPT",
            "Rutracker",
            "Telegram",
            "WhatsApp",
            "Reddit",
            "Spotify",
            "LinkedIn",
        ] {
            assert!(names.contains(&expected), "missing bundle {expected}");
        }
        // Instagram needs `meta`: the `instagram` category misses fbcdn.net.
        let instagram = bundles
            .iter()
            .find(|bundle| bundle.name == "Instagram")
            .expect("instagram bundle");
        assert_eq!(instagram.category, "meta");
    }

    #[test]
    fn related_hosts_keeps_the_same_service_only() {
        let html = r#"
            <link href="https://static.rutracker.cc/a.css">
            <script src="https://static.rutracker.cc/b.js"></script>
            <img src="https://rutracker.wiki/logo.png">
            <img src="https://counter.yadro.ru/hit">
            <a href="https://t.me/rutracker">tg</a>
            <img src="https://cdninstagram.com/x.png">
        "#;
        let candidates = related_hosts("rutracker.org", html);
        let hosts: Vec<String> = candidates.iter().map(|c| c.host.clone()).collect();
        // The asset host comes first and is pre-selected.
        assert_eq!(hosts[0], "static.rutracker.cc");
        assert!(candidates[0].strong);
        assert!(hosts.contains(&"rutracker.wiki".to_string()));
        // Unrelated hosts are offered too (weak), so nothing is silently missed.
        assert!(hosts.contains(&"cdninstagram.com".to_string()));
        // Counters and messenger links never make it into the list.
        assert!(!hosts
            .iter()
            .any(|host| host.contains("yadro") || host == "t.me"));
    }

    #[test]
    fn related_hosts_uses_the_bundle_for_cdn_domains() {
        // fbcdn.net does not share the "instagram" token, but it is part of the
        // Instagram bundle, so it must be suggested.
        let html = r#"
            <script src="https://static.cdninstagram.com/app.js"></script>
            <img src="https://scontent-hel3-1.cdninstagram.com/p.jpg">
            <img src="https://scontent.xx.fbcdn.net/p.jpg">
        "#;
        let hosts: Vec<String> = related_hosts("instagram.com", html)
            .into_iter()
            .map(|candidate| candidate.host)
            .collect();
        assert!(hosts.contains(&"static.cdninstagram.com".to_string()));
        assert!(hosts.contains(&"scontent.xx.fbcdn.net".to_string()));
    }

    #[test]
    fn site_token_is_the_second_level_label() {
        assert_eq!(site_token("rutracker.org"), "rutracker");
        assert_eq!(site_token("static.rutracker.cc"), "rutracker");
        assert_eq!(site_token("example.com"), "example");
    }

    #[test]
    fn empty_whitelist_has_no_domain_rule() {
        let rules = build_rules(&[], true, ("balancerTag", "auto-sni"), "direct");
        let list = rules.as_array().expect("rules");
        assert!(!list.iter().any(|rule| rule.get("domain").is_some()));
        assert_eq!(list.last().expect("default")["outboundTag"], "direct");
    }

    #[test]
    fn port_validation_matches_the_ui() {
        assert!(validate_port(17808).is_ok());
        assert!(validate_port(80).is_err());
    }

    #[test]
    fn stats_port_is_taken_from_the_os() {
        // The OS does not hand out a port that is already listened on, so this
        // test really covers the exclusion list: a number reserved by the
        // caller (SOCKS/HTTP/inbound) must come back different.
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("listener");
        let busy = listener.local_addr().expect("addr").port();
        let port = pick_stats_port(&[busy, 17808, 17809]).expect("свободный порт");
        assert_ne!(port, busy);
        assert!(![17808u16, 17809].contains(&port));
        assert!(
            std::net::TcpListener::bind(("127.0.0.1", port)).is_ok(),
            "выбранный порт должен приниматься системой"
        );
    }

    #[test]
    fn reserved_ports_come_from_the_inbounds() {
        let value = json!({
            "inbounds": [
                { "port": 17808, "protocol": "socks" },
                { "port": 17809, "protocol": "http" },
                { "port": 443, "protocol": "vless" }
            ]
        });
        assert_eq!(stats_reserved_ports(&value), vec![17808, 17809, 443]);
    }

    #[test]
    fn proxy_server_formats_are_recognised() {
        assert!(refers_to_port("127.0.0.1:17809", 17809));
        assert!(refers_to_port("localhost:17809", 17809));
        assert!(refers_to_port(
            "http=127.0.0.1:17809;https=127.0.0.1:17809",
            17809
        ));
        assert!(!refers_to_port("127.0.0.1:17808", 17809));
        assert!(!refers_to_port("10.0.0.1:17809", 17809));
        assert!(!refers_to_port("127.0.0.1:178099", 17809));
    }

    #[test]
    fn leftover_proxy_is_not_saved_as_the_users_setting() {
        let backup = capture_backup(
            Some(1),
            Some("127.0.0.1:17809".into()),
            Some("http://pac.local/proxy.pac".into()),
            true,
        );
        assert_eq!(backup.proxy_enable.as_deref(), Some("0"));
        assert!(backup.proxy_server.is_none());
        // The PAC was not ours, so it survives the leftover cleanup.
        assert_eq!(
            backup.auto_config.as_deref(),
            Some("http://pac.local/proxy.pac")
        );
    }

    #[test]
    fn foreign_proxy_is_saved_untouched() {
        let backup = capture_backup(
            Some(1),
            Some("10.0.0.1:3128".into()),
            Some("http://pac.local/proxy.pac".into()),
            false,
        );
        assert_eq!(backup.proxy_enable.as_deref(), Some("1"));
        assert_eq!(backup.proxy_server.as_deref(), Some("10.0.0.1:3128"));
        assert_eq!(
            backup.auto_config.as_deref(),
            Some("http://pac.local/proxy.pac")
        );
    }

    #[test]
    fn restore_never_reinstalls_our_dead_proxy() {
        let poisoned = SystemProxyBackup {
            proxy_enable: Some("1".into()),
            proxy_server: Some("127.0.0.1:17809".into()),
            auto_config: None,
        };
        let plan = restore_plan(&poisoned, &[17808, 17809], None);
        assert_eq!(plan.enable, 0);
        assert!(plan.server.is_none());
    }

    #[test]
    fn restore_recognises_our_proxy_after_a_port_change() {
        let poisoned = SystemProxyBackup {
            proxy_enable: Some("1".into()),
            proxy_server: Some("127.0.0.1:17809".into()),
            auto_config: None,
        };
        let plan = restore_plan(&poisoned, &[27808, 27809], Some(17809));
        assert_eq!(plan.enable, 0);
        assert!(plan.server.is_none());
    }

    #[test]
    fn default_ports_stay_ours_after_the_config_changed() {
        let cfg = config::XrayConfig {
            http_port: 27999,
            socks_port: 27998,
            ..config::XrayConfig::default()
        };
        let ports = own_ports(&cfg);
        assert!(ports.contains(&27999));
        assert!(ports.contains(&DEFAULT_HTTP_PORT));
        assert!(ports.contains(&DEFAULT_SOCKS_PORT));
        // Upgrading from a version without the marker must not resurrect the
        // historical default port the user no longer uses.
        let poisoned = SystemProxyBackup {
            proxy_enable: Some("1".into()),
            proxy_server: Some("127.0.0.1:17809".into()),
            auto_config: None,
        };
        let plan = restore_plan(&poisoned, &ports, None);
        assert_eq!(plan.enable, 0);
        assert!(plan.server.is_none());
    }

    #[test]
    fn restore_puts_the_users_proxy_back() {
        let backup = SystemProxyBackup {
            proxy_enable: Some("0x1".into()),
            proxy_server: Some("10.0.0.1:3128".into()),
            auto_config: Some("http://pac.local/proxy.pac".into()),
        };
        let plan = restore_plan(&backup, &[17808, 17809], Some(17809));
        assert_eq!(plan.enable, 1);
        assert_eq!(plan.server.as_deref(), Some("10.0.0.1:3128"));
        assert_eq!(
            plan.auto_config.as_deref(),
            Some("http://pac.local/proxy.pac")
        );
    }

    #[test]
    fn restore_disables_when_there_was_no_proxy() {
        let backup = SystemProxyBackup {
            proxy_enable: Some("0".into()),
            proxy_server: None,
            auto_config: None,
        };
        let plan = restore_plan(&backup, &[17808, 17809], None);
        assert_eq!(plan.enable, 0);
        assert!(plan.server.is_none());
        assert!(plan.auto_config.is_none());
    }
}
