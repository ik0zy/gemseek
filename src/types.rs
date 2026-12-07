use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

/// Supported local file modalities for v1 indexing and search.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, ValueEnum, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum FileKind {
    Text,
    Code,
    Pdf,
    Image,
}

impl FileKind {
    pub const ALL: [FileKind; 4] = [
        FileKind::Text,
        FileKind::Code,
        FileKind::Pdf,
        FileKind::Image,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            FileKind::Text => "text",
            FileKind::Code => "code",
            FileKind::Pdf => "pdf",
            FileKind::Image => "image",
        }
    }
}

impl fmt::Display for FileKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for FileKind {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "text" => Ok(FileKind::Text),
            "code" => Ok(FileKind::Code),
            "pdf" => Ok(FileKind::Pdf),
            "image" | "img" => Ok(FileKind::Image),
            other => Err(format!("unsupported file kind `{other}`")),
        }
    }
}

/// Search retrieval strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SearchMode {
    Hybrid,
    Vector,
    Keyword,
}

impl fmt::Display for SearchMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SearchMode::Hybrid => f.write_str("hybrid"),
            SearchMode::Vector => f.write_str("vector"),
            SearchMode::Keyword => f.write_str("keyword"),
        }
    }
}

/// Source of the active Gemini API key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeySource {
    Flag,
    Env,
    ConfigFile,
    None,
}

impl fmt::Display for KeySource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KeySource::Flag => f.write_str("--api-key flag"),
            KeySource::Env => f.write_str("GEMINI_API_KEY env"),
            KeySource::ConfigFile => f.write_str("config file"),
            KeySource::None => f.write_str("none"),
        }
    }
}

/// Raw chunk content sent to the Gemini embedding API.
#[derive(Debug, Clone)]
pub enum ChunkPayload {
    Text(String),
    InlineData { mime_type: String, data: Vec<u8> },
}

/// A single indexable chunk extracted from a local file.
#[derive(Debug, Clone)]
pub struct ChunkDraft {
    pub chunk_index: usize,
    pub chunk_hash: String,
    pub locator: String,
    pub line_start: Option<usize>,
    pub line_end: Option<usize>,
    pub page_start: Option<usize>,
    pub page_end: Option<usize>,
    pub fts_content: String,
    pub payload: ChunkPayload,
    /// Estimated total input tokens for cost dry-runs.
    pub estimated_tokens: u64,
    /// Portion of `estimated_tokens` billed at visual/image rate (images & PDF page renders).
    pub estimated_visual_tokens: u64,
}

/// A ranked search result returned to CLI or UI callers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchHit {
    pub path: String,
    pub rel_path: String,
    pub kind: FileKind,
    pub locator: String,
    pub line_start: Option<usize>,
    pub line_end: Option<usize>,
    pub page_start: Option<usize>,
    pub page_end: Option<usize>,
    pub snippet: String,
    pub score: f32,
    pub vector_score: Option<f32>,
    pub keyword_rank: Option<usize>,
    pub matching_chunks: usize,
}

/// Per-file skip or error record surfaced in index summaries.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileIssue {
    pub path: String,
    pub reason: String,
}

/// Gemini quota dimension that triggered throttling or a pause.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QuotaKind {
    Rpm,
    Tpm,
    Rpd,
}

impl fmt::Display for QuotaKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            QuotaKind::Rpm => f.write_str("rpm"),
            QuotaKind::Tpm => f.write_str("tpm"),
            QuotaKind::Rpd => f.write_str("rpd"),
        }
    }
}

/// Information about a quota pause and when execution may resume.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuotaPauseInfo {
    pub kind: QuotaKind,
    pub resume_at_unix: i64,
    pub wait_secs: u64,
    pub reason: String,
}

/// Aggregate summary of a live indexing run.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IndexStats {
    pub scanned: usize,
    pub indexed: usize,
    pub skipped_unchanged: usize,
    pub skipped_secret: usize,
    pub skipped_unsupported: usize,
    pub skipped_too_large: usize,
    pub skipped_error: usize,
    pub pruned: usize,
    pub chunks_total: usize,
    pub chunks_embedded: usize,
    pub chunks_reused: usize,
    pub pending_chunks_saved: usize,
    pub api_calls: usize,
    pub tokens_used: u64,
    pub paused_for_quota: Option<QuotaPauseInfo>,
    pub interrupted: bool,
    pub errors: Vec<FileIssue>,
}

/// Aggregate summary of a `--dry-run` cost and chunk estimate.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DryRunReport {
    pub model: String,
    pub dimensions: usize,
    pub scanned: usize,
    pub files_by_kind: BTreeMap<FileKind, usize>,
    pub chunks_by_kind: BTreeMap<FileKind, usize>,
    pub tokens_by_kind: BTreeMap<FileKind, u64>,
    pub chunks_to_embed: usize,
    pub chunks_reused: usize,
    pub skipped_unchanged: usize,
    pub skipped_secret: usize,
    pub skipped_unsupported: usize,
    pub skipped_too_large: usize,
    pub skipped_error: usize,
    pub estimated_tokens_to_embed: u64,
    pub estimated_cost_usd_paid: f64,
    pub estimated_cost_usd_batch: f64,
    pub skipped_secret_paths: Vec<String>,
    pub errors: Vec<FileIssue>,
}

/// Metadata about an indexed root directory or file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RootStatus {
    pub path: String,
    pub last_indexed_at: i64,
    pub file_count: usize,
}

/// Aggregate summary of the local SQLite index and auth configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusReport {
    pub db_path: String,
    pub db_size_bytes: u64,
    pub model: String,
    pub dimensions: usize,
    pub total_tokens: u64,
    pub pending_cached_chunks: usize,
    pub daily_calls_date: String,
    pub daily_calls_count: usize,
    pub watched_roots: usize,
    pub roots: Vec<RootStatus>,
    pub files_by_kind: BTreeMap<FileKind, usize>,
    pub chunks_by_kind: BTreeMap<FileKind, usize>,
    pub api_key_source: KeySource,
    pub api_key_masked: Option<String>,
}

/// Persisted configuration for a directory/file watched by the background daemon.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchRootConfig {
    pub path: String,
    pub pdf_pages: usize,
    pub kinds: Vec<FileKind>,
    pub max_file_bytes: u64,
    pub no_ignore: bool,
    pub hidden: bool,
    pub include_secrets: bool,
    pub prune: bool,
    pub added_at: i64,
}

/// Detailed runtime status of the background indexing daemon.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonStatusReport {
    pub running: bool,
    pub stale_pid: bool,
    pub pid: Option<u32>,
    pub state: String,
    pub db_path: String,
    pub log_path: String,
    pub started_at: Option<i64>,
    pub updated_at: Option<i64>,
    pub last_scan_at: Option<i64>,
    pub current_file: Option<String>,
    pub current_chunk: Option<usize>,
    pub current_file_chunks: Option<usize>,
    pub pause_reason: Option<String>,
    pub resume_at: Option<i64>,
    pub rpm_limit: usize,
    pub tpm_limit: u64,
    pub rpd_limit: usize,
    pub interval_secs: u64,
    pub concurrency: usize,
    pub daily_calls_date: String,
    pub daily_calls_count: usize,
    pub pending_cached_chunks: usize,
    pub session_files_indexed: usize,
    pub session_chunks_embedded: usize,
    pub session_chunks_reused: usize,
    pub session_api_calls: usize,
    pub session_tokens: u64,
    pub last_error: Option<String>,
    pub watch_roots: Vec<WatchRootConfig>,
}

/// Output of `gemseek remove`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoveReport {
    pub removed_files: usize,
    pub vacuumed: bool,
}
