use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use futures::stream::{FuturesUnordered, StreamExt};

use crate::chunker::{
    ChunkOutcome, ChunkerConfig, DryRunEstimate, SkipReason, chunk_file_path, dry_run_estimate_path,
};
use crate::config::estimate_chunk_cost_usd;
use crate::db::Db;
use crate::error::{GemseekError, Result};
use crate::gemini::{EmbedResult, GeminiClient};
use crate::ignore::{DiscoveredFile, WalkOptions, hash_file_streaming, walk_root};
use crate::rate_limit::{
    AcquireResult, RateLimitConfig, RateLimiter, pacific_date_string, sleep_until_unix,
    unix_now_secs,
};
use crate::types::{ChunkDraft, DryRunReport, FileIssue, IndexStats, QuotaKind, QuotaPauseInfo};

const MAX_FOREGROUND_429_RETRIES: usize = 30;

/// Options controlling live indexing and dry-run estimation.
#[derive(Debug, Clone)]
pub struct IndexOptions {
    pub walk: WalkOptions,
    pub pdf_pages_per_chunk: usize,
    pub audio_chunk_secs: usize,
    pub video_chunk_secs: usize,
    pub video_audio: bool,
    pub visual_docs: bool,
    pub concurrency: usize,
    pub prune: bool,
    pub force: bool,
    pub rate_limit: RateLimitConfig,
    pub wait_for_daily_quota: bool,
}

fn build_chunker_config(db: &Db, opts: &IndexOptions) -> ChunkerConfig {
    ChunkerConfig {
        model: db.model().to_string(),
        dimensions: db.dimensions(),
        pdf_pages_per_chunk: opts.pdf_pages_per_chunk,
        audio_chunk_secs: opts.audio_chunk_secs,
        video_chunk_secs: opts.video_chunk_secs,
        video_audio: opts.video_audio,
        visual_docs: opts.visual_docs,
    }
}

/// Progress notifications emitted during indexing so CLI or daemon layers can render progress.
#[derive(Debug, Clone)]
pub enum ProgressEvent {
    Scanning,
    Scanned {
        total_files: usize,
    },
    FileStarted {
        rel_path: String,
        total_chunks: usize,
        cached_chunks: usize,
    },
    ChunkProcessed {
        rel_path: String,
        completed: usize,
        total: usize,
        cached: bool,
    },
    FileProcessed {
        rel_path: String,
        embedded_chunks: usize,
        reused_chunks: usize,
    },
    RateLimited {
        pause: QuotaPauseInfo,
    },
    Resumed,
    Pruned {
        count: usize,
    },
}

struct RootWalkSummary {
    root_path: String,
    root_is_dir: bool,
    files: Vec<DiscoveredFile>,
}

struct PendingChunk {
    chunk_idx: usize,
    retries_429: usize,
}

struct InFlightChunkResult {
    chunk_idx: usize,
    retries_429: usize,
    permit_id: u64,
    outcome: Result<EmbedResult>,
}

