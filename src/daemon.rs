use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rusqlite::{Connection, params};

use crate::config::{
    DEFAULT_CONCURRENCY, DEFAULT_DAEMON_INTERVAL_SECS, DEFAULT_RPD_LIMIT, DEFAULT_RPM_LIMIT,
    DEFAULT_TPM_LIMIT, daemon_log_path, daemon_pid_path, resolve_api_key,
};
use crate::db::Db;
use crate::error::{GemseekError, Result};
use crate::gemini::GeminiClient;
use crate::ignore::WalkOptions;
use crate::indexer::{IndexOptions, ProgressEvent, run_index_with_control};
use crate::rate_limit::{
    RateLimitConfig, RateLimiter, format_duration_human, format_utc_timestamp, pacific_date_string,
    unix_now_secs,
};
use crate::types::DaemonStatusReport;

const MAX_LOG_BYTES: u64 = 10 * 1024 * 1024;

/// Runtime tuning persisted in `daemon_state` and configurable via CLI flags.
#[derive(Debug, Clone, Copy)]
pub struct DaemonRuntimeConfig {
    pub rate_limit: RateLimitConfig,
    pub interval_secs: u64,
    pub concurrency: usize,
}

impl Default for DaemonRuntimeConfig {
    fn default() -> Self {
        Self {
            rate_limit: RateLimitConfig {
                rpm: DEFAULT_RPM_LIMIT,
                tpm: DEFAULT_TPM_LIMIT,
                rpd: DEFAULT_RPD_LIMIT,
            },
            interval_secs: DEFAULT_DAEMON_INTERVAL_SECS,
            concurrency: DEFAULT_CONCURRENCY,
        }
    }
}

/// Optional overrides passed to `daemon run`.
#[derive(Debug, Clone, Default)]
pub struct DaemonRunOverrides {
    pub rpm: Option<usize>,
    pub tpm: Option<u64>,
    pub rpd: Option<usize>,
    pub interval_secs: Option<u64>,
    pub concurrency: Option<usize>,
}

/// Result of launching the background daemon.
#[derive(Debug, Clone)]
pub enum SpawnOutcome {
    Started { pid: u32, log_path: PathBuf },
    AlreadyRunning { pid: u32, log_path: PathBuf },
}

/// Result of stopping the background daemon.
#[derive(Debug, Clone)]
pub struct StopOutcome {
    pub was_running: bool,
    pub pid: Option<u32>,
    pub exited_cleanly: bool,
}

/// Checks whether an OS process ID is currently alive (and not a zombie on Linux).
pub fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        let stat_path = format!("/proc/{pid}/stat");
        let Ok(content) = fs::read_to_string(stat_path) else {
            return false;
        };
        if let Some(rparen) = content.rfind(')') {
            let after = content[rparen + 1..].trim_start();
            if after.starts_with('Z') {
                return false;
            }
            return true;
        }
        false
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

fn is_gemseek_daemon_cmdline(raw: &[u8]) -> bool {
    let args: Vec<String> = raw
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    let Some(argv0) = args.first() else {
        return false;
    };
    let bin_name = Path::new(argv0)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| argv0.clone());
    if !bin_name.starts_with("gemseek") {
        return false;
    }
    let has_daemon = args.iter().skip(1).any(|a| a == "daemon");
    let has_run = args.iter().skip(1).any(|a| a == "run");
    has_daemon && has_run
}

/// Checks whether `pid` is alive AND actually refers to a running `gemseek ... daemon run` process.
pub fn is_gemseek_daemon_pid(pid: u32) -> bool {
    if !is_pid_alive(pid) {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        let Ok(raw) = fs::read(format!("/proc/{pid}/cmdline")) else {
            return false;
        };
        is_gemseek_daemon_cmdline(&raw)
    }
    #[cfg(not(target_os = "linux"))]
    {
        true
    }
}

fn read_active_pid(db_path: &Path, db: Option<&Db>) -> Option<u32> {
    let pid_path = daemon_pid_path(db_path);
    if let Ok(raw) = fs::read_to_string(&pid_path)
        && let Ok(pid) = raw.trim().parse::<u32>()
        && is_gemseek_daemon_pid(pid)
    {
        return Some(pid);
    }
    if let Some(d) = db {
        let state = d
            .get_daemon_state("state")
            .ok()
            .flatten()
            .unwrap_or_default();
        if !matches!(state.as_str(), "stopped" | "not_started" | "")
            && let Ok(Some(raw)) = d.get_daemon_state("pid")
            && let Ok(pid) = raw.trim().parse::<u32>()
            && is_gemseek_daemon_pid(pid)
        {
            return Some(pid);
        }
    }
    None
}

