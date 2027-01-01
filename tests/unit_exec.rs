use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashSet;
use std::env;
#[cfg(unix)]
use std::ffi::CString;
#[cfg(unix)]
use std::ffi::OsStr;
use std::fs;
use std::fs::File;
#[cfg(unix)]
use std::fs::Permissions;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::slice::from_ref;
use std::sync::Arc;
#[cfg(unix)]
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

use flate2::Compression;
use flate2::Crc;
use flate2::write::DeflateEncoder;
use flate2::write::GzEncoder;
use tar::Builder as TarBuilder;
use tar::EntryType;
use tar::Header as TarHeader;
use tempfile::tempdir;

use super::ActionCachePolicy;
use super::ActionContext;
use super::ActionExecutor;
use super::LocalExecutor;
use super::archive::extract_archive_to_manifest;
use super::compute_action_digest;
use super::local::render_cmd_args;
use super::local::run_subprocess;
use super::map_protocol::BatchReport;
use super::map_protocol::BatchReportEntry;
use super::map_protocol::DiscoverManifest;
use super::map_protocol::PreparedMapDigest;
use super::map_protocol::compute_map_item_digest;
use super::map_protocol::validate_batch_report;
use super::map_protocol::validate_manifest;
use super::sandbox::BlockedPaths;
#[cfg(target_os = "linux")]
use super::sandbox::PreparedSandbox;
use super::sandbox::SandboxContext;
use super::sandbox::SandboxPolicy;
use super::sandbox::expand_dir_excluding;
#[cfg(target_os = "linux")]
use super::sandbox::landlock_abi_version;
use super::staging::ExecSandbox;
use super::staging::capture_outputs;
use super::staging::materialize_outputs;
use super::staging::prune_stale_outputs;
use super::staging::stage_inputs;
use super::staging::stage_inputs_with_writable_cwd;
use crate::cache::CasStore;
use crate::cache::LayeredCache;
use crate::cache::local::LocalCache;
use crate::config::Arch;
use crate::config::ConfigId;
use crate::config::Os;
use crate::config::PlatformSpec;
use crate::fs_util::glob_matches;
use crate::fs_util::is_abs_host_path;
#[cfg(unix)]
use crate::fs_util::is_executable;
use crate::fs_util::sha256_bytes;
use crate::fs_util::validate_symlink_map;
use crate::model::ActionKind;
use crate::model::ActionSpec;
use crate::model::ArtifactId;
use crate::model::ArtifactValue;
use crate::model::CanonicalLabel;
use crate::model::CmdArgPart;
use crate::model::CmdArgsSpec;
use crate::model::ConfiguredLabel;
use crate::model::DeclaredOutput;
use crate::model::Digest;
use crate::model::MapSpec;
use crate::model::RepoId;
use crate::model::SandboxMode;
use crate::model::Stats;
use crate::model::TestCaseSpec;
use crate::model::TestOutcome;
use crate::model::TreeEntry;
use crate::model::TreeManifest;
use crate::model::WriteContent;

fn test_owner(name: &str) -> ConfiguredLabel {
    ConfiguredLabel {
        target: CanonicalLabel::new(RepoId::root(), "pkg", name).unwrap(),
        config: ConfigId("cfg-1".to_string()),
    }
}

fn test_platform() -> PlatformSpec {
    PlatformSpec {
        os: Os::Linux,
        arch: Arch::X86_64,
        constraints: BTreeSet::new(),
    }
}

fn make_tar_gz(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    {
        let mut builder = TarBuilder::new(&mut encoder);
        for (path, data, mode) in entries {
            let mut header = TarHeader::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(*mode);
            header.set_cksum();
            builder.append_data(&mut header, path, *data).unwrap();
        }
        builder.finish().unwrap();
    }
    encoder.finish().unwrap()
}

type TarEntrySpec<'a> = (&'a str, EntryType, &'a [u8], Option<&'a str>, u32);

fn make_tar_gz_with_links(entries: &[TarEntrySpec<'_>]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    {
        let mut builder = TarBuilder::new(&mut encoder);
        for (path, entry_type, data, link_target, mode) in entries {
            let mut header = TarHeader::new_gnu();
            header.set_entry_type(*entry_type);
            header.set_size(if link_target.is_some() {
                0
            } else {
                data.len() as u64
            });
            header.set_mode(*mode);
            header.set_path(path).unwrap();
            if let Some(target) = link_target {
                header.set_link_name(target).unwrap();
            }
            header.set_cksum();
            if link_target.is_some() {
                builder.append(&header, &[][..]).unwrap();
            } else {
                builder.append(&header, *data).unwrap();
            }
        }
        builder.finish().unwrap();
    }
    encoder.finish().unwrap()
}

