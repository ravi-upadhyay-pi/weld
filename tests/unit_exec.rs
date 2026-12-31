use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::os::unix::fs::symlink;
use std::process::Command;

use flate2::Compression;
use flate2::write::DeflateEncoder;
use flate2::write::GzEncoder;
use tempfile::tempdir;

use super::ActionContext;
use super::ActionExecutor;
use super::LocalExecutor;
use super::compute_action_digest;
use super::local::render_cmd_args;
use super::map_protocol::BatchReport;
use super::map_protocol::BatchReportEntry;
use super::map_protocol::DiscoverManifest;
use super::map_protocol::compute_map_item_digest;
use super::map_protocol::validate_batch_report;
use super::map_protocol::validate_manifest;
use super::staging::capture_outputs;
use super::staging::materialize_outputs;
use super::staging::stage_inputs;
use crate::cache::CasStore;
use crate::cache::LayeredCache;
use crate::cache::local::LocalCache;
use crate::config::Arch;
use crate::config::ConfigId;
use crate::config::Os;
use crate::config::PlatformSpec;
use crate::fs_util::is_executable;
use crate::fs_util::sha256_bytes;
use crate::model::ActionKind;
use crate::model::ActionSpec;
use crate::model::ArtifactId;
use crate::model::ArtifactValue;
use crate::model::CanonicalLabel;
use crate::model::CmdArgPart;
use crate::model::CmdArgsSpec;
use crate::model::ConfiguredLabel;
use crate::model::DeclaredOutput;
use crate::model::MapSpec;
use crate::model::RepoId;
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
        let mut builder = tar::Builder::new(&mut encoder);
        for (path, data, mode) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(*mode);
            header.set_cksum();
            builder.append_data(&mut header, path, *data).unwrap();
        }
        builder.finish().unwrap();
    }
    encoder.finish().unwrap()
}

