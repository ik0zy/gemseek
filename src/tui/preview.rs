//! Live in-terminal preview engine for `gemseek tui`:
//! - Context-aware, line-numbered, syntax-colored & query-highlighted text/code excerpts.
//! - True-color half-block (`▀`) image renderer (zero extra dependencies, works in every true-color terminal).
//! - Background async frame decoding for images, videos (via `ffmpeg`), and PDF pages (via `pdftoppm`).

use std::collections::VecDeque;
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::Sender;

use image::imageops::FilterType;
use image::{DynamicImage, GenericImageView};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::chunker::text::decode_text_bytes;
use crate::desktop::{format_bytes, is_previewable_image_path};
use crate::types::{FileKind, SearchHit};

const CANVAS_RGB: (u8, u8, u8) = (0x11, 0x12, 0x14);
const TEXT_PRIMARY: Color = Color::Rgb(0xEC, 0xEE, 0xF2);
const TEXT_CODE: Color = Color::Rgb(0xCD, 0xD2, 0xDC);
const TEXT_SECONDARY: Color = Color::Rgb(0x9E, 0xA5, 0xB2);
const TEXT_MUTED: Color = Color::Rgb(0x65, 0x6C, 0x78);
const BORDER: Color = Color::Rgb(0x2B, 0x2F, 0x38);
const ACCENT: Color = Color::Rgb(0xE2, 0xA8, 0x57);
const MATCH_FG: Color = Color::Rgb(0xF8, 0xCF, 0x8A);
const MATCH_BG: Color = Color::Rgb(0x36, 0x29, 0x18);
const SYN_KEYWORD: Color = Color::Rgb(0x8D, 0xAF, 0xD6);
const SYN_STRING: Color = Color::Rgb(0x82, 0xAE, 0x8E);
const SYN_NUMBER: Color = Color::Rgb(0xD6, 0xA8, 0x68);
const SYN_COMMENT: Color = Color::Rgb(0x67, 0x70, 0x7E);

const MAX_TEXT_PREVIEW_FILE_BYTES: u64 = 1024 * 1024; // 1 MiB
const CONTEXT_LINES_BEFORE: usize = 6;
const MAX_PREVIEW_LINES: usize = 160;
const VISUAL_CACHE_CAPACITY: usize = 16;

/// Styled text preview with metadata and a suggested initial scroll offset.
#[derive(Debug, Clone, Default)]
pub struct TextPreview {
    pub lines: Vec<Line<'static>>,
    pub total_lines: usize,
    pub file_size: Option<String>,
    pub initial_scroll: u16,
}

/// Decoded true-color half-block visual preview (image, video frame, or PDF page).
#[derive(Debug, Clone)]
pub struct VisualPreview {
    pub label: String,
    pub natural_dims: (u32, u32),
    pub lines: Vec<Line<'static>>,
}

/// Cache key for rendered visual thumbnails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisualCacheKey {
    pub path: String,
    pub locator: String,
    pub cols: u16,
    pub rows: u16,
}

/// Result posted back from the background thumbnail decoder thread.
#[derive(Debug, Clone)]
pub struct VisualPreviewResult {
    pub seq: u64,
    pub key: VisualCacheKey,
    pub preview: Option<VisualPreview>,
}

/// Small bounded FIFO/LRU cache of rendered terminal images so scrolling back is instant.
#[derive(Debug, Default)]
pub struct VisualPreviewCache {
    entries: VecDeque<(VisualCacheKey, Option<VisualPreview>)>,
}

impl VisualPreviewCache {
    pub fn get(&self, key: &VisualCacheKey) -> Option<&Option<VisualPreview>> {
        self.entries
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v)
    }

    pub fn insert(&mut self, key: VisualCacheKey, value: Option<VisualPreview>) {
        if let Some(pos) = self.entries.iter().position(|(k, _)| *k == key) {
            self.entries.remove(pos);
        }
        if self.entries.len() >= VISUAL_CACHE_CAPACITY {
            self.entries.pop_front();
        }
        self.entries.push_back((key, value));
    }
}