fn make_zip(entries: &[(&str, &[u8], u16, u32, u16)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();
    for (name, data, method, unix_mode, version_made_by) in entries {
        let local_offset = out.len() as u32;
        let mut crc = Crc::new();
        crc.update(data);
        let crc32 = crc.sum();
        let payload = if *method == 8 {
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
            enc.write_all(data).unwrap();
            enc.finish().unwrap()
        } else {
            data.to_vec()
        };
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&crc32.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&payload);
        cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        cd.extend_from_slice(&version_made_by.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&method.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&crc32.to_le_bytes());
        cd.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(name.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&(unix_mode << 16).to_le_bytes());
        cd.extend_from_slice(&local_offset.to_le_bytes());
        cd.extend_from_slice(name.as_bytes());
    }
    let cd_offset = out.len() as u32;
    out.extend_from_slice(&cd);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(cd.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn execute_extract(
    dir: &Path,
    cache: &LayeredCache,
    bytes: &[u8],
    strip_prefix: &str,
    name: &str,
) -> anyhow::Result<BTreeMap<String, ArtifactValue>> {
    let digest = cache.put_bytes(bytes)?;
    let archive_id = ArtifactId::Source {
        repo: RepoId::root(),
        path: name.to_string(),
        package: String::new(),
    };
    let inputs = BTreeMap::from([(
        archive_id.clone(),
        ArtifactValue::File {
            digest,
            executable: false,
        },
    )]);
    let action = ActionSpec {
        idx: 0,
        category: "extract".to_string(),
        identifier: name.to_string(),
        outputs: vec![DeclaredOutput {
            short_path: "out".to_string(),
            is_dir: true,
        }],
        kind: ActionKind::ExtractArchive {
            archive: archive_id,
            strip_prefix: strip_prefix.to_string(),
            format: None,
            output_idx: 0,
        },
    };
    let owner = test_owner(name);
    let platform = test_platform();
    let result = LocalExecutor.execute(&ActionContext {
        owner: &owner,
        action: &action,
        inputs: &inputs,
        exec_root: &dir.join("exec"),
        tmp_dir: &dir.join("tmp"),
        cache,
        platform: &platform,
        offline: false,
        sandbox_mode: SandboxMode::Auto,
        workspace_roots: &[],
    })?;
    Ok(result.outputs)
}

#[test]
fn glob_matches_segment_semantics_handles_double_star_correctly() {
    // Arrange: define patterns testing zero-depth, nested, and partial-name mismatches.
    let patterns = [
        ("**/*.rs", "main.rs", true),
        ("**/*.blood", "a/b/c.blood", true),
        ("**/*.blood", "a/b/c.rs", false),
        ("**/foo", "foo", true),
        ("**/foo", "x/y/foo", true),
        ("**/foo", "afoo", false),
        ("src/**/foo", "src/barfoo", false),
        ("*.rs", "a/b.rs", false),
        ("a/**/b", "a/b/c/b", true),
        ("a/**/b", "a/b", true),
        ("a/**/**/", "a", true),
        ("a/**/b", "a/x/y", false),
        ("a/", "a", true),
        ("a/", "a/b", true),
        ("a/", "ab", false),
    ];

    // Act: evaluate every pattern against its candidate path.
    let results: Vec<bool> = patterns
        .iter()
        .map(|(pat, path, _)| glob_matches(pat, path))
        .collect();

    // Assert: segment matching obeys exact glob boundaries.
    for ((pat, path, expected), actual) in patterns.iter().zip(results) {
        assert_eq!(actual, *expected, "pattern={pat} path={path}");
    }
}

#[test]
fn extract_archive_tar_gz_without_extension_detects_magic_and_strips_prefix() {
    // Arrange: build a .tar.gz blob stored with no file extension in CAS.
    let dir = tempdir().unwrap();
    let cache = LayeredCache::local_only(LocalCache::open(dir.path()).unwrap());
    let archive_bytes = make_tar_gz(&[("root-v1/bin/hello", b"#!/bin/sh\n", 0o755)]);

    // Act: execute ExtractArchive without format hint or extension.
    let outputs = execute_extract(dir.path(), &cache, &archive_bytes, "root-v1", "tgz").unwrap();

    // Assert: entry prefix is stripped and executable bit is preserved.
    let ArtifactValue::Directory { manifest } = outputs.get("out").unwrap() else {
        panic!("expected directory output");
    };
    assert_eq!(manifest.entries.len(), 1);
    assert_eq!(manifest.entries[0].rel_path, "bin/hello");
    assert!(manifest.entries[0].executable);
}

#[test]
fn extract_archive_tar_gz_supports_internal_hardlink_and_rejects_escapes() {
    // Arrange: craft a valid internal hardlink tar and a chained-symlink-escape tar.
    let dir = tempdir().unwrap();
    let cache = LayeredCache::local_only(LocalCache::open(dir.path()).unwrap());
    let valid_tar = make_tar_gz_with_links(&[
        ("bin/orig", EntryType::Regular, b"data", None, 0o755),
        ("bin/copy", EntryType::Link, b"", Some("bin/orig"), 0o755),
    ]);
    let dup_tar = make_tar_gz(&[("a.txt", b"1", 0o644), ("a.txt", b"2", 0o644)]);
    let chained_tar = make_tar_gz_with_links(&[
        ("a/b", EntryType::Symlink, b"", Some(".."), 0o777),
        ("x", EntryType::Symlink, b"", Some("a/b/../escape"), 0o777),
    ]);

    // Act: extract valid hardlink tar, duplicate tar, and chained symlink escape tar.
    let ok = execute_extract(dir.path(), &cache, &valid_tar, "", "hl").unwrap();
    let dup_err = execute_extract(dir.path(), &cache, &dup_tar, "", "dup");
    let chain_err = execute_extract(dir.path(), &cache, &chained_tar, "", "chain");

    // Assert: internal hardlink extracts cleanly while duplicate and chained escape fail.
    let ArtifactValue::Directory { manifest } = ok.get("out").unwrap() else {
        panic!("expected directory output");
    };
    assert_eq!(manifest.entries.len(), 2);
    assert!(dup_err.is_err());
    assert!(chain_err.is_err());
}

#[test]
fn extract_archive_zip_stored_deflate_empty_and_non_unix_mode() {
    // Arrange: craft a ZIP with stored, deflated Unix exec, non-Unix file with exec ext_attr, and empty ZIP.
    let dir = tempdir().unwrap();
    let cache = LayeredCache::local_only(LocalCache::open(dir.path()).unwrap());
    let zip_bytes = make_zip(&[
        ("top/readme.txt", b"hello zip", 0, 0o100644, 0x031e),
        ("top/bin/run", b"echo zip-exec-payload", 8, 0o100755, 0x031e),
        ("top/win.txt", b"win", 0, 0o100755, 0x0014),
    ]);
    let empty_zip = make_zip(&[]);
    let mut zip64 = empty_zip.clone();
    zip64[10] = 0xff;
    zip64[11] = 0xff;

    // Act: extract normal ZIP, empty ZIP, and ZIP64-marked ZIP.
    let outputs = execute_extract(dir.path(), &cache, &zip_bytes, "top", "zip").unwrap();
    let empty_out = execute_extract(dir.path(), &cache, &empty_zip, "", "empty").unwrap();
    let zip64_err = execute_extract(dir.path(), &cache, &zip64, "", "zip64");

    // Assert: Unix exec preserved, non-Unix ext_attr ignored, empty ZIP works, ZIP64 rejected.
    let ArtifactValue::Directory { manifest } = outputs.get("out").unwrap() else {
        panic!("expected directory output");
    };
    let by_path: BTreeMap<&str, &TreeEntry> = manifest
        .entries
        .iter()
        .map(|entry| (entry.rel_path.as_str(), entry))
        .collect();
    assert!(!by_path["readme.txt"].executable);
    assert!(by_path["bin/run"].executable);
    assert!(!by_path["win.txt"].executable);
    let ArtifactValue::Directory { manifest: empty_m } = empty_out.get("out").unwrap() else {
        panic!("expected directory output");
    };
    assert!(empty_m.entries.is_empty());
    assert!(zip64_err.is_err());
}

#[cfg(unix)]
#[test]
fn extract_archive_tar_xz_unpacks_via_xz_pipe() {
    // Arrange: build a tar.xz archive using the host xz command.
    let dir = tempdir().unwrap();
    let tar_path = dir.path().join("sample.tar");
    {
        let file = File::create(&tar_path).unwrap();
        let mut builder = TarBuilder::new(file);
        let data = b"xz-payload";
        let mut header = TarHeader::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, "inner/file.txt", &data[..])
            .unwrap();
        builder.finish().unwrap();
    }
    let xz_status = Command::new("xz")
        .arg("-f")
        .arg(&tar_path)
        .status()
        .unwrap();
    assert!(xz_status.success());
    let xz_bytes = fs::read(dir.path().join("sample.tar.xz")).unwrap();
    let cache = LayeredCache::local_only(LocalCache::open(dir.path()).unwrap());

    // Act: extract the .tar.xz archive detected by magic bytes.
    let outputs = execute_extract(dir.path(), &cache, &xz_bytes, "", "xz").unwrap();

    // Assert: extracted manifest holds inner/file.txt with matching bytes.
    let ArtifactValue::Directory { manifest } = outputs.get("out").unwrap() else {
        panic!("expected directory output");
    };
    assert_eq!(manifest.entries.len(), 1);
    assert_eq!(manifest.entries[0].rel_path, "inner/file.txt");
    assert_eq!(
        cache
            .get_bytes(&manifest.entries[0].digest)
            .unwrap()
            .unwrap(),
        b"xz-payload"
    );
}

#[test]
fn filtered_and_merged_dir_apply_include_exclude_and_reject_escaping_symlink() {
    // Arrange: build two directory manifests plus a manifest whose symlink escapes after subdir strip.
    let dir = tempdir().unwrap();
    let cache = LayeredCache::local_only(LocalCache::open(dir.path()).unwrap());
    let d_a = cache.put_bytes(b"a").unwrap();
    let d_b = cache.put_bytes(b"b").unwrap();
    let d_override = cache.put_bytes(b"override").unwrap();
    let id1 = ArtifactId::Source {
        repo: RepoId::root(),
        path: "d1".to_string(),
        package: String::new(),
    };
    let id2 = ArtifactId::Source {
        repo: RepoId::root(),
        path: "d2".to_string(),
        package: String::new(),
    };
    let id_escape = ArtifactId::Source {
        repo: RepoId::root(),
        path: "d_esc".to_string(),
        package: String::new(),
    };
    let mut inputs = BTreeMap::new();
    inputs.insert(
        id1.clone(),
        ArtifactValue::Directory {
            manifest: TreeManifest::from_entries(vec![
                TreeEntry {
                    rel_path: "sub/keep.rs".to_string(),
                    digest: d_a,
                    executable: false,
                    symlink_target: None,
                },
                TreeEntry {
                    rel_path: "sub/drop.tmp".to_string(),
                    digest: d_b.clone(),
                    executable: false,
                    symlink_target: None,
                },
            ])
            .unwrap(),
        },
    );
    inputs.insert(
        id2.clone(),
        ArtifactValue::Directory {
            manifest: TreeManifest::from_entries(vec![
                TreeEntry {
                    rel_path: "keep.rs".to_string(),
                    digest: d_override.clone(),
                    executable: false,
                    symlink_target: None,
                },
                TreeEntry {
                    rel_path: "skip/bad.rs".to_string(),
                    digest: d_b,
                    executable: false,
                    symlink_target: None,
                },
            ])
            .unwrap(),
        },
    );
    inputs.insert(
        id_escape.clone(),
        ArtifactValue::Directory {
            manifest: TreeManifest::from_entries(vec![TreeEntry {
                rel_path: "sub/link".to_string(),
                digest: Digest {
                    sha256: sha256_bytes(b"../root_secret"),
                    size_bytes: 14,
                },
                executable: false,
                symlink_target: Some("../root_secret".to_string()),
            }])
            .unwrap(),
        },
    );
    let owner = test_owner("dirs");
    let platform = test_platform();
    let filter_action = ActionSpec {
        idx: 0,
        category: "filter".to_string(),
        identifier: "f".to_string(),
        outputs: vec![DeclaredOutput {
            short_path: "filtered".to_string(),
            is_dir: true,
        }],
        kind: ActionKind::FilteredDir {
            src_dir: id1.clone(),
            subdir: "sub".to_string(),
            include: vec!["*.rs".to_string()],
            exclude: vec!["*.tmp".to_string()],
            output_idx: 0,
        },
    };
    let escape_filter_action = ActionSpec {
        idx: 2,
        category: "filter".to_string(),
        identifier: "esc".to_string(),
        outputs: vec![DeclaredOutput {
            short_path: "escaped".to_string(),
            is_dir: true,
        }],
        kind: ActionKind::FilteredDir {
            src_dir: id_escape,
            subdir: "sub".to_string(),
            include: vec![],
            exclude: vec![],
            output_idx: 0,
        },
    };
    let filtered_id = ArtifactId::Declared {
        owner: owner.clone(),
        action_idx: 0,
        short_path: "filtered".to_string(),
        is_dir: true,
    };

    // Act: run FilteredDir, MergedDir, and escaping FilteredDir.
    let filter_res = LocalExecutor
        .execute(&ActionContext {
            owner: &owner,
            action: &filter_action,
            inputs: &inputs,
            exec_root: &dir.path().join("exec1"),
            tmp_dir: &dir.path().join("tmp1"),
            cache: &cache,
            platform: &platform,
            offline: false,
            sandbox_mode: SandboxMode::Auto,
            workspace_roots: &[],
        })
        .unwrap();
    inputs.insert(
        filtered_id.clone(),
        filter_res.outputs.get("filtered").unwrap().clone(),
    );
    let merge_action = ActionSpec {
        idx: 1,
        category: "merge".to_string(),
        identifier: "m".to_string(),
        outputs: vec![DeclaredOutput {
            short_path: "merged".to_string(),
            is_dir: true,
        }],
        kind: ActionKind::MergedDir {
            dirs: vec![filtered_id, id2],
            exclude: vec!["skip/".to_string()],
            output_idx: 0,
        },
    };
    let merge_res = LocalExecutor
        .execute(&ActionContext {
            owner: &owner,
            action: &merge_action,
            inputs: &inputs,
            exec_root: &dir.path().join("exec2"),
            tmp_dir: &dir.path().join("tmp2"),
            cache: &cache,
            platform: &platform,
            offline: false,
            sandbox_mode: SandboxMode::Auto,
            workspace_roots: &[],
        })
        .unwrap();
    let escape_err = LocalExecutor.execute(&ActionContext {
        owner: &owner,
        action: &escape_filter_action,
        inputs: &inputs,
        exec_root: &dir.path().join("exec3"),
        tmp_dir: &dir.path().join("tmp3"),
        cache: &cache,
        platform: &platform,
        offline: false,
        sandbox_mode: SandboxMode::Auto,
        workspace_roots: &[],
    });

    // Assert: override order works and symlink escaping after subdir strip is rejected.
    let ArtifactValue::Directory { manifest } = merge_res.outputs.get("merged").unwrap() else {
        panic!("expected directory output");
    };
    assert_eq!(manifest.entries.len(), 1);
    assert_eq!(manifest.entries[0].rel_path, "keep.rs");
    assert_eq!(manifest.entries[0].digest, d_override);
    assert!(escape_err.is_err());
}

#[test]
fn copy_file_mismatched_dir_type_returns_error() {
    // Arrange: pass a file input to a CopyFile action declaring a directory output.
    let dir = tempdir().unwrap();
    let cache = LayeredCache::local_only(LocalCache::open(dir.path()).unwrap());
    let digest = cache.put_bytes(b"file").unwrap();
    let src = ArtifactId::Source {
        repo: RepoId::root(),
        path: "a.txt".to_string(),
        package: String::new(),
    };
    let inputs = BTreeMap::from([(
        src.clone(),
        ArtifactValue::File {
            digest,
            executable: false,
        },
    )]);
    let action = ActionSpec {
        idx: 0,
        category: "copy".to_string(),
        identifier: "bad".to_string(),
        outputs: vec![DeclaredOutput {
            short_path: "out_dir".to_string(),
            is_dir: true,
        }],
        kind: ActionKind::CopyFile { src, output_idx: 0 },
    };
    let owner = test_owner("copy");
    let platform = test_platform();

    // Act: attempt mismatched CopyFile.
    let result = LocalExecutor.execute(&ActionContext {
        owner: &owner,
        action: &action,
        inputs: &inputs,
        exec_root: &dir.path().join("exec"),
        tmp_dir: &dir.path().join("tmp"),
        cache: &cache,
        platform: &platform,
        offline: false,
        sandbox_mode: SandboxMode::Auto,
        workspace_roots: &[],
    });

    // Assert: type mismatch fails explicitly.
    assert!(result.is_err());
}

#[test]
#[cfg(unix)]
fn staging_symlinks_directory_input_and_rejects_escape_and_redirected_ancestor() {
    // Arrange: stage inputs and prepare both an intermediate symlink output escape and redirected repo dir.
    let dir = tempdir().unwrap();
    let cache = LayeredCache::local_only(LocalCache::open(&dir.path().join("state")).unwrap());
    let file_digest = cache.put_bytes(b"hello").unwrap();
    let owner = test_owner("stage");
    let src_file = ArtifactId::Source {
        repo: RepoId::root(),
        path: "src/a.txt".to_string(),
        package: String::new(),
    };
    let src_dir = ArtifactId::Source {
        repo: RepoId::root(),
        path: "toolchain".to_string(),
        package: String::new(),
    };
    let manifest = TreeManifest::from_entries(vec![TreeEntry {
        rel_path: "bin/cc".to_string(),
        digest: file_digest.clone(),
        executable: true,
        symlink_target: None,
    }])
    .unwrap();
    let inputs = BTreeMap::from([
        (
            src_file,
            ArtifactValue::File {
                digest: file_digest,
                executable: false,
            },
        ),
        (src_dir, ArtifactValue::Directory { manifest }),
    ]);
    let exec_root = dir.path().join("exec");
    let outside = dir.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("secret.txt"), b"nope").unwrap();

    // Act: stage inputs, capture a valid file, try capturing through an intermediate symlink, and materialize into redirected ancestor.
    stage_inputs(&exec_root, &inputs, &cache).unwrap();
    let staged_dir_meta = fs::symlink_metadata(exec_root.join("toolchain")).unwrap();
    let out_decl = DeclaredOutput {
        short_path: "result.txt".to_string(),
        is_dir: false,
    };
    let out_path = exec_root.join(
        ArtifactId::Declared {
            owner: owner.clone(),
            action_idx: 0,
            short_path: "result.txt".to_string(),
            is_dir: false,
        }
        .canonical_rel_path(),
    );
    fs::create_dir_all(out_path.parent().unwrap()).unwrap();
    fs::write(&out_path, b"captured").unwrap();
    let captured = capture_outputs(&exec_root, &owner, &[out_decl], &cache).unwrap();
    let esc_decl = DeclaredOutput {
        short_path: "esc/secret.txt".to_string(),
        is_dir: false,
    };
    let esc_parent = exec_root.join(
        ArtifactId::Declared {
            owner: owner.clone(),
            action_idx: 1,
            short_path: "esc".to_string(),
            is_dir: true,
        }
        .canonical_rel_path(),
    );
    fs::create_dir_all(esc_parent.parent().unwrap()).unwrap();
    symlink(&outside, &esc_parent).unwrap();
    let escape_capture = capture_outputs(&exec_root, &owner, &[esc_decl], &cache);
    let repo_root = dir.path().join("repo");
    fs::create_dir_all(&repo_root).unwrap();
    symlink(&outside, repo_root.join("weld-out")).unwrap();
    let mut stats = Stats::default();
    let redirected = materialize_outputs(&repo_root, &owner, &captured, &cache, &mut stats);

    // Assert: directory input symlinked, normal capture ok, intermediate symlink escape and redirected ancestor rejected.
    assert!(staged_dir_meta.file_type().is_symlink());
    assert!(is_executable(
        &fs::metadata(exec_root.join("toolchain/bin/cc")).unwrap()
    ));
    assert!(captured.contains_key("result.txt"));
    assert!(escape_capture.is_err());
    assert!(redirected.is_err());
}

