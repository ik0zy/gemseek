use std::collections::HashSet;
use std::fs;
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use clap::{CommandFactory, Parser};
use indicatif::{ProgressBar, ProgressStyle};

use gemseek::cli::{
    AuthAction, Cli, Commands, DaemonAction, FilterArgs, IndexArgs, RateLimitArgs, RemoveArgs,
    SearchArgs, StatusArgs,
};
use gemseek::config::{
    MAX_AUDIO_CHUNK_SECS, MAX_PDF_PAGES_PER_CHUNK, MAX_VIDEO_CHUNK_SECS, clear_stored_api_key,
    daemon_log_path, default_config_path, default_db_path, mask_key, resolve_api_key,
    save_stored_api_key,
};
use gemseek::daemon::{
    DaemonRunOverrides, DaemonRuntimeConfig, SpawnOutcome, compute_indexing_progress,
    daemon_status, install_systemd_service, run_daemon_loop, spawn_background, stop_daemon,
    tail_logs, uninstall_systemd_service,
};
use gemseek::db::{Db, status_report_or_empty};
use gemseek::desktop::format_eta_long;
use gemseek::error::{GemseekError, Result};
use gemseek::gemini::GeminiClient;
use gemseek::ignore::WalkOptions;
use gemseek::indexer::{IndexOptions, ProgressEvent, dry_run_index, run_index_with_control};
use gemseek::rate_limit::{
    RateLimitConfig, RateLimiter, format_duration_human, format_utc_timestamp, pacific_date_string,
    unix_now_secs,
};
use gemseek::search::{SearchOptions, run_search};
use gemseek::types::{
    DaemonStatusReport, DryRunReport, FileKind, IndexStats, KeySource, QuotaKind, SearchMode,
    StatusReport, WatchRootConfig,
};

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    if let Err(err) = dispatch(cli).await {
        eprintln!("error: {err}");
        process::exit(err.exit_code());
    }
}

async fn dispatch(cli: Cli) -> Result<()> {
    let db_path = cli.db.unwrap_or_else(default_db_path);
    let config_path = default_config_path();
    let req_model = cli.model.as_deref();
    let req_dim = cli.dim;

    match cli.command {
        Commands::Index(args) => {
            cmd_index(
                &db_path,
                &config_path,
                cli.api_key.as_deref(),
                req_model,
                req_dim,
                args,
            )
            .await
        }
        Commands::Search(args) => {
            cmd_search(
                &db_path,
                &config_path,
                cli.api_key.as_deref(),
                req_model,
                req_dim,
                args,
            )
            .await
        }
        Commands::Status(args) => cmd_status(
            &db_path,
            &config_path,
            cli.api_key.as_deref(),
            req_model,
            req_dim,
            args,
        ),
        Commands::Remove(args) => cmd_remove(&db_path, req_model, req_dim, args),
        Commands::Auth(auth) => cmd_auth(&config_path, cli.api_key.as_deref(), auth.action),
        Commands::Daemon(daemon) => {
            cmd_daemon(
                &db_path,
                &config_path,
                cli.api_key.as_deref(),
                req_model,
                req_dim,
                daemon.action,
            )
            .await
        }
        Commands::Completions(args) => {
            let mut cmd = Cli::command();
            let bin_name = cmd.get_name().to_string();
            clap_complete::generate(args.shell, &mut cmd, bin_name, &mut io::stdout());
            Ok(())
        }
        Commands::Tui(args) => gemseek::tui::run_tui(
            &db_path,
            &config_path,
            cli.api_key.as_deref(),
            req_model,
            req_dim,
            args.query,
            args.mode,
            args.tab,
        ),
    }
}

struct ValidatedFilter {
    allowed_kinds: HashSet<FileKind>,
    max_file_bytes: u64,
    max_media_bytes: u64,
    pdf_pages: usize,
    audio_secs: usize,
    video_secs: usize,
    video_audio: bool,
    visual_docs: bool,
}

