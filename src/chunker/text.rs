use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;

use crate::chunker::{ChunkOutcome, SkipReason, compute_chunk_hash, format_mmss};
use crate::types::{ChunkDraft, ChunkPayload, FileKind, TokenEstimate};

pub const MAX_CHARS: usize = 2_400;
pub const OVERLAP_CHARS: usize = 320;

/// Decodes UTF-8, UTF-16LE/BE (with BOM), or Windows-1252 text while rejecting binary NUL files.
pub fn decode_text_bytes(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        return Some(String::new());
    }
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        let rest = &bytes[3..];
        return Some(match std::str::from_utf8(rest) {
            Ok(s) => s.to_string(),
            Err(_) => encoding_rs::WINDOWS_1252.decode(rest).0.into_owned(),
        });
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let (cow, _, _) = encoding_rs::UTF_16LE.decode(&bytes[2..]);
        return Some(cow.into_owned());
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let (cow, _, _) = encoding_rs::UTF_16BE.decode(&bytes[2..]);
        return Some(cow.into_owned());
    }

    let probe_len = bytes.len().min(8192);
    if bytes[..probe_len].contains(&0u8) {
        return None;
    }

    match std::str::from_utf8(bytes) {
        Ok(s) => Some(s.to_string()),
        Err(_) => Some(encoding_rs::WINDOWS_1252.decode(bytes).0.into_owned()),
    }
}

/// Chunks text/code bytes, applying format-aware parsers for `.ipynb`, subtitles, and emails.
pub fn chunk_text_with_ext(
    kind: FileKind,
    ext: &str,
    bytes: &[u8],
    model: &str,
    dimensions: usize,
) -> ChunkOutcome {
    let Some(text) = decode_text_bytes(bytes) else {
        return ChunkOutcome::Skipped(SkipReason::BinaryOrNonUtf8);
    };
    if text.trim().is_empty() {
        return ChunkOutcome::Skipped(SkipReason::Empty);
    }

    match ext {
        "ipynb" => {
            if let Some(outcome) = chunk_ipynb(&text, kind, model, dimensions) {
                return outcome;
            }
            chunk_plain_text(kind, &text, model, dimensions)
        }
        "srt" | "vtt" | "ass" | "ssa" => chunk_subtitles(ext, &text, kind, model, dimensions),
        "lrc" => chunk_lrc(&text, kind, model, dimensions),
        "eml" | "mhtml" | "mht" => chunk_email(&text, kind, model, dimensions),
        _ => chunk_plain_text(kind, &text, model, dimensions),
    }
}

/// Backwards-compatible entry point for plain text/code byte slices.
pub fn chunk_text(kind: FileKind, bytes: &[u8], model: &str, dimensions: usize) -> ChunkOutcome {
    chunk_text_with_ext(kind, "", bytes, model, dimensions)
}

/// Chunks plain UTF-8 text or code into overlapping line-aware segments with 1-based line ranges.
pub fn chunk_plain_text(
    kind: FileKind,
    text: &str,
    model: &str,
    dimensions: usize,
) -> ChunkOutcome {
    if text.trim().is_empty() {
        return ChunkOutcome::Skipped(SkipReason::Empty);
    }

    let lines: Vec<(usize, &str)> = text
        .lines()
        .enumerate()
        .map(|(idx, line)| (idx + 1, line))
        .collect();

    if lines.is_empty() {
        return ChunkOutcome::Skipped(SkipReason::Empty);
    }

    let mut chunks = Vec::new();
    let mut idx = 0usize;

    while idx < lines.len() {
        let (line_no, line_str) = lines[idx];
        if line_str.chars().count() > MAX_CHARS {
            for slice in split_long_line(line_str, MAX_CHARS, OVERLAP_CHARS) {
                if !slice.trim().is_empty() {
                    push_text_chunk(
                        &mut chunks,
                        kind,
                        model,
                        dimensions,
                        format!("L{line_no}"),
                        Some(line_no),
                        Some(line_no),
                        None,
                        None,
                        slice,
                    );
                }
            }
            idx += 1;
            continue;
        }

        let chunk_start_idx = idx;
        let mut chunk_end_idx = idx;
        let mut total_chars = 0usize;

        while chunk_end_idx < lines.len() {
            let candidate = lines[chunk_end_idx].1;
            let candidate_chars = candidate.chars().count();
            if chunk_end_idx > chunk_start_idx && candidate_chars > MAX_CHARS {
                break;
            }
            let sep_chars = usize::from(chunk_end_idx > chunk_start_idx);
            if chunk_end_idx > chunk_start_idx
                && total_chars + sep_chars + candidate_chars > MAX_CHARS
            {
                break;
            }
            total_chars += sep_chars + candidate_chars;
            chunk_end_idx += 1;
        }

        let joined = lines[chunk_start_idx..chunk_end_idx]
            .iter()
            .map(|(_, l)| *l)
            .collect::<Vec<_>>()
            .join("\n");

        if !joined.trim().is_empty() {
            let line_start = lines[chunk_start_idx].0;
            let line_end = lines[chunk_end_idx - 1].0;
            let locator = if line_start == line_end {
                format!("L{line_start}")
            } else {
                format!("L{line_start}-L{line_end}")
            };
            push_text_chunk(
                &mut chunks,
                kind,
                model,
                dimensions,
                locator,
                Some(line_start),
                Some(line_end),
                None,
                None,
                joined,
            );
        }

        if chunk_end_idx >= lines.len() {
            break;
        }

        let mut next_idx = chunk_end_idx;
        let mut overlap = 0usize;
        while next_idx > chunk_start_idx + 1 {
            let prev_chars = lines[next_idx - 1].1.chars().count() + 1;
            if overlap + prev_chars > OVERLAP_CHARS {
                break;
            }
            overlap += prev_chars;
            next_idx -= 1;
        }
        idx = next_idx;
    }

    if chunks.is_empty() {
        return ChunkOutcome::Skipped(SkipReason::Empty);
    }

    ChunkOutcome::Chunks {
        chunks,
        warnings: Vec::new(),
    }
}

