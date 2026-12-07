use crate::types::QuotaKind;
use thiserror::Error;

/// Unified error type for gemseek core and CLI operations.
#[derive(Debug, Error)]
pub enum GemseekError {
    #[error(
        "Gemini API key not found. Set GEMINI_API_KEY, pass --api-key, or run `gemseek auth set`."
    )]
    MissingApiKey,

    #[error("Gemini API error (HTTP {status}): {message}")]
    Api { status: u16, message: String },

    #[error(
        "Database was indexed with model `{db_model}` ({db_dim} dims), which does not match requested `{requested_model}` ({requested_dim} dims). Re-index with `--force` on a new DB or omit --model/--dim to use the DB settings."
    )]
    ModelMismatch {
        db_model: String,
        db_dim: usize,
        requested_model: String,
        requested_dim: usize,
    },

    #[error("Invalid configuration or usage: {0}")]
    InvalidConfig(String),

    #[error("Gemini API rate limit ({kind}) hit; retry in {retry_after_secs}s: {message}")]
    RateLimited {
        kind: QuotaKind,
        retry_after_secs: u64,
        resume_at_unix: i64,
        message: String,
    },

    #[error("Interrupted by user signal")]
    Interrupted,

    #[error("{0}")]
    Runtime(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("SQLite error: {0}")]
    Db(#[from] rusqlite::Error),

    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

impl GemseekError {
    /// Returns the process exit code matching CLI conventions:
    /// 3 = auth error, 2 = usage/config/mismatch error, 130 = interrupted, 1 = runtime/API error.
    pub fn exit_code(&self) -> i32 {
        match self {
            GemseekError::MissingApiKey => 3,
            GemseekError::Api { status, .. } if *status == 401 || *status == 403 => 3,
            GemseekError::ModelMismatch { .. } | GemseekError::InvalidConfig(_) => 2,
            GemseekError::Interrupted => 130,
            _ => 1,
        }
    }
}

pub type Result<T> = std::result::Result<T, GemseekError>;