/// Estimates chunk counts, token counts, and approximate API cost without making network calls.
pub fn dry_run_index(db: &Db, paths: &[PathBuf], opts: &IndexOptions) -> Result<DryRunReport> {
    let mut report = DryRunReport {
        model: db.model().to_string(),
        dimensions: db.dimensions(),
        ..Default::default()
    };

    let mut roots = Vec::new();
    for path in paths {
        let walked = walk_root(path, &opts.walk)?;
        report.scanned += walked.scanned;
        report.skipped_secret += walked.skipped_secret;
        report
            .skipped_secret_paths
            .extend(walked.skipped_secret_paths);
        report.skipped_unsupported += walked.skipped_unsupported;
        report.skipped_too_large += walked.skipped_too_large;
        report.skipped_error += walked.skipped_error;
        for (p, msg) in walked.error_messages {
            report.errors.push(FileIssue {
                path: p,
                reason: msg,
            });
        }
        roots.push(walked.files);
    }

    let chunker_cfg = build_chunker_config(db, opts);
    let mut seen_hashes = HashSet::new();

    for files in roots {
        for file in files {
            let abs_str = file.abs_path.to_string_lossy().to_string();
            let existing = db.get_file_record(&abs_str)?;

            if !opts.force
                && let Some(rec) = &existing
                && rec.size_bytes == file.size_bytes
                && rec.mtime_ns == file.mtime_ns
            {
                report.skipped_unchanged += 1;
                continue;
            }

            let content_hash = match hash_file_streaming(&file.abs_path) {
                Ok(h) => h,
                Err(e) => {
                    report.skipped_error += 1;
                    report.errors.push(FileIssue {
                        path: abs_str,
                        reason: e.to_string(),
                    });
                    continue;
                }
            };

            if !opts.force
                && let Some(rec) = &existing
                && rec.content_hash == content_hash
            {
                report.skipped_unchanged += 1;
                continue;
            }

            match dry_run_estimate_path(&file.abs_path, file.kind, &file.ext, &chunker_cfg) {
                DryRunEstimate::Skipped(reason) => {
                    record_skip_reason(
                        &abs_str,
                        reason,
                        &mut report.skipped_unsupported,
                        &mut report.skipped_too_large,
                        &mut report.skipped_error,
                        &mut report.errors,
                    );
                }
                DryRunEstimate::Exact { chunks, warnings } => {
                    for w in warnings {
                        report.errors.push(FileIssue {
                            path: abs_str.clone(),
                            reason: w,
                        });
                    }

                    *report.files_by_kind.entry(file.kind).or_insert(0) += 1;
                    *report.chunks_by_kind.entry(file.kind).or_insert(0) += chunks.len();

                    for chunk in chunks {
                        let cached = seen_hashes.contains(&chunk.chunk_hash)
                            || db.has_chunk_hash(&chunk.chunk_hash)?;
                        if cached {
                            report.chunks_reused += 1;
                        } else {
                            seen_hashes.insert(chunk.chunk_hash.clone());
                            report.chunks_to_embed += 1;
                            let total_tokens = chunk.token_estimate.total();
                            report.estimated_tokens_to_embed += total_tokens;
                            *report.tokens_by_kind.entry(file.kind).or_insert(0) += total_tokens;
                            report.estimated_cost_usd_paid +=
                                estimate_chunk_cost_usd(db.model(), &chunk.token_estimate);
                        }
                    }
                }
                DryRunEstimate::Estimated {
                    chunk_count,
                    tokens,
                    warnings,
                } => {
                    for w in warnings {
                        report.errors.push(FileIssue {
                            path: abs_str.clone(),
                            reason: w,
                        });
                    }

                    *report.files_by_kind.entry(file.kind).or_insert(0) += 1;
                    *report.chunks_by_kind.entry(file.kind).or_insert(0) += chunk_count;
                    report.chunks_to_embed += chunk_count;
                    let total_tokens = tokens.total();
                    report.estimated_tokens_to_embed += total_tokens;
                    *report.tokens_by_kind.entry(file.kind).or_insert(0) += total_tokens;
                    report.estimated_cost_usd_paid += estimate_chunk_cost_usd(db.model(), &tokens);
                }
            }
        }
    }

    report.estimated_cost_usd_batch = report.estimated_cost_usd_paid * 0.5;
    Ok(report)
}

/// Runs incremental, resumable indexing across `paths` using a local sliding-window rate limiter.
pub async fn run_index<F>(
    db: &mut Db,
    client: &GeminiClient,
    paths: &[PathBuf],
    opts: &IndexOptions,
    on_progress: F,
) -> Result<IndexStats>
where
    F: FnMut(ProgressEvent),
{
    let pt_date = pacific_date_string(unix_now_secs());
    let daily_count = db.get_daily_calls(&pt_date)?;
    let limiter = Arc::new(RateLimiter::new(opts.rate_limit, pt_date, daily_count));
    let stop_flag = Arc::new(AtomicBool::new(false));
    run_index_with_control(
        db,
        client,
        paths,
        opts,
        limiter,
        stop_flag,
        false,
        on_progress,
    )
    .await
}

