use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

/// Supported local file modalities for indexing and search.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, ValueEnum, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum FileKind {
    #[value(alias = "txt")]
    Text,
    Code,
    #[value(aliases = ["docs", "document", "office"])]
    Doc,
    Pdf,
    #[value(alias = "img")]
    Image,
    #[value(alias = "snd")]
    Audio,
    #[value(alias = "vid")]
    Video,
}

impl FileKind {
    pub const ALL: [FileKind; 7] = [
        FileKind::Text,
        FileKind::Code,
        FileKind::Doc,
        FileKind::Pdf,
        FileKind::Image,
        FileKind::Audio,
        FileKind::Video,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            FileKind::Text => "text",
            FileKind::Code => "code",
            FileKind::Doc => "doc",
            FileKind::Pdf => "pdf",
            FileKind::Image => "image",
            FileKind::Audio => "audio",
            FileKind::Video => "video",
        }
    }

    pub fn is_media(self) -> bool {
        matches!(self, FileKind::Audio | FileKind::Video)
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
            "text" | "txt" => Ok(FileKind::Text),
            "code" => Ok(FileKind::Code),
            "doc" | "docs" | "document" | "office" => Ok(FileKind::Doc),
            "pdf" => Ok(FileKind::Pdf),
            "image" | "img" => Ok(FileKind::Image),
            "audio" | "snd" => Ok(FileKind::Audio),
            "video" | "vid" => Ok(FileKind::Video),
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

/// Per-modality token breakdown used for accurate paid-tier cost estimation and TPM pacing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenEstimate {
    pub text: u64,
    pub image: u64,
    pub audio: u64,
    pub video: u64,
}

impl TokenEstimate {
    pub fn text_only(tokens: u64) -> Self {
        Self {
            text: tokens,
            ..Default::default()
        }
    }

    pub fn image_only(tokens: u64) -> Self {
        Self {
            image: tokens,
            ..Default::default()
        }
    }

    pub fn audio_only(tokens: u64) -> Self {
        Self {
            audio: tokens,
            ..Default::default()
        }
    }

    pub fn video_only(tokens: u64) -> Self {
        Self {
            video: tokens,
            ..Default::default()
        }
    }

    pub fn total(self) -> u64 {
        self.text
            .saturating_add(self.image)
            .saturating_add(self.audio)
            .saturating_add(self.video)
    }

    pub fn add_assign(&mut self, other: TokenEstimate) {
        self.text = self.text.saturating_add(other.text);
        self.image = self.image.saturating_add(other.image);
        self.audio = self.audio.saturating_add(other.audio);
        self.video = self.video.saturating_add(other.video);
    }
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
    pub time_start_secs: Option<u64>,
    pub time_end_secs: Option<u64>,
    pub fts_content: String,
    pub payload: ChunkPayload,
    /// Estimated total input tokens for TPM pacing and cost dry-runs.
    pub estimated_tokens: u64,
    /// Modality-specific token breakdown for accurate cost estimation.
    pub token_estimate: TokenEstimate,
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
    pub time_start_secs: Option<u64>,
    pub time_end_secs: Option<u64>,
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
    pub detected_tools: Vec<String>,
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
    #[serde(default = "default_watch_max_media_bytes")]
    pub max_media_bytes: u64,
    #[serde(default = "default_watch_audio_secs")]
    pub audio_secs: usize,
    #[serde(default = "default_watch_video_secs")]
    pub video_secs: usize,
    #[serde(default = "default_watch_video_audio")]
    pub video_audio: bool,
    #[serde(default)]
    pub visual_docs: bool,
    pub no_ignore: bool,
    pub hidden: bool,
    pub include_secrets: bool,
    pub prune: bool,
    pub added_at: i64,
}

fn default_watch_max_media_bytes() -> u64 {
    2048 * 1024 * 1024
}

fn default_watch_audio_secs() -> usize {
    120
}

fn default_watch_video_secs() -> usize {
    60
}

fn default_watch_video_audio() -> bool {
    true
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

/// Indexing progress and quota-aware ETA for a single watched folder.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WatchRootProgress {
    pub path: String,
    pub total_files: usize,
    pub indexed_files: usize,
    pub remaining_files: usize,
    pub completed_chunks: usize,
    pub remaining_chunks: usize,
    pub estimated_remaining_tokens: u64,
    pub eta_secs: u64,
    pub percent: f32,
}

/// Aggregate indexing progress and quota-aware full-completion ETA across all watched folders.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IndexingProgressReport {
    pub roots: Vec<WatchRootProgress>,
    pub total_files: usize,
    pub indexed_files: usize,
    pub remaining_files: usize,
    pub completed_chunks: usize,
    pub remaining_chunks: usize,
    pub estimated_remaining_tokens: u64,
    pub eta_secs: u64,
    pub percent: f32,
    pub limited_by: String,
}

/// Output of `gemseek remove`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoveReport {
    pub removed_files: usize,
    pub vacuumed: bool,
}
