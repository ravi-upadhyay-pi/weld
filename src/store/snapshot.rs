//! Graph-only checkpoints compressed with gzip. Artifact bytes stay in CAS.

use std::fs;
use std::fs::File;
use std::io;
use std::io::BufReader;
use std::io::BufWriter;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use rusqlite::Connection;
use rusqlite::OpenFlags;
use tempfile::NamedTempFile;
use tempfile::tempdir_in;

use crate::fs_util::GZIP_MAGIC;
use crate::store::schema::SQLITE_BUSY_TIMEOUT_MS;
use crate::store::schema::has_compatible_schema;
use crate::store::schema::lock_state;
use crate::store::schema::remove_sidecar_files;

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
    conn.busy_timeout(Duration::from_millis(SQLITE_BUSY_TIMEOUT_MS))?;
    validate_checkpoint(&conn)?;
    let dest_dir = dest
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dest_dir)?;
    let vacuum_dir = tempdir_in(dest_dir)?;
    let vacuum_file = vacuum_dir.path().join("vacuum.db");
    let vacuum_path = vacuum_file
        .to_str()
        .context("non-UTF-8 snapshot directory")?;
    conn.execute("VACUUM INTO ?1", [vacuum_path])?;
    drop(conn);
    let mut raw_reader = BufReader::new(File::open(&vacuum_file)?);
    let gz_tmp = NamedTempFile::new_in(dest_dir)?;
    let mut encoder = GzEncoder::new(BufWriter::new(gz_tmp.as_file()), Compression::fast());
    io::copy(&mut raw_reader, &mut encoder)?;
    encoder.finish()?;
    gz_tmp.as_file().sync_all()?;
    gz_tmp.into_temp_path().persist_noclobber(dest)?;
    sync_dir(dest_dir)?;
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
    staged.as_file().sync_all()?;
    let staged = staged.into_temp_path();
    let validation = Connection::open_with_flags(&staged, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("open checkpoint {}", src.display()))
        .and_then(|conn| {
            let result = validate_checkpoint(&conn);
            drop(conn);
            result
        });
    let cleanup = remove_sidecar_files(&staged);
    validation?;
    cleanup?;
    remove_sidecar_files(&dest)?;
    staged.persist_noclobber(&dest)?;
    sync_dir(state_dir)?;
    Ok(dest)
}

fn stage_candidate_db(src: &Path, dest_dir: &Path) -> Result<NamedTempFile> {
    let mut header = [0u8; 2];
    let mut input = File::open(src).with_context(|| format!("open {}", src.display()))?;
    let is_gzip = input.read_exact(&mut header).is_ok() && header == GZIP_MAGIC;
    input
        .seek(SeekFrom::Start(0))
        .with_context(|| format!("rewind {}", src.display()))?;
    let mut staged = NamedTempFile::new_in(dest_dir)?;
    if is_gzip {
        let mut decoder = GzDecoder::new(BufReader::new(input));
        let mut writer = BufWriter::new(staged.as_file_mut());
        io::copy(&mut decoder, &mut writer)
            .with_context(|| format!("decompress snapshot {}", src.display()))?;
        writer.flush()?;
        drop(writer);
        return Ok(staged);
    }
    let mut reader = BufReader::new(input);
    let mut writer = BufWriter::new(staged.as_file_mut());
    io::copy(&mut reader, &mut writer)
        .with_context(|| format!("copy snapshot {}", src.display()))?;
    writer.flush()?;
    drop(writer);
    Ok(staged)
}

#[cfg(unix)]
fn sync_dir(dir: &Path) -> Result<()> {
    File::open(dir)?.sync_all()?;
    Ok(())
}

#[cfg(not(unix))]
fn sync_dir(_dir: &Path) -> Result<()> {
    Ok(())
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