/// Runs incremental, resumable indexing with a shared `RateLimiter` and external stop control.
#[allow(clippy::too_many_arguments)]
pub async fn run_index_with_control<F>(
    db: &mut Db,
    client: &GeminiClient,
    paths: &[PathBuf],
    opts: &IndexOptions,
    limiter: Arc<RateLimiter>,
    stop_flag: Arc<AtomicBool>,
    check_db_stop: bool,
    mut on_progress: F,
) -> Result<IndexStats>
where
    F: FnMut(ProgressEvent),
{
    let mut stats = IndexStats::default();
    on_progress(ProgressEvent::Scanning);

    let mut root_summaries = Vec::new();
    let mut total_files = 0usize;

    for path in paths {
        if check_stop(&stop_flag, check_db_stop, db) {
            stats.interrupted = true;
            return Ok(stats);
        }
        let walked = walk_root(path, &opts.walk)?;
        stats.scanned += walked.scanned;
        stats.skipped_secret += walked.skipped_secret;
        stats.skipped_unsupported += walked.skipped_unsupported;
        stats.skipped_too_large += walked.skipped_too_large;
        stats.skipped_error += walked.skipped_error;
        for (p, msg) in walked.error_messages {
            stats.errors.push(FileIssue {
                path: p,
                reason: msg,
            });
        }
        total_files += walked.files.len();
        root_summaries.push(RootWalkSummary {
            root_path: walked.root_path,
            root_is_dir: walked.root_is_dir,
            files: walked.files,
        });
    }

    on_progress(ProgressEvent::Scanned { total_files });

    let chunker_cfg = build_chunker_config(db, opts);
    let mut seen_by_root: HashMap<String, HashSet<String>> = HashMap::new();
    let mut session_vectors: HashMap<String, Vec<f32>> = HashMap::new();

    for summary in &root_summaries {
        let seen_paths = seen_by_root.entry(summary.root_path.clone()).or_default();

        for file in &summary.files {
            if check_stop(&stop_flag, check_db_stop, db) {
                stats.interrupted = true;
                return Ok(stats);
            }

            let abs_str = file.abs_path.to_string_lossy().to_string();
            let existing = db.get_file_record(&abs_str)?;

            if !opts.force
                && let Some(rec) = &existing
                && rec.size_bytes == file.size_bytes
                && rec.mtime_ns == file.mtime_ns
            {
                let rel_changed = rec.rel_path != file.rel_path;
                if rel_changed || rec.root_path != file.root_path {
                    db.touch_file_metadata(
                        rec.id,
                        &file.rel_path,
                        &file.root_path,
                        file.mtime_ns,
                        rel_changed,
                    )?;
                }
                seen_paths.insert(abs_str);
                stats.skipped_unchanged += 1;
                continue;
            }

            let content_hash = match hash_file_streaming(&file.abs_path) {
                Ok(h) => h,
                Err(e) => {
                    stats.skipped_error += 1;
                    stats.errors.push(FileIssue {
                        path: abs_str.clone(),
                        reason: e.to_string(),
                    });
                    if existing.is_some() {
                        seen_paths.insert(abs_str);
                    }
                    continue;
                }
            };

            if !opts.force
                && let Some(rec) = &existing
                && rec.content_hash == content_hash
            {
                let rel_changed = rec.rel_path != file.rel_path;
                db.touch_file_metadata(
                    rec.id,
                    &file.rel_path,
                    &file.root_path,
                    file.mtime_ns,
                    rel_changed,
                )?;
                seen_paths.insert(abs_str);
                stats.skipped_unchanged += 1;
                continue;
            }

            let (chunks, warnings) =
                match chunk_file_path(&file.abs_path, file.kind, &file.ext, &chunker_cfg) {
                    ChunkOutcome::Skipped(reason) => {
                        let is_err = matches!(
                            reason,
                            SkipReason::EncryptedPdf
                                | SkipReason::ParseError(_)
                                | SkipReason::TooLarge(_)
                        );
                        record_skip_reason(
                            &abs_str,
                            reason,
                            &mut stats.skipped_unsupported,
                            &mut stats.skipped_too_large,
                            &mut stats.skipped_error,
                            &mut stats.errors,
                        );
                        if is_err && existing.is_some() {
                            seen_paths.insert(abs_str);
                        }
                        continue;
                    }
                    ChunkOutcome::Chunks { chunks, warnings } => (chunks, warnings),
                };

            for w in warnings {
                stats.errors.push(FileIssue {
                    path: abs_str.clone(),
                    reason: w,
                });
            }

            let total_chunks_in_file = chunks.len();
            let mut missing_hashes = HashSet::new();
            let mut queue = VecDeque::new();
            let mut reused_chunks = 0usize;

            for (idx, chunk) in chunks.iter().enumerate() {
                if session_vectors.contains_key(&chunk.chunk_hash) {
                    reused_chunks += 1;
                    continue;
                }
                if let Some(vec) = db.find_embedding_by_hash(&chunk.chunk_hash)? {
                    session_vectors.insert(chunk.chunk_hash.clone(), vec);
                    reused_chunks += 1;
                    continue;
                }
                if missing_hashes.insert(chunk.chunk_hash.clone()) {
                    queue.push_back(PendingChunk {
                        chunk_idx: idx,
                        retries_429: 0,
                    });
                } else {
                    reused_chunks += 1;
                }
            }

            on_progress(ProgressEvent::FileStarted {
                rel_path: file.rel_path.clone(),
                total_chunks: total_chunks_in_file,
                cached_chunks: reused_chunks,
            });

            let concurrency = opts.concurrency.max(1);
            let mut completed_in_file = reused_chunks;
            let mut file_failed = false;
            let mut file_embedded_unique = 0usize;
            let mut in_flight = FuturesUnordered::new();

            while !queue.is_empty() || !in_flight.is_empty() {
                while in_flight.len() < concurrency && !queue.is_empty() {
                    if check_stop(&stop_flag, check_db_stop, db) {
                        drain_in_flight(
                            &mut in_flight,
                            &chunks,
                            db,
                            &limiter,
                            &mut session_vectors,
                            &mut stats,
                        )
                        .await?;
                        stats.interrupted = true;
                        return Ok(stats);
                    }

                    let est_tokens = chunks[queue[0].chunk_idx].estimated_tokens;
                    match limiter.acquire(est_tokens).await {
                        AcquireResult::Granted(permit_id) => {
                            let pending = queue.pop_front().expect("non-empty queue");
                            let chunk = &chunks[pending.chunk_idx];
                            let kind = file.kind;
                            let rel = file.rel_path.as_str();
                            let idx = pending.chunk_idx;
                            let retries = pending.retries_429;
                            in_flight.push(async move {
                                let outcome =
                                    client.embed_document(kind, rel, &chunk.payload).await;
                                InFlightChunkResult {
                                    chunk_idx: idx,
                                    retries_429: retries,
                                    permit_id,
                                    outcome,
                                }
                            });
                        }
                        AcquireResult::Wait(pause) => {
                            // Let one completed in-flight request flush immediately before sleeping.
                            if let Some(res) = in_flight.next().await {
                                match handle_completed_chunk(
                                    res,
                                    &chunks,
                                    &file.rel_path,
                                    total_chunks_in_file,
                                    &mut completed_in_file,
                                    &mut file_embedded_unique,
                                    &mut queue,
                                    db,
                                    &limiter,
                                    &mut session_vectors,
                                    &mut stats,
                                    opts.wait_for_daily_quota,
                                    &mut on_progress,
                                )
                                .await?
                                {
                                    ChunkStepOutcome::Continue => {}
                                    ChunkStepOutcome::DailyQuotaStop(rpd_pause) => {
                                        drain_in_flight(
                                            &mut in_flight,
                                            &chunks,
                                            db,
                                            &limiter,
                                            &mut session_vectors,
                                            &mut stats,
                                        )
                                        .await?;
                                        stats.paused_for_quota = Some(rpd_pause);
                                        return Ok(stats);
                                    }
                                    ChunkStepOutcome::FileFailed(reason) => {
                                        stats.errors.push(FileIssue {
                                            path: abs_str.clone(),
                                            reason,
                                        });
                                        file_failed = true;
                                        break;
                                    }
                                }
                                continue;
                            }

                            if pause.kind == QuotaKind::Rpd && !opts.wait_for_daily_quota {
                                stats.paused_for_quota = Some(pause);
                                return Ok(stats);
                            }

                            on_progress(ProgressEvent::RateLimited {
                                pause: pause.clone(),
                            });
                            let interrupted = sleep_until_unix(pause.resume_at_unix, || {
                                check_stop(&stop_flag, check_db_stop, db)
                            })
                            .await;
                            if interrupted {
                                stats.interrupted = true;
                                return Ok(stats);
                            }
                            on_progress(ProgressEvent::Resumed);
                        }
                    }
                }

                if file_failed {
                    break;
                }

                if let Some(res) = in_flight.next().await {
                    match handle_completed_chunk(
                        res,
                        &chunks,
                        &file.rel_path,
                        total_chunks_in_file,
                        &mut completed_in_file,
                        &mut file_embedded_unique,
                        &mut queue,
                        db,
                        &limiter,
                        &mut session_vectors,
                        &mut stats,
                        opts.wait_for_daily_quota,
                        &mut on_progress,
                    )
                    .await?
                    {
                        ChunkStepOutcome::Continue => {}
                        ChunkStepOutcome::DailyQuotaStop(rpd_pause) => {
                            drain_in_flight(
                                &mut in_flight,
                                &chunks,
                                db,
                                &limiter,
                                &mut session_vectors,
                                &mut stats,
                            )
                            .await?;
                            stats.paused_for_quota = Some(rpd_pause);
                            return Ok(stats);
                        }
                        ChunkStepOutcome::FileFailed(reason) => {
                            stats.errors.push(FileIssue {
                                path: abs_str.clone(),
                                reason,
                            });
                            file_failed = true;
                            break;
                        }
                    }
                }
            }

            if file_failed {
                drain_in_flight(
                    &mut in_flight,
                    &chunks,
                    db,
                    &limiter,
                    &mut session_vectors,
                    &mut stats,
                )
                .await?;
                drop(in_flight);
                stats.skipped_error += 1;
                if existing.is_some() {
                    seen_paths.insert(abs_str);
                }
                continue;
            }
            drop(in_flight);

            let mut pairs = Vec::with_capacity(chunks.len());
            for chunk in chunks {
                let vec = session_vectors
                    .get(&chunk.chunk_hash)
                    .cloned()
                    .ok_or_else(|| {
                        GemseekError::Runtime(format!(
                            "missing embedding vector for chunk `{}`",
                            chunk.chunk_hash
                        ))
                    })?;
                pairs.push((chunk, vec));
            }

            db.upsert_file_chunks(file, &content_hash, &pairs)?;
            seen_paths.insert(abs_str);

            stats.indexed += 1;
            stats.chunks_total += total_chunks_in_file;
            stats.chunks_embedded += file_embedded_unique;
            stats.chunks_reused += reused_chunks;

            on_progress(ProgressEvent::FileProcessed {
                rel_path: file.rel_path.clone(),
                embedded_chunks: file_embedded_unique,
                reused_chunks,
            });
        }
    }

    // Prune only after all roots complete uninterrupted so moved/renamed files reuse existing vectors first.
    for summary in &root_summaries {
        db.record_root(&summary.root_path)?;
        if opts.prune && summary.root_is_dir {
            let empty_set = HashSet::new();
            let seen = seen_by_root.get(&summary.root_path).unwrap_or(&empty_set);
            let pruned = db.prune_root(&summary.root_path, seen)?;
            if pruned > 0 {
                stats.pruned += pruned;
                on_progress(ProgressEvent::Pruned { count: pruned });
            }
        }
    }

    Ok(stats)
}

