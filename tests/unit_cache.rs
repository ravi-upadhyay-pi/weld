use std::collections::BTreeMap;
#[cfg(unix)]
use std::ffi::CString;
use std::fs;
#[cfg(unix)]
use std::fs::Permissions;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::fs::symlink;
#[cfg(unix)]
use std::path::Path;
#[cfg(unix)]
use std::sync::atomic::Ordering;
#[cfg(unix)]
use std::time::Duration;
#[cfg(unix)]
use std::time::SystemTime;
#[cfg(unix)]
use std::time::UNIX_EPOCH;

use tempfile::tempdir;

use super::ActionCache;
use super::CasStore;
use super::LayeredCache;
use super::local::LocalCache;
use super::local::validate_sha256;
use super::prefix_action_outputs;
use super::remap_remote_outputs;
#[cfg(unix)]
use super::stamps::BlobStamp;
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
    let manifest = TreeManifest::from_entries(vec![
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
    ])
    .unwrap();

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
    let secs = time.duration_since(UNIX_EPOCH).unwrap().as_secs() as libc::time_t;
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
