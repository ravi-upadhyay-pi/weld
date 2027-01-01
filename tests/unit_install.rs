use std::collections::BTreeMap;
use std::env;
use std::ffi::OsString;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use tempfile::TempDir;

use super::InstallKind;
use super::InstallRequest;
use super::InstallSource;
use super::PreparedInstall;
use super::commit_install;
use super::format_unix_launcher;
use super::format_windows_launcher;
use super::install_root_dir_from;
use super::is_dir_on_path_value;
use super::list_installs;
use super::load_manifest;
use super::resolve_bin_dir_from;
use super::save_manifest;
use super::uninstall_tool;
use super::validate_install_name;
use crate::cache::local::LocalCache;
use crate::model::ArtifactId;
use crate::model::ArtifactValue;
use crate::model::CanonicalLabel;
use crate::model::CmdArgPart;
use crate::model::CmdArgsSpec;
use crate::model::ConfigId;
use crate::model::ConfiguredLabel;
use crate::model::RepoId;
use crate::model::TSetNode;

fn store_blob(cache: &LocalCache, bytes: &[u8], executable: bool) -> (ArtifactId, ArtifactValue) {
    let digest = cache.put_bytes(bytes).unwrap();
    let id = ArtifactId::Declared {
        owner: ConfiguredLabel {
            target: CanonicalLabel::new(RepoId::root(), "", "tool").unwrap(),
            config: ConfigId("cfg".to_string()),
        },
        action_idx: 0,
        short_path: format!("bin-{}", &digest.sha256[..8]),
        is_dir: false,
    };
    (id, ArtifactValue::File { digest, executable })
}

fn no_tset(_id: &str) -> Option<Arc<TSetNode>> {
    None
}

fn local_request<'a>(
    install_root: &'a Path,
    bin_dir: &'a Path,
    name: &'a str,
    repo: &'a Path,
    force: bool,
) -> InstallRequest<'a> {
    InstallRequest {
        install_root,
        name,
        target: "//:tool",
        source: InstallSource::Local {
            repo_root: repo.to_path_buf(),
        },
        bin_dir,
        force,
    }
}

#[test]
fn validate_install_name_valid_and_invalid_names_checks_rules() {
    // Arrange: collect representative valid and invalid tool names.
    let valid = ["tool", "my-tool_2", "cli.bin"];
    let too_long = "a".repeat(129);
    let invalid = [
        "",
        too_long.as_str(),
        "a/b",
        "a\\b",
        "a\0b",
        "a\x1fb",
        "D:foo",
        "a<b",
        "a>b",
        "a\"b",
        "a|b",
        "a?b",
        "a*b",
        "foo..bar",
        "has space",
        ".hidden",
        "-flag",
    ];

    // Act: validate every candidate name.
    let valid_ok = valid.iter().all(|name| validate_install_name(name).is_ok());
    let invalid_err = invalid
        .iter()
        .all(|name| validate_install_name(name).is_err());

    // Assert: only safe names pass validation.
    assert!(valid_ok);
    assert!(invalid_err);
}

#[test]
fn resolve_bin_dir_cli_config_and_default_honors_precedence_and_tilde() {
    // Arrange: provide fake home and local app data env vars using platform-native absolute paths.
    #[cfg(windows)]
    let (home, local_app, cli_bin) = ("C:/tmp/fake-home", "C:/tmp/fake-local", "C:/tmp/cli-bin");
    #[cfg(not(windows))]
    let (home, local_app, cli_bin) = ("/tmp/fake-home", "/tmp/fake-local", "/tmp/cli-bin");
    let env_lookup = |key: &str| match key {
        "HOME" => Some(OsString::from(home)),
        "LOCALAPPDATA" => Some(OsString::from(local_app)),
        _ => None,
    };

    // Act: resolve bin_dir across CLI, tilde config, and default tiers.
    let from_cli =
        resolve_bin_dir_from(Some(Path::new(cli_bin)), Some("~/custom-bin"), &env_lookup).unwrap();
    let from_cfg = resolve_bin_dir_from(None, Some("~/custom-bin"), &env_lookup).unwrap();
    let from_default = resolve_bin_dir_from(None, None, &env_lookup).unwrap();

    // Assert: CLI overrides config (with ~/ expansion) which overrides platform default.
    assert_eq!(from_cli, PathBuf::from(cli_bin));
    assert_eq!(from_cfg, PathBuf::from(home).join("custom-bin"));
    #[cfg(not(windows))]
    assert_eq!(from_default, PathBuf::from(home).join(".local/bin"));
    #[cfg(windows)]
    assert_eq!(from_default, PathBuf::from(local_app).join("weld/bin"));
}

