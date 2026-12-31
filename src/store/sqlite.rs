use std::collections::BTreeMap;
use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::ErrorKind;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use rusqlite::Connection;
use rusqlite::Error as RusqliteError;
use rusqlite::ErrorCode;
use rusqlite::OpenFlags;
use rusqlite::OptionalExtension;
use rusqlite::params;
use rusqlite::params_from_iter;

use crate::model::ActionResultValue;
use crate::model::Baseline;
use crate::model::Edge;
use crate::model::NodeRecord;
use crate::model::NodeState;
use crate::model::RepoId;
use crate::model::SCHEMA_VERSION;
use crate::model::SEMANTICS_VERSION;
use crate::model::Value;

const SQL_CHUNK_SIZE: usize = 500;
const SQLITE_CACHE_KB: i64 = -32_768;
const SQLITE_BUSY_TIMEOUT_MS: u64 = 30_000;

pub(crate) struct OpenedState {
    pub(crate) next_rev: u64,
    pub(crate) run_id: u64,
    pub(crate) baselines: BTreeMap<RepoId, Baseline>,
    pub(crate) cold_start: bool,
    pub(crate) rehomed: bool,
}

struct StoredNodeRow {
    kind: String,
    state: String,
    value_rev: i64,
    value_json: Option<String>,
    error: Option<String>,
    updated_run_id: i64,
}

/// Acquires an exclusive advisory lock guarding DB open, commit, and snapshot transfer.
pub(crate) fn lock_state(dir: &Path) -> Result<File> {
    fs::create_dir_all(dir).with_context(|| format!("create state dir {}", dir.display()))?;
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

/// Opens an existing compatible WAL database or initializes a fresh schema on cold/corrupt state.
pub(crate) fn open_or_init_db(db_path: &Path, repo_root: &str) -> Result<OpenedState> {
    match try_open_or_init(db_path, repo_root) {
        Ok(state) => Ok(state),
        Err(err) if is_sqlite_corruption(&err) => {
            remove_corrupt_db_files(db_path)?;
            let conn = open_write_conn(db_path)?;
            conn.execute_batch("BEGIN IMMEDIATE;")?;
            init_fresh_db(&conn, repo_root)?;
            conn.execute_batch("COMMIT;")?;
            Ok(fresh_opened_state())
        }
        Err(err) => Err(err),
    }
}

/// Opens a read-write SQLite connection configured with Weld's WAL pragmas.
pub(crate) fn open_write_conn(db_path: &Path) -> Result<Connection> {
    let conn = Connection::open(db_path).with_context(|| format!("open {}", db_path.display()))?;
    configure_connection(&conn)?;
    Ok(conn)
}

/// Opens a read-only SQLite connection suitable for lock-free concurrent reads in WAL mode.
pub(crate) fn open_read_conn(db_path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("open readonly {}", db_path.display()))?;
    conn.busy_timeout(Duration::from_millis(SQLITE_BUSY_TIMEOUT_MS))?;
    conn.execute_batch(&format!(
        "PRAGMA cache_size = {SQLITE_CACHE_KB};
         PRAGMA foreign_keys = OFF;"
    ))?;
    Ok(conn)
}

/// Validates table set, exact column layout, schema/semantics versions, and completion metadata.
pub(crate) fn has_compatible_schema(conn: &Connection) -> Result<bool> {
    let tables: u32 = conn.query_row(
        "SELECT count(*) FROM sqlite_master
         WHERE type = 'table'
           AND name IN ('meta','nodes','edges','repo_baselines','action_results')",
        [],
        |row| row.get(0),
    )?;
    if tables != 5 {
        return Ok(false);
    }
    let expected_columns = [
        ("meta", "key,value"),
        (
            "nodes",
            "node_key,kind,state,value_rev,value_json,error_text,updated_run_id",
        ),
        ("edges", "node_key,ordinal,dep_key,observed_rev"),
        ("repo_baselines", "repo_id,baseline_json"),
        ("action_results", "action_digest,result_json"),
    ];
    for (table, expected) in expected_columns {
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
        && read_meta_u64(conn, "next_run_id")?.is_some_and(|n| n > 0))
}

