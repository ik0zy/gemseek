//! Shared UI-toolkit-independent backend helpers used by both the terminal UI (`gemseek tui`)
//! and the desktop GUI (`gemseek-gui`): file launching, clipboard, formatting, DB/daemon
//! snapshots, watched folder mutations, API key & pacing persistence, and path completion.

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clap::ValueEnum;

use crate::chunker::text::decode_text_bytes;
use crate::config::{
    DEFAULT_AUDIO_CHUNK_SECS, DEFAULT_MAX_FILE_BYTES, DEFAULT_MAX_MEDIA_BYTES,
    DEFAULT_PDF_PAGES_PER_CHUNK, DEFAULT_VIDEO_CHUNK_SECS, clear_stored_api_key, daemon_log_path,
    mask_key, resolve_api_key, save_stored_api_key,
};
use crate::daemon::{
    DaemonRuntimeConfig, ScannedRootInventory, daemon_status, evaluate_indexing_progress,
    install_systemd_service, scan_watched_inventories, spawn_background, stop_daemon,
    uninstall_systemd_service,
};
use crate::db::{Db, status_report_or_empty};
use crate::ignore::classify_path;
use crate::rate_limit::{RateLimitConfig, unix_now_secs};
use crate::types::{
    DaemonStatusReport, FileKind, IndexingProgressReport, KeySource, SearchHit, SearchMode,
    StatusReport, WatchRootConfig,
};

/// Top-level workspace sections shared by both TUI and desktop GUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum AppTab {
    Search,
    Folders,
    Daemon,
    Settings,
}

impl AppTab {
    pub const ALL: [AppTab; 4] = [
        AppTab::Search,
        AppTab::Folders,
        AppTab::Daemon,
        AppTab::Settings,
    ];

    pub fn label(self) -> &'static str {
        match self {
            AppTab::Search => "Search",
            AppTab::Folders => "Folders",
            AppTab::Daemon => "Daemon",
            AppTab::Settings => "Settings",
        }
    }
}

/// Cross-modal query attachment (image, audio, or video file).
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

const PROGRESS_CACHE_TTL_SECS: u64 = 20;

struct CachedWatchInventory {
    db_path: PathBuf,
    roots_sig: String,
    scanned_at: Instant,
    inventories: Vec<ScannedRootInventory>,
}

static PROGRESS_CACHE: OnceLock<Mutex<Option<CachedWatchInventory>>> = OnceLock::new();

fn progress_cache() -> &'static Mutex<Option<CachedWatchInventory>> {
    PROGRESS_CACHE.get_or_init(|| Mutex::new(None))
}

/// Clears the cached filesystem walk so the next snapshot immediately re-scans watched folders.
pub fn invalidate_progress_cache() {
    if let Ok(mut guard) = progress_cache().lock() {
        *guard = None;
    }
}

fn roots_signature(roots: &[WatchRootConfig]) -> String {
    roots
        .iter()
        .map(|r| format!("{}:{}:{}", r.path, r.pdf_pages, r.added_at))
        .collect::<Vec<_>>()
        .join("|")
}

fn compute_cached_progress(db_path: &Path, daemon: &DaemonStatusReport) -> IndexingProgressReport {
    if daemon.watch_roots.is_empty() {
        return IndexingProgressReport {
            limited_by: "idle".to_string(),
            ..Default::default()
        };
    }
    let sig = roots_signature(&daemon.watch_roots);
    let cached_inv = progress_cache().lock().ok().and_then(|guard| {
        guard.as_ref().and_then(|entry| {
            if entry.db_path == db_path
                && entry.roots_sig == sig
                && entry.scanned_at.elapsed() < Duration::from_secs(PROGRESS_CACHE_TTL_SECS)
            {
                Some(entry.inventories.clone())
            } else {
                None
            }
        })
    });

    let inventories = match cached_inv {
        Some(inv) => inv,
        None => {
            let fresh = scan_watched_inventories(db_path, &daemon.watch_roots);
            if let Ok(mut guard) = progress_cache().lock() {
                *guard = Some(CachedWatchInventory {
                    db_path: db_path.to_path_buf(),
                    roots_sig: sig,
                    scanned_at: Instant::now(),
                    inventories: fresh.clone(),
                });
            }
            fresh
        }
    };

    evaluate_indexing_progress(&inventories, daemon, unix_now_secs())
}