#[test]
fn is_dir_on_path_normalized_entries_matches_equivalent_path() {
    // Arrange: create a directory and build PATH containing an unnormalized equivalent.
    let tmp = TempDir::new().unwrap();
    let bin = tmp.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    let unnormalized = bin.join(".").join("..").join("bin");
    let path_value = env::join_paths([tmp.path().join("other"), unnormalized]).unwrap();

    // Act: test both the matching bin dir and an absent sibling dir.
    let present = is_dir_on_path_value(&bin, &path_value);
    let absent = is_dir_on_path_value(&tmp.path().join("missing"), &path_value);

    // Assert: normalized PATH lookup detects only the matching entry.
    assert!(present);
    assert!(!absent);
}

#[test]
fn format_unix_launcher_quotes_arguments_and_rejects_nul() {
    // Arrange: pass args containing single quotes, spaces, and one NUL byte case.
    let args = vec![
        "/opt/it's a dir/tool".to_string(),
        "--msg=hello world".to_string(),
    ];
    let bad = vec!["bad\0arg".to_string()];

    // Act: format both scripts.
    let script = format_unix_launcher(&args).unwrap();
    let err = format_unix_launcher(&bad);

    // Assert: single quotes are escaped safely and NUL bytes are rejected.
    assert_eq!(
        script,
        "#!/bin/sh\nexec '/opt/it'\\''s a dir/tool' '--msg=hello world' \"$@\"\n"
    );
    assert!(err.is_err());
}

#[test]
fn format_windows_launcher_escapes_percent_and_rejects_control_chars() {
    // Arrange: pass an arg with `%` and invalid control/quote cases.
    let ok = format_windows_launcher(&["C:\\bin\\tool.exe".to_string(), "100%".to_string()]);
    let bad_nl = format_windows_launcher(&["a\nb".to_string()]);
    let bad_cr = format_windows_launcher(&["a\rb".to_string()]);
    let bad_nul = format_windows_launcher(&["a\0b".to_string()]);
    let bad_quote = format_windows_launcher(&["a\"b".to_string()]);

    // Assert: valid launcher doubles `%` with CRLF endings while unsafe chars fail.
    assert_eq!(
        ok.unwrap(),
        "@echo off\r\n\"C:\\bin\\tool.exe\" \"100%%\" %*\r\n"
    );
    assert!(bad_nl.is_err());
    assert!(bad_cr.is_err());
    assert!(bad_nul.is_err());
    assert!(bad_quote.is_err());
}

