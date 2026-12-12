use std::cmp::Ordering;
use std::collections::HashMap;
use std::fs;
use std::path::Path;

use rusqlite::types::Value;

use crate::chunker::audio::prepare_audio_bytes;
use crate::chunker::image::prepare_image_bytes;
use crate::chunker::video::prepare_video_bytes;
use crate::db::{Db, dot_product_blob, escape_like_prefix};
use crate::error::{GemseekError, Result};
use crate::gemini::GeminiClient;
use crate::types::{FileKind, SearchHit, SearchMode};

const RRF_K: f32 = 60.0;
const WEIGHT_VECTOR: f32 = 1.0;
const WEIGHT_FTS: f32 = 0.7;

/// Options for hybrid, vector, or offline keyword search.
#[derive(Debug, Clone)]
pub struct SearchOptions {
    pub query: Option<String>,
    pub image_path: Option<std::path::PathBuf>,
    pub audio_path: Option<std::path::PathBuf>,
    pub video_path: Option<std::path::PathBuf>,
    pub mode: SearchMode,
    pub kinds: Vec<FileKind>,
    pub path_prefix: Option<String>,
    pub exts: Vec<String>,
    pub limit: usize,
    pub chunks: bool,
    pub min_score: Option<f32>,
}

#[derive(Debug, Clone)]
struct ChunkRow {
    chunk_id: i64,
    file_id: i64,
    path: String,
    rel_path: String,
    kind: FileKind,
    locator: String,
    line_start: Option<usize>,
    line_end: Option<usize>,
    page_start: Option<usize>,
    page_end: Option<usize>,
    time_start_secs: Option<u64>,
    time_end_secs: Option<u64>,
    content: String,
}

#[derive(Debug, Clone)]
struct ScoredCandidate {
    row: ChunkRow,
    vector_score: Option<f32>,
    keyword_rank: Option<usize>,
    score: f32,
    matching_chunks: usize,
}

/// Default cosine similarity floor per modality to filter out unrelated vector noise.
/// `gemini-embedding-2` text-to-text pairs (using asymmetric task/title prefixes) sit at a higher
/// baseline (~0.55-0.64 noise) than text-to-multimodal pairs (PDF/image/audio/video ~0.44-0.54).
pub fn default_min_vector_score(model: &str, kind: FileKind, has_media_query: bool) -> f32 {
    if has_media_query {
        return 0.35;
    }
    if !model.starts_with("gemini-embedding-2") {
        return 0.62;
    }
    match kind {
        FileKind::Text | FileKind::Code | FileKind::Doc => 0.67,
        FileKind::Pdf => 0.605,
        FileKind::Image | FileKind::Audio | FileKind::Video => 0.56,
    }
}

fn effective_vector_threshold(
    model: &str,
    kind: FileKind,
    has_media_query: bool,
    explicit: Option<f32>,
) -> Option<f32> {
    match explicit {
        Some(s) if s <= 0.0 => None,
        Some(s) => Some(s),
        None => Some(default_min_vector_score(model, kind, has_media_query)),
    }
}

/// Validates options, embeds the query if needed, and runs vector/FTS5/hybrid retrieval.
pub async fn run_search(
    db: &Db,
    client: Option<&GeminiClient>,
    opts: &SearchOptions,
) -> Result<Vec<SearchHit>> {
    let clean_query = opts
        .query
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let has_media =
        opts.image_path.is_some() || opts.audio_path.is_some() || opts.video_path.is_some();

    if clean_query.is_none() && !has_media {
        return Err(GemseekError::InvalidConfig(
            "Provide a search query or `--image` / `--audio` / `--video`.".to_string(),
        ));
    }

    if opts.mode == SearchMode::Keyword && has_media {
        return Err(GemseekError::InvalidConfig(
            "`--image`, `--audio`, and `--video` cannot be used with `--mode keyword`.".to_string(),
        ));
    }

    let effective_mode = match opts.mode {
        SearchMode::Keyword => SearchMode::Keyword,
        SearchMode::Vector => SearchMode::Vector,
        SearchMode::Hybrid => {
            if has_media && clean_query.is_none() {
                SearchMode::Vector
            } else {
                SearchMode::Hybrid
            }
        }
    };

    let query_vec = if matches!(effective_mode, SearchMode::Vector | SearchMode::Hybrid) {
        let gemini = client.ok_or(GemseekError::MissingApiKey)?;
        let mut media_parts = Vec::new();
        if let Some(img_path) = &opts.image_path {
            media_parts.push(prepare_image_bytes(img_path)?);
        }
        if let Some(aud_path) = &opts.audio_path {
            media_parts.push(prepare_audio_bytes(aud_path)?);
        }
        if let Some(vid_path) = &opts.video_path {
            media_parts.push(prepare_video_bytes(vid_path)?);
        }
        let res = gemini
            .embed_query(clean_query, &media_parts, &opts.kinds)
            .await?;
        Some(res.values)
    } else {
        None
    };

    search_with_vector(db, query_vec.as_deref(), clean_query, effective_mode, opts)
}

