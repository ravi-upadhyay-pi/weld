use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::ErrorKind;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context;
use anyhow::Error as AnyhowError;
use anyhow::Result;
use anyhow::anyhow;
use rusqlite::Connection;
use rusqlite::Error as RusqliteError;
use rusqlite::ErrorCode;
use rusqlite::OpenFlags;
use rusqlite::OptionalExtension;
use rusqlite::params;

use crate::model::Baseline;
use crate::model::RepoId;
use crate::model::SCHEMA_VERSION;
use crate::model::SEMANTICS_VERSION;
use crate::store::sqlite::load_all_baselines;

pub(crate) const SQL_CHUNK_SIZE: usize = 500;
pub(crate) const SQLITE_BUSY_TIMEOUT_MS: u64 = 30_000;
const SQLITE_CACHE_KB: i64 = -32_768;
const SQLITE_MMAP_BYTES: i64 = 67_108_864;
const WAL_CHECKPOINT_THRESHOLD_BYTES: u64 = 8 * 1024 * 1024;
pub(crate) const INCREMENTAL_VACUUM_PAGES: u32 = 256;

pub(crate) struct OpenedState {
    pub(crate) next_rev: u64,
    pub(crate) run_id: u64,
    pub(crate) baselines: BTreeMap<RepoId, Baseline>,
    pub(crate) cold_start: bool,
    pub(crate) rehomed: bool,
    pub(crate) read_conn: Option<Connection>,
}

/// Returns the parent directory of `path`, normalizing empty relative parents to `.`.
pub(crate) fn require_parent_dir(path: &Path) -> Result<&Path> {
    match path.parent() {
        Some(parent) if parent.as_os_str().is_empty() => Ok(Path::new(".")),
        Some(parent) => Ok(parent),
        None => Err(anyhow!("path has no parent directory: {}", path.display())),
    }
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

/// Opens an existing compatible WAL database or recreates a fresh schema on cold/corrupt state.
pub(crate) fn open_or_init_db(db_path: &Path, repo_root: &str) -> Result<OpenedState> {
    if !db_path.is_file() {
        return recreate_fresh_db(db_path, repo_root);
    }
    match try_open_readonly_fast(db_path, repo_root) {
        Ok(Some(state)) => return Ok(state),
        Ok(None) => {}
        Err(err) if is_sqlite_corruption(&err) => return recreate_fresh_db(db_path, repo_root),
        Err(err) => return Err(err),
    }
    match try_open_or_init(db_path, repo_root) {
        Ok(state) => Ok(state),
        Err(err) if is_sqlite_corruption(&err) => recreate_fresh_db(db_path, repo_root),
        Err(err) => Err(err),
    }
}

/// Opens a read-only SQLite connection suitable for lock-free concurrent reads in WAL mode.
pub(crate) fn open_read_conn(db_path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("open readonly {}", db_path.display()))?;
    apply_common_pragmas(&conn)?;
    Ok(conn)
}

/// Checkpoints WAL and incrementally reclaims freelist pages when the WAL exceeds 8 MiB.
pub(crate) fn maybe_checkpoint_and_vacuum(conn: &Connection, db_path: &Path) -> Result<()> {
    let wal_len = fs::metadata(sidecar_path(db_path, "-wal")).map_or(0, |meta| meta.len());
    if wal_len <= WAL_CHECKPOINT_THRESHOLD_BYTES {
        return Ok(());
    }
    match conn.execute_batch(&format!(
        "PRAGMA incremental_vacuum({INCREMENTAL_VACUUM_PAGES});
         PRAGMA wal_checkpoint(TRUNCATE);"
    )) {
        Ok(()) => Ok(()),
        Err(err) if is_sqlite_busy(&err) => Ok(()),
        Err(err) => Err(err).context("checkpoint and incrementally vacuum graph db"),
    }
}

/// Validates table set, exact column layout, schema/semantics versions, and completion metadata.
pub(crate) fn has_compatible_schema(conn: &Connection) -> Result<bool> {
    if !has_compatible_tables(conn)? {
        return Ok(false);
    }
    let meta = read_all_meta(conn)?;
    Ok(parse_compatible_meta(&meta).is_some())
}

