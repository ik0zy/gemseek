use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::error::{GemseekError, Result};
use crate::types::{KeySource, TokenEstimate};

pub const DEFAULT_MODEL: &str = "gemini-embedding-2";
pub const DEFAULT_DIMENSIONS: usize = 768;
pub const MIN_DIMENSIONS: usize = 128;
pub const MAX_DIMENSIONS: usize = 3072;
pub const DEFAULT_MAX_FILE_BYTES: u64 = 25 * 1024 * 1024;
pub const DEFAULT_MAX_MEDIA_BYTES: u64 = 2048 * 1024 * 1024;
pub const DEFAULT_PDF_PAGES_PER_CHUNK: usize = 1;
pub const MAX_PDF_PAGES_PER_CHUNK: usize = 6;
pub const DEFAULT_AUDIO_CHUNK_SECS: usize = 120;
pub const MAX_AUDIO_CHUNK_SECS: usize = 180;
pub const DEFAULT_VIDEO_CHUNK_SECS: usize = 60;
pub const MAX_VIDEO_CHUNK_SECS: usize = 120;
pub const DEFAULT_CONCURRENCY: usize = 4;

/// Default pacing caps tuned below Google AI Studio Free Tier limits (100 RPM, 30K TPM, 1K RPD),
/// reserving 50 requests/day for interactive `gemseek search`.
pub const DEFAULT_RPM_LIMIT: usize = 90;
pub const DEFAULT_TPM_LIMIT: u64 = 27_000;
pub const DEFAULT_RPD_LIMIT: usize = 950;
pub const DEFAULT_DAEMON_INTERVAL_SECS: u64 = 60;

/// Approximate paid-tier USD cost per 1M tokens for cost estimation (`--dry-run`).
/// Text rate for gemini-embedding-2: $0.20 / 1M tokens.
pub const GEMINI_2_TEXT_USD_PER_M: f64 = 0.20;
/// Image / visual PDF page rate for gemini-embedding-2: $0.45 / 1M tokens.
pub const GEMINI_2_IMAGE_USD_PER_M: f64 = 0.45;
/// Audio rate for gemini-embedding-2: $6.50 / 1M tokens (~$0.00016/sec).
pub const GEMINI_2_AUDIO_USD_PER_M: f64 = 6.50;
/// Video rate for gemini-embedding-2: $12.00 / 1M tokens (~$0.00079/frame).
pub const GEMINI_2_VIDEO_USD_PER_M: f64 = 12.00;
/// Legacy text-only model rate: $0.15 / 1M tokens.
pub const GEMINI_001_TEXT_USD_PER_M: f64 = 0.15;

#[derive(Clone, Default, Serialize, Deserialize)]
struct StoredConfig {
    #[serde(default)]
    api_key: Option<String>,
}

/// Normalizes a Gemini embedding model identifier by stripping any leading `models/` prefix.
pub fn normalize_model_name(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    let stripped = trimmed.strip_prefix("models/").unwrap_or(trimmed).trim();
    if stripped.is_empty() {
        return Err(GemseekError::InvalidConfig(
            "Model name cannot be empty".to_string(),
        ));
    }
    Ok(stripped.to_string())
}

/// Validates requested Matryoshka output dimensionality.
pub fn validate_dimensions(dim: usize) -> Result<usize> {
    if !(MIN_DIMENSIONS..=MAX_DIMENSIONS).contains(&dim) {
        return Err(GemseekError::InvalidConfig(format!(
            "Dimensions must be between {MIN_DIMENSIONS} and {MAX_DIMENSIONS}, got {dim}"
        )));
    }
    Ok(dim)
}

/// Returns the default local SQLite database path.
pub fn default_db_path() -> PathBuf {
    dirs::data_local_dir()
        .map(|d| d.join("gemseek").join("index.db"))
        .unwrap_or_else(|| PathBuf::from(".gemseek").join("index.db"))
}

/// Returns the default user configuration file path (`~/.config/gemseek/config.json`).
pub fn default_config_path() -> PathBuf {
    dirs::config_dir()
        .map(|d| d.join("gemseek").join("config.json"))
        .unwrap_or_else(|| PathBuf::from(".gemseek").join("config.json"))
}