/// Chunks named logical sections (e.g., slides, chapters, sheets) while preserving section locators.
pub fn chunk_named_sections(
    kind: FileKind,
    sections: &[(String, String)],
    model: &str,
    dimensions: usize,
) -> ChunkOutcome {
    let mut chunks = Vec::new();
    for (label, content) in sections {
        let trimmed = content.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.chars().count() <= MAX_CHARS {
            push_text_chunk(
                &mut chunks,
                kind,
                model,
                dimensions,
                label.clone(),
                None,
                None,
                None,
                None,
                trimmed.to_string(),
            );
        } else {
            let slices = split_text_paragraphs(trimmed, MAX_CHARS, OVERLAP_CHARS);
            let multi = slices.len() > 1;
            for (part_idx, part) in slices.into_iter().enumerate() {
                if part.trim().is_empty() {
                    continue;
                }
                let loc = if multi {
                    format!("{label} (part {})", part_idx + 1)
                } else {
                    label.clone()
                };
                push_text_chunk(
                    &mut chunks,
                    kind,
                    model,
                    dimensions,
                    loc,
                    None,
                    None,
                    None,
                    None,
                    part,
                );
            }
        }
    }

    if chunks.is_empty() {
        return ChunkOutcome::Skipped(SkipReason::Empty);
    }

    ChunkOutcome::Chunks {
        chunks,
        warnings: Vec::new(),
    }
}

