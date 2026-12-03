use crate::config::{GameFilter, YoutubeWsMode};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, serde::Serialize)]
pub struct Strategy {
    pub name: String,
    pub file_name: String,
    pub path: PathBuf,
    pub args: Vec<String>,
}

pub fn discover_strategies(
    runtime_dir: &Path,
    game_filter: GameFilter,
    youtube_ws: YoutubeWsMode,
) -> Vec<Strategy> {
    let mut out: Vec<Strategy> = Vec::new();
    let Ok(entries) = fs::read_dir(runtime_dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(file_name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !file_name.ends_with(".bat") || file_name.to_lowercase().starts_with("service") {
            continue;
        }
        if let Some(args) = parse_strategy_args(&path, runtime_dir, game_filter, youtube_ws) {
            out.push(Strategy {
                name: file_name.trim_end_matches(".bat").to_string(),
                file_name: file_name.to_string(),
                path,
                args,
            });
        }
    }
    out.sort_by(|a, b| natural_cmp(&a.name, &b.name));
    out
}

/// Flashscore hosts served from the project's own nginx (`flashscorekz.com`).
/// The DPI answers every `fake`-based profile here with an immediate RST, so only
/// a reordering multi-split opens them; `flashscore.ninja` is not blocked at all
/// but survives the same profile unharmed.
pub const FLASHSCORE_REORDER_DOMAINS: &str = "flashscorekz.com,flashscore.com.ua,flashscore.ninja";

/// Flashscore hosts served from Google Cloud (`www.flashscore.com`) and Cloudflare
/// (`static.flashscore.com` — every logo, flag and icon). A reordering multi-split
/// opens the handshake but lets concurrent HTTP/2 streams on these hosts collapse
/// mid-flight, so they get a fake split with a sequence-overlap pattern instead.
pub const FLASHSCORE_FAKE_SPLIT_DOMAINS: &str = "flashscore.com";

/// ClientHello of an unrelated site, shipped by the zapret runtime in `bin/`. It is
/// used as both the fake TLS record and the sequence-overlap pattern: the DPI
/// reassembles a harmless SNI while the server still receives the real request.
const FAKE_TLS_CLIENTHELLO: &str = "tls_clienthello_max_ru.bin";

/// Injects highest-priority profiles for the Flashscore hosts so they can be
/// combined with any updatable strategy. The zone is blocked by SNI, but the hosts
/// sit behind different stacks and need different desyncs, so two profiles are
/// injected: a reordering multi-split for the nginx hosts and a fake split for the
/// Cloudflare/Google ones (see the constants above for the measurements behind it).
///
/// The 2.0.0 engine has no `--dpi-desync*`: the same profiles are built from
/// `--lua-desync` actions there.
pub fn with_flashscore_section(args: &[String], runtime_dir: &Path) -> Vec<String> {
    let lua = crate::runtime::is_lua_engine(runtime_dir);
    let section = flashscore_section(runtime_dir, lua);
    // In 2.0.0 a profile may start with `--template`/`--name`, so the first
    // `--filter-` is already inside it and inserting there would steal the name
    // from the official profile. The safe boundary there is right after the first
    // `--new`, which closes the preceding profile.
    let insert_at = if lua {
        args.iter()
            .position(|arg| arg == "--new")
            .map(|index| index + 1)
            .or_else(|| args.iter().position(|arg| arg.starts_with("--filter-")))
    } else {
        args.iter().position(|arg| arg.starts_with("--filter-"))
    };

    match insert_at {
        Some(index) => {
            let mut out = Vec::with_capacity(args.len() + section.len() + 1);
            out.extend_from_slice(&args[..index]);
            out.extend(section);
            out.push("--new".to_string());
            out.extend_from_slice(&args[index..]);
            out
        }
        None => {
            let mut out = args.to_vec();
            if !out.is_empty() {
                out.push("--new".to_string());
            }
            out.extend(section);
            out
        }
    }
}

fn flashscore_section(runtime_dir: &Path, lua: bool) -> Vec<String> {
    let lists = runtime_dir.join("lists");
    let bin = runtime_dir.join("bin");
    let excludes: Vec<String> = ["list-exclude.txt", "list-exclude-user.txt"]
        .iter()
        .map(|name| format!("--hostlist-exclude={}", lists.join(name).to_string_lossy()))
        .collect();

    let reorder_profile: Vec<String> = if lua {
        // nfqws1: `multidisorder`, split at `1,midsld`, `fooling=ts`, 4 repeats.
        // Lua fooling cannot reproduce `ts` directly, so only repeats are kept.
        vec!["--lua-desync=multidisorder:pos=1,midsld:repeats=4".to_string()]
    } else {
        vec![
            "--dpi-desync=multidisorder".to_string(),
            "--dpi-desync-split-pos=1,midsld".to_string(),
            "--dpi-desync-fooling=ts".to_string(),
            "--dpi-desync-repeats=4".to_string(),
        ]
    };

    let pattern = bin.join(FAKE_TLS_CLIENTHELLO);
    let lua_blob_ready =
        lua && runtime_dir.join("lua").join("blobs.lua").exists() && pattern.exists();
    let fake_split_profile = if lua_blob_ready {
        // `tls_onetrust` is the blob alias of that same ClientHello in blobs.lua,
        // so the profile needs no path and survives a moved runtime folder.
        vec![
            "--payload=tls_client_hello".to_string(),
            // `optional` degrades to a no-op when a future runtime renames the
            // blob instead of killing the whole bypass.
            "--lua-desync=fake:blob=tls_onetrust:optional:repeats=8".to_string(),
            "--lua-desync=multisplit:pos=1:seqovl=664:seqovl_pattern=tls_onetrust".to_string(),
        ]
    } else if !lua && pattern.exists() {
        vec![
            "--dpi-desync=fake,multisplit".to_string(),
            "--dpi-desync-split-pos=1".to_string(),
            "--dpi-desync-split-seqovl=664".to_string(),
            "--dpi-desync-fooling=ts".to_string(),
            "--dpi-desync-repeats=8".to_string(),
            format!(
                "--dpi-desync-split-seqovl-pattern={}",
                pattern.to_string_lossy()
            ),
            format!("--dpi-desync-fake-tls={}", pattern.to_string_lossy()),
        ]
    } else {
        // The engine exits when a referenced desync file is missing, which would
        // take the whole bypass down. Fall back to the file-free reorder profile.
        reorder_profile.clone()
    };

    let mut section = vec![
        "--filter-tcp=80,443".to_string(),
        format!("--hostlist-domains={FLASHSCORE_REORDER_DOMAINS}"),
    ];
    section.extend(excludes.iter().cloned());
    section.extend(reorder_profile);
    section.push("--new".to_string());
    section.push("--filter-tcp=80,443".to_string());
    section.push(format!(
        "--hostlist-domains={FLASHSCORE_FAKE_SPLIT_DOMAINS}"
    ));
    section.extend(excludes);
    section.extend(fake_split_profile);
    section
}

pub fn parse_strategy_args(
    bat_path: &Path,
    runtime_dir: &Path,
    game_filter: GameFilter,
    youtube_ws: YoutubeWsMode,
) -> Option<Vec<String>> {
    let content = fs::read_to_string(bat_path).ok()?;
    let body = engine_body(&content)?;
    let rest = body.trim_start_matches('"').trim_start().to_string();

    // Match bat semantics: BIN/LISTS/LUA/%~dp0 end with a trailing backslash.
    let bin = format!("{}\\", runtime_dir.join("bin").to_string_lossy());
    let lists = format!("{}\\", runtime_dir.join("lists").to_string_lossy());
    let lua = format!("{}\\", runtime_dir.join("lua").to_string_lossy());
    let root = format!("{}\\", runtime_dir.to_string_lossy());
    let ws = crate::youtube_ws::args(runtime_dir, youtube_ws);

    let mut expanded = rest
        .replace("%BIN%", &bin)
        .replace("%LISTS%", &lists)
        .replace("%LUA%", &lua)
        .replace("%YoutubeWSOptions%", &ws.options)
        .replace("%YoutubeWSProfile%", &ws.profile)
        .replace("%GameFilterTCP%", game_filter.tcp_value())
        .replace("%GameFilterUDP%", game_filter.udp_value())
        .replace("%~dp0", &root)
        .replace("^!", "!")
        .replace("^^", "^");

    expanded = expanded.trim().to_string();
    Some(tokenize(&expanded))
}

/// The engine command line of a `.bat`: everything after the executable name on
/// the `start` line, including the `^` continuations that follow it.
///
/// Scanning for the `start` line instead of the first `winws*.exe` mention keeps a
/// commented-out or documented engine name (`:: winws2.exe ...`) from shifting the
/// arguments.
fn engine_body(content: &str) -> Option<String> {
    let mut lines = content.lines();
    while let Some(line) = lines.next() {
        let trimmed = line.trim_start().trim_start_matches('@');
        let is_start = trimmed
            .get(..5)
            .map(|prefix| prefix.eq_ignore_ascii_case("start"))
            .unwrap_or(false);
        if !is_start {
            continue;
        }
        let Some(end) = engine_end(line) else {
            continue;
        };
        let mut body = line[end..].to_string();
        // cmd line continuation: a trailing `^` continues on the next line.
        while body.trim_end().ends_with('^') {
            body = body.trim_end().trim_end_matches('^').trim_end().to_string();
            body.push(' ');
            match lines.next() {
                Some(next) => body.push_str(next),
                None => break,
            }
        }
        return Some(body);
    }
    None
}

/// Offset right after the engine executable name.
/// 1.x ships `winws.exe`, 2.0.0 renamed it to `winws2.exe`.
fn engine_end(line: &str) -> Option<usize> {
    let mut best: Option<(usize, usize)> = None;
    for marker in [crate::runtime::LUA_ENGINE, crate::runtime::LEGACY_ENGINE] {
        if let Some(pos) = line.find(marker) {
            if best.map(|(found, _)| pos < found).unwrap_or(true) {
                best = Some((pos, marker.len()));
            }
        }
    }
    best.map(|(pos, len)| pos + len)
}

/// Tokenize respecting double quotes; strip quote chars, keep `key=value` intact.
fn tokenize(s: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_quote = false;
    for c in s.chars() {
        match c {
            '"' => in_quote = !in_quote,
            ' ' | '\t' if !in_quote => {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
            }
            _ => cur.push(c),
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let mut ca = a.chars().peekable();
    let mut cb = b.chars().peekable();
    loop {
        match (ca.peek(), cb.peek()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (Some(&x), Some(&y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let na: String = ca.by_ref().take_while(|c| c.is_ascii_digit()).collect();
                let nb: String = cb.by_ref().take_while(|c| c.is_ascii_digit()).collect();
                let (a0, b0) = (na.trim_start_matches('0'), nb.trim_start_matches('0'));
                let ord = a0.len().cmp(&b0.len());
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
                let ord = a0.cmp(b0);
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
            (Some(&x), Some(&y)) => {
                let ord = x.to_ascii_lowercase().cmp(&y.to_ascii_lowercase());
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
                ca.next();
                cb.next();
            }
        }
    }
}