/// Returns the daemon log path associated with a given index database path.
pub fn daemon_log_path(db_path: &Path) -> PathBuf {
    daemon_sidecar_path(db_path, "log")
}

/// Returns the daemon PID file path associated with a given index database path.
pub fn daemon_pid_path(db_path: &Path) -> PathBuf {
    daemon_sidecar_path(db_path, "pid")
}

fn daemon_sidecar_path(db_path: &Path, ext: &str) -> PathBuf {
    let parent = db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if db_path.file_name() == Some(std::ffi::OsStr::new("index.db")) {
        parent.join(format!("daemon.{ext}"))
    } else {
        let stem = db_path
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("gemseek");
        parent.join(format!("{stem}.daemon.{ext}"))
    }
}

/// Resolves the Gemini API key in priority order: `--api-key` -> `GEMINI_API_KEY` -> `config.json`.
pub fn resolve_api_key(flag_key: Option<&str>, config_path: &Path) -> (Option<String>, KeySource) {
    if let Some(key) = flag_key.map(str::trim).filter(|s| !s.is_empty()) {
        return (Some(key.to_string()), KeySource::Flag);
    }

    if let Ok(env_key) = std::env::var("GEMINI_API_KEY") {
        let trimmed = env_key.trim();
        if !trimmed.is_empty() {
            return (Some(trimmed.to_string()), KeySource::Env);
        }
    }

    if let Some(cfg_key) = load_stored_api_key(config_path) {
        return (Some(cfg_key), KeySource::ConfigFile);
    }

    (None, KeySource::None)
}

/// Loads the stored API key from `config.json` if present and non-empty.
pub fn load_stored_api_key(config_path: &Path) -> Option<String> {
    let raw = fs::read_to_string(config_path).ok()?;
    let cfg: StoredConfig = serde_json::from_str(&raw).ok()?;
    cfg.api_key
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Persists the API key into `config.json` with restrictive `0600` permissions on Unix.
pub fn save_stored_api_key(config_path: &Path, api_key: &str) -> Result<()> {
    let trimmed = api_key.trim();
    if trimmed.is_empty() {
        return Err(GemseekError::InvalidConfig(
            "API key cannot be empty".to_string(),
        ));
    }

    if let Some(parent) = config_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }

    let mut cfg = fs::read_to_string(config_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<StoredConfig>(&raw).ok())
        .unwrap_or_default();
    cfg.api_key = Some(trimmed.to_string());

    let serialized = serde_json::to_string_pretty(&cfg)?;
    write_private_file(config_path, format!("{serialized}\n").as_bytes())?;

    Ok(())
}

static CONFIG_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn write_private_file(path: &Path, contents: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let seq = CONFIG_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("config.json");
    let tmp_path = parent.join(format!(".{file_name}.{}.{}.tmp", std::process::id(), seq));

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }

    let mut file = opts.open(&tmp_path)?;
    if let Err(err) = file.write_all(contents).and_then(|_| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    drop(file);

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err.into());
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = fs::Permissions::from_mode(0o600);
        fs::set_permissions(path, perms)?;
    }

    Ok(())
}

/// Removes the stored API key from `config.json`. Returns `true` if a key was cleared.
pub fn clear_stored_api_key(config_path: &Path) -> Result<bool> {
    if !config_path.exists() {
        return Ok(false);
    }
    let raw = fs::read_to_string(config_path)?;
    let mut cfg: StoredConfig = serde_json::from_str(&raw).unwrap_or_default();
    let had_key = cfg.api_key.as_ref().is_some_and(|s| !s.trim().is_empty());
    cfg.api_key = None;
    let serialized = serde_json::to_string_pretty(&cfg)?;
    fs::write(config_path, format!("{serialized}\n"))?;
    Ok(had_key)
}

/// Masks an API key for safe display in status output.
pub fn mask_key(key: &str) -> String {
    let trimmed = key.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= 8 {
        return "****".to_string();
    }
    let prefix: String = chars[..4].iter().collect();
    let suffix: String = chars[chars.len() - 4..].iter().collect();
    format!("{prefix}...{suffix}")
}