fn validate_filter(filter: &FilterArgs) -> Result<ValidatedFilter> {
    if filter.max_size == 0 {
        return Err(GemseekError::InvalidConfig(
            "`--max-size` must be at least 1 MB".to_string(),
        ));
    }
    if !(1..=MAX_PDF_PAGES_PER_CHUNK).contains(&filter.pdf_pages) {
        return Err(GemseekError::InvalidConfig(format!(
            "`--pdf-pages` must be between 1 and {MAX_PDF_PAGES_PER_CHUNK}"
        )));
    }
    if !(10..=MAX_AUDIO_CHUNK_SECS).contains(&filter.audio_secs) {
        return Err(GemseekError::InvalidConfig(format!(
            "`--audio-secs` must be between 10 and {MAX_AUDIO_CHUNK_SECS}"
        )));
    }
    if !(10..=MAX_VIDEO_CHUNK_SECS).contains(&filter.video_secs) {
        return Err(GemseekError::InvalidConfig(format!(
            "`--video-secs` must be between 10 and {MAX_VIDEO_CHUNK_SECS}"
        )));
    }
    let mut allowed_kinds: HashSet<FileKind> = if filter.kinds.is_empty() {
        FileKind::ALL.into_iter().collect()
    } else {
        filter.kinds.iter().copied().collect()
    };
    if filter.no_docs {
        allowed_kinds.remove(&FileKind::Doc);
    }
    if filter.no_images {
        allowed_kinds.remove(&FileKind::Image);
    }
    if filter.no_pdf {
        allowed_kinds.remove(&FileKind::Pdf);
    }
    if filter.no_audio {
        allowed_kinds.remove(&FileKind::Audio);
    }
    if filter.no_video {
        allowed_kinds.remove(&FileKind::Video);
    }
    if allowed_kinds.is_empty() {
        return Err(GemseekError::InvalidConfig(
            "No file kinds enabled after applying filters".to_string(),
        ));
    }
    Ok(ValidatedFilter {
        allowed_kinds,
        max_file_bytes: filter.max_size.saturating_mul(1024 * 1024),
        max_media_bytes: filter.max_media_size.saturating_mul(1024 * 1024),
        pdf_pages: filter.pdf_pages,
        audio_secs: filter.audio_secs,
        video_secs: filter.video_secs,
        video_audio: !filter.no_video_audio,
        visual_docs: filter.visual_docs,
    })
}

fn resolve_rate_limit(r: &RateLimitArgs) -> RateLimitConfig {
    if r.unlimited {
        RateLimitConfig::unlimited()
    } else {
        RateLimitConfig {
            rpm: r.rpm,
            tpm: r.tpm,
            rpd: r.rpd,
        }
    }
}

