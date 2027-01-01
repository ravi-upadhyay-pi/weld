use std::fs;
#[cfg(unix)]
use std::fs::Permissions;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::path::Path;

use tempfile::TempDir;

use super::atomic_write_bytes;
#[cfg(unix)]
use super::check_no_symlinks;
use super::copy_dir_recursive;
use super::is_executable;
use super::link_or_copy_file;
use super::remove_if_exists;
use super::require_parent;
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

    // Act: stream-hash the file.
    let (digest, size) = sha256_file(&path).unwrap();

    // Assert: digest and byte count match direct slice hashing.
    assert_eq!(digest, sha256_bytes(&data));
    assert_eq!(size, data.len() as u64);
}

#[test]
fn require_parent_cwd_relative_path_returns_dot() {
    // Arrange: a bare filename with no directory separator.
    let path = Path::new("baseline.sqlite");

    // Act: resolve its parent directory.
    let parent = require_parent(path).unwrap();

    // Assert: cwd-relative paths map to `.`.
    assert_eq!(parent, Path::new("."));
}

#[test]
#[cfg(unix)]
fn check_no_symlinks_symlink_component_returns_error() {
    // Arrange: create a directory symlink inside root pointing elsewhere.
    let dir = TempDir::new().unwrap();
    let target = dir.path().join("real");
    fs::create_dir(&target).unwrap();
    symlink(&target, dir.path().join("link")).unwrap();

    // Act: validate a path traversing the symlink.
    let result = check_no_symlinks(dir.path(), "link/file.txt");

    // Assert: symlink component is rejected.
    assert!(result.is_err());
}

#[test]
#[cfg(unix)]
fn check_no_symlinks_clean_relative_path_returns_joined_path() {
    // Arrange: create a regular subdirectory with no symlinks.
    let dir = TempDir::new().unwrap();
    fs::create_dir(dir.path().join("real")).unwrap();

    // Act: validate a clean relative path under root.
    let resolved = check_no_symlinks(dir.path(), "real/file.txt").unwrap();

    // Assert: resolved path matches the joined location.
    assert_eq!(resolved, dir.path().join("real/file.txt"));
}

#[test]
fn atomic_write_bytes_executable_flag_persists_file_and_mode() {
    // Arrange: choose a nested destination path inside a fresh temp dir.
    let dir = TempDir::new().unwrap();
    let dest = dir.path().join("nested/tool.bin");

    // Act: write executable bytes atomically.
    atomic_write_bytes(&dest, b"echo hi\n", true).unwrap();

    // Assert: file contents match and executable bit is set on Unix.
    assert_eq!(fs::read(&dest).unwrap(), b"echo hi\n");
    #[cfg(unix)]
    assert!(is_executable(&fs::metadata(&dest).unwrap()));
}

#[test]
fn remove_if_exists_missing_path_returns_ok() {
    // Arrange: path pointing to a non-existent entry.
    let dir = TempDir::new().unwrap();
    let missing = dir.path().join("missing");

    // Act: remove the missing path.
    let result = remove_if_exists(&missing);

    // Assert: missing paths are ignored cleanly.
    assert!(result.is_ok());
}

#[test]
#[cfg(unix)]
fn remove_if_exists_hardlinked_readonly_file_preserves_cas_inode_mode() {
    // Arrange: create a read-only CAS file and hardlink it into a read-only directory.
    let dir = TempDir::new().unwrap();
    let cas_file = dir.path().join("cas.blob");
    let tree_dir = dir.path().join("tree");
    let linked = tree_dir.join("item.bin");
    atomic_write_bytes(&cas_file, b"immutable", false).unwrap();
    set_readonly_mode(&cas_file, false).unwrap();
    fs::create_dir(&tree_dir).unwrap();
    link_or_copy_file(&cas_file, &linked, false).unwrap();
    fs::set_permissions(&tree_dir, Permissions::from_mode(0o555)).unwrap();

    // Act: remove the read-only directory holding the hardlink.
    remove_if_exists(&tree_dir).unwrap();

    // Assert: directory is removed while the shared CAS inode stays 0o444.
    assert!(!tree_dir.exists());
    assert_eq!(
        fs::metadata(&cas_file).unwrap().permissions().mode() & 0o777,
        0o444
    );
}

#[test]
#[cfg(unix)]
fn remove_if_exists_readonly_directory_succeeds() {
    // Arrange: create a 0o555 directory containing a nested 0o555 subdirectory.
    let dir = TempDir::new().unwrap();
    let outer = dir.path().join("outer");
    let inner = outer.join("inner");
    fs::create_dir_all(&inner).unwrap();
    fs::write(inner.join("data.txt"), b"x").unwrap();
    fs::set_permissions(&inner, Permissions::from_mode(0o555)).unwrap();
    fs::set_permissions(&outer, Permissions::from_mode(0o555)).unwrap();

    // Act: remove the read-only directory tree.
    remove_if_exists(&outer).unwrap();

    // Assert: entire directory tree is removed.
    assert!(!outer.exists());
}