/// Returns true if a hit supports async visual frame rendering in the terminal.
pub fn supports_visual_preview(hit: &SearchHit) -> bool {
    let p = Path::new(&hit.path);
    match hit.kind {
        FileKind::Image => is_previewable_image_path(p),
        FileKind::Video | FileKind::Pdf => p.exists(),
        _ => false,
    }
}

/// Extracts lowercase search query tokens (>= 2 chars) for live match highlighting.
pub fn extract_highlight_terms(query: &str) -> Vec<String> {
    let mut terms: Vec<String> = query
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| s.chars().count() >= 2)
        .collect();
    terms.sort_by_key(|t| std::cmp::Reverse(t.len()));
    terms.dedup();
    terms.truncate(8);
    terms
}

/// Builds a styled, line-numbered, syntax-tinted, query-highlighted live text preview.
pub fn build_text_preview(hit: &SearchHit, query: &str) -> TextPreview {
    let file_size = fs::metadata(&hit.path).ok().map(|m| format_bytes(m.len()));
    let terms = extract_highlight_terms(query);
    let ext = Path::new(&hit.path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    // For text & code files, read generous surrounding context around the matched line window.
    if matches!(hit.kind, FileKind::Text | FileKind::Code)
        && let Ok(meta) = fs::metadata(&hit.path)
        && meta.len() <= MAX_TEXT_PREVIEW_FILE_BYTES
        && let Ok(bytes) = fs::read(&hit.path)
        && let Some(decoded) = decode_text_bytes(&bytes)
    {
        let all_lines: Vec<&str> = decoded.lines().collect();
        if !all_lines.is_empty() {
            let match_start = hit.line_start.unwrap_or(1).max(1);
            let match_end = hit.line_end.unwrap_or(match_start).max(match_start);
            let start_idx = match_start.saturating_sub(1 + CONTEXT_LINES_BEFORE);
            let end_idx = (start_idx + MAX_PREVIEW_LINES).min(all_lines.len());

            let mut out = Vec::with_capacity(end_idx.saturating_sub(start_idx));
            let mut first_match_row: Option<usize> = None;

            for (offset, raw_line) in all_lines[start_idx..end_idx].iter().enumerate() {
                let line_no = start_idx + offset + 1;
                let in_chunk = hit.line_start.is_some()
                    && line_no >= match_start
                    && line_no <= match_end;

                if in_chunk && first_match_row.is_none() {
                    first_match_row = Some(offset);
                }

                let expanded = raw_line.replace('\t', "    ");
                let gutter_mark = if in_chunk {
                    Span::styled("▎", Style::default().fg(ACCENT))
                } else {
                    Span::styled(" ", Style::default().fg(TEXT_MUTED))
                };
                let num_style = if in_chunk {
                    Style::default().fg(ACCENT)
                } else {
                    Style::default().fg(TEXT_MUTED)
                };
                let mut spans = vec![
                    gutter_mark,
                    Span::styled(format!("{line_no:>4} "), num_style),
                    Span::styled("│ ", Style::default().fg(BORDER)),
                ];

                if hit.kind == FileKind::Code {
                    spans.extend(highlight_code_line(&expanded, &ext, &terms));
                } else {
                    let base = if in_chunk {
                        Style::default().fg(TEXT_PRIMARY)
                    } else {
                        Style::default().fg(TEXT_SECONDARY)
                    };
                    spans.extend(highlight_query_terms(&expanded, base, &terms));
                }
                out.push(Line::from(spans));
            }

            let initial_scroll = first_match_row
                .map(|r| r.saturating_sub(2) as u16)
                .unwrap_or(0);
            let total_lines = out.len();
            return TextPreview {
                lines: out,
                total_lines,
                file_size,
                initial_scroll,
            };
        }
    }

    // Fallback: rich formatted snippet (PDF, Doc, Audio lyrics/tags, Video subtitles, large CSV).
    let mut out = Vec::new();
    if matches!(hit.kind, FileKind::Audio | FileKind::Video)
        && let (Some(ts), Some(te)) = (hit.time_start_secs, hit.time_end_secs)
    {
        out.push(Line::from(vec![
            Span::styled("WINDOW  ", Style::default().fg(TEXT_MUTED)),
            Span::styled(
                format!("{} ──▶ {}", format_mmss(ts), format_mmss(te)),
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("  ({}s segment)", te.saturating_sub(ts)),
                Style::default().fg(TEXT_MUTED),
            ),
        ]));
        out.push(Line::from(""));
    }

    if hit.snippet.trim().is_empty() {
        out.push(Line::from(Span::styled(
            "No text excerpt stored for this chunk.",
            Style::default().fg(TEXT_MUTED),
        )));
    } else {
        for raw_line in hit.snippet.lines() {
            let expanded = raw_line.replace('\t', "    ");
            let spans = highlight_query_terms(&expanded, Style::default().fg(TEXT_SECONDARY), &terms);
            out.push(Line::from(spans));
        }
    }

    let total_lines = out.len();
    TextPreview {
        lines: out,
        total_lines,
        file_size,
        initial_scroll: 0,
    }
}

fn format_mmss(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

/// Highlights case-insensitive occurrences of any term in `terms` on top of `base_style`.
pub fn highlight_query_terms(
    text: &str,
    base_style: Style,
    terms: &[String],
) -> Vec<Span<'static>> {
    if text.is_empty() {
        return vec![Span::styled(String::new(), base_style)];
    }
    if terms.is_empty() {
        return vec![Span::styled(text.to_string(), base_style)];
    }

    // Build a char-level highlight mask so Unicode case folding never slices mid-char.
    let chars: Vec<char> = text.chars().collect();
    let lower_chars: Vec<char> = chars
        .iter()
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let mut matched = vec![false; chars.len()];

    for term in terms {
        let t_chars: Vec<char> = term.chars().collect();
        let t_len = t_chars.len();
        if t_len == 0 || t_len > lower_chars.len() {
            continue;
        }
        for i in 0..=(lower_chars.len() - t_len) {
            if lower_chars[i..i + t_len] == t_chars[..] {
                for m in &mut matched[i..i + t_len] {
                    *m = true;
                }
            }
        }
    }

    let match_style = Style::default()
        .fg(MATCH_FG)
        .bg(MATCH_BG)
        .add_modifier(Modifier::BOLD);

    let mut spans = Vec::new();
    let mut start = 0;
    while start < chars.len() {
        let is_m = matched[start];
        let mut end = start + 1;
        while end < chars.len() && matched[end] == is_m {
            end += 1;
        }
        let seg: String = chars[start..end].iter().collect();
        spans.push(Span::styled(seg, if is_m { match_style } else { base_style }));
        start = end;
    }
    spans
}

/// Calm, Obsidian-tuned syntax highlighting for code lines, layered with query-term highlights.
fn highlight_code_line(line: &str, ext: &str, terms: &[String]) -> Vec<Span<'static>> {
    let trimmed = line.trim_start();
    let comment_style = Style::default()
        .fg(SYN_COMMENT)
        .add_modifier(Modifier::ITALIC);

    // Whole-line comments
    let is_hash_lang = matches!(
        ext,
        "py" | "sh" | "bash" | "zsh" | "fish" | "yml" | "yaml" | "toml" | "rb" | "r" | "nix"
    );
    if trimmed.starts_with("//")
        || trimmed.starts_with("/*")
        || trimmed.starts_with("* ")
        || (is_hash_lang && trimmed.starts_with('#'))
        || (ext == "sql" && trimmed.starts_with("--"))
    {
        return highlight_query_terms(line, comment_style, terms);
    }

    let mut out = Vec::new();
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        // Inline line comment (`//` or `#` for hash languages)
        if (bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'/')
            || (is_hash_lang && bytes[i] == b'#')
        {
            out.extend(highlight_query_terms(&line[i..], comment_style, terms));
            break;
        }

        // Quoted string literal
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            let quote = bytes[i];
            let start = i;
            i += 1;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    i += 2;
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.extend(highlight_query_terms(
                &line[start..i],
                Style::default().fg(SYN_STRING),
                terms,
            ));
            continue;
        }

        // Identifier / keyword
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let word = &line[start..i];
            let style = if is_code_keyword(word) {
                Style::default().fg(SYN_KEYWORD)
            } else {
                Style::default().fg(TEXT_CODE)
            };
            out.extend(highlight_query_terms(word, style, terms));
            continue;
        }

        // Numeric literal
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < len
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'.' || bytes[i] == b'_')
            {
                i += 1;
            }
            out.extend(highlight_query_terms(
                &line[start..i],
                Style::default().fg(SYN_NUMBER),
                terms,
            ));
            continue;
        }

        // Other punctuation / UTF-8 characters (advance by full UTF-8 char)
        let start = i;
        let ch = line[i..].chars().next().unwrap_or(' ');
        i += ch.len_utf8();
        out.extend(highlight_query_terms(
            &line[start..i],
            Style::default().fg(TEXT_SECONDARY),
            terms,
        ));
    }

    out
}