fn register_watch_roots(
    db: &Db,
    paths: &[PathBuf],
    filter: &FilterArgs,
) -> Result<Vec<WatchRootConfig>> {
    let vf = validate_filter(filter)?;
    let mut kinds: Vec<FileKind> = FileKind::ALL
        .into_iter()
        .filter(|k| vf.allowed_kinds.contains(k))
        .collect();
    if kinds.is_empty() {
        kinds = FileKind::ALL.to_vec();
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    let mut out = Vec::with_capacity(paths.len());
    for p in paths {
        let canon = fs::canonicalize(p).map_err(|e| {
            GemseekError::InvalidConfig(format!("Cannot access `{}`: {e}", p.display()))
        })?;
        let cfg = WatchRootConfig {
            path: canon.to_string_lossy().to_string(),
            pdf_pages: vf.pdf_pages,
            kinds: kinds.clone(),
            max_file_bytes: vf.max_file_bytes,
            max_media_bytes: vf.max_media_bytes,
            audio_secs: vf.audio_secs,
            video_secs: vf.video_secs,
            video_audio: vf.video_audio,
            visual_docs: vf.visual_docs,
            no_ignore: filter.no_ignore,
            hidden: filter.hidden,
            include_secrets: filter.include_secrets,
            prune: !filter.no_prune,
            added_at: now,
        };
        db.upsert_watch_root(&cfg)?;
        out.push(cfg);
    }
    Ok(out)
}

async fn cmd_index(
    db_path: &Path,
    config_path: &Path,
    flag_api_key: Option<&str>,
    req_model: Option<&str>,
    req_dim: Option<usize>,
    args: IndexArgs,
) -> Result<()> {
    if args.concurrency == 0 {
        return Err(GemseekError::InvalidConfig(
            "`--concurrency` must be at least 1".to_string(),
        ));
    }
    if args.dry_run && args.background {
        return Err(GemseekError::InvalidConfig(
            "`--dry-run` cannot be combined with `--background`".to_string(),
        ));
    }

    let vf = validate_filter(&args.filter)?;
    let rate_limit = resolve_rate_limit(&args.rate);

    if args.background {
        if args.interval < 5 {
            return Err(GemseekError::InvalidConfig(
                "`--interval` must be at least 5 seconds".to_string(),
            ));
        }
        let (maybe_key, key_source) = resolve_api_key(flag_api_key, config_path);
        let api_key = maybe_key.ok_or(GemseekError::MissingApiKey)?;
        let db = Db::open(db_path, req_model, req_dim)?;
        let registered = register_watch_roots(&db, &args.paths, &args.filter)?;
        drop(db);

        let outcome = spawn_background(
            db_path,
            &api_key,
            req_model,
            req_dim,
            DaemonRuntimeConfig {
                rate_limit,
                interval_secs: args.interval,
                concurrency: args.concurrency,
            },
        )?;
        print_daemon_spawn(outcome, &registered, key_source, args.json)?;
        return Ok(());
    }

    let idx_opts = IndexOptions {
        walk: WalkOptions {
            allowed_kinds: vf.allowed_kinds,
            max_file_bytes: vf.max_file_bytes,
            max_media_bytes: vf.max_media_bytes,
            no_ignore: args.filter.no_ignore,
            hidden: args.filter.hidden,
            include_secrets: args.filter.include_secrets,
            active_db_path: Some(db_path.to_path_buf()),
        },
        pdf_pages_per_chunk: vf.pdf_pages,
        audio_chunk_secs: vf.audio_secs,
        video_chunk_secs: vf.video_secs,
        video_audio: vf.video_audio,
        visual_docs: vf.visual_docs,
        concurrency: args.concurrency,
        prune: !args.filter.no_prune,
        force: args.force,
        rate_limit,
        wait_for_daily_quota: args.wait_daily,
    };

    if args.dry_run {
        let db = if db_path.exists() {
            Db::open_existing(db_path, req_model, req_dim)?
        } else {
            Db::open_in_memory(req_model, req_dim)?
        };
        let report = dry_run_index(&db, &args.paths, &idx_opts)?;
        if args.json {
            println!("{}", serde_json::to_string_pretty(&report)?);
        } else {
            print_dry_run_human(&report);
        }
        return Ok(());
    }

    let (maybe_key, _) = resolve_api_key(flag_api_key, config_path);
    let api_key = maybe_key.ok_or(GemseekError::MissingApiKey)?;

    let mut db = Db::open(db_path, req_model, req_dim)?;
    let client = GeminiClient::new(api_key, db.model().to_string(), db.dimensions())?;
    let pt_date = pacific_date_string(unix_now_secs());
    let daily_calls = db.get_daily_calls(&pt_date)?;
    let limiter = Arc::new(RateLimiter::new(rate_limit, pt_date, daily_calls));

    let stop_flag = Arc::new(AtomicBool::new(false));
    {
        let sf = stop_flag.clone();
        tokio::spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            sf.store(true, Ordering::SeqCst);
        });
    }

    let show_progress = !args.json && io::stderr().is_terminal();
    let pb = if show_progress {
        let bar = ProgressBar::new_spinner();
        bar.set_style(
            ProgressStyle::with_template("{spinner:.cyan} [{elapsed_precise}] {pos}/{len} {msg}")
                .unwrap_or_else(|_| ProgressStyle::default_spinner()),
        );
        Some(bar)
    } else {
        None
    };

    let stats = run_index_with_control(
        &mut db,
        &client,
        &args.paths,
        &idx_opts,
        limiter,
        stop_flag,
        false,
        |ev| {
            if let Some(bar) = &pb {
                match ev {
                    ProgressEvent::Scanning => bar.set_message("scanning files..."),
                    ProgressEvent::Scanned { total_files } => {
                        bar.set_length(total_files as u64);
                        bar.set_message("indexing...");
                    }
                    ProgressEvent::FileStarted {
                        rel_path,
                        total_chunks,
                        cached_chunks,
                    } => {
                        if cached_chunks > 0 {
                            bar.set_message(format!(
                                "{rel_path} ({cached_chunks}/{total_chunks} cached)"
                            ));
                        } else if total_chunks > 1 {
                            bar.set_message(format!("{rel_path} (0/{total_chunks} chunks)"));
                        } else {
                            bar.set_message(rel_path);
                        }
                    }
                    ProgressEvent::ChunkProcessed {
                        rel_path,
                        completed,
                        total,
                        ..
                    } => {
                        if total > 1 {
                            bar.set_message(format!("{rel_path} [{completed}/{total}]"));
                        }
                    }
                    ProgressEvent::FileProcessed {
                        rel_path,
                        embedded_chunks,
                        reused_chunks,
                    } => {
                        bar.inc(1);
                        bar.set_message(format!(
                            "{rel_path} (+{embedded_chunks} embedded, {reused_chunks} reused)"
                        ));
                    }
                    ProgressEvent::RateLimited { pause } => {
                        bar.set_message(format!(
                            "paused ({}) — resuming in {}...",
                            pause.kind,
                            format_duration_human(pause.wait_secs)
                        ));
                    }
                    ProgressEvent::Resumed => {
                        bar.set_message("resumed indexing...");
                    }
                    ProgressEvent::Pruned { count } => {
                        bar.set_message(format!("pruned {count} removed file(s)"));
                    }
                }
            }
        },
    )
    .await?;

    if let Some(bar) = pb {
        bar.finish_and_clear();
    }

    if args.json {
        println!("{}", serde_json::to_string_pretty(&stats)?);
    } else {
        print_index_stats_human(&stats);
    }

    if stats.interrupted {
        return Err(GemseekError::Interrupted);
    }

    Ok(())
}