fn rotate_log_if_needed(log_path: &Path) {
    if let Ok(meta) = fs::metadata(log_path)
        && meta.len() > MAX_LOG_BYTES
    {
        let mut rotated = log_path.as_os_str().to_os_string();
        rotated.push(".1");
        let _ = fs::rename(log_path, PathBuf::from(rotated));
    }
}

fn append_log(log_path: &Path, msg: &str) {
    if let Some(parent) = log_path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = fs::create_dir_all(parent);
    }
    rotate_log_if_needed(log_path);
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(log_path) {
        let ts = format_utc_timestamp(unix_now_secs());
        let _ = writeln!(f, "[{ts}] {msg}");
    }
}

/// Spawns a detached background daemon process for `db_path`, or signals an active daemon to rescan.
pub fn spawn_background(
    db_path: &Path,
    api_key: &str,
    req_model: Option<&str>,
    req_dim: Option<usize>,
    cfg: DaemonRuntimeConfig,
) -> Result<SpawnOutcome> {
    let mut db = Db::open(db_path, req_model, req_dim)?;
    let log_path = daemon_log_path(db_path);

    if let Some(pid) = read_active_pid(db_path, Some(&db)) {
        db.set_daemon_states(&[("rescan_requested", "1"), ("stop_requested", "0")])?;
        append_log(
            &log_path,
            "rescan requested by foreground command while daemon running",
        );
        return Ok(SpawnOutcome::AlreadyRunning { pid, log_path });
    }

    let rpm_s = cfg.rate_limit.rpm.to_string();
    let tpm_s = cfg.rate_limit.tpm.to_string();
    let rpd_s = cfg.rate_limit.rpd.to_string();
    let int_s = cfg.interval_secs.max(5).to_string();
    let conc_s = cfg.concurrency.max(1).to_string();
    let log_s = log_path.to_string_lossy().to_string();

    db.set_daemon_states(&[
        ("rpm_limit", &rpm_s),
        ("tpm_limit", &tpm_s),
        ("rpd_limit", &rpd_s),
        ("interval_secs", &int_s),
        ("concurrency", &conc_s),
        ("log_path", &log_s),
        ("stop_requested", "0"),
        ("rescan_requested", "0"),
    ])?;

    if let Some(parent) = log_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    rotate_log_if_needed(&log_path);
    let log_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)?;
    let log_err = log_file.try_clone()?;

    let exe = std::env::current_exe()?;
    let mut cmd = Command::new(&exe);
    cmd.arg("--db")
        .arg(db_path)
        .arg("daemon")
        .arg("run")
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err))
        .env("GEMINI_API_KEY", api_key);

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let mut child = cmd.spawn()?;
    let pid = child.id();

    let pid_path = daemon_pid_path(db_path);
    fs::write(&pid_path, format!("{pid}\n"))?;
    db.set_daemon_state("pid", &pid.to_string())?;

    // Brief check to catch immediate startup failures cleanly.
    std::thread::sleep(Duration::from_millis(120));
    if let Ok(Some(status)) = child.try_wait() {
        let _ = fs::remove_file(&pid_path);
        return Err(GemseekError::Runtime(format!(
            "Background daemon exited immediately ({status}). Check log: {}",
            log_path.display()
        )));
    }

    Ok(SpawnOutcome::Started { pid, log_path })
}

struct DaemonStateWriter {
    conn: Connection,
}

impl DaemonStateWriter {
    fn open(db_path: &Path) -> Result<Self> {
        let conn = Connection::open(db_path)?;
        conn.execute_batch("PRAGMA busy_timeout = 5000;")?;
        Ok(Self { conn })
    }

    fn set_pairs(&self, pairs: &[(&str, &str)]) {
        for (k, v) in pairs {
            let _ = self.conn.execute(
                "INSERT INTO daemon_state(key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![k, v],
            );
        }
    }
}