enum ChunkStepOutcome {
    Continue,
    DailyQuotaStop(QuotaPauseInfo),
    FileFailed(String),
}

#[allow(clippy::too_many_arguments)]
async fn handle_completed_chunk<F>(
    res: InFlightChunkResult,
    chunks: &[ChunkDraft],
    rel_path: &str,
    total_chunks_in_file: usize,
    completed_in_file: &mut usize,
    file_embedded_unique: &mut usize,
    queue: &mut VecDeque<PendingChunk>,
    db: &mut Db,
    limiter: &Arc<RateLimiter>,
    session_vectors: &mut HashMap<String, Vec<f32>>,
    stats: &mut IndexStats,
    wait_for_daily_quota: bool,
    on_progress: &mut F,
) -> Result<ChunkStepOutcome>
where
    F: FnMut(ProgressEvent),
{
    match res.outcome {
        Ok(embedded) => {
            limiter
                .record_success(res.permit_id, embedded.prompt_tokens)
                .await;
            let hash = &chunks[res.chunk_idx].chunk_hash;
            db.save_pending_embedding(hash, &embedded.values, embedded.prompt_tokens)?;
            db.add_tokens(embedded.prompt_tokens)?;
            let pt_date = pacific_date_string(unix_now_secs());
            db.increment_daily_calls(&pt_date, 1)?;
            session_vectors.insert(hash.clone(), embedded.values);

            stats.api_calls += 1;
            stats.tokens_used += embedded.prompt_tokens;
            stats.pending_chunks_saved += 1;
            *file_embedded_unique += 1;
            *completed_in_file = (*completed_in_file + 1).min(total_chunks_in_file);

            on_progress(ProgressEvent::ChunkProcessed {
                rel_path: rel_path.to_string(),
                completed: *completed_in_file,
                total: total_chunks_in_file,
                cached: false,
            });
            Ok(ChunkStepOutcome::Continue)
        }
        Err(GemseekError::RateLimited {
            kind,
            retry_after_secs,
            resume_at_unix,
            message,
        }) => {
            let pause = QuotaPauseInfo {
                kind,
                resume_at_unix,
                wait_secs: retry_after_secs,
                reason: message,
            };
            limiter.record_429(res.permit_id, pause.clone()).await;

            if kind == QuotaKind::Rpd && !wait_for_daily_quota {
                return Ok(ChunkStepOutcome::DailyQuotaStop(pause));
            }
            if !wait_for_daily_quota && res.retries_429 >= MAX_FOREGROUND_429_RETRIES {
                return Ok(ChunkStepOutcome::FileFailed(format!(
                    "exceeded {MAX_FOREGROUND_429_RETRIES} rate-limit retries: {}",
                    pause.reason
                )));
            }

            queue.push_front(PendingChunk {
                chunk_idx: res.chunk_idx,
                retries_429: res.retries_429 + 1,
            });
            Ok(ChunkStepOutcome::Continue)
        }
        Err(err) => {
            limiter.record_failure(res.permit_id).await;
            Ok(ChunkStepOutcome::FileFailed(err.to_string()))
        }
    }
}