async fn cmd_search(
    db_path: &Path,
    config_path: &Path,
    flag_api_key: Option<&str>,
    req_model: Option<&str>,
    req_dim: Option<usize>,
    args: SearchArgs,
) -> Result<()> {
    let db = Db::open_existing(db_path, req_model, req_dim)?;

    let clean_query = args
        .query
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let has_media = args.image.is_some() || args.audio.is_some() || args.video.is_some();

    if clean_query.is_none() && !has_media {
        return Err(GemseekError::InvalidConfig(
            "Provide a search query or `--image` / `--audio` / `--video`.".to_string(),
        ));
    }
    if args.mode == SearchMode::Keyword && has_media {
        return Err(GemseekError::InvalidConfig(
            "`--image`, `--audio`, and `--video` cannot be used with `--mode keyword`.".to_string(),
        ));
    }

    let needs_api = args.mode != SearchMode::Keyword;
    let client = if needs_api {
        let (maybe_key, _) = resolve_api_key(flag_api_key, config_path);
        let api_key = maybe_key.ok_or(GemseekError::MissingApiKey)?;
        Some(GeminiClient::new(
            api_key,
            db.model().to_string(),
            db.dimensions(),
        )?)
    } else {
        None
    };

    let opts = SearchOptions {
        query: args.query,
        image_path: args.image,
        audio_path: args.audio,
        video_path: args.video,
        mode: args.mode,
        kinds: args.kinds,
        path_prefix: args.path,
        exts: args.exts,
        limit: args.limit.max(1),
        chunks: args.chunks,
        min_score: args.min_score,
    };

    let hits = run_search(&db, client.as_ref(), &opts).await?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&hits)?);
    } else if hits.is_empty() {
        if args.min_score.is_none() && args.mode != SearchMode::Keyword {
            println!(
                "No matching files found. (Pass --min-score 0 to include low-similarity matches.)"
            );
        } else {
            println!("No matching files found.");
        }
    } else {
        for (idx, hit) in hits.iter().enumerate() {
            let chunk_note = if hit.matching_chunks > 1 {
                format!(" ({} matching chunks)", hit.matching_chunks)
            } else {
                String::new()
            };
            let score_str = match (hit.vector_score, hit.keyword_rank) {
                (Some(v), Some(k)) => format!("score {:.4} | cos {:.3} | kw #{k}", hit.score, v),
                (Some(v), None) => format!("cos {:.3}", v),
                (None, Some(k)) => format!("kw #{k}"),
                (None, None) => format!("score {:.4}", hit.score),
            };
            println!(
                "{}. [{}] {} ({}) — {}{}",
                idx + 1,
                hit.kind,
                hit.rel_path,
                hit.locator,
                score_str,
                chunk_note
            );
            println!("   {}", hit.path);
            if !hit.snippet.is_empty() {
                println!("   {}", hit.snippet);
            }
        }
    }

    Ok(())
}

fn cmd_status(
    db_path: &Path,
    config_path: &Path,
    flag_api_key: Option<&str>,
    req_model: Option<&str>,
    req_dim: Option<usize>,
    args: StatusArgs,
) -> Result<()> {
    let (maybe_key, key_source) = resolve_api_key(flag_api_key, config_path);
    let masked = maybe_key.as_deref().map(mask_key);
    let report = status_report_or_empty(db_path, req_model, req_dim, key_source, masked)?;

    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_status_human(&report);
    }
    Ok(())
}

