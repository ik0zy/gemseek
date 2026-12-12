pub mod audio;
pub mod doc;
pub mod image;
pub mod pdf;
pub mod text;
pub mod video;

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::config::{
    DEFAULT_AUDIO_CHUNK_SECS, DEFAULT_PDF_PAGES_PER_CHUNK, DEFAULT_VIDEO_CHUNK_SECS,
};
use crate::types::{ChunkDraft, ChunkPayload, FileKind, TokenEstimate};

/// Raw inline payload cap (~18.7 MB base64, safely below Gemini's 20 MB inline data cap).
pub const MAX_INLINE_BYTES: usize = 14 * 1024 * 1024;

/// Configuration governing how files of each modality are split and transcoded.
#[derive(Debug, Clone)]
pub struct ChunkerConfig {
    pub model: String,
    pub dimensions: usize,
    pub pdf_pages_per_chunk: usize,
    pub audio_chunk_secs: usize,
    pub video_chunk_secs: usize,
    pub video_audio: bool,
    pub visual_docs: bool,
}

impl ChunkerConfig {
    pub fn new(model: impl Into<String>, dimensions: usize) -> Self {
        Self {
            model: model.into(),
            dimensions,
            pdf_pages_per_chunk: DEFAULT_PDF_PAGES_PER_CHUNK,
            audio_chunk_secs: DEFAULT_AUDIO_CHUNK_SECS,
            video_chunk_secs: DEFAULT_VIDEO_CHUNK_SECS,
            video_audio: true,
            visual_docs: false,
        }
    }
}

/// Reason a file could not be chunked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkipReason {
    Empty,
    BinaryOrNonUtf8,
    EncryptedPdf,
    TooLarge(String),
    UnsupportedModel(String),
    MissingTool(String),
    ParseError(String),
}

impl fmt::Display for SkipReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SkipReason::Empty => f.write_str("empty file"),
            SkipReason::BinaryOrNonUtf8 => f.write_str("binary or non-UTF-8 content"),
            SkipReason::EncryptedPdf => f.write_str("encrypted PDF"),
            SkipReason::TooLarge(msg) => write!(f, "too large: {msg}"),
            SkipReason::UnsupportedModel(msg) => write!(f, "unsupported for model: {msg}"),
            SkipReason::MissingTool(msg) => write!(f, "missing external tool: {msg}"),
            SkipReason::ParseError(msg) => write!(f, "parse error: {msg}"),
        }
    }
}

/// Output of chunking one file.
#[derive(Debug, Clone)]
pub enum ChunkOutcome {
    Chunks {
        chunks: Vec<ChunkDraft>,
        warnings: Vec<String>,
    },
    Skipped(SkipReason),
}

/// Result of a fast `--dry-run` estimate (avoids transcoding multi-GB audio/video).
#[derive(Debug, Clone)]
pub enum DryRunEstimate {
    Exact {
        chunks: Vec<ChunkDraft>,
        warnings: Vec<String>,
    },
    Estimated {
        chunk_count: usize,
        tokens: TokenEstimate,
        warnings: Vec<String>,
    },
    Skipped(SkipReason),
}

/// Computes a deterministic blake3 hash binding model, dimensions, kind, and payload bytes.
pub fn compute_chunk_hash(
    model: &str,
    dimensions: usize,
    kind: FileKind,
    payload: &ChunkPayload,
) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(model.as_bytes());
    hasher.update(&[0u8]);
    hasher.update(&(dimensions as u32).to_le_bytes());
    hasher.update(kind.as_str().as_bytes());
    hasher.update(&[0u8]);
    match payload {
        ChunkPayload::Text(s) => {
            hasher.update(b"text");
            hasher.update(&[0u8]);
            hasher.update(s.as_bytes());
        }
        ChunkPayload::InlineData { mime_type, data } => {
            hasher.update(b"inline");
            hasher.update(&[0u8]);
            hasher.update(mime_type.as_bytes());
            hasher.update(&[0u8]);
            hasher.update(data);
        }
    }
    hasher.finalize().to_hex().to_string()
}