/// Combined read-only snapshot of DB stats, daemon state, watched-folder progress, and log tail.
#[derive(Debug, Clone)]
pub struct AppSnapshot {
    pub status: StatusReport,
    pub daemon: DaemonStatusReport,
    pub progress: IndexingProgressReport,
    pub log_lines: Vec<String>,
    pub systemd_installed: bool,
}

/// Fast snapshot without filesystem folder-progress scanning (for instant UI first-frame paint).
pub fn load_snapshot_light(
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
    let log_lines = read_tail_lines(&daemon_log_path(db_path), 120);
    let systemd_installed = systemd_unit_path().is_some_and(|p| p.exists());
    Ok(AppSnapshot {
        status,
        daemon,
        progress: IndexingProgressReport::default(),
        log_lines,
        systemd_installed,
    })
}

pub fn load_snapshot(
    db_path: &Path,
    config_path: &Path,
    req_model: Option<&str>,
    req_dim: Option<usize>,
) -> Result<AppSnapshot, String> {
    load_snapshot_with_logs(db_path, config_path, req_model, req_dim, None, 120)
}

pub fn load_snapshot_with_logs(
    db_path: &Path,
    config_path: &Path,
    req_model: Option<&str>,
    req_dim: Option<usize>,
    flag_api_key: Option<&str>,
    max_log_lines: usize,
) -> Result<AppSnapshot, String> {
    let (maybe_key, key_source) = resolve_api_key(flag_api_key, config_path);
    let masked = maybe_key.as_deref().map(mask_key);
    let status = status_report_or_empty(db_path, req_model, req_dim, key_source, masked)
        .map_err(|e| e.to_string())?;
    let daemon = daemon_status(db_path, req_model, req_dim).map_err(|e| e.to_string())?;
    let progress = compute_cached_progress(db_path, &daemon);
    let log_lines = read_tail_lines(&daemon_log_path(db_path), max_log_lines);
    let systemd_installed = systemd_unit_path().is_some_and(|p| p.exists());
    Ok(AppSnapshot {
        status,
        daemon,
        progress,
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
    invalidate_progress_cache();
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
    invalidate_progress_cache();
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
    invalidate_progress_cache();
    Ok("Rescan requested".into())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
            let key =
                maybe_key.ok_or_else(|| "Save a Gemini API key in Settings first".to_string())?;
            let cfg = DaemonRuntimeConfig::default();
            spawn_background(db_path, &key, req_model, req_dim, cfg).map_err(|e| e.to_string())?;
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

    if !cfg!(test) && is_systemd_service_active() {
        let _ = Command::new("systemctl")
            .args(["--user", "restart", "gemseek.service"])
            .status();
        Ok("Saved settings & restarted service".into())
    } else {
        Ok("Saved settings (applies on next daemon start)".into())
    }
}

const MAX_STREAM_SCAN_BYTES: u64 = 64 * 1024 * 1024;
const MAX_PREVIEW_LINE_CHARS: usize = 400;
const THUMB_CACHE_LIMIT: usize = 32;

/// Streams a line window around `line_start` (1-based) from any text/code file up to 64 MiB
/// using constant memory, returning `(first_line_no_1based, lines)`.
pub fn read_line_window(
    path: &Path,
    line_start: usize,
    context_before: usize,
    max_lines: usize,
) -> Option<(usize, Vec<String>)> {
    let file = File::open(path).ok()?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let target_start = line_start.max(1).saturating_sub(1 + context_before);
    let mut buf = Vec::with_capacity(512);
    let mut scanned_bytes = 0u64;
    let mut idx = 0usize;
    let mut out = Vec::with_capacity(max_lines.min(160));

    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf).ok()?;
        if n == 0 {
            break;
        }
        scanned_bytes = scanned_bytes.saturating_add(n as u64);
        if scanned_bytes > MAX_STREAM_SCAN_BYTES {
            break;
        }
        if idx >= target_start {
            // Trim trailing CR/LF
            while matches!(buf.last(), Some(b'\n' | b'\r')) {
                buf.pop();
            }
            let decoded = match std::str::from_utf8(&buf) {
                Ok(s) => s.to_string(),
                Err(_) => decode_text_bytes(&buf)
                    .unwrap_or_else(|| String::from_utf8_lossy(&buf).into_owned()),
            };
            let clipped = if decoded.chars().count() > MAX_PREVIEW_LINE_CHARS {
                let mut s: String = decoded.chars().take(MAX_PREVIEW_LINE_CHARS).collect();
                s.push('…');
                s
            } else {
                decoded
            };
            out.push(clipped);
            if out.len() >= max_lines {
                break;
            }
        }
        idx += 1;
    }

    if out.is_empty() {
        None
    } else {
        Some((target_start + 1, out))
    }
}