#[test]
fn commit_install_unmanaged_and_conflict_require_force() {
    // Arrange: populate CAS and create an unmanaged file at bin_path.
    let tmp = TempDir::new().unwrap();
    let cache = LocalCache::open(&tmp.path().join("state")).unwrap();
    let install_root = tmp.path().join("installs");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let unmanaged = bin_dir.join("mytool");
    fs::write(&unmanaged, b"preexisting").unwrap();
    let (id, val) = store_blob(&cache, b"#!/bin/sh\necho v1\n", true);
    let ArtifactValue::File { digest, executable } = val else {
        panic!("expected file");
    };
    let prepared = PreparedInstall::File {
        rel_path: id.canonical_rel_path(),
        digest: digest.clone(),
        executable,
    };
    let repo_a = tmp.path().join("repo-a");
    let repo_b = tmp.path().join("repo-b");
    let req_a = local_request(&install_root, &bin_dir, "mytool", &repo_a, false);

    // Act: attempt install over unmanaged file, then force install, then conflict from repo-b.
    let err_unmanaged = commit_install(&req_a, prepared.clone(), &cache, &no_tset);
    let forced_req = local_request(&install_root, &bin_dir, "mytool", &repo_a, true);
    let (first, first_upgraded) =
        commit_install(&forced_req, prepared.clone(), &cache, &no_tset).unwrap();
    let conflict_req = local_request(&install_root, &bin_dir, "mytool", &repo_b, false);
    let err_conflict = commit_install(&conflict_req, prepared.clone(), &cache, &no_tset);
    let force_conflict = local_request(&install_root, &bin_dir, "mytool", &repo_b, true);
    let (second, second_upgraded) =
        commit_install(&force_conflict, prepared, &cache, &no_tset).unwrap();

    // Assert: unmanaged and conflicting sources fail safely without --force and succeed with it.
    assert!(err_unmanaged.is_err());
    assert!(!first_upgraded);
    assert_eq!(first.kind, InstallKind::File);
    assert!(err_conflict.is_err());
    assert!(second_upgraded);
    assert_eq!(second.source, force_conflict.source);
    #[cfg(unix)]
    {
        let cas_ino = fs::metadata(cache.blob_path(&digest.sha256).unwrap())
            .unwrap()
            .ino();
        let bin_ino = fs::metadata(&second.bin_path).unwrap().ino();
        assert_ne!(cas_ino, bin_ino);
    }
}

#[test]
fn commit_install_directory_destination_always_fails() {
    // Arrange: create a directory where bin_path would be written.
    let tmp = TempDir::new().unwrap();
    let cache = LocalCache::open(&tmp.path().join("state")).unwrap();
    let install_root = tmp.path().join("installs");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(bin_dir.join("dirtool")).unwrap();
    let (id, val) = store_blob(&cache, b"#!/bin/sh\necho hi\n", true);
    let ArtifactValue::File { digest, executable } = val else {
        panic!("expected file");
    };
    let req = local_request(&install_root, &bin_dir, "dirtool", tmp.path(), true);
    let prepared = PreparedInstall::File {
        rel_path: id.canonical_rel_path(),
        digest,
        executable,
    };

    // Act: attempt install even with --force.
    let result = commit_install(&req, prepared, &cache, &no_tset);

    // Assert: directory destinations are always rejected.
    assert!(result.is_err());
    assert!(bin_dir.join("dirtool").is_dir());
}

#[test]
fn commit_install_upgrade_and_mode_switch_prunes_old_bundle() {
    // Arrange: prepare two bundle versions and one single-file version from the same source.
    let tmp = TempDir::new().unwrap();
    let cache = LocalCache::open(&tmp.path().join("state")).unwrap();
    let install_root = tmp.path().join("installs");
    let bin_dir = tmp.path().join("bin");
    let repo = tmp.path().join("repo");
    let (id1, val1) = store_blob(&cache, b"#!/bin/sh\necho v1\n", true);
    let (id2, val2) = store_blob(&cache, b"#!/bin/sh\necho v2\n", true);
    let bundle_v1 = PreparedInstall::Bundle {
        cmd_spec: CmdArgsSpec {
            parts: vec![
                CmdArgPart::Artifact(id1.clone()),
                CmdArgPart::Literal("--v1".to_string()),
            ],
            ..CmdArgsSpec::default()
        },
        artifacts: BTreeMap::from([(id1.clone(), val1)]),
    };
    let bundle_v2 = PreparedInstall::Bundle {
        cmd_spec: CmdArgsSpec {
            parts: vec![
                CmdArgPart::Artifact(id2.clone()),
                CmdArgPart::Literal("--v2".to_string()),
            ],
            ..CmdArgsSpec::default()
        },
        artifacts: BTreeMap::from([(id2.clone(), val2.clone())]),
    };
    let ArtifactValue::File { digest, executable } = val2 else {
        panic!("expected file");
    };
    let file_v3 = PreparedInstall::File {
        rel_path: id2.canonical_rel_path(),
        digest,
        executable,
    };
    let req = local_request(&install_root, &bin_dir, "swappable", &repo, false);

    // Act: install v1 bundle, upgrade to v2 bundle without --force, then switch to Mode A file.
    let (t1, u1) = commit_install(&req, bundle_v1, &cache, &no_tset).unwrap();
    let (t2, u2) = commit_install(&req, bundle_v2, &cache, &no_tset).unwrap();
    let old_b1 = t1.bundle_dir.unwrap();
    let old_b2 = t2.bundle_dir.unwrap();
    let b1_exists_after_v2 = old_b1.exists();
    let b2_exists_after_v2 = old_b2.exists();
    let (t3, u3) = commit_install(&req, file_v3, &cache, &no_tset).unwrap();

    // Assert: same-source upgrades succeed without --force and prune previous bundle dirs.
    assert!(!u1);
    assert!(u2);
    assert!(!b1_exists_after_v2);
    assert!(b2_exists_after_v2);
    assert!(u3);
    assert_eq!(t3.kind, InstallKind::File);
    assert!(t3.bundle_dir.is_none());
    assert!(!old_b2.exists());
}