#[test]
fn link_or_copy_file_same_path_returns_ok_without_truncating() {
    // Arrange: create a regular file with known contents.
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("same.dat");
    atomic_write_bytes(&file, b"keep-me", false).unwrap();

    // Act: link or copy the file onto itself.
    link_or_copy_file(&file, &file, false).unwrap();

    // Assert: file contents remain intact.
    assert_eq!(fs::read(&file).unwrap(), b"keep-me");
}

#[cfg(unix)]
#[test]
fn link_or_copy_file_same_path_mode_mismatch_replaces_without_mutating_hardlink() {
    // Arrange: create a non-executable read-only file with a sibling hardlink to the same inode.
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("same.bin");
    let sibling = dir.path().join("sibling.bin");
    atomic_write_bytes(&file, b"payload", false).unwrap();
    set_readonly_mode(&file, false).unwrap();
    fs::hard_link(&file, &sibling).unwrap();

    // Act: materialize the same path requesting executable mode.
    link_or_copy_file(&file, &file, true).unwrap();

    // Assert: target becomes executable while the hardlinked sibling stays non-executable.
    assert_eq!(fs::read(&file).unwrap(), b"payload");
    assert!(is_executable(&fs::metadata(&file).unwrap()));
    assert!(!is_executable(&fs::metadata(&sibling).unwrap()));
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

    // Assert: destination matches requested contents and source stays unchanged.
    assert_eq!(fs::read(&dest).unwrap(), b"data");
    #[cfg(unix)]
    {
        assert!(is_executable(&fs::metadata(&dest).unwrap()));
        assert!(!is_executable(&fs::metadata(&src).unwrap()));
    }
}

#[test]
fn copy_dir_recursive_regular_tree_copies_contents() {
    // Arrange: create a nested source directory.
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("src");
    let dest = dir.path().join("dest");
    atomic_write_bytes(&src.join("sub/file.txt"), b"hello", false).unwrap();

    // Act: copy the directory tree.
    copy_dir_recursive(&src, &dest).unwrap();

    // Assert: nested file content is preserved in destination.
    assert_eq!(
        fs::read_to_string(dest.join("sub/file.txt")).unwrap(),
        "hello"
    );
}

#[test]
#[cfg(unix)]
fn copy_dir_recursive_symlink_entry_returns_error() {
    // Arrange: create a source directory containing a symlink entry.
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("src");
    let target = dir.path().join("real.txt");
    fs::create_dir(&src).unwrap();
    fs::write(&target, b"secret").unwrap();
    symlink(&target, src.join("link.txt")).unwrap();

    // Act: attempt to copy the directory tree.
    let result = copy_dir_recursive(&src, &dir.path().join("dest"));

    // Assert: symlink entries are rejected.
    assert!(result.is_err());
}

#[test]
#[cfg(unix)]
fn copy_dir_recursive_symlink_destination_returns_error() {
    // Arrange: create a valid source directory and a symlink at the destination path.
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("src");
    let real_dest = dir.path().join("real_dest");
    let link_dest = dir.path().join("link_dest");
    atomic_write_bytes(&src.join("file.txt"), b"hello", false).unwrap();
    fs::create_dir(&real_dest).unwrap();
    symlink(&real_dest, &link_dest).unwrap();

    // Act: attempt to copy into the symlink destination.
    let result = copy_dir_recursive(&src, &link_dest);

    // Assert: symlink destinations are rejected.
    assert!(result.is_err());
}

#[test]
#[cfg(unix)]
fn link_or_copy_file_existing_same_inode_leaves_no_orphan_temps() {
    // Arrange: create a source file and pre-hardlink it to destination with identical mode.
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("src.dat");
    let dest_dir = dir.path().join("out");
    let dest = dest_dir.join("item.dat");
    fs::create_dir_all(&dest_dir).unwrap();
    atomic_write_bytes(&src, b"same-inode", false).unwrap();
    fs::hard_link(&src, &dest).unwrap();

    // Act: link_or_copy_file over the existing hardlink and call atomic helper directly.
    link_or_copy_file(&src, &dest, false).unwrap();
    assert!(super::try_hard_link_atomic(&src, &dest, &dest_dir).unwrap());
    let leftovers: Vec<_> = fs::read_dir(&dest_dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(".weld-link-")
        })
        .collect();

    // Assert: no `.weld-link-*` orphan files remain even when POSIX rename is a no-op.
    assert!(leftovers.is_empty());
    assert_eq!(fs::read(&dest).unwrap(), b"same-inode");
}

#[test]
fn is_abs_host_path_accepts_windows_drive_paths_and_rejects_relative() {
    // Arrange: compare backslash/slash Windows absolute paths against drive-relative and colon-list paths.
    let win_backslash = r"C:\Windows\System32\cmd.exe";
    let win_slash = "D:/tools/clang.exe";
    let drive_relative = "C:relative/file.txt";
    let multi_colon = r"C:\a:D:\b";

    // Act: classify each path string.
    let backslash_ok = super::is_abs_host_path(win_backslash);
    let slash_ok = super::is_abs_host_path(win_slash);
    let relative_ok = super::is_abs_host_path(drive_relative);
    let multi_colon_ok = super::is_abs_host_path(multi_colon);

    // Assert: only single absolute drive-letter paths are accepted.
    assert!(backslash_ok);
    assert!(slash_ok);
    assert!(!relative_ok);
    assert!(!multi_colon_ok);
}