fn cmd_remove(
    db_path: &Path,
    req_model: Option<&str>,
    req_dim: Option<usize>,
    args: RemoveArgs,
) -> Result<()> {
    if !args.all && args.paths.is_empty() {
        return Err(GemseekError::InvalidConfig(
            "Specify one or more paths to remove, or pass `--all`.".to_string(),
        ));
    }

    let mut db = Db::open_existing(db_path, req_model, req_dim)?;
    let removed = db.remove_paths(&args.paths, args.all, args.vacuum)?;
    let report = gemseek::types::RemoveReport {
        removed_files: removed,
        vacuumed: args.vacuum,
    };

    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("Removed {removed} file(s) from index.");
    }
    Ok(())
}

fn cmd_auth(config_path: &Path, flag_api_key: Option<&str>, action: AuthAction) -> Result<()> {
    match action {
        AuthAction::Set => {
            let key = if let Some(k) = flag_api_key.map(str::trim).filter(|s| !s.is_empty()) {
                k.to_string()
            } else {
                let mut buf = String::new();
                if io::stdin().is_terminal() {
                    eprint!("Gemini API key: ");
                    io::stderr().flush()?;
                    io::stdin().read_line(&mut buf)?;
                } else {
                    io::stdin().read_to_string(&mut buf)?;
                }
                buf.trim().to_string()
            };

            save_stored_api_key(config_path, &key)?;
            println!(
                "Saved Gemini API key ({}) to {}",
                mask_key(&key),
                config_path.display()
            );
        }
        AuthAction::Status { json } => {
            let (maybe_key, source) = resolve_api_key(flag_api_key, config_path);
            let masked = maybe_key.as_deref().map(mask_key);
            if json {
                let obj = serde_json::json!({
                    "api_key_source": source,
                    "api_key_masked": masked,
                    "config_path": config_path.display().to_string(),
                });
                println!("{}", serde_json::to_string_pretty(&obj)?);
            } else {
                match masked {
                    Some(m) => println!("API key: {m} (source: {source})"),
                    None => println!("API key: not configured"),
                }
                println!("Config file: {}", config_path.display());
            }
        }
        AuthAction::Clear => {
            let cleared = clear_stored_api_key(config_path)?;
            if cleared {
                println!("Cleared stored API key from {}", config_path.display());
            } else {
                println!("No stored API key found in {}", config_path.display());
            }
        }
    }
    Ok(())
}

