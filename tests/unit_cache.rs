use std::collections::BTreeMap;
#[cfg(unix)]
use std::ffi::CString;
use std::fs;
#[cfg(unix)]
use std::fs::Permissions;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::path::Path;
use std::sync::Arc;
#[cfg(unix)]
use std::sync::atomic::Ordering;
#[cfg(unix)]
use std::time::Duration;
#[cfg(unix)]
use std::time::SystemTime;
#[cfg(unix)]
use std::time::UNIX_EPOCH;

use parking_lot::Mutex;
use tempfile::tempdir;

use super::ActionCache;
use super::CasStore;
use super::LayeredCache;
use super::RemoteCache;
use super::local::LocalCache;
use super::local::validate_sha256;
use super::prefix_action_outputs;
use super::remap_remote_outputs;
#[cfg(unix)]
use super::stamps::BlobStamp;
use super::tree::order_symlinks_after_targets;
use crate::fs_util::file_matches;
use crate::fs_util::sha256_bytes;
use crate::model::ActionResultValue;
use crate::model::ArtifactValue;
use crate::model::Digest;
#[cfg(unix)]
use crate::model::FileObservation;
#[cfg(unix)]
use crate::model::Stats;
use crate::model::TreeEntry;
use crate::model::TreeManifest;

#[test]
fn local_cache_put_and_materialize_verified_blob_sets_requested_mode() {
    // Arrange: open a local cache and store a regular payload.
    let dir = tempdir().unwrap();
    let local = LocalCache::open(dir.path()).unwrap();
    let payload = b"hello weld cas";

    // Act: store bytes and materialize as executable.
    let digest = local.put_bytes(payload).unwrap();
    let dest = dir.path().join("bin/tool");
    let materialized = local.get_to_file(&digest, &dest, true).unwrap();
    let blob_perms = fs::metadata(local.blob_path(&digest.sha256).unwrap())
        .unwrap()
        .permissions();

    // Assert: CAS blob stays read-only while materialized copy matches requested payload.
    assert!(materialized);
    assert!(blob_perms.readonly());
    #[cfg(unix)]
    assert_eq!(blob_perms.mode() & 0o777, 0o444);
    assert!(file_matches(&dest, &digest.sha256, true));
    assert_eq!(fs::read(&dest).unwrap(), payload);
}

#[test]
fn local_cache_corrupted_blob_is_evicted_and_replaced() {
    // Arrange: store a blob, then corrupt its bytes on disk.
    let dir = tempdir().unwrap();
    let local = LocalCache::open(dir.path()).unwrap();
    let payload = b"verified-content";
    let digest = local.put_bytes(payload).unwrap();
    let blob_path = local.blob_path(&digest.sha256).unwrap();
    let mut writable = fs::metadata(&blob_path).unwrap().permissions();
    #[cfg(unix)]
    writable.set_mode(0o644);
    #[cfg(not(unix))]
    writable.set_readonly(false);
    fs::set_permissions(&blob_path, writable).unwrap();
    fs::write(&blob_path, b"corrupted").unwrap();

    // Act: attempt to read corrupt blob, then re-store valid payload.
    let after_corrupt = local.get_bytes(&digest).unwrap();
    let restored_digest = local.put_bytes(payload).unwrap();
    let after_restore = local.get_bytes(&restored_digest).unwrap();

    // Assert: corrupt read returns None and re-store restores valid bytes.
    assert!(after_corrupt.is_none());
    assert_eq!(restored_digest, digest);
    assert_eq!(after_restore.unwrap(), payload);
}

#[test]
fn local_cache_materialize_tree_creates_readonly_dirs_and_files() {
    // Arrange: store two blobs and construct a TreeManifest with an executable and a data file.
    let dir = tempdir().unwrap();
    let local = LocalCache::open(dir.path()).unwrap();
    let lib_digest = local.put_bytes(b"lib-bytes").unwrap();
    let bin_digest = local.put_bytes(b"tool-bytes").unwrap();
    let manifest = TreeManifest::from_entries(vec![
        TreeEntry {
            rel_path: "bin/app".to_string(),
            digest: bin_digest,
            executable: true,
            symlink_target: None,
        },
        TreeEntry {
            rel_path: "lib/data.txt".to_string(),
            digest: lib_digest,
            executable: false,
            symlink_target: None,
        },
    ])
    .unwrap();

    // Act: materialize the immutable tree twice.
    let tree_dir = local.materialize_tree(&manifest).unwrap();
    let second_dir = local.materialize_tree(&manifest).unwrap();

    // Assert: materialization is idempotent, root is read-only, and file bytes match.
    assert_eq!(tree_dir, second_dir);
    assert!(fs::metadata(&tree_dir).unwrap().permissions().readonly());
    assert_eq!(fs::read(tree_dir.join("bin/app")).unwrap(), b"tool-bytes");
    assert_eq!(
        fs::read(tree_dir.join("lib/data.txt")).unwrap(),
        b"lib-bytes"
    );
}