/// Executes retrieval given an optional pre-computed query vector (purely local, testable offline).
pub fn search_with_vector(
    db: &Db,
    query_vec: Option<&[f32]>,
    clean_query: Option<&str>,
    effective_mode: SearchMode,
    opts: &SearchOptions,
) -> Result<Vec<SearchHit>> {
    let limit = opts.limit.max(1);
    let pool = (limit * 15).max(150);
    let has_media_query =
        opts.image_path.is_some() || opts.audio_path.is_some() || opts.video_path.is_some();

    let vec_ranked: Vec<(ChunkRow, f32, usize)> = match (effective_mode, query_vec) {
        (SearchMode::Vector | SearchMode::Hybrid, Some(qvec)) => {
            vector_leg(db, qvec, opts, pool, has_media_query)?
        }
        _ => Vec::new(),
    };

    let fts_ranked: Vec<(ChunkRow, usize)> =
        match (effective_mode, clean_query.and_then(escape_fts5_query)) {
            (SearchMode::Keyword | SearchMode::Hybrid, Some(fts_query)) => {
                fts_leg(db, &fts_query, opts, pool)?
            }
            _ => Vec::new(),
        };

    let mut merged: HashMap<i64, ScoredCandidate> = HashMap::new();
    let merge_key = |row: &ChunkRow| {
        if opts.chunks {
            row.chunk_id
        } else {
            row.file_id
        }
    };

    match effective_mode {
        SearchMode::Vector => {
            for (row, vscore, count) in vec_ranked {
                let key = merge_key(&row);
                merged.insert(
                    key,
                    ScoredCandidate {
                        row,
                        vector_score: Some(vscore),
                        keyword_rank: None,
                        score: vscore,
                        matching_chunks: count,
                    },
                );
            }
        }
        SearchMode::Keyword => {
            for (idx, (row, count)) in fts_ranked.into_iter().enumerate() {
                let rank = idx + 1;
                let score = 1.0 / (RRF_K + rank as f32);
                let key = merge_key(&row);
                merged.insert(
                    key,
                    ScoredCandidate {
                        row,
                        vector_score: None,
                        keyword_rank: Some(rank),
                        score,
                        matching_chunks: count,
                    },
                );
            }
        }
        SearchMode::Hybrid => {
            for (idx, (row, vscore, count)) in vec_ranked.into_iter().enumerate() {
                let rank = idx + 1;
                let rrf = WEIGHT_VECTOR / (RRF_K + rank as f32);
                let key = merge_key(&row);
                merged.insert(
                    key,
                    ScoredCandidate {
                        row,
                        vector_score: Some(vscore),
                        keyword_rank: None,
                        score: rrf,
                        matching_chunks: count,
                    },
                );
            }

            for (idx, (row, fts_count)) in fts_ranked.into_iter().enumerate() {
                let rank = idx + 1;
                let rrf = WEIGHT_FTS / (RRF_K + rank as f32);
                let key = merge_key(&row);
                match merged.get_mut(&key) {
                    Some(existing) => {
                        existing.keyword_rank = Some(rank);
                        existing.score += rrf;
                        existing.matching_chunks = existing.matching_chunks.max(fts_count);
                    }
                    None => {
                        merged.insert(
                            key,
                            ScoredCandidate {
                                row,
                                vector_score: None,
                                keyword_rank: Some(rank),
                                score: rrf,
                                matching_chunks: fts_count,
                            },
                        );
                    }
                }
            }

            if let Some(min_s) = opts.min_score
                && min_s > 0.0
            {
                merged.retain(|_, cand| cand.vector_score.is_some_and(|v| v >= min_s));
            }
        }
    }

    let mut candidates: Vec<ScoredCandidate> = merged.into_values().collect();
    candidates.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(Ordering::Equal)
            .then_with(|| {
                if opts.chunks {
                    a.row.chunk_id.cmp(&b.row.chunk_id)
                } else {
                    a.row.file_id.cmp(&b.row.file_id)
                }
            })
    });
    candidates.truncate(limit);

    Ok(candidates
        .into_iter()
        .map(|c| {
            let count = if opts.chunks { 1 } else { c.matching_chunks };
            build_hit(c, count, clean_query)
        })
        .collect())
}