fn is_code_keyword(word: &str) -> bool {
    matches!(
        word,
        "fn" | "pub"
            | "struct"
            | "enum"
            | "impl"
            | "trait"
            | "use"
            | "mod"
            | "let"
            | "mut"
            | "const"
            | "static"
            | "match"
            | "if"
            | "else"
            | "for"
            | "while"
            | "loop"
            | "return"
            | "async"
            | "await"
            | "where"
            | "type"
            | "self"
            | "Self"
            | "def"
            | "class"
            | "import"
            | "from"
            | "try"
            | "except"
            | "with"
            | "as"
            | "pass"
            | "lambda"
            | "yield"
            | "function"
            | "var"
            | "export"
            | "interface"
            | "package"
            | "func"
            | "go"
            | "defer"
            | "select"
            | "case"
            | "switch"
            | "break"
            | "continue"
            | "SELECT"
            | "FROM"
            | "WHERE"
            | "JOIN"
            | "CREATE"
            | "TABLE"
            | "INSERT"
            | "UPDATE"
            | "DELETE"
            | "true"
            | "false"
            | "None"
            | "Some"
            | "Ok"
            | "Err"
            | "null"
            | "nil"
    )
}

/// Converts a `DynamicImage` into true-color Unicode half-block (`▀`) terminal lines.
/// Each cell packs 2 vertical pixels (fg = upper pixel, bg = lower pixel), compositing alpha
/// cleanly over the Obsidian canvas `#111214`.
pub fn render_image_halfblocks(
    img: &DynamicImage,
    max_cols: u16,
    max_rows: u16,
) -> Vec<Line<'static>> {
    let max_w = (max_cols as u32).max(2);
    let max_h = ((max_rows as u32) * 2).max(2);
    let (src_w, src_h) = img.dimensions();
    if src_w == 0 || src_h == 0 {
        return Vec::new();
    }

    // Aspect-ratio-preserving fit inside (max_w, max_h) pixels.
    let scale = (max_w as f64 / src_w as f64).min(max_h as f64 / src_h as f64);
    let target_w = ((src_w as f64 * scale).round() as u32).clamp(1, max_w);
    let mut target_h = ((src_h as f64 * scale).round() as u32).clamp(2, max_h);
    // Keep even pixel height so every bottom half pairs cleanly.
    if target_h % 2 == 1 && target_h < max_h {
        target_h += 1;
    }

    let resized = img.resize_exact(target_w, target_h, FilterType::Triangle).to_rgba8();

    let blend = |p: [u8; 4]| -> (u8, u8, u8) {
        let a = p[3] as u32;
        if a == 255 {
            (p[0], p[1], p[2])
        } else {
            let inv = 255 - a;
            let r = ((p[0] as u32 * a + CANVAS_RGB.0 as u32 * inv) / 255) as u8;
            let g = ((p[1] as u32 * a + CANVAS_RGB.1 as u32 * inv) / 255) as u8;
            let b = ((p[2] as u32 * a + CANVAS_RGB.2 as u32 * inv) / 255) as u8;
            (r, g, b)
        }
    };

    let mut lines = Vec::with_capacity((target_h as usize).div_ceil(2));
    let mut y = 0u32;
    while y < target_h {
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut run_fg: Option<(u8, u8, u8)> = None;
        let mut run_bg: Option<(u8, u8, u8)> = None;
        let mut run_text = String::new();

        for x in 0..target_w {
            let top = blend(resized.get_pixel(x, y).0);
            let bot = if y + 1 < target_h {
                blend(resized.get_pixel(x, y + 1).0)
            } else {
                CANVAS_RGB
            };

            if run_fg == Some(top) && run_bg == Some(bot) {
                run_text.push('▀');
            } else {
                if !run_text.is_empty()
                    && let (Some(fg), Some(bg)) = (run_fg, run_bg)
                {
                    spans.push(Span::styled(
                        std::mem::take(&mut run_text),
                        Style::default()
                            .fg(Color::Rgb(fg.0, fg.1, fg.2))
                            .bg(Color::Rgb(bg.0, bg.1, bg.2)),
                    ));
                }
                run_fg = Some(top);
                run_bg = Some(bot);
                run_text.push('▀');
            }
        }
        if !run_text.is_empty()
            && let (Some(fg), Some(bg)) = (run_fg, run_bg)
        {
            spans.push(Span::styled(
                run_text,
                Style::default()
                    .fg(Color::Rgb(fg.0, fg.1, fg.2))
                    .bg(Color::Rgb(bg.0, bg.1, bg.2)),
            ));
        }
        lines.push(Line::from(spans));
        y += 2;
    }

    lines
}

