#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Result;
use parking_lot::Mutex;
use rusqlite::Connection;

use crate::store::schema::open_read_conn;
use crate::store::schema::read_meta_u64;

const MAX_READER_POOL: usize = 8;

/// Pool of reusable read-only SQLite connections for lock-free concurrent WAL reads.
pub(crate) struct ReaderPool {
    db_path: PathBuf,
    pub(super) idle: Mutex<Vec<Connection>>,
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
    next_run_id: u64,
    next_rev: u64,
    data_version: i64,
    from_monitor: bool,
}

impl ReaderPool {
    pub(crate) fn new(
        db_path: PathBuf,
        max_idle: usize,
        initial: Option<Connection>,
    ) -> Result<Self> {
        let conn = match initial {
            Some(existing) => existing,
            None => open_read_conn(&db_path)?,
        };
        Ok(Self {
            db_path,
            idle: Mutex::new(vec![conn]),
            max_idle: max_idle.clamp(1, MAX_READER_POOL),
        })
    }

    pub(crate) fn checkout(&self) -> Result<PooledReader<'_>> {
        let conn = match self.idle.lock().pop() {
            Some(existing) => existing,
            None => open_read_conn(&self.db_path)?,
        };
        Ok(PooledReader {
            pool: self,
            conn: Some(conn),
        })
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

pub(crate) fn read_initial_fingerprint(
    #[cfg_attr(not(unix), allow(unused_variables))] db_path: &Path,
    conn: &Connection,
    next_run_id: u64,
    next_rev: u64,
) -> Result<DbFingerprint> {
    #[cfg(unix)]
    let (dev, ino) = {
        let meta = fs::metadata(db_path)?;
        (meta.dev(), meta.ino())
    };
    let data_version: i64 = conn.query_row("PRAGMA data_version;", [], |row| row.get(0))?;
    Ok(DbFingerprint {
        #[cfg(unix)]
        dev,
        #[cfg(unix)]
        ino,
        next_run_id,
        next_rev,
        data_version,
        from_monitor: false,
    })
}

pub(crate) fn fingerprints_match(prev: &DbFingerprint, current: &DbFingerprint) -> bool {
    #[cfg(unix)]
    if prev.dev != current.dev || prev.ino != current.ino {
        return false;
    }
    if prev.next_run_id != current.next_run_id || prev.next_rev != current.next_rev {
        return false;
    }
    !prev.from_monitor || prev.data_version == current.data_version
}

pub(crate) fn read_db_fingerprint(
    #[cfg_attr(not(unix), allow(unused_variables))] db_path: &Path,
    conn: &Connection,
) -> Result<DbFingerprint> {
    #[cfg(unix)]
    let (dev, ino) = {
        let meta = fs::metadata(db_path)?;
        (meta.dev(), meta.ino())
    };
    let data_version: i64 = conn.query_row("PRAGMA data_version;", [], |row| row.get(0))?;
    let next_run_id = read_meta_u64(conn, "next_run_id")?.unwrap_or(1);
    let next_rev = read_meta_u64(conn, "next_rev")?.unwrap_or(1);
    Ok(DbFingerprint {
        #[cfg(unix)]
        dev,
        #[cfg(unix)]
        ino,
        next_run_id,
        next_rev,
        data_version,
        from_monitor: true,
    })
}
