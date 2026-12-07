use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};

use crate::config::{DEFAULT_DIMENSIONS, DEFAULT_MODEL, normalize_model_name, validate_dimensions};
use crate::error::{GemseekError, Result};
use crate::ignore::DiscoveredFile;
use crate::types::{ChunkDraft, FileKind, KeySource, RootStatus, StatusReport};

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS roots (
    path TEXT PRIMARY KEY,
    last_indexed_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS files (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    path TEXT NOT NULL UNIQUE,
    rel_path TEXT NOT NULL,
    root_path TEXT NOT NULL,
    kind TEXT NOT NULL,
    ext TEXT NOT NULL,
    size_bytes INTEGER NOT NULL,
    mtime_ns INTEGER NOT NULL,
    content_hash TEXT NOT NULL,
    indexed_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_files_root ON files(root_path);
CREATE INDEX IF NOT EXISTS idx_files_kind ON files(kind);
CREATE INDEX IF NOT EXISTS idx_files_ext ON files(ext);

CREATE TABLE IF NOT EXISTS chunks (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    chunk_index INTEGER NOT NULL,
    chunk_hash TEXT NOT NULL,
    locator TEXT NOT NULL,
    line_start INTEGER,
    line_end INTEGER,
    page_start INTEGER,
    page_end INTEGER,
    content TEXT NOT NULL,
    embedding BLOB NOT NULL,
    UNIQUE(file_id, chunk_index)
);

CREATE INDEX IF NOT EXISTS idx_chunks_file ON chunks(file_id);
CREATE INDEX IF NOT EXISTS idx_chunks_hash ON chunks(chunk_hash);

CREATE VIRTUAL TABLE IF NOT EXISTS chunks_fts USING fts5(
    rel_path,
    content,
    tokenize = 'unicode61 tokenchars ''_'''
);

CREATE TRIGGER IF NOT EXISTS chunks_after_delete AFTER DELETE ON chunks BEGIN
    DELETE FROM chunks_fts WHERE rowid = OLD.id;
END;
"#;

/// Existing file metadata row used for incremental change detection.
#[derive(Debug, Clone)]
pub struct FileRecord {
    pub id: i64,
    pub path: String,
    pub rel_path: String,
    pub root_path: String,
    pub size_bytes: u64,
    pub mtime_ns: i64,
    pub content_hash: String,
}

/// Local SQLite + FTS5 storage for file metadata, chunks, and normalized embeddings.
pub struct Db {
    conn: Connection,
    path: PathBuf,
    model: String,
    dimensions: usize,
}

impl Db {
    /// Opens (or initializes) a SQLite index database, validating model/dimension compatibility.
    pub fn open(
        path: &Path,
        requested_model: Option<&str>,
        requested_dim: Option<usize>,
    ) -> Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }

        let conn = Connection::open(path)?;
        Self::init_with_conn(conn, path.to_path_buf(), requested_model, requested_dim)
    }

    /// Opens an in-memory database (used for `--dry-run` when no DB file exists yet).
    pub fn open_in_memory(
        requested_model: Option<&str>,
        requested_dim: Option<usize>,
    ) -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::init_with_conn(conn, PathBuf::from(":memory:"), requested_model, requested_dim)
    }

    fn init_with_conn(
        conn: Connection,
        path: PathBuf,
        requested_model: Option<&str>,
        requested_dim: Option<usize>,
    ) -> Result<Self> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA synchronous = NORMAL;",
        )?;
        conn.execute_batch(SCHEMA_SQL)?;

        let existing_model = read_meta(&conn, "model")?;
        let existing_dim = read_meta(&conn, "dimensions")?
            .map(|s| {
                s.parse::<usize>().map_err(|_| {
                    GemseekError::InvalidConfig(format!("Corrupt dimensions metadata `{s}`"))
                })
            })
            .transpose()?;

        let req_model_norm = requested_model.map(normalize_model_name).transpose()?;
        let req_dim_valid = requested_dim.map(validate_dimensions).transpose()?;

        let (model, dimensions) = match (existing_model, existing_dim) {
            (Some(db_model), Some(db_dim)) => {
                let eff_req_model = req_model_norm.unwrap_or_else(|| db_model.clone());
                let eff_req_dim = req_dim_valid.unwrap_or(db_dim);
                if eff_req_model != db_model || eff_req_dim != db_dim {
                    return Err(GemseekError::ModelMismatch {
                        db_model,
                        db_dim,
                        requested_model: eff_req_model,
                        requested_dim: eff_req_dim,
                    });
                }
                (db_model, db_dim)
            }
            _ => {
                let m = req_model_norm.unwrap_or_else(|| DEFAULT_MODEL.to_string());
                let d = req_dim_valid.unwrap_or(DEFAULT_DIMENSIONS);
                set_meta(&conn, "schema_version", "1")?;
                set_meta(&conn, "model", &m)?;
                set_meta(&conn, "dimensions", &d.to_string())?;
                conn.execute(
                    "INSERT OR IGNORE INTO meta(key, value) VALUES ('total_tokens', '0')",
                    [],
                )?;
                (m, d)
            }
        };

        Ok(Self {
            conn,
            path,
            model,
            dimensions,
        })
    }

    /// Opens an existing database without creating a new file on disk if absent.
    pub fn open_existing(
        path: &Path,
        requested_model: Option<&str>,
        requested_dim: Option<usize>,
    ) -> Result<Self> {
        if !path.exists() {
            return Err(GemseekError::InvalidConfig(format!(
                "Index database not found at `{}`. Run `gemseek index <path>` first.",
                path.display()
            )));
        }
        Self::open(path, requested_model, requested_dim)
    }

    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn dimensions(&self) -> usize {
        self.dimensions
    }

    pub fn get_file_record(&self, abs_path: &str) -> Result<Option<FileRecord>> {
        let row = self
            .conn
            .query_row(
                "SELECT id, path, rel_path, root_path, size_bytes, mtime_ns, content_hash
                 FROM files WHERE path = ?1",
                params![abs_path],
                |r| {
                    Ok(FileRecord {
                        id: r.get(0)?,
                        path: r.get(1)?,
                        rel_path: r.get(2)?,
                        root_path: r.get(3)?,
                        size_bytes: r.get::<_, i64>(4)?.max(0) as u64,
                        mtime_ns: r.get(5)?,
                        content_hash: r.get(6)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    pub fn touch_file_metadata(
        &mut self,
        file_id: i64,
        rel_path: &str,
        root_path: &str,
        mtime_ns: i64,
        rel_changed: bool,
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE files SET rel_path = ?1, root_path = ?2, mtime_ns = ?3, indexed_at = ?4 WHERE id = ?5",
            params![rel_path, root_path, mtime_ns, unix_now_secs(), file_id],
        )?;
        if rel_changed {
            tx.execute(
                "UPDATE chunks_fts SET rel_path = ?1 WHERE rowid IN (SELECT id FROM chunks WHERE file_id = ?2)",
                params![rel_path, file_id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn has_chunk_hash(&self, chunk_hash: &str) -> Result<bool> {
        let exists: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1 FROM chunks WHERE chunk_hash = ?1 LIMIT 1",
                params![chunk_hash],
                |r| r.get(0),
            )
            .optional()?;
        Ok(exists.is_some())
    }

    pub fn find_embedding_by_hash(&self, chunk_hash: &str) -> Result<Option<Vec<f32>>> {
        let blob: Option<Vec<u8>> = self
            .conn
            .query_row(
                "SELECT embedding FROM chunks WHERE chunk_hash = ?1 LIMIT 1",
                params![chunk_hash],
                |r| r.get(0),
            )
            .optional()?;
        Ok(blob.and_then(|b| blob_to_f32_vec(&b, self.dimensions)))
    }

    /// Inserts or replaces a file and all of its chunks + FTS5 entries atomically.
    pub fn upsert_file_chunks(
        &mut self,
        file: &DiscoveredFile,
        content_hash: &str,
        chunks: &[(ChunkDraft, Vec<f32>)],
    ) -> Result<()> {
        let abs_path = file.abs_path.to_string_lossy().to_string();
        let now = unix_now_secs();
        let tx = self.conn.transaction()?;

        let existing_id: Option<i64> = tx
            .query_row(
                "SELECT id FROM files WHERE path = ?1",
                params![abs_path],
                |r| r.get(0),
            )
            .optional()?;

        let file_id = if let Some(id) = existing_id {
            tx.execute(
                "UPDATE files
                 SET rel_path = ?1, root_path = ?2, kind = ?3, ext = ?4,
                     size_bytes = ?5, mtime_ns = ?6, content_hash = ?7, indexed_at = ?8
                 WHERE id = ?9",
                params![
                    file.rel_path,
                    file.root_path,
                    file.kind.as_str(),
                    file.ext,
                    file.size_bytes as i64,
                    file.mtime_ns,
                    content_hash,
                    now,
                    id,
                ],
            )?;
            tx.execute("DELETE FROM chunks WHERE file_id = ?1", params![id])?;
            id
        } else {
            tx.execute(
                "INSERT INTO files (path, rel_path, root_path, kind, ext, size_bytes, mtime_ns, content_hash, indexed_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    abs_path,
                    file.rel_path,
                    file.root_path,
                    file.kind.as_str(),
                    file.ext,
                    file.size_bytes as i64,
                    file.mtime_ns,
                    content_hash,
                    now,
                ],
            )?;
            tx.last_insert_rowid()
        };

        {
            let mut insert_chunk = tx.prepare(
                "INSERT INTO chunks
                 (file_id, chunk_index, chunk_hash, locator, line_start, line_end, page_start, page_end, content, embedding)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            )?;
            let mut insert_fts = tx.prepare(
                "INSERT INTO chunks_fts(rowid, rel_path, content) VALUES (?1, ?2, ?3)",
            )?;

            for (draft, vec) in chunks {
                let blob = f32_slice_to_blob(vec);
                insert_chunk.execute(params![
                    file_id,
                    draft.chunk_index as i64,
                    draft.chunk_hash,
                    draft.locator,
                    draft.line_start.map(|v| v as i64),
                    draft.line_end.map(|v| v as i64),
                    draft.page_start.map(|v| v as i64),
                    draft.page_end.map(|v| v as i64),
                    draft.fts_content,
                    blob,
                ])?;
                let chunk_id = tx.last_insert_rowid();
                insert_fts.execute(params![chunk_id, file.rel_path, draft.fts_content])?;
            }
        }

        tx.commit()?;
        Ok(())
    }

    pub fn record_root(&self, root_path: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO roots(path, last_indexed_at) VALUES (?1, ?2)
             ON CONFLICT(path) DO UPDATE SET last_indexed_at = excluded.last_indexed_at",
            params![root_path, unix_now_secs()],
        )?;
        Ok(())
    }

    pub fn add_tokens(&self, tokens: u64) -> Result<()> {
        if tokens == 0 {
            return Ok(());
        }
        let current = read_meta(&self.conn, "total_tokens")?
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        set_meta(
            &self.conn,
            "total_tokens",
            &(current.saturating_add(tokens)).to_string(),
        )
    }

    /// Removes files under `root_path` that were not observed in `seen_paths`.
    pub fn prune_root(&mut self, root_path: &str, seen_paths: &HashSet<String>) -> Result<usize> {
        let tx = self.conn.transaction()?;
        let mut to_delete = Vec::new();
        {
            let mut stmt = tx.prepare("SELECT id, path FROM files WHERE root_path = ?1")?;
            let rows = stmt.query_map(params![root_path], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (id, path) = row?;
                if !seen_paths.contains(&path) {
                    to_delete.push(id);
                }
            }
        }

        let deleted = to_delete.len();
        if !to_delete.is_empty() {
            let mut del_stmt = tx.prepare("DELETE FROM files WHERE id = ?1")?;
            for id in to_delete {
                del_stmt.execute(params![id])?;
            }
        }
        tx.commit()?;
        Ok(deleted)
    }

    /// Removes indexed files matching any of `paths` (exact file or directory subtree), or all rows.
    pub fn remove_paths(&mut self, paths: &[PathBuf], all: bool, vacuum: bool) -> Result<usize> {
        let tx = self.conn.transaction()?;
        let removed = if all {
            let count: usize = tx
                .query_row("SELECT COUNT(*) FROM files", [], |r| r.get::<_, i64>(0))?
                .max(0) as usize;
            tx.execute("DELETE FROM files", [])?;
            tx.execute("DELETE FROM roots", [])?;
            set_meta(&tx, "total_tokens", "0")?;
            count
        } else {
            let mut total_deleted = 0usize;
            for p in paths {
                let resolved = normalize_user_path(p);
                let escaped = escape_like_prefix(&resolved);
                let sep_pattern = format!("{escaped}/%");
                let changed = tx.execute(
                    "DELETE FROM files WHERE path = ?1 OR path LIKE ?2 ESCAPE '\\'",
                    params![resolved, sep_pattern],
                )?;
                tx.execute(
                    "DELETE FROM roots WHERE path = ?1 OR path LIKE ?2 ESCAPE '\\'",
                    params![resolved, sep_pattern],
                )?;
                total_deleted += changed;
            }
            total_deleted
        };
        tx.commit()?;

        if vacuum {
            self.conn.execute_batch("VACUUM;")?;
        }
        Ok(removed)
    }

    /// Generates an aggregate status report for this database.
    pub fn status_report(
        &self,
        api_key_source: KeySource,
        api_key_masked: Option<String>,
    ) -> Result<StatusReport> {
        let db_size_bytes = fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
        let total_tokens = read_meta(&self.conn, "total_tokens")?
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);

        let mut roots = Vec::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT r.path, r.last_indexed_at, COUNT(f.id)
                 FROM roots r
                 LEFT JOIN files f ON f.root_path = r.path
                 GROUP BY r.path, r.last_indexed_at
                 ORDER BY r.last_indexed_at DESC",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok(RootStatus {
                    path: r.get(0)?,
                    last_indexed_at: r.get(1)?,
                    file_count: r.get::<_, i64>(2)?.max(0) as usize,
                })
            })?;
            for row in rows {
                roots.push(row?);
            }
        }

        let mut files_by_kind = BTreeMap::new();
        {
            let mut stmt = self
                .conn
                .prepare("SELECT kind, COUNT(*) FROM files GROUP BY kind")?;
            let rows = stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?.max(0) as usize))
            })?;
            for row in rows {
                let (kind_str, count) = row?;
                if let Ok(kind) = kind_str.parse::<FileKind>() {
                    files_by_kind.insert(kind, count);
                }
            }
        }

        let mut chunks_by_kind = BTreeMap::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT f.kind, COUNT(c.id)
                 FROM chunks c
                 JOIN files f ON f.id = c.file_id
                 GROUP BY f.kind",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?.max(0) as usize))
            })?;
            for row in rows {
                let (kind_str, count) = row?;
                if let Ok(kind) = kind_str.parse::<FileKind>() {
                    chunks_by_kind.insert(kind, count);
                }
            }
        }

        Ok(StatusReport {
            db_path: self.path.to_string_lossy().to_string(),
            db_size_bytes,
            model: self.model.clone(),
            dimensions: self.dimensions,
            total_tokens,
            roots,
            files_by_kind,
            chunks_by_kind,
            api_key_source,
            api_key_masked,
        })
    }
}