/// Escapes arbitrary user input into a safe FTS5 OR query across alphanumeric/underscore tokens.
pub fn escape_fts5_query(raw: &str) -> Option<String> {
    let tokens: Vec<String> = raw
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|s| !s.is_empty())
        .map(|tok| format!("\"{tok}\""))
        .collect();

    if tokens.is_empty() {
        None
    } else {
        Some(tokens.join(" OR "))
    }
}

fn vector_leg(
    db: &Db,
    query_vec: &[f32],
    opts: &SearchOptions,
    pool: usize,
    has_media_query: bool,
) -> Result<Vec<(ChunkRow, f32, usize)>> {
    let (filter_sql, params) = build_filter_sql(opts, 1);

    let sql = format!(
        "SELECT c.id, c.file_id, f.path, f.rel_path, f.kind, c.locator,
                c.line_start, c.line_end, c.page_start, c.page_end,
                c.time_start_secs, c.time_end_secs, c.content, c.embedding
         FROM chunks c
         JOIN files f ON f.id = c.file_id
         WHERE 1=1{filter_sql}"
    );

    let mut stmt = db.conn().prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), |r| {
        let kind_str: String = r.get(4)?;
        let kind = kind_str.parse::<FileKind>().unwrap_or(FileKind::Text);
        let blob: Vec<u8> = r.get(13)?;
        let row = ChunkRow {
            chunk_id: r.get(0)?,
            file_id: r.get(1)?,
            path: r.get(2)?,
            rel_path: r.get(3)?,
            kind,
            locator: r.get(5)?,
            line_start: r.get::<_, Option<i64>>(6)?.map(|v| v as usize),
            line_end: r.get::<_, Option<i64>>(7)?.map(|v| v as usize),
            page_start: r.get::<_, Option<i64>>(8)?.map(|v| v as usize),
            page_end: r.get::<_, Option<i64>>(9)?.map(|v| v as usize),
            time_start_secs: r.get::<_, Option<i64>>(10)?.map(|v| v.max(0) as u64),
            time_end_secs: r.get::<_, Option<i64>>(11)?.map(|v| v.max(0) as u64),
            content: r.get(12)?,
        };
        Ok((row, blob))
    })?;

    if opts.chunks {
        let mut scored = Vec::new();
        for item in rows {
            let (row, blob) = item?;
            let sim = dot_product_blob(query_vec, &blob);
            if let Some(min_s) =
                effective_vector_threshold(db.model(), row.kind, has_media_query, opts.min_score)
                && sim < min_s
            {
                continue;
            }
            scored.push((row, sim, 1usize));
        }

        scored.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(Ordering::Equal)
                .then_with(|| a.0.chunk_id.cmp(&b.0.chunk_id))
        });
        scored.truncate(pool);
        return Ok(scored);
    }

    // Group per file_id before truncating so one huge multi-thousand-chunk file cannot starve other files.
    let mut by_file: HashMap<i64, (ChunkRow, f32, usize)> = HashMap::new();
    for item in rows {
        let (row, blob) = item?;
        let sim = dot_product_blob(query_vec, &blob);
        if let Some(min_s) =
            effective_vector_threshold(db.model(), row.kind, has_media_query, opts.min_score)
            && sim < min_s
        {
            continue;
        }
        let fid = row.file_id;
        match by_file.get_mut(&fid) {
            Some((best_row, best_sim, count)) => {
                *count += 1;
                if sim > *best_sim {
                    *best_row = row;
                    *best_sim = sim;
                }
            }
            None => {
                by_file.insert(fid, (row, sim, 1));
            }
        }
    }

    let mut scored: Vec<(ChunkRow, f32, usize)> = by_file.into_values().collect();
    scored.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(Ordering::Equal)
            .then_with(|| a.0.file_id.cmp(&b.0.file_id))
    });
    scored.truncate(pool);
    Ok(scored)
}

