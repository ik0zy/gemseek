pub mod image;
pub mod pdf;
pub mod text;

use std::fmt;

use crate::types::{ChunkDraft, ChunkPayload, FileKind};

/// Raw inline payload cap (~18.7 MB base64, safely below Gemini's 20 MB inline data cap).
pub const MAX_INLINE_BYTES: usize = 14 * 1024 * 1024;

/// Reason a file could not be chunked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkipReason {
    Empty,
    BinaryOrNonUtf8,
    EncryptedPdf,
    TooLarge(String),
    UnsupportedModel(String),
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

/// Dispatches file bytes to the appropriate modality chunker.
pub fn chunk_file(
    kind: FileKind,
    ext: &str,
    bytes: &[u8],
    model: &str,
    dimensions: usize,
    pdf_pages_per_chunk: usize,
) -> ChunkOutcome {
    if model.starts_with("gemini-embedding-001") && matches!(kind, FileKind::Image | FileKind::Pdf) {
        return ChunkOutcome::Skipped(SkipReason::UnsupportedModel(
            "gemini-embedding-001 supports text/code only; use gemini-embedding-2 for PDFs and images"
                .to_string(),
        ));
    }

    match kind {
        FileKind::Text | FileKind::Code => text::chunk_text(kind, bytes, model, dimensions),
        FileKind::Image => image::chunk_image(ext, bytes, model, dimensions),
        FileKind::Pdf => pdf::chunk_pdf(bytes, model, dimensions, pdf_pages_per_chunk),
    }
}