/// Builds a status report even when the database file does not yet exist.
pub fn status_report_or_empty(
    db_path: &Path,
    requested_model: Option<&str>,
    requested_dim: Option<usize>,
    api_key_source: KeySource,
    api_key_masked: Option<String>,
) -> Result<StatusReport> {
    if !db_path.exists() {
        let model = requested_model
            .map(normalize_model_name)
            .transpose()?
            .unwrap_or_else(|| DEFAULT_MODEL.to_string());
        let dimensions = requested_dim
            .map(validate_dimensions)
            .transpose()?
            .unwrap_or(DEFAULT_DIMENSIONS);
        return Ok(StatusReport {
            db_path: db_path.to_string_lossy().to_string(),
            db_size_bytes: 0,
            model,
            dimensions,
            total_tokens: 0,
            roots: Vec::new(),
            files_by_kind: BTreeMap::new(),
            chunks_by_kind: BTreeMap::new(),
            api_key_source,
            api_key_masked,
        });
    }

    let db = Db::open_existing(db_path, requested_model, requested_dim)?;
    db.status_report(api_key_source, api_key_masked)
}

pub fn f32_slice_to_blob(vec: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(vec.len() * 4);
    for &v in vec {
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    bytes
}

pub fn blob_to_f32_vec(blob: &[u8], expected_dim: usize) -> Option<Vec<f32>> {
    if blob.len() != expected_dim * 4 {
        return None;
    }
    let mut out = Vec::with_capacity(expected_dim);
    for &chunk in blob.as_chunks::<4>().0 {
        out.push(f32::from_le_bytes(chunk));
    }
    Some(out)
}

pub fn dot_product_blob(query: &[f32], blob: &[u8]) -> f32 {
    if blob.len() != query.len() * 4 {
        return 0.0;
    }
    let mut sum = 0.0f32;
    for (&q, &chunk) in query.iter().zip(blob.as_chunks::<4>().0) {
        let val = f32::from_le_bytes(chunk);
        sum += q * val;
    }
    sum
}

pub fn escape_like_prefix(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

fn normalize_user_path(path: &Path) -> String {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon.to_string_lossy().to_string();
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    abs.to_string_lossy()
        .trim_end_matches(['/', '\\'])
        .to_string()
}

fn read_meta(conn: &Connection, key: &str) -> Result<Option<String>> {
    let val = conn
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            params![key],
            |r| r.get(0),
        )
        .optional()?;
    Ok(val)
}

fn set_meta(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO meta(key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs().min(i64::MAX as u64) as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ChunkPayload;
    use tempfile::TempDir;

    fn sample_file(path: &Path, rel: &str, root: &str) -> DiscoveredFile {
        DiscoveredFile {
            abs_path: path.to_path_buf(),
            rel_path: rel.to_string(),
            root_path: root.to_string(),
            kind: FileKind::Text,
            ext: "txt".to_string(),
            size_bytes: 12,
            mtime_ns: 100,
        }
    }

    fn sample_chunk(hash: &str, text: &str) -> ChunkDraft {
        ChunkDraft {
            chunk_index: 0,
            chunk_hash: hash.to_string(),
            locator: "L1".to_string(),
            line_start: Some(1),
            line_end: Some(1),
            page_start: None,
            page_end: None,
            fts_content: text.to_string(),
            payload: ChunkPayload::Text(text.to_string()),
            estimated_tokens: 3,
            estimated_visual_tokens: 0,
        }
    }

    #[test]
    fn model_and_dimension_adoption_and_mismatch() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("idx.db");

        let db = Db::open(&db_path, Some("gemini-embedding-2"), Some(1536)).unwrap();
        assert_eq!(db.model(), "gemini-embedding-2");
        assert_eq!(db.dimensions(), 1536);
        drop(db);

        // Auto-adopts stored model & dim when None passed
        let db2 = Db::open(&db_path, None, None).unwrap();
        assert_eq!(db2.model(), "gemini-embedding-2");
        assert_eq!(db2.dimensions(), 1536);
        drop(db2);

        // Errors when conflicting model or dim requested
        let err = Db::open(&db_path, Some("gemini-embedding-2"), Some(768))
            .err()
            .unwrap();
        assert!(matches!(err, GemseekError::ModelMismatch { .. }));

        let err2 = Db::open(&db_path, Some("gemini-embedding-001"), Some(1536))
            .err()
            .unwrap();
        assert!(matches!(err2, GemseekError::ModelMismatch { .. }));
    }

    #[test]
    fn upsert_dedup_and_cascade_delete_clean_fts() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("idx.db");
        assert!(Db::open(&db_path, Some("gemini-embedding-2"), Some(4)).is_err());

        let mut db = Db::open(&db_path, Some("gemini-embedding-2"), Some(128)).unwrap();
        let fpath = dir.path().join("a.txt");
        let file = sample_file(&fpath, "a.txt", &dir.path().to_string_lossy());
        let mut vec = vec![0.0f32; 128];
        vec[0] = 1.0;

        let chunk = sample_chunk("hash_a", "sourdough starter fermentation");
        db.upsert_file_chunks(&file, "filehash_a", &[(chunk, vec.clone())])
            .unwrap();

        let reused = db.find_embedding_by_hash("hash_a").unwrap().unwrap();
        assert!((reused[0] - 1.0).abs() < 1e-6);

        let fts_count: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM chunks_fts WHERE chunks_fts MATCH '\"sourdough\"'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(fts_count, 1);

        let pruned = db.prune_root(&file.root_path, &HashSet::new()).unwrap();
        assert_eq!(pruned, 1);

        let fts_after: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM chunks_fts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fts_after, 0);
    }
}