fn fts_leg(
    db: &Db,
    fts_query: &str,
    opts: &SearchOptions,
    pool: usize,
) -> Result<Vec<(ChunkRow, usize)>> {
    let (filter_sql, mut params) = build_filter_sql(opts, 2);
    let mut all_params = Vec::with_capacity(params.len() + 2);
    all_params.push(Value::Text(fts_query.to_string()));
    all_params.append(&mut params);
    let limit_param_idx = all_params.len() + 1;
    all_params.push(Value::Integer(pool as i64));

    let sql = if opts.chunks {
        format!(
            "SELECT c.id, c.file_id, f.path, f.rel_path, f.kind, c.locator,
                    c.line_start, c.line_end, c.page_start, c.page_end,
                    c.time_start_secs, c.time_end_secs, c.content,
                    1 AS file_match_count
             FROM chunks_fts
             JOIN chunks c ON c.id = chunks_fts.rowid
             JOIN files f ON f.id = c.file_id
             WHERE chunks_fts MATCH ?1{filter_sql}
             ORDER BY bm25(chunks_fts, 2.0, 1.0) ASC
             LIMIT ?{limit_param_idx}"
        )
    } else {
        format!(
            "WITH hits AS (
                 SELECT c.id, c.file_id, f.path, f.rel_path, f.kind, c.locator,
                        c.line_start, c.line_end, c.page_start, c.page_end,
                        c.time_start_secs, c.time_end_secs, c.content,
                        bm25(chunks_fts, 2.0, 1.0) AS rank_score
                 FROM chunks_fts
                 JOIN chunks c ON c.id = chunks_fts.rowid
                 JOIN files f ON f.id = c.file_id
                 WHERE chunks_fts MATCH ?1{filter_sql}
             ),
             ranked AS (
                 SELECT *,
                        ROW_NUMBER() OVER (PARTITION BY file_id ORDER BY rank_score ASC, id ASC) AS rn,
                        COUNT(*) OVER (PARTITION BY file_id) AS file_match_count
                 FROM hits
             )
             SELECT id, file_id, path, rel_path, kind, locator,
                    line_start, line_end, page_start, page_end,
                    time_start_secs, time_end_secs, content, file_match_count
             FROM ranked
             WHERE rn = 1
             ORDER BY rank_score ASC
             LIMIT ?{limit_param_idx}"
        )
    };

    let mut stmt = db.conn().prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(all_params.iter()), |r| {
        let kind_str: String = r.get(4)?;
        let kind = kind_str.parse::<FileKind>().unwrap_or(FileKind::Text);
        let count = r.get::<_, i64>(13)?.max(1) as usize;
        Ok((
            ChunkRow {
                chunk_id: r.get(0)?,
                file_id: r.get(1)?,
                path: r.get(2)?,
                rel_path: r.get(3)?,
                kind,
                locator: r.get(5)?,
                line_start: r.get::<_, Option<i64>>(6)?.map(|v| v as usize),
                line_end: r.get::<_, Option<i64>>(7)?.map(|v| v as usize),
                page_start: r.get::<_, Option<i64>>(8)?.map(|v| v as usize),
                page_end: r.get::<_, Option<i64>>(9)?.map(|v| v as usize),
                time_start_secs: r.get::<_, Option<i64>>(10)?.map(|v| v.max(0) as u64),
                time_end_secs: r.get::<_, Option<i64>>(11)?.map(|v| v.max(0) as u64),
                content: r.get(12)?,
            },
            count,
        ))
    })?;

    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