/// Loads a single node record by encoded key from `conn`.
pub(crate) fn read_node(conn: &Connection, key: &str) -> Result<Option<NodeRecord>> {
    let mut stmt = conn.prepare_cached(
        "SELECT kind, state, value_rev, value_json, error_text, updated_run_id
         FROM nodes WHERE node_key = ?1",
    )?;
    let row = stmt
        .query_row(params![key], |r| {
            Ok(StoredNodeRow {
                kind: r.get(0)?,
                state: r.get(1)?,
                value_rev: r.get(2)?,
                value_json: r.get(3)?,
                error: r.get(4)?,
                updated_run_id: r.get(5)?,
            })
        })
        .optional()?;
    let Some(row) = row else {
        return Ok(None);
    };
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
        state: NodeState::parse(&row.state).unwrap_or(NodeState::Suspect),
        value_rev: row.value_rev as u64,
        value,
        error: row.error,
        updated_run_id: row.updated_run_id as u64,
    }))
}

/// Reads ordered forward edges (`node_key -> dep_key`) for `node_key`.
pub(crate) fn read_forward_edges(conn: &Connection, node_key: &str) -> Result<Vec<Edge>> {
    let mut stmt = conn.prepare_cached(
        "SELECT dep_key, ordinal, observed_rev
         FROM edges WHERE node_key = ?1 ORDER BY ordinal",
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
    }
    Ok(edges)
}

/// Reads immediate downstream dependents (`consumer_key`s) referencing any key in `dep_keys`.
pub(crate) fn read_reverse_dependents(
    conn: &Connection,
    dep_keys: &[String],
) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for chunk in dep_keys.chunks(SQL_CHUNK_SIZE) {
        let placeholders = sql_placeholders(chunk.len());
        let sql = format!("SELECT DISTINCT node_key FROM edges WHERE dep_key IN ({placeholders})");
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(chunk.iter()), |r| r.get::<_, String>(0))?;
        for row in rows {
            out.push(row?);
        }
    }
    Ok(out)
}

/// Marks all transitive downstream nodes of `seed_keys` suspect via an indexed recursive CTE.
pub(crate) fn mark_downstream_suspect_cte(
    conn: &Connection,
    seed_keys: &[String],
) -> Result<Vec<String>> {
    if seed_keys.is_empty() {
        return Ok(Vec::new());
    }
    conn.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS _suspect_seeds (seed_key TEXT PRIMARY KEY);
         DELETE FROM _suspect_seeds;",
    )?;
    {
        let mut insert =
            conn.prepare_cached("INSERT OR IGNORE INTO _suspect_seeds (seed_key) VALUES (?1)")?;
        for key in seed_keys {
            insert.execute(params![key])?;
        }
    }
    let mut query = conn.prepare_cached(
        "WITH RECURSIVE downstream(key) AS (
             SELECT e.node_key FROM edges e
             JOIN _suspect_seeds s ON e.dep_key = s.seed_key
             UNION
             SELECT e.node_key FROM edges e
             JOIN downstream d ON e.dep_key = d.key
         )
         SELECT key FROM downstream",
    )?;
    let rows = query.query_map([], |r| r.get::<_, String>(0))?;
    let mut affected = Vec::new();
    for row in rows {
        affected.push(row?);
    }
    Ok(affected)
}

/// Lists all persisted node keys matching `kind`.
pub(crate) fn list_keys_by_kind(conn: &Connection, kind: &str) -> Result<Vec<String>> {
    let mut stmt =
        conn.prepare_cached("SELECT node_key FROM nodes WHERE kind = ?1 ORDER BY node_key")?;
    let rows = stmt.query_map(params![kind], |r| r.get::<_, String>(0))?;
    let mut keys = Vec::new();
    for row in rows {
        keys.push(row?);
    }
    Ok(keys)
}