/// Runs the continuous daemon loop in the foreground (used by `daemon run` and `systemd`).
pub async fn run_daemon_loop(
    db_path: &Path,
    config_path: &Path,
    flag_api_key: Option<&str>,
    req_model: Option<&str>,
    req_dim: Option<usize>,
    overrides: DaemonRunOverrides,
) -> Result<()> {
    let mut db = Db::open(db_path, req_model, req_dim)?;
    let my_pid = std::process::id();
    let pid_path = daemon_pid_path(db_path);
    let log_path = daemon_log_path(db_path);

    if let Some(other) = read_active_pid(db_path, Some(&db))
        && other != my_pid
    {
        return Err(GemseekError::InvalidConfig(format!(
            "gemseek daemon is already running (pid {other}). Stop it first with `gemseek daemon stop`."
        )));
    }

    if let Some(parent) = pid_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    fs::write(&pid_path, format!("{my_pid}\n"))?;

    let state_writer = DaemonStateWriter::open(db_path)?;
    let stop_flag = Arc::new(AtomicBool::new(false));

    {
        let sf = stop_flag.clone();
        tokio::spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            sf.store(true, Ordering::SeqCst);
        });
    }
    #[cfg(unix)]
    {
        let sf = stop_flag.clone();
        if let Ok(mut sigterm) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            tokio::spawn(async move {
                sigterm.recv().await;
                sf.store(true, Ordering::SeqCst);
            });
        }
    }

    let cfg = resolve_daemon_runtime_config(&db, &overrides)?;
    let now_s = unix_now_secs();
    let now_str = now_s.to_string();
    let pid_str = my_pid.to_string();
    let rpm_s = cfg.rate_limit.rpm.to_string();
    let tpm_s = cfg.rate_limit.tpm.to_string();
    let rpd_s = cfg.rate_limit.rpd.to_string();
    let int_s = cfg.interval_secs.to_string();
    let conc_s = cfg.concurrency.to_string();
    let log_s = log_path.to_string_lossy().to_string();

    db.set_daemon_states(&[
        ("pid", &pid_str),
        ("state", "starting"),
        ("started_at", &now_str),
        ("updated_at", &now_str),
        ("stop_requested", "0"),
        ("rescan_requested", "0"),
        ("rpm_limit", &rpm_s),
        ("tpm_limit", &tpm_s),
        ("rpd_limit", &rpd_s),
        ("interval_secs", &int_s),
        ("concurrency", &conc_s),
        ("log_path", &log_s),
        ("current_file", ""),
        ("current_chunk", ""),
        ("current_file_chunks", ""),
        ("pause_reason", ""),
        ("resume_at", ""),
        ("last_error", ""),
        ("session_files_indexed", "0"),
        ("session_chunks_embedded", "0"),
        ("session_chunks_reused", "0"),
        ("session_api_calls", "0"),
        ("session_tokens", "0"),
    ])?;

    append_log(
        &log_path,
        &format!(
            "daemon started (pid={my_pid}, model={}, dim={}, rpm={}, tpm={}, rpd={}, interval={}s, concurrency={})",
            db.model(),
            db.dimensions(),
            cfg.rate_limit.rpm,
            cfg.rate_limit.tpm,
            cfg.rate_limit.rpd,
            cfg.interval_secs,
            cfg.concurrency
        ),
    );

    let pt_date = pacific_date_string(unix_now_secs());
    let daily_calls = db.get_daily_calls(&pt_date)?;
    let limiter = Arc::new(RateLimiter::new(cfg.rate_limit, pt_date, daily_calls));

    let mut session_files = 0usize;
    let mut session_embedded = 0usize;
    let mut session_reused = 0usize;
    let mut session_calls = 0usize;
    let mut session_tokens = 0u64;

    loop {
        if daemon_should_stop(&stop_flag, &db) {
            break;
        }

        let _ = db.set_daemon_state("rescan_requested", "0");
        let watch_roots = db.list_watch_roots()?;

        if watch_roots.is_empty() {
            let now_u = unix_now_secs().to_string();
            state_writer.set_pairs(&[
                ("state", "idle"),
                ("updated_at", &now_u),
                ("current_file", ""),
                ("current_chunk", ""),
                ("current_file_chunks", ""),
                ("pause_reason", ""),
                ("resume_at", ""),
            ]);
        } else {
            let (maybe_key, _) = resolve_api_key(flag_api_key, config_path);
            let Some(api_key) = maybe_key else {
                let err_msg = "Gemini API key not configured; run `gemseek auth set`";
                append_log(&log_path, err_msg);
                let now_u = unix_now_secs().to_string();
                state_writer.set_pairs(&[
                    ("state", "error"),
                    ("last_error", err_msg),
                    ("updated_at", &now_u),
                ]);
                if sleep_daemon_interval(cfg.interval_secs, &stop_flag, &db).await {
                    break;
                }
                continue;
            };

            let client = GeminiClient::new(api_key, db.model().to_string(), db.dimensions())?;

            for root_cfg in &watch_roots {
                if daemon_should_stop(&stop_flag, &db) {
                    break;
                }

                let idx_opts = IndexOptions {
                    walk: WalkOptions {
                        allowed_kinds: root_cfg.kinds.iter().copied().collect(),
                        max_file_bytes: root_cfg.max_file_bytes,
                        max_media_bytes: root_cfg.max_media_bytes,
                        no_ignore: root_cfg.no_ignore,
                        hidden: root_cfg.hidden,
                        include_secrets: root_cfg.include_secrets,
                        active_db_path: Some(db_path.to_path_buf()),
                    },
                    pdf_pages_per_chunk: root_cfg.pdf_pages,
                    audio_chunk_secs: root_cfg.audio_secs,
                    video_chunk_secs: root_cfg.video_secs,
                    video_audio: root_cfg.video_audio,
                    visual_docs: root_cfg.visual_docs,
                    concurrency: cfg.concurrency,
                    prune: root_cfg.prune,
                    force: false,
                    rate_limit: cfg.rate_limit,
                    wait_for_daily_quota: true,
                };

                let root_path_buf = PathBuf::from(&root_cfg.path);
                let res = run_index_with_control(
                    &mut db,
                    &client,
                    &[root_path_buf],
                    &idx_opts,
                    limiter.clone(),
                    stop_flag.clone(),
                    true,
                    |ev| {
                        let now_u = unix_now_secs().to_string();
                        match ev {
                            ProgressEvent::Scanning => {
                                state_writer.set_pairs(&[
                                    ("state", "scanning"),
                                    ("updated_at", &now_u),
                                    ("pause_reason", ""),
                                    ("resume_at", ""),
                                ]);
                            }
                            ProgressEvent::Scanned { total_files } => {
                                append_log(
                                    &log_path,
                                    &format!("scanning {}: {total_files} candidate file(s)", root_cfg.path),
                                );
                                state_writer.set_pairs(&[
                                    ("state", "indexing"),
                                    ("updated_at", &now_u),
                                ]);
                            }
                            ProgressEvent::FileStarted {
                                rel_path,
                                total_chunks,
                                cached_chunks,
                            } => {
                                let cc = cached_chunks.to_string();
                                let tc = total_chunks.to_string();
                                state_writer.set_pairs(&[
                                    ("state", "indexing"),
                                    ("current_file", &rel_path),
                                    ("current_chunk", &cc),
                                    ("current_file_chunks", &tc),
                                    ("pause_reason", ""),
                                    ("resume_at", ""),
                                    ("updated_at", &now_u),
                                ]);
                            }
                            ProgressEvent::ChunkProcessed {
                                rel_path,
                                completed,
                                total,
                                ..
                            } => {
                                let comp = completed.to_string();
                                let tot = total.to_string();
                                state_writer.set_pairs(&[
                                    ("state", "indexing"),
                                    ("current_file", &rel_path),
                                    ("current_chunk", &comp),
                                    ("current_file_chunks", &tot),
                                    ("updated_at", &now_u),
                                ]);
                            }
                            ProgressEvent::FileProcessed {
                                rel_path,
                                embedded_chunks,
                                reused_chunks,
                            } => {
                                append_log(
                                    &log_path,
                                    &format!(
                                        "indexed {rel_path} (+{embedded_chunks} embedded, {reused_chunks} reused)"
                                    ),
                                );
                                state_writer.set_pairs(&[("updated_at", &now_u)]);
                            }
                            ProgressEvent::RateLimited { pause } => {
                                let paused_state = format!("paused_{}", pause.kind);
                                let resume_s = pause.resume_at_unix.to_string();
                                append_log(
                                    &log_path,
                                    &format!(
                                        "paused ({}) for {}: {}",
                                        pause.kind,
                                        format_duration_human(pause.wait_secs),
                                        pause.reason
                                    ),
                                );
                                state_writer.set_pairs(&[
                                    ("state", &paused_state),
                                    ("pause_reason", &pause.reason),
                                    ("resume_at", &resume_s),
                                    ("updated_at", &now_u),
                                ]);
                            }
                            ProgressEvent::Resumed => {
                                append_log(&log_path, "rate limit window reset; resuming indexing");
                                state_writer.set_pairs(&[
                                    ("state", "indexing"),
                                    ("pause_reason", ""),
                                    ("resume_at", ""),
                                    ("updated_at", &now_u),
                                ]);
                            }
                            ProgressEvent::Pruned { count } => {
                                append_log(&log_path, &format!("pruned {count} deleted file(s)"));
                            }
                        }
                    },
                )
                .await;

                match res {
                    Ok(stats) => {
                        session_files += stats.indexed;
                        session_embedded += stats.chunks_embedded;
                        session_reused += stats.chunks_reused;
                        session_calls += stats.api_calls;
                        session_tokens += stats.tokens_used;

                        let sf_s = session_files.to_string();
                        let se_s = session_embedded.to_string();
                        let sr_s = session_reused.to_string();
                        let sc_s = session_calls.to_string();
                        let st_s = session_tokens.to_string();
                        let now_u = unix_now_secs().to_string();
                        state_writer.set_pairs(&[
                            ("session_files_indexed", &sf_s),
                            ("session_chunks_embedded", &se_s),
                            ("session_chunks_reused", &sr_s),
                            ("session_api_calls", &sc_s),
                            ("session_tokens", &st_s),
                            ("updated_at", &now_u),
                        ]);

                        for issue in &stats.errors {
                            append_log(&log_path, &format!("issue ({}): {}", issue.path, issue.reason));
                            state_writer.set_pairs(&[("last_error", &issue.reason)]);
                        }

                        if stats.interrupted {
                            break;
                        }
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        append_log(&log_path, &format!("root error ({}): {msg}", root_cfg.path));
                        let now_u = unix_now_secs().to_string();
                        state_writer.set_pairs(&[("last_error", &msg), ("updated_at", &now_u)]);
                    }
                }
            }

            let now_u = unix_now_secs().to_string();
            state_writer.set_pairs(&[
                ("state", "idle"),
                ("last_scan_at", &now_u),
                ("updated_at", &now_u),
                ("current_file", ""),
                ("current_chunk", ""),
                ("current_file_chunks", ""),
                ("pause_reason", ""),
                ("resume_at", ""),
            ]);
        }

        if daemon_should_stop(&stop_flag, &db) {
            break;
        }
        if sleep_daemon_interval(cfg.interval_secs, &stop_flag, &db).await {
            break;
        }
    }

    let now_u = unix_now_secs().to_string();
    let _ = db.set_daemon_states(&[
        ("pid", ""),
        ("state", "stopped"),
        ("updated_at", &now_u),
        ("current_file", ""),
        ("current_chunk", ""),
        ("current_file_chunks", ""),
        ("pause_reason", ""),
        ("resume_at", ""),
    ]);

    if let Ok(raw) = fs::read_to_string(&pid_path)
        && raw.trim().parse::<u32>() == Ok(my_pid)
    {
        let _ = fs::remove_file(&pid_path);
    }
    append_log(&log_path, "daemon stopped cleanly");
    Ok(())
}

