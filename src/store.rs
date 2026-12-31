use std::collections::HashSet;
use std::collections::VecDeque;
use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::ErrorKind;
use std::path::Path;

use anyhow::Context;
use anyhow::Result;
use rusqlite::Connection;
use rusqlite::ErrorCode;
use rusqlite::OptionalExtension;
use rusqlite::params;
use rusqlite::params_from_iter;

use crate::model::Artifact;
use crate::model::Baseline;
use crate::model::Edge;
use crate::model::NodeRecord;
use crate::model::NodeState;
use crate::model::SCHEMA_VERSION;
use crate::model::SEMANTICS_VERSION;
use crate::model::Stats;
use crate::model::Value;

const SQL_CHUNK_SIZE: usize = 500;
const SQLITE_CACHE_KB: i64 = -16384;
const SQLITE_BUSY_TIMEOUT_MS: u32 = 30_000;

/// Local SQLite dependency graph backed by a single `BEGIN IMMEDIATE` transaction per command.
pub struct GraphStore {
    conn: Connection,
    pub next_rev: u64,
    pub run_id: u64,
    pub baseline: Baseline,
    pub cold_start: bool,
    pub rehomed: bool,
    tx_open: bool,
    dirty: bool,
    // Keep the advisory lock after `conn` so it outlives DB drop/recovery and transaction cleanup.
    _lock_file: File,
}