/// Upserts a node record into `nodes`.
pub(crate) fn upsert_node(conn: &Connection, record: &NodeRecord) -> Result<()> {
    let value_json = match &record.value {
        Some(val) => Some(serde_json::to_string(val)?),
        None => None,
    };
    let mut stmt = conn.prepare_cached(
        "INSERT INTO nodes (node_key, kind, state, value_rev, value_json, error_text, updated_run_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(node_key) DO UPDATE SET
           kind = excluded.kind,
           state = excluded.state,
           value_rev = excluded.value_rev,
           value_json = excluded.value_json,
           error_text = excluded.error_text,
           updated_run_id = excluded.updated_run_id",
    )?;
    stmt.execute(params![
        record.key,
        record.kind,
        record.state.as_str(),
        record.value_rev as i64,
        value_json,
        record.error,
        record.updated_run_id as i64,
    ])?;
    Ok(())
}

/// Replaces all forward edges owned by `node_key`.
pub(crate) fn replace_edges(conn: &Connection, node_key: &str, edges: &[Edge]) -> Result<()> {
    let mut delete_stmt = conn.prepare_cached("DELETE FROM edges WHERE node_key = ?1")?;
    delete_stmt.execute(params![node_key])?;
    let mut insert_stmt = conn.prepare_cached(
        "INSERT INTO edges (node_key, ordinal, dep_key, observed_rev) VALUES (?1, ?2, ?3, ?4)",
    )?;
    for edge in edges {
        insert_stmt.execute(params![
            node_key,
            edge.ordinal as i64,
            edge.dep_key,
            edge.observed_rev as i64,
        ])?;
    }
    Ok(())
}

/// Bulk-marks the provided `node_keys` as `suspect` when not already `suspect`.
pub(crate) fn mark_keys_suspect(conn: &Connection, node_keys: &[String]) -> Result<u64> {
    let mut marked = 0u64;
    for chunk in node_keys.chunks(SQL_CHUNK_SIZE) {
        let placeholders = sql_placeholders(chunk.len());
        let sql = format!(
            "UPDATE nodes SET state = 'suspect' WHERE state != 'suspect' AND node_key IN ({placeholders})"
        );
        let changed = conn.execute(&sql, params_from_iter(chunk.iter()))?;
        marked += changed as u64;
    }
    Ok(marked)
}

/// Loads all per-repo Git baselines from `repo_baselines`.
pub(crate) fn load_all_baselines(conn: &Connection) -> Result<BTreeMap<RepoId, Baseline>> {
    let mut stmt = conn.prepare_cached("SELECT repo_id, baseline_json FROM repo_baselines")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    let mut baselines = BTreeMap::new();
    for row in rows {
        let (repo_raw, json) = row?;
        if let Ok(baseline) = serde_json::from_str::<Baseline>(&json) {
            baselines.insert(RepoId(repo_raw), baseline);
        }
    }
    Ok(baselines)
}

/// Upserts a single repository baseline into `repo_baselines`.
pub(crate) fn upsert_baseline(conn: &Connection, repo: &RepoId, baseline: &Baseline) -> Result<()> {
    let mut stmt = conn.prepare_cached(
        "INSERT INTO repo_baselines (repo_id, baseline_json) VALUES (?1, ?2)
         ON CONFLICT(repo_id) DO UPDATE SET baseline_json = excluded.baseline_json",
    )?;
    stmt.execute(params![repo.as_str(), serde_json::to_string(baseline)?])?;
    Ok(())
}

/// Loads a cached `ActionResultValue` by action digest.
pub(crate) fn read_action_result(
    conn: &Connection,
    action_digest: &str,
) -> Result<Option<ActionResultValue>> {
    let mut stmt =
        conn.prepare_cached("SELECT result_json FROM action_results WHERE action_digest = ?1")?;
    let raw: Option<String> = stmt
        .query_row(params![action_digest], |r| r.get(0))
        .optional()?;
    Ok(raw.and_then(|json| serde_json::from_str(&json).ok()))
}