/// Builds readable, line-numbered preview body text for a selected search hit (works even on
/// multi-megabyte CSV/log files via streaming line-window reads).
pub fn preview_text_for_hit(hit: &SearchHit) -> String {
    if matches!(hit.kind, FileKind::Text | FileKind::Code)
        && let Some(start) = hit.line_start
        && let Some((first_no, lines)) = read_line_window(Path::new(&hit.path), start, 4, 55)
    {
        return lines
            .into_iter()
            .enumerate()
            .map(|(i, line)| {
                let no = first_no + i;
                let mark = if no >= start && no <= hit.line_end.unwrap_or(start) {
                    '▎'
                } else {
                    ' '
                };
                format!("{mark}{no:>4} │ {line}")
            })
            .collect::<Vec<_>>()
            .join("\n");
    }
    hit.snippet.clone()
}

/// Renders & caches a PNG thumbnail for a PDF page (via `pdftoppm`) or video timestamp (via
/// `ffmpeg`) for high-DPI GPU display in `gemseek-gui`. Returns `None` if unsupported or tool missing.
pub fn ensure_visual_thumbnail(hit: &SearchHit) -> Option<PathBuf> {
    let path = Path::new(&hit.path);
    if !path.is_file() {
        return None;
    }
    if hit.kind == FileKind::Image && is_previewable_image_path(path) {
        return Some(path.to_path_buf());
    }
    if !matches!(hit.kind, FileKind::Pdf | FileKind::Video) {
        return None;
    }

    let mtime = fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let key_input = format!("{}|{}|{}", hit.path, mtime, hit.locator);
    let hash = blake3::hash(key_input.as_bytes()).to_hex();
    let cache_dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(|d| PathBuf::from(d).join("gemseek-thumbs"))
        .or_else(|| dirs::cache_dir().map(|d| d.join("gemseek").join("thumbs")))
        .unwrap_or_else(|| {
            std::env::temp_dir().join(format!("gemseek-thumbs-{}", std::process::id()))
        });
    let _ = fs::create_dir_all(&cache_dir);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&cache_dir, fs::Permissions::from_mode(0o700));
    }
    let out_path = cache_dir.join(format!("{}.png", &hash[..24]));
    if out_path.is_file() {
        return Some(out_path);
    }

    let png_bytes = match hit.kind {
        FileKind::Pdf => {
            let page = hit.page_start.unwrap_or(1).max(1);
            let out = Command::new("pdftoppm")
                .args([
                    "-png",
                    "-scale-to",
                    "640",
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
            out.stdout
        }
        FileKind::Video => {
            let seek = hit.time_start_secs.unwrap_or(1);
            let out = Command::new("ffmpeg")
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-ss",
                    &seek.to_string(),
                    "-i",
                ])
                .arg(path)
                .args([
                    "-frames:v",
                    "1",
                    "-vf",
                    "scale=640:-2",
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
            out.stdout
        }
        _ => return None,
    };

    static THUMB_TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = THUMB_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = cache_dir.join(format!(
        "{}.{}.{}.tmp",
        &hash[..24],
        std::process::id(),
        seq
    ));
    fs::write(&tmp_path, &png_bytes).ok()?;
    let _ = fs::rename(&tmp_path, &out_path);
    prune_thumb_cache(&cache_dir);
    Some(out_path)
}

fn prune_thumb_cache(dir: &Path) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(SystemTime, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if p.extension().and_then(|s| s.to_str()) != Some("png") {
                return None;
            }
            let mtime = e.metadata().ok()?.modified().ok()?;
            Some((mtime, p))
        })
        .collect();
    if files.len() <= THUMB_CACHE_LIMIT {
        return;
    }
    files.sort_by_key(|(t, _)| *t);
    let drop_n = files.len().saturating_sub(THUMB_CACHE_LIMIT);
    for (_, p) in files.into_iter().take(drop_n) {
        let _ = fs::remove_file(p);
    }
}