impl GraphStore {
    /// Opens an existing compatible snapshot (even if copied to another path) or starts cold.
    pub fn open(db_path: &Path, repo_root: &str) -> Result<Self> {
        let parent = db_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)
            .with_context(|| format!("create state dir {}", parent.display()))?;
        let lock_file = lock_state(parent)?;
        let opened = match try_open_db(db_path, repo_root) {
            Ok(state) => state,
            Err(err) if is_sqlite_corruption(&err) => {
                remove_corrupt_db_files(db_path)?;
                open_fresh_db(db_path, repo_root)?
            }
            Err(err) => return Err(err),
        };
        Ok(Self {
            conn: opened.conn,
            next_rev: opened.next_rev,
            run_id: opened.run_id,
            baseline: opened.baseline,
            cold_start: opened.cold_start,
            rehomed: opened.rehomed,
            tx_open: true,
            dirty: opened.dirty,
            _lock_file: lock_file,
        })
    }

    /// Loads a node record directly from the active transaction, counting reads.
    pub fn get_node(&self, key: &str, stats: &mut Stats) -> Result<Option<NodeRecord>> {
        stats.nodes_read += 1;
        let row = self
            .conn
            .query_row(
                "SELECT kind, state, value_rev, value_json, error_text, updated_run_id FROM nodes WHERE node_key = ?1",
                params![key],
                |r| {
                    Ok(StoredNodeRow {
                        kind: r.get(0)?,
                        state: r.get(1)?,
                        value_rev: r.get(2)?,
                        value_json: r.get(3)?,
                        error: r.get(4)?,
                        updated_run_id: r.get(5)?,
                    })
                },
            )
            .optional()?;
        let Some(row) = row else {
            return Ok(None);
        };
        let state = NodeState::from_str(&row.state).unwrap_or(NodeState::Suspect);
        let value = match row.value_json {
            Some(raw) => Some(
                serde_json::from_str::<Value>(&raw)
                    .with_context(|| format!("decode node value for {key}"))?,
            ),
            None => None,
        };
        Ok(Some(NodeRecord {
            key: key.to_string(),
            kind: row.kind,
            state,
            value_rev: row.value_rev as u64,
            value,
            error: row.error,
            updated_run_id: row.updated_run_id as u64,
        }))
    }

    /// Returns ordered forward edges (`node_key -> dep_key`) for a consumer node.
    pub fn get_forward_edges(&self, node_key: &str, stats: &mut Stats) -> Result<Vec<Edge>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT dep_key, ordinal, observed_rev FROM edges WHERE node_key = ?1 ORDER BY ordinal",
        )?;
        let rows = stmt.query_map(params![node_key], |r| {
            Ok(Edge {
                dep_key: r.get(0)?,
                ordinal: r.get::<_, i64>(1)? as usize,
                observed_rev: r.get::<_, i64>(2)? as u64,
            })
        })?;
        let mut edges = Vec::new();
        for row in rows {
            edges.push(row?);
            stats.forward_edges_read += 1;
        }
        Ok(edges)
    }

    /// Lists all persisted node keys of a given `kind`.
    pub fn list_keys_by_kind(&self, kind: &str, stats: &mut Stats) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT node_key FROM nodes WHERE kind = ?1 ORDER BY node_key")?;
        let rows = stmt.query_map(params![kind], |r| r.get::<_, String>(0))?;
        let mut keys = Vec::new();
        for row in rows {
            keys.push(row?);
            stats.nodes_read += 1;
        }
        Ok(keys)
    }

    /// Allocates a monotonically increasing value revision.
    pub fn alloc_rev(&mut self) -> u64 {
        let rev = self.next_rev;
        self.next_rev += 1;
        self.dirty = true;
        rev
    }

    /// Writes a node and optional forward edge replacement inside the active transaction.
    pub fn put_node(
        &mut self,
        record: NodeRecord,
        edges: Option<Vec<Edge>>,
        stats: &mut Stats,
    ) -> Result<()> {
        let value_json = match &record.value {
            Some(val) => Some(serde_json::to_string(val)?),
            None => None,
        };
        self.conn.execute(
            "INSERT INTO nodes (node_key, kind, state, value_rev, value_json, error_text, updated_run_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(node_key) DO UPDATE SET
               kind = excluded.kind,
               state = excluded.state,
               value_rev = excluded.value_rev,
               value_json = excluded.value_json,
               error_text = excluded.error_text,
               updated_run_id = excluded.updated_run_id",
            params![
                record.key,
                record.kind,
                record.state.as_str(),
                record.value_rev as i64,
                value_json,
                record.error,
                record.updated_run_id as i64,
            ],
        )?;
        if let Some(edge_list) = edges {
            self.conn
                .execute("DELETE FROM edges WHERE node_key = ?1", params![record.key])?;
            for edge in edge_list {
                self.conn.execute(
                    "INSERT INTO edges (node_key, ordinal, dep_key, observed_rev) VALUES (?1, ?2, ?3, ?4)",
                    params![
                        record.key,
                        edge.ordinal as i64,
                        edge.dep_key,
                        edge.observed_rev as i64,
                    ],
                )?;
            }
        }
        stats.nodes_written += 1;
        self.dirty = true;
        Ok(())
    }

    /// Updates baseline metadata to be saved when the transaction commits.
    pub fn set_baseline(&mut self, baseline: Baseline) {
        if self.baseline != baseline {
            self.dirty = true;
        }
        self.baseline = baseline;
    }

    /// Iteratively marks downstream dependents of `seed_keys` as `Suspect` via bulk SQL.
    pub fn mark_downstream_suspect(
        &mut self,
        seed_keys: &[String],
        stats: &mut Stats,
    ) -> Result<u64> {
        if seed_keys.is_empty() {
            return Ok(0);
        }
        let mut visited: HashSet<String> = HashSet::new();
        let mut frontier: VecDeque<String> = VecDeque::new();
        for key in seed_keys {
            if visited.insert(key.clone()) {
                frontier.push_back(key.clone());
            }
        }
        let mut all_affected: Vec<String> = Vec::new();
        while !frontier.is_empty() {
            let mut batch = Vec::with_capacity(SQL_CHUNK_SIZE.min(frontier.len()));
            while batch.len() < SQL_CHUNK_SIZE {
                let Some(next) = frontier.pop_front() else {
                    break;
                };
                batch.push(next);
            }
            let placeholders = sql_placeholders(batch.len());
            let sql =
                format!("SELECT DISTINCT node_key FROM edges WHERE dep_key IN ({placeholders})");
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(batch.iter()), |r| r.get::<_, String>(0))?;
            for row in rows {
                let dependent = row?;
                stats.reverse_edges_read += 1;
                if visited.insert(dependent.clone()) {
                    frontier.push_back(dependent.clone());
                    all_affected.push(dependent);
                }
            }
        }
        if all_affected.is_empty() {
            return Ok(0);
        }
        let mut marked = 0u64;
        for chunk in all_affected.chunks(SQL_CHUNK_SIZE) {
            let placeholders = sql_placeholders(chunk.len());
            let sql = format!(
                "UPDATE nodes SET state = 'suspect' WHERE state != 'suspect' AND node_key IN ({placeholders})"
            );
            let changed = self.conn.execute(&sql, params_from_iter(chunk.iter()))?;
            marked += changed as u64;
        }
        stats.nodes_marked_suspect += marked;
        if marked > 0 {
            self.dirty = true;
        }
        Ok(marked)
    }

    /// An action may match an older input revision, not just the current graph value.
    pub fn action_outputs(&self, digest: &str) -> Result<Option<Vec<Artifact>>> {
        let row: Option<String> = self
            .conn
            .query_row(
                "SELECT outputs FROM action_results WHERE digest = ?1",
                [digest],
                |row| row.get(0),
            )
            .optional()?;
        Ok(row.and_then(|json| serde_json::from_str(&json).ok()))
    }

    pub fn record_action(&mut self, digest: &str, outputs: &[Artifact]) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO action_results(digest, outputs) VALUES (?1, ?2)",
            params![digest, serde_json::to_string(outputs)?],
        )?;
        self.dirty = true;
        Ok(())
    }

    /// Commits the single transaction if anything changed; otherwise rolls back cleanly.
    pub fn commit(&mut self, stats: &mut Stats) -> Result<bool> {
        if !self.tx_open {
            return Ok(false);
        }
        if !self.dirty {
            self.conn.execute_batch("ROLLBACK;")?;
            self.tx_open = false;
            return Ok(false);
        }
        write_meta(&self.conn, "repo_root", &self.baseline.repo_root)?;
        write_meta(&self.conn, "next_rev", &self.next_rev.to_string())?;
        write_meta(&self.conn, "next_run_id", &(self.run_id + 1).to_string())?;
        write_meta(
            &self.conn,
            "baseline_json",
            &serde_json::to_string(&self.baseline)?,
        )?;
        write_meta(&self.conn, "checkpoint_complete", "1")?;
        self.conn.execute_batch("COMMIT;")?;
        self.tx_open = false;
        self.dirty = false;
        stats.checkpoint_written = true;
        Ok(true)
    }
}