#[test]
#[cfg(unix)]
fn local_cache_materialize_tree_creates_readonly_dirs_files_and_relative_symlink() {
    // Arrange: store two blobs and construct a TreeManifest with an executable file and symlink.
    let dir = tempdir().unwrap();
    let local = LocalCache::open(dir.path()).unwrap();
    let lib_digest = local.put_bytes(b"lib-bytes").unwrap();
    let bin_digest = local.put_bytes(b"#!/bin/sh\n").unwrap();
    let manifest = TreeManifest::from_entries(vec![
        TreeEntry {
            rel_path: "bin/app".to_string(),
            digest: bin_digest,
            executable: true,
            symlink_target: None,
        },
        TreeEntry {
            rel_path: "lib/libfoo.so".to_string(),
            digest: lib_digest,
            executable: false,
            symlink_target: None,
        },
        TreeEntry {
            rel_path: "lib/libfoo.so.1".to_string(),
            digest: Digest {
                sha256: sha256_bytes(b"libfoo.so"),
                size_bytes: 9,
            },
            executable: false,
            symlink_target: Some("libfoo.so".to_string()),
        },
    ])
    .unwrap();

    // Act: materialize the immutable tree twice.
    let tree_dir = local.materialize_tree(&manifest).unwrap();
    let second_dir = local.materialize_tree(&manifest).unwrap();

    // Assert: tree directories are 0555, executable bit is 0555, and symlink resolves inside tree.
    assert_eq!(tree_dir, second_dir);
    let tree_mode = fs::metadata(&tree_dir).unwrap().permissions().mode() & 0o777;
    let bin_dir_mode = fs::metadata(tree_dir.join("bin"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    let bin_mode = fs::metadata(tree_dir.join("bin/app"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(tree_mode, 0o555);
    assert_eq!(bin_dir_mode, 0o555);
    assert_eq!(bin_mode, 0o555);
    assert_eq!(
        fs::read_link(tree_dir.join("lib/libfoo.so.1")).unwrap(),
        Path::new("libfoo.so")
    );
    assert_eq!(
        fs::read(tree_dir.join("lib/libfoo.so.1")).unwrap(),
        b"lib-bytes"
    );
}

#[test]
fn local_cache_materialize_tree_rejects_chained_symlink_escape() {
    // Arrange: build a manifest where `a/b -> ..` and `x -> a/b/../escape` bypass naive depth checks.
    let dir = tempdir().unwrap();
    let local = LocalCache::open(dir.path()).unwrap();
    let manifest = TreeManifest {
        tree_digest: Digest {
            sha256: sha256_bytes(b"chained-escape"),
            size_bytes: 0,
        },
        entries: Arc::new(vec![
            TreeEntry {
                rel_path: "a/b".to_string(),
                digest: Digest {
                    sha256: sha256_bytes(b".."),
                    size_bytes: 2,
                },
                executable: false,
                symlink_target: Some("..".to_string()),
            },
            TreeEntry {
                rel_path: "x".to_string(),
                digest: Digest {
                    sha256: sha256_bytes(b"a/b/../escape"),
                    size_bytes: 13,
                },
                executable: false,
                symlink_target: Some("a/b/../escape".to_string()),
            },
        ]),
    };

    // Act: attempt to materialize the escaping chained symlink manifest.
    let result = local.materialize_tree(&manifest);

    // Assert: chained symlink escape is rejected.
    assert!(result.is_err());
}

#[test]
fn validate_sha256_uppercase_hex_returns_error() {
    // Arrange: construct a 64-character uppercase hex digest.
    let upper = "A".repeat(64);

    // Act: validate the digest string.
    let result = validate_sha256(&upper);

    // Assert: uppercase hex digests are rejected.
    assert!(result.is_err());
}

#[test]
fn layered_cache_action_cache_and_download_cache_hit_without_network() {
    // Arrange: configure a local cache with an isolated download cache containing a pre-seeded file.
    let state = tempdir().unwrap();
    let downloads = tempdir().unwrap();
    let payload = b"downloaded-archive-bytes";
    let digest = Digest {
        sha256: sha256_bytes(payload),
        size_bytes: payload.len() as u64,
    };
    fs::write(downloads.path().join(&digest.sha256), payload).unwrap();
    let local = LocalCache::open(state.path())
        .unwrap()
        .with_download_cache_dir(Some(downloads.path().to_path_buf()));
    let layered = LayeredCache::local_only(local);
    let action_digest = Digest {
        sha256: sha256_bytes(b"action-key"),
        size_bytes: 10,
    };

    // Act: resolve download from download cache and store/read an action result.
    let resolved = layered
        .resolve_download(&digest.sha256, Some(digest.size_bytes))
        .unwrap();
    let mut outputs = BTreeMap::new();
    outputs.insert(
        "out.bin".to_string(),
        ArtifactValue::File {
            digest: digest.clone(),
            executable: false,
        },
    );
    let result = ActionResultValue {
        action_digest: action_digest.sha256.clone(),
        outputs,
        duration_ms: 0,
    };
    layered.put_action_result(&action_digest, &result).unwrap();
    let cached = layered.get_action_result(&action_digest).unwrap();

    // Assert: download resolves into local CAS and action cache returns the stored result.
    assert_eq!(resolved, Some(digest.clone()));
    assert!(layered.contains(&digest).unwrap());
    assert_eq!(cached, Some(result));
}

#[test]
fn layered_cache_prefix_and_remap_canonical_outputs_round_trip() {
    // Arrange: an action result stored with short_path keys and a canonical owner prefix.
    let digest = Digest {
        sha256: sha256_bytes(b"payload"),
        size_bytes: 7,
    };
    let raw = ActionResultValue {
        action_digest: sha256_bytes(b"act"),
        outputs: BTreeMap::from([(
            "out.bin".to_string(),
            ArtifactValue::File {
                digest: digest.clone(),
                executable: true,
            },
        )]),
        duration_ms: 0,
    };

    // Act: prefix outputs for REAPI upload and remap back for another target owner.
    let prefixed = prefix_action_outputs(&raw, "weld-out/gen/cfg1/pkg/a");
    let remapped = remap_remote_outputs(
        prefixed.clone(),
        "weld-out/gen/cfg2/pkg/b",
        &["out.bin".to_string()],
    );

    // Assert: upload keys use canonical workspace paths and download remaps back to short_path.
    assert!(
        prefixed
            .outputs
            .contains_key("weld-out/gen/cfg1/pkg/a/out.bin")
    );
    assert_eq!(remapped, raw);
}

#[test]
fn remap_remote_outputs_strips_structured_prefix_and_prefers_longest_suffix() {
    // Arrange: one output with a structured canonical path and one falling back to overlapping suffixes.
    let digest = Digest {
        sha256: sha256_bytes(b"x"),
        size_bytes: 1,
    };
    let val = ArtifactValue::File {
        digest,
        executable: false,
    };
    let remote = ActionResultValue {
        action_digest: sha256_bytes(b"act2"),
        outputs: BTreeMap::from([
            (
                "weld-out/gen/cfg1/abcd1234/2/a/b/target/nested/out.bin".to_string(),
                val.clone(),
            ),
            ("other/sub/item.txt".to_string(), val),
        ]),
        duration_ms: 0,
    };

    // Act: remap with a different owner prefix and overlapping expected short paths.
    let remapped = remap_remote_outputs(
        remote,
        "weld-out/gen/cfg2/ffff0000/1/x/y",
        &["item.txt".to_string(), "sub/item.txt".to_string()],
    );

    // Assert: structured prefix strips cleanly and fallback picks longest matching short path.
    assert!(remapped.outputs.contains_key("nested/out.bin"));
    assert!(remapped.outputs.contains_key("sub/item.txt"));
}

#[test]
#[cfg(unix)]
fn existing_tree_dir_rejects_symlink_and_writable_directory_and_materialize_replaces_them() {
    // Arrange: seed a symlink and a writable directory under trees/ plus an external target directory.
    let dir = tempdir().unwrap();
    let local = LocalCache::open(dir.path()).unwrap();
    let trees_dir = dir.path().join("trees");
    let external = dir.path().join("external");
    fs::create_dir_all(&external).unwrap();
    fs::write(external.join("keep.txt"), b"keep").unwrap();
    let file_digest = local.put_bytes(b"clean-tree-file").unwrap();
    let manifest = TreeManifest::from_entries(vec![TreeEntry {
        rel_path: "sub/ok.txt".to_string(),
        digest: file_digest,
        executable: false,
        symlink_target: None,
    }])
    .unwrap();
    let tree_sha = manifest.tree_digest.sha256.clone();
    let symlink_sha = "a".repeat(64);
    symlink(&external, trees_dir.join(&symlink_sha)).unwrap();
    let writable_dir = trees_dir.join(&tree_sha);
    fs::create_dir_all(&writable_dir).unwrap();
    fs::set_permissions(&writable_dir, Permissions::from_mode(0o755)).unwrap();
    fs::write(writable_dir.join("partial.txt"), b"partial").unwrap();

    // Act: query both through read-only existing_tree_dir, then materialize the writable tree.
    let symlink_hit = local.existing_tree_dir(&symlink_sha).unwrap();
    let writable_hit = local.existing_tree_dir(&tree_sha).unwrap();
    let materialized = local.materialize_tree(&manifest).unwrap();

    // Assert: read-only probe returns None without touching external symlink targets, and materialize installs a 0555 tree.
    assert!(symlink_hit.is_none());
    assert!(writable_hit.is_none());
    assert!(external.join("keep.txt").is_file());
    assert_eq!(materialized, writable_dir);
    assert_eq!(
        fs::metadata(&materialized).unwrap().permissions().mode() & 0o777,
        0o555
    );
    assert_eq!(
        fs::metadata(materialized.join("sub"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o555
    );
    assert!(!materialized.join("partial.txt").exists());
    assert_eq!(
        fs::read(materialized.join("sub/ok.txt")).unwrap(),
        b"clean-tree-file"
    );
}

#[test]
#[cfg(unix)]
fn local_cache_flush_and_reopen_reuses_persisted_stamps_and_ignores_corrupt_file() {
    // Arrange: store a blob, flush verified stamps, and inspect the persisted stamp file.
    let dir = tempdir().unwrap();
    let local = LocalCache::open(dir.path()).unwrap();
    let digest = local.put_bytes(b"stamp-cached-payload").unwrap();
    let stamps_path = dir.path().join("cas/verified_stamps.bin");

    // Act: flush stamps, reopen cleanly, then reopen with force_verify and after corrupting stamps.
    local.flush_stamps().unwrap();
    let reopened = LocalCache::open(dir.path()).unwrap();
    let reopened_count = reopened.verified_stamp_count();
    let reopened_hit = reopened
        .verified_blob_path(&digest.sha256)
        .unwrap()
        .is_some();
    let forced = LocalCache::open(dir.path())
        .unwrap()
        .with_force_verify(true);
    fs::write(&stamps_path, b"corrupt-postcard").unwrap();
    let after_corrupt = LocalCache::open(dir.path()).unwrap();

    // Assert: valid stamps reload lazily on reopen, force_verify clears them, and corruption is ignored safely.
    assert!(stamps_path.is_file());
    assert_eq!(reopened_count, 1);
    assert!(reopened_hit);
    assert_eq!(forced.verified_stamp_count(), 0);
    assert_eq!(after_corrupt.verified_stamp_count(), 0);
    assert!(
        after_corrupt
            .verified_blob_path(&digest.sha256)
            .unwrap()
            .is_some()
    );
}

#[test]
#[cfg(unix)]
fn local_cache_is_materialized_from_cas_matches_hardlink_and_rejects_copy_or_mode_mismatch() {
    // Arrange: store a blob and materialize both a hardlink and an independent copy.
    let dir = tempdir().unwrap();
    let local = LocalCache::open(dir.path()).unwrap();
    let payload = b"hardlink-check-payload";
    let digest = local.put_bytes(payload).unwrap();
    let linked = dir.path().join("linked.bin");
    let copied = dir.path().join("copied.bin");
    local.get_to_file(&digest, &linked, false).unwrap();
    fs::write(&copied, payload).unwrap();

    // Act: check inode-and-mode fast path for hardlink, mismatched mode, copy, and missing file.
    let linked_match = local.is_materialized_from_cas(&digest, &linked, false);
    let mode_mismatch = local.is_materialized_from_cas(&digest, &linked, true);
    let copy_match = local.is_materialized_from_cas(&digest, &copied, false);
    let missing_match = local.is_materialized_from_cas(&digest, &dir.path().join("missing"), false);

    // Assert: only the matching hardlink hits the O(1) inode fast path.
    assert!(linked_match);
    assert!(!mode_mismatch);
    assert!(!copy_match);
    assert!(!missing_match);
}

#[test]
fn local_cache_put_file_with_known_digest_skips_temp_copy_when_cached_and_detects_edit() {
    // Arrange: seed CAS with a known source file and remove any leftover temp files.
    let dir = tempdir().unwrap();
    let local = LocalCache::open(dir.path()).unwrap();
    let src = dir.path().join("src.txt");
    fs::write(&src, b"known-content").unwrap();
    let expected = local.put_file(&src).unwrap();
    let tmp_dir = dir.path().join("cas/tmp");

    // Act: ingest unchanged file with known digest, then edit the file and ingest again.
    let reused = local
        .put_file_with_known_digest(&src, &expected.sha256, expected.size_bytes)
        .unwrap();
    let tmp_entries_after_reuse = fs::read_dir(&tmp_dir).unwrap().count();
    fs::write(&src, b"modified-content").unwrap();
    let changed = local
        .put_file_with_known_digest(&src, &expected.sha256, expected.size_bytes)
        .unwrap();

    // Assert: unchanged file returns expected digest cleanly; edit produces the new digest.
    assert_eq!(reused, expected);
    assert_eq!(tmp_entries_after_reuse, 0);
    assert_ne!(changed.sha256, expected.sha256);
    assert_eq!(changed.size_bytes, b"modified-content".len() as u64);
}

#[test]
#[cfg(unix)]
fn local_cache_observe_host_file_reuses_persisted_stamp_and_detects_edit() {
    // Arrange: observe a host binary file and flush the stamp cache to disk.
    let dir = tempdir().unwrap();
    let tool = dir.path().join("tool");
    fs::write(&tool, b"tool-v1").unwrap();
    let tool_str = tool.to_str().unwrap();
    let local = LocalCache::open(dir.path()).unwrap();
    let mut cold_stats = Stats::default();
    let obs1 = local.observe_host_file(tool_str, &mut cold_stats).unwrap();
    local.flush_stamps().unwrap();

    // Act: reopen and observe unchanged, then overwrite the host file and observe again.
    let reopened = LocalCache::open(dir.path()).unwrap();
    let mut warm_stats = Stats::default();
    let obs2 = reopened
        .observe_host_file(tool_str, &mut warm_stats)
        .unwrap();
    fs::write(&tool, b"tool-v2").unwrap();
    let mut dirty_stats = Stats::default();
    let obs3 = reopened
        .observe_host_file(tool_str, &mut dirty_stats)
        .unwrap();

    // Assert: warm observation skips hashing while edited file hashes and changes digest.
    assert_eq!(cold_stats.files_hashed, 1);
    assert_eq!(warm_stats.files_hashed, 0);
    assert_eq!(obs2, obs1);
    assert_eq!(dirty_stats.files_hashed, 1);
    assert_ne!(obs3, obs1);
    assert!(matches!(obs3, FileObservation::File { .. }));
}

#[cfg(unix)]
fn set_file_mtime(path: &Path, time: SystemTime) {
    let secs = match time.duration_since(UNIX_EPOCH) {
        Ok(after) => after.as_secs() as libc::time_t,
        Err(err) => -(err.duration().as_secs() as libc::time_t),
    };
    let times = [
        libc::timespec {
            tv_sec: secs,
            tv_nsec: 0,
        },
        libc::timespec {
            tv_sec: secs,
            tv_nsec: 0,
        },
    ];
    let c_path = CString::new(path.as_os_str().as_bytes()).unwrap();
    let rc = unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            c_path.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    assert_eq!(rc, 0);
}

#[test]
#[cfg(unix)]
fn cas_verify_touches_old_mtime_and_updates_stamp_without_rehash() {
    // Arrange: store a read-only CAS blob backdated by 48h with matching stamp in memory.
    let dir = tempdir().unwrap();
    let local = LocalCache::open(dir.path()).unwrap();
    let digest = local.put_bytes(b"aged-blob").unwrap();
    let blob_path = local.blob_path(&digest.sha256).unwrap();
    let old_time = SystemTime::now() - Duration::from_secs(48 * 3600);
    set_file_mtime(&blob_path, old_time);
    let old_meta = fs::symlink_metadata(&blob_path).unwrap();
    local
        .stamp_tables()
        .verified_blobs
        .insert(blob_path.clone(), BlobStamp::from_meta(&old_meta));
    local.stamps_dirty.store(false, Ordering::Release);

    // Act: verify the blob through the cache-hit path and inspect updated stamp and mtime.
    let verified = local.verified_blob_path(&digest.sha256).unwrap();

    // Assert: mtime is refreshed, stamp tracks fresh metadata, and reopened cache avoids rehash.
    assert_eq!(verified.as_deref(), Some(blob_path.as_path()));
    let fresh_meta = fs::symlink_metadata(&blob_path).unwrap();
    let age = SystemTime::now()
        .duration_since(fresh_meta.modified().unwrap())
        .unwrap();
    assert!(age < Duration::from_secs(60));
    assert_eq!(
        *local.stamp_tables().verified_blobs.get(&blob_path).unwrap(),
        BlobStamp::from_meta(&fresh_meta)
    );
    local.flush_stamps().unwrap();
    let reopened = LocalCache::open(dir.path()).unwrap();
    let _ = reopened.verified_blob_path(&digest.sha256).unwrap();
    assert!(!reopened.stamps_dirty.load(Ordering::Acquire));
}

#[test]
#[cfg(unix)]
fn local_cache_get_bytes_touches_old_mtime_and_updates_stamp() {
    // Arrange: store a read-only CAS blob backdated by 48h with matching stamp in memory.
    let dir = tempdir().unwrap();
    let local = LocalCache::open(dir.path()).unwrap();
    let payload = b"aged-get-bytes-blob";
    let digest = local.put_bytes(payload).unwrap();
    let blob_path = local.blob_path(&digest.sha256).unwrap();
    let old_time = SystemTime::now() - Duration::from_secs(48 * 3600);
    set_file_mtime(&blob_path, old_time);
    let old_meta = fs::symlink_metadata(&blob_path).unwrap();
    local
        .stamp_tables()
        .verified_blobs
        .insert(blob_path.clone(), BlobStamp::from_meta(&old_meta));
    local.stamps_dirty.store(false, Ordering::Release);

    // Act: read the blob via get_bytes.
    let read_back = local.get_bytes(&digest).unwrap();

    // Assert: bytes match, mtime is refreshed, and verified stamp tracks fresh metadata.
    assert_eq!(read_back.as_deref(), Some(payload.as_slice()));
    let fresh_meta = fs::symlink_metadata(&blob_path).unwrap();
    let age = SystemTime::now()
        .duration_since(fresh_meta.modified().unwrap())
        .unwrap();
    assert!(age < Duration::from_secs(60));
    assert_eq!(
        *local.stamp_tables().verified_blobs.get(&blob_path).unwrap(),
        BlobStamp::from_meta(&fresh_meta)
    );
}

#[test]
fn local_cache_reads_size_mismatch_preserves_valid_blob() {
    // Arrange: store a valid blob and construct a digest with the right hash but wrong size.
    let dir = tempdir().unwrap();
    let local = LocalCache::open(dir.path()).unwrap();
    let payload = b"valid-shared-blob";
    let good = local.put_bytes(payload).unwrap();
    let bad = Digest {
        sha256: good.sha256.clone(),
        size_bytes: good.size_bytes + 5,
    };
    let dest = dir.path().join("out.bin");

    // Act: read via get_bytes and get_to_file using the mismatched size, then read with the good digest.
    let miss_bytes = local.get_bytes(&bad).unwrap();
    let miss_file = local.get_to_file(&bad, &dest, false).unwrap();
    let still_present = local.get_bytes(&good).unwrap();

    // Assert: mismatched reads return None/false without deleting the valid CAS blob.
    assert!(miss_bytes.is_none());
    assert!(!miss_file);
    assert_eq!(still_present.as_deref(), Some(payload.as_slice()));
}

#[test]
fn local_cache_get_action_result_mismatched_digest_evicts_entry() {
    // Arrange: store an action result under key_a whose embedded action_digest is key_b.
    let dir = tempdir().unwrap();
    let local = LocalCache::open(dir.path()).unwrap();
    let key_a = Digest {
        sha256: sha256_bytes(b"action-a"),
        size_bytes: 8,
    };
    let key_b_sha = sha256_bytes(b"action-b");
    let mismatched = ActionResultValue {
        action_digest: key_b_sha,
        outputs: BTreeMap::new(),
        duration_ms: 1,
    };
    local.put_action_result(&key_a, &mismatched).unwrap();
    let entry_path = dir
        .path()
        .join("ac/sha256")
        .join(&key_a.sha256[..2])
        .join(format!("{}.bin", key_a.sha256));

    // Act: look up key_a through the local action cache.
    let fetched = local.get_action_result(&key_a).unwrap();

    // Assert: mismatched entry is rejected and evicted from disk.
    assert!(fetched.is_none());
    assert!(!entry_path.exists());
}

#[test]
fn local_cache_remove_source_stamp_uninitialized_evicts_persisted_entry() {
    // Arrange: persist a source stamp for an existing file, then reopen with uninitialized stamp tables.
    let dir = tempdir().unwrap();
    let src = dir.path().join("src.rs");
    fs::write(&src, b"fn main() {}").unwrap();
    let meta = fs::symlink_metadata(&src).unwrap();
    let sha = sha256_bytes(b"fn main() {}");
    let initial = LocalCache::open(dir.path()).unwrap();
    initial.record_source_stamp(&src, &meta, &sha);
    initial.flush_stamps().unwrap();
    let reopened = LocalCache::open(dir.path()).unwrap();

    // Act: remove the source stamp before initializing stamp_tables, flush, and reopen again.
    reopened.remove_source_stamp(&src);
    reopened.flush_stamps().unwrap();
    let verified = LocalCache::open(dir.path()).unwrap();
    let hit = verified.lookup_source_stamp(&src, &meta);

    // Assert: stale persisted source stamp is removed and does not survive reload.
    assert!(hit.is_none());
}

#[test]
fn local_cache_ingest_download_cache_size_mismatch_skips_cas_write() {
    // Arrange: seed the download cache with bytes whose hash matches but expected_size disagrees.
    let state = tempdir().unwrap();
    let downloads = tempdir().unwrap();
    let payload = b"wrong-size-download";
    let sha = sha256_bytes(payload);
    fs::write(downloads.path().join(&sha), payload).unwrap();
    let local = LocalCache::open(state.path())
        .unwrap()
        .with_download_cache_dir(Some(downloads.path().to_path_buf()));

    // Act: ingest with an incorrect expected size.
    let ingested = local
        .ingest_from_download_cache(&sha, Some(payload.len() as u64 + 1))
        .unwrap();

    // Assert: ingest returns None and never writes the blob into CAS.
    assert!(ingested.is_none());
    assert!(local.verified_blob_path(&sha).unwrap().is_none());
}

#[test]
#[cfg(unix)]
fn local_cache_materialize_empty_tree_preserves_inode() {
    // Arrange: build an empty TreeManifest and materialize it once.
    let dir = tempdir().unwrap();
    let local = LocalCache::open(dir.path()).unwrap();
    let manifest = TreeManifest::from_entries(Vec::new()).unwrap();
    let first = local.materialize_tree(&manifest).unwrap();
    let first_ino = fs::symlink_metadata(&first).unwrap().ino();

    // Act: materialize the same empty TreeManifest a second time.
    let second = local.materialize_tree(&manifest).unwrap();
    let second_meta = fs::symlink_metadata(&second).unwrap();

    // Assert: empty read-only directory is reused without replacing its inode.
    assert_eq!(second, first);
    assert_eq!(second_meta.ino(), first_ino);
    assert_eq!(second_meta.permissions().mode() & 0o777, 0o555);
}

#[derive(Default)]
struct RecordingRemote {
    fetched_batches: Mutex<Vec<Vec<Digest>>>,
    saw_local_in_action_lookup: Mutex<Vec<bool>>,
    payloads: Mutex<BTreeMap<String, Vec<u8>>>,
}

impl RemoteCache for RecordingRemote {
    fn clear_known_remote_blobs(&self) {}

    fn find_missing_blobs(&self, _digests: &[Digest]) -> anyhow::Result<Vec<Digest>> {
        Ok(Vec::new())
    }

    fn get_blob(&self, _digest: &Digest) -> anyhow::Result<Option<Vec<u8>>> {
        Ok(None)
    }

    fn get_blob_to_local(&self, _digest: &Digest, _local: &LocalCache) -> anyhow::Result<bool> {
        Ok(false)
    }

    fn batch_download_to_local(
        &self,
        digests: &[Digest],
        local: &LocalCache,
    ) -> anyhow::Result<bool> {
        self.fetched_batches.lock().push(digests.to_vec());
        let payloads = self.payloads.lock();
        for digest in digests {
            let Some(bytes) = payloads.get(&digest.sha256) else {
                return Ok(false);
            };
            local.put_bytes(bytes)?;
        }
        Ok(true)
    }

    fn get_action_result_with_local(
        &self,
        action_digest: &Digest,
        local: Option<&LocalCache>,
    ) -> anyhow::Result<Option<ActionResultValue>> {
        self.saw_local_in_action_lookup.lock().push(local.is_some());
        Ok(Some(ActionResultValue {
            action_digest: action_digest.sha256.clone(),
            outputs: BTreeMap::new(),
            duration_ms: 0,
        }))
    }

    fn upload_action_result(
        &self,
        _action_digest: &Digest,
        _result: &ActionResultValue,
        _local: &LocalCache,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

#[test]
fn layered_cache_materialize_tree_deduplicates_remote_fetches() {
    // Arrange: build a TreeManifest where two files share one remote-only digest.
    let dir = tempdir().unwrap();
    let local = LocalCache::open(dir.path()).unwrap();
    let payload = b"shared-tree-content";
    let digest = Digest {
        sha256: sha256_bytes(payload),
        size_bytes: payload.len() as u64,
    };
    let remote = Arc::new(RecordingRemote::default());
    remote
        .payloads
        .lock()
        .insert(digest.sha256.clone(), payload.to_vec());
    let layered = LayeredCache::from_shared_local(Arc::new(local), Some(remote.clone()), false);
    let manifest = TreeManifest::from_entries(vec![
        TreeEntry {
            rel_path: "a.txt".to_string(),
            digest: digest.clone(),
            executable: false,
            symlink_target: None,
        },
        TreeEntry {
            rel_path: "b.txt".to_string(),
            digest: digest.clone(),
            executable: false,
            symlink_target: None,
        },
    ])
    .unwrap();

    // Act: materialize the tree through LayeredCache.
    let tree_dir = layered.materialize_tree(&manifest).unwrap();

    // Assert: remote batch fetch receives the shared digest exactly once.
    let batches = remote.fetched_batches.lock();
    assert_eq!(batches.len(), 1);
    assert_eq!(batches[0], vec![digest]);
    assert_eq!(fs::read(tree_dir.join("a.txt")).unwrap(), payload);
    assert_eq!(fs::read(tree_dir.join("b.txt")).unwrap(), payload);
}

#[test]
fn layered_cache_action_cache_get_passes_local_cache_to_remote() {
    // Arrange: create a LayeredCache backed by a recording remote backend.
    let dir = tempdir().unwrap();
    let local = Arc::new(LocalCache::open(dir.path()).unwrap());
    let remote = Arc::new(RecordingRemote::default());
    let layered = LayeredCache::from_shared_local(local, Some(remote.clone()), false);
    let action_digest = Digest {
        sha256: sha256_bytes(b"action-with-local"),
        size_bytes: 17,
    };

    // Act: fetch action result through ActionCache::get_action_result.
    let result = layered.get_action_result(&action_digest).unwrap();

    // Assert: remote lookup receives Some(&local) so directory Tree blobs can be cached locally.
    assert!(result.is_some());
    assert_eq!(*remote.saw_local_in_action_lookup.lock(), vec![true]);
}

#[test]
#[cfg(unix)]
fn local_cache_force_verify_preserves_persisted_stamps_on_flush() {
    // Arrange: persist verified blob, source, and host stamps to disk.
    let dir = tempdir().unwrap();
    let src = dir.path().join("src.txt");
    fs::write(&src, b"source-v1").unwrap();
    let src_meta = fs::symlink_metadata(&src).unwrap();
    let src_sha = sha256_bytes(b"source-v1");
    let local = LocalCache::open(dir.path()).unwrap();
    let first = local.put_bytes(b"persisted-blob").unwrap();
    local.record_source_stamp(&src, &src_meta, &src_sha);
    let mut stats = Stats::default();
    let _ = local
        .observe_host_file(src.to_str().unwrap(), &mut stats)
        .unwrap();
    local.flush_stamps().unwrap();

    // Act: mutate cache state under force_verify and call flush_stamps.
    let forced = LocalCache::open(dir.path())
        .unwrap()
        .with_force_verify(true);
    let _ = forced.put_bytes(b"forced-blob").unwrap();
    let _ = forced.verified_blob_path(&first.sha256).unwrap();
    forced.record_source_stamp(&src, &src_meta, &src_sha);
    let _ = forced
        .observe_host_file(src.to_str().unwrap(), &mut stats)
        .unwrap();
    forced.flush_stamps().unwrap();
    let reopened = LocalCache::open(dir.path()).unwrap();
    let mut warm_stats = Stats::default();
    let host_obs = reopened
        .observe_host_file(src.to_str().unwrap(), &mut warm_stats)
        .unwrap();

    // Assert: original persisted blob, source, and host stamps remain intact.
    assert_eq!(reopened.verified_stamp_count(), 1);
    assert!(reopened.lookup_source_stamp(&src, &src_meta).is_some());
    assert_eq!(warm_stats.files_hashed, 0);
    assert!(matches!(host_obs, FileObservation::File { .. }));
}

#[test]
fn local_cache_ingest_download_cache_corrupt_bytes_skips_cas_write() {
    // Arrange: seed the download cache with matching length but corrupted bytes.
    let state = tempdir().unwrap();
    let downloads = tempdir().unwrap();
    let expected_sha = sha256_bytes(b"expected");
    let corrupt = b"corrupt!";
    let corrupt_sha = sha256_bytes(corrupt);
    let cached_path = downloads.path().join(&expected_sha);
    fs::write(&cached_path, corrupt).unwrap();
    let local = LocalCache::open(state.path())
        .unwrap()
        .with_download_cache_dir(Some(downloads.path().to_path_buf()));

    // Act: attempt to ingest the corrupt download-cache entry.
    let ingested = local
        .ingest_from_download_cache(&expected_sha, Some(corrupt.len() as u64))
        .unwrap();

    // Assert: corrupt file is removed and never installed into CAS under its wrong hash.
    assert!(ingested.is_none());
    assert!(!cached_path.exists());
    assert!(local.verified_blob_path(&corrupt_sha).unwrap().is_none());
}

#[test]
fn local_cache_materialize_tree_size_mismatch_preserves_cas_blob() {
    // Arrange: store a valid blob and build a TreeManifest with wrong size_bytes for its hash.
    let dir = tempdir().unwrap();
    let local = LocalCache::open(dir.path()).unwrap();
    let payload = b"shared-tree-blob";
    let good = local.put_bytes(payload).unwrap();
    let manifest = TreeManifest::from_entries(vec![TreeEntry {
        rel_path: "file.txt".to_string(),
        digest: Digest {
            sha256: good.sha256.clone(),
            size_bytes: good.size_bytes + 7,
        },
        executable: false,
        symlink_target: None,
    }])
    .unwrap();

    // Act: attempt to materialize the manifest with mismatched size_bytes.
    let result = local.materialize_tree(&manifest);

    // Assert: materialization fails without deleting the valid CAS blob.
    assert!(result.is_err());
    assert_eq!(
        local.get_bytes(&good).unwrap().as_deref(),
        Some(payload.as_slice())
    );
}

#[test]
fn local_cache_action_cache_directory_manifest_round_trips() {
    // Arrange: build an ActionResultValue containing a Directory output with a TreeManifest.
    let dir = tempdir().unwrap();
    let local = LocalCache::open(dir.path()).unwrap();
    let file_digest = local.put_bytes(b"dir-payload").unwrap();
    let manifest = TreeManifest::from_entries(vec![TreeEntry {
        rel_path: "nested/out.txt".to_string(),
        digest: file_digest,
        executable: false,
        symlink_target: None,
    }])
    .unwrap();
    let action_digest = Digest {
        sha256: sha256_bytes(b"dir-action"),
        size_bytes: 10,
    };
    let result = ActionResultValue {
        action_digest: action_digest.sha256.clone(),
        outputs: BTreeMap::from([("out_dir".to_string(), ArtifactValue::Directory { manifest })]),
        duration_ms: 42,
    };

    // Act: write and read back the action cache entry.
    local.put_action_result(&action_digest, &result).unwrap();
    let loaded = local.get_action_result(&action_digest).unwrap();

    // Assert: directory output and manifest round-trip losslessly.
    assert_eq!(loaded, Some(result));
}

#[cfg(unix)]
#[test]
fn put_file_with_mode_executable_stores_only_in_exec_shard_without_duplicating() {
    // Arrange: write a script file and open a fresh local cache.
    let dir = tempdir().unwrap();
    let local = LocalCache::open(dir.path()).unwrap();
    let src = dir.path().join("tool.sh");
    let payload = b"#!/bin/sh\necho ok\n";
    fs::write(&src, payload).unwrap();

    // Act: ingest as executable and read through contains_blob, get_bytes, and get_to_file.
    let digest = local.put_file_with_mode(&src, true).unwrap();
    let exec_path = local.exec_blob_path(&digest.sha256).unwrap();
    let ro_path = local.blob_path(&digest.sha256).unwrap();
    let dest = dir.path().join("out/tool.sh");
    let exists = local.contains_blob(&digest).unwrap();
    let bytes = local.get_bytes(&digest).unwrap();
    let materialized = local.get_to_file(&digest, &dest, true).unwrap();

    // Assert: blob lives exclusively in cas/exec (0o555) and materializes cleanly to executable dest.
    assert!(exec_path.is_file());
    assert!(!ro_path.exists());
    assert_eq!(
        fs::metadata(&exec_path).unwrap().permissions().mode() & 0o777,
        0o555
    );
    assert!(exists);
    assert_eq!(bytes.as_deref(), Some(&payload[..]));
    assert!(materialized);
    assert_eq!(fs::read(&dest).unwrap(), payload);
    assert_eq!(
        fs::metadata(&dest).unwrap().permissions().mode() & 0o111,
        0o111
    );
    if cfg!(target_os = "macos") {
        // Executables copy on macOS so `dyld` `F_GETPATH` never resolves into `cas/exec/`.
        assert!(!local.is_materialized_from_cas(&digest, &dest, true));
    } else {
        assert!(local.is_materialized_from_cas(&digest, &dest, true));
    }
}

#[cfg(unix)]
#[test]
fn get_to_file_cross_mode_collision_copies_cleanly_between_peer_shards() {
    // Arrange: store one payload exclusively in cas/exec and another exclusively in cas/sha256.
    let dir = tempdir().unwrap();
    let local = LocalCache::open(dir.path()).unwrap();
    let exec_src = dir.path().join("exec.bin");
    let ro_src = dir.path().join("ro.bin");
    fs::write(&exec_src, b"exec-peer-payload").unwrap();
    fs::write(&ro_src, b"ro-peer-payload").unwrap();
    let exec_digest = local.put_file_with_mode(&exec_src, true).unwrap();
    let ro_digest = local.put_file_with_mode(&ro_src, false).unwrap();
    let exec_as_ro = dir.path().join("out/exec_as_ro");
    let ro_as_exec = dir.path().join("out/ro_as_exec");

    // Act: materialize each blob with the opposite executable bit.
    let ok_exec_to_ro = local.get_to_file(&exec_digest, &exec_as_ro, false).unwrap();
    let ok_ro_to_exec = local.get_to_file(&ro_digest, &ro_as_exec, true).unwrap();

    // Assert: opposite-mode materializations copy without mutating or duplicating peer shards.
    assert!(ok_exec_to_ro);
    assert!(ok_ro_to_exec);
    assert_eq!(fs::read(&exec_as_ro).unwrap(), b"exec-peer-payload");
    assert_eq!(fs::read(&ro_as_exec).unwrap(), b"ro-peer-payload");
    assert_eq!(
        fs::metadata(&exec_as_ro).unwrap().permissions().mode() & 0o777,
        0o644
    );
    assert_eq!(
        fs::metadata(&ro_as_exec).unwrap().permissions().mode() & 0o777,
        0o755
    );
    assert!(!local.is_materialized_from_cas(&exec_digest, &exec_as_ro, false));
    assert!(!local.is_materialized_from_cas(&ro_digest, &ro_as_exec, true));
    assert!(!local.blob_path(&exec_digest.sha256).unwrap().exists());
    assert!(!local.exec_blob_path(&ro_digest.sha256).unwrap().exists());
    assert_eq!(
        fs::metadata(local.exec_blob_path(&exec_digest.sha256).unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o555
    );
    assert_eq!(
        fs::metadata(local.blob_path(&ro_digest.sha256).unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o444
    );
}

#[cfg(unix)]
#[test]
fn local_cache_pre_epoch_mtime_flushes_stamps_without_error() {
    // Arrange: create a host file backdated before UNIX_EPOCH and open a local cache.
    let dir = tempdir().unwrap();
    let local = LocalCache::open(dir.path()).unwrap();
    let host_file = dir.path().join("old.txt");
    fs::write(&host_file, b"ancient-file").unwrap();
    set_file_mtime(&host_file, UNIX_EPOCH - Duration::from_secs(86_400));
    let mut stats = Stats::default();
    let stamp = BlobStamp::from_meta(&fs::metadata(&host_file).unwrap());

    // Act: observe the file and flush the stamp cache.
    let obs = local
        .observe_host_file(host_file.to_str().unwrap(), &mut stats)
        .unwrap();
    let flush_result = local.flush_stamps();

    // Assert: pre-epoch mtime normalizes to None and flush succeeds without poisoning dirty state.
    assert_eq!(stamp.mtime, None);
    assert!(matches!(obs, FileObservation::File { .. }));
    assert!(flush_result.is_ok());
    assert!(!local.stamps_dirty.load(Ordering::Acquire));
}

#[cfg(unix)]
#[test]
fn local_cache_verified_blob_rejects_executable_file_in_readonly_shard() {
    // Arrange: store a read-only blob in cas/sha256 and chmod it executable behind the cache's back.
    let dir = tempdir().unwrap();
    let local = LocalCache::open(dir.path()).unwrap();
    let digest = local.put_bytes(b"corrupted-mode").unwrap();
    let ro_path = local.blob_path(&digest.sha256).unwrap();
    fs::set_permissions(&ro_path, Permissions::from_mode(0o555)).unwrap();

    // Act: request the blob from the non-executable shard.
    let found = local
        .verified_blob_with_meta_for_mode(&digest.sha256, false)
        .unwrap();

    // Assert: mismatched executable bit in cas/sha256 is rejected and evicted.
    assert!(found.is_none());
    assert!(!ro_path.exists());
}

#[test]
fn order_symlinks_after_targets_intermediate_dir_symlink_prefix_orders_target_first() {
    // Arrange: a symlink targeting a path through another directory symlink listed later.
    let mut symlinks = vec![
        ("a_link".to_string(), "z_dir/subdir"),
        ("z_dir".to_string(), "real_dir"),
    ];

    // Act: order symlinks so targets and directory symlink prefixes precede dependents.
    order_symlinks_after_targets(&mut symlinks);

    // Assert: the directory symlink prefix is created before the link traversing through it.
    assert_eq!(
        symlinks,
        vec![
            ("z_dir".to_string(), "real_dir"),
            ("a_link".to_string(), "z_dir/subdir"),
        ]
    );
}