#[test]
#[cfg(unix)]
fn run_action_writable_cwd_stages_copy_and_sets_weld_scratch_path() {
    // Arrange: build a directory input artifact and a Run action using it as cwd.
    let dir = tempdir().unwrap();
    let cache = LayeredCache::local_only(LocalCache::open(&dir.path().join("state")).unwrap());
    let src_digest = cache.put_bytes(b"initial").unwrap();
    let cwd_id = ArtifactId::Source {
        repo: RepoId::root(),
        path: "workspace".to_string(),
        package: String::new(),
    };
    let manifest = TreeManifest::from_entries(vec![TreeEntry {
        rel_path: "file.txt".to_string(),
        digest: src_digest,
        executable: false,
        symlink_target: None,
    }])
    .unwrap();
    let inputs = BTreeMap::from([(cwd_id.clone(), ArtifactValue::Directory { manifest })]);
    let owner = test_owner("cwd-run");
    let platform = test_platform();
    let out_id = ArtifactId::Declared {
        owner: owner.clone(),
        action_idx: 0,
        short_path: "env.txt".to_string(),
        is_dir: false,
    };
    let action = ActionSpec {
        idx: 0,
        category: "run".to_string(),
        identifier: "cwd".to_string(),
        outputs: vec![DeclaredOutput {
            short_path: "env.txt".to_string(),
            is_dir: false,
        }],
        kind: ActionKind::Run {
            cmd: CmdArgsSpec {
                parts: vec![
                    CmdArgPart::Literal("/bin/sh".to_string()),
                    CmdArgPart::Literal("-c".to_string()),
                    CmdArgPart::Literal(
                        "echo updated > file.txt && echo scratch > local.tmp && printf '%s|%s' \"$TMPDIR\" \"$WELD_SCRATCH_PATH\" > \"$1\""
                            .to_string(),
                    ),
                    CmdArgPart::Literal("sh".to_string()),
                    CmdArgPart::Output(out_id),
                ],
                absolute: true,
                ..CmdArgsSpec::default()
            },
            env: BTreeMap::new(),
            cwd: Some(cwd_id.clone()),
            local_only: true,
            allow_cache_upload: false,
        },
    };
    let exec_root = dir.path().join("exec");
    let tmp_dir = dir.path().join("tmp");

    // Act: execute the Run action with cwd pointing at the directory artifact.
    let result = LocalExecutor
        .execute(&ActionContext {
            owner: &owner,
            action: &action,
            inputs: &inputs,
            exec_root: &exec_root,
            tmp_dir: &tmp_dir,
            cache: &cache,
            platform: &platform,
            offline: false,
            sandbox_mode: SandboxMode::Auto,
            workspace_roots: &[],
        })
        .unwrap();

    // Assert: cwd was writable without mutating TreeCache, and WELD_SCRATCH_PATH matches TMPDIR.
    let ArtifactValue::File { digest, .. } = result.outputs.get("env.txt").unwrap() else {
        panic!("expected file output");
    };
    let env_text = String::from_utf8(cache.get_bytes(digest).unwrap().unwrap()).unwrap();
    let (tmpdir, scratch) = env_text.split_once('|').unwrap();
    assert_eq!(tmpdir, scratch);
    assert!(!tmpdir.is_empty());
    let ArtifactValue::Directory { manifest } = &inputs[&cwd_id] else {
        panic!("expected dir");
    };
    let tree_dir = cache.materialize_tree(manifest).unwrap();
    assert_eq!(
        fs::read_to_string(tree_dir.join("file.txt")).unwrap(),
        "initial"
    );
    assert!(!tree_dir.join("local.tmp").exists());
}

#[test]
#[cfg(unix)]
fn run_subprocess_non_executable_tool_returns_error() {
    // Arrange: write a non-executable script inside exec_root.
    let dir = tempdir().unwrap();
    let script = dir.path().join("tool");
    fs::write(&script, "#!/bin/sh\necho hi\n").unwrap();
    fs::set_permissions(&script, Permissions::from_mode(0o644)).unwrap();

    // Act: attempt to execute the non-executable file.
    let result = run_subprocess(
        dir.path(),
        &dir.path().join("tmp"),
        &[script.to_string_lossy().to_string()],
        &BTreeMap::new(),
        dir.path(),
    );

    // Assert: resolver rejects non-executable tools before spawn.
    assert!(result.is_err());
}

#[test]
fn exec_sandbox_new_in_uses_non_hidden_dirs_and_short_private_tmp() {
    // Arrange: create a deeply nested parent directory for execution sandboxes.
    let parent = tempdir().unwrap();
    let deep = parent
        .path()
        .join("a".repeat(32))
        .join("b".repeat(32))
        .join("c".repeat(32));
    fs::create_dir_all(&deep).unwrap();

    // Act: create a new ExecSandbox inside the deep parent.
    let sandbox = ExecSandbox::new_in(&deep).unwrap();
    let tmp_path = sandbox.tmp_dir().to_path_buf();

    // Assert: root stays under deep with non-hidden components while tmp stays short, separate, and non-hidden.
    assert!(sandbox.root().is_dir());
    assert!(tmp_path.is_dir());
    assert!(!tmp_path.starts_with(sandbox.root()));
    let rel_root = sandbox.root().strip_prefix(&deep).unwrap();
    for component in rel_root.components() {
        assert!(!component.as_os_str().to_string_lossy().starts_with('.'));
    }
    let tmp_name = tmp_path.file_name().unwrap().to_string_lossy();
    assert!(!tmp_name.starts_with('.'));
    #[cfg(unix)]
    assert!(
        tmp_path.as_os_str().len() < 40,
        "expected short Unix TMPDIR, got '{}'",
        tmp_path.display()
    );

    // Assert: dropping the sandbox removes the private tmp directory too.
    drop(sandbox);
    assert!(!tmp_path.exists());
}

#[test]
fn render_cmd_args_applies_relative_to_with_dotdot_format_delimiter_and_prepend() {
    // Arrange: build a CmdArgsSpec whose relative_to contains redundant `..` segments.
    let spec = CmdArgsSpec {
        parts: vec![
            CmdArgPart::Artifact(ArtifactId::Source {
                repo: RepoId::root(),
                path: "src/a.rs".to_string(),
                package: String::new(),
            }),
            CmdArgPart::Artifact(ArtifactId::Source {
                repo: RepoId::root(),
                path: "src/b.rs".to_string(),
                package: String::new(),
            }),
        ],
        hidden: vec![],
        hidden_projections: vec![],
        delimiter: Some(",".to_string()),
        format: Some("file={}".to_string()),
        prepend: Some("--inputs".to_string()),
        relative_to: Some("other/../src".to_string()),
        absolute_suffix: Some(".map".to_string()),
        absolute: false,
    };

    // Act: render arguments against a temporary exec root.
    let argv = render_cmd_args(&spec, Path::new("/exec")).unwrap();

    // Assert: normalized relative_to resolves cleanly with suffix and all transforms applied.
    assert_eq!(argv, vec!["--inputs", "file=a.rs.map,file=b.rs.map"]);
}

#[test]
fn validate_manifest_and_batch_report_enforce_exact_declared_sets() {
    // Arrange: craft a manifest with an undeclared input and valid/invalid batch reports.
    let known: BTreeSet<String> = ["in/a.txt".to_string()].into_iter().collect();
    let bad_manifest = DiscoverManifest {
        cases: vec![TestCaseSpec {
            id: "t1".to_string(),
            fingerprint: "f1".to_string(),
            inputs: vec!["in/unknown.txt".to_string()],
        }],
    };
    let expected: BTreeSet<String> = ["t1".to_string(), "t2".to_string()].into_iter().collect();
    let missing_report = BatchReport {
        results: vec![BatchReportEntry {
            id: "t1".to_string(),
            outcome: TestOutcome::Pass,
            diagnostics: String::new(),
            stdout: String::new(),
            stderr: String::new(),
            duration_ms: 1,
        }],
    };
    let valid_report = BatchReport {
        results: vec![
            BatchReportEntry {
                id: "t1".to_string(),
                outcome: TestOutcome::Pass,
                diagnostics: String::new(),
                stdout: String::new(),
                stderr: String::new(),
                duration_ms: 1,
            },
            BatchReportEntry {
                id: "t2".to_string(),
                outcome: TestOutcome::Fail,
                diagnostics: "boom".to_string(),
                stdout: String::new(),
                stderr: String::new(),
                duration_ms: 2,
            },
        ],
    };

    // Act: validate manifest and both reports.
    let manifest_err = validate_manifest(bad_manifest, &known);
    let report_err = validate_batch_report(missing_report, &expected);
    let report_ok = validate_batch_report(valid_report, &expected).unwrap();

    // Assert: invalid inputs/reports fail and exact mixed pass/fail report succeeds.
    assert!(manifest_err.is_err());
    assert!(report_err.is_err());
    assert_eq!(report_ok["t1"].outcome, TestOutcome::Pass);
    assert_eq!(report_ok["t2"].outcome, TestOutcome::Fail);
}

#[test]
fn compute_action_digest_strips_cache_flags_and_normalizes_declared_action_idx() {
    // Arrange: build two Run actions differing only in local_only/allow_cache_upload and declared action_idx.
    let platform = test_platform();
    let owner = test_owner("shared");
    let dep_a = ArtifactId::Declared {
        owner: owner.clone(),
        action_idx: 1,
        short_path: "in.txt".to_string(),
        is_dir: false,
    };
    let dep_b = ArtifactId::Declared {
        owner,
        action_idx: 9,
        short_path: "in.txt".to_string(),
        is_dir: false,
    };
    let val = ArtifactValue::File {
        digest: Digest {
            sha256: sha256_bytes(b"in"),
            size_bytes: 2,
        },
        executable: false,
    };
    let inputs_a = BTreeMap::from([(dep_a.clone(), val.clone())]);
    let inputs_b = BTreeMap::from([(dep_b.clone(), val)]);
    let spec_a = ActionSpec {
        idx: 0,
        category: "gen".to_string(),
        identifier: "one".to_string(),
        outputs: vec![DeclaredOutput {
            short_path: "out.txt".to_string(),
            is_dir: false,
        }],
        kind: ActionKind::Run {
            cmd: CmdArgsSpec {
                parts: vec![CmdArgPart::Artifact(dep_a)],
                ..CmdArgsSpec::default()
            },
            env: BTreeMap::new(),
            cwd: None,
            local_only: false,
            allow_cache_upload: true,
        },
    };
    let spec_b = ActionSpec {
        idx: 7,
        kind: ActionKind::Run {
            cmd: CmdArgsSpec {
                parts: vec![CmdArgPart::Artifact(dep_b)],
                ..CmdArgsSpec::default()
            },
            env: BTreeMap::new(),
            cwd: None,
            local_only: true,
            allow_cache_upload: false,
        },
        ..spec_a.clone()
    };

    // Act: compute digests for both actions.
    let d1 = compute_action_digest(&spec_a, &inputs_a, &platform).unwrap();
    let d2 = compute_action_digest(&spec_b, &inputs_b, &platform).unwrap();

    // Assert: cache flags and declared action_idx do not affect action digest.
    assert_eq!(d1, d2);
}

#[test]
fn compute_action_digest_changes_on_arg_reorder() {
    // Arrange: build two Write actions with reversed argument order.
    let platform = test_platform();
    let a = ArtifactId::Source {
        repo: RepoId::root(),
        path: "a.txt".to_string(),
        package: String::new(),
    };
    let b = ArtifactId::Source {
        repo: RepoId::root(),
        path: "b.txt".to_string(),
        package: String::new(),
    };
    let inputs = BTreeMap::from([
        (
            a.clone(),
            ArtifactValue::File {
                digest: Digest {
                    sha256: sha256_bytes(b"a"),
                    size_bytes: 1,
                },
                executable: false,
            },
        ),
        (
            b.clone(),
            ArtifactValue::File {
                digest: Digest {
                    sha256: sha256_bytes(b"b"),
                    size_bytes: 1,
                },
                executable: false,
            },
        ),
    ]);
    let spec1 = ActionSpec {
        idx: 0,
        category: "gen".to_string(),
        identifier: "one".to_string(),
        outputs: vec![DeclaredOutput {
            short_path: "out.txt".to_string(),
            is_dir: false,
        }],
        kind: ActionKind::Write {
            output_idx: 0,
            content: WriteContent::CmdArgs(CmdArgsSpec {
                parts: vec![
                    CmdArgPart::Artifact(a.clone()),
                    CmdArgPart::Artifact(b.clone()),
                ],
                ..CmdArgsSpec::default()
            }),
            executable: false,
            with_inputs: false,
        },
    };
    let spec_reordered = ActionSpec {
        kind: ActionKind::Write {
            output_idx: 0,
            content: WriteContent::CmdArgs(CmdArgsSpec {
                parts: vec![CmdArgPart::Artifact(b), CmdArgPart::Artifact(a)],
                ..CmdArgsSpec::default()
            }),
            executable: false,
            with_inputs: false,
        },
        ..spec1.clone()
    };

    // Act: compute digests for both argument orders.
    let d1 = compute_action_digest(&spec1, &inputs, &platform).unwrap();
    let d2 = compute_action_digest(&spec_reordered, &inputs, &platform).unwrap();

    // Assert: reordering arguments produces a distinct action digest.
    assert_ne!(d1, d2);
}