/// Human-readable relative elapsed time (`12s ago`, `4m ago`, `2h ago`, `3d ago`).
pub fn format_relative_age(unix_ts: i64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let diff = now.saturating_sub(unix_ts).max(0);
    if diff < 60 {
        format!("{diff}s ago")
    } else if diff < 3600 {
        format!("{}m ago", diff / 60)
    } else if diff < 86_400 {
        format!("{}h ago", diff / 3600)
    } else {
        format!("{}d ago", diff / 86_400)
    }
}

/// Returns true if `path` is an image format directly decodable by the `image` crate.
pub fn is_previewable_image_path(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png"
            | "jpg"
            | "jpeg"
            | "webp"
            | "gif"
            | "bmp"
            | "tiff"
            | "tif"
            | "ico"
            | "pnm"
            | "qoi"
            | "tga"
    )
}

pub fn key_source_label(source: KeySource) -> &'static str {
    match source {
        KeySource::Flag => "CLI flag",
        KeySource::Env => "GEMINI_API_KEY env",
        KeySource::ConfigFile => "config file",
        KeySource::None => "not configured",
    }
}

/// Expands a leading `~` or `~/` to the user's home directory.
pub fn expand_tilde(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if let Some(home) = dirs::home_dir() {
        if trimmed == "~" {
            return home;
        }
        if let Some(rest) = trimmed.strip_prefix("~/") {
            return home.join(rest);
        }
    }
    PathBuf::from(trimmed)
}

/// Result of inspecting filesystem completions for a partially-typed path.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PathCompletion {
    /// Longest common prefix expansion if it advances the input.
    pub expanded: Option<String>,
    /// Candidate paths (directories end with `/`).
    pub candidates: Vec<String>,
}

