//! Shared backend helpers for `gemseek-gui` (snapshots, media attachment classification,
//! settings persistence, daemon controls, and preview loading).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use gemseek::chunker::text::decode_text_bytes;
use gemseek::config::{
    DEFAULT_AUDIO_CHUNK_SECS, DEFAULT_MAX_FILE_BYTES, DEFAULT_MAX_MEDIA_BYTES,
    DEFAULT_PDF_PAGES_PER_CHUNK, DEFAULT_VIDEO_CHUNK_SECS, clear_stored_api_key, daemon_log_path,
    mask_key, resolve_api_key, save_stored_api_key,
};
use gemseek::daemon::{
    DaemonRuntimeConfig, daemon_status, install_systemd_service, spawn_background, stop_daemon,
    uninstall_systemd_service,
};
use gemseek::db::{Db, status_report_or_empty};
use gemseek::ignore::classify_path;
use gemseek::rate_limit::RateLimitConfig;
use gemseek::types::{
    DaemonStatusReport, FileKind, KeySource, SearchHit, StatusReport, WatchRootConfig,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppTab {
    Search,
    Folders,
    Daemon,
    Settings,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaAttachment {
    Image(PathBuf),
    Audio(PathBuf),
    Video(PathBuf),
}

impl MediaAttachment {
    pub fn from_path(path: PathBuf) -> Result<Self, String> {
        let Some((kind, _)) = classify_path(&path) else {
            return Err("Unsupported file type. Pick an image, audio, or video file.".into());
        };
        match kind {
            FileKind::Image => Ok(Self::Image(path)),
            FileKind::Audio => Ok(Self::Audio(path)),
            FileKind::Video => Ok(Self::Video(path)),
            _ => Err(format!(
                "Expected image, audio, or video (selected file is `{kind}`)."
            )),
        }
    }

    pub fn path(&self) -> &Path {
        match self {
            Self::Image(p) | Self::Audio(p) | Self::Video(p) => p,
        }
    }

    pub fn kind_tag(&self) -> &'static str {
        match self {
            Self::Image(_) => "IMG",
            Self::Audio(_) => "AUD",
            Self::Video(_) => "VID",
        }
    }

    pub fn short_label(&self) -> String {
        let name = self
            .path()
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.path().display().to_string());
        format!("{}: {name}", self.kind_tag())
    }
}

/// Combined read-only snapshot of DB stats, daemon state, watched roots, and log tail.
#[derive(Debug, Clone)]
pub struct AppSnapshot {
    pub status: StatusReport,
    pub daemon: DaemonStatusReport,
    pub log_lines: Vec<String>,
    pub systemd_installed: bool,
}

pub fn load_snapshot(
    db_path: &Path,
    config_path: &Path,
    req_model: Option<&str>,
    req_dim: Option<usize>,
) -> Result<AppSnapshot, String> {
    let (maybe_key, key_source) = resolve_api_key(None, config_path);
    let masked = maybe_key.as_deref().map(mask_key);
    let status = status_report_or_empty(db_path, req_model, req_dim, key_source, masked)
        .map_err(|e| e.to_string())?;
    let daemon = daemon_status(db_path, req_model, req_dim).map_err(|e| e.to_string())?;
    let log_lines = read_tail_lines(&daemon_log_path(db_path), 80);
    let systemd_installed = systemd_unit_path().is_some_and(|p| p.exists());
    Ok(AppSnapshot {
        status,
        daemon,
        log_lines,
        systemd_installed,
    })
}

pub fn read_tail_lines(path: &Path, max_lines: usize) -> Vec<String> {
    let Ok(content) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let all: Vec<&str> = content.lines().collect();
    let start = all.len().saturating_sub(max_lines);
    all[start..].iter().map(|s| (*s).to_string()).collect()
}

pub fn systemd_unit_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(
        PathBuf::from(home)
            .join(".config")
            .join("systemd")
            .join("user")
            .join("gemseek.service"),
    )
}