fn split_text_paragraphs(text: &str, max_chars: usize, overlap_chars: usize) -> Vec<String> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    let mut idx = 0usize;
    while idx < lines.len() {
        if lines[idx].chars().count() > max_chars {
            out.extend(split_long_line(lines[idx], max_chars, overlap_chars));
            idx += 1;
            continue;
        }
        let start = idx;
        let mut end = idx;
        let mut chars = 0usize;
        while end < lines.len() {
            let l_chars = lines[end].chars().count();
            if end > start && (l_chars > max_chars || chars + 1 + l_chars > max_chars) {
                break;
            }
            chars += l_chars + usize::from(end > start);
            end += 1;
        }
        out.push(lines[start..end].join("\n"));
        if end >= lines.len() {
            break;
        }
        let mut next = end;
        let mut ov = 0usize;
        while next > start + 1 {
            let c = lines[next - 1].chars().count() + 1;
            if ov + c > overlap_chars {
                break;
            }
            ov += c;
            next -= 1;
        }
        idx = next;
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn push_text_chunk(
    chunks: &mut Vec<ChunkDraft>,
    kind: FileKind,
    model: &str,
    dimensions: usize,
    locator: String,
    line_start: Option<usize>,
    line_end: Option<usize>,
    time_start_secs: Option<u64>,
    time_end_secs: Option<u64>,
    text: String,
) {
    let chunk_index = chunks.len();
    let estimated_tokens = (text.chars().count() as u64).div_ceil(4).max(1);
    let fts_content = text.clone();
    let payload = ChunkPayload::Text(text);
    let chunk_hash = compute_chunk_hash(model, dimensions, kind, &payload);

    chunks.push(ChunkDraft {
        chunk_index,
        chunk_hash,
        locator,
        line_start,
        line_end,
        page_start: None,
        page_end: None,
        time_start_secs,
        time_end_secs,
        fts_content,
        payload,
        estimated_tokens,
        token_estimate: TokenEstimate::text_only(estimated_tokens),
    });
}

fn split_long_line(line: &str, max_chars: usize, overlap_chars: usize) -> Vec<String> {
    let offsets: Vec<usize> = line
        .char_indices()
        .map(|(b, _)| b)
        .chain(std::iter::once(line.len()))
        .collect();
    let char_len = offsets.len() - 1;
    let step = max_chars.saturating_sub(overlap_chars).max(1);

    let mut out = Vec::new();
    let mut start = 0usize;
    while start < char_len {
        let end = (start + max_chars).min(char_len);
        out.push(line[offsets[start]..offsets[end]].to_string());
        if end == char_len {
            break;
        }
        start += step;
    }
    out
}

fn chunk_ipynb(raw: &str, kind: FileKind, model: &str, dimensions: usize) -> Option<ChunkOutcome> {
    let v: serde_json::Value = serde_json::from_str(raw).ok()?;
    let cells = v.get("cells")?.as_array()?;
    let mut sections: Vec<(String, String)> = Vec::new();
    let mut cur_buf = String::new();
    let mut cur_start = 0usize;
    let mut cur_end = 0usize;

    for (idx, cell) in cells.iter().enumerate() {
        let cell_no = idx + 1;
        let cell_type = cell
            .get("cell_type")
            .and_then(|c| c.as_str())
            .unwrap_or("code");
        let source = json_string_or_lines(cell.get("source"));
        if source.trim().is_empty() {
            continue;
        }

        let mut cell_text = format!("# Cell {cell_no} ({cell_type})\n{source}");

        // Include short plain-text outputs only (skip base64 images & huge tables).
        if let Some(outputs) = cell.get("outputs").and_then(|o| o.as_array()) {
            let mut out_text = String::new();
            for o in outputs {
                let text_part = json_string_or_lines(o.get("text")).or_else_empty(|| {
                    o.get("data")
                        .map(|d| json_string_or_lines(d.get("text/plain")))
                        .unwrap_or_default()
                });
                if !text_part.trim().is_empty() {
                    if !out_text.is_empty() {
                        out_text.push('\n');
                    }
                    out_text.push_str(text_part.trim());
                }
                if out_text.chars().count() >= 600 {
                    break;
                }
            }
            if !out_text.is_empty() {
                let truncated: String = out_text.chars().take(600).collect();
                cell_text.push_str("\n# Output:\n");
                cell_text.push_str(&truncated);
            }
        }

        if !cur_buf.is_empty()
            && cur_buf.chars().count() + cell_text.chars().count() + 2 > MAX_CHARS
        {
            let loc = if cur_start == cur_end {
                format!("cell {cur_start}")
            } else {
                format!("cells {cur_start}-{cur_end}")
            };
            sections.push((loc, std::mem::take(&mut cur_buf)));
            cur_start = cell_no;
        }
        if cur_buf.is_empty() {
            cur_start = cell_no;
        } else {
            cur_buf.push_str("\n\n");
        }
        cur_buf.push_str(&cell_text);
        cur_end = cell_no;
    }

    if !cur_buf.is_empty() {
        let loc = if cur_start == cur_end {
            format!("cell {cur_start}")
        } else {
            format!("cells {cur_start}-{cur_end}")
        };
        sections.push((loc, cur_buf));
    }

    Some(chunk_named_sections(kind, &sections, model, dimensions))
}

trait EmptyFallback {
    fn or_else_empty<F: FnOnce() -> String>(self, f: F) -> String;
}

impl EmptyFallback for String {
    fn or_else_empty<F: FnOnce() -> String>(self, f: F) -> String {
        if self.trim().is_empty() { f() } else { self }
    }
}

fn json_string_or_lines(val: Option<&serde_json::Value>) -> String {
    match val {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Array(arr)) => arr
            .iter()
            .filter_map(|v| v.as_str())
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

/// Parses SRT / VTT timed dialogue cues into `(start_secs, end_secs, clean_text)`.
pub fn parse_srt_cues(raw: &str) -> Vec<(u64, u64, String)> {
    let mut cues = Vec::new();
    let lines: Vec<&str> = raw.lines().collect();
    let mut i = 0usize;
    while i < lines.len() {
        let line = lines[i].trim();
        if line.contains("-->")
            && let Some((start, end)) = parse_arrow_timestamps(line)
        {
            i += 1;
            let mut text_lines = Vec::new();
            while i < lines.len() && !lines[i].trim().is_empty() {
                let cleaned = strip_subtitle_markup(lines[i].trim());
                if !cleaned.is_empty() {
                    text_lines.push(cleaned);
                }
                i += 1;
            }
            if !text_lines.is_empty() {
                cues.push((start, end, text_lines.join(" ")));
            }
            continue;
        }
        i += 1;
    }
    cues
}

fn parse_ass_cues(raw: &str) -> Vec<(u64, u64, String)> {
    let mut cues = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Dialogue:") {
            let fields: Vec<&str> = rest.splitn(10, ',').collect();
            if fields.len() == 10
                && let (Some(start), Some(end)) = (
                    parse_hms_secs(fields[1].trim()),
                    parse_hms_secs(fields[2].trim()),
                )
            {
                let cleaned = strip_subtitle_markup(fields[9].replace("\\N", " ").trim());
                if !cleaned.is_empty() {
                    cues.push((start, end, cleaned));
                }
            }
        }
    }
    cues
}