fn build_filter_sql(opts: &SearchOptions, start_idx: usize) -> (String, Vec<Value>) {
    let mut sql = String::new();
    let mut params = Vec::new();
    let mut next_idx = start_idx;

    if !opts.kinds.is_empty() {
        let mut placeholders = Vec::with_capacity(opts.kinds.len());
        for kind in &opts.kinds {
            placeholders.push(format!("?{next_idx}"));
            params.push(Value::Text(kind.as_str().to_string()));
            next_idx += 1;
        }
        sql.push_str(&format!(" AND f.kind IN ({})", placeholders.join(", ")));
    }

    let clean_exts: Vec<String> = opts
        .exts
        .iter()
        .map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase())
        .filter(|e| !e.is_empty())
        .collect();
    if !clean_exts.is_empty() {
        let mut placeholders = Vec::with_capacity(clean_exts.len());
        for ext in clean_exts {
            placeholders.push(format!("?{next_idx}"));
            params.push(Value::Text(ext));
            next_idx += 1;
        }
        sql.push_str(&format!(" AND f.ext IN ({})", placeholders.join(", ")));
    }

    if let Some(raw_prefix) = opts
        .path_prefix
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let p = Path::new(raw_prefix);
        if let Ok(canon) = fs::canonicalize(p) {
            let canon_str = canon.to_string_lossy().to_string();
            let prefix_slash = format!("{}/%", escape_like_prefix(&canon_str));
            let i_exact = next_idx;
            let i_like = next_idx + 1;
            params.push(Value::Text(canon_str));
            params.push(Value::Text(prefix_slash));
            sql.push_str(&format!(
                " AND (f.path = ?{i_exact} OR f.path LIKE ?{i_like} ESCAPE '\\')"
            ));
        } else {
            let norm = raw_prefix.replace('\\', "/").trim_matches('/').to_string();
            let escaped = escape_like_prefix(&norm);
            let rel_prefix = format!("{escaped}%");
            let abs_substr = format!("%/{escaped}%");
            let i_rel = next_idx;
            let i_abs = next_idx + 1;
            params.push(Value::Text(rel_prefix));
            params.push(Value::Text(abs_substr));
            sql.push_str(&format!(
                " AND (f.rel_path LIKE ?{i_rel} ESCAPE '\\' OR f.path LIKE ?{i_abs} ESCAPE '\\')"
            ));
        }
    }

    (sql, params)
}

fn build_hit(cand: ScoredCandidate, matching_chunks: usize, query: Option<&str>) -> SearchHit {
    let snippet = make_snippet(&cand.row.content, query);
    SearchHit {
        path: cand.row.path,
        rel_path: cand.row.rel_path,
        kind: cand.row.kind,
        locator: cand.row.locator,
        line_start: cand.row.line_start,
        line_end: cand.row.line_end,
        page_start: cand.row.page_start,
        page_end: cand.row.page_end,
        time_start_secs: cand.row.time_start_secs,
        time_end_secs: cand.row.time_end_secs,
        snippet,
        score: cand.score,
        vector_score: cand.vector_score,
        keyword_rank: cand.keyword_rank,
        matching_chunks,
    }
}