/// Estimates paid-tier USD cost for embedding a chunk given model and modality token breakdown.
pub fn estimate_chunk_cost_usd(model: &str, est: &TokenEstimate) -> f64 {
    if model.starts_with("gemini-embedding-001") {
        return (est.total() as f64 / 1_000_000.0) * GEMINI_001_TEXT_USD_PER_M;
    }
    (est.text as f64 / 1_000_000.0) * GEMINI_2_TEXT_USD_PER_M
        + (est.image as f64 / 1_000_000.0) * GEMINI_2_IMAGE_USD_PER_M
        + (est.audio as f64 / 1_000_000.0) * GEMINI_2_AUDIO_USD_PER_M
        + (est.video as f64 / 1_000_000.0) * GEMINI_2_VIDEO_USD_PER_M
}

/// Checks `PATH` for optional external converter binaries.
pub fn detect_external_tools() -> Vec<String> {
    const CANDIDATES: &[&str] = &["ffmpeg", "ffprobe", "soffice", "magick", "heif-convert"];
    CANDIDATES
        .iter()
        .filter(|name| find_in_path(name).is_some())
        .map(|s| (*s).to_string())
        .collect()
}

/// Finds an executable by name in the current `PATH`.
pub fn find_in_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            let with_exe = dir.join(format!("{name}.exe"));
            if with_exe.is_file() {
                return Some(with_exe);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn mask_key_formats_short_and_long() {
        assert_eq!(mask_key("short"), "****");
        assert_eq!(mask_key("12345678"), "****");
        assert_eq!(mask_key("ABCD_secret_WXYZ"), "ABCD...WXYZ");
    }

    #[test]
    fn model_normalization_strips_prefix() {
        assert_eq!(
            normalize_model_name("models/gemini-embedding-2").unwrap(),
            "gemini-embedding-2"
        );
        assert_eq!(
            normalize_model_name("  gemini-embedding-001 ").unwrap(),
            "gemini-embedding-001"
        );
        assert!(normalize_model_name("models/").is_err());
    }

    #[test]
    fn config_save_load_clear_and_permissions() {
        let dir = TempDir::new().unwrap();
        let cfg_path = dir.path().join("gemseek").join("config.json");

        save_stored_api_key(&cfg_path, "TEST_FAKE_KEY_987654").unwrap();
        assert_eq!(
            load_stored_api_key(&cfg_path).as_deref(),
            Some("TEST_FAKE_KEY_987654")
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&cfg_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Flag always beats config file (and env if set)
        let (resolved, source) = resolve_api_key(Some("FLAG_KEY_1234"), &cfg_path);
        assert_eq!(resolved.as_deref(), Some("FLAG_KEY_1234"));
        assert_eq!(source, KeySource::Flag);

        assert!(clear_stored_api_key(&cfg_path).unwrap());
        assert_eq!(load_stored_api_key(&cfg_path), None);
        assert!(!clear_stored_api_key(&cfg_path).unwrap());
    }

    #[test]
    fn cost_estimation_handles_all_modalities() {
        let text_cost =
            estimate_chunk_cost_usd("gemini-embedding-2", &TokenEstimate::text_only(1_000_000));
        assert!((text_cost - 0.20).abs() < 1e-9);

        let img_cost =
            estimate_chunk_cost_usd("gemini-embedding-2", &TokenEstimate::image_only(1_000_000));
        assert!((img_cost - 0.45).abs() < 1e-9);

        let audio_cost =
            estimate_chunk_cost_usd("gemini-embedding-2", &TokenEstimate::audio_only(1_000_000));
        assert!((audio_cost - 6.50).abs() < 1e-9);

        let video_cost =
            estimate_chunk_cost_usd("gemini-embedding-2", &TokenEstimate::video_only(1_000_000));
        assert!((video_cost - 12.00).abs() < 1e-9);

        let blended = estimate_chunk_cost_usd(
            "gemini-embedding-2",
            &TokenEstimate {
                text: 500_000,
                image: 500_000,
                audio: 0,
                video: 0,
            },
        );
        assert!((blended - 0.325).abs() < 1e-9);
    }
}