fn resolve_daemon_runtime_config(
    db: &Db,
    overrides: &DaemonRunOverrides,
) -> Result<DaemonRuntimeConfig> {
    let state = db.get_all_daemon_state()?;
    let parse_usize = |key: &str| state.get(key).and_then(|s| s.parse::<usize>().ok());
    let parse_u64 = |key: &str| state.get(key).and_then(|s| s.parse::<u64>().ok());

    let rpm = overrides
        .rpm
        .or_else(|| parse_usize("rpm_limit"))
        .unwrap_or(DEFAULT_RPM_LIMIT);
    let tpm = overrides
        .tpm
        .or_else(|| parse_u64("tpm_limit"))
        .unwrap_or(DEFAULT_TPM_LIMIT);
    let rpd = overrides
        .rpd
        .or_else(|| parse_usize("rpd_limit"))
        .unwrap_or(DEFAULT_RPD_LIMIT);
    let interval_secs = overrides
        .interval_secs
        .or_else(|| parse_u64("interval_secs"))
        .unwrap_or(DEFAULT_DAEMON_INTERVAL_SECS)
        .max(5);
    let concurrency = overrides
        .concurrency
        .or_else(|| parse_usize("concurrency"))
        .unwrap_or(DEFAULT_CONCURRENCY)
        .max(1);

    Ok(DaemonRuntimeConfig {
        rate_limit: RateLimitConfig { rpm, tpm, rpd },
        interval_secs,
        concurrency,
    })
}

