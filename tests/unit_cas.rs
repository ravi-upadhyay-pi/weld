use std::fs;
use std::os::unix::fs::PermissionsExt;

use tempfile::tempdir;

use super::Cas;
use super::sha256_hex;
use crate::model::Stats;

#[test]
fn put_and_materialize_verified_blob_copies_with_requested_mode() {
    // Arrange: a fresh CAS and executable payload bytes.
    let dir = tempdir().unwrap();
    let cas = Cas::open(dir.path()).unwrap();
    let mut stats = Stats::default();
    let payload = b"sample-executable-bytes";
    let dest = dir.path().join("out/tool");

    // Act: store bytes and materialize as executable.
    let (digest, size) = cas.put_bytes(payload).unwrap();
    let ok = cas
        .materialize_to(&digest, &dest, true, &mut stats)
        .unwrap();

    // Assert: file matches payload and mode without hardlinking.
    assert!(ok);
    assert_eq!(size, payload.len() as u64);
    assert_eq!(fs::read(&dest).unwrap(), payload);
    let mode = fs::metadata(&dest).unwrap().permissions().mode();
    assert_ne!(mode & 0o111, 0);
    assert!(Cas::file_matches(&dest, &digest, true));
}

#[test]
fn get_verified_bytes_corrupted_blob_returns_none() {
    // Arrange: store a blob then corrupt its contents on disk.
    let dir = tempdir().unwrap();
    let cas = Cas::open(dir.path()).unwrap();
    let (digest, _) = cas.put_bytes(b"original").unwrap();
    let blob_path = dir
        .path()
        .join("cas/sha256")
        .join(&digest[..2])
        .join(&digest);
    fs::write(&blob_path, b"corrupted").unwrap();

    // Act: fetch blob through verified reader.
    let loaded = cas.get_verified_bytes(&digest).unwrap();

    // Assert: corruption is detected, rejected, and purged from disk.
    assert!(loaded.is_none());
    assert!(!blob_path.exists());
}

#[test]
fn put_bytes_corrupted_existing_blob_replaces_with_verified_bytes() {
    // Arrange: corrupt an existing CAS blob on disk without reading it first.
    let dir = tempdir().unwrap();
    let cas = Cas::open(dir.path()).unwrap();
    let payload = b"recovered-payload";
    let (digest, _) = cas.put_bytes(payload).unwrap();
    let blob_path = dir
        .path()
        .join("cas/sha256")
        .join(&digest[..2])
        .join(&digest);
    fs::write(&blob_path, b"corrupted").unwrap();

    // Act: rewrite the same payload (as in a cold rebuild or producer recovery).
    let (written_digest, written_size) = cas.put_bytes(payload).unwrap();

    // Assert: corrupt file is atomically replaced and verifies cleanly.
    assert_eq!(written_digest, digest);
    assert_eq!(written_size, payload.len() as u64);
    assert_eq!(
        cas.get_verified_bytes(&digest).unwrap(),
        Some(payload.to_vec())
    );
}

#[test]
fn sha256_hex_known_empty_input_matches_standard_digest() {
    // Arrange: empty byte slice.
    let input = b"";

    // Act: compute digest.
    let digest = sha256_hex(input);

    // Assert: matches canonical SHA-256 of empty string.
    assert_eq!(
        digest,
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
}