impl Drop for GraphStore {
    fn drop(&mut self) {
        if self.tx_open {
            let _ = self.conn.execute_batch("ROLLBACK;");
            self.tx_open = false;
        }
    }
}

struct OpenedDb {
    conn: Connection,
    next_rev: u64,
    run_id: u64,
    baseline: Baseline,
    cold_start: bool,
    rehomed: bool,
    dirty: bool,
}

pub(crate) fn lock_state(dir: &Path) -> Result<File> {
    let path = dir.join("graph.lock");
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("open graph lock {}", path.display()))?;
    file.lock()
        .with_context(|| format!("lock {}", path.display()))?;
    Ok(file)
}

fn try_open_db(db_path: &Path, repo_root: &str) -> Result<OpenedDb> {
    let conn = Connection::open(db_path).with_context(|| format!("open {}", db_path.display()))?;
    configure_connection(&conn)?;
    conn.execute_batch("BEGIN IMMEDIATE;")?;
    if !has_compatible_schema(&conn)? {
        reset_schema(&conn, repo_root)?;
        return Ok(OpenedDb {
            conn,
            next_rev: 1,
            run_id: 1,
            baseline: Baseline {
                repo_root: repo_root.to_string(),
                ..Baseline::default()
            },
            cold_start: true,
            rehomed: false,
            dirty: true,
        });
    }
    let next_rev = read_meta_u64(&conn, "next_rev")?.unwrap_or(1);
    let run_id = read_meta_u64(&conn, "next_run_id")?.unwrap_or(1);
    let saved_root = read_meta(&conn, "repo_root")?.unwrap_or_default();
    let rehomed = saved_root != repo_root;
    let baseline = match read_meta(&conn, "baseline_json")? {
        Some(raw) => serde_json::from_str(&raw).unwrap_or_else(|_| Baseline {
            repo_root: repo_root.to_string(),
            ..Baseline::default()
        }),
        None => Baseline {
            repo_root: repo_root.to_string(),
            ..Baseline::default()
        },
    };
    Ok(OpenedDb {
        conn,
        next_rev,
        run_id,
        baseline,
        cold_start: false,
        rehomed,
        dirty: false,
    })
}

fn open_fresh_db(db_path: &Path, repo_root: &str) -> Result<OpenedDb> {
    let conn = Connection::open(db_path).with_context(|| format!("open {}", db_path.display()))?;
    configure_connection(&conn)?;
    conn.execute_batch("BEGIN IMMEDIATE;")?;
    reset_schema(&conn, repo_root)?;
    Ok(OpenedDb {
        conn,
        next_rev: 1,
        run_id: 1,
        baseline: Baseline {
            repo_root: repo_root.to_string(),
            ..Baseline::default()
        },
        cold_start: true,
        rehomed: false,
        dirty: true,
    })
}

fn is_sqlite_corruption(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<rusqlite::Error>(),
            Some(rusqlite::Error::SqliteFailure(ffi, _))
                if matches!(ffi.code, ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
        )
    })
}

fn remove_corrupt_db_files(db_path: &Path) -> Result<()> {
    let base = db_path.as_os_str().to_string_lossy();
    let candidates = [
        db_path.to_path_buf(),
        std::path::PathBuf::from(format!("{base}-journal")),
        std::path::PathBuf::from(format!("{base}-wal")),
        std::path::PathBuf::from(format!("{base}-shm")),
    ];
    for candidate in candidates {
        match fs::remove_file(&candidate) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).with_context(|| format!("remove corrupt {}", candidate.display()));
            }
        }
    }
    Ok(())
}