#[test]
fn compute_map_item_digest_sorts_case_inputs_and_rejects_missing_uncovered() {
    // Arrange: build a MapSpec with two inputs and two cases listing them in opposite order.
    let platform = test_platform();
    let a = ArtifactId::Source {
        repo: RepoId::root(),
        path: "a.txt".to_string(),
        package: String::new(),
    };
    let b = ArtifactId::Source {
        repo: RepoId::root(),
        path: "b.txt".to_string(),
        package: String::new(),
    };
    let inputs = BTreeMap::from([
        (
            a.clone(),
            ArtifactValue::File {
                digest: Digest {
                    sha256: sha256_bytes(b"a"),
                    size_bytes: 1,
                },
                executable: false,
            },
        ),
        (
            b.clone(),
            ArtifactValue::File {
                digest: Digest {
                    sha256: sha256_bytes(b"b"),
                    size_bytes: 1,
                },
                executable: false,
            },
        ),
    ]);
    let spec = MapSpec {
        map_name: "tests".to_string(),
        discover_cmd: CmdArgsSpec::default(),
        run_cmd: CmdArgsSpec::default(),
        env: BTreeMap::new(),
        inputs: vec![a, b],
        fingerprint_covered_inputs: vec![],
        batch: true,
        max_batch_size: 4,
        is_test: true,
    };
    let case1 = TestCaseSpec {
        id: "c1".to_string(),
        fingerprint: "fp".to_string(),
        inputs: vec!["b.txt".to_string(), "a.txt".to_string()],
    };
    let case2 = TestCaseSpec {
        inputs: vec![
            "a.txt".to_string(),
            "b.txt".to_string(),
            "a.txt".to_string(),
        ],
        ..case1.clone()
    };

    // Act: compute digests with both orderings and with a missing uncovered input.
    let d1 = compute_map_item_digest(&spec, &case1, &inputs, &platform).unwrap();
    let d2 = compute_map_item_digest(&spec, &case2, &inputs, &platform).unwrap();
    let missing_err = compute_map_item_digest(&spec, &case1, &BTreeMap::new(), &platform);

    // Assert: case input order/duplicates normalize cleanly and missing uncovered input errors.
    assert_eq!(d1, d2);
    assert!(missing_err.is_err());
}

#[test]
fn glob_matches_trailing_slash_wildcards_and_utf8_question_mark() {
    // Arrange: trailing-slash wildcard patterns and a UTF-8 single-char wildcard pattern.
    let node_pat = "**/node_modules/";
    let build_pat = "build_*/";
    let utf8_pat = "caf?.txt";

    // Act & Assert: trailing-slash globs flow through DP and `?` matches Unicode scalar values.
    assert!(glob_matches(node_pat, "node_modules"));
    assert!(glob_matches(node_pat, "a/b/node_modules/pkg/index.js"));
    assert!(!glob_matches(node_pat, "a/my_node_modules/x"));
    assert!(glob_matches(build_pat, "build_opt/lib.a"));
    assert!(!glob_matches(build_pat, "build/lib.a"));
    assert!(glob_matches(utf8_pat, "café.txt"));
    assert!(!glob_matches(utf8_pat, "caféx.txt"));
}

#[test]
fn extract_archive_to_manifest_multi_member_gzip_extracts_all_entries() {
    // Arrange: concatenate two independent gzip members representing a single tar stream.
    let tmp = tempdir().unwrap();
    let cache = LayeredCache::local_only(LocalCache::open(tmp.path()).unwrap());
    let mut tar_bytes = Vec::new();
    {
        let mut builder = TarBuilder::new(&mut tar_bytes);
        for (name, body) in [
            ("first.txt", b"one".as_slice()),
            ("second.txt", b"two".as_slice()),
        ] {
            let mut header = TarHeader::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, name, body).unwrap();
        }
        builder.finish().unwrap();
    }
    let split = tar_bytes.len() / 2;
    let mut multi_gz = Vec::new();
    for chunk in [&tar_bytes[..split], &tar_bytes[split..]] {
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(chunk).unwrap();
        multi_gz.extend_from_slice(&enc.finish().unwrap());
    }
    let archive_path = tmp.path().join("multi.tar.gz");
    fs::write(&archive_path, multi_gz).unwrap();

    // Act: extract the multi-member gzip archive.
    let manifest = extract_archive_to_manifest(&archive_path, "", None, &cache).unwrap();

    // Assert: both entries from across the member boundary are captured.
    let paths: Vec<&str> = manifest
        .entries
        .iter()
        .map(|entry| entry.rel_path.as_str())
        .collect();
    assert_eq!(paths, vec!["first.txt", "second.txt"]);
}

#[test]
fn extract_archive_to_manifest_tar_streams_hardlinks_symlinks_nested_dirs_and_strip_prefix() {
    // Arrange: build a plain .tar with strip_prefix, nested dirs, executable, hardlink, and relative symlink.
    let tmp = tempdir().unwrap();
    let cache = LayeredCache::local_only(LocalCache::open(tmp.path()).unwrap());
    let archive_path = tmp.path().join("pkg.tar");
    let mut tar_bytes = Vec::new();
    {
        let mut builder = TarBuilder::new(&mut tar_bytes);
        let body = b"#!/bin/sh\necho hi\n";
        let mut file_header = TarHeader::new_gnu();
        file_header.set_size(body.len() as u64);
        file_header.set_mode(0o755);
        file_header.set_cksum();
        builder
            .append_data(&mut file_header, "top-1.0/bin/tool.sh", body.as_slice())
            .unwrap();
        let mut link_header = TarHeader::new_gnu();
        link_header.set_entry_type(EntryType::Link);
        link_header.set_size(0);
        link_header.set_mode(0o755);
        link_header.set_cksum();
        builder
            .append_link(
                &mut link_header,
                "top-1.0/bin/tool-hard",
                "top-1.0/bin/tool.sh",
            )
            .unwrap();
        let mut sym_header = TarHeader::new_gnu();
        sym_header.set_entry_type(EntryType::Symlink);
        sym_header.set_size(0);
        sym_header.set_mode(0o777);
        sym_header.set_cksum();
        builder
            .append_link(&mut sym_header, "top-1.0/sub/link", "../bin/tool.sh")
            .unwrap();
        builder.finish().unwrap();
    }
    fs::write(&archive_path, tar_bytes).unwrap();

    // Act: stream the plain tar archive directly into CAS with strip_prefix.
    let manifest = extract_archive_to_manifest(&archive_path, "top-1.0", None, &cache).unwrap();

    // Assert: nested paths are stripped, hardlink shares digest/exec bit, symlink is preserved, and no exec temp dir was created.
    assert!(!tmp.path().join("exec").exists());
    let tool = manifest
        .entries
        .iter()
        .find(|e| e.rel_path == "bin/tool.sh")
        .unwrap();
    let hard = manifest
        .entries
        .iter()
        .find(|e| e.rel_path == "bin/tool-hard")
        .unwrap();
    let sym = manifest
        .entries
        .iter()
        .find(|e| e.rel_path == "sub/link")
        .unwrap();
    assert!(tool.executable);
    assert_eq!(hard.digest, tool.digest);
    assert_eq!(hard.executable, tool.executable);
    assert_eq!(sym.symlink_target.as_deref(), Some("../bin/tool.sh"));
    assert!(cache.local().contains_blob(&tool.digest).unwrap());
}

#[test]
fn extract_archive_to_manifest_tar_path_traversal_is_rejected() {
    // Arrange: build a tar archive containing a parent-directory escape entry.
    let tmp = tempdir().unwrap();
    let cache = LayeredCache::local_only(LocalCache::open(tmp.path()).unwrap());
    let archive_path = tmp.path().join("evil.tar");
    let mut tar_bytes = Vec::new();
    {
        let mut builder = TarBuilder::new(&mut tar_bytes);
        let mut header = TarHeader::new_gnu();
        let name = b"safe/../escape.txt";
        header.as_gnu_mut().unwrap().name[..name.len()].copy_from_slice(name);
        header.set_size(4);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append(&header, b"oops".as_slice()).unwrap();
        builder.finish().unwrap();
    }
    fs::write(&archive_path, tar_bytes).unwrap();

    // Act: attempt to extract the malicious archive.
    let result = extract_archive_to_manifest(&archive_path, "", Some("tar"), &cache);

    // Assert: traversal path is rejected.
    assert!(result.is_err());
}

#[test]
#[cfg(unix)]
fn materialize_outputs_rematerializing_dir_with_leaf_symlink_succeeds() {
    // Arrange: capture a directory output containing a regular file and a nested leaf symlink.
    let tmp = tempdir().unwrap();
    let cache = LayeredCache::local_only(LocalCache::open(tmp.path()).unwrap());
    let file_digest = cache.put_bytes(b"target").unwrap();
    let link_target = "real.txt".to_string();
    let manifest = TreeManifest::from_entries(vec![
        TreeEntry {
            rel_path: "sub/real.txt".to_string(),
            digest: file_digest,
            executable: false,
            symlink_target: None,
        },
        TreeEntry {
            rel_path: "sub/link.txt".to_string(),
            digest: Digest {
                sha256: sha256_bytes(link_target.as_bytes()),
                size_bytes: link_target.len() as u64,
            },
            executable: false,
            symlink_target: Some(link_target),
        },
    ])
    .unwrap();
    let owner = ConfiguredLabel {
        target: CanonicalLabel::parse("//pkg:dir", &RepoId::root(), "").unwrap(),
        config: ConfigId("cfg".to_string()),
    };
    let outputs = BTreeMap::from([("out_dir".to_string(), ArtifactValue::Directory { manifest })]);
    let mut stats = Stats::default();

    // Act: materialize the directory output twice into the same repository root.
    let repo_root = tmp.path().join("repo");
    materialize_outputs(&repo_root, &owner, &outputs, &cache, &mut stats).unwrap();
    let second = materialize_outputs(&repo_root, &owner, &outputs, &cache, &mut stats);

    // Assert: second materialization succeeds without flagging the existing leaf symlink.
    assert!(second.is_ok(), "{second:?}");
    let out_link = Path::new(&second.unwrap()[0].path).join("sub/link.txt");
    assert_eq!(fs::read_link(&out_link).unwrap(), Path::new("real.txt"));
}

#[test]
#[cfg(unix)]
fn stage_inputs_with_writable_cwd_skips_projected_child_and_makes_base_dir_writable() {
    // Arrange: a Declared directory input plus a Projected file input inside it, with writable_cwd on the Projected input.
    let tmp = tempdir().unwrap();
    let cache = LayeredCache::local_only(LocalCache::open(tmp.path()).unwrap());
    let file_digest = cache.put_bytes(b"hello").unwrap();
    let manifest = TreeManifest::from_entries(vec![TreeEntry {
        rel_path: "sub/tool.txt".to_string(),
        digest: file_digest.clone(),
        executable: false,
        symlink_target: None,
    }])
    .unwrap();
    let owner = ConfiguredLabel {
        target: CanonicalLabel::parse("//pkg:base", &RepoId::root(), "").unwrap(),
        config: ConfigId("cfg".to_string()),
    };
    let base_dir = ArtifactId::Declared {
        owner,
        action_idx: 0,
        short_path: "tree".to_string(),
        is_dir: true,
    };
    let projected = ArtifactId::Projected {
        base: Box::new(base_dir.clone()),
        sub_path: "sub/tool.txt".to_string(),
    };
    let inputs = BTreeMap::from([
        (base_dir.clone(), ArtifactValue::Directory { manifest }),
        (
            projected.clone(),
            ArtifactValue::File {
                digest: file_digest,
                executable: false,
            },
        ),
    ]);
    let exec_root = tmp.path().join("exec");

    // Act: stage inputs requesting writable_cwd inside the base directory.
    stage_inputs_with_writable_cwd(&exec_root, &inputs, &cache, Some(&projected)).unwrap();

    // Assert: base dir is materialized as a real writable directory instead of a symlink.
    let staged_base = exec_root.join(base_dir.canonical_rel_path());
    let meta = fs::symlink_metadata(&staged_base).unwrap();
    assert!(meta.is_dir());
    assert!(!meta.file_type().is_symlink());
    assert_eq!(
        fs::read_to_string(staged_base.join("sub/tool.txt")).unwrap(),
        "hello"
    );
}

#[test]
#[cfg(unix)]
fn exec_sandbox_drop_removes_readonly_subdirectory() {
    // Arrange: create an ExecSandbox containing a 0o555 subdirectory and a 0o444 file.
    let base = tempdir().unwrap();
    let sandbox = ExecSandbox::new_in(base.path()).unwrap();
    let sandbox_dir = sandbox.root().parent().unwrap().to_path_buf();
    let ro_subdir = sandbox.root().join("readonly");
    let ro_file = ro_subdir.join("locked.txt");
    fs::create_dir_all(&ro_subdir).unwrap();
    fs::write(&ro_file, b"immutable").unwrap();
    fs::set_permissions(&ro_file, Permissions::from_mode(0o444)).unwrap();
    fs::set_permissions(&ro_subdir, Permissions::from_mode(0o555)).unwrap();

    // Act: drop the sandbox.
    drop(sandbox);

    // Assert: the sandbox directory and its read-only contents were fully removed.
    assert!(!sandbox_dir.exists());
}