/// Decodes a visual preview synchronously (called from the background preview worker thread).
pub fn decode_visual_preview(
    hit: &SearchHit,
    max_cols: u16,
    max_rows: u16,
) -> Option<VisualPreview> {
    let path = Path::new(&hit.path);
    match hit.kind {
        FileKind::Image => {
            if !is_previewable_image_path(path) {
                return None;
            }
            let img = image::open(path).ok()?;
            let dims = img.dimensions();
            let lines = render_image_halfblocks(&img, max_cols, max_rows);
            Some(VisualPreview {
                label: format!("Image {}×{}", dims.0, dims.1),
                natural_dims: dims,
                lines,
            })
        }
        FileKind::Video => {
            let seek_secs = hit.time_start_secs.unwrap_or(1);
            let out = Command::new("ffmpeg")
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-ss",
                    &seek_secs.to_string(),
                    "-i",
                ])
                .arg(path)
                .args([
                    "-frames:v",
                    "1",
                    "-vf",
                    "scale=360:-2",
                    "-f",
                    "image2pipe",
                    "-vcodec",
                    "png",
                    "-",
                ])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .ok()?;
            if !out.status.success() || out.stdout.is_empty() {
                return None;
            }
            let img = image::load_from_memory(&out.stdout).ok()?;
            let dims = img.dimensions();
            let lines = render_image_halfblocks(&img, max_cols, max_rows);
            Some(VisualPreview {
                label: format!("Video frame @ {}", format_mmss(seek_secs)),
                natural_dims: dims,
                lines,
            })
        }
        FileKind::Pdf => {
            let page = hit.page_start.unwrap_or(1).max(1);
            let out = Command::new("pdftoppm")
                .args([
                    "-png",
                    "-scale-to",
                    "480",
                    "-f",
                    &page.to_string(),
                    "-l",
                    &page.to_string(),
                    "-singlefile",
                ])
                .arg(path)
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .ok()?;
            if !out.status.success() || out.stdout.is_empty() {
                return None;
            }
            let img = image::load_from_memory(&out.stdout).ok()?;
            let dims = img.dimensions();
            let lines = render_image_halfblocks(&img, max_cols, max_rows);
            Some(VisualPreview {
                label: format!("PDF page {page}"),
                natural_dims: dims,
                lines,
            })
        }
        _ => None,
    }
}

