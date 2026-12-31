//! Graph-only checkpoints compressed with gzip. Artifact bytes stay in CAS.

use std::fs;
use std::fs::File;
use std::io;
use std::io::BufWriter;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use rusqlite::Connection;
use rusqlite::OpenFlags;
use tempfile::NamedTempFile;

use crate::store::sqlite::has_compatible_schema;
use crate::store::sqlite::lock_state;

const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];

/// Exports a validated gzip-compressed snapshot of `state_dir/graph.db` to `dest`.
pub fn save_snapshot(state_dir: &Path, dest: &Path) -> Result<PathBuf> {
    let source = state_dir.join("graph.db");
    ensure!(source.is_file(), "no checkpoint at {}", source.display());
    let _lock = lock_state(state_dir)?;
    ensure!(
        !dest.is_symlink() && !dest.try_exists()?,
        "refusing to replace {}",
        dest.display()
    );
    let conn = Connection::open_with_flags(&source, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .with_context(|| format!("open checkpoint {}", source.display()))?;
    validate_checkpoint(&conn)?;
    let dest_dir = dest
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dest_dir)?;
    let vacuum_tmp = NamedTempFile::new_in(dest_dir)?;
    let vacuum_path = vacuum_tmp
        .path()
        .to_str()
        .context("non-UTF-8 snapshot directory")?;
    conn.execute("VACUUM INTO ?1", [vacuum_path])?;
    drop(conn);
    let mut raw_reader = File::open(vacuum_tmp.path())?;
    let gz_tmp = NamedTempFile::new_in(dest_dir)?;
    let mut encoder = GzEncoder::new(BufWriter::new(gz_tmp.as_file()), Compression::default());
    io::copy(&mut raw_reader, &mut encoder)?;
    encoder.finish()?;
    gz_tmp.as_file().sync_all()?;
    gz_tmp.persist_noclobber(dest)?;
    File::open(dest_dir)?.sync_all()?;
    Ok(dest.to_path_buf())
}

/// Validates a raw or gzip-compressed snapshot before atomically installing `state_dir/graph.db`.
pub fn restore_snapshot(state_dir: &Path, src: &Path) -> Result<PathBuf> {
    ensure!(src.is_file(), "no checkpoint at {}", src.display());
    fs::create_dir_all(state_dir)?;
    let _lock = lock_state(state_dir)?;
    let dest = state_dir.join("graph.db");
    ensure!(
        !dest.is_symlink() && !dest.try_exists()?,
        "refusing to replace {}",
        dest.display()
    );
    let staged = stage_candidate_db(src, state_dir)?;
    let conn = Connection::open_with_flags(staged.path(), OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("open checkpoint {}", src.display()))?;
    validate_checkpoint(&conn)?;
    drop(conn);
    staged.as_file().sync_all()?;
    staged.persist_noclobber(&dest)?;
    File::open(state_dir)?.sync_all()?;
    Ok(dest)
}

fn stage_candidate_db(src: &Path, dest_dir: &Path) -> Result<NamedTempFile> {
    let mut header = [0u8; 2];
    let mut input = File::open(src).with_context(|| format!("open {}", src.display()))?;
    let is_gzip = input.read_exact(&mut header).is_ok() && header == GZIP_MAGIC;
    let mut input = File::open(src).with_context(|| format!("reopen {}", src.display()))?;
    let mut staged = NamedTempFile::new_in(dest_dir)?;
    if is_gzip {
        let mut decoder = GzDecoder::new(input);
        io::copy(&mut decoder, staged.as_file_mut())
            .with_context(|| format!("decompress snapshot {}", src.display()))?;
        return Ok(staged);
    }
    io::copy(&mut input, staged.as_file_mut())
        .with_context(|| format!("copy snapshot {}", src.display()))?;
    Ok(staged)
}

fn validate_checkpoint(conn: &Connection) -> Result<()> {
    ensure!(
        has_compatible_schema(conn)?,
        "incomplete or incompatible Weld checkpoint"
    );
    let integrity: String = conn.query_row("PRAGMA quick_check(1)", [], |row| row.get(0))?;
    ensure!(integrity == "ok", "invalid checkpoint: {integrity}");
    Ok(())
}

#[cfg(test)]
#[path = "../../tests/unit_snapshot.rs"]
mod tests;