/// Dispatches a file on disk to the appropriate modality chunker without loading large media into RAM.
pub fn chunk_file_path(
    path: &Path,
    kind: FileKind,
    ext: &str,
    cfg: &ChunkerConfig,
) -> ChunkOutcome {
    if cfg.model.starts_with("gemini-embedding-001")
        && matches!(
            kind,
            FileKind::Image | FileKind::Pdf | FileKind::Audio | FileKind::Video
        )
    {
        return ChunkOutcome::Skipped(SkipReason::UnsupportedModel(
            "gemini-embedding-001 supports text/code/extracted docs only; use gemini-embedding-2 for PDFs, images, audio, and video"
                .to_string(),
        ));
    }

    match kind {
        FileKind::Text | FileKind::Code => match fs::read(path) {
            Ok(bytes) => text::chunk_text_with_ext(kind, ext, &bytes, &cfg.model, cfg.dimensions),
            Err(e) => ChunkOutcome::Skipped(SkipReason::ParseError(format!("read failed: {e}"))),
        },
        FileKind::Doc => doc::chunk_doc(path, ext, cfg),
        FileKind::Pdf => match fs::read(path) {
            Ok(bytes) => {
                pdf::chunk_pdf(&bytes, &cfg.model, cfg.dimensions, cfg.pdf_pages_per_chunk)
            }
            Err(e) => ChunkOutcome::Skipped(SkipReason::ParseError(format!("read failed: {e}"))),
        },
        FileKind::Image => image::chunk_image_path(path, ext, &cfg.model, cfg.dimensions),
        FileKind::Audio => audio::chunk_audio(path, ext, cfg),
        FileKind::Video => video::chunk_video(path, ext, cfg),
    }
}

/// Produces a fast dry-run estimate (uses `ffprobe` only for audio/video; exact chunking for docs/text).
pub fn dry_run_estimate_path(
    path: &Path,
    kind: FileKind,
    ext: &str,
    cfg: &ChunkerConfig,
) -> DryRunEstimate {
    if cfg.model.starts_with("gemini-embedding-001")
        && matches!(
            kind,
            FileKind::Image | FileKind::Pdf | FileKind::Audio | FileKind::Video
        )
    {
        return DryRunEstimate::Skipped(SkipReason::UnsupportedModel(
            "gemini-embedding-001 supports text/code/extracted docs only; use gemini-embedding-2 for PDFs, images, audio, and video"
                .to_string(),
        ));
    }

    match kind {
        FileKind::Audio => audio::dry_run_estimate_audio(path, cfg),
        FileKind::Video => video::dry_run_estimate_video(path, cfg),
        _ => match chunk_file_path(path, kind, ext, cfg) {
            ChunkOutcome::Chunks { chunks, warnings } => DryRunEstimate::Exact { chunks, warnings },
            ChunkOutcome::Skipped(reason) => DryRunEstimate::Skipped(reason),
        },
    }
}

/// Formats seconds into `MM:SS` (or `HH:MM:SS` when >= 1 hour).
pub fn format_mmss(secs: u64) -> String {
    if secs >= 3600 {
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        let s = secs % 60;
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        let m = secs / 60;
        let s = secs % 60;
        format!("{m:02}:{s:02}")
    }
}

/// Computes overlapping `[start_sec, end_sec]` windows covering `duration_secs`.
pub fn compute_media_windows(
    duration_secs: f64,
    chunk_secs: usize,
    overlap_secs: usize,
) -> Vec<(u64, u64)> {
    if !duration_secs.is_finite() || duration_secs <= 0.0 {
        return Vec::new();
    }
    let total = duration_secs.ceil().max(1.0) as u64;
    let win = (chunk_secs as u64).max(1);
    if total <= win {
        return vec![(0, total)];
    }

    let overlap = (overlap_secs as u64).min(win.saturating_sub(1));
    let step = win.saturating_sub(overlap).max(1);

    let mut windows = Vec::new();
    let mut start = 0u64;
    while start < total {
        let end = (start + win).min(total);
        windows.push((start, end));
        if end >= total {
            break;
        }
        start = start.saturating_add(step);
    }
    windows
}

/// RAII temporary directory removed automatically on drop.
pub struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    pub fn new(prefix: &str) -> std::io::Result<Self> {
        static COUNTER: AtomicU64 = AtomicU64::new(1);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("{prefix}-{pid}-{id}"));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_timestamps_and_overlapping_windows() {
        assert_eq!(format_mmss(0), "00:00");
        assert_eq!(format_mmss(65), "01:05");
        assert_eq!(format_mmss(3661), "01:01:01");

        assert_eq!(compute_media_windows(45.0, 60, 5), vec![(0, 45)]);
        assert_eq!(
            compute_media_windows(130.0, 60, 5),
            vec![(0, 60), (55, 115), (110, 130)]
        );
        assert!(compute_media_windows(0.0, 60, 5).is_empty());
    }
}