fn daemon_should_stop(stop_flag: &AtomicBool, db: &Db) -> bool {
    if stop_flag.load(Ordering::Relaxed) {
        return true;
    }
    db.get_daemon_state("stop_requested")
        .ok()
        .flatten()
        .as_deref()
        == Some("1")
}

async fn sleep_daemon_interval(interval_secs: u64, stop_flag: &AtomicBool, db: &Db) -> bool {
    let target = unix_now_secs() + interval_secs.max(1) as i64;
    loop {
        if daemon_should_stop(stop_flag, db) {
            return true;
        }
        if db
            .get_daemon_state("rescan_requested")
            .ok()
            .flatten()
            .as_deref()
            == Some("1")
        {
            return false;
        }
        if unix_now_secs() >= target {
            return false;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// Signals a running daemon to stop cleanly and waits up to 5 seconds for it to exit.
pub fn stop_daemon(db_path: &Path) -> Result<StopOutcome> {
    if db_path.exists()
        && let Ok(db) = Db::open_existing(db_path, None, None)
    {
        let _ = db.set_daemon_state("stop_requested", "1");
    }

    let db_opt = if db_path.exists() {
        Db::open_existing(db_path, None, None).ok()
    } else {
        None
    };

    let pid = read_active_pid(db_path, db_opt.as_ref());
    let Some(pid) = pid else {
        let _ = fs::remove_file(daemon_pid_path(db_path));
        return Ok(StopOutcome {
            was_running: false,
            pid: None,
            exited_cleanly: true,
        });
    };

    #[cfg(unix)]
    {
        let _ = Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    let mut exited = false;
    for _ in 0..25 {
        if !is_pid_alive(pid) {
            exited = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }

    if exited {
        let _ = fs::remove_file(daemon_pid_path(db_path));
        if let Some(mut db) = db_opt {
            let _ = db.set_daemon_states(&[("state", "stopped"), ("pid", "")]);
        }
    }

    Ok(StopOutcome {
        was_running: true,
        pid: Some(pid),
        exited_cleanly: exited,
    })
}

/// Collects live + persisted daemon status metadata.
pub fn daemon_status(
    db_path: &Path,
    req_model: Option<&str>,
    req_dim: Option<usize>,
) -> Result<DaemonStatusReport> {
    let log_path = daemon_log_path(db_path);
    let pid_path = daemon_pid_path(db_path);
    let pt_today = pacific_date_string(unix_now_secs());

    if !db_path.exists() {
        return Ok(DaemonStatusReport {
            running: false,
            stale_pid: false,
            pid: None,
            state: "not_started".to_string(),
            db_path: db_path.to_string_lossy().to_string(),
            log_path: log_path.to_string_lossy().to_string(),
            started_at: None,
            updated_at: None,
            last_scan_at: None,
            current_file: None,
            current_chunk: None,
            current_file_chunks: None,
            pause_reason: None,
            resume_at: None,
            rpm_limit: DEFAULT_RPM_LIMIT,
            tpm_limit: DEFAULT_TPM_LIMIT,
            rpd_limit: DEFAULT_RPD_LIMIT,
            interval_secs: DEFAULT_DAEMON_INTERVAL_SECS,
            concurrency: DEFAULT_CONCURRENCY,
            daily_calls_date: pt_today,
            daily_calls_count: 0,
            pending_cached_chunks: 0,
            session_files_indexed: 0,
            session_chunks_embedded: 0,
            session_chunks_reused: 0,
            session_api_calls: 0,
            session_tokens: 0,
            last_error: None,
            watch_roots: Vec::new(),
        });
    }

    let db = Db::open_existing(db_path, req_model, req_dim)?;
    let st = db.get_all_daemon_state()?;
    let watch_roots = db.list_watch_roots()?;
    let pending_cached_chunks = db.pending_embedding_count()?;
    let daily_calls_count = db.get_daily_calls(&pt_today)?;

    let raw_state = st
        .get("state")
        .cloned()
        .unwrap_or_else(|| "not_started".to_string());

    let file_pid = fs::read_to_string(&pid_path)
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok());
    let state_pid = st.get("pid").and_then(|s| s.trim().parse::<u32>().ok());
    let active_pid = read_active_pid(db_path, Some(&db));
    let running = active_pid.is_some();

    let stale_pid = !running
        && (file_pid.is_some()
            || (!matches!(raw_state.as_str(), "stopped" | "not_started") && state_pid.is_some()));

    let non_empty = |key: &str| {
        st.get(key)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };
    let parse_i64 = |key: &str| non_empty(key).and_then(|s| s.parse::<i64>().ok());
    let parse_usize = |key: &str| non_empty(key).and_then(|s| s.parse::<usize>().ok());
    let parse_u64 = |key: &str| non_empty(key).and_then(|s| s.parse::<u64>().ok());

    let state = if running {
        raw_state
    } else if stale_pid {
        "stopped_unexpectedly".to_string()
    } else if raw_state == "not_started" {
        "not_started".to_string()
    } else {
        "stopped".to_string()
    };

    Ok(DaemonStatusReport {
        running,
        stale_pid,
        pid: active_pid,
        state,
        db_path: db_path.to_string_lossy().to_string(),
        log_path: st
            .get("log_path")
            .cloned()
            .unwrap_or_else(|| log_path.to_string_lossy().to_string()),
        started_at: parse_i64("started_at"),
        updated_at: parse_i64("updated_at"),
        last_scan_at: parse_i64("last_scan_at"),
        current_file: non_empty("current_file"),
        current_chunk: parse_usize("current_chunk"),
        current_file_chunks: parse_usize("current_file_chunks"),
        pause_reason: non_empty("pause_reason"),
        resume_at: parse_i64("resume_at"),
        rpm_limit: parse_usize("rpm_limit").unwrap_or(DEFAULT_RPM_LIMIT),
        tpm_limit: parse_u64("tpm_limit").unwrap_or(DEFAULT_TPM_LIMIT),
        rpd_limit: parse_usize("rpd_limit").unwrap_or(DEFAULT_RPD_LIMIT),
        interval_secs: parse_u64("interval_secs").unwrap_or(DEFAULT_DAEMON_INTERVAL_SECS),
        concurrency: parse_usize("concurrency").unwrap_or(DEFAULT_CONCURRENCY),
        daily_calls_date: pt_today,
        daily_calls_count,
        pending_cached_chunks,
        session_files_indexed: parse_usize("session_files_indexed").unwrap_or(0),
        session_chunks_embedded: parse_usize("session_chunks_embedded").unwrap_or(0),
        session_chunks_reused: parse_usize("session_chunks_reused").unwrap_or(0),
        session_api_calls: parse_usize("session_api_calls").unwrap_or(0),
        session_tokens: parse_u64("session_tokens").unwrap_or(0),
        last_error: non_empty("last_error"),
        watch_roots,
    })
}

/// Prints the last `lines` from `log_path`, optionally tailing live until Ctrl-C.
pub async fn tail_logs(log_path: &Path, lines: usize, follow: bool) -> Result<()> {
    if !log_path.exists() {
        if !follow {
            println!("No daemon log yet at {}", log_path.display());
            return Ok(());
        }
        eprintln!("Waiting for log file at {}...", log_path.display());
        while !log_path.exists() {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => return Ok(()),
                _ = tokio::time::sleep(Duration::from_millis(300)) => {}
            }
        }
    }

    let file = File::open(log_path)?;
    let reader = BufReader::new(file);
    let mut ring: VecDeque<String> = VecDeque::with_capacity(lines.max(1));
    for line in reader.lines() {
        let l = line?;
        if ring.len() == lines.max(1) {
            ring.pop_front();
        }
        ring.push_back(l);
    }
    for l in &ring {
        println!("{l}");
    }

    if !follow {
        return Ok(());
    }

    let mut offset = fs::metadata(log_path).map(|m| m.len()).unwrap_or(0);
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => return Ok(()),
            _ = tokio::time::sleep(Duration::from_millis(300)) => {
                if let Ok(meta) = fs::metadata(log_path) {
                    if meta.len() < offset {
                        offset = 0;
                    }
                    if meta.len() > offset
                        && let Ok(mut f) = File::open(log_path)
                        && f.seek(SeekFrom::Start(offset)).is_ok()
                    {
                        let mut buf = String::new();
                        if let Ok(n) = f.read_to_string(&mut buf) && n > 0 {
                            print!("{buf}");
                            let _ = std::io::stdout().flush();
                            offset += n as u64;
                        }
                    }
                }
            }
        }
    }
}

/// Installs and enables a `systemd --user` unit (`gemseek.service`) on Linux.
pub fn install_systemd_service(db_path: &Path) -> Result<PathBuf> {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = db_path;
        return Err(GemseekError::InvalidConfig(
            "systemd --user service installation is only supported on Linux".to_string(),
        ));
    }
    #[cfg(target_os = "linux")]
    {
        let cfg_dir = dirs::config_dir().ok_or_else(|| {
            GemseekError::InvalidConfig("Cannot determine XDG config directory".to_string())
        })?;
        let unit_dir = cfg_dir.join("systemd").join("user");
        fs::create_dir_all(&unit_dir)?;
        let unit_path = unit_dir.join("gemseek.service");

        let exe = std::env::current_exe()?;
        let exe_q = quote_systemd_arg(&exe.to_string_lossy());
        let db_q = quote_systemd_arg(&db_path.to_string_lossy());

        let unit = format!(
            "[Unit]\n\
             Description=gemseek multimodal local file indexing daemon\n\
             After=network-online.target\n\
             Wants=network-online.target\n\
             \n\
             [Service]\n\
             Type=simple\n\
             ExecStart={exe_q} --db {db_q} daemon run\n\
             Restart=on-failure\n\
             RestartSec=15\n\
             \n\
             [Install]\n\
             WantedBy=default.target\n"
        );
        fs::write(&unit_path, unit)?;

        run_systemctl(&["--user", "daemon-reload"])?;
        run_systemctl(&["--user", "enable", "--now", "gemseek.service"])?;
        Ok(unit_path)
    }
}