async fn cmd_daemon(
    db_path: &Path,
    config_path: &Path,
    flag_api_key: Option<&str>,
    req_model: Option<&str>,
    req_dim: Option<usize>,
    action: DaemonAction,
) -> Result<()> {
    match action {
        DaemonAction::Start(args) => {
            if args.concurrency == 0 {
                return Err(GemseekError::InvalidConfig(
                    "`--concurrency` must be at least 1".to_string(),
                ));
            }
            if args.interval < 5 {
                return Err(GemseekError::InvalidConfig(
                    "`--interval` must be at least 5 seconds".to_string(),
                ));
            }
            let (maybe_key, key_source) = resolve_api_key(flag_api_key, config_path);
            let api_key = maybe_key.ok_or(GemseekError::MissingApiKey)?;
            let db = Db::open(db_path, req_model, req_dim)?;

            let target_paths = if !args.paths.is_empty() {
                args.paths.clone()
            } else if db.list_watch_roots()?.is_empty() {
                vec![PathBuf::from(".")]
            } else {
                Vec::new()
            };

            let registered = if target_paths.is_empty() {
                db.list_watch_roots()?
            } else {
                register_watch_roots(&db, &target_paths, &args.filter)?
            };
            drop(db);

            let rate_limit = resolve_rate_limit(&args.rate);
            let outcome = spawn_background(
                db_path,
                &api_key,
                req_model,
                req_dim,
                DaemonRuntimeConfig {
                    rate_limit,
                    interval_secs: args.interval,
                    concurrency: args.concurrency,
                },
            )?;
            print_daemon_spawn(outcome, &registered, key_source, args.json)?;
        }
        DaemonAction::Add(args) => {
            let db = Db::open(db_path, req_model, req_dim)?;
            let registered = register_watch_roots(&db, &args.paths, &args.filter)?;
            let status = daemon_status(db_path, req_model, req_dim)?;
            if status.running {
                let _ = db.set_daemon_state("rescan_requested", "1");
            }
            if args.json {
                println!("{}", serde_json::to_string_pretty(&registered)?);
            } else {
                for r in &registered {
                    println!("Watching {} (pdf_pages={})", r.path, r.pdf_pages);
                }
                if status.running {
                    println!(
                        "Triggered rescan on running daemon (pid {}).",
                        status.pid.unwrap_or(0)
                    );
                } else {
                    println!("Start the background daemon with `gemseek daemon start`.");
                }
            }
        }
        DaemonAction::Remove(args) => {
            if !args.all && args.paths.is_empty() {
                return Err(GemseekError::InvalidConfig(
                    "Specify one or more paths to unwatch, or pass `--all`.".to_string(),
                ));
            }
            let mut db = Db::open_existing(db_path, req_model, req_dim)?;
            let removed = db.remove_watch_roots(&args.paths, args.all)?;
            if args.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({ "removed_roots": removed }))?
                );
            } else {
                println!("Removed {removed} watched path(s).");
            }
        }
        DaemonAction::Status(args) => {
            let report = daemon_status(db_path, req_model, req_dim)?;
            if args.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print_daemon_status_human(&report);
            }
        }
        DaemonAction::Logs(args) => {
            let log_path = daemon_log_path(db_path);
            tail_logs(&log_path, args.lines, args.follow).await?;
        }
        DaemonAction::Stop(args) => {
            let outcome = stop_daemon(db_path)?;
            if args.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "was_running": outcome.was_running,
                        "pid": outcome.pid,
                        "exited_cleanly": outcome.exited_cleanly,
                    }))?
                );
            } else if !outcome.was_running {
                println!("Daemon is not running.");
            } else if outcome.exited_cleanly {
                println!("Stopped daemon (pid {}).", outcome.pid.unwrap_or(0));
            } else {
                println!(
                    "Sent SIGTERM to daemon (pid {}), still shutting down.",
                    outcome.pid.unwrap_or(0)
                );
            }
        }
        DaemonAction::Run(args) => {
            let overrides = DaemonRunOverrides {
                rpm: if args.unlimited { Some(0) } else { args.rpm },
                tpm: if args.unlimited { Some(0) } else { args.tpm },
                rpd: if args.unlimited { Some(0) } else { args.rpd },
                interval_secs: args.interval,
                concurrency: args.concurrency,
            };
            run_daemon_loop(
                db_path,
                config_path,
                flag_api_key,
                req_model,
                req_dim,
                overrides,
            )
            .await?;
        }
        DaemonAction::InstallService => {
            let unit_path = install_systemd_service(db_path)?;
            println!(
                "Installed and started systemd user service: {}",
                unit_path.display()
            );
            let (_, source) = resolve_api_key(flag_api_key, config_path);
            if source != KeySource::ConfigFile {
                println!(
                    "Note: save your key with `gemseek auth set` so systemd user sessions can read it after reboot."
                );
            }
        }
        DaemonAction::UninstallService => match uninstall_systemd_service()? {
            Some(path) => println!("Removed systemd user service: {}", path.display()),
            None => println!("No systemd user service found."),
        },
    }
    Ok(())
}

fn print_daemon_spawn(
    outcome: SpawnOutcome,
    watch_roots: &[WatchRootConfig],
    key_source: KeySource,
    json: bool,
) -> Result<()> {
    let (status_str, pid, log_path) = match outcome {
        SpawnOutcome::Started { pid, log_path } => ("started", pid, log_path),
        SpawnOutcome::AlreadyRunning { pid, log_path } => ("already_running", pid, log_path),
    };

    if json {
        let obj = serde_json::json!({
            "status": status_str,
            "pid": pid,
            "log_path": log_path.display().to_string(),
            "watch_roots": watch_roots,
        });
        println!("{}", serde_json::to_string_pretty(&obj)?);
    } else {
        if status_str == "started" {
            println!("Started background indexing daemon (pid {pid}).");
        } else {
            println!("Background daemon already running (pid {pid}); triggered rescan.");
        }
        println!("  Log file:     {}", log_path.display());
        println!("  Watching ({}):", watch_roots.len());
        for w in watch_roots {
            println!("    - {} (pdf_pages={})", w.path, w.pdf_pages);
        }
        println!("  Check status: gemseek daemon status");
        println!("  Follow logs:  gemseek daemon logs -f");
        if key_source != KeySource::ConfigFile {
            println!(
                "  Tip: run `gemseek auth set` if you later install the systemd service for auto-start on reboot."
            );
        }
    }
    Ok(())
}