/// Upserts an `ActionResultValue` keyed strictly by `action_digest`.
pub(crate) fn upsert_action_result(
    conn: &Connection,
    action_digest: &str,
    result: &ActionResultValue,
) -> Result<()> {
    let mut stmt = conn.prepare_cached(
        "INSERT INTO action_results (action_digest, result_json) VALUES (?1, ?2)
         ON CONFLICT(action_digest) DO UPDATE SET result_json = excluded.result_json",
    )?;
    stmt.execute(params![action_digest, serde_json::to_string(result)?])?;
    Ok(())
}

/// Writes a key-value entry into `meta`.
pub(crate) fn write_meta(conn: &Connection, key: &str, value: &str) -> Result<()> {
    let mut stmt = conn.prepare_cached(
        "INSERT INTO meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )?;
    stmt.execute(params![key, value])?;
    Ok(())
}

fn try_open_or_init(db_path: &Path, repo_root: &str) -> Result<OpenedState> {
    let conn = open_write_conn(db_path)?;
    conn.execute_batch("BEGIN IMMEDIATE;")?;
    if !has_compatible_schema(&conn)? {
        init_fresh_db(&conn, repo_root)?;
        conn.execute_batch("COMMIT;")?;
        return Ok(fresh_opened_state());
    }
    let next_rev = read_meta_u64(&conn, "next_rev")?.unwrap_or(1);
    let run_id = read_meta_u64(&conn, "next_run_id")?.unwrap_or(1);
    let saved_root = read_meta(&conn, "repo_root")?.unwrap_or_default();
    let baselines = load_all_baselines(&conn)?;
    conn.execute_batch("ROLLBACK;")?;
    Ok(OpenedState {
        next_rev,
        run_id,
        baselines,
        cold_start: false,
        rehomed: saved_root != repo_root,
    })
}

fn fresh_opened_state() -> OpenedState {
    OpenedState {
        next_rev: 1,
        run_id: 1,
        baselines: BTreeMap::new(),
        cold_start: true,
        rehomed: false,
    }
}

fn init_fresh_db(conn: &Connection, repo_root: &str) -> Result<()> {
    conn.execute_batch(
        "DROP TABLE IF EXISTS action_results;
         DROP TABLE IF EXISTS repo_baselines;
         DROP TABLE IF EXISTS edges;
         DROP TABLE IF EXISTS nodes;
         DROP TABLE IF EXISTS meta;
         CREATE TABLE meta (
             key TEXT PRIMARY KEY,
             value TEXT NOT NULL
         );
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
         CREATE TABLE repo_baselines (
             repo_id TEXT PRIMARY KEY,
             baseline_json TEXT NOT NULL
         );
         CREATE TABLE action_results (
             action_digest TEXT PRIMARY KEY,
             result_json TEXT NOT NULL
         ) WITHOUT ROWID;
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

fn configure_connection(conn: &Connection) -> Result<()> {
    conn.busy_timeout(Duration::from_millis(SQLITE_BUSY_TIMEOUT_MS))?;
    conn.execute_batch(&format!(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA cache_size = {SQLITE_CACHE_KB};
         PRAGMA foreign_keys = OFF;"
    ))?;
    Ok(())
}

fn is_sqlite_corruption(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<RusqliteError>(),
            Some(RusqliteError::SqliteFailure(ffi, _))
                if matches!(ffi.code, ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
        )
    })
}

fn remove_corrupt_db_files(db_path: &Path) -> Result<()> {
    let base = db_path.as_os_str().to_string_lossy();
    let candidates = [
        db_path.to_path_buf(),
        PathBuf::from(format!("{base}-journal")),
        PathBuf::from(format!("{base}-wal")),
        PathBuf::from(format!("{base}-shm")),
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
