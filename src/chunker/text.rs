use crate::chunker::{ChunkOutcome, SkipReason, compute_chunk_hash};
use crate::types::{ChunkDraft, ChunkPayload, FileKind};

pub const MAX_CHARS: usize = 2_400;
pub const OVERLAP_CHARS: usize = 320;

/// Chunks UTF-8 text or code into overlapping line-aware segments with 1-based line ranges.
pub fn chunk_text(kind: FileKind, bytes: &[u8], model: &str, dimensions: usize) -> ChunkOutcome {
    let probe_len = bytes.len().min(8192);
    if bytes[..probe_len].contains(&0u8) {
        return ChunkOutcome::Skipped(SkipReason::BinaryOrNonUtf8);
    }

    let Ok(text) = std::str::from_utf8(bytes) else {
        return ChunkOutcome::Skipped(SkipReason::BinaryOrNonUtf8);
    };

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
                    push_chunk(
                        &mut chunks,
                        kind,
                        model,
                        dimensions,
                        line_no,
                        line_no,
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
            push_chunk(
                &mut chunks,
                kind,
                model,
                dimensions,
                line_start,
                line_end,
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

fn push_chunk(
    chunks: &mut Vec<ChunkDraft>,
    kind: FileKind,
    model: &str,
    dimensions: usize,
    line_start: usize,
    line_end: usize,
    text: String,
) {
    let chunk_index = chunks.len();
    let locator = if line_start == line_end {
        format!("L{line_start}")
    } else {
        format!("L{line_start}-L{line_end}")
    };
    let estimated_tokens = (text.chars().count() as u64).div_ceil(4).max(1);
    let fts_content = text.clone();
    let payload = ChunkPayload::Text(text);
    let chunk_hash = compute_chunk_hash(model, dimensions, kind, &payload);

    chunks.push(ChunkDraft {
        chunk_index,
        chunk_hash,
        locator,
        line_start: Some(line_start),
        line_end: Some(line_end),
        page_start: None,
        page_end: None,
        fts_content,
        payload,
        estimated_tokens,
        estimated_visual_tokens: 0,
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
            chunk_text(FileKind::Text, &[0xff, 0xfe, 0xfd], "gemini-embedding-2", 768),
            ChunkOutcome::Skipped(SkipReason::BinaryOrNonUtf8)
        ));
        assert!(matches!(
            chunk_text(FileKind::Text, b"   \n\t  \n", "gemini-embedding-2", 768),
            ChunkOutcome::Skipped(SkipReason::Empty)
        ));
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
}