fn parse_arrow_timestamps(line: &str) -> Option<(u64, u64)> {
    let (left, right) = line.split_once("-->")?;
    let start = parse_hms_secs(left.trim())?;
    let end_tok = right.split_whitespace().next()?;
    let end = parse_hms_secs(end_tok)?;
    Some((start, end.max(start)))
}

fn parse_hms_secs(ts: &str) -> Option<u64> {
    let main = ts.split([',', '.']).next()?.trim();
    let parts: Vec<u64> = main
        .split(':')
        .map(|p| p.trim().parse::<u64>().ok())
        .collect::<Option<Vec<_>>>()?;
    match parts.as_slice() {
        [h, m, s] => Some(h * 3600 + m * 60 + s),
        [m, s] => Some(m * 60 + s),
        _ => None,
    }
}

fn strip_subtitle_markup(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_angle = false;
    let mut in_brace = false;
    for ch in s.chars() {
        match ch {
            '<' => in_angle = true,
            '>' if in_angle => in_angle = false,
            '{' => in_brace = true,
            '}' if in_brace => in_brace = false,
            _ if !in_angle && !in_brace => out.push(ch),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Parses LRC timed lyric lines into sorted `(start_secs, end_secs, clean_text)` cues.
/// Supports `[mm:ss.xx]`, `[mm:ss.xxx]`, `[mm:ss:xx]`, `[mm:ss]`, multi-timestamp chorus lines
/// (`[00:45.00][01:50.20]Chorus`), and enhanced `<mm:ss.xx>` inline word timestamps.
pub fn parse_lrc_cues(raw: &str) -> Vec<(u64, u64, String)> {
    let mut raw_cues: Vec<(u64, String)> = Vec::new();
    for line in raw.lines() {
        let mut rest = line.trim();
        let mut timestamps = Vec::new();
        while let Some(after_open) = rest.strip_prefix('[') {
            let Some(close_idx) = after_open.find(']') else {
                break;
            };
            let inside = &after_open[..close_idx];
            if let Some(secs) = parse_lrc_timestamp(inside) {
                timestamps.push(secs);
                rest = after_open[close_idx + 1..].trim_start();
            } else {
                break;
            }
        }
        if timestamps.is_empty() {
            continue;
        }
        let cleaned = strip_subtitle_markup(rest);
        if cleaned.is_empty() {
            continue;
        }
        for ts in timestamps {
            raw_cues.push((ts, cleaned.clone()));
        }
    }

    if raw_cues.is_empty() {
        return Vec::new();
    }

    raw_cues.sort_by_key(|(ts, _)| *ts);
    let mut cues = Vec::with_capacity(raw_cues.len());
    for i in 0..raw_cues.len() {
        let (start, ref text) = raw_cues[i];
        let end = if i + 1 < raw_cues.len() {
            raw_cues[i + 1].0.max(start)
        } else {
            start.saturating_add(5)
        };
        cues.push((start, end, text.clone()));
    }
    cues
}

fn parse_lrc_timestamp(tag: &str) -> Option<u64> {
    let tag = tag.trim();
    let (m_str, rest) = tag.split_once(':')?;
    if m_str.is_empty() || !m_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let s_str = rest.split(['.', ':']).next()?;
    if s_str.is_empty() || !s_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mins = m_str.parse::<u64>().ok()?;
    let secs = s_str.parse::<u64>().ok()?;
    Some(mins.saturating_mul(60).saturating_add(secs))
}

fn parse_lrc_metadata(raw: &str) -> Vec<String> {
    let mut headers = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        let Some(inner) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
            continue;
        };
        let Some((k, v)) = inner.split_once(':') else {
            continue;
        };
        let val = v.trim();
        if val.is_empty() {
            continue;
        }
        match k.trim().to_ascii_lowercase().as_str() {
            "ti" => headers.push(format!("title: {val}")),
            "ar" => headers.push(format!("artist: {val}")),
            "al" => headers.push(format!("album: {val}")),
            _ => {}
        }
    }
    headers
}

fn chunk_lrc(raw: &str, kind: FileKind, model: &str, dimensions: usize) -> ChunkOutcome {
    let cues = parse_lrc_cues(raw);
    if cues.is_empty() {
        return chunk_plain_text(kind, raw, model, dimensions);
    }

    let meta = parse_lrc_metadata(raw);
    let mut chunks = Vec::new();
    let mut buf = if meta.is_empty() {
        String::new()
    } else {
        meta.join(" | ")
    };
    let mut win_start = cues[0].0;
    let mut win_end = cues[0].1;

    for (start, end, text) in cues {
        if !buf.is_empty() && buf.chars().count() + text.chars().count() + 1 > 2_000 {
            let locator = format!("{}-{}", format_mmss(win_start), format_mmss(win_end));
            push_text_chunk(
                &mut chunks,
                kind,
                model,
                dimensions,
                locator,
                None,
                None,
                Some(win_start),
                Some(win_end),
                std::mem::take(&mut buf),
            );
            win_start = start;
        }
        if buf.is_empty() {
            win_start = start;
        } else {
            buf.push('\n');
        }
        buf.push_str(&text);
        win_end = win_end.max(end);
    }

    if !buf.is_empty() {
        let locator = format!("{}-{}", format_mmss(win_start), format_mmss(win_end));
        push_text_chunk(
            &mut chunks,
            kind,
            model,
            dimensions,
            locator,
            None,
            None,
            Some(win_start),
            Some(win_end),
            buf,
        );
    }

    if chunks.is_empty() {
        ChunkOutcome::Skipped(SkipReason::Empty)
    } else {
        ChunkOutcome::Chunks {
            chunks,
            warnings: Vec::new(),
        }
    }
}

fn chunk_subtitles(
    ext: &str,
    raw: &str,
    kind: FileKind,
    model: &str,
    dimensions: usize,
) -> ChunkOutcome {
    let cues = if matches!(ext, "ass" | "ssa") {
        parse_ass_cues(raw)
    } else {
        parse_srt_cues(raw)
    };

    if cues.is_empty() {
        return chunk_plain_text(kind, raw, model, dimensions);
    }

    let mut chunks = Vec::new();
    let mut buf = String::new();
    let mut win_start = cues[0].0;
    let mut win_end = cues[0].1;

    for (start, end, text) in cues {
        if !buf.is_empty() && buf.chars().count() + text.chars().count() + 1 > 2_000 {
            let locator = format!("{}-{}", format_mmss(win_start), format_mmss(win_end));
            push_text_chunk(
                &mut chunks,
                kind,
                model,
                dimensions,
                locator,
                None,
                None,
                Some(win_start),
                Some(win_end),
                std::mem::take(&mut buf),
            );
            win_start = start;
        }
        if buf.is_empty() {
            win_start = start;
        } else {
            buf.push('\n');
        }
        buf.push_str(&text);
        win_end = win_end.max(end);
    }

    if !buf.is_empty() {
        let locator = format!("{}-{}", format_mmss(win_start), format_mmss(win_end));
        push_text_chunk(
            &mut chunks,
            kind,
            model,
            dimensions,
            locator,
            None,
            None,
            Some(win_start),
            Some(win_end),
            buf,
        );
    }

    if chunks.is_empty() {
        ChunkOutcome::Skipped(SkipReason::Empty)
    } else {
        ChunkOutcome::Chunks {
            chunks,
            warnings: Vec::new(),
        }
    }
}

fn chunk_email(raw: &str, kind: FileKind, model: &str, dimensions: usize) -> ChunkOutcome {
    let normalized = raw.replace("\r\n", "\n");
    let (header_block, body_block) = normalized
        .split_once("\n\n")
        .unwrap_or((normalized.as_str(), ""));

    let mut meta_lines = Vec::new();
    let mut boundary: Option<String> = None;
    let mut top_ct = String::new();
    let mut top_cte = String::new();

    // Unfold RFC 5322 continuation lines
    let mut unfolded_headers: Vec<String> = Vec::new();
    for line in header_block.lines() {
        if (line.starts_with(' ') || line.starts_with('\t')) && !unfolded_headers.is_empty() {
            if let Some(last) = unfolded_headers.last_mut() {
                last.push(' ');
                last.push_str(line.trim());
            }
        } else {
            unfolded_headers.push(line.to_string());
        }
    }

    for h in &unfolded_headers {
        if let Some((k, v)) = h.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            let val = v.trim();
            match kl.as_str() {
                "subject" | "from" | "to" | "date" => {
                    meta_lines.push(format!("{}: {}", k.trim(), val));
                }
                "content-type" => {
                    top_ct = val.to_ascii_lowercase();
                    if let Some(b) = extract_mime_boundary(val) {
                        boundary = Some(b);
                    }
                }
                "content-transfer-encoding" => {
                    top_cte = val.to_ascii_lowercase();
                }
                _ => {}
            }
        }
    }

    let mut extracted_body = String::new();
    if let Some(b) = boundary {
        let delim = format!("--{b}");
        let mut plain_parts = Vec::new();
        let mut html_parts = Vec::new();
        for part in body_block.split(&delim).skip(1) {
            if part.starts_with("--") {
                break;
            }
            let part = part.trim_start_matches('\n');
            let (p_hdr, p_body) = part.split_once("\n\n").unwrap_or(("", part));
            let p_hdr_low = p_hdr.to_ascii_lowercase();
            if p_hdr_low.contains("content-disposition: attachment") {
                continue;
            }
            let p_cte = extract_header_value(p_hdr, "content-transfer-encoding")
                .unwrap_or_default()
                .to_ascii_lowercase();
            let decoded = decode_transfer_body(p_body.trim(), &p_cte);
            if p_hdr_low.contains("text/plain") {
                plain_parts.push(decoded);
            } else if p_hdr_low.contains("text/html") {
                html_parts.push(strip_html_to_text(&decoded));
            }
        }
        if !plain_parts.is_empty() {
            extracted_body = plain_parts.join("\n\n");
        } else if !html_parts.is_empty() {
            extracted_body = html_parts.join("\n\n");
        }
    } else {
        let decoded = decode_transfer_body(body_block, &top_cte);
        if top_ct.contains("text/html") {
            extracted_body = strip_html_to_text(&decoded);
        } else {
            extracted_body = decoded;
        }
    }

    let mut full = meta_lines.join("\n");
    if !extracted_body.trim().is_empty() {
        if !full.is_empty() {
            full.push_str("\n\n");
        }
        full.push_str(extracted_body.trim());
    }

    if full.trim().is_empty() {
        return chunk_plain_text(kind, raw, model, dimensions);
    }
    chunk_plain_text(kind, &full, model, dimensions)
}