#[test]
fn uninstall_tool_removes_binary_bundle_and_manifest_entry() {
    // Arrange: install a bundle tool and verify it is listed.
    let tmp = TempDir::new().unwrap();
    let cache = LocalCache::open(&tmp.path().join("state")).unwrap();
    let install_root = tmp.path().join("installs");
    let bin_dir = tmp.path().join("bin");
    let (id, val) = store_blob(&cache, b"#!/bin/sh\necho hi\n", true);
    let prepared = PreparedInstall::Bundle {
        cmd_spec: CmdArgsSpec {
            parts: vec![
                CmdArgPart::Artifact(id.clone()),
                CmdArgPart::Literal("--ok".to_string()),
            ],
            ..CmdArgsSpec::default()
        },
        artifacts: BTreeMap::from([(id, val)]),
    };
    let req = local_request(&install_root, &bin_dir, "rmtool", tmp.path(), false);
    let (installed, _) = commit_install(&req, prepared, &cache, &no_tset).unwrap();
    let bundle_dir = installed.bundle_dir.clone().unwrap();

    // Act: uninstall the tool and try uninstalling a missing name.
    let removed = uninstall_tool(&install_root, "rmtool").unwrap();
    let remaining = list_installs(&install_root).unwrap();
    let missing_err = uninstall_tool(&install_root, "nonexistent");

    // Assert: binary, bundle directory, and manifest entry are removed cleanly.
    assert_eq!(removed.name, "rmtool");
    assert!(!installed.bin_path.exists());
    assert!(!bundle_dir.exists());
    assert!(remaining.is_empty());
    assert!(missing_err.is_err());
}

#[test]
fn load_manifest_unknown_field_or_bad_version_returns_error() {
    // Arrange: write two invalid manifests in separate temp directories.
    let tmp_unknown = TempDir::new().unwrap();
    fs::write(
        tmp_unknown.path().join("manifest.json"),
        r#"{"version": 1, "installs": {}, "extra": true}"#,
    )
    .unwrap();
    let tmp_version = TempDir::new().unwrap();
    fs::write(
        tmp_version.path().join("manifest.json"),
        r#"{"version": 99, "installs": {}}"#,
    )
    .unwrap();

    // Act: load both invalid manifests.
    let unknown_res = load_manifest(tmp_unknown.path());
    let version_res = load_manifest(tmp_version.path());

    // Assert: strict serde deserialization and version checking reject both.
    assert!(unknown_res.is_err());
    assert!(version_res.is_err());
}

#[test]
fn install_root_dir_relative_env_returns_absolute_path() {
    // Arrange: return a relative WELD_INSTALL_DIR from the fake environment.
    let env_lookup = |key: &str| match key {
        "WELD_INSTALL_DIR" => Some(OsString::from("relative/installs")),
        _ => None,
    };
    let expected = env::current_dir().unwrap().join("relative/installs");

    // Act: resolve the install root directory.
    let resolved = install_root_dir_from(&env_lookup).unwrap();

    // Assert: the relative override is resolved against the current working directory.
    assert!(resolved.is_absolute());
    assert_eq!(resolved, expected);
}