/// Disables and removes the `systemd --user` `gemseek.service` unit on Linux.
pub fn uninstall_systemd_service() -> Result<Option<PathBuf>> {
    #[cfg(not(target_os = "linux"))]
    {
        return Err(GemseekError::InvalidConfig(
            "systemd --user service management is only supported on Linux".to_string(),
        ));
    }
    #[cfg(target_os = "linux")]
    {
        let cfg_dir = dirs::config_dir().ok_or_else(|| {
            GemseekError::InvalidConfig("Cannot determine XDG config directory".to_string())
        })?;
        let unit_path = cfg_dir.join("systemd").join("user").join("gemseek.service");

        let _ = Command::new("systemctl")
            .args(["--user", "disable", "--now", "gemseek.service"])
            .status();

        if unit_path.exists() {
            fs::remove_file(&unit_path)?;
            let _ = Command::new("systemctl")
                .args(["--user", "daemon-reload"])
                .status();
            Ok(Some(unit_path))
        } else {
            Ok(None)
        }
    }
}

#[cfg(target_os = "linux")]
fn quote_systemd_arg(arg: &str) -> String {
    let escaped = arg.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

#[cfg(target_os = "linux")]
fn run_systemctl(args: &[&str]) -> Result<()> {
    let out = Command::new("systemctl").args(args).output()?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(GemseekError::Runtime(format!(
            "`systemctl {}` failed: {}",
            args.join(" "),
            stderr.trim()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn matches_only_gemseek_daemon_run_cmdline() {
        assert!(is_gemseek_daemon_cmdline(
            b"/home/saidul/.local/bin/gemseek\0--db\0/tmp/index.db\0daemon\0run\0"
        ));
        assert!(is_gemseek_daemon_cmdline(b"gemseek\0daemon\0run\0"));
        assert!(!is_gemseek_daemon_cmdline(b"/usr/bin/pipewire\0"));
        assert!(!is_gemseek_daemon_cmdline(b"/home/saidul/.local/bin/gemseek\0status\0"));
        assert!(!is_gemseek_daemon_cmdline(b""));
    }

    #[test]
    fn ignores_reused_non_gemseek_pid_after_reboot() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("idx.db");
        let mut db = Db::open(&db_path, Some("gemini-embedding-2"), Some(128)).unwrap();

        // PID 1 exists on Linux (/sbin/init or systemd) but is not `gemseek daemon run`.
        db.set_daemon_states(&[("state", "stopped"), ("pid", "1")])
            .unwrap();
        assert!(read_active_pid(&db_path, Some(&db)).is_none());
        let st1 = daemon_status(&db_path, None, None).unwrap();
        assert!(!st1.running);
        assert_eq!(st1.pid, None);
        assert_eq!(st1.state, "stopped");

        // Even if state was left in `indexing` across an unclean reboot and PID was reused:
        db.set_daemon_states(&[("state", "indexing"), ("pid", "1")])
            .unwrap();
        assert!(read_active_pid(&db_path, Some(&db)).is_none());
        let st2 = daemon_status(&db_path, None, None).unwrap();
        assert!(!st2.running);
        assert!(st2.stale_pid);
        assert_eq!(st2.pid, None);
        assert_eq!(st2.state, "stopped_unexpectedly");
    }
}