/// Computes filesystem completions for `raw_input` (supports `~`, relative, and absolute paths).
/// When `dirs_only` is true, only directories are returned. When `media_only` is true, directories
/// plus image/audio/video files are returned.
pub fn complete_fs_path(raw_input: &str, dirs_only: bool, media_only: bool) -> PathCompletion {
    let trimmed = raw_input.trim();
    let uses_tilde = trimmed == "~" || trimmed.starts_with("~/");
    let home = dirs::home_dir();

    let expanded_path = if trimmed.is_empty() {
        PathBuf::from(".")
    } else {
        expand_tilde(trimmed)
    };

    let ends_with_sep = trimmed.ends_with('/') || trimmed == "~";
    let (search_dir, prefix) = if ends_with_sep && expanded_path.is_dir() {
        (expanded_path.clone(), String::new())
    } else {
        let parent = expanded_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let file_prefix = expanded_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        (parent, file_prefix)
    };

    let Ok(read_dir) = fs::read_dir(&search_dir) else {
        return PathCompletion::default();
    };

    let prefix_lower = prefix.to_ascii_lowercase();
    let show_hidden = prefix.starts_with('.');
    let mut entries: Vec<(bool, String)> = Vec::new();

    for entry in read_dir.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !show_hidden && name.starts_with('.') {
            continue;
        }
        if !prefix.is_empty() && !name.to_ascii_lowercase().starts_with(&prefix_lower) {
            continue;
        }
        let path = entry.path();
        let is_dir = path.is_dir();
        if dirs_only && !is_dir {
            continue;
        }
        if media_only && !is_dir {
            let ok = classify_path(&path).is_some_and(|(k, _)| {
                matches!(k, FileKind::Image | FileKind::Audio | FileKind::Video)
            });
            if !ok {
                continue;
            }
        }
        let mut display = format_display_path(&path, uses_tilde, home.as_deref());
        if is_dir && !display.ends_with('/') {
            display.push('/');
        }
        entries.push((is_dir, display));
    }

    // Directories first, then alphabetical.
    entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let mut candidates: Vec<String> = entries.into_iter().take(40).map(|(_, p)| p).collect();

    // When browsing directly inside a directory (no typed prefix), prepend `../` for mouse nav up.
    if prefix.is_empty() && search_dir.parent().is_some() {
        candidates.insert(0, "../".to_string());
    }

    let expanded = if candidates.len() == 1 && candidates[0] != "../" {
        Some(candidates[0].clone())
    } else if candidates.len() > 1 && !prefix.is_empty() {
        let common = longest_common_prefix(&candidates);
        if common.len() > trimmed.len() {
            Some(common)
        } else {
            None
        }
    } else {
        None
    };

    PathCompletion {
        expanded,
        candidates,
    }
}

fn format_display_path(path: &Path, prefer_tilde: bool, home: Option<&Path>) -> String {
    if prefer_tilde
        && let Some(h) = home
        && let Ok(rel) = path.strip_prefix(h)
    {
        if rel.as_os_str().is_empty() {
            return "~/".to_string();
        }
        return format!("~/{}", rel.display());
    }
    let s = path.display().to_string();
    s.strip_prefix("./").unwrap_or(&s).to_string()
}

fn longest_common_prefix(items: &[String]) -> String {
    let Some(first) = items.first() else {
        return String::new();
    };
    let mut prefix: Vec<char> = first.chars().collect();
    for s in &items[1..] {
        let mut new_len = 0;
        for (a, b) in prefix.iter().zip(s.chars()) {
            if *a == b {
                new_len += 1;
            } else {
                break;
            }
        }
        prefix.truncate(new_len);
        if prefix.is_empty() {
            break;
        }
    }
    prefix.into_iter().collect()
}

fn spawn_detached(mut cmd: Command) -> bool {
    match cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(mut child) => {
            // Reap the child in the background so it never lingers as a zombie.
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            true
        }
        Err(_) => false,
    }
}

/// Opens a file or folder with `xdg-open`, returning an explicit error if missing on disk.
/// Opens `path` with the desktop default handler, returning an explicit error if missing on disk.
pub fn open_existing_path(path: &Path) -> Result<(), &'static str> {
    if !path.exists() {
        return Err("File no longer exists on disk");
    }
    if open_path(path) {
        Ok(())
    } else {
        Err("Failed to open path with system handler")
    }
}

/// Opens the containing folder of `path`, returning an explicit error if missing on disk.
pub fn open_existing_parent_folder(path: &Path) -> Result<(), &'static str> {
    let Some(parent) = path.parent() else {
        return Err("No parent folder");
    };
    if !parent.exists() {
        return Err("Folder no longer exists on disk");
    }
    if open_path(parent) {
        Ok(())
    } else {
        Err("Failed to open path with system handler")
    }
}

/// Opens a file or folder with the desktop default handler (`xdg-open`, `open`, or `start`).
pub fn open_path(path: &Path) -> bool {
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = Command::new("open");
        c.arg(path);
        c
    };
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = Command::new("cmd");
        c.args(["/C", "start", ""]).arg(path);
        c
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let cmd = {
        let mut c = Command::new("xdg-open");
        c.arg(path);
        c
    };
    spawn_detached(cmd)
}