fn print_dry_run_human(r: &DryRunReport) {
    println!("Dry-run estimate ({}, {} dims):", r.model, r.dimensions);
    println!("  Scanned files:        {}", r.scanned);
    println!("  Skipped unchanged:    {}", r.skipped_unchanged);
    println!("  Skipped secrets:      {}", r.skipped_secret);
    println!("  Skipped unsupported:  {}", r.skipped_unsupported);
    println!("  Skipped too large:    {}", r.skipped_too_large);
    println!("  Skipped errors:       {}", r.skipped_error);
    println!();
    println!("  To index by kind:");
    for kind in FileKind::ALL {
        let files = r.files_by_kind.get(&kind).copied().unwrap_or(0);
        let chunks = r.chunks_by_kind.get(&kind).copied().unwrap_or(0);
        let tokens = r.tokens_by_kind.get(&kind).copied().unwrap_or(0);
        if files > 0 || chunks > 0 {
            println!("    {kind:<6} {files} file(s), {chunks} chunk(s), ~{tokens} new tokens");
        }
    }
    println!();
    println!("  Chunks to embed:      {}", r.chunks_to_embed);
    println!("  Chunks reused:        {}", r.chunks_reused);
    println!("  Estimated tokens:     {}", r.estimated_tokens_to_embed);
    println!(
        "  Approx. paid cost:    ${:.6} (Batch API ~${:.6})",
        r.estimated_cost_usd_paid, r.estimated_cost_usd_batch
    );
    if !r.errors.is_empty() {
        println!();
        println!("  Notes/warnings ({}):", r.errors.len());
        for issue in r.errors.iter().take(10) {
            println!("    - {}: {}", issue.path, issue.reason);
        }
    }
}

fn print_index_stats_human(s: &IndexStats) {
    let header = if s.interrupted {
        "Indexing interrupted (progress saved):"
    } else if s.paused_for_quota.is_some() {
        "Indexing paused for Gemini quota:"
    } else {
        "Indexing complete:"
    };
    println!("{header}");
    println!("  Scanned:              {}", s.scanned);
    println!("  Indexed/updated:      {}", s.indexed);
    println!("  Skipped unchanged:    {}", s.skipped_unchanged);
    println!("  Skipped secrets:      {}", s.skipped_secret);
    println!("  Skipped unsupported:  {}", s.skipped_unsupported);
    println!("  Skipped too large:    {}", s.skipped_too_large);
    println!("  Skipped errors:       {}", s.skipped_error);
    println!("  Pruned deleted files: {}", s.pruned);
    println!(
        "  Chunks:               {} total ({} embedded, {} reused)",
        s.chunks_total, s.chunks_embedded, s.chunks_reused
    );
    if s.pending_chunks_saved > 0 {
        println!("  Chunk cache saves:    {}", s.pending_chunks_saved);
    }
    println!("  API calls:            {}", s.api_calls);
    println!("  Tokens reported:      {}", s.tokens_used);
    if let Some(pause) = &s.paused_for_quota {
        println!();
        println!("  Quota pause ({}): {}", pause.kind, pause.reason);
        println!(
            "  Resume ETA:           {} (in ~{})",
            format_utc_timestamp(pause.resume_at_unix),
            format_duration_human(pause.wait_secs)
        );
        if pause.kind == QuotaKind::Rpd {
            println!(
                "  Tip: any completed chunks were cached so zero work is lost. Run `gemseek index --background` to auto-resume when daily quota resets."
            );
        }
    }
    if !s.errors.is_empty() {
        println!();
        println!("  Warnings/errors ({}):", s.errors.len());
        for issue in s.errors.iter().take(10) {
            println!("    - {}: {}", issue.path, issue.reason);
        }
    }
}