async fn drain_in_flight<'a, Fut>(
    in_flight: &mut FuturesUnordered<Fut>,
    chunks: &[ChunkDraft],
    db: &mut Db,
    limiter: &Arc<RateLimiter>,
    session_vectors: &mut HashMap<String, Vec<f32>>,
    stats: &mut IndexStats,
) -> Result<()>
where
    Fut: std::future::Future<Output = InFlightChunkResult> + 'a,
{
    while let Some(res) = in_flight.next().await {
        match res.outcome {
            Ok(embedded) => {
                limiter
                    .record_success(res.permit_id, embedded.prompt_tokens)
                    .await;
                let hash = &chunks[res.chunk_idx].chunk_hash;
                db.save_pending_embedding(hash, &embedded.values, embedded.prompt_tokens)?;
                db.add_tokens(embedded.prompt_tokens)?;
                let pt_date = pacific_date_string(unix_now_secs());
                db.increment_daily_calls(&pt_date, 1)?;
                session_vectors.insert(hash.clone(), embedded.values);
                stats.api_calls += 1;
                stats.tokens_used += embedded.prompt_tokens;
                stats.pending_chunks_saved += 1;
            }
            Err(GemseekError::RateLimited {
                kind,
                retry_after_secs,
                resume_at_unix,
                message,
            }) => {
                let pause = QuotaPauseInfo {
                    kind,
                    resume_at_unix,
                    wait_secs: retry_after_secs,
                    reason: message,
                };
                limiter.record_429(res.permit_id, pause).await;
            }
            Err(_) => {
                limiter.record_failure(res.permit_id).await;
            }
        }
    }
    Ok(())
}

