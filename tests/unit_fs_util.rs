use std::fs;
use std::os::unix::fs::symlink;

use tempfile::TempDir;

use super::atomic_write_bytes;
use super::blake3_file;
use super::check_no_symlinks;
use super::copy_dir_recursive;
use super::format_cycle;
use super::is_executable;
use super::link_or_copy_file;
use super::remove_if_exists;
use super::set_readonly_mode;
use super::sha256_bytes;
use super::sha256_file;

#[test]
fn sha256_file_multi_chunk_matches_in_memory_digest() {
    // Arrange: write a payload spanning more than two 64KB streaming chunks.
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("payload.bin");
    let data = vec![b'w'; 150_000];
    fs::write(&path, &data).unwrap();

    // Act: stream-hash the file and compare with direct slice hashing.
    let (digest, size) = sha256_file(&path).unwrap();

    // Assert: digest and byte count match exactly.
    assert_eq!(digest, sha256_bytes(&data));
    assert_eq!(size, data.len() as u64);
}

#[test]
fn blake3_file_multi_chunk_matches_crate_hash() {
    // Arrange: write a payload spanning multiple streaming chunks.
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("blob.bin");
    let data = vec![b'z'; 140_000];
    fs::write(&path, &data).unwrap();

    // Act: compute the streaming BLAKE3 digest.
    let (digest, size) = blake3_file(&path).unwrap();

    // Assert: digest and size match direct blake3 hashing.
    assert_eq!(digest, blake3::hash(&data).to_hex().to_string());
    assert_eq!(size, data.len() as u64);
}

#[test]
fn check_no_symlinks_symlink_component_returns_error() {
    // Arrange: create a directory symlink inside root pointing elsewhere.
    let dir = TempDir::new().unwrap();
    let target = dir.path().join("real");
    fs::create_dir(&target).unwrap();
    symlink(&target, dir.path().join("link")).unwrap();

    // Act: validate a path traversing the symlink and a clean relative path.
    let bad = check_no_symlinks(dir.path(), "link/file.txt");
    let good = check_no_symlinks(dir.path(), "real/file.txt");

    // Assert: symlink component is rejected while clean path is accepted.
    assert!(bad.is_err());
    assert_eq!(good.unwrap(), dir.path().join("real/file.txt"));
}

#[test]
fn atomic_write_and_readonly_remove_readonly_file_succeeds() {
    // Arrange: write an executable file and mark it read-only.
    let dir = TempDir::new().unwrap();
    let dest = dir.path().join("nested/tool.sh");
    atomic_write_bytes(&dest, b"echo hi\n", true).unwrap();
    set_readonly_mode(&dest, true).unwrap();

    // Act: inspect executable bit and then remove the file and a missing sibling.
    let executable = is_executable(&fs::metadata(&dest).unwrap());
    remove_if_exists(&dest).unwrap();
    remove_if_exists(&dir.path().join("missing")).unwrap();

    // Assert: executable bit preserved and removal handles readonly and missing paths.
    assert!(executable);
    assert!(!dest.exists());
}

#[test]
fn link_or_copy_file_mismatched_mode_preserves_source_permissions() {
    // Arrange: create a non-executable read-only source file.
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("src.dat");
    let dest = dir.path().join("out/exec.bin");
    atomic_write_bytes(&src, b"data", false).unwrap();
    set_readonly_mode(&src, false).unwrap();

    // Act: materialize destination requiring executable mode.
    link_or_copy_file(&src, &dest, true).unwrap();

    // Assert: destination is executable while source remains non-executable.
    assert!(is_executable(&fs::metadata(&dest).unwrap()));
    assert!(!is_executable(&fs::metadata(&src).unwrap()));
    assert_eq!(fs::read(&dest).unwrap(), b"data");
}

#[test]
fn copy_dir_recursive_regular_tree_copies_contents_and_rejects_symlink() {
    // Arrange: create a nested source directory and a second directory containing a symlink.
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("src");
    let dest = dir.path().join("dest");
    atomic_write_bytes(&src.join("sub/file.txt"), b"hello", false).unwrap();
    let bad_src = dir.path().join("bad");
    fs::create_dir(&bad_src).unwrap();
    symlink(src.join("sub/file.txt"), bad_src.join("link.txt")).unwrap();

    // Act: copy both trees.
    copy_dir_recursive(&src, &dest).unwrap();
    let bad_result = copy_dir_recursive(&bad_src, &dir.path().join("bad_dest"));

    // Assert: regular files copy cleanly and symlinked source fails.
    assert_eq!(
        fs::read_to_string(dest.join("sub/file.txt")).unwrap(),
        "hello"
    );
    assert!(bad_result.is_err());
}

#[test]
fn format_cycle_repeated_middle_node_renders_loop_only() {
    // Arrange: a traversal stack where node `b` repeats.
    let stack = ["a", "b", "c"];

    // Act: format the detected cycle.
    let text = format_cycle(&stack, &"b");

    // Assert: prefix before the cycle is trimmed and repeated node closes the loop.
    assert_eq!(text, "b -> c -> b");
}