pub fn is_systemd_service_active() -> bool {
    Command::new("systemctl")
        .args(["--user", "is-active", "--quiet", "gemseek.service"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

pub fn add_watch_folder(
    db_path: &Path,
    req_model: Option<&str>,
    req_dim: Option<usize>,
    folder: &Path,
) -> Result<String, String> {
    let canon = fs::canonicalize(folder).map_err(|e| format!("Cannot access folder: {e}"))?;
    let db = Db::open(db_path, req_model, req_dim).map_err(|e| e.to_string())?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let cfg = WatchRootConfig {
        path: canon.to_string_lossy().into_owned(),
        pdf_pages: DEFAULT_PDF_PAGES_PER_CHUNK,
        kinds: FileKind::ALL.to_vec(),
        max_file_bytes: DEFAULT_MAX_FILE_BYTES,
        max_media_bytes: DEFAULT_MAX_MEDIA_BYTES,
        audio_secs: DEFAULT_AUDIO_CHUNK_SECS,
        video_secs: DEFAULT_VIDEO_CHUNK_SECS,
        video_audio: true,
        visual_docs: false,
        no_ignore: false,
        hidden: false,
        include_secrets: false,
        prune: true,
        added_at: now,
    };
    db.upsert_watch_root(&cfg).map_err(|e| e.to_string())?;
    let _ = db.set_daemon_state("rescan_requested", "1");
    Ok(format!("Watching {}", cfg.path))
}

pub fn remove_watch_folder(
    db_path: &Path,
    req_model: Option<&str>,
    req_dim: Option<usize>,
    folder: &str,
) -> Result<String, String> {
    let mut db = Db::open_existing(db_path, req_model, req_dim).map_err(|e| e.to_string())?;
    let removed = db
        .remove_watch_roots(&[PathBuf::from(folder)], false)
        .map_err(|e| e.to_string())?;
    Ok(format!("Removed {removed} watched folder"))
}

pub fn trigger_rescan(
    db_path: &Path,
    req_model: Option<&str>,
    req_dim: Option<usize>,
) -> Result<String, String> {
    let db = Db::open_existing(db_path, req_model, req_dim).map_err(|e| e.to_string())?;
    db.set_daemon_state("rescan_requested", "1")
        .map_err(|e| e.to_string())?;
    Ok("Rescan requested".into())
}

#[derive(Debug, Clone, Copy)]
pub enum DaemonControl {
    StartOrRestart,
    Stop,
    InstallService,
    UninstallService,
}

pub fn run_daemon_control(
    action: DaemonControl,
    db_path: &Path,
    config_path: &Path,
    req_model: Option<&str>,
    req_dim: Option<usize>,
) -> Result<String, String> {
    match action {
        DaemonControl::StartOrRestart => {
            if systemd_unit_path().is_some_and(|p| p.exists()) {
                let _ = Command::new("systemctl")
                    .args(["--user", "reset-failed", "gemseek.service"])
                    .status();
                let out = Command::new("systemctl")
                    .args(["--user", "restart", "gemseek.service"])
                    .output()
                    .map_err(|e| format!("systemctl failed: {e}"))?;
                if out.status.success() {
                    return Ok("Restarted systemd service".into());
                }
                return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
            }
            let (maybe_key, _) = resolve_api_key(None, config_path);
            let key = maybe_key.ok_or_else(|| "Save a Gemini API key in Settings first".to_string())?;
            let cfg = DaemonRuntimeConfig::default();
            spawn_background(db_path, &key, req_model, req_dim, cfg)
                .map_err(|e| e.to_string())?;
            Ok("Started background daemon".into())
        }
        DaemonControl::Stop => {
            if is_systemd_service_active() {
                let out = Command::new("systemctl")
                    .args(["--user", "stop", "gemseek.service"])
                    .output()
                    .map_err(|e| format!("systemctl failed: {e}"))?;
                if out.status.success() {
                    return Ok("Stopped systemd service".into());
                }
                return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
            }
            let outcome = stop_daemon(db_path).map_err(|e| e.to_string())?;
            if outcome.was_running {
                Ok("Stopped background daemon".into())
            } else {
                Ok("Daemon is already stopped".into())
            }
        }
        DaemonControl::InstallService => {
            install_systemd_service(db_path).map_err(|e| e.to_string())?;
            Ok("Installed & started systemd user service".into())
        }
        DaemonControl::UninstallService => {
            uninstall_systemd_service().map_err(|e| e.to_string())?;
            Ok("Removed systemd user service".into())
        }
    }
}

pub fn save_api_key(config_path: &Path, raw_key: &str) -> Result<String, String> {
    let trimmed = raw_key.trim();
    if trimmed.is_empty() {
        return Err("API key cannot be empty".into());
    }
    save_stored_api_key(config_path, trimmed).map_err(|e| e.to_string())?;
    Ok(format!("Saved key ({}) with 0600 perms", mask_key(trimmed)))
}

pub fn clear_api_key(config_path: &Path) -> Result<String, String> {
    let cleared = clear_stored_api_key(config_path).map_err(|e| e.to_string())?;
    if cleared {
        Ok("Cleared stored API key".into())
    } else {
        Ok("No stored API key found".into())
    }
}

#[derive(Debug, Clone, Copy)]
pub struct PacingUpdate {
    pub rate: RateLimitConfig,
    pub interval_secs: u64,
    pub concurrency: usize,
}

pub fn save_pacing_settings(
    db_path: &Path,
    req_model: Option<&str>,
    req_dim: Option<usize>,
    update: PacingUpdate,
) -> Result<String, String> {
    if update.interval_secs < 5 {
        return Err("Rescan interval must be at least 5 seconds".into());
    }
    if update.concurrency == 0 || update.concurrency > 32 {
        return Err("Concurrency must be between 1 and 32".into());
    }
    let mut db = Db::open(db_path, req_model, req_dim).map_err(|e| e.to_string())?;
    let rpm_s = update.rate.rpm.to_string();
    let tpm_s = update.rate.tpm.to_string();
    let rpd_s = update.rate.rpd.to_string();
    let int_s = update.interval_secs.to_string();
    let conc_s = update.concurrency.to_string();
    db.set_daemon_states(&[
        ("rpm_limit", &rpm_s),
        ("tpm_limit", &tpm_s),
        ("rpd_limit", &rpd_s),
        ("interval_secs", &int_s),
        ("concurrency", &conc_s),
    ])
    .map_err(|e| e.to_string())?;
    drop(db);

    if is_systemd_service_active() {
        let _ = Command::new("systemctl")
            .args(["--user", "restart", "gemseek.service"])
            .status();
        Ok("Saved settings & restarted service".into())
    } else {
        Ok("Saved settings (applies on next daemon start)".into())
    }
}

/// Builds readable preview body text for a selected search hit.
pub fn preview_text_for_hit(hit: &SearchHit) -> String {
    if matches!(hit.kind, FileKind::Text | FileKind::Code)
        && let Some(start) = hit.line_start
        && let Ok(meta) = fs::metadata(&hit.path)
        && meta.len() <= 512 * 1024
        && let Ok(bytes) = fs::read(&hit.path)
        && let Some(decoded) = decode_text_bytes(&bytes)
    {
        let excerpt: Vec<&str> = decoded
            .lines()
            .skip(start.saturating_sub(1))
            .take(45)
            .collect();
        if !excerpt.is_empty() {
            return excerpt.join("\n");
        }
    }
    hit.snippet.clone()
}

pub fn key_source_label(source: KeySource) -> &'static str {
    match source {
        KeySource::Flag => "CLI flag",
        KeySource::Env => "GEMINI_API_KEY env",
        KeySource::ConfigFile => "config file",
        KeySource::None => "not configured",
    }
}

pub fn launch_full_app(db_path: &Path, req_model: Option<&str>, req_dim: Option<usize>) {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut cmd = Command::new(exe);
    cmd.arg("--db").arg(db_path);
    if let Some(m) = req_model {
        cmd.arg("--model").arg(m);
    }
    if let Some(d) = req_dim {
        cmd.arg("--dim").arg(d.to_string());
    }
    let _ = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_media_attachments_properly() {
        assert!(matches!(
            MediaAttachment::from_path(PathBuf::from("photo.png")),
            Ok(MediaAttachment::Image(_))
        ));
        assert!(matches!(
            MediaAttachment::from_path(PathBuf::from("song.flac")),
            Ok(MediaAttachment::Audio(_))
        ));
        assert!(matches!(
            MediaAttachment::from_path(PathBuf::from("clip.mkv")),
            Ok(MediaAttachment::Video(_))
        ));
        assert!(MediaAttachment::from_path(PathBuf::from("notes.md")).is_err());
    }

    #[test]
    fn saves_pacing_settings_into_temp_db() {
        let dir = tempfile::TempDir::new().unwrap();
        let db_path = dir.path().join("idx.db");
        let update = PacingUpdate {
            rate: RateLimitConfig {
                rpm: 75,
                tpm: 25_000,
                rpd: 900,
            },
            interval_secs: 45,
            concurrency: 3,
        };
        let msg = save_pacing_settings(&db_path, None, None, update).unwrap();
        assert!(msg.contains("Saved"));
        let db = Db::open_existing(&db_path, None, None).unwrap();
        assert_eq!(db.get_daemon_state("rpm_limit").unwrap().as_deref(), Some("75"));
        assert_eq!(db.get_daemon_state("rpd_limit").unwrap().as_deref(), Some("900"));
        assert_eq!(db.get_daemon_state("interval_secs").unwrap().as_deref(), Some("45"));
    }
}