fn make_snippet(content: &str, query: Option<&str>) -> String {
    let collapsed = content.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return String::new();
    }

    const MAX_SNIPPET_CHARS: usize = 220;
    let total_chars = collapsed.chars().count();
    if total_chars <= MAX_SNIPPET_CHARS {
        return collapsed;
    }

    let lower = collapsed.to_ascii_lowercase();
    let match_byte = query.and_then(|q| {
        q.split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .filter(|t| t.len() >= 2)
            .filter_map(|tok| lower.find(&tok.to_ascii_lowercase()))
            .min()
    });

    let center_char = match_byte
        .map(|b| collapsed[..b].chars().count())
        .unwrap_or(0);
    let start_char = center_char.saturating_sub(60);
    let end_char = (start_char + MAX_SNIPPET_CHARS).min(total_chars);

    let offsets: Vec<usize> = collapsed
        .char_indices()
        .map(|(b, _)| b)
        .chain(std::iter::once(collapsed.len()))
        .collect();

    let slice = &collapsed[offsets[start_char]..offsets[end_char]];
    let mut out = String::new();
    if start_char > 0 {
        out.push_str("...");
    }
    out.push_str(slice.trim());
    if end_char < total_chars {
        out.push_str("...");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ignore::DiscoveredFile;
    use crate::types::{ChunkDraft, ChunkPayload, TokenEstimate};
    use std::path::PathBuf;
    use tempfile::TempDir;

    fn unit_vec(dim: usize, hot_idx: usize) -> Vec<f32> {
        let mut v = vec![0.0f32; dim];
        v[hot_idx] = 1.0;
        v
    }

    #[test]
    fn escapes_fts5_special_characters_safely() {
        let escaped = escape_fts5_query("foo-bar: (baz) \"qux\" AND *").unwrap();
        assert_eq!(
            escaped,
            "\"foo\" OR \"bar\" OR \"baz\" OR \"qux\" OR \"AND\""
        );
        assert!(escape_fts5_query("--- ::: ***").is_none());
    }

    #[test]
    fn hybrid_search_ranks_vector_and_keyword_and_groups_files() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("idx.db");
        let mut db = Db::open(&db_path, Some("gemini-embedding-2"), Some(128)).unwrap();

        let f1 = DiscoveredFile {
            abs_path: PathBuf::from("/tmp/doc1.md"),
            rel_path: "doc1.md".to_string(),
            root_path: "/tmp".to_string(),
            kind: FileKind::Text,
            ext: "md".to_string(),
            size_bytes: 100,
            mtime_ns: 1,
        };
        let f2 = DiscoveredFile {
            abs_path: PathBuf::from("/tmp/code.rs"),
            rel_path: "code.rs".to_string(),
            root_path: "/tmp".to_string(),
            kind: FileKind::Code,
            ext: "rs".to_string(),
            size_bytes: 100,
            mtime_ns: 1,
        };

        let c1_a = ChunkDraft {
            chunk_index: 0,
            chunk_hash: "h1a".to_string(),
            locator: "L1-L5".to_string(),
            line_start: Some(1),
            line_end: Some(5),
            page_start: None,
            page_end: None,
            time_start_secs: None,
            time_end_secs: None,
            fts_content: "sourdough bread fermentation starter".to_string(),
            payload: ChunkPayload::Text("sourdough bread fermentation starter".to_string()),
            estimated_tokens: 5,
            token_estimate: TokenEstimate::text_only(5),
        };
        let c1_b = ChunkDraft {
            chunk_index: 1,
            chunk_hash: "h1b".to_string(),
            locator: "L6-L10".to_string(),
            line_start: Some(6),
            line_end: Some(10),
            page_start: None,
            page_end: None,
            time_start_secs: None,
            time_end_secs: None,
            fts_content: "sourdough baking oven temperature".to_string(),
            payload: ChunkPayload::Text("sourdough baking oven temperature".to_string()),
            estimated_tokens: 5,
            token_estimate: TokenEstimate::text_only(5),
        };
        let c2 = ChunkDraft {
            chunk_index: 0,
            chunk_hash: "h2".to_string(),
            locator: "L1-L3".to_string(),
            line_start: Some(1),
            line_end: Some(3),
            page_start: None,
            page_end: None,
            time_start_secs: None,
            time_end_secs: None,
            fts_content: "fn verify_jwt_token() {}".to_string(),
            payload: ChunkPayload::Text("fn verify_jwt_token() {}".to_string()),
            estimated_tokens: 5,
            token_estimate: TokenEstimate::text_only(5),
        };

        db.upsert_file_chunks(
            &f1,
            "fh1",
            &[(c1_a, unit_vec(128, 0)), (c1_b, unit_vec(128, 0))],
        )
        .unwrap();
        db.upsert_file_chunks(&f2, "fh2", &[(c2, unit_vec(128, 1))])
            .unwrap();

        let opts = SearchOptions {
            query: Some("sourdough".to_string()),
            image_path: None,
            audio_path: None,
            video_path: None,
            mode: SearchMode::Hybrid,
            kinds: vec![],
            path_prefix: None,
            exts: vec![],
            limit: 10,
            chunks: false,
            min_score: None,
        };
        let qv = unit_vec(128, 0);
        let hits = search_with_vector(&db, Some(&qv), Some("sourdough"), SearchMode::Hybrid, &opts)
            .unwrap();
        assert_eq!(hits[0].rel_path, "doc1.md");
        assert_eq!(hits[0].matching_chunks, 2);
        assert!(hits[0].keyword_rank.is_some());

        // Offline keyword mode with special characters works
        let kw_opts = SearchOptions {
            query: Some("verify_jwt_token()!".to_string()),
            mode: SearchMode::Keyword,
            ..opts
        };
        let kw_hits = search_with_vector(
            &db,
            None,
            Some("verify_jwt_token()!"),
            SearchMode::Keyword,
            &kw_opts,
        )
        .unwrap();
        assert_eq!(kw_hits.len(), 1);
        assert_eq!(kw_hits[0].rel_path, "code.rs");
    }

    fn vec_with_cos(dim: usize, target_cos: f32) -> Vec<f32> {
        let mut v = vec![0.0f32; dim];
        let c = target_cos.clamp(-1.0, 1.0);
        v[0] = c;
        v[1] = (1.0 - c * c).max(0.0).sqrt();
        v
    }

    #[test]
    fn filters_unrelated_vector_noise_by_modality_and_respects_min_score_zero() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("idx.db");
        let mut db = Db::open(&db_path, Some("gemini-embedding-2"), Some(128)).unwrap();

        let make_file = |name: &str, kind: FileKind, ext: &str| DiscoveredFile {
            abs_path: PathBuf::from(format!("/tmp/{name}")),
            rel_path: name.to_string(),
            root_path: "/tmp".to_string(),
            kind,
            ext: ext.to_string(),
            size_bytes: 100,
            mtime_ns: 1,
        };
        let make_chunk = |hash: &str, content: &str| ChunkDraft {
            chunk_index: 0,
            chunk_hash: hash.to_string(),
            locator: "p.1".to_string(),
            line_start: None,
            line_end: None,
            page_start: Some(1),
            page_end: Some(1),
            time_start_secs: None,
            time_end_secs: None,
            fts_content: content.to_string(),
            payload: ChunkPayload::Text(content.to_string()),
            estimated_tokens: 5,
            token_estimate: TokenEstimate::text_only(5),
        };

        // Noise text (0.61 < 0.67) and noise PDF (0.603 < 0.605)
        db.upsert_file_chunks(
            &make_file("noise.csv", FileKind::Text, "csv"),
            "fh_n1",
            &[(make_chunk("h_n1", "123,Alpha"), vec_with_cos(128, 0.61))],
        )
        .unwrap();
        db.upsert_file_chunks(
            &make_file("blank.pdf", FileKind::Pdf, "pdf"),
            "fh_n2",
            &[(make_chunk("h_n2", "pdf p.2"), vec_with_cos(128, 0.603))],
        )
        .unwrap();

        // True matches: Text 0.78, Pdf 0.615, Image 0.61
        db.upsert_file_chunks(
            &make_file("real.md", FileKind::Text, "md"),
            "fh_r1",
            &[(
                make_chunk("h_r1", "real text match"),
                vec_with_cos(128, 0.78),
            )],
        )
        .unwrap();
        db.upsert_file_chunks(
            &make_file("real.pdf", FileKind::Pdf, "pdf"),
            "fh_r2",
            &[(
                make_chunk("h_r2", "real pdf match"),
                vec_with_cos(128, 0.615),
            )],
        )
        .unwrap();
        db.upsert_file_chunks(
            &make_file("real.png", FileKind::Image, "png"),
            "fh_r3",
            &[(make_chunk("h_r3", "image png"), vec_with_cos(128, 0.61))],
        )
        .unwrap();

        let qv = unit_vec(128, 0);
        let opts = SearchOptions {
            query: Some("unrelated_kw_xyz".to_string()),
            image_path: None,
            audio_path: None,
            video_path: None,
            mode: SearchMode::Hybrid,
            kinds: vec![],
            path_prefix: None,
            exts: vec![],
            limit: 10,
            chunks: false,
            min_score: None,
        };

        let hits = search_with_vector(
            &db,
            Some(&qv),
            Some("unrelated_kw_xyz"),
            SearchMode::Hybrid,
            &opts,
        )
        .unwrap();
        let rels: Vec<&str> = hits.iter().map(|h| h.rel_path.as_str()).collect();
        assert_eq!(rels, vec!["real.md", "real.pdf", "real.png"]);

        // Passing --min-score 0 disables noise filtering and returns all 5 files
        let all_opts = SearchOptions {
            min_score: Some(0.0),
            ..opts
        };
        let all_hits = search_with_vector(
            &db,
            Some(&qv),
            Some("unrelated_kw_xyz"),
            SearchMode::Hybrid,
            &all_opts,
        )
        .unwrap();
        assert_eq!(all_hits.len(), 5);
    }

    #[test]
    fn hybrid_preserves_fts_hits_below_default_vector_cutoff_and_prevents_large_file_starvation() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("idx.db");
        let mut db = Db::open(&db_path, Some("gemini-embedding-2"), Some(128)).unwrap();

        // Large 200-chunk CSV file scoring 0.72 on every chunk
        let big_csv = DiscoveredFile {
            abs_path: PathBuf::from("/tmp/big.csv"),
            rel_path: "big.csv".to_string(),
            root_path: "/tmp".to_string(),
            kind: FileKind::Text,
            ext: "csv".to_string(),
            size_bytes: 200_000,
            mtime_ns: 1,
        };
        let mut big_chunks = Vec::with_capacity(200);
        for i in 0..200 {
            let content = if i == 150 {
                "159946,Delta".to_string()
            } else {
                format!("{i},Gamma")
            };
            let draft = ChunkDraft {
                chunk_index: i,
                chunk_hash: format!("big_{i}"),
                locator: format!("L{i}"),
                line_start: Some(i + 1),
                line_end: Some(i + 1),
                page_start: None,
                page_end: None,
                time_start_secs: None,
                time_end_secs: None,
                fts_content: content.clone(),
                payload: ChunkPayload::Text(content),
                estimated_tokens: 3,
                token_estimate: TokenEstimate::text_only(3),
            };
            let v = if i == 150 {
                vec_with_cos(128, 0.2)
            } else {
                vec_with_cos(128, 0.72)
            };
            big_chunks.push((draft, v));
        }
        db.upsert_file_chunks(&big_csv, "fh_big", &big_chunks)
            .unwrap();

        // 1-chunk image file scoring 0.62 (below CSV's 0.72, would have been evicted by pool=150 before fix)
        let img = DiscoveredFile {
            abs_path: PathBuf::from("/tmp/cert.png"),
            rel_path: "cert.png".to_string(),
            root_path: "/tmp".to_string(),
            kind: FileKind::Image,
            ext: "png".to_string(),
            size_bytes: 1000,
            mtime_ns: 1,
        };
        let img_chunk = ChunkDraft {
            chunk_index: 0,
            chunk_hash: "img_0".to_string(),
            locator: "100x100".to_string(),
            line_start: None,
            line_end: None,
            page_start: None,
            page_end: None,
            time_start_secs: None,
            time_end_secs: None,
            fts_content: "image png".to_string(),
            payload: ChunkPayload::Text("image png".to_string()),
            estimated_tokens: 258,
            token_estimate: TokenEstimate::image_only(258),
        };
        db.upsert_file_chunks(&img, "fh_img", &[(img_chunk, vec_with_cos(128, 0.62))])
            .unwrap();

        let qv = unit_vec(128, 0);
        let opts = SearchOptions {
            query: Some("certificate".to_string()),
            image_path: None,
            audio_path: None,
            video_path: None,
            mode: SearchMode::Vector,
            kinds: vec![],
            path_prefix: None,
            exts: vec![],
            limit: 5,
            chunks: false,
            min_score: None,
        };
        let vec_hits = search_with_vector(
            &db,
            Some(&qv),
            Some("certificate"),
            SearchMode::Vector,
            &opts,
        )
        .unwrap();
        let rels: Vec<&str> = vec_hits.iter().map(|h| h.rel_path.as_str()).collect();
        assert!(rels.contains(&"big.csv"));
        assert!(
            rels.contains(&"cert.png"),
            "200-chunk CSV must not starve cert.png out of vector pool"
        );

        // Exact CSV row keyword search succeeds in Hybrid mode even with orthogonal query vector (cos=0.0)
        let ortho_qv = unit_vec(128, 5);
        let row_opts = SearchOptions {
            query: Some("159946".to_string()),
            mode: SearchMode::Hybrid,
            ..opts
        };
        let row_hits = search_with_vector(
            &db,
            Some(&ortho_qv),
            Some("159946"),
            SearchMode::Hybrid,
            &row_opts,
        )
        .unwrap();
        assert_eq!(row_hits.len(), 1);
        assert_eq!(row_hits[0].rel_path, "big.csv");
        assert_eq!(row_hits[0].keyword_rank, Some(1));
    }
}