/// Parses an unsigned integer entry from `meta`.
pub(crate) fn read_meta_u64(conn: &Connection, key: &str) -> Result<Option<u64>> {
    Ok(read_meta(conn, key)?.and_then(|v| v.parse::<u64>().ok()))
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

/// Removes stale SQLite `-journal`, `-wal`, and `-shm` sidecar files for `db_path`.
pub(crate) fn remove_sidecar_files(db_path: &Path) -> Result<()> {
    for suffix in ["-journal", "-wal", "-shm"] {
        remove_if_present(&sidecar_path(db_path, suffix), "remove sidecar")?;
    }
    Ok(())
}

/// Opens a read-write SQLite connection configured with Weld's WAL pragmas.
pub(crate) fn open_write_conn(db_path: &Path) -> Result<Connection> {
    let conn = Connection::open(db_path).with_context(|| format!("open {}", db_path.display()))?;
    configure_connection(&conn)?;
    Ok(conn)
}

/// Reads all key-value pairs from `meta` in a single query.
fn read_all_meta(conn: &Connection) -> Result<BTreeMap<String, String>> {
    let mut stmt = conn.prepare_cached("SELECT key, value FROM meta")?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut out = BTreeMap::new();
    for row in rows {
        let (k, v) = row?;
        out.insert(k, v);
    }
    Ok(out)
}

fn has_compatible_tables(conn: &Connection) -> Result<bool> {
    let tables: u32 = conn.query_row(
        "SELECT count(*) FROM sqlite_master
         WHERE type = 'table'
           AND name IN ('meta','nodes','edges','tree_manifests','tset_nodes','baselines')",
        [],
        |row| row.get(0),
    )?;
    if tables != 6 {
        return Ok(false);
    }
    let expected_columns = [
        ("meta", "key,value"),
        (
            "nodes",
            "node_id,key_blob,kind,state,value_rev,value_blob,error_text,updated_run_id",
        ),
        ("edges", "node_id,ordinal,dep_id,observed_rev"),
        ("tree_manifests", "tree_sha256,data"),
        ("tset_nodes", "node_id,data"),
        ("baselines", "repo_id,data"),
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
    Ok(true)
}

fn parse_compatible_meta(meta: &BTreeMap<String, String>) -> Option<(u64, u64, &str)> {
    let schema_ok = meta
        .get("schema_version")
        .and_then(|v| v.parse::<u32>().ok())
        == Some(SCHEMA_VERSION);
    let semantics_ok = meta
        .get("semantics_version")
        .and_then(|v| v.parse::<u32>().ok())
        == Some(SEMANTICS_VERSION);
    let complete_ok = meta.get("checkpoint_complete").map(String::as_str) == Some("1");
    if !schema_ok || !semantics_ok || !complete_ok {
        return None;
    }
    let next_rev = meta
        .get("next_rev")
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|n| *n > 0)?;
    let run_id = meta
        .get("next_run_id")
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|n| *n > 0)?;
    let saved_root = meta
        .get("repo_root")
        .map(String::as_str)
        .unwrap_or_default();
    Some((next_rev, run_id, saved_root))
}

fn read_meta(conn: &Connection, key: &str) -> Result<Option<String>> {
    conn.query_row("SELECT value FROM meta WHERE key = ?1", params![key], |r| {
        r.get(0)
    })
    .optional()
    .map_err(Into::into)
}

fn try_open_readonly_fast(db_path: &Path, repo_root: &str) -> Result<Option<OpenedState>> {
    let conn = open_read_conn(db_path)?;
    let user_version: u32 = conn.query_row("PRAGMA user_version;", [], |row| row.get(0))?;
    if user_version != SCHEMA_VERSION {
        return Ok(None);
    }
    let Ok(meta) = read_all_meta(&conn) else {
        return Ok(None);
    };
    let Some((next_rev, run_id, saved_root)) = parse_compatible_meta(&meta) else {
        return Ok(None);
    };
    let Ok(baselines) = load_all_baselines(&conn) else {
        return Ok(None);
    };
    Ok(Some(OpenedState {
        next_rev,
        run_id,
        baselines,
        cold_start: false,
        rehomed: saved_root != repo_root,
        read_conn: Some(conn),
    }))
}

fn try_open_or_init(db_path: &Path, repo_root: &str) -> Result<OpenedState> {
    let conn = open_write_conn(db_path)?;
    conn.execute_batch("BEGIN IMMEDIATE;")?;
    let state = read_compatible_state(&conn, repo_root);
    let rollback = conn.execute_batch("ROLLBACK;");
    drop(conn);
    let state = state?;
    rollback?;
    match state {
        Some(opened) => Ok(opened),
        None => recreate_fresh_db(db_path, repo_root),
    }
}

