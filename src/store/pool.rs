use std::fs;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::path::PathBuf;
#[cfg(not(unix))]
use std::time::SystemTime;

use anyhow::Result;
use parking_lot::Mutex;
use rusqlite::Connection;

use crate::store::schema::open_read_conn;
use crate::store::schema::read_meta_u64;

const MAX_READER_POOL: usize = 8;

/// Pool of reusable read-only SQLite connections for lock-free concurrent WAL reads.
pub(crate) struct ReaderPool {
    db_path: PathBuf,
    idle: Mutex<Vec<Connection>>,
    max_idle: usize,
}

pub(crate) struct PooledReader<'a> {
    pool: &'a ReaderPool,
    conn: Option<Connection>,
}

/// Snapshot of SQLite identity and revision counters used to detect external commits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DbFingerprint {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(not(unix))]
    len: u64,
    #[cfg(not(unix))]
    modified: Option<SystemTime>,
    #[cfg(not(unix))]
    created: Option<SystemTime>,
    next_run_id: u64,
    next_rev: u64,
    data_version: i64,
}

impl ReaderPool {
    pub(crate) fn new(db_path: PathBuf, max_idle: usize, initial: Option<Connection>) -> Self {
        Self {
            db_path,
            idle: Mutex::new(initial.into_iter().collect()),
            max_idle: max_idle.clamp(1, MAX_READER_POOL),
        }
    }

    pub(crate) fn checkout(&self) -> Result<PooledReader<'_>> {
        let existing = self.idle.lock().pop();
        let conn = match existing {
            Some(conn) => conn,
            None => open_read_conn(&self.db_path)?,
        };
        Ok(PooledReader {
            pool: self,
            conn: Some(conn),
        })
    }

    pub(crate) fn reset(&self, initial: Option<Connection>) {
        let mut idle = self.idle.lock();
        idle.clear();
        if let Some(conn) = initial {
            idle.push(conn);
        }
    }
}

impl PooledReader<'_> {
    pub(crate) fn conn(&self) -> &Connection {
        self.conn.as_ref().expect("pooled reader active")
    }
}

impl Drop for PooledReader<'_> {
    fn drop(&mut self) {
        let Some(conn) = self.conn.take() else {
            return;
        };
        let mut idle = self.pool.idle.lock();
        if idle.len() < self.pool.max_idle {
            idle.push(conn);
        }
    }
}

pub(crate) fn fingerprints_match(prev: &DbFingerprint, current: &DbFingerprint) -> bool {
    prev == current
}

pub(crate) fn read_db_fingerprint(db_path: &Path, conn: &Connection) -> Result<DbFingerprint> {
    let data_version: i64 = conn.query_row("PRAGMA data_version;", [], |row| row.get(0))?;
    let next_run_id = read_meta_u64(conn, "next_run_id")?.unwrap_or(1);
    let next_rev = read_meta_u64(conn, "next_rev")?.unwrap_or(1);
    let meta = fs::metadata(db_path)?;
    Ok(DbFingerprint {
        #[cfg(unix)]
        dev: meta.dev(),
        #[cfg(unix)]
        ino: meta.ino(),
        #[cfg(not(unix))]
        len: meta.len(),
        #[cfg(not(unix))]
        modified: meta.modified().ok(),
        #[cfg(not(unix))]
        created: meta.created().ok(),
        next_run_id,
        next_rev,
        data_version,
    })
}