fn extract_mime_boundary(ct: &str) -> Option<String> {
    let lower = ct.to_ascii_lowercase();
    let idx = lower.find("boundary=")?;
    let rest = ct[idx + "boundary=".len()..].trim();
    if let Some(after_quote) = rest.strip_prefix('"') {
        let end = after_quote.find('"')?;
        Some(after_quote[..end].to_string())
    } else {
        let end = rest.find([';', ' ', '\t']).unwrap_or(rest.len());
        Some(rest[..end].to_string())
    }
}

fn extract_header_value(headers: &str, name: &str) -> Option<String> {
    for line in headers.lines() {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case(name)
        {
            return Some(v.trim().to_string());
        }
    }
    None
}

fn decode_transfer_body(body: &str, cte: &str) -> String {
    if cte.contains("base64") {
        let compact: String = body.chars().filter(|c| !c.is_whitespace()).collect();
        if let Ok(bytes) = BASE64_STANDARD.decode(compact) {
            return String::from_utf8_lossy(&bytes).into_owned();
        }
    }
    if cte.contains("quoted-printable") {
        return decode_quoted_printable(body);
    }
    body.to_string()
}

fn decode_quoted_printable(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'=' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                i += 2;
                continue;
            }
            if i + 2 < bytes.len()
                && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
                && let Ok(val) = u8::from_str_radix(hex, 16)
            {
                out.push(val);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Strips HTML/XHTML tags, scripts, and styles into clean readable text.
pub fn strip_html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len() / 2);
    let bytes = html.as_bytes();
    let mut i = 0usize;
    let mut skip_tag: Option<&'static str> = None;

    while i < bytes.len() {
        if bytes[i] == b'<' {
            let start = i + 1;
            let end = bytes[start..]
                .iter()
                .position(|&b| b == b'>')
                .map(|p| start + p)
                .unwrap_or(bytes.len());
            let tag_raw = &html[start..end.min(html.len())];
            let tag_trim = tag_raw.trim();
            let is_closing = tag_trim.starts_with('/');
            let name_slice = tag_trim.trim_start_matches('/');
            let name_end = name_slice
                .find(|c: char| c.is_whitespace() || c == '/')
                .unwrap_or(name_slice.len());
            let tag_name = name_slice[..name_end].to_ascii_lowercase();

            if let Some(active) = skip_tag {
                if is_closing && tag_name == active {
                    skip_tag = None;
                }
            } else if !is_closing {
                match tag_name.as_str() {
                    "script" => skip_tag = Some("script"),
                    "style" => skip_tag = Some("style"),
                    "head" => skip_tag = Some("head"),
                    "br" | "hr" | "p" | "div" | "li" | "tr" | "h1" | "h2" | "h3" | "h4" | "h5"
                    | "h6" | "section" | "article" | "blockquote" => {
                        if !out.ends_with('\n') {
                            out.push('\n');
                        }
                    }
                    "td" | "th" => out.push('\t'),
                    _ => {}
                }
            } else if matches!(
                tag_name.as_str(),
                "p" | "div" | "li" | "tr" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
            ) && !out.ends_with('\n')
            {
                out.push('\n');
            }

            i = (end + 1).min(bytes.len());
            continue;
        }

        if skip_tag.is_some() {
            i += 1;
            continue;
        }

        let next_lt = bytes[i..]
            .iter()
            .position(|&b| b == b'<')
            .map(|p| i + p)
            .unwrap_or(bytes.len());
        let text_chunk = &html[i..next_lt];
        out.push_str(&decode_html_entities(text_chunk));
        i = next_lt;
    }

    let mut clean_lines = Vec::new();
    for line in out.lines() {
        let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if !collapsed.is_empty() {
            clean_lines.push(collapsed);
        }
    }
    clean_lines.join("\n")
}