fn read_compatible_state(conn: &Connection, repo_root: &str) -> Result<Option<OpenedState>> {
    if !has_compatible_tables(conn)? {
        return Ok(None);
    }
    let meta = read_all_meta(conn)?;
    let Some((next_rev, run_id, saved_root)) = parse_compatible_meta(&meta) else {
        return Ok(None);
    };
    let baselines = load_all_baselines(conn)?;
    Ok(Some(OpenedState {
        next_rev,
        run_id,
        baselines,
        cold_start: false,
        rehomed: saved_root != repo_root,
        read_conn: None,
    }))
}

fn recreate_fresh_db(db_path: &Path, repo_root: &str) -> Result<OpenedState> {
    remove_corrupt_db_files(db_path)?;
    let conn = Connection::open(db_path).with_context(|| format!("open {}", db_path.display()))?;
    // `auto_vacuum = INCREMENTAL` must run before `journal_mode = WAL` initializes page 1.
    conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL;")?;
    configure_connection(&conn)?;
    conn.execute_batch("BEGIN IMMEDIATE;")?;
    init_fresh_db(&conn, repo_root)?;
    conn.execute_batch("COMMIT;")?;
    Ok(OpenedState {
        next_rev: 1,
        run_id: 1,
        baselines: BTreeMap::new(),
        cold_start: true,
        rehomed: false,
        read_conn: None,
    })
}

fn init_fresh_db(conn: &Connection, repo_root: &str) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE meta (
             key TEXT PRIMARY KEY,
             value TEXT NOT NULL
         ) WITHOUT ROWID;
         CREATE TABLE nodes (
             node_id INTEGER PRIMARY KEY,
             key_blob BLOB NOT NULL UNIQUE,
             kind INTEGER NOT NULL,
             state INTEGER NOT NULL,
             value_rev INTEGER NOT NULL,
             value_blob BLOB,
             error_text TEXT,
             updated_run_id INTEGER NOT NULL
         );
         CREATE TABLE edges (
             node_id INTEGER NOT NULL,
             ordinal INTEGER NOT NULL,
             dep_id INTEGER NOT NULL,
             observed_rev INTEGER NOT NULL,
             PRIMARY KEY (node_id, ordinal)
         ) WITHOUT ROWID;
         CREATE TABLE tree_manifests (
             tree_sha256 TEXT PRIMARY KEY,
             data BLOB NOT NULL
         ) WITHOUT ROWID;
         CREATE TABLE tset_nodes (
             node_id TEXT PRIMARY KEY,
             data BLOB NOT NULL
         ) WITHOUT ROWID;
         CREATE TABLE baselines (
             repo_id TEXT PRIMARY KEY,
             data BLOB NOT NULL
         ) WITHOUT ROWID;
         CREATE INDEX idx_edges_dep ON edges(dep_id, node_id);
         CREATE INDEX idx_nodes_kind ON nodes(kind);",
    )?;
    conn.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))?;
    write_meta(conn, "schema_version", &SCHEMA_VERSION.to_string())?;
    write_meta(conn, "semantics_version", &SEMANTICS_VERSION.to_string())?;
    write_meta(conn, "repo_root", repo_root)?;
    write_meta(conn, "next_rev", "1")?;
    write_meta(conn, "next_run_id", "1")?;
    write_meta(conn, "checkpoint_complete", "1")?;
    Ok(())
}

fn configure_connection(conn: &Connection) -> Result<()> {
    apply_common_pragmas(conn)?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;",
    )?;
    Ok(())
}

fn apply_common_pragmas(conn: &Connection) -> Result<()> {
    conn.busy_timeout(Duration::from_millis(SQLITE_BUSY_TIMEOUT_MS))?;
    conn.execute_batch(&format!(
        "PRAGMA cache_size = {SQLITE_CACHE_KB};
         PRAGMA temp_store = MEMORY;
         PRAGMA mmap_size = {SQLITE_MMAP_BYTES};
         PRAGMA foreign_keys = OFF;"
    ))?;
    Ok(())
}

fn sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut os = OsString::from(db_path.as_os_str());
    os.push(suffix);
    PathBuf::from(os)
}

fn is_sqlite_busy(err: &RusqliteError) -> bool {
    matches!(
        err,
        RusqliteError::SqliteFailure(ffi, _)
            if matches!(ffi.code, ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
    )
}

fn is_sqlite_corruption(err: &AnyhowError) -> bool {
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<RusqliteError>(),
            Some(RusqliteError::SqliteFailure(ffi, _))
                if matches!(ffi.code, ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
        )
    })
}

fn remove_corrupt_db_files(db_path: &Path) -> Result<()> {
    remove_if_present(db_path, "remove corrupt")?;
    remove_sidecar_files(db_path)
}

fn remove_if_present(path: &Path, label: &str) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("{label} {}", path.display())),
    }
}