fn make_zip(entries: &[(&str, &[u8], u16, u32)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();
    for (name, data, method, unix_mode) in entries {
        let local_offset = out.len() as u32;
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
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&payload);
        cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        cd.extend_from_slice(&0x031eu16.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&method.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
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

#[test]
fn extract_archive_tar_gz_without_extension_detects_magic_and_strips_prefix() {
    // Arrange: build a .tar.gz blob stored with no file extension in CAS.
    let dir = tempdir().unwrap();
    let cache = LayeredCache::local_only(LocalCache::open(dir.path()).unwrap());
    let archive_bytes = make_tar_gz(&[("root-v1/bin/hello", b"#!/bin/sh\n", 0o755)]);
    let digest = cache.put_bytes(&archive_bytes).unwrap();
    let archive_id = ArtifactId::Source {
        repo: RepoId::root(),
        path: "blob_no_ext".to_string(),
    };
    let mut inputs = BTreeMap::new();
    inputs.insert(
        archive_id.clone(),
        ArtifactValue::File {
            digest,
            executable: false,
        },
    );
    let action = ActionSpec {
        idx: 0,
        category: "extract".to_string(),
        identifier: "tgz".to_string(),
        outputs: vec![DeclaredOutput {
            short_path: "unpacked".to_string(),
            is_dir: true,
        }],
        kind: ActionKind::ExtractArchive {
            archive: archive_id,
            strip_prefix: "root-v1".to_string(),
            format: None,
            output_idx: 0,
        },
    };
    let owner = test_owner("tgz");
    let platform = test_platform();
    let ctx = ActionContext {
        owner: &owner,
        action: &action,
        inputs: &inputs,
        exec_root: &dir.path().join("exec"),
        cache: &cache,
        platform: &platform,
    };

    // Act: execute ExtractArchive without format hint or extension.
    let result = LocalExecutor.execute(&ctx).unwrap();

    // Assert: entry prefix is stripped and executable bit is preserved.
    let ArtifactValue::Directory { manifest } = result.outputs.get("unpacked").unwrap() else {
        panic!("expected directory output");
    };
    assert_eq!(manifest.entries.len(), 1);
    assert_eq!(manifest.entries[0].rel_path, "bin/hello");
    assert!(manifest.entries[0].executable);
}

#[test]
fn extract_archive_zip_stored_and_deflate_preserves_exec_mode() {
    // Arrange: craft a ZIP containing one stored file and one deflated executable.
    let dir = tempdir().unwrap();
    let cache = LayeredCache::local_only(LocalCache::open(dir.path()).unwrap());
    let zip_bytes = make_zip(&[
        ("top/readme.txt", b"hello zip", 0, 0o100644),
        ("top/bin/run", b"echo zip-exec-payload", 8, 0o100755),
    ]);
    let digest = cache.put_bytes(&zip_bytes).unwrap();
    let archive_id = ArtifactId::Source {
        repo: RepoId::root(),
        path: "bundle.dat".to_string(),
    };
    let mut inputs = BTreeMap::new();
    inputs.insert(
        archive_id.clone(),
        ArtifactValue::File {
            digest,
            executable: false,
        },
    );
    let action = ActionSpec {
        idx: 0,
        category: "extract".to_string(),
        identifier: "zip".to_string(),
        outputs: vec![DeclaredOutput {
            short_path: "out".to_string(),
            is_dir: true,
        }],
        kind: ActionKind::ExtractArchive {
            archive: archive_id,
            strip_prefix: "top".to_string(),
            format: None,
            output_idx: 0,
        },
    };
    let owner = test_owner("zip");
    let platform = test_platform();
    let ctx = ActionContext {
        owner: &owner,
        action: &action,
        inputs: &inputs,
        exec_root: &dir.path().join("exec"),
        cache: &cache,
        platform: &platform,
    };

    // Act: extract the ZIP archive in pure Rust.
    let result = LocalExecutor.execute(&ctx).unwrap();

    // Assert: both entries extract cleanly with expected contents and exec bits.
    let ArtifactValue::Directory { manifest } = result.outputs.get("out").unwrap() else {
        panic!("expected directory output");
    };
    let by_path: BTreeMap<&str, &TreeEntry> = manifest
        .entries
        .iter()
        .map(|entry| (entry.rel_path.as_str(), entry))
        .collect();
    assert_eq!(
        cache
            .get_bytes(&by_path["readme.txt"].digest)
            .unwrap()
            .unwrap(),
        b"hello zip"
    );
    assert!(!by_path["readme.txt"].executable);
    assert_eq!(
        cache
            .get_bytes(&by_path["bin/run"].digest)
            .unwrap()
            .unwrap(),
        b"echo zip-exec-payload"
    );
    assert!(by_path["bin/run"].executable);
}

#[test]
fn extract_archive_tar_xz_unpacks_via_xz_pipe() {
    // Arrange: build a tar.xz archive using the host xz command.
    let dir = tempdir().unwrap();
    let tar_path = dir.path().join("sample.tar");
    {
        let file = fs::File::create(&tar_path).unwrap();
        let mut builder = tar::Builder::new(file);
        let data = b"xz-payload";
        let mut header = tar::Header::new_gnu();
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
    let digest = cache.put_bytes(&xz_bytes).unwrap();
    let archive_id = ArtifactId::Source {
        repo: RepoId::root(),
        path: "archive".to_string(),
    };
    let mut inputs = BTreeMap::new();
    inputs.insert(
        archive_id.clone(),
        ArtifactValue::File {
            digest,
            executable: false,
        },
    );
    let action = ActionSpec {
        idx: 0,
        category: "extract".to_string(),
        identifier: "xz".to_string(),
        outputs: vec![DeclaredOutput {
            short_path: "out".to_string(),
            is_dir: true,
        }],
        kind: ActionKind::ExtractArchive {
            archive: archive_id,
            strip_prefix: "".to_string(),
            format: None,
            output_idx: 0,
        },
    };
    let owner = test_owner("xz");
    let platform = test_platform();
    let ctx = ActionContext {
        owner: &owner,
        action: &action,
        inputs: &inputs,
        exec_root: &dir.path().join("exec"),
        cache: &cache,
        platform: &platform,
    };

    // Act: extract the .tar.xz archive detected by magic bytes.
    let result = LocalExecutor.execute(&ctx).unwrap();

    // Assert: extracted manifest holds inner/file.txt with matching bytes.
    let ArtifactValue::Directory { manifest } = result.outputs.get("out").unwrap() else {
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
fn filtered_and_merged_dir_apply_include_exclude_and_override_order() {
    // Arrange: build two directory manifests sharing one overlapping file.
    let dir = tempdir().unwrap();
    let cache = LayeredCache::local_only(LocalCache::open(dir.path()).unwrap());
    let d_a = cache.put_bytes(b"a").unwrap();
    let d_b = cache.put_bytes(b"b").unwrap();
    let d_override = cache.put_bytes(b"override").unwrap();
    let id1 = ArtifactId::Source {
        repo: RepoId::root(),
        path: "d1".to_string(),
    };
    let id2 = ArtifactId::Source {
        repo: RepoId::root(),
        path: "d2".to_string(),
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
    let filtered_id = ArtifactId::Declared {
        owner: owner.clone(),
        action_idx: 0,
        short_path: "filtered".to_string(),
        is_dir: true,
    };

    // Act: run FilteredDir then MergedDir.
    let filter_res = LocalExecutor
        .execute(&ActionContext {
            owner: &owner,
            action: &filter_action,
            inputs: &inputs,
            exec_root: &dir.path().join("exec1"),
            cache: &cache,
            platform: &platform,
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
            cache: &cache,
            platform: &platform,
        })
        .unwrap();

    // Assert: FilteredDir strips subdir and filters globs; MergedDir applies later override and excludes `skip/`.
    let ArtifactValue::Directory { manifest } = merge_res.outputs.get("merged").unwrap() else {
        panic!("expected directory output");
    };
    assert_eq!(manifest.entries.len(), 1);
    assert_eq!(manifest.entries[0].rel_path, "keep.rs");
    assert_eq!(manifest.entries[0].digest, d_override);
}

#[test]
fn staging_symlinks_directory_input_and_rejects_redirected_output_ancestor() {
    // Arrange: store a file and directory manifest, stage them into exec_root, and prepare a redirected repo output dir.
    let dir = tempdir().unwrap();
    let cache = LayeredCache::local_only(LocalCache::open(&dir.path().join("state")).unwrap());
    let file_digest = cache.put_bytes(b"hello").unwrap();
    let owner = test_owner("stage");
    let src_file = ArtifactId::Source {
        repo: RepoId::root(),
        path: "src/a.txt".to_string(),
    };
    let src_dir = ArtifactId::Source {
        repo: RepoId::root(),
        path: "toolchain".to_string(),
    };
    let manifest = TreeManifest::from_entries(vec![TreeEntry {
        rel_path: "bin/cc".to_string(),
        digest: file_digest.clone(),
        executable: true,
        symlink_target: None,
    }])
    .unwrap();
    let mut inputs = BTreeMap::new();
    inputs.insert(
        src_file.clone(),
        ArtifactValue::File {
            digest: file_digest.clone(),
            executable: false,
        },
    );
    inputs.insert(src_dir.clone(), ArtifactValue::Directory { manifest });
    let exec_root = dir.path().join("exec");

    // Act: stage inputs, capture a written output, and materialize into a symlink-redirected ancestor.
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
    let captured = capture_outputs(&exec_root, &owner, 0, &[out_decl], &cache).unwrap();
    let repo_root = dir.path().join("repo");
    fs::create_dir_all(&repo_root).unwrap();
    let outside = dir.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    symlink(&outside, repo_root.join("weld-out")).unwrap();
    let mut stats = Stats::default();
    let redirected = materialize_outputs(&repo_root, &owner, 0, &captured, &cache, &mut stats);

    // Assert: directory input is symlinked to TreeCache, output captured, and redirected ancestor rejected.
    assert!(staged_dir_meta.file_type().is_symlink());
    assert!(is_executable(
        &fs::metadata(exec_root.join("toolchain/bin/cc")).unwrap()
    ));
    assert!(captured.contains_key("result.txt"));
    assert!(redirected.is_err());
}

#[test]
fn render_cmd_args_applies_relative_to_format_delimiter_and_prepend() {
    // Arrange: build a CmdArgsSpec combining relative_to, format, delimiter, and prepend.
    let spec = CmdArgsSpec {
        parts: vec![
            CmdArgPart::Artifact(ArtifactId::Source {
                repo: RepoId::root(),
                path: "src/a.rs".to_string(),
            }),
            CmdArgPart::Artifact(ArtifactId::Source {
                repo: RepoId::root(),
                path: "src/b.rs".to_string(),
            }),
        ],
        hidden: vec![],
        delimiter: Some(",".to_string()),
        format: Some("file={}".to_string()),
        prepend: Some("--inputs".to_string()),
        relative_to: Some("src".to_string()),
        absolute: false,
    };

    // Act: render arguments against a temporary exec root.
    let argv = render_cmd_args(&spec, std::path::Path::new("/exec")).unwrap();

    // Assert: transforms apply cleanly in order.
    assert_eq!(argv, vec!["--inputs", "file=a.rs,file=b.rs"]);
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
fn compute_action_digest_omits_owner_and_changes_on_arg_reorder() {
    // Arrange: build two identical actions with different owners/indices, and one with reordered args.
    let platform = test_platform();
    let a = ArtifactId::Source {
        repo: RepoId::root(),
        path: "a.txt".to_string(),
    };
    let b = ArtifactId::Source {
        repo: RepoId::root(),
        path: "b.txt".to_string(),
    };
    let mut inputs = BTreeMap::new();
    inputs.insert(
        a.clone(),
        ArtifactValue::File {
            digest: super::super::model::Digest {
                sha256: sha256_bytes(b"a"),
                size_bytes: 1,
            },
            executable: false,
        },
    );
    inputs.insert(
        b.clone(),
        ArtifactValue::File {
            digest: super::super::model::Digest {
                sha256: sha256_bytes(b"b"),
                size_bytes: 1,
            },
            executable: false,
        },
    );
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
    let spec2 = ActionSpec {
        idx: 7,
        category: "other".to_string(),
        identifier: "two".to_string(),
        ..spec1.clone()
    };
    let spec_reordered = ActionSpec {
        kind: ActionKind::Write {
            output_idx: 0,
            content: WriteContent::CmdArgs(CmdArgsSpec {
                parts: vec![
                    CmdArgPart::Artifact(b.clone()),
                    CmdArgPart::Artifact(a.clone()),
                ],
                ..CmdArgsSpec::default()
            }),
            executable: false,
            with_inputs: false,
        },
        ..spec1.clone()
    };

    // Act: compute digests for all three actions and a map item.
    let d1 = compute_action_digest(&spec1, &inputs, &platform).unwrap();
    let d2 = compute_action_digest(&spec2, &inputs, &platform).unwrap();
    let d3 = compute_action_digest(&spec_reordered, &inputs, &platform).unwrap();
    let map_spec = MapSpec {
        map_name: "tests".to_string(),
        discover_cmd: CmdArgsSpec::default(),
        run_cmd: CmdArgsSpec::default(),
        env: BTreeMap::new(),
        inputs: vec![a.clone()],
        fingerprint_covered_inputs: vec![a],
        batch: true,
        max_batch_size: 4,
        is_test: true,
    };
    let map_digest = compute_map_item_digest(
        &map_spec,
        &TestCaseSpec {
            id: "c1".to_string(),
            fingerprint: "fp".to_string(),
            inputs: vec![],
        },
        &inputs,
        &platform,
    )
    .unwrap();

    // Assert: identical actions share digest across owners/indices while arg order changes digest.
    assert_eq!(d1, d2);
    assert_ne!(d1, d3);
    assert_eq!(map_digest.len(), 64);
}
