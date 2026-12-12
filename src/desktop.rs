//! Small helpers shared by the terminal UI and the desktop GUI: opening files, clipboard,
//! label formatting and filter cycling. Nothing here depends on a UI toolkit.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::types::{FileKind, SearchHit, SearchMode};

fn spawn_detached(mut cmd: Command) -> bool {
    match cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(mut child) => {
            // Reap the child in the background so it never lingers as a zombie.
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            true
        }
        Err(_) => false,
    }
}

/// Opens a file or folder with the desktop default handler (`xdg-open`).
pub fn open_path(path: &Path) -> bool {
    let mut cmd = Command::new("xdg-open");
    cmd.arg(path);
    spawn_detached(cmd)
}

/// Opens the folder that contains `path`.
pub fn open_parent_folder(path: &Path) -> bool {
    path.parent().is_some_and(open_path)
}

/// Copies text to the system clipboard via `wl-copy` (Wayland) or `xclip` (X11).
pub fn copy_to_clipboard(text: &str) -> bool {
    let candidates: [(&str, &[&str]); 2] = [("wl-copy", &[]), ("xclip", &["-selection", "clipboard"])];
    for (bin, args) in candidates {
        let spawned = Command::new(bin)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        if let Ok(mut child) = spawned {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            let _ = child.wait();
            return true;
        }
    }
    false
}

/// Compact relevance label for a result, e.g. `cos 0.612 · kw #2`.
pub fn score_label(hit: &SearchHit) -> String {
    match (hit.vector_score, hit.keyword_rank) {
        (Some(v), Some(k)) => format!("cos {v:.3} · kw #{k}"),
        (Some(v), None) => format!("cos {v:.3}"),
        (None, Some(k)) => format!("kw #{k}"),
        (None, None) => format!("score {:.4}", hit.score),
    }
}

/// Uppercase label for a kind filter (`None` means all kinds).
pub fn kind_filter_label(filter: Option<FileKind>) -> &'static str {
    match filter {
        None => "ALL",
        Some(FileKind::Text) => "TEXT",
        Some(FileKind::Code) => "CODE",
        Some(FileKind::Doc) => "DOC",
        Some(FileKind::Pdf) => "PDF",
        Some(FileKind::Image) => "IMAGE",
        Some(FileKind::Audio) => "AUDIO",
        Some(FileKind::Video) => "VIDEO",
    }
}

/// Cycles `All -> Text -> Code -> Doc -> Pdf -> Image -> Audio -> Video -> All`.
pub fn next_kind_filter(current: Option<FileKind>, forward: bool) -> Option<FileKind> {
    let mut order: Vec<Option<FileKind>> = vec![None];
    order.extend(FileKind::ALL.into_iter().map(Some));
    let idx = order.iter().position(|k| *k == current).unwrap_or(0);
    let len = order.len();
    let next = if forward {
        (idx + 1) % len
    } else {
        (idx + len - 1) % len
    };
    order[next]
}

/// Cycles `Hybrid -> Vector -> Keyword -> Hybrid`.
pub fn next_mode(mode: SearchMode) -> SearchMode {
    match mode {
        SearchMode::Hybrid => SearchMode::Vector,
        SearchMode::Vector => SearchMode::Keyword,
        SearchMode::Keyword => SearchMode::Hybrid,
    }
}

/// Upper-case mode label.
pub fn mode_label(mode: SearchMode) -> &'static str {
    match mode {
        SearchMode::Hybrid => "HYBRID",
        SearchMode::Vector => "VECTOR",
        SearchMode::Keyword => "KEYWORD",
    }
}

/// Human readable byte size (`15.1 MB`).
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Human readable countdown (`2h 05m`, `4m 12s`, `38s`).
pub fn format_eta(secs: i64) -> String {
    let s = secs.max(0);
    let (h, m, sec) = (s / 3600, (s % 3600) / 60, s % 60);
    if h > 0 {
        format!("{h}h {m:02}m")
    } else if m > 0 {
        format!("{m}m {sec:02}s")
    } else {
        format!("{sec}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind_filter_cycles_forward_and_backward() {
        let mut cur = None;
        let mut seen = Vec::new();
        for _ in 0..8 {
            cur = next_kind_filter(cur, true);
            seen.push(kind_filter_label(cur));
        }
        assert_eq!(
            seen,
            ["TEXT", "CODE", "DOC", "PDF", "IMAGE", "AUDIO", "VIDEO", "ALL"]
        );
        assert_eq!(next_kind_filter(None, false), Some(FileKind::Video));
    }

    #[test]
    fn mode_cycles_and_formatters_are_stable() {
        assert_eq!(next_mode(SearchMode::Hybrid), SearchMode::Vector);
        assert_eq!(next_mode(SearchMode::Keyword), SearchMode::Hybrid);
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(15_859_712), "15.1 MB");
        assert_eq!(format_eta(38), "38s");
        assert_eq!(format_eta(252), "4m 12s");
        assert_eq!(format_eta(7500), "2h 05m");
    }
}
