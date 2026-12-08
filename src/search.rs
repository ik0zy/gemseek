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
            "`--image`, `--audio`, and `--video` cannot be used with `--mode keyword`."
                .to_string(),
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

    let vec_ranked: Vec<(ChunkRow, f32)> = match (effective_mode, query_vec) {
        (SearchMode::Vector | SearchMode::Hybrid, Some(qvec)) => {
            vector_leg(db, qvec, opts, pool)?
        }
        _ => Vec::new(),
    };

    let fts_ranked: Vec<ChunkRow> = match (effective_mode, clean_query.and_then(escape_fts5_query))
    {
        (SearchMode::Keyword | SearchMode::Hybrid, Some(fts_query)) => {
            fts_leg(db, &fts_query, opts, pool)?
        }
        _ => Vec::new(),
    };

    let mut merged: HashMap<i64, ScoredCandidate> = HashMap::new();

    match effective_mode {
        SearchMode::Vector => {
            for (row, vscore) in vec_ranked {
                if let Some(min_s) = opts.min_score
                    && vscore < min_s
                {
                    continue;
                }
                merged.insert(
                    row.chunk_id,
                    ScoredCandidate {
                        row,
                        vector_score: Some(vscore),
                        keyword_rank: None,
                        score: vscore,
                    },
                );
            }
        }
        SearchMode::Keyword => {
            for (idx, row) in fts_ranked.into_iter().enumerate() {
                let rank = idx + 1;
                let score = 1.0 / (RRF_K + rank as f32);
                merged.insert(
                    row.chunk_id,
                    ScoredCandidate {
                        row,
                        vector_score: None,
                        keyword_rank: Some(rank),
                        score,
                    },
                );
            }
        }
        SearchMode::Hybrid => {
            for (idx, (row, vscore)) in vec_ranked.into_iter().enumerate() {
                let rank = idx + 1;
                let rrf = WEIGHT_VECTOR / (RRF_K + rank as f32);
                merged.insert(
                    row.chunk_id,
                    ScoredCandidate {
                        row,
                        vector_score: Some(vscore),
                        keyword_rank: None,
                        score: rrf,
                    },
                );
            }

            for (idx, row) in fts_ranked.into_iter().enumerate() {
                let rank = idx + 1;
                let rrf = WEIGHT_FTS / (RRF_K + rank as f32);
                match merged.get_mut(&row.chunk_id) {
                    Some(existing) => {
                        existing.keyword_rank = Some(rank);
                        existing.score += rrf;
                    }
                    None => {
                        merged.insert(
                            row.chunk_id,
                            ScoredCandidate {
                                row,
                                vector_score: None,
                                keyword_rank: Some(rank),
                                score: rrf,
                            },
                        );
                    }
                }
            }

            if let Some(min_s) = opts.min_score {
                merged.retain(|_, cand| cand.vector_score.is_some_and(|v| v >= min_s));
            }
        }
    }

    let mut candidates: Vec<ScoredCandidate> = merged.into_values().collect();
    candidates.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(Ordering::Equal)
            .then_with(|| a.row.chunk_id.cmp(&b.row.chunk_id))
    });

    if opts.chunks {
        candidates.truncate(limit);
        return Ok(candidates
            .into_iter()
            .map(|c| build_hit(c, 1, clean_query))
            .collect());
    }

    // Group by file_id, keeping best-scoring representative chunk and counting matching chunks.
    let mut by_file: HashMap<i64, (ScoredCandidate, usize)> = HashMap::new();
    for cand in candidates {
        let fid = cand.row.file_id;
        match by_file.get_mut(&fid) {
            Some((best, count)) => {
                *count += 1;
                if cand.score > best.score {
                    *best = cand;
                }
            }
            None => {
                by_file.insert(fid, (cand, 1));
            }
        }
    }

    let mut grouped: Vec<(ScoredCandidate, usize)> = by_file.into_values().collect();
    grouped.sort_by(|(a, _), (b, _)| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(Ordering::Equal)
            .then_with(|| a.row.file_id.cmp(&b.row.file_id))
    });
    grouped.truncate(limit);

    Ok(grouped
        .into_iter()
        .map(|(best, count)| build_hit(best, count, clean_query))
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
) -> Result<Vec<(ChunkRow, f32)>> {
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

    let mut scored = Vec::new();
    for item in rows {
        let (row, blob) = item?;
        let sim = dot_product_blob(query_vec, &blob);
        scored.push((row, sim));
    }

    scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(Ordering::Equal));
    scored.truncate(pool);
    Ok(scored)
}

fn fts_leg(
    db: &Db,
    fts_query: &str,
    opts: &SearchOptions,
    pool: usize,
) -> Result<Vec<ChunkRow>> {
    let (filter_sql, mut params) = build_filter_sql(opts, 2);
    let mut all_params = Vec::with_capacity(params.len() + 2);
    all_params.push(Value::Text(fts_query.to_string()));
    all_params.append(&mut params);
    let limit_param_idx = all_params.len() + 1;
    all_params.push(Value::Integer(pool as i64));

    let sql = format!(
        "SELECT c.id, c.file_id, f.path, f.rel_path, f.kind, c.locator,
                c.line_start, c.line_end, c.page_start, c.page_end,
                c.time_start_secs, c.time_end_secs, c.content,
                bm25(chunks_fts, 2.0, 1.0) AS rank_score
         FROM chunks_fts
         JOIN chunks c ON c.id = chunks_fts.rowid
         JOIN files f ON f.id = c.file_id
         WHERE chunks_fts MATCH ?1{filter_sql}
         ORDER BY rank_score ASC
         LIMIT ?{limit_param_idx}"
    );

    let mut stmt = db.conn().prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(all_params.iter()), |r| {
        let kind_str: String = r.get(4)?;
        let kind = kind_str.parse::<FileKind>().unwrap_or(FileKind::Text);
        Ok(ChunkRow {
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
        })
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
        assert_eq!(escaped, "\"foo\" OR \"bar\" OR \"baz\" OR \"qux\" OR \"AND\"");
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
}