#[cfg(unix)]
#[test]
fn commit_install_reinstall_via_symlinked_install_root_preserves_bundle() {
    // Arrange: install a bundle through a real root directory and expose it via a symlink alias.
    let tmp = TempDir::new().unwrap();
    let cache = LocalCache::open(&tmp.path().join("state")).unwrap();
    let real_root = tmp.path().join("real-installs");
    let link_root = tmp.path().join("link-installs");
    fs::create_dir_all(&real_root).unwrap();
    symlink(&real_root, &link_root).unwrap();
    let bin_dir = tmp.path().join("bin");
    let repo = tmp.path().join("repo");
    let (id, val) = store_blob(&cache, b"#!/bin/sh\necho ok\n", true);
    let prepared = PreparedInstall::Bundle {
        cmd_spec: CmdArgsSpec {
            parts: vec![CmdArgPart::Artifact(id.clone())],
            ..CmdArgsSpec::default()
        },
        artifacts: BTreeMap::from([(id, val)]),
    };
    let req_real = local_request(&real_root, &bin_dir, "symtool", &repo, false);
    let req_link = local_request(&link_root, &bin_dir, "symtool", &repo, false);
    let (first, _) = commit_install(&req_real, prepared.clone(), &cache, &no_tset).unwrap();

    // Act: reinstall the same bundle digest through the symlinked install root.
    let (second, upgraded) = commit_install(&req_link, prepared, &cache, &no_tset).unwrap();

    // Assert: cleanup recognizes the canonical match and preserves the live bundle directory.
    let first_bundle = first.bundle_dir.unwrap();
    let second_bundle = second.bundle_dir.unwrap();
    assert!(upgraded);
    assert!(first_bundle.is_dir());
    assert!(second_bundle.is_dir());
    assert_eq!(
        fs::canonicalize(&first_bundle).unwrap(),
        fs::canonicalize(&second_bundle).unwrap()
    );
}

#[test]
fn commit_install_path_change_rejects_existing_unmanaged_file_without_force() {
    // Arrange: install a tool at a manifest-recorded path, then place an unmanaged file/symlink at the new path.
    let tmp = TempDir::new().unwrap();
    let cache = LocalCache::open(&tmp.path().join("state")).unwrap();
    let install_root = tmp.path().join("installs");
    let bin_dir = tmp.path().join("bin");
    let repo = tmp.path().join("repo");
    let (id, val) = store_blob(&cache, b"#!/bin/sh\necho ok\n", true);
    let ArtifactValue::File { digest, executable } = val else {
        panic!("expected file");
    };
    let prepared = PreparedInstall::File {
        rel_path: id.canonical_rel_path(),
        digest,
        executable,
    };
    let req = local_request(&install_root, &bin_dir, "switchable", &repo, false);
    let (first, _) = commit_install(&req, prepared.clone(), &cache, &no_tset).unwrap();
    let alt_bin = bin_dir.join("switchable.alt");
    fs::rename(&first.bin_path, &alt_bin).unwrap();
    let mut manifest = load_manifest(&install_root).unwrap();
    manifest.installs.get_mut("switchable").unwrap().bin_path = alt_bin.clone();
    save_manifest(&install_root, &manifest).unwrap();
    #[cfg(unix)]
    symlink(&alt_bin, &first.bin_path).unwrap();
    #[cfg(not(unix))]
    fs::write(&first.bin_path, b"unmanaged").unwrap();

    // Act: attempt to reinstall onto the occupied destination without --force.
    let err = commit_install(&req, prepared, &cache, &no_tset).unwrap_err();

    // Assert: unmanaged file/symlink at the new leaf path is rejected rather than overwritten.
    assert!(err.to_string().contains("unmanaged file already exists"));
    assert!(alt_bin.is_file());
}