fn check_stop(stop_flag: &AtomicBool, check_db_stop: bool, db: &Db) -> bool {
    if stop_flag.load(Ordering::Relaxed) {
        return true;
    }
    if check_db_stop
        && db
            .get_daemon_state("stop_requested")
            .ok()
            .flatten()
            .as_deref()
            == Some("1")
    {
        return true;
    }
    false
}

fn record_skip_reason(
    path: &str,
    reason: SkipReason,
    skipped_unsupported: &mut usize,
    skipped_too_large: &mut usize,
    skipped_error: &mut usize,
    errors: &mut Vec<FileIssue>,
) {
    match reason {
        SkipReason::Empty | SkipReason::BinaryOrNonUtf8 => {
            *skipped_unsupported += 1;
        }
        SkipReason::UnsupportedModel(msg) | SkipReason::MissingTool(msg) => {
            *skipped_unsupported += 1;
            errors.push(FileIssue {
                path: path.to_string(),
                reason: msg,
            });
        }
        SkipReason::TooLarge(msg) => {
            *skipped_too_large += 1;
            errors.push(FileIssue {
                path: path.to_string(),
                reason: msg,
            });
        }
        SkipReason::EncryptedPdf | SkipReason::ParseError(_) => {
            *skipped_error += 1;
            errors.push(FileIssue {
                path: path.to_string(),
                reason: reason.to_string(),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{
        DEFAULT_AUDIO_CHUNK_SECS, DEFAULT_MAX_MEDIA_BYTES, DEFAULT_VIDEO_CHUNK_SECS,
    };
    use crate::types::FileKind;
    use std::fs;
    use std::sync::atomic::AtomicUsize;
    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_mock_embed_server(
        responses: Vec<(u16, String)>,
    ) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = calls.clone();
        let responses = Arc::new(responses);

        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let idx = calls_ref.fetch_add(1, Ordering::SeqCst);
                let resp_pool = responses.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let mut header_end = None;
                    let mut content_len = 0usize;
                    loop {
                        let n = sock.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if header_end.is_none()
                            && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            header_end = Some(pos + 4);
                            let hdr = String::from_utf8_lossy(&buf[..pos]);
                            for line in hdr.lines() {
                                if let Some((k, v)) = line.split_once(':')
                                    && k.eq_ignore_ascii_case("content-length")
                                {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                        if let Some(h_end) = header_end
                            && buf.len() >= h_end + content_len
                        {
                            break;
                        }
                    }

                    let (status, body) = resp_pool
                        .get(idx)
                        .cloned()
                        .unwrap_or_else(|| (200, ok_embed_body(128, 10)));
                    let status_text = if status == 200 {
                        "OK"
                    } else {
                        "Too Many Requests"
                    };
                    let http = format!(
                        "HTTP/1.1 {status} {status_text}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(http.as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        });

        (format!("http://{addr}/v1"), calls, handle)
    }

    fn ok_embed_body(dim: usize, tokens: u64) -> String {
        let mut vals = vec![0.0f32; dim];
        vals[0] = 1.0;
        serde_json::json!({
            "embedding": { "values": vals },
            "usageMetadata": { "promptTokenCount": tokens }
        })
        .to_string()
    }

    #[tokio::test]
    async fn resumes_partial_multichunk_file_after_rpd_pause() {
        let dir = TempDir::new().unwrap();
        let docs = dir.path().join("docs");
        fs::create_dir_all(&docs).unwrap();
        let big_file = docs.join("book.md");
        // Create ~6000 chars across lines -> 3 chunks
        let mut content = String::new();
        for i in 1..=80 {
            content.push_str(&format!(
                "Paragraph {i:03}: Distributed stream processing pipelines scale horizontally.\n"
            ));
        }
        fs::write(&big_file, content).unwrap();

        let db_path = dir.path().join("idx.db");
        let mut db = Db::open(&db_path, Some("gemini-embedding-2"), Some(128)).unwrap();

        let rpd_429 = serde_json::json!({
            "error": {
                "code": 429,
                "message": "Quota exceeded for requests per day",
                "details": [{
                    "@type": "type.googleapis.com/google.rpc.QuotaFailure",
                    "violations": [{"quotaId": "GenerateRequestsPerDayPerProjectPerModel-FreeTier"}]
                }]
            }
        })
        .to_string();

        let (base_url, calls, server) = spawn_mock_embed_server(vec![
            (200, ok_embed_body(128, 12)),
            (200, ok_embed_body(128, 15)),
            (429, rpd_429),
            (200, ok_embed_body(128, 18)),
        ])
        .await;

        let client = GeminiClient::new("TEST_MOCK_KEY".into(), "gemini-embedding-2".into(), 128)
            .unwrap()
            .with_base_url(base_url);

        let opts = IndexOptions {
            walk: WalkOptions {
                allowed_kinds: FileKind::ALL.into_iter().collect(),
                max_file_bytes: 1024 * 1024,
                max_media_bytes: DEFAULT_MAX_MEDIA_BYTES,
                no_ignore: false,
                hidden: false,
                include_secrets: false,
                active_db_path: Some(db_path.clone()),
            },
            pdf_pages_per_chunk: 1,
            audio_chunk_secs: DEFAULT_AUDIO_CHUNK_SECS,
            video_chunk_secs: DEFAULT_VIDEO_CHUNK_SECS,
            video_audio: true,
            visual_docs: false,
            concurrency: 1,
            prune: true,
            force: false,
            rate_limit: RateLimitConfig::unlimited(),
            wait_for_daily_quota: false,
        };

        let s1 = run_index(&mut db, &client, std::slice::from_ref(&docs), &opts, |_| {})
            .await
            .unwrap();
        assert!(matches!(
            s1.paused_for_quota,
            Some(QuotaPauseInfo {
                kind: QuotaKind::Rpd,
                ..
            })
        ));
        assert_eq!(s1.api_calls, 2);
        assert_eq!(s1.pending_chunks_saved, 2);
        assert_eq!(db.pending_embedding_count().unwrap(), 2);
        assert!(
            db.get_file_record(&big_file.canonicalize().unwrap().to_string_lossy())
                .unwrap()
                .is_none()
        );

        // Second run completes only the remaining 1 chunk and clears pending_embeddings
        let s2 = run_index(&mut db, &client, std::slice::from_ref(&docs), &opts, |_| {})
            .await
            .unwrap();
        assert!(s2.paused_for_quota.is_none());
        assert_eq!(s2.indexed, 1);
        assert_eq!(s2.api_calls, 1);
        assert_eq!(s2.chunks_reused, 2);
        assert_eq!(db.pending_embedding_count().unwrap(), 0);
        assert!(
            db.get_file_record(&big_file.canonicalize().unwrap().to_string_lossy())
                .unwrap()
                .is_some()
        );
        assert_eq!(calls.load(Ordering::SeqCst), 4);

        server.abort();
    }

    #[tokio::test]
    async fn retries_short_rpm_429_and_completes_without_losing_chunks() {
        let dir = TempDir::new().unwrap();
        let docs = dir.path().join("docs");
        fs::create_dir_all(&docs).unwrap();
        let fpath = docs.join("notes.md");
        let mut content = String::new();
        for i in 1..=50 {
            content.push_str(&format!(
                "Note line {i:03}: Consistent hashing balances partitions cleanly.\n"
            ));
        }
        fs::write(&fpath, content).unwrap();

        let db_path = dir.path().join("idx.db");
        let mut db = Db::open(&db_path, Some("gemini-embedding-2"), Some(128)).unwrap();

        let rpm_429 = serde_json::json!({
            "error": {
                "code": 429,
                "message": "Embed content requests per minute limit exceeded. Please retry in 1s."
            }
        })
        .to_string();

        let (base_url, calls, server) = spawn_mock_embed_server(vec![
            (200, ok_embed_body(128, 10)),
            (429, rpm_429),
            (200, ok_embed_body(128, 10)),
        ])
        .await;

        let client = GeminiClient::new("TEST_MOCK_KEY".into(), "gemini-embedding-2".into(), 128)
            .unwrap()
            .with_base_url(base_url);

        let opts = IndexOptions {
            walk: WalkOptions {
                allowed_kinds: FileKind::ALL.into_iter().collect(),
                max_file_bytes: 1024 * 1024,
                max_media_bytes: DEFAULT_MAX_MEDIA_BYTES,
                no_ignore: false,
                hidden: false,
                include_secrets: false,
                active_db_path: Some(db_path),
            },
            pdf_pages_per_chunk: 1,
            audio_chunk_secs: DEFAULT_AUDIO_CHUNK_SECS,
            video_chunk_secs: DEFAULT_VIDEO_CHUNK_SECS,
            video_audio: true,
            visual_docs: false,
            concurrency: 1,
            prune: true,
            force: false,
            rate_limit: RateLimitConfig::unlimited(),
            wait_for_daily_quota: false,
        };

        let stats = run_index(&mut db, &client, &[docs], &opts, |_| {})
            .await
            .unwrap();
        assert!(stats.errors.is_empty());
        assert!(stats.paused_for_quota.is_none());
        assert_eq!(stats.indexed, 1);
        assert_eq!(stats.api_calls, 2);
        assert_eq!(stats.chunks_total, 2);
        assert_eq!(db.pending_embedding_count().unwrap(), 0);
        assert_eq!(calls.load(Ordering::SeqCst), 3);

        server.abort();
    }
}