/// Spawns a one-shot background thread to decode an image/video/PDF frame without blocking UI input.
pub fn spawn_visual_preview(
    tx: Sender<VisualPreviewResult>,
    seq: u64,
    key: VisualCacheKey,
    hit: SearchHit,
) {
    std::thread::spawn(move || {
        let preview = decode_visual_preview(&hit, key.cols, key.rows);
        let _ = tx.send(VisualPreviewResult { seq, key, preview });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};

    #[test]
    fn halfblock_renderer_maps_top_and_bottom_pixels() {
        let mut rgba = RgbaImage::new(4, 4);
        for x in 0..4 {
            for y in 0..2 {
                rgba.put_pixel(x, y, Rgba([220, 100, 40, 255]));
            }
            for y in 2..4 {
                rgba.put_pixel(x, y, Rgba([30, 80, 160, 255]));
            }
        }
        let img = DynamicImage::ImageRgba8(rgba);
        let lines = render_image_halfblocks(&img, 4, 2);
        assert_eq!(lines.len(), 2);
        // Row 0: both top & bottom come from upper orange half
        assert_eq!(lines[0].spans[0].content, "▀▀▀▀");
        assert_eq!(lines[0].spans[0].style.fg, Some(Color::Rgb(220, 100, 40)));
        assert_eq!(lines[0].spans[0].style.bg, Some(Color::Rgb(220, 100, 40)));
        // Row 1: lower blue half
        assert_eq!(lines[1].spans[0].style.fg, Some(Color::Rgb(30, 80, 160)));
        assert_eq!(lines[1].spans[0].style.bg, Some(Color::Rgb(30, 80, 160)));
    }

    #[test]
    fn query_term_highlighter_marks_case_insensitive_matches() {
        let terms = extract_highlight_terms("Rust async");
        let spans = highlight_query_terms("Async RUST code", Style::default().fg(TEXT_CODE), &terms);
        let highlighted: Vec<&str> = spans
            .iter()
            .filter(|s| s.style.bg == Some(MATCH_BG))
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(highlighted, vec!["Async", "RUST"]);
    }

    #[test]
    fn text_preview_highlights_matched_line_range_with_context() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("demo.rs");
        let body = (1..=25)
            .map(|i| format!("pub fn item_{i}() {{ let value = {i}; }}"))
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&file, body).unwrap();

        let hit = SearchHit {
            path: file.to_string_lossy().into_owned(),
            rel_path: "demo.rs".into(),
            kind: FileKind::Code,
            locator: "L10-L12".into(),
            line_start: Some(10),
            line_end: Some(12),
            page_start: None,
            page_end: None,
            time_start_secs: None,
            time_end_secs: None,
            snippet: "fallback".into(),
            score: 0.9,
            vector_score: Some(0.85),
            keyword_rank: Some(1),
            matching_chunks: 1,
        };
        let prev = build_text_preview(&hit, "item_10");
        assert!(prev.total_lines >= 15);
        assert!(prev.file_size.is_some());
        // Context begins at line 4 (10 - 6), so initial scroll points right near line 10.
        assert!(prev.initial_scroll > 0);
    }
}
