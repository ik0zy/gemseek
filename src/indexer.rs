use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;

use futures::stream::{self, StreamExt};

use crate::chunker::{ChunkOutcome, SkipReason, chunk_file};
use crate::config::estimate_chunk_cost_usd;
use crate::db::Db;
use crate::error::Result;
use crate::gemini::GeminiClient;
use crate::ignore::{DiscoveredFile, WalkOptions, walk_root};
use crate::types::{ChunkDraft, DryRunReport, FileIssue, IndexStats};

/// Options controlling live indexing and dry-run estimation.
#[derive(Debug, Clone)]
pub struct IndexOptions {
    pub walk: WalkOptions,
    pub pdf_pages_per_chunk: usize,
    pub concurrency: usize,
    pub prune: bool,
    pub force: bool,
}

/// Progress notifications emitted during indexing so CLI or GUI layers can render progress.
#[derive(Debug, Clone)]
pub enum ProgressEvent {
    Scanning,
    Scanned {
        total_files: usize,
    },
    FileProcessed {
        rel_path: String,
        embedded_chunks: usize,
        reused_chunks: usize,
    },
    Pruned {
        count: usize,
    },
}

struct RootWalkSummary {
    root_path: String,
    root_is_dir: bool,
    files: Vec<DiscoveredFile>,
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
        report.skipped_secret_paths.extend(walked.skipped_secret_paths);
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

            let bytes = match fs::read(&file.abs_path) {
                Ok(b) => b,
                Err(e) => {
                    report.skipped_error += 1;
                    report.errors.push(FileIssue {
                        path: abs_str,
                        reason: e.to_string(),
                    });
                    continue;
                }
            };

            let content_hash = blake3::hash(&bytes).to_hex().to_string();
            if !opts.force
                && let Some(rec) = &existing
                && rec.content_hash == content_hash
            {
                report.skipped_unchanged += 1;
                continue;
            }

            match chunk_file(
                file.kind,
                &file.ext,
                &bytes,
                db.model(),
                db.dimensions(),
                opts.pdf_pages_per_chunk,
            ) {
                ChunkOutcome::Skipped(reason) => {
                    record_skip_reason(
                        &abs_str,
                        reason,
                        &mut report.skipped_unsupported,
                        &mut report.skipped_too_large,
                        &mut report.skipped_error,
                        &mut report.errors,
                    );
                }
                ChunkOutcome::Chunks { chunks, warnings } => {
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
                            report.estimated_tokens_to_embed += chunk.estimated_tokens;
                            *report.tokens_by_kind.entry(file.kind).or_insert(0) +=
                                chunk.estimated_tokens;
                            report.estimated_cost_usd_paid += estimate_chunk_cost_usd(
                                db.model(),
                                file.kind,
                                chunk.estimated_tokens,
                                chunk.estimated_visual_tokens,
                            );
                        }
                    }
                }
            }
        }
    }

    report.estimated_cost_usd_batch = report.estimated_cost_usd_paid * 0.5;
    Ok(report)
}

/// Runs incremental indexing across all `paths`, reusing unchanged/moved chunk embeddings.
pub async fn run_index<F>(
    db: &mut Db,
    client: &GeminiClient,
    paths: &[PathBuf],
    opts: &IndexOptions,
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

    let mut seen_by_root: HashMap<String, HashSet<String>> = HashMap::new();
    let mut session_vectors: HashMap<String, Vec<f32>> = HashMap::new();

    for summary in &root_summaries {
        let seen_paths = seen_by_root
            .entry(summary.root_path.clone())
            .or_default();

        for file in &summary.files {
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

            let bytes = match fs::read(&file.abs_path) {
                Ok(b) => b,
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

            let content_hash = blake3::hash(&bytes).to_hex().to_string();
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

            let (chunks, warnings) = match chunk_file(
                file.kind,
                &file.ext,
                &bytes,
                db.model(),
                db.dimensions(),
                opts.pdf_pages_per_chunk,
            ) {
                ChunkOutcome::Skipped(reason) => {
                    let is_err = matches!(
                        reason,
                        SkipReason::EncryptedPdf | SkipReason::ParseError(_) | SkipReason::TooLarge(_)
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

            let mut missing_map: HashMap<String, &ChunkDraft> = HashMap::new();
            let mut reused_chunks = 0usize;

            for chunk in &chunks {
                if session_vectors.contains_key(&chunk.chunk_hash) {
                    reused_chunks += 1;
                    continue;
                }
                if let Some(vec) = db.find_embedding_by_hash(&chunk.chunk_hash)? {
                    session_vectors.insert(chunk.chunk_hash.clone(), vec);
                    reused_chunks += 1;
                    continue;
                }
                if missing_map.contains_key(&chunk.chunk_hash) {
                    reused_chunks += 1;
                } else {
                    missing_map.insert(chunk.chunk_hash.clone(), chunk);
                }
            }

            let concurrency = opts.concurrency.max(1);
            let rel_path = file.rel_path.clone();
            let kind = file.kind;
            let missing_items: Vec<(String, &ChunkDraft)> = missing_map.into_iter().collect();

            let mut embed_results = stream::iter(missing_items.into_iter().map(|(hash, draft)| {
                let rel = rel_path.clone();
                async move {
                    let res = client.embed_document(kind, &rel, &draft.payload).await;
                    (hash, res)
                }
            }))
            .buffer_unordered(concurrency);

            let mut file_failed = false;
            let mut file_api_calls = 0usize;
            let mut file_tokens = 0u64;

            while let Some((hash, res)) = embed_results.next().await {
                match res {
                    Ok(embedded) => {
                        file_api_calls += 1;
                        file_tokens += embedded.prompt_tokens;
                        session_vectors.insert(hash, embedded.values);
                    }
                    Err(e) => {
                        if !file_failed {
                            stats.errors.push(FileIssue {
                                path: abs_str.clone(),
                                reason: e.to_string(),
                            });
                        }
                        file_failed = true;
                    }
                }
            }
            drop(embed_results);

            if file_failed {
                stats.skipped_error += 1;
                if existing.is_some() {
                    seen_paths.insert(abs_str);
                }
                continue;
            }

            let mut pairs = Vec::with_capacity(chunks.len());
            for chunk in chunks {
                let vec = session_vectors
                    .get(&chunk.chunk_hash)
                    .cloned()
                    .ok_or_else(|| {
                        crate::error::GemseekError::Runtime(format!(
                            "missing embedding vector for chunk `{}`",
                            chunk.chunk_hash
                        ))
                    })?;
                pairs.push((chunk, vec));
            }

            let total_chunks_in_file = pairs.len();
            db.upsert_file_chunks(file, &content_hash, &pairs)?;
            db.add_tokens(file_tokens)?;
            seen_paths.insert(abs_str);

            let embedded_chunks = total_chunks_in_file.saturating_sub(reused_chunks);
            stats.indexed += 1;
            stats.chunks_total += total_chunks_in_file;
            stats.chunks_embedded += embedded_chunks;
            stats.chunks_reused += reused_chunks;
            stats.api_calls += file_api_calls;
            stats.tokens_used += file_tokens;

            on_progress(ProgressEvent::FileProcessed {
                rel_path: file.rel_path.clone(),
                embedded_chunks,
                reused_chunks,
            });
        }
    }

    // Prune after all roots finish indexing so moved/renamed files reuse existing embeddings first.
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
        SkipReason::UnsupportedModel(msg) => {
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
