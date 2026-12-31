//! Graph-only checkpoints. Artifact bytes remain in the local content store.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags};
use tempfile::NamedTempFile;

use crate::cli::StateCommand;
use crate::store::{has_compatible_schema, lock_state};

pub fn transfer(repo: &Path, command: &StateCommand) -> Result<PathBuf> {
    let state = repo.join("weld-out/state");
    let graph = state.join("graph.db");
    // The local writer may have left a rollback journal. SQLite needs write access to recover it.
    let (source, destination, flags) = match command {
        StateCommand::Save { file } => (&graph, file, OpenFlags::SQLITE_OPEN_READ_WRITE),
        StateCommand::Restore { file } => (file, &graph, OpenFlags::SQLITE_OPEN_READ_ONLY),
    };
    ensure!(source.is_file(), "no checkpoint at {}", source.display());
    fs::create_dir_all(&state)?;
    let _lock = lock_state(&state)?;
    ensure!(
        !destination.is_symlink() && !destination.try_exists()?,
        "refusing to replace {}",
        destination.display()
    );
    let dir = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let db = Connection::open_with_flags(source, flags)
        .with_context(|| format!("open checkpoint {}", source.display()))?;
    ensure!(
        has_compatible_schema(&db)?,
        "incomplete or incompatible Weld checkpoint"
    );
    let integrity: String = db.query_row("PRAGMA quick_check(1)", [], |row| row.get(0))?;
    ensure!(integrity == "ok", "invalid checkpoint: {integrity}");
    fs::create_dir_all(dir)?;
    let staged = NamedTempFile::new_in(dir)?;
    // Export through SQLite, not by copying a database with a possible live journal.
    db.execute(
        "VACUUM INTO ?1",
        [staged
            .path()
            .to_str()
            .context("non-UTF-8 snapshot directory")?],
    )?;
    staged.as_file().sync_all()?;
    staged.persist_noclobber(destination)?;
    fs::File::open(dir)?.sync_all()?;
    Ok(destination.clone())
}

#[cfg(test)]
#[path = "../tests/unit_snapshot.rs"]
mod tests;