fn decode_html_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        if let Some(semi) = rest.find(';')
            && semi <= 12
        {
            let entity = &rest[1..semi];
            let replacement = match entity {
                "amp" => Some("&".to_string()),
                "lt" => Some("<".to_string()),
                "gt" => Some(">".to_string()),
                "quot" => Some("\"".to_string()),
                "apos" | "#39" => Some("'".to_string()),
                "nbsp" => Some(" ".to_string()),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    u32::from_str_radix(&entity[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                        .map(|c| c.to_string())
                }
                _ if entity.starts_with('#') => entity[1..]
                    .parse::<u32>()
                    .ok()
                    .and_then(char::from_u32)
                    .map(|c| c.to_string()),
                _ => None,
            };
            if let Some(rep) = replacement {
                out.push_str(&rep);
                rest = &rest[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = &rest[1..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_binary_and_empty_files() {
        assert!(matches!(
            chunk_text(FileKind::Text, b"abc\x00def", "gemini-embedding-2", 768),
            ChunkOutcome::Skipped(SkipReason::BinaryOrNonUtf8)
        ));
        assert!(matches!(
            chunk_text(FileKind::Text, b"   \n\t  \n", "gemini-embedding-2", 768),
            ChunkOutcome::Skipped(SkipReason::Empty)
        ));
    }

    #[test]
    fn decodes_utf16le_bom_and_windows_1252() {
        let mut utf16 = vec![0xFF, 0xFE];
        for cu in "Hello café".encode_utf16() {
            utf16.extend_from_slice(&cu.to_le_bytes());
        }
        let ChunkOutcome::Chunks { chunks, .. } =
            chunk_text(FileKind::Text, &utf16, "gemini-embedding-2", 768)
        else {
            panic!("expected UTF-16LE decoded chunk");
        };
        assert!(chunks[0].fts_content.contains("Hello café"));

        // Windows-1252 `caf\xe9` (invalid UTF-8, no NUL bytes)
        let ChunkOutcome::Chunks { chunks: c2, .. } =
            chunk_text(FileKind::Text, b"caf\xe9 menu", "gemini-embedding-2", 768)
        else {
            panic!("expected Windows-1252 decoded chunk");
        };
        assert!(c2[0].fts_content.contains("café menu"));
    }

    #[test]
    fn chunks_lines_with_overlap_and_line_ranges() {
        let mut content = String::new();
        for i in 1..=120 {
            content.push_str(&format!(
                "line_{i:03}: The quick brown fox jumps over the lazy dog 0123456789.\n"
            ));
        }
        let outcome = chunk_text(
            FileKind::Code,
            content.as_bytes(),
            "gemini-embedding-2",
            768,
        );
        let ChunkOutcome::Chunks { chunks, .. } = outcome else {
            panic!("expected chunks");
        };
        assert!(chunks.len() >= 3);
        assert_eq!(chunks[0].line_start, Some(1));
        assert!(chunks[0].locator.starts_with("L1-L"));
        assert!(chunks[1].line_start.unwrap() <= chunks[0].line_end.unwrap());
        assert_eq!(chunks.last().unwrap().line_end, Some(120));
    }

    #[test]
    fn splits_huge_single_line_with_multibyte_utf8() {
        let line = "🦀".repeat(3000);
        let outcome = chunk_text(FileKind::Text, line.as_bytes(), "gemini-embedding-2", 768);
        let ChunkOutcome::Chunks { chunks, .. } = outcome else {
            panic!("expected chunks");
        };
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].locator, "L1");
        assert_eq!(chunks[1].locator, "L1");
        assert_eq!(chunks[0].fts_content.chars().count(), MAX_CHARS);
    }

    #[test]
    fn parses_ipynb_subtitles_and_eml() {
        let nb = serde_json::json!({
            "cells": [
                {"cell_type": "markdown", "source": ["# Intro\n", "Gradient descent notes"]},
                {"cell_type": "code", "source": ["def train():\n", "    return 42"], "outputs": [
                    {"data": {"text/plain": ["42"], "image/png": "AAAA_HUGE_BASE64_SKIPPED"}}
                ]}
            ]
        })
        .to_string();
        let ChunkOutcome::Chunks { chunks: nb_c, .. } = chunk_text_with_ext(
            FileKind::Code,
            "ipynb",
            nb.as_bytes(),
            "gemini-embedding-2",
            768,
        ) else {
            panic!("expected ipynb chunks");
        };
        assert!(nb_c[0].fts_content.contains("Gradient descent notes"));
        assert!(nb_c[0].fts_content.contains("def train()"));
        assert!(!nb_c[0].fts_content.contains("HUGE_BASE64"));

        let srt = "1\n00:01:05,000 --> 00:01:12,500\n<i>Welcome to the lecture</i>\n\n2\n00:01:13,000 --> 00:01:20,000\nNeural networks explained\n";
        let ChunkOutcome::Chunks { chunks: srt_c, .. } = chunk_text_with_ext(
            FileKind::Text,
            "srt",
            srt.as_bytes(),
            "gemini-embedding-2",
            768,
        ) else {
            panic!("expected srt chunks");
        };
        assert_eq!(srt_c[0].time_start_secs, Some(65));
        assert_eq!(srt_c[0].time_end_secs, Some(80));
        assert_eq!(srt_c[0].locator, "01:05-01:20");
        assert!(srt_c[0].fts_content.contains("Welcome to the lecture"));

        let eml = "From: alice@example.com\nSubject: Quarterly Roadmap\nContent-Type: text/html\n\n<html><body><h1>Goals</h1><p>Ship &amp; scale.</p><script>ignore()</script></body></html>";
        let ChunkOutcome::Chunks { chunks: eml_c, .. } = chunk_text_with_ext(
            FileKind::Text,
            "eml",
            eml.as_bytes(),
            "gemini-embedding-2",
            768,
        ) else {
            panic!("expected eml chunks");
        };
        assert!(eml_c[0].fts_content.contains("Subject: Quarterly Roadmap"));
        assert!(eml_c[0].fts_content.contains("Ship & scale."));
        assert!(!eml_c[0].fts_content.contains("ignore()"));
    }

    #[test]
    fn parses_lrc_lyrics_with_multi_timestamps_and_metadata() {
        let lrc = "\
[ti:Midnight Express]
[ar:The Travelers]
[al:Night Tracks]
[offset:+100]
[00:12.50]Meet me by the <00:13.20>midnight train
[00:45.00][01:50.25]Rolling through the silver rain
[01:10]Quiet city lights below
";
        let cues = parse_lrc_cues(lrc);
        assert_eq!(cues.len(), 4);
        assert_eq!(cues[0].0, 12);
        assert_eq!(cues[0].2, "Meet me by the midnight train");
        assert_eq!(cues[1].0, 45);
        assert_eq!(cues[1].2, "Rolling through the silver rain");
        assert_eq!(cues[2].0, 70);
        assert_eq!(cues[2].2, "Quiet city lights below");
        assert_eq!(cues[3].0, 110);
        assert_eq!(cues[3].2, "Rolling through the silver rain");

        let ChunkOutcome::Chunks { chunks, .. } = chunk_text_with_ext(
            FileKind::Text,
            "lrc",
            lrc.as_bytes(),
            "gemini-embedding-2",
            768,
        ) else {
            panic!("expected lrc chunks");
        };
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].time_start_secs, Some(12));
        assert_eq!(chunks[0].time_end_secs, Some(115));
        assert_eq!(chunks[0].locator, "00:12-01:55");
        assert!(chunks[0].fts_content.contains("title: Midnight Express"));
        assert!(chunks[0].fts_content.contains("artist: The Travelers"));
        assert!(
            chunks[0]
                .fts_content
                .contains("Meet me by the midnight train")
        );
    }
}
