use std::collections::HashSet;
use std::io::{self, IsTerminal, Read, Write};
use std::process;

use clap::Parser;
use indicatif::{ProgressBar, ProgressStyle};

use gemseek::cli::{AuthAction, Cli, Commands, IndexArgs, RemoveArgs, SearchArgs, StatusArgs};
use gemseek::config::{
    MAX_PDF_PAGES_PER_CHUNK, clear_stored_api_key, default_config_path, default_db_path, mask_key,
    resolve_api_key, save_stored_api_key,
};
use gemseek::db::{Db, status_report_or_empty};
use gemseek::error::{GemseekError, Result};
use gemseek::gemini::GeminiClient;
use gemseek::ignore::WalkOptions;
use gemseek::indexer::{IndexOptions, ProgressEvent, dry_run_index, run_index};
use gemseek::search::{SearchOptions, run_search};
use gemseek::types::{DryRunReport, FileKind, IndexStats, SearchMode, StatusReport};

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
            cmd_index(&db_path, &config_path, cli.api_key.as_deref(), req_model, req_dim, args)
                .await
        }
        Commands::Search(args) => {
            cmd_search(&db_path, &config_path, cli.api_key.as_deref(), req_model, req_dim, args)
                .await
        }
        Commands::Status(args) => {
            cmd_status(&db_path, &config_path, cli.api_key.as_deref(), req_model, req_dim, args)
        }
        Commands::Remove(args) => cmd_remove(&db_path, req_model, req_dim, args),
        Commands::Auth(auth) => cmd_auth(&config_path, cli.api_key.as_deref(), auth.action),
    }
}

async fn cmd_index(
    db_path: &std::path::Path,
    config_path: &std::path::Path,
    flag_api_key: Option<&str>,
    req_model: Option<&str>,
    req_dim: Option<usize>,
    args: IndexArgs,
) -> Result<()> {
    if args.max_size == 0 {
        return Err(GemseekError::InvalidConfig(
            "`--max-size` must be at least 1 MB".to_string(),
        ));
    }
    if !(1..=MAX_PDF_PAGES_PER_CHUNK).contains(&args.pdf_pages) {
        return Err(GemseekError::InvalidConfig(format!(
            "`--pdf-pages` must be between 1 and {MAX_PDF_PAGES_PER_CHUNK}"
        )));
    }
    if args.concurrency == 0 {
        return Err(GemseekError::InvalidConfig(
            "`--concurrency` must be at least 1".to_string(),
        ));
    }

    let mut allowed_kinds: HashSet<FileKind> = if args.kinds.is_empty() {
        FileKind::ALL.into_iter().collect()
    } else {
        args.kinds.iter().copied().collect()
    };
    if args.no_images {
        allowed_kinds.remove(&FileKind::Image);
    }
    if args.no_pdf {
        allowed_kinds.remove(&FileKind::Pdf);
    }
    if allowed_kinds.is_empty() {
        return Err(GemseekError::InvalidConfig(
            "No file kinds enabled after applying filters".to_string(),
        ));
    }

    let max_file_bytes = args.max_size.saturating_mul(1024 * 1024);
    let idx_opts = IndexOptions {
        walk: WalkOptions {
            allowed_kinds,
            max_file_bytes,
            no_ignore: args.no_ignore,
            hidden: args.hidden,
            include_secrets: args.include_secrets,
            active_db_path: Some(db_path.to_path_buf()),
        },
        pdf_pages_per_chunk: args.pdf_pages,
        concurrency: args.concurrency,
        prune: !args.no_prune,
        force: args.force,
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

    let stats = run_index(&mut db, &client, &args.paths, &idx_opts, |ev| {
        if let Some(bar) = &pb {
            match ev {
                ProgressEvent::Scanning => bar.set_message("scanning files..."),
                ProgressEvent::Scanned { total_files } => {
                    bar.set_length(total_files as u64);
                    bar.set_message("indexing...");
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
                ProgressEvent::Pruned { count } => {
                    bar.set_message(format!("pruned {count} removed file(s)"));
                }
            }
        }
    })
    .await?;

    if let Some(bar) = pb {
        bar.finish_and_clear();
    }

    if args.json {
        println!("{}", serde_json::to_string_pretty(&stats)?);
    } else {
        print_index_stats_human(&stats);
    }

    Ok(())
}

async fn cmd_search(
    db_path: &std::path::Path,
    config_path: &std::path::Path,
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

    if clean_query.is_none() && args.image.is_none() {
        return Err(GemseekError::InvalidConfig(
            "Provide a search query or `--image <PATH>`.".to_string(),
        ));
    }
    if args.mode == SearchMode::Keyword && args.image.is_some() {
        return Err(GemseekError::InvalidConfig(
            "`--image` cannot be used with `--mode keyword`.".to_string(),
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
        println!("No matching files found.");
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
    db_path: &std::path::Path,
    config_path: &std::path::Path,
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
    db_path: &std::path::Path,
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

fn cmd_auth(
    config_path: &std::path::Path,
    flag_api_key: Option<&str>,
    action: AuthAction,
) -> Result<()> {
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
    println!("Indexing complete:");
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
    println!("  API calls:            {}", s.api_calls);
    println!("  Tokens reported:      {}", s.tokens_used);
    if !s.errors.is_empty() {
        println!();
        println!("  Warnings/errors ({}):", s.errors.len());
        for issue in s.errors.iter().take(10) {
            println!("    - {}: {}", issue.path, issue.reason);
        }
    }
}

fn print_status_human(r: &StatusReport) {
    println!("Database:   {}", r.db_path);
    println!("DB size:    {} bytes", r.db_size_bytes);
    println!("Model:      {} ({} dims)", r.model, r.dimensions);
    println!("Tokens:     {}", r.total_tokens);
    match &r.api_key_masked {
        Some(m) => println!("API key:    {} ({})", m, r.api_key_source),
        None => println!("API key:    not configured"),
    }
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