/// Opens the folder that contains `path`.
pub fn open_parent_folder(path: &Path) -> bool {
    path.parent().is_some_and(open_path)
}

/// Copies text to the system clipboard via `wl-copy`/`xclip`/`xsel` (Linux) or `pbcopy` (macOS).
pub fn copy_to_clipboard(text: &str) -> bool {
    #[cfg(target_os = "macos")]
    let candidates: &[(&str, &[&str])] = &[("pbcopy", &[])];
    #[cfg(not(target_os = "macos"))]
    let candidates: &[(&str, &[&str])] = &[
        ("wl-copy", &[]),
        ("xclip", &["-selection", "clipboard"]),
        ("xsel", &["--clipboard", "--input"]),
    ];
    for (bin, args) in candidates {
        let spawned = Command::new(bin)
            .args(*args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        if let Ok(mut child) = spawned {
            if let Some(mut stdin) = child.stdin.take()
                && stdin.write_all(text.as_bytes()).is_err()
            {
                let _ = child.kill();
                let _ = child.wait();
                continue;
            }
            if child.wait().is_ok_and(|s| s.success()) {
                return true;
            }
        }
    }
    false
}

/// Compact relevance label for a result, e.g. `cos 0.612 · kw #2`.
pub fn score_label(hit: &SearchHit) -> String {
    match (hit.vector_score, hit.keyword_rank) {
        (Some(v), Some(k)) => format!("cos {v:.3} · kw #{k}"),
        (Some(v), None) => format!("cos {v:.3}"),
        (None, Some(k)) => format!("kw #{k}"),
        (None, None) => format!("score {:.4}", hit.score),
    }
}

/// Uppercase label for a kind filter (`None` means all kinds).
pub fn kind_filter_label(filter: Option<FileKind>) -> &'static str {
    match filter {
        None => "ALL",
        Some(FileKind::Text) => "TEXT",
        Some(FileKind::Code) => "CODE",
        Some(FileKind::Doc) => "DOC",
        Some(FileKind::Pdf) => "PDF",
        Some(FileKind::Image) => "IMAGE",
        Some(FileKind::Audio) => "AUDIO",
        Some(FileKind::Video) => "VIDEO",
    }
}

/// Cycles `All -> Text -> Code -> Doc -> Pdf -> Image -> Audio -> Video -> All`.
pub fn next_kind_filter(current: Option<FileKind>, forward: bool) -> Option<FileKind> {
    let mut order: Vec<Option<FileKind>> = vec![None];
    order.extend(FileKind::ALL.into_iter().map(Some));
    let idx = order.iter().position(|k| *k == current).unwrap_or(0);
    let len = order.len();
    let next = if forward {
        (idx + 1) % len
    } else {
        (idx + len - 1) % len
    };
    order[next]
}

/// Cycles `Hybrid -> Vector -> Keyword -> Hybrid`.
pub fn next_mode(mode: SearchMode) -> SearchMode {
    match mode {
        SearchMode::Hybrid => SearchMode::Vector,
        SearchMode::Vector => SearchMode::Keyword,
        SearchMode::Keyword => SearchMode::Hybrid,
    }
}

/// Upper-case mode label.
pub fn mode_label(mode: SearchMode) -> &'static str {
    match mode {
        SearchMode::Hybrid => "HYBRID",
        SearchMode::Vector => "VECTOR",
        SearchMode::Keyword => "KEYWORD",
    }
}

/// Human readable byte size (`15.1 MB`).
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Human-readable multi-day completion ETA (`Up to date`, `42s`, `4m 12s`, `18m`, `4h 12m`, `3d 18h`).
pub fn format_eta_long(secs: u64) -> String {
    if secs == 0 {
        return "Up to date".to_string();
    }
    if secs < 60 {
        return format!("{secs}s");
    }
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3600;
    let mins = (secs % 3600) / 60;
    let rem_s = secs % 60;
    if days > 0 {
        if hours > 0 {
            format!("{days}d {hours}h")
        } else {
            format!("{days}d")
        }
    } else if hours > 0 {
        format!("{hours}h {mins:02}m")
    } else if mins < 10 {
        format!("{mins}m {rem_s:02}s")
    } else {
        format!("{mins}m")
    }
}

