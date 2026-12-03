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

        // `service.bat` parses the launch line with `for /f`, which skips blank
        // lines, and an official 2.0.0 `.bat` has one right after `start ... ^`.
        // A blank line therefore must not end the command: only a line without a
        // trailing caret does.
        let mut body = String::new();
        let mut piece = line[end..].to_string();
        loop {
            let trimmed_end = piece.trim_end();
            let continued = trimmed_end.ends_with('^');
            // Exactly one caret is the continuation marker; a `^^` pair is a
            // literal caret and stays.
            let text = trimmed_end.strip_suffix('^').unwrap_or(trimmed_end);
            if !text.trim().is_empty() {
                body.push_str(text);
                body.push(' ');
            }
            if !continued {
                break;
            }
            loop {
                match lines.next() {
                    Some(next) if next.trim().is_empty() => continue,
                    Some(next) => {
                        piece = next.to_string();
                        break;
                    }
                    None => return Some(body),
                }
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