fn print_status_human(r: &StatusReport) {
    println!("Database:       {}", r.db_path);
    println!("DB size:        {} bytes", r.db_size_bytes);
    println!("Model:          {} ({} dims)", r.model, r.dimensions);
    println!("Tokens:         {}", r.total_tokens);
    println!("Pending cache:  {} chunk(s)", r.pending_cached_chunks);
    println!(
        "Daily calls:    {} ({} PT)",
        r.daily_calls_count, r.daily_calls_date
    );
    println!("Watched roots:  {}", r.watched_roots);
    match &r.api_key_masked {
        Some(m) => println!("API key:        {} ({})", m, r.api_key_source),
        None => println!("API key:        not configured"),
    }
    let tools_str = if r.detected_tools.is_empty() {
        "none".to_string()
    } else {
        r.detected_tools.join(", ")
    };
    println!("Tools:          {tools_str}");
    println!();
    println!("Indexed files by kind:");
    for kind in FileKind::ALL {
        let f = r.files_by_kind.get(&kind).copied().unwrap_or(0);
        let c = r.chunks_by_kind.get(&kind).copied().unwrap_or(0);
        println!("  {kind:<6} {f} file(s), {c} chunk(s)");
    }
    if !r.roots.is_empty() {
        println!();
        println!("Indexed roots ({}):", r.roots.len());
        for root in &r.roots {
            println!("  {} ({} files)", root.path, root.file_count);
        }
    }
}

fn print_daemon_status_human(r: &DaemonStatusReport) {
    let run_label = if r.running {
        format!("running (pid {})", r.pid.unwrap_or(0))
    } else if r.stale_pid {
        "stopped unexpectedly (stale pid)".to_string()
    } else {
        "stopped".to_string()
    };
    println!("Daemon:         {run_label}");
    println!("State:          {}", r.state);
    println!("Database:       {}", r.db_path);
    println!("Log file:       {}", r.log_path);
    if let Some(ts) = r.started_at {
        println!("Started:        {}", format_utc_timestamp(ts));
    }
    if let Some(ts) = r.last_scan_at {
        println!("Last scan:      {}", format_utc_timestamp(ts));
    }
    if let Some(file) = &r.current_file {
        match (r.current_chunk, r.current_file_chunks) {
            (Some(c), Some(t)) if t > 0 => println!("Current file:   {file} [{c}/{t}]"),
            _ => println!("Current file:   {file}"),
        }
    }
    if let Some(reason) = &r.pause_reason {
        println!("Pause reason:   {reason}");
    }
    if let Some(resume_at) = r.resume_at {
        let now = unix_now_secs();
        if resume_at > now {
            println!(
                "Resume at:      {} (in ~{})",
                format_utc_timestamp(resume_at),
                format_duration_human((resume_at - now) as u64)
            );
        }
    }
    println!(
        "Rate limits:    rpm={}, tpm={}, rpd={} (0=unlimited)",
        r.rpm_limit, r.tpm_limit, r.rpd_limit
    );
    println!(
        "Today's calls:  {} ({} PT)",
        r.daily_calls_count, r.daily_calls_date
    );
    println!("Pending cache:  {} chunk(s)", r.pending_cached_chunks);
    println!(
        "Session stats:  {} files, {} embedded, {} reused, {} API calls, {} tokens",
        r.session_files_indexed,
        r.session_chunks_embedded,
        r.session_chunks_reused,
        r.session_api_calls,
        r.session_tokens
    );
    if let Some(err) = &r.last_error {
        println!("Last issue:     {err}");
    }
    if !r.watch_roots.is_empty() {
        let prog = compute_indexing_progress(Path::new(&r.db_path), r);
        let filled = ((prog.percent / 100.0 * 24.0).round() as usize).min(24);
        let bar = format!("{}{}", "━".repeat(filled), "─".repeat(24 - filled));
        let eta_str = if prog.remaining_chunks == 0 {
            "Up to date".to_string()
        } else {
            format!(
                "~{} remaining (at {})",
                format_eta_long(prog.eta_secs),
                prog.limited_by
            )
        };
        println!();
        println!(
            "Folder progress: [{bar}] {:.1}% ({}/{} files, {} chunks left)",
            prog.percent, prog.indexed_files, prog.total_files, prog.remaining_chunks
        );
        println!("Est. completion: {eta_str}");
        println!();
        println!("Watched roots ({}):", r.watch_roots.len());
        for w in &r.watch_roots {
            if let Some(rp) = prog.roots.iter().find(|p| p.path == w.path) {
                let r_eta = if rp.remaining_chunks == 0 {
                    "up to date".to_string()
                } else {
                    format!("~{} left", format_eta_long(rp.eta_secs))
                };
                println!(
                    "  - {} — {:.1}% ({}/{} files, {r_eta})",
                    w.path, rp.percent, rp.indexed_files, rp.total_files
                );
            } else {
                println!(
                    "  - {} (pdf_pages={}, prune={}, hidden={})",
                    w.path, w.pdf_pages, w.prune, w.hidden
                );
            }
        }
    }
}