/// Human readable countdown (`2h 05m`, `4m 12s`, `38s`).
pub fn format_eta(secs: i64) -> String {
    let s = secs.max(0);
    let (h, m, sec) = (s / 3600, (s % 3600) / 60, s % 60);
    if h > 0 {
        format!("{h}h {m:02}m")
    } else if m > 0 {
        format!("{m}m {sec:02}s")
    } else {
        format!("{sec}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind_filter_cycles_forward_and_backward() {
        let mut cur = None;
        let mut seen = Vec::new();
        for _ in 0..8 {
            cur = next_kind_filter(cur, true);
            seen.push(kind_filter_label(cur));
        }
        assert_eq!(
            seen,
            [
                "TEXT", "CODE", "DOC", "PDF", "IMAGE", "AUDIO", "VIDEO", "ALL"
            ]
        );
        assert_eq!(next_kind_filter(None, false), Some(FileKind::Video));
    }

    #[test]
    fn mode_cycles_and_formatters_are_stable() {
        assert_eq!(next_mode(SearchMode::Hybrid), SearchMode::Vector);
        assert_eq!(next_mode(SearchMode::Keyword), SearchMode::Hybrid);
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(15_859_712), "15.1 MB");
        assert_eq!(format_eta(38), "38s");
        assert_eq!(format_eta(252), "4m 12s");
        assert_eq!(format_eta(7500), "2h 05m");
    }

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
        assert_eq!(
            db.get_daemon_state("rpm_limit").unwrap().as_deref(),
            Some("75")
        );
        assert_eq!(
            db.get_daemon_state("rpd_limit").unwrap().as_deref(),
            Some("900")
        );
        assert_eq!(
            db.get_daemon_state("interval_secs").unwrap().as_deref(),
            Some("45")
        );
    }

    #[test]
    fn path_completion_filters_dirs_and_media() {
        let dir = tempfile::TempDir::new().unwrap();
        fs::create_dir(dir.path().join("alpha_dir")).unwrap();
        fs::create_dir(dir.path().join("alpha_other")).unwrap();
        fs::write(dir.path().join("alpha_pic.png"), b"png").unwrap();
        fs::write(dir.path().join("alpha_note.txt"), b"txt").unwrap();

        let prefix = format!("{}/alpha", dir.path().display());
        let dirs = complete_fs_path(&prefix, true, false);
        assert_eq!(dirs.candidates.len(), 2);
        assert!(dirs.candidates.iter().all(|c| c.ends_with('/')));
        assert_eq!(
            dirs.expanded.as_deref(),
            Some(format!("{}/alpha_", dir.path().display()).as_str())
        );

        let media = complete_fs_path(&prefix, false, true);
        assert_eq!(media.candidates.len(), 3); // 2 dirs + 1 png, excludes .txt
        assert!(
            media
                .candidates
                .iter()
                .any(|c| c.ends_with("alpha_pic.png"))
        );
        assert!(
            !media
                .candidates
                .iter()
                .any(|c| c.ends_with("alpha_note.txt"))
        );

        // Browsing a directory directly (trailing `/`) prepends `../` for parent navigation
        let browse = complete_fs_path(&format!("{}/", dir.path().display()), true, false);
        assert_eq!(browse.candidates.first().map(String::as_str), Some("../"));
    }

    #[test]
    fn streaming_line_window_reads_around_target_line() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("big.csv");
        let content: String = (1..=200).map(|i| format!("row_{i},value_{i}\n")).collect();
        fs::write(&file, content).unwrap();

        let (first_no, lines) = read_line_window(&file, 150, 3, 10).unwrap();
        assert_eq!(first_no, 147);
        assert_eq!(lines.len(), 10);
        assert_eq!(lines[0], "row_147,value_147");
        assert_eq!(lines[3], "row_150,value_150");
    }
}
