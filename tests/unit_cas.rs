use std::fs;
use std::os::unix::fs::PermissionsExt;

use tempfile::tempdir;

use super::Cas;
use super::sha256_hex;
use crate::model::Stats;

#[test]
fn putAndMaterialize_verifiedBlob_copiesWithRequestedMode() {
    // Arrange: a fresh CAS and executable payload bytes.
    let dir = tempdir().unwrap();
    let cas = Cas::open(dir.path()).unwrap();
    let mut stats = Stats::default();
    let payload = b"#!/bin/sh\necho hi\n";
    let dest = dir.path().join("out/tool");

    // Act: store bytes and materialize as executable.
    let (digest, size) = cas.put_bytes(payload).unwrap();
    let ok = cas.materialize_to(&digest, &dest, true, &mut stats).unwrap();

    // Assert: file matches payload and mode without hardlinking.
    assert!(ok);
    assert_eq!(size, payload.len() as u64);
    assert_eq!(fs::read(&dest).unwrap(), payload);
    let mode = fs::metadata(&dest).unwrap().permissions().mode();
    assert_ne!(mode & 0o111, 0);
    assert!(Cas::file_matches(&dest, &digest, true));
}

#[test]
fn getVerifiedBytes_corruptedBlob_returnsNone() {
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

    // Assert: corruption is detected and rejected.
    assert!(loaded.is_none());
}

#[test]
fn sha256Hex_knownEmptyInput_matchesStandardDigest() {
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