fn configure_connection(conn: &Connection) -> Result<()> {
    conn.busy_timeout(std::time::Duration::from_millis(
        SQLITE_BUSY_TIMEOUT_MS as u64,
    ))?;
    conn.execute_batch(&format!(
        "PRAGMA journal_mode = DELETE;
         PRAGMA synchronous = FULL;
         PRAGMA cache_size = {SQLITE_CACHE_KB};
         PRAGMA foreign_keys = OFF;"
    ))?;
    Ok(())
}

pub(crate) fn has_compatible_schema(conn: &Connection) -> Result<bool> {
    let tables: u32 = conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name IN ('meta','nodes','edges','action_results')",
        [],
        |row| row.get(0),
    )?;
    if tables != 4 {
        return Ok(false);
    }
    // Check column names without scanning graph rows. I/O errors still propagate.
    for (table, expected) in [
        ("meta", "key,value"),
        (
            "nodes",
            "node_key,kind,state,value_rev,value_json,error_text,updated_run_id",
        ),
        ("edges", "node_key,ordinal,dep_key,observed_rev"),
        ("action_results", "digest,outputs"),
    ] {
        let actual: String = conn.query_row(
            "SELECT group_concat(name, ',' ORDER BY cid) FROM pragma_table_info(?1)",
            [table],
            |row| row.get(0),
        )?;
        if actual != expected {
            return Ok(false);
        }
    }
    let schema_ok = read_meta_u64(conn, "schema_version")? == Some(SCHEMA_VERSION as u64);
    let semantics_ok = read_meta_u64(conn, "semantics_version")? == Some(SEMANTICS_VERSION as u64);
    let complete_ok = read_meta(conn, "checkpoint_complete")?.as_deref() == Some("1");
    Ok(schema_ok
        && semantics_ok
        && complete_ok
        && read_meta_u64(conn, "next_rev")?.is_some_and(|n| n > 0)
        && read_meta_u64(conn, "next_run_id")?.is_some_and(|n| n > 0)
        && read_meta(conn, "baseline_json")?.is_some())
}

fn reset_schema(conn: &Connection, repo_root: &str) -> Result<()> {
    conn.execute_batch(
        "DROP TABLE IF EXISTS action_results;
         DROP TABLE IF EXISTS edges;
         DROP TABLE IF EXISTS nodes;
         DROP TABLE IF EXISTS meta;
         CREATE TABLE meta (
             key TEXT PRIMARY KEY,
             value TEXT NOT NULL
         );
         CREATE TABLE action_results (
             digest TEXT PRIMARY KEY,
             outputs TEXT NOT NULL
         ) WITHOUT ROWID;
         CREATE TABLE nodes (
             node_key TEXT PRIMARY KEY,
             kind TEXT NOT NULL,
             state TEXT NOT NULL,
             value_rev INTEGER NOT NULL,
             value_json TEXT,
             error_text TEXT,
             updated_run_id INTEGER NOT NULL
         );
         CREATE TABLE edges (
             node_key TEXT NOT NULL,
             ordinal INTEGER NOT NULL,
             dep_key TEXT NOT NULL,
             observed_rev INTEGER NOT NULL,
             PRIMARY KEY (node_key, ordinal)
         );
         CREATE INDEX idx_edges_dep ON edges(dep_key, node_key);
         CREATE INDEX idx_nodes_kind ON nodes(kind);
         CREATE INDEX idx_nodes_state ON nodes(state);",
    )?;
    write_meta(conn, "schema_version", &SCHEMA_VERSION.to_string())?;
    write_meta(conn, "semantics_version", &SEMANTICS_VERSION.to_string())?;
    write_meta(conn, "repo_root", repo_root)?;
    write_meta(conn, "next_rev", "1")?;
    write_meta(conn, "next_run_id", "1")?;
    write_meta(conn, "checkpoint_complete", "0")?;
    Ok(())
}

fn read_meta(conn: &Connection, key: &str) -> Result<Option<String>> {
    conn.query_row("SELECT value FROM meta WHERE key = ?1", params![key], |r| {
        r.get(0)
    })
    .optional()
    .map_err(Into::into)
}

fn read_meta_u64(conn: &Connection, key: &str) -> Result<Option<u64>> {
    Ok(read_meta(conn, key)?.and_then(|v| v.parse::<u64>().ok()))
}

fn write_meta(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

fn sql_placeholders(count: usize) -> String {
    let mut out = String::with_capacity(count * 2);
    for idx in 0..count {
        if idx > 0 {
            out.push(',');
        }
        out.push('?');
    }
    out
}

struct StoredNodeRow {
    kind: String,
    state: String,
    value_rev: i64,
    value_json: Option<String>,
    error: Option<String>,
    updated_run_id: i64,
}

#[cfg(test)]
#[path = "../tests/unit_store.rs"]
mod tests;
