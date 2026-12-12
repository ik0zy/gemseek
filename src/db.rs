use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};

use crate::config::{DEFAULT_DIMENSIONS, DEFAULT_MODEL, normalize_model_name, validate_dimensions};
use crate::error::{GemseekError, Result};
use crate::ignore::DiscoveredFile;
use crate::rate_limit::pacific_date_string;
use crate::types::{ChunkDraft, FileKind, KeySource, RootStatus, StatusReport, WatchRootConfig};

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
    time_start_secs INTEGER,
    time_end_secs INTEGER,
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

CREATE TABLE IF NOT EXISTS pending_embeddings (
    chunk_hash TEXT PRIMARY KEY,
    embedding  BLOB NOT NULL,
    tokens     INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS watch_roots (
    path            TEXT PRIMARY KEY,
    pdf_pages       INTEGER NOT NULL DEFAULT 1,
    kinds_json      TEXT NOT NULL,
    max_file_bytes  INTEGER NOT NULL,
    max_media_bytes INTEGER NOT NULL DEFAULT 2147483648,
    audio_secs      INTEGER NOT NULL DEFAULT 120,
    video_secs      INTEGER NOT NULL DEFAULT 60,
    video_audio     INTEGER NOT NULL DEFAULT 1,
    visual_docs     INTEGER NOT NULL DEFAULT 0,
    no_ignore       INTEGER NOT NULL DEFAULT 0,
    hidden          INTEGER NOT NULL DEFAULT 0,
    include_secrets INTEGER NOT NULL DEFAULT 0,
    prune           INTEGER NOT NULL DEFAULT 1,
    added_at        INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS daemon_state (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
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
        Self::init_with_conn(
            conn,
            PathBuf::from(":memory:"),
            requested_model,
            requested_dim,
        )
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
        migrate_schema(&conn)?;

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
        if exists.is_some() {
            return Ok(true);
        }
        let pending_exists: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1 FROM pending_embeddings WHERE chunk_hash = ?1 LIMIT 1",
                params![chunk_hash],
                |r| r.get(0),
            )
            .optional()?;
        Ok(pending_exists.is_some())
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
        if let Some(vec) = blob.and_then(|b| blob_to_f32_vec(&b, self.dimensions)) {
            return Ok(Some(vec));
        }
        let pending_blob: Option<Vec<u8>> = self
            .conn
            .query_row(
                "SELECT embedding FROM pending_embeddings WHERE chunk_hash = ?1 LIMIT 1",
                params![chunk_hash],
                |r| r.get(0),
            )
            .optional()?;
        Ok(pending_blob.and_then(|b| blob_to_f32_vec(&b, self.dimensions)))
    }

    /// Saves a single completed chunk embedding so partial progress survives rate limits or restarts.
    pub fn save_pending_embedding(&self, chunk_hash: &str, vec: &[f32], tokens: u64) -> Result<()> {
        let blob = f32_slice_to_blob(vec);
        self.conn.execute(
            "INSERT OR REPLACE INTO pending_embeddings(chunk_hash, embedding, tokens, created_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![chunk_hash, blob, tokens as i64, unix_now_secs()],
        )?;
        Ok(())
    }

    /// Returns a fast lookup map of all indexed files: `path -> (size_bytes, mtime_ns, chunk_count)`.
    pub fn indexed_file_snapshots(&self) -> Result<HashMap<String, (u64, i64, usize)>> {
        let mut stmt = self.conn.prepare(
            "SELECT f.path, f.size_bytes, f.mtime_ns, COUNT(c.id)
             FROM files f
             LEFT JOIN chunks c ON c.file_id = f.id
             GROUP BY f.id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                (
                    r.get::<_, i64>(1)?.max(0) as u64,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?.max(0) as usize,
                ),
            ))
        })?;
        let mut map = HashMap::new();
        for row in rows {
            let (path, meta) = row?;
            map.insert(path, meta);
        }
        Ok(map)
    }

    pub fn pending_embedding_count(&self) -> Result<usize> {
        let count: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM pending_embeddings", [], |r| r.get(0))?;
        Ok(count.max(0) as usize)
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
                 (file_id, chunk_index, chunk_hash, locator, line_start, line_end, page_start, page_end, time_start_secs, time_end_secs, content, embedding)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            )?;
            let mut insert_fts =
                tx.prepare("INSERT INTO chunks_fts(rowid, rel_path, content) VALUES (?1, ?2, ?3)")?;
            let mut del_pending =
                tx.prepare("DELETE FROM pending_embeddings WHERE chunk_hash = ?1")?;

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
                    draft.time_start_secs.map(|v| v as i64),
                    draft.time_end_secs.map(|v| v as i64),
                    draft.fts_content,
                    blob,
                ])?;
                let chunk_id = tx.last_insert_rowid();
                insert_fts.execute(params![chunk_id, file.rel_path, draft.fts_content])?;
                del_pending.execute(params![draft.chunk_hash])?;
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

    pub fn get_daily_calls(&self, pt_date: &str) -> Result<usize> {
        let stored_date = read_meta(&self.conn, "daily_calls_date")?.unwrap_or_default();
        if stored_date != pt_date {
            return Ok(0);
        }
        let count = read_meta(&self.conn, "daily_calls_count")?
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(0);
        Ok(count)
    }

    pub fn increment_daily_calls(&mut self, pt_date: &str, delta: usize) -> Result<usize> {
        if delta == 0 {
            return self.get_daily_calls(pt_date);
        }
        let tx = self.conn.transaction()?;
        let stored_date = read_meta(&tx, "daily_calls_date")?.unwrap_or_default();
        let current = if stored_date == pt_date {
            read_meta(&tx, "daily_calls_count")?
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(0)
        } else {
            0
        };
        let next = current.saturating_add(delta);
        set_meta(&tx, "daily_calls_date", pt_date)?;
        set_meta(&tx, "daily_calls_count", &next.to_string())?;
        tx.commit()?;
        Ok(next)
    }

    pub fn upsert_watch_root(&self, cfg: &WatchRootConfig) -> Result<()> {
        let kinds_json = serde_json::to_string(&cfg.kinds)?;
        self.conn.execute(
            "INSERT INTO watch_roots(
                path, pdf_pages, kinds_json, max_file_bytes,
                max_media_bytes, audio_secs, video_secs, video_audio, visual_docs,
                no_ignore, hidden, include_secrets, prune, added_at
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
             ON CONFLICT(path) DO UPDATE SET
               pdf_pages = excluded.pdf_pages,
               kinds_json = excluded.kinds_json,
               max_file_bytes = excluded.max_file_bytes,
               max_media_bytes = excluded.max_media_bytes,
               audio_secs = excluded.audio_secs,
               video_secs = excluded.video_secs,
               video_audio = excluded.video_audio,
               visual_docs = excluded.visual_docs,
               no_ignore = excluded.no_ignore,
               hidden = excluded.hidden,
               include_secrets = excluded.include_secrets,
               prune = excluded.prune",
            params![
                cfg.path,
                cfg.pdf_pages as i64,
                kinds_json,
                cfg.max_file_bytes as i64,
                cfg.max_media_bytes as i64,
                cfg.audio_secs as i64,
                cfg.video_secs as i64,
                i64::from(cfg.video_audio),
                i64::from(cfg.visual_docs),
                i64::from(cfg.no_ignore),
                i64::from(cfg.hidden),
                i64::from(cfg.include_secrets),
                i64::from(cfg.prune),
                cfg.added_at,
            ],
        )?;
        Ok(())
    }

    pub fn list_watch_roots(&self) -> Result<Vec<WatchRootConfig>> {
        let mut stmt = self.conn.prepare(
            "SELECT path, pdf_pages, kinds_json, max_file_bytes,
                    max_media_bytes, audio_secs, video_secs, video_audio, visual_docs,
                    no_ignore, hidden, include_secrets, prune, added_at
             FROM watch_roots
             ORDER BY added_at ASC, path ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            let kinds_json: String = r.get(2)?;
            let kinds: Vec<FileKind> =
                serde_json::from_str(&kinds_json).unwrap_or_else(|_| FileKind::ALL.to_vec());
            Ok(WatchRootConfig {
                path: r.get(0)?,
                pdf_pages: r.get::<_, i64>(1)?.max(1) as usize,
                kinds,
                max_file_bytes: r.get::<_, i64>(3)?.max(1) as u64,
                max_media_bytes: r.get::<_, i64>(4)?.max(0) as u64,
                audio_secs: r.get::<_, i64>(5)?.clamp(10, 180) as usize,
                video_secs: r.get::<_, i64>(6)?.clamp(10, 120) as usize,
                video_audio: r.get::<_, i64>(7)? != 0,
                visual_docs: r.get::<_, i64>(8)? != 0,
                no_ignore: r.get::<_, i64>(9)? != 0,
                hidden: r.get::<_, i64>(10)? != 0,
                include_secrets: r.get::<_, i64>(11)? != 0,
                prune: r.get::<_, i64>(12)? != 0,
                added_at: r.get(13)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn remove_watch_roots(&mut self, paths: &[PathBuf], all: bool) -> Result<usize> {
        let tx = self.conn.transaction()?;
        let removed = if all {
            tx.execute("DELETE FROM watch_roots", [])?
        } else {
            let mut total = 0usize;
            for p in paths {
                let resolved = normalize_user_path(p);
                let escaped = escape_like_prefix(&resolved);
                let sep_pattern = format!("{escaped}/%");
                total += tx.execute(
                    "DELETE FROM watch_roots WHERE path = ?1 OR path LIKE ?2 ESCAPE '\\'",
                    params![resolved, sep_pattern],
                )?;
            }
            total
        };
        tx.commit()?;
        Ok(removed)
    }

    pub fn set_daemon_state(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO daemon_state(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn set_daemon_states(&mut self, pairs: &[(&str, &str)]) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO daemon_state(key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            )?;
            for (k, v) in pairs {
                stmt.execute(params![k, v])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn get_daemon_state(&self, key: &str) -> Result<Option<String>> {
        let val = self
            .conn
            .query_row(
                "SELECT value FROM daemon_state WHERE key = ?1",
                params![key],
                |r| r.get(0),
            )
            .optional()?;
        Ok(val)
    }

    pub fn get_all_daemon_state(&self) -> Result<HashMap<String, String>> {
        let mut stmt = self.conn.prepare("SELECT key, value FROM daemon_state")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        let mut map = HashMap::new();
        for row in rows {
            let (k, v) = row?;
            map.insert(k, v);
        }
        Ok(map)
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
            tx.execute("DELETE FROM pending_embeddings", [])?;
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

        let pending_cached_chunks = self.pending_embedding_count()?;
        let pt_today = pacific_date_string(unix_now_secs());
        let daily_calls_count = self.get_daily_calls(&pt_today)?;
        let watched_roots: usize = self
            .conn
            .query_row("SELECT COUNT(*) FROM watch_roots", [], |r| {
                r.get::<_, i64>(0)
            })?
            .max(0) as usize;

        Ok(StatusReport {
            db_path: self.path.to_string_lossy().to_string(),
            db_size_bytes,
            model: self.model.clone(),
            dimensions: self.dimensions,
            total_tokens,
            pending_cached_chunks,
            daily_calls_date: pt_today,
            daily_calls_count,
            watched_roots,
            roots,
            files_by_kind,
            chunks_by_kind,
            api_key_source,
            api_key_masked,
            detected_tools: crate::config::detect_external_tools(),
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
            pending_cached_chunks: 0,
            daily_calls_date: pacific_date_string(unix_now_secs()),
            daily_calls_count: 0,
            watched_roots: 0,
            roots: Vec::new(),
            files_by_kind: BTreeMap::new(),
            chunks_by_kind: BTreeMap::new(),
            api_key_source,
            api_key_masked,
            detected_tools: crate::config::detect_external_tools(),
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

fn migrate_schema(conn: &Connection) -> Result<()> {
    ensure_column(conn, "chunks", "time_start_secs", "INTEGER")?;
    ensure_column(conn, "chunks", "time_end_secs", "INTEGER")?;
    ensure_column(
        conn,
        "watch_roots",
        "max_media_bytes",
        "INTEGER NOT NULL DEFAULT 2147483648",
    )?;
    ensure_column(
        conn,
        "watch_roots",
        "audio_secs",
        "INTEGER NOT NULL DEFAULT 120",
    )?;
    ensure_column(
        conn,
        "watch_roots",
        "video_secs",
        "INTEGER NOT NULL DEFAULT 60",
    )?;
    ensure_column(
        conn,
        "watch_roots",
        "video_audio",
        "INTEGER NOT NULL DEFAULT 1",
    )?;
    ensure_column(
        conn,
        "watch_roots",
        "visual_docs",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    Ok(())
}

fn ensure_column(conn: &Connection, table: &str, col: &str, col_def: &str) -> Result<()> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let existing: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if !existing.iter().any(|c| c == col) {
        conn.execute(
            &format!("ALTER TABLE {table} ADD COLUMN {col} {col_def}"),
            [],
        )?;
    }
    Ok(())
}

fn read_meta(conn: &Connection, key: &str) -> Result<Option<String>> {
    let val = conn
        .query_row("SELECT value FROM meta WHERE key = ?1", params![key], |r| {
            r.get(0)
        })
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
    use crate::types::{ChunkPayload, TokenEstimate};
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
            time_start_secs: None,
            time_end_secs: None,
            fts_content: text.to_string(),
            payload: ChunkPayload::Text(text.to_string()),
            estimated_tokens: 3,
            token_estimate: TokenEstimate::text_only(3),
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

    #[test]
    fn pending_embeddings_daily_calls_and_watch_roots_roundtrip() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("idx.db");
        let mut db = Db::open(&db_path, Some("gemini-embedding-2"), Some(128)).unwrap();

        let mut vec = vec![0.0f32; 128];
        vec[3] = 1.0;
        db.save_pending_embedding("pending_h1", &vec, 42).unwrap();
        assert!(db.has_chunk_hash("pending_h1").unwrap());
        assert_eq!(db.pending_embedding_count().unwrap(), 1);
        let loaded = db.find_embedding_by_hash("pending_h1").unwrap().unwrap();
        assert!((loaded[3] - 1.0).abs() < 1e-6);

        let fpath = dir.path().join("big.txt");
        let file = sample_file(&fpath, "big.txt", &dir.path().to_string_lossy());
        let chunk = sample_chunk("pending_h1", "part of big file");
        db.upsert_file_chunks(&file, "filehash_big", &[(chunk, vec)])
            .unwrap();
        assert_eq!(db.pending_embedding_count().unwrap(), 0);

        // Daily call tracking & rollover
        assert_eq!(db.get_daily_calls("2026-12-07").unwrap(), 0);
        assert_eq!(db.increment_daily_calls("2026-12-07", 5).unwrap(), 5);
        assert_eq!(db.increment_daily_calls("2026-12-07", 3).unwrap(), 8);
        assert_eq!(db.get_daily_calls("2026-12-08").unwrap(), 0);
        assert_eq!(db.increment_daily_calls("2026-12-08", 2).unwrap(), 2);

        // Watch roots + daemon state
        let watch = WatchRootConfig {
            path: dir.path().to_string_lossy().to_string(),
            pdf_pages: 4,
            kinds: vec![FileKind::Pdf, FileKind::Text],
            max_file_bytes: 1024 * 1024,
            max_media_bytes: 512 * 1024 * 1024,
            audio_secs: 90,
            video_secs: 45,
            video_audio: false,
            visual_docs: true,
            no_ignore: false,
            hidden: false,
            include_secrets: false,
            prune: true,
            added_at: 100,
        };
        db.upsert_watch_root(&watch).unwrap();
        let roots = db.list_watch_roots().unwrap();
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].pdf_pages, 4);
        assert_eq!(roots[0].max_media_bytes, 512 * 1024 * 1024);
        assert_eq!(roots[0].audio_secs, 90);
        assert_eq!(roots[0].video_secs, 45);
        assert!(!roots[0].video_audio);
        assert!(roots[0].visual_docs);

        db.set_daemon_states(&[("state", "idle"), ("rpm_limit", "90")])
            .unwrap();
        let st = db.get_all_daemon_state().unwrap();
        assert_eq!(st.get("state").map(String::as_str), Some("idle"));

        assert_eq!(
            db.remove_watch_roots(&[dir.path().to_path_buf()], false)
                .unwrap(),
            1
        );
        assert!(db.list_watch_roots().unwrap().is_empty());
    }

    #[test]
    fn migrates_v1_schema_additively() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("legacy.db");

        // Create a v1 database without time_start_secs/time_end_secs or media watch_roots columns.
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 INSERT INTO meta VALUES ('schema_version', '1'), ('model', 'gemini-embedding-2'), ('dimensions', '128'), ('total_tokens', '0');
                 CREATE TABLE roots (path TEXT PRIMARY KEY, last_indexed_at INTEGER NOT NULL);
                 CREATE TABLE files (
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
                 CREATE TABLE chunks (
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
                 CREATE VIRTUAL TABLE chunks_fts USING fts5(rel_path, content, tokenize = 'unicode61 tokenchars ''_''');
                 CREATE TABLE watch_roots (
                     path TEXT PRIMARY KEY,
                     pdf_pages INTEGER NOT NULL DEFAULT 1,
                     kinds_json TEXT NOT NULL,
                     max_file_bytes INTEGER NOT NULL,
                     no_ignore INTEGER NOT NULL DEFAULT 0,
                     hidden INTEGER NOT NULL DEFAULT 0,
                     include_secrets INTEGER NOT NULL DEFAULT 0,
                     prune INTEGER NOT NULL DEFAULT 1,
                     added_at INTEGER NOT NULL
                 );
                 INSERT INTO watch_roots VALUES ('/tmp/docs', 2, '[\"pdf\"]', 20971520, 0, 0, 0, 1, 123);",
            )
            .unwrap();
        }

        let db = Db::open(&db_path, None, None).unwrap();
        let roots = db.list_watch_roots().unwrap();
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].path, "/tmp/docs");
        assert_eq!(roots[0].audio_secs, 120);
        assert_eq!(roots[0].video_secs, 60);
        assert!(roots[0].video_audio);
        assert!(!roots[0].visual_docs);

        // Verify time_start_secs / time_end_secs columns exist on chunks
        let count: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM chunks WHERE time_start_secs IS NULL AND time_end_secs IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 0);
    }
}