#[test]
fn is_abs_host_path_rejects_colon_delimited_search_paths() {
    // Arrange: compare a single binary path, a target label, and a PATH search list.
    let bin = "/usr/bin/env";
    let label = "//pkg:target";
    let search_path = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin";

    // Act: classify each string.
    let bin_ok = is_abs_host_path(bin);
    let label_ok = is_abs_host_path(label);
    let search_ok = is_abs_host_path(search_path);

    // Assert: only the single absolute host path is accepted.
    assert!(bin_ok);
    assert!(!label_ok);
    assert!(!search_ok);
}

fn make_zip_custom(name: &str, data: &[u8], flags: u16, crc32: u32, uncomp_size: u32) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();
    let local_offset = out.len() as u32;
    out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
    out.extend_from_slice(&20u16.to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&crc32.to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&uncomp_size.to_le_bytes());
    out.extend_from_slice(&(name.len() as u16).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(name.as_bytes());
    out.extend_from_slice(data);
    cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
    cd.extend_from_slice(&0x031eu16.to_le_bytes());
    cd.extend_from_slice(&20u16.to_le_bytes());
    cd.extend_from_slice(&flags.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u32.to_le_bytes());
    cd.extend_from_slice(&crc32.to_le_bytes());
    cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
    cd.extend_from_slice(&uncomp_size.to_le_bytes());
    cd.extend_from_slice(&(name.len() as u16).to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&(0o100644u32 << 16).to_le_bytes());
    cd.extend_from_slice(&local_offset.to_le_bytes());
    cd.extend_from_slice(name.as_bytes());
    let cd_offset = out.len() as u32;
    out.extend_from_slice(&cd);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&(cd.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

#[test]
fn extract_archive_zip_encrypted_entry_returns_error() {
    // Arrange: craft a ZIP entry with the general-purpose encryption bit set.
    let dir = tempdir().unwrap();
    let cache = LayeredCache::local_only(LocalCache::open(dir.path()).unwrap());
    let data = b"secret";
    let mut crc = Crc::new();
    crc.update(data);
    let zip_bytes = make_zip_custom("secret.txt", data, 1, crc.sum(), data.len() as u32);

    // Act: attempt to extract the encrypted archive.
    let err = execute_extract(dir.path(), &cache, &zip_bytes, "", "enc").unwrap_err();

    // Assert: encrypted entries are rejected explicitly.
    assert!(err.to_string().contains("encrypted"), "{err}");
}

#[test]
fn extract_archive_zip_size_or_crc_mismatch_returns_error() {
    // Arrange: craft ZIPs with a mismatched uncompressed size and a corrupted CRC-32.
    let dir = tempdir().unwrap();
    let cache = LayeredCache::local_only(LocalCache::open(dir.path()).unwrap());
    let data = b"payload";
    let mut crc = Crc::new();
    crc.update(data);
    let bad_size_zip = make_zip_custom("a.txt", data, 0, crc.sum(), (data.len() + 4) as u32);
    let bad_crc_zip = make_zip_custom("b.txt", data, 0, crc.sum() ^ 0xdead_beef, data.len() as u32);

    // Act: attempt to extract both tampered ZIP archives.
    let size_err = execute_extract(dir.path(), &cache, &bad_size_zip, "", "badsize").unwrap_err();
    let crc_err = execute_extract(dir.path(), &cache, &bad_crc_zip, "", "badcrc").unwrap_err();

    // Assert: both size mismatch and CRC-32 mismatch fail loudly.
    assert!(size_err.to_string().contains("size mismatch"), "{size_err}");
    assert!(crc_err.to_string().contains("CRC-32 mismatch"), "{crc_err}");
}

#[test]
fn extract_archive_zip_file_then_empty_dir_ancestor_collision_returns_error() {
    // Arrange: craft a ZIP containing regular file "a" followed by empty directory "a/b/".
    let dir = tempdir().unwrap();
    let cache = LayeredCache::local_only(LocalCache::open(dir.path()).unwrap());
    let zip_bytes = make_zip(&[
        ("a", b"file-body", 0, 0o100644, 0x031e),
        ("a/b/", b"", 0, 0o040755, 0x031e),
    ]);

    // Act: attempt to extract the colliding archive.
    let err = execute_extract(dir.path(), &cache, &zip_bytes, "", "collide").unwrap_err();

    // Assert: ancestor file collision is rejected even for empty directories.
    assert!(err.to_string().contains("traverses existing file"), "{err}");
}

#[test]
fn download_file_offline_cache_miss_returns_error() {
    // Arrange: create a DownloadFile action whose digest is absent from local cache.
    let dir = tempdir().unwrap();
    let cache = LayeredCache::local_only(LocalCache::open(dir.path()).unwrap());
    let action = ActionSpec {
        idx: 0,
        category: "download".to_string(),
        identifier: "offline".to_string(),
        outputs: vec![DeclaredOutput {
            short_path: "file.bin".to_string(),
            is_dir: false,
        }],
        kind: ActionKind::DownloadFile {
            urls: vec!["http://127.0.0.1:9/never-fetched".to_string()],
            sha256: "a".repeat(64),
            size_bytes: Some(4),
            executable: false,
            output_idx: 0,
        },
    };
    let owner = test_owner("offline-dl");
    let platform = test_platform();

    // Act: execute the action with offline = true.
    let err = LocalExecutor
        .execute(&ActionContext {
            owner: &owner,
            action: &action,
            inputs: &BTreeMap::new(),
            exec_root: &dir.path().join("exec"),
            tmp_dir: &dir.path().join("tmp"),
            cache: &cache,
            platform: &platform,
            offline: true,
            sandbox_mode: SandboxMode::Auto,
            workspace_roots: &[],
        })
        .unwrap_err();

    // Assert: execution fails fast without spawning curl.
    assert!(err.to_string().contains("--offline"), "{err}");
}

#[test]
fn sandbox_policy_blocks_roots_and_allows_toolchain_prefix() {
    // Arrange: build a policy with workspace root, toolchain bin, flag path, and scratch env vars.
    let dir = tempdir().unwrap();
    let repo_root = dir.path().join("repo");
    let exec_root = repo_root.join("weld-out/exec/run-1/root");
    let tmp_dir = dir.path().join("tmp");
    let trees_root = repo_root.join("weld-out/trees");
    let cas_dir = repo_root.join("weld-out/cas");
    let toolchain_bin = dir.path().join("toolchain/bin");
    let toolchain_root = dir.path().join("toolchain");
    let tool = toolchain_bin.join("compiler");
    let flag_path = dir.path().join("extra/sysroot");
    let repo_secret = repo_root.join("secret.txt");
    let path_bin = dir.path().join("path-tool/bin");
    let path_root = dir.path().join("path-tool");
    let home = env::var_os("HOME").map(PathBuf::from);
    let mut env_map = BTreeMap::new();
    env_map.insert(
        "TMPDIR".to_string(),
        dir.path().join("skip-tmp").to_string_lossy().into_owned(),
    );
    env_map.insert(
        "WELD_SCRATCH_PATH".to_string(),
        dir.path()
            .join("skip-scratch")
            .to_string_lossy()
            .into_owned(),
    );
    env_map.insert("PATH".to_string(), path_bin.to_string_lossy().into_owned());
    let args = vec![
        format!("--sysroot={}", flag_path.display()),
        repo_secret.to_string_lossy().into_owned(),
    ];
    let ctx = SandboxContext {
        mode: SandboxMode::Auto,
        trees_root: Some(&trees_root),
        cas_dir: Some(&cas_dir),
        workspace_roots: from_ref(&repo_root),
    };

    // Act: resolve the sandbox allowlist for the synthetic action.
    let policy = SandboxPolicy::for_action(&exec_root, &tmp_dir, &ctx, &tool, &args, &env_map);

    // Assert: toolchain prefixes and flag RHS are allowed while blocked roots and repo files are excluded.
    assert!(policy.rw_dirs.contains(&exec_root));
    assert!(policy.rw_dirs.contains(&tmp_dir));
    assert!(policy.ro_paths.contains(&trees_root));
    assert!(policy.ro_paths.contains(&cas_dir));
    assert!(policy.ro_paths.contains(&toolchain_root));
    assert!(policy.ro_paths.contains(&path_root));
    assert!(policy.ro_paths.contains(&flag_path));
    assert!(!policy.ro_paths.contains(&repo_root));
    assert!(!policy.ro_paths.contains(&repo_secret));
    assert!(!policy.ro_paths.contains(&Path::new("/").to_path_buf()));
    assert!(!policy.ro_paths.contains(&Path::new("/tmp").to_path_buf()));
    assert!(!policy.ro_paths.contains(&dir.path().join("skip-tmp")));
    assert!(!policy.ro_paths.contains(&dir.path().join("skip-scratch")));
    if let Some(home_dir) = home {
        assert!(!policy.ro_paths.contains(&home_dir));
    }
}

#[test]
fn sandbox_policy_expands_system_dir_to_exclude_nested_blocked_path() {
    // Arrange: build a synthetic system root containing a nested blocked home directory.
    let dir = tempdir().unwrap();
    let sys_root = dir.path().join("usr");
    let sys_bin = sys_root.join("bin");
    let local_bin = sys_root.join("local/bin");
    let nested_home = sys_root.join("local/google/home/user");
    fs::create_dir_all(&sys_bin).unwrap();
    fs::create_dir_all(&local_bin).unwrap();
    fs::create_dir_all(&nested_home).unwrap();
    let mut ro_paths = Vec::new();
    let seen_rw = HashSet::new();
    let mut seen_ro = HashSet::new();

    // Act: expand the synthetic system root while excluding the nested home directory.
    let blocked = BlockedPaths::from_env_and_roots(&[]);
    expand_dir_excluding(
        &sys_root,
        &[nested_home.as_path()],
        &blocked,
        &mut ro_paths,
        &seen_rw,
        &mut seen_ro,
    );

    // Assert: sibling system directories are allowed while the nested home and its ancestors are excluded.
    assert!(ro_paths.contains(&sys_bin));
    assert!(ro_paths.contains(&local_bin));
    assert!(!ro_paths.contains(&sys_root));
    assert!(!ro_paths.contains(&sys_root.join("local")));
    assert!(!ro_paths.contains(&nested_home));
}

#[test]
fn sandbox_policy_blocks_ancestor_containing_workspace_root_from_program_prefix() {
    // Arrange: place a workspace root under a synthetic /usr-like prefix with a sibling bin tool.
    let dir = tempdir().unwrap();
    let prefix = dir.path().join("sys");
    let tool = prefix.join("bin/runner");
    let repo_root = prefix.join("nested/repo");
    fs::create_dir_all(tool.parent().unwrap()).unwrap();
    fs::create_dir_all(&repo_root).unwrap();
    fs::write(&tool, "").unwrap();
    let ctx = SandboxContext {
        mode: SandboxMode::Auto,
        trees_root: None,
        cas_dir: None,
        workspace_roots: from_ref(&repo_root),
    };

    // Act: compute the sandbox policy when executing the sibling bin tool.
    let policy = SandboxPolicy::for_action(
        &repo_root.join("exec"),
        &dir.path().join("tmp"),
        &ctx,
        &tool,
        &[],
        &BTreeMap::new(),
    );

    // Assert: the tool's bin directory is allowed while the ancestor prefix holding repo_root is excluded.
    assert!(policy.ro_paths.contains(&prefix.join("bin")));
    assert!(!policy.ro_paths.contains(&prefix));
    assert!(!policy.ro_paths.contains(&repo_root));
}

#[cfg(target_os = "linux")]
#[test]
fn landlock_action_blocks_repo_root_and_home_reads_on_linux() {
    // Arrange: create undeclared secrets in a repo root, graph.db, and collect $HOME when present.
    let Some(abi) = landlock_abi_version() else {
        return;
    };
    assert!(abi >= 1);
    let dir = tempdir().unwrap();
    let repo_root = dir.path().join("repo");
    let state_dir = repo_root.join("weld-out");
    let cache = LayeredCache::local_only(LocalCache::open(&state_dir).unwrap());
    let secret = repo_root.join("secret.txt");
    let graph_db = state_dir.join("graph.db");
    fs::write(&secret, "repo-secret").unwrap();
    fs::write(&graph_db, "db-secret").unwrap();
    let exec_root = state_dir.join("exec/run-1/root");
    let tmp_dir = dir.path().join("tmp");
    fs::create_dir_all(&exec_root).unwrap();
    fs::create_dir_all(&tmp_dir).unwrap();
    let owner = test_owner("blocked-read");
    let platform = test_platform();
    let mut probes = vec![
        ("repo", format!("cat '{}'", secret.display())),
        ("graph-db", format!("cat '{}'", graph_db.display())),
    ];
    if let Some(home) = env::var_os("HOME").filter(|v| !v.is_empty()) {
        let home_path = Path::new(&home);
        if home_path.is_dir() && home_path != Path::new("/") && home_path != Path::new("/tmp") {
            let home_file = fs::read_dir(home_path).ok().and_then(|entries| {
                entries.flatten().find_map(|entry| {
                    entry
                        .file_type()
                        .ok()
                        .filter(|ft| ft.is_file())
                        .map(|_| entry.path())
                })
            });
            if let Some(file_path) = home_file {
                probes.push(("home", format!("cat '{}'", file_path.display())));
            }
        }
    }
    let roots = vec![repo_root];

    // Act: execute each undeclared read probe separately under SandboxMode::Auto.
    let errors: Vec<(String, String)> = probes
        .into_iter()
        .enumerate()
        .map(|(idx, (label, script))| {
            let out_id = ArtifactId::Declared {
                owner: owner.clone(),
                action_idx: idx as u32,
                short_path: format!("{label}.txt"),
                is_dir: false,
            };
            let action = ActionSpec {
                idx: idx as u32,
                category: "run".to_string(),
                identifier: label.to_string(),
                outputs: vec![DeclaredOutput {
                    short_path: format!("{label}.txt"),
                    is_dir: false,
                }],
                kind: ActionKind::Run {
                    cmd: CmdArgsSpec {
                        parts: vec![
                            CmdArgPart::Literal("/bin/sh".to_string()),
                            CmdArgPart::Literal("-c".to_string()),
                            CmdArgPart::Literal(script),
                            CmdArgPart::Literal("sh".to_string()),
                            CmdArgPart::Output(out_id),
                        ],
                        ..CmdArgsSpec::default()
                    },
                    env: BTreeMap::new(),
                    cwd: None,
                    local_only: true,
                    allow_cache_upload: false,
                },
            };
            let err = LocalExecutor
                .execute(&ActionContext {
                    owner: &owner,
                    action: &action,
                    inputs: &BTreeMap::new(),
                    exec_root: &exec_root,
                    tmp_dir: &tmp_dir,
                    cache: &cache,
                    platform: &platform,
                    offline: false,
                    sandbox_mode: SandboxMode::Auto,
                    workspace_roots: &roots,
                })
                .unwrap_err();
            (label.to_string(), err.to_string())
        })
        .collect();

    // Assert: Landlock denies every undeclared path individually with Permission denied.
    for (label, err) in errors {
        assert!(
            err.contains("Permission denied"),
            "probe {label} did not fail with Permission denied: {err}"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn landlock_action_allows_staged_trees_exec_root_tmp_and_declared_host_tools() {
    // Arrange: stage a tree input symlinked into weld-out/trees and create an external bin/lib tool.
    let dir = tempdir().unwrap();
    let repo_root = dir.path().join("repo");
    let state_dir = repo_root.join("weld-out");
    let cache = LayeredCache::local_only(LocalCache::open(&state_dir).unwrap());
    let host_dir = tempdir().unwrap();
    let tool_bin = host_dir.path().join("bin/helper");
    let tool_lib = host_dir.path().join("lib/msg.txt");
    fs::create_dir_all(tool_bin.parent().unwrap()).unwrap();
    fs::create_dir_all(tool_lib.parent().unwrap()).unwrap();
    fs::write(&tool_lib, "from-lib").unwrap();
    fs::write(
        &tool_bin,
        r#"#!/bin/sh
set -eu
script_dir=$(dirname "$0")
echo tmp-ok > "$TMPDIR/scratch"
mkdir -p stage_a stage_b
echo mv-ok > stage_a/item
mv stage_a/item stage_b/item
echo ignored > /dev/null
printf '%s|%s|%s|%s' "$(cat bundle/entry.txt)" "$(cat "$script_dir/../lib/msg.txt")" "$(cat "$TMPDIR/scratch")" "$(cat stage_b/item)" > "$1"
"#,
    )
    .unwrap();
    fs::set_permissions(&tool_bin, Permissions::from_mode(0o755)).unwrap();
    let tree_digest = cache.put_bytes(b"from-tree").unwrap();
    let tree_id = ArtifactId::Source {
        repo: RepoId::root(),
        path: "bundle".to_string(),
        package: String::new(),
    };
    let manifest = TreeManifest::from_entries(vec![TreeEntry {
        rel_path: "entry.txt".to_string(),
        digest: tree_digest,
        executable: false,
        symlink_target: None,
    }])
    .unwrap();
    let inputs = BTreeMap::from([(tree_id, ArtifactValue::Directory { manifest })]);
    let owner = test_owner("allowed-run");
    let platform = test_platform();
    let out_id = ArtifactId::Declared {
        owner: owner.clone(),
        action_idx: 0,
        short_path: "out.txt".to_string(),
        is_dir: false,
    };
    let action = ActionSpec {
        idx: 0,
        category: "run".to_string(),
        identifier: "allowed".to_string(),
        outputs: vec![DeclaredOutput {
            short_path: "out.txt".to_string(),
            is_dir: false,
        }],
        kind: ActionKind::Run {
            cmd: CmdArgsSpec {
                parts: vec![
                    CmdArgPart::Literal(tool_bin.to_string_lossy().into_owned()),
                    CmdArgPart::Output(out_id),
                ],
                ..CmdArgsSpec::default()
            },
            env: BTreeMap::new(),
            cwd: None,
            local_only: true,
            allow_cache_upload: false,
        },
    };
    let exec_root = state_dir.join("exec/run-1/root");
    let tmp_dir = dir.path().join("tmp");
    let roots = vec![repo_root];

    // Act: execute the declared external bin/lib tool as argv[0] under SandboxMode::Auto.
    let result = LocalExecutor
        .execute(&ActionContext {
            owner: &owner,
            action: &action,
            inputs: &inputs,
            exec_root: &exec_root,
            tmp_dir: &tmp_dir,
            cache: &cache,
            platform: &platform,
            offline: false,
            sandbox_mode: SandboxMode::Auto,
            workspace_roots: &roots,
        })
        .unwrap();

    // Assert: tree symlink, sibling ../lib read, TMPDIR, /dev/null truncation, and cross-dir rename all succeed.
    let ArtifactValue::File { digest, .. } = result.outputs.get("out.txt").unwrap() else {
        panic!("expected file output");
    };
    let text = String::from_utf8(cache.get_bytes(digest).unwrap().unwrap()).unwrap();
    assert_eq!(text, "from-tree|from-lib|tmp-ok|mv-ok");
}

#[cfg(target_os = "linux")]
#[test]
fn sandbox_off_allows_unsandboxed_action_execution() {
    // Arrange: create an undeclared file inside the repo root.
    let dir = tempdir().unwrap();
    let repo_root = dir.path().join("repo");
    let state_dir = repo_root.join("weld-out");
    let cache = LayeredCache::local_only(LocalCache::open(&state_dir).unwrap());
    let secret = repo_root.join("secret.txt");
    fs::write(&secret, "repo-secret").unwrap();
    let owner = test_owner("unsandboxed");
    let platform = test_platform();
    let out_id = ArtifactId::Declared {
        owner: owner.clone(),
        action_idx: 0,
        short_path: "out.txt".to_string(),
        is_dir: false,
    };
    let action = ActionSpec {
        idx: 0,
        category: "run".to_string(),
        identifier: "unsandboxed".to_string(),
        outputs: vec![DeclaredOutput {
            short_path: "out.txt".to_string(),
            is_dir: false,
        }],
        kind: ActionKind::Run {
            cmd: CmdArgsSpec {
                parts: vec![
                    CmdArgPart::Literal("/bin/sh".to_string()),
                    CmdArgPart::Literal("-c".to_string()),
                    CmdArgPart::Literal(format!("cat '{}' > \"$1\"", secret.display())),
                    CmdArgPart::Literal("sh".to_string()),
                    CmdArgPart::Output(out_id),
                ],
                ..CmdArgsSpec::default()
            },
            env: BTreeMap::new(),
            cwd: None,
            local_only: true,
            allow_cache_upload: false,
        },
    };
    let exec_root = state_dir.join("exec/run-1/root");
    let tmp_dir = dir.path().join("tmp");
    let roots = vec![repo_root];

    // Act: execute the action with SandboxMode::Off.
    let result = LocalExecutor
        .execute(&ActionContext {
            owner: &owner,
            action: &action,
            inputs: &BTreeMap::new(),
            exec_root: &exec_root,
            tmp_dir: &tmp_dir,
            cache: &cache,
            platform: &platform,
            offline: false,
            sandbox_mode: SandboxMode::Off,
            workspace_roots: &roots,
        })
        .unwrap();

    // Assert: unsandboxed execution reads the undeclared file cleanly.
    let ArtifactValue::File { digest, .. } = result.outputs.get("out.txt").unwrap() else {
        panic!("expected file output");
    };
    let text = String::from_utf8(cache.get_bytes(digest).unwrap().unwrap()).unwrap();
    assert_eq!(text, "repo-secret");
}

#[cfg(unix)]
#[test]
fn extract_archive_corrupt_xz_surfaces_xz_stderr_context() {
    // Arrange: write XZ magic followed by invalid payload bytes.
    let dir = tempdir().unwrap();
    let cache = LayeredCache::local_only(LocalCache::open(dir.path()).unwrap());
    let mut corrupt = vec![0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00];
    corrupt.extend_from_slice(b"not-valid-xz-stream");

    // Act: attempt to extract the corrupt .tar.xz stream.
    let err = execute_extract(dir.path(), &cache, &corrupt, "", "xz").unwrap_err();

    // Assert: error surfaces xz failure context rather than only a tar EOF message.
    let message = format!("{err:#}");
    assert!(
        message.contains("xz decompression failed"),
        "unexpected error: {message}"
    );
}

#[cfg(unix)]
#[test]
fn extract_archive_tar_non_utf8_path_returns_error() {
    // Arrange: build a tar archive whose entry path contains invalid UTF-8 bytes.
    let dir = tempdir().unwrap();
    let tar_path = dir.path().join("bad-utf8.tar");
    {
        let file = File::create(&tar_path).unwrap();
        let mut builder = TarBuilder::new(file);
        let data = b"payload";
        let mut header = TarHeader::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        let bad_path = Path::new(OsStr::from_bytes(b"dir/\xff.txt"));
        builder
            .append_data(&mut header, bad_path, &data[..])
            .unwrap();
        builder.finish().unwrap();
    }
    let cache = LayeredCache::local_only(LocalCache::open(dir.path()).unwrap());

    // Act: extract the tar archive containing a non-UTF-8 path.
    let result = extract_archive_to_manifest(&tar_path, "", Some("tar"), &cache);

    // Assert: extraction fails loudly on non-UTF-8 paths.
    let err = result.unwrap_err().to_string();
    assert!(err.contains("non-UTF-8"), "unexpected error: {err}");
}

#[cfg(unix)]
#[test]
fn run_subprocess_background_grandchild_returns_without_hanging() {
    // Arrange: spawn a shell that starts a long-lived grandchild inheriting stdout/stderr.
    let dir = tempdir().unwrap();
    let exec_root = dir.path().join("exec");
    let tmp_dir = dir.path().join("tmp");
    fs::create_dir_all(&exec_root).unwrap();
    let argv = vec![
        "/bin/sh".to_string(),
        "-c".to_string(),
        "sleep 30 & echo done".to_string(),
    ];
    let start = Instant::now();

    // Act: execute the subprocess and measure elapsed wall time.
    let output = run_subprocess(&exec_root, &tmp_dir, &argv, &BTreeMap::new(), &exec_root).unwrap();

    // Assert: parent exit kills the grandchild and unblocks pipe readers promptly.
    assert_eq!(output.exit_code, 0);
    assert_eq!(output.stdout.trim(), "done");
    assert!(start.elapsed() < Duration::from_secs(5));
}

#[test]
fn compute_map_item_digest_extra_staged_input_changes_digest() {
    // Arrange: build a MapSpec whose staged inputs include an extra runner artifact outside spec.inputs.
    let platform = test_platform();
    let listed = ArtifactId::Source {
        repo: RepoId::root(),
        path: "case.txt".to_string(),
        package: String::new(),
    };
    let runner = ArtifactId::Source {
        repo: RepoId::root(),
        path: "runner.bin".to_string(),
        package: String::new(),
    };
    let spec = MapSpec {
        map_name: "tests".to_string(),
        discover_cmd: CmdArgsSpec::default(),
        run_cmd: CmdArgsSpec {
            parts: vec![CmdArgPart::Artifact(runner.clone())],
            ..CmdArgsSpec::default()
        },
        env: BTreeMap::new(),
        inputs: vec![listed.clone()],
        fingerprint_covered_inputs: vec![],
        batch: false,
        max_batch_size: 1,
        is_test: true,
    };
    let case = TestCaseSpec {
        id: "c1".to_string(),
        fingerprint: "fp".to_string(),
        inputs: vec!["case.txt".to_string()],
    };
    let make_inputs = |runner_bytes: &[u8]| {
        BTreeMap::from([
            (
                listed.clone(),
                ArtifactValue::File {
                    digest: Digest {
                        sha256: sha256_bytes(b"case"),
                        size_bytes: 4,
                    },
                    executable: false,
                },
            ),
            (
                runner.clone(),
                ArtifactValue::File {
                    digest: Digest {
                        sha256: sha256_bytes(runner_bytes),
                        size_bytes: runner_bytes.len() as u64,
                    },
                    executable: true,
                },
            ),
        ])
    };
    let inputs_v1 = make_inputs(b"runner-v1");
    let inputs_v2 = make_inputs(b"runner-v2");
    let resolve_tset = |_: &str| None;

    // Act: compute digests with two different runner contents and via PreparedMapDigest.
    let d1 = compute_map_item_digest(&spec, &case, &inputs_v1, &platform).unwrap();
    let d2 = compute_map_item_digest(&spec, &case, &inputs_v2, &platform).unwrap();
    let prepared = PreparedMapDigest::new(&spec, &inputs_v1, &platform, &resolve_tset).unwrap();
    let d1_prepared = prepared.compute_case_digest(&case).unwrap();

    // Assert: extra staged input changes digest and prepared helper matches direct computation.
    assert_ne!(d1, d2);
    assert_eq!(d1, d1_prepared);
}

#[test]
fn validate_symlink_map_unsafe_initial_target_returns_error() {
    // Arrange: construct maps whose initial symlink targets are unsafe.
    let cases = [
        BTreeMap::from([("link".to_string(), "/etc/passwd".to_string())]),
        BTreeMap::from([("link".to_string(), "..\\escape".to_string())]),
        BTreeMap::from([("link".to_string(), String::new())]),
        BTreeMap::from([("link".to_string(), "a\0b".to_string())]),
    ];

    // Act: validate each symlink map directly.
    let results: Vec<_> = cases.iter().map(validate_symlink_map).collect();

    // Assert: every unsafe initial target is rejected.
    for (idx, result) in results.iter().enumerate() {
        assert!(result.is_err(), "case {idx} should fail: {:?}", cases[idx]);
    }
}

#[cfg(unix)]
#[test]
fn sandbox_expand_dir_excluding_skips_symlinks_to_blocked_targets() {
    // Arrange: build a synthetic system root containing symlinks to blocked and unblocked targets.
    let dir = tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let sys_root = base.join("usr");
    let sys_bin = sys_root.join("bin");
    let nested_home = sys_root.join("local/home/user");
    let home_link = sys_root.join("home_link");
    let ancestor_link = sys_root.join("ancestor_link");
    let tmp_link = sys_root.join("tmp_link");
    let safe_link = sys_root.join("bin_link");
    fs::create_dir_all(&sys_bin).unwrap();
    fs::create_dir_all(&nested_home).unwrap();
    symlink(&nested_home, &home_link).unwrap();
    symlink(sys_root.join("local"), &ancestor_link).unwrap();
    symlink("/tmp", &tmp_link).unwrap();
    symlink(&sys_bin, &safe_link).unwrap();
    let blocked = BlockedPaths::from_env_and_roots(&[]);
    let mut ro_paths = Vec::new();
    let seen_rw = HashSet::new();
    let mut seen_ro = HashSet::new();

    // Act: expand the system root while excluding nested_home.
    expand_dir_excluding(
        &sys_root,
        &[nested_home.as_path()],
        &blocked,
        &mut ro_paths,
        &seen_rw,
        &mut seen_ro,
    );

    // Assert: symlinks to blocked targets or ancestors are excluded while safe sibling symlinks remain.
    assert!(ro_paths.contains(&sys_bin));
    assert!(ro_paths.contains(&safe_link));
    assert!(!ro_paths.contains(&home_link));
    assert!(!ro_paths.contains(&ancestor_link));
    assert!(!ro_paths.contains(&tmp_link));
}

#[cfg(target_os = "linux")]
#[test]
fn landlock_prepare_heuristic_invalid_ro_paths_succeeds() {
    // Arrange: build a SandboxPolicy with an argv path that triggers ENOTDIR when opened.
    if landlock_abi_version().is_none() {
        return;
    }
    let dir = tempdir().unwrap();
    let exec_root = dir.path().join("exec");
    let tmp_dir = dir.path().join("tmp");
    fs::create_dir_all(&exec_root).unwrap();
    fs::create_dir_all(&tmp_dir).unwrap();
    let ctx = SandboxContext {
        mode: SandboxMode::Auto,
        trees_root: None,
        cas_dir: None,
        workspace_roots: &[],
    };
    let args = vec![
        "/bin/sh/not-a-dir".to_string(),
        "--opt=/bin/sh/also-not-a-dir".to_string(),
    ];
    let policy = SandboxPolicy::for_action(
        &exec_root,
        &tmp_dir,
        &ctx,
        Path::new("/bin/sh"),
        &args,
        &BTreeMap::new(),
    );

    // Act: prepare the Landlock ruleset for the policy.
    let prepared = PreparedSandbox::prepare(&policy);

    // Assert: heuristic ENOTDIR read-only candidates do not abort sandbox preparation.
    assert!(prepared.is_ok(), "unexpected error: {:?}", prepared.err());
}

#[cfg(target_os = "linux")]
#[test]
fn landlock_attach_dropped_sandbox_still_restricts_child() {
    // Arrange: prepare a sandbox blocking a secret file outside exec_root/tmp_dir, attach it, then drop it.
    if landlock_abi_version().is_none() {
        return;
    }
    let dir = tempdir().unwrap();
    let repo_root = dir.path().join("repo");
    let exec_root = dir.path().join("exec");
    let tmp_dir = dir.path().join("tmp");
    let secret = repo_root.join("secret.txt");
    fs::create_dir_all(&repo_root).unwrap();
    fs::create_dir_all(&exec_root).unwrap();
    fs::create_dir_all(&tmp_dir).unwrap();
    fs::write(&secret, "hidden").unwrap();
    let roots = vec![repo_root];
    let ctx = SandboxContext {
        mode: SandboxMode::Auto,
        trees_root: None,
        cas_dir: None,
        workspace_roots: &roots,
    };
    let policy = SandboxPolicy::for_action(
        &exec_root,
        &tmp_dir,
        &ctx,
        Path::new("/bin/cat"),
        &[],
        &BTreeMap::new(),
    );
    let mut cmd = Command::new("/bin/cat");
    cmd.arg(&secret);
    let prepared = PreparedSandbox::prepare(&policy).unwrap().unwrap();
    prepared.attach(&mut cmd);
    drop(prepared);

    // Act: spawn the command after PreparedSandbox has been dropped.
    let output = cmd.output().unwrap();

    // Assert: the Arc-held ruleset fd stayed valid and blocked access to the secret file.
    assert!(!output.status.success());
}

#[cfg(unix)]
#[test]
fn stage_inputs_nested_file_before_parent_dir_keeps_dir_contents() {
    // Arrange: create a Declared file at dir/extra.txt (action_idx 0) iterating before Declared dir (action_idx 1).
    let tmp = tempdir().unwrap();
    let cache = LayeredCache::local_only(LocalCache::open(tmp.path()).unwrap());
    let dir_digest = cache.put_bytes(b"from-dir").unwrap();
    let extra_digest = cache.put_bytes(b"stale-extra").unwrap();
    let owner = test_owner("nested");
    let nested_file = ArtifactId::Declared {
        owner: owner.clone(),
        action_idx: 0,
        short_path: "dir/extra.txt".to_string(),
        is_dir: false,
    };
    let parent_dir = ArtifactId::Declared {
        owner,
        action_idx: 1,
        short_path: "dir".to_string(),
        is_dir: true,
    };
    assert!(nested_file < parent_dir);
    let manifest = TreeManifest::from_entries(vec![TreeEntry {
        rel_path: "inside.txt".to_string(),
        digest: dir_digest,
        executable: false,
        symlink_target: None,
    }])
    .unwrap();
    let inputs = BTreeMap::from([
        (
            nested_file,
            ArtifactValue::File {
                digest: extra_digest,
                executable: false,
            },
        ),
        (parent_dir.clone(), ArtifactValue::Directory { manifest }),
    ]);
    let exec_root = tmp.path().join("exec");

    // Act: stage both inputs into exec_root.
    stage_inputs(&exec_root, &inputs, &cache).unwrap();

    // Assert: enclosing directory is staged intact and the superseded nested file is absent.
    let staged_dir = exec_root.join(parent_dir.canonical_rel_path());
    assert_eq!(
        fs::read_to_string(staged_dir.join("inside.txt")).unwrap(),
        "from-dir"
    );
    assert!(!staged_dir.join("extra.txt").exists());
}

#[test]
fn materialize_outputs_unnormalized_entry_normalizes_before_pruning() {
    // Arrange: build a manifest with an unnormalized rel_path and a pre-existing file at the normalized path.
    let dir = tempdir().unwrap();
    let cache = LayeredCache::local_only(LocalCache::open(dir.path()).unwrap());
    let digest = cache.put_bytes(b"kept").unwrap();
    let owner = test_owner("norm-dir");
    let manifest = TreeManifest {
        entries: Arc::new(vec![TreeEntry {
            rel_path: "./file.txt".to_string(),
            digest: digest.clone(),
            executable: false,
            symlink_target: None,
        }]),
        tree_digest: digest,
    };
    let output_dir = dir.path().join(
        ArtifactId::Declared {
            owner: owner.clone(),
            action_idx: 0,
            short_path: "out".to_string(),
            is_dir: true,
        }
        .canonical_rel_path(),
    );
    fs::create_dir_all(&output_dir).unwrap();
    fs::write(output_dir.join("file.txt"), b"kept").unwrap();
    fs::write(output_dir.join("stale.txt"), b"old").unwrap();
    let outputs = BTreeMap::from([("out".to_string(), ArtifactValue::Directory { manifest })]);
    let mut stats = Stats::default();

    // Act: materialize the output directory.
    materialize_outputs(dir.path(), &owner, &outputs, &cache, &mut stats).unwrap();

    // Assert: matching normalized file is preserved without re-materializing and stale file is pruned.
    assert_eq!(stats.artifacts_materialized, 0);
    assert_eq!(
        fs::read_to_string(output_dir.join("file.txt")).unwrap(),
        "kept"
    );
    assert!(!output_dir.join("stale.txt").exists());
}

#[cfg(unix)]
#[test]
fn prune_stale_outputs_non_notfound_error_propagates() {
    // Arrange: create a regular file so statting a child path beneath it yields ENOTDIR.
    let dir = tempdir().unwrap();
    let blocking_file = dir.path().join("not-a-dir");
    fs::write(&blocking_file, b"file").unwrap();

    // Act: attempt to prune stale outputs beneath the regular file.
    let prune_err = prune_stale_outputs(
        &blocking_file.join("child"),
        &BTreeSet::new(),
        &BTreeSet::new(),
    );

    // Assert: non-NotFound errors propagate instead of returning Ok(()).
    assert!(prune_err.is_err());
}

#[test]
fn glob_matches_utf8_and_backtracking_star_match_correctly() {
    // Arrange: define ASCII backtracking and UTF-8 wildcard pattern pairs.
    let cases = [
        ("a*b*c", "axbybzc", true),
        ("a*b*c", "axbybz", false),
        ("*.rs", "main.rs", true),
        ("*é?.txt", "café1.txt", true),
        ("*é?.txt", "café12.txt", false),
        ("a**", "a", true),
    ];

    // Act: evaluate each pattern against its path.
    let actual: Vec<bool> = cases
        .iter()
        .map(|(pat, path, _)| glob_matches(pat, path))
        .collect();

    // Assert: every match result matches the expected value.
    let expected: Vec<bool> = cases.iter().map(|(_, _, want)| *want).collect();
    assert_eq!(actual, expected);
}

#[test]
fn extract_archive_zip_comment_containing_eocd_sig_succeeds() {
    // Arrange: append a ZIP comment containing the 4-byte EOCD signature bytes.
    let dir = tempdir().unwrap();
    let cache = LayeredCache::local_only(LocalCache::open(dir.path()).unwrap());
    let data = b"hello";
    let mut crc = Crc::new();
    crc.update(data);
    let mut bytes = make_zip_custom("hello.txt", data, 0, crc.sum(), data.len() as u32);
    let mut comment = b"note".to_vec();
    comment.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    comment.extend_from_slice(b"tail");
    let len = bytes.len();
    bytes[len - 2..].copy_from_slice(&(comment.len() as u16).to_le_bytes());
    bytes.extend_from_slice(&comment);
    let zip_path = dir.path().join("comment-sig.zip");
    fs::write(&zip_path, &bytes).unwrap();

    // Act: extract the ZIP archive whose comment mimics an EOCD signature.
    let manifest = extract_archive_to_manifest(&zip_path, "", Some("zip"), &cache).unwrap();

    // Assert: the real EOCD record is selected and the file entry is extracted.
    assert_eq!(manifest.entries.len(), 1);
    assert_eq!(manifest.entries[0].rel_path, "hello.txt");
}

#[test]
fn extract_archive_zip_multidisk_returns_error() {
    // Arrange: craft a ZIP whose EOCD declares a non-zero disk number.
    let dir = tempdir().unwrap();
    let cache = LayeredCache::local_only(LocalCache::open(dir.path()).unwrap());
    let data = b"hello";
    let mut crc = Crc::new();
    crc.update(data);
    let mut bytes = make_zip_custom("hello.txt", data, 0, crc.sum(), data.len() as u32);
    let eocd = bytes.len() - 22;
    bytes[eocd + 4..eocd + 6].copy_from_slice(&1u16.to_le_bytes());
    let zip_path = dir.path().join("multidisk.zip");
    fs::write(&zip_path, &bytes).unwrap();

    // Act: attempt to extract the multi-disk ZIP archive.
    let result = extract_archive_to_manifest(&zip_path, "", Some("zip"), &cache);

    // Assert: extraction explicitly rejects multi-disk archives.
    let err = result.unwrap_err().to_string();
    assert!(err.contains("multi-disk"), "unexpected error: {err}");
}

#[test]
fn extract_archive_tar_root_slash_path_returns_error() {
    // Arrange: craft a raw tar archive containing a root "/" directory entry.
    let dir = tempdir().unwrap();
    let cache = LayeredCache::local_only(LocalCache::open(dir.path()).unwrap());
    let mut header = TarHeader::new_ustar();
    header.set_entry_type(EntryType::Directory);
    header.set_size(0);
    header.set_mode(0o755);
    header.as_mut_bytes()[..3].copy_from_slice(b"///");
    header.set_cksum();
    let mut raw = header.as_bytes().to_vec();
    raw.resize(raw.len() + 1024, 0);
    let tar_path = dir.path().join("root-slash.tar");
    fs::write(&tar_path, &raw).unwrap();

    // Act: attempt to extract the tar containing an absolute root path.
    let result = extract_archive_to_manifest(&tar_path, "", Some("tar"), &cache);

    // Assert: absolute root archive paths are rejected instead of skipped.
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("absolute archive path"),
        "unexpected error: {err}"
    );
}

#[test]
fn extract_archive_tar_gz_corrupt_trailer_returns_error() {
    // Arrange: corrupt the trailing gzip CRC32 byte of an otherwise readable tar.gz archive.
    let dir = tempdir().unwrap();
    let cache = LayeredCache::local_only(LocalCache::open(dir.path()).unwrap());
    let mut bytes = make_tar_gz(&[("ok.txt", b"payload", 0o644)]);
    let last = bytes.len() - 1;
    bytes[last] ^= 0xff;
    let tgz_path = dir.path().join("bad-trailer.tar.gz");
    fs::write(&tgz_path, &bytes).unwrap();

    // Act: extract the tar.gz archive with a corrupted stream trailer.
    let result = extract_archive_to_manifest(&tgz_path, "", Some("tar.gz"), &cache);

    // Assert: draining the compressed stream detects and fails on the corrupted trailer.
    assert!(result.is_err());
}

#[cfg(unix)]
#[test]
fn run_subprocess_rooted_non_host_path_returns_error() {
    // Arrange: prepare empty execution directories and a POSIX double-slash binary path.
    let dir = tempdir().unwrap();
    let exec_root = dir.path().join("exec");
    let tmp_dir = dir.path().join("tmp");
    fs::create_dir_all(&exec_root).unwrap();
    fs::create_dir_all(&tmp_dir).unwrap();

    // Act: invoke run_subprocess with rooted paths rejected by is_abs_host_path.
    let double_slash = run_subprocess(
        &exec_root,
        &tmp_dir,
        &["//usr/bin/sh".to_string()],
        &BTreeMap::new(),
        &exec_root,
    );
    let colon_path = run_subprocess(
        &exec_root,
        &tmp_dir,
        &["/dir:with:colon/tool".to_string()],
        &BTreeMap::new(),
        &exec_root,
    );

    // Assert: both fail explicitly instead of discarding exec_root via Path::join.
    assert!(double_slash.is_err());
    assert!(colon_path.is_err());
}

#[cfg(unix)]
#[test]
fn sandbox_policy_blocks_system_dir_under_workspace_root() {
    // Arrange: configure /usr as a workspace root covering /usr and symlinked system dirs.
    let dir = tempdir().unwrap();
    let exec_root = dir.path().join("exec");
    let tmp_dir = dir.path().join("tmp");
    let blocked_root = PathBuf::from("/usr");
    let ctx = SandboxContext {
        mode: SandboxMode::Auto,
        trees_root: None,
        cas_dir: None,
        workspace_roots: from_ref(&blocked_root),
    };

    // Act: build a sandbox policy with /usr blocked.
    let policy = SandboxPolicy::for_action(
        &exec_root,
        &tmp_dir,
        &ctx,
        Path::new("tool"),
        &[],
        &BTreeMap::new(),
    );

    // Assert: /usr is not added to ro_paths through SYSTEM_RO_DIRS.
    assert!(!policy.ro_paths.contains(&blocked_root));
}

#[cfg(unix)]
#[test]
fn capture_outputs_unsupported_entry_in_dir_returns_error() {
    // Arrange: place a FIFO inside a declared directory output.
    let dir = tempdir().unwrap();
    let cache = LayeredCache::local_only(LocalCache::open(dir.path()).unwrap());
    let exec_root = dir.path().join("exec");
    let owner = test_owner("fifo-dir");
    let outputs = [DeclaredOutput {
        short_path: "out".to_string(),
        is_dir: true,
    }];
    let out_dir = exec_root.join(
        ArtifactId::Declared {
            owner: owner.clone(),
            action_idx: 0,
            short_path: "out".to_string(),
            is_dir: true,
        }
        .canonical_rel_path(),
    );
    fs::create_dir_all(&out_dir).unwrap();
    let fifo = CString::new(out_dir.join("pipe").as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);

    // Act: attempt to capture the output directory containing the FIFO.
    let result = capture_outputs(&exec_root, &owner, &outputs, &cache);

    // Assert: unsupported entry types fail loudly instead of being skipped.
    let err = result.unwrap_err().to_string();
    assert!(err.contains("unsupported entry"), "unexpected error: {err}");
}

#[cfg(target_os = "linux")]
#[test]
fn capture_outputs_non_utf8_filename_returns_error() {
    // Arrange: place a non-UTF-8 filename inside a declared directory output.
    let dir = tempdir().unwrap();
    let cache = LayeredCache::local_only(LocalCache::open(dir.path()).unwrap());
    let exec_root = dir.path().join("exec");
    let owner = test_owner("bad-utf8-dir");
    let outputs = [DeclaredOutput {
        short_path: "out".to_string(),
        is_dir: true,
    }];
    let out_dir = exec_root.join(
        ArtifactId::Declared {
            owner: owner.clone(),
            action_idx: 0,
            short_path: "out".to_string(),
            is_dir: true,
        }
        .canonical_rel_path(),
    );
    fs::create_dir_all(&out_dir).unwrap();
    fs::write(out_dir.join(OsStr::from_bytes(b"\xff.txt")), b"data").unwrap();

    // Act: attempt to capture the directory containing a non-UTF-8 entry name.
    let result = capture_outputs(&exec_root, &owner, &outputs, &cache);

    // Assert: non-UTF-8 filenames fail loudly instead of lossily decoding.
    let err = result.unwrap_err().to_string();
    assert!(err.contains("non-UTF-8"), "unexpected error: {err}");
}

#[cfg(unix)]
#[test]
fn materialize_outputs_unchanged_symlink_is_not_recounted() {
    // Arrange: build a directory manifest containing a file and a matching leaf symlink.
    let tmp = tempdir().unwrap();
    let cache = LayeredCache::local_only(LocalCache::open(tmp.path()).unwrap());
    let file_digest = cache.put_bytes(b"target").unwrap();
    let link_target = "real.txt".to_string();
    let manifest = TreeManifest::from_entries(vec![
        TreeEntry {
            rel_path: "real.txt".to_string(),
            digest: file_digest,
            executable: false,
            symlink_target: None,
        },
        TreeEntry {
            rel_path: "link.txt".to_string(),
            digest: Digest {
                sha256: sha256_bytes(link_target.as_bytes()),
                size_bytes: link_target.len() as u64,
            },
            executable: false,
            symlink_target: Some(link_target),
        },
    ])
    .unwrap();
    let owner = test_owner("reuse-symlink");
    let outputs = BTreeMap::from([("out".to_string(), ArtifactValue::Directory { manifest })]);
    let repo_root = tmp.path().join("repo");
    let mut first_stats = Stats::default();
    let mut second_stats = Stats::default();

    // Act: materialize the directory output twice.
    materialize_outputs(&repo_root, &owner, &outputs, &cache, &mut first_stats).unwrap();
    materialize_outputs(&repo_root, &owner, &outputs, &cache, &mut second_stats).unwrap();

    // Assert: first run materializes both entries; second run skips the unchanged symlink.
    assert_eq!(first_stats.artifacts_materialized, 2);
    assert_eq!(second_stats.artifacts_materialized, 0);
}

#[cfg(unix)]
#[test]
fn run_subprocess_killed_by_signal_preserves_output_and_exit_code() {
    // Arrange: command emitting stdout and stderr before sending itself SIGTERM.
    let dir = tempdir().unwrap();
    let exec_root = dir.path().join("exec");
    let tmp_dir = dir.path().join("tmp");
    fs::create_dir_all(&exec_root).unwrap();
    let argv = vec![
        "/bin/sh".to_string(),
        "-c".to_string(),
        "echo before-sig; echo diag-err >&2; kill -TERM $$".to_string(),
    ];

    // Act: execute subprocess that terminates via SIGTERM.
    let out = run_subprocess(&exec_root, &tmp_dir, &argv, &BTreeMap::new(), &exec_root).unwrap();

    // Assert: exit code uses POSIX 128 + signal and captured streams remain intact.
    assert_eq!(out.exit_code, 128 + 15);
    assert!(out.stdout.contains("before-sig"), "stdout: {}", out.stdout);
    assert!(out.stderr.contains("diag-err"), "stderr: {}", out.stderr);
}

#[test]
fn extract_archive_zip64_entry_sentinel_returns_error() {
    // Arrange: zip whose EOCD fits in 32-bit fields while its CD entry carries ZIP64 sentinels.
    let dir = tempdir().unwrap();
    let zip_path = dir.path().join("zip64_entry.zip");
    let cache = LayeredCache::local_only(LocalCache::open(dir.path()).unwrap());
    let name = b"a.txt";
    let mut cd = Vec::new();
    cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
    cd.extend_from_slice(&20u16.to_le_bytes());
    cd.extend_from_slice(&20u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u32.to_le_bytes());
    cd.extend_from_slice(&u32::MAX.to_le_bytes());
    cd.extend_from_slice(&0u32.to_le_bytes());
    cd.extend_from_slice(&(name.len() as u16).to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u32.to_le_bytes());
    cd.extend_from_slice(&0u32.to_le_bytes());
    cd.extend_from_slice(name);
    let mut bytes = Vec::new();
    // Minimal 30-byte local file header (`PK\x03\x04`) so format detection recognizes ZIP.
    bytes.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
    bytes.resize(30, 0);
    let cd_offset = bytes.len() as u32;
    bytes.extend_from_slice(&cd);
    bytes.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    bytes.extend_from_slice(&0u16.to_le_bytes());
    bytes.extend_from_slice(&0u16.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&(cd.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&cd_offset.to_le_bytes());
    bytes.extend_from_slice(&0u16.to_le_bytes());
    fs::write(&zip_path, bytes).unwrap();

    // Act: attempt to extract the crafted zip archive.
    let err = extract_archive_to_manifest(&zip_path, "", None, &cache)
        .unwrap_err()
        .to_string();

    // Assert: per-entry ZIP64 sentinel is rejected explicitly.
    assert!(err.contains("ZIP64"), "unexpected error: {err}");
}

#[test]
fn action_cache_policy_for_kind_folds_run_flags() {
    // Arrange: a local_only Run action, a no-upload Run action, and a Write action.
    let local_only = ActionKind::Run {
        cmd: CmdArgsSpec::default(),
        env: BTreeMap::new(),
        cwd: None,
        local_only: true,
        allow_cache_upload: true,
    };
    let no_upload = ActionKind::Run {
        cmd: CmdArgsSpec::default(),
        env: BTreeMap::new(),
        cwd: None,
        local_only: false,
        allow_cache_upload: false,
    };
    let write = ActionKind::Write {
        output_idx: 0,
        content: WriteContent::Text("x".to_string()),
        executable: false,
        with_inputs: false,
    };

    // Act: derive ActionCachePolicy for each ActionKind.
    let local_policy = ActionCachePolicy::for_kind(&local_only);
    let no_upload_policy = ActionCachePolicy::for_kind(&no_upload);
    let write_policy = ActionCachePolicy::for_kind(&write);

    // Assert: local_only disables both caches; no_upload preserves lookup; pure Write skips both caches.
    assert!(!local_policy.uses_local && !local_policy.uses_remote);
    assert!(
        no_upload_policy.uses_local
            && no_upload_policy.uses_remote
            && !no_upload_policy.allow_remote_upload
    );
    assert!(!write_policy.uses_local && !write_policy.uses_remote);
}
