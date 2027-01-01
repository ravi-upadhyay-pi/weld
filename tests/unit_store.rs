use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashSet;
#[cfg(target_os = "linux")]
use std::ffi::OsStr;
use std::fs;
use std::fs::OpenOptions;
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStrExt;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
use std::slice;
use std::sync::Arc;
use std::thread;

use rusqlite::Connection;
use rusqlite::params;
use tempfile::tempdir;

use super::GraphSession;
use super::GraphStore;
use super::collect_dropped_prune_seeds;
use super::collect_frontier_cas_refs_from_db;
use crate::cache::local::LocalCache;
use crate::model::ActionKind;
use crate::model::ActionResultValue;
use crate::model::ActionSpec;
use crate::model::AnalysisResult;
use crate::model::ArtifactId;
use crate::model::ArtifactValue;
use crate::model::Baseline;
use crate::model::CanonicalLabel;
use crate::model::CanonicalProviderId;
use crate::model::CmdArgsSpec;
use crate::model::ConfigId;
use crate::model::ConfiguredLabel;
use crate::model::DeclaredOutput;
use crate::model::Digest;
use crate::model::Edge;
use crate::model::FileObservation;
use crate::model::JsonData;
use crate::model::Key;
use crate::model::KeyKind;
use crate::model::NodeRecord;
use crate::model::NodeState;
use crate::model::ProviderMap;
use crate::model::ProviderValue;
use crate::model::RepoId;
use crate::model::RuleId;
use crate::model::SCHEMA_VERSION;
use crate::model::SEMANTICS_VERSION;
use crate::model::Stats;
use crate::model::TSet;
use crate::model::TSetNode;
use crate::model::TargetDecl;
use crate::model::TreeEntry;
use crate::model::TreeManifest;
use crate::model::Value;
use crate::model::Visibility;
use crate::model::compute_tset_node_id;
#[cfg(target_os = "linux")]
use crate::store::schema::remove_sidecar_files;
use crate::store::sqlite::extract_artifact_refs_from_blob;
use crate::store::sqlite::load_all_baselines;
use crate::store::sqlite::read_node_id;
use crate::store::sqlite::read_node_raw;
use crate::store::sqlite::read_reverse_dependents;

fn valid_node(key: Vec<u8>, kind: KeyKind, rev: u64, run_id: u64) -> NodeRecord {
    NodeRecord {
        key,
        kind,
        state: NodeState::Valid,
        value_rev: rev,
        value: Some(Arc::new(Value::RepoPackages {
            packages: vec![rev.to_string()],
        })),
        error: None,
        updated_run_id: run_id,
    }
}

#[test]
fn mark_downstream_suspect_deep_chain_marks_transitively_and_persists() {
    // Arrange: persist a 4-node linear chain n3 -> n2 -> n1 -> n0.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("weld-out/state/graph.db");
    let root = dir.path().to_string_lossy().to_string();
    let session = GraphSession::open(&db_path, &root).unwrap();
    let run_id = session.run_id();
    for idx in 0..4 {
        let rev = session.alloc_rev();
        let edges: Option<Arc<[Edge]>> = if idx == 0 {
            Some(Arc::from([]))
        } else {
            Some(Arc::from([Edge {
                dep_key: format!("n{}", idx - 1).into_bytes(),
                ordinal: 0,
                observed_rev: rev - 1,
            }]))
        };
        session
            .put_node(
                valid_node(
                    format!("n{idx}").into_bytes(),
                    KeyKind::TargetDecl,
                    rev,
                    run_id,
                ),
                edges,
            )
            .unwrap();
    }
    session.commit().unwrap();

    // Act: reopen, mark downstream of n0 suspect, commit, and reload.
    let reopened = GraphSession::open(&db_path, &root).unwrap();
    let marked = reopened.mark_downstream_suspect(&[b"n0".to_vec()]).unwrap();
    reopened.commit().unwrap();
    let verify = GraphSession::open(&db_path, &root).unwrap();

    // Assert: n1, n2, n3 are marked suspect while seed n0 remains valid.
    assert_eq!(marked, 3);
    assert_eq!(
        verify.get_node(b"n0").unwrap().unwrap().state,
        NodeState::Valid
    );
    assert_eq!(
        verify.get_node(b"n1").unwrap().unwrap().state,
        NodeState::Suspect
    );
    assert_eq!(
        verify.get_node(b"n2").unwrap().unwrap().state,
        NodeState::Suspect
    );
    assert_eq!(
        verify.get_node(b"n3").unwrap().unwrap().state,
        NodeState::Suspect
    );
}

#[test]
fn mark_downstream_suspect_overlay_edge_override_skips_stale_db_edge() {
    // Arrange: persist n1 -> n0, then overwrite n1's edges in session to point at n2 instead.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("graph.db");
    let root = dir.path().to_string_lossy().to_string();
    let first = GraphSession::open(&db_path, &root).unwrap();
    let run_id = first.run_id();
    first
        .put_node(
            valid_node(b"n0".to_vec(), KeyKind::SourceFile, 1, run_id),
            Some(Arc::from([])),
        )
        .unwrap();
    first
        .put_node(
            valid_node(b"n2".to_vec(), KeyKind::SourceFile, 2, run_id),
            Some(Arc::from([])),
        )
        .unwrap();
    first
        .put_node(
            valid_node(b"n1".to_vec(), KeyKind::TargetDecl, 3, run_id),
            Some(Arc::from([Edge {
                dep_key: b"n0".to_vec(),
                ordinal: 0,
                observed_rev: 1,
            }])),
        )
        .unwrap();
    first.commit().unwrap();

    // Act: replace n1's edge with n2 and mark downstream of n0 and n2 suspect.
    let second = GraphSession::open(&db_path, &root).unwrap();
    second
        .put_node(
            valid_node(b"n1".to_vec(), KeyKind::TargetDecl, 4, second.run_id()),
            Some(Arc::from([Edge {
                dep_key: b"n2".to_vec(),
                ordinal: 0,
                observed_rev: 2,
            }])),
        )
        .unwrap();
    let from_n0 = second.mark_downstream_suspect(&[b"n0".to_vec()]).unwrap();
    let from_n2 = second.mark_downstream_suspect(&[b"n2".to_vec()]).unwrap();

    // Assert: n0 no longer invalidates n1, while n2 does.
    assert_eq!(from_n0, 0);
    assert_eq!(from_n2, 1);
    assert_eq!(
        second.get_node(b"n1").unwrap().unwrap().state,
        NodeState::Suspect
    );
}

#[test]
fn open_incomplete_checkpoint_starts_cold() {
    // Arrange: create a database with schema tables but checkpoint_complete = '0'.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("graph.db");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;
         CREATE TABLE nodes (
             node_id INTEGER PRIMARY KEY, key_blob BLOB NOT NULL UNIQUE, kind INTEGER NOT NULL,
             state INTEGER NOT NULL, value_rev INTEGER NOT NULL, value_blob BLOB, error_text TEXT,
             updated_run_id INTEGER NOT NULL
         );
         CREATE TABLE edges (
             node_id INTEGER NOT NULL, ordinal INTEGER NOT NULL, dep_id INTEGER NOT NULL,
             observed_rev INTEGER NOT NULL, PRIMARY KEY (node_id, ordinal)
         ) WITHOUT ROWID;
         CREATE TABLE tree_manifests (tree_sha256 TEXT PRIMARY KEY, data BLOB NOT NULL) WITHOUT ROWID;
         CREATE TABLE tset_nodes (node_id TEXT PRIMARY KEY, data BLOB NOT NULL) WITHOUT ROWID;
         CREATE TABLE baselines (repo_id TEXT PRIMARY KEY, data BLOB NOT NULL) WITHOUT ROWID;",
    )
    .unwrap();
    for (k, v) in [
        ("schema_version", SCHEMA_VERSION.to_string()),
        ("semantics_version", SEMANTICS_VERSION.to_string()),
        ("next_rev", "2".to_string()),
        ("next_run_id", "2".to_string()),
        ("checkpoint_complete", "0".to_string()),
    ] {
        conn.execute("INSERT INTO meta (key, value) VALUES (?1, ?2)", [k, &v])
            .unwrap();
    }
    drop(conn);

    // Act: open the incomplete checkpoint.
    let session = GraphSession::open(&db_path, "/repo").unwrap();

    // Assert: session discards incomplete state and starts cold.
    assert!(session.is_cold_start());
    assert_eq!(session.run_id(), 1);
}

#[test]
fn open_mismatched_schema_version_resets_cold() {
    // Arrange: create a complete database carrying an unsupported schema version and legacy columns.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("graph.db");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
         CREATE TABLE nodes (
             node_key TEXT PRIMARY KEY, kind TEXT NOT NULL, state TEXT NOT NULL,
             value_rev INTEGER NOT NULL, value_json TEXT, error_text TEXT, updated_run_id INTEGER NOT NULL
         );
         CREATE TABLE edges (
             node_key TEXT PRIMARY KEY, ordinal INTEGER NOT NULL, dep_key TEXT NOT NULL,
             observed_rev INTEGER NOT NULL
         );
         CREATE TABLE repo_baselines (repo_id TEXT PRIMARY KEY, baseline_json TEXT NOT NULL);",
    )
    .unwrap();
    for (k, v) in [
        ("schema_version", "999"),
        ("semantics_version", "999"),
        ("next_rev", "9"),
        ("next_run_id", "5"),
        ("checkpoint_complete", "1"),
    ] {
        conn.execute("INSERT INTO meta (key, value) VALUES (?1, ?2)", [k, v])
            .unwrap();
    }
    drop(conn);

    // Act: open with GraphSession and commit.
    let session = GraphSession::open(&db_path, "/repo").unwrap();
    session.commit().unwrap();
    let verify = Connection::open(&db_path).unwrap();
    let version: String = verify
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |r| r.get(0),
        )
        .unwrap();

    // Assert: mismatched schema version triggers a clean cold rebuild at SCHEMA_VERSION.
    assert!(session.is_cold_start());
    assert_eq!(version, SCHEMA_VERSION.to_string());
}

#[test]
fn open_corrupt_not_a_database_recovers_cold() {
    // Arrange: write garbage bytes into graph.db.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("graph.db");
    fs::write(&db_path, b"this is definitely not a sqlite database").unwrap();

    // Act: open the corrupt database.
    let session = GraphSession::open(&db_path, "/repo").unwrap();
    session.commit().unwrap();

    // Assert: recovery initializes a clean cold database that commits cleanly.
    assert!(session.is_cold_start());
    let reopened = GraphSession::open(&db_path, "/repo").unwrap();
    assert!(!reopened.is_cold_start());
}

#[test]
fn open_truncated_database_recovers_cold() {
    // Arrange: create a valid DB, then truncate it mid-page.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("graph.db");
    let first = GraphSession::open(&db_path, "/repo").unwrap();
    let rev = first.alloc_rev();
    first
        .put_node(
            valid_node(b"k1".to_vec(), KeyKind::SourceFile, rev, first.run_id()),
            Some(Arc::from([])),
        )
        .unwrap();
    first.commit().unwrap();
    drop(first);
    let len = fs::metadata(&db_path).unwrap().len();
    let file = OpenOptions::new().write(true).open(&db_path).unwrap();
    file.set_len(len / 2).unwrap();
    drop(file);

    // Act: reopen the truncated database.
    let recovered = GraphSession::open(&db_path, "/repo").unwrap();

    // Assert: truncated database recovers cleanly as a cold start.
    assert!(recovered.is_cold_start());
    assert!(recovered.get_node(b"k1").unwrap().is_none());
}

#[test]
fn open_mismatched_columns_discards_incompatible_graph() {
    // Arrange: create a DB with the right table names but wrong column layout.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("graph.db");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
         CREATE TABLE nodes (wrong_col TEXT PRIMARY KEY);
         CREATE TABLE edges (node_key TEXT, ordinal INTEGER, dep_key TEXT, observed_rev INTEGER);
         CREATE TABLE repo_baselines (repo_id TEXT PRIMARY KEY, baseline_json TEXT NOT NULL);",
    )
    .unwrap();
    drop(conn);

    // Act: open the incompatible database.
    let session = GraphSession::open(&db_path, "/repo").unwrap();

    // Assert: schema check rejects mismatched columns and starts cold.
    assert!(session.is_cold_start());
}

#[test]
fn session_concurrent_mutations_and_commits_preserve_valid_state_and_monotonic_rev() {
    // Arrange: seed a root -> downstream chain and share a session across concurrent threads.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("graph.db");
    let session = Arc::new(GraphSession::open(&db_path, "/repo").unwrap());
    let run_id = session.run_id();
    let seed_rev = session.alloc_rev();
    session
        .put_node(
            valid_node(b"seed".to_vec(), KeyKind::SourceFile, seed_rev, run_id),
            Some(Arc::from([])),
        )
        .unwrap();
    let dep_rev = session.alloc_rev();
    session
        .put_node(
            valid_node(b"dep".to_vec(), KeyKind::TargetDecl, dep_rev, run_id),
            Some(Arc::from([Edge {
                dep_key: b"seed".to_vec(),
                ordinal: 0,
                observed_rev: seed_rev,
            }])),
        )
        .unwrap();
    session.commit().unwrap();
    let mut handles = Vec::new();
    for idx in 0..8 {
        let shared = Arc::clone(&session);
        handles.push(thread::spawn(move || {
            for iter in 0..10 {
                let rev = shared.alloc_rev();
                let key = Key::SourceFile {
                    repo: RepoId::root(),
                    path: format!("src/file_{idx}_{iter}.rs"),
                };
                shared
                    .put_node(
                        valid_node(key.encode(), KeyKind::SourceFile, rev, shared.run_id()),
                        Some(Arc::from([])),
                    )
                    .unwrap();
                if iter % 3 == 0 {
                    let _ = shared.mark_downstream_suspect(&[b"seed".to_vec()]);
                }
                if iter % 5 == 0 {
                    let _ = shared.commit();
                }
            }
        }));
    }

    // Act: wait for stress threads, overwrite `dep` back to Valid, commit, and reopen.
    for handle in handles {
        handle.join().unwrap();
    }
    session
        .mark_downstream_suspect(&[b"seed".to_vec()])
        .unwrap();
    let final_rev = session.alloc_rev();
    session
        .put_node(
            valid_node(
                b"dep".to_vec(),
                KeyKind::TargetDecl,
                final_rev,
                session.run_id(),
            ),
            Some(Arc::from([Edge {
                dep_key: b"seed".to_vec(),
                ordinal: 0,
                observed_rev: seed_rev,
            }])),
        )
        .unwrap();
    session.commit().unwrap();
    let reopened = GraphSession::open(&db_path, "/repo").unwrap();

    // Assert: all 80 writes survived, `dep` stayed Valid, and next_rev strictly exceeds final_rev.
    assert_eq!(
        reopened
            .list_keys_by_kind(KeyKind::SourceFile)
            .unwrap()
            .len(),
        81
    );
    assert_eq!(
        reopened.get_node(b"dep").unwrap().unwrap().state,
        NodeState::Valid
    );
    assert!(reopened.alloc_rev() > final_rev);
}

#[test]
fn session_concurrent_writes_and_baselines_commit_atomically() {
    // Arrange: open a fresh session shared across threads and prepare per-repo baselines.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("graph.db");
    let session = Arc::new(GraphSession::open(&db_path, "/repo").unwrap());
    let mut handles = Vec::new();
    for idx in 0..8 {
        let shared = Arc::clone(&session);
        handles.push(thread::spawn(move || {
            let key = Key::SourceFile {
                repo: RepoId::root(),
                path: format!("src/file_{idx}.rs"),
            };
            shared
                .update_observation_if_changed(
                    &key,
                    Value::SourceFile(FileObservation::File {
                        sha256: format!("{idx:064x}"),
                        executable: false,
                    }),
                )
                .unwrap();
        }));
    }

    // Act: wait for threads, persist two repo baselines, commit, and reopen.
    for handle in handles {
        handle.join().unwrap();
    }
    session.set_baseline(
        RepoId::root(),
        Baseline {
            repo_root: "/repo".into(),
            vcs_kind: "git".to_string(),
            vcs_state: b"abc".to_vec(),
            ..Baseline::default()
        },
    );
    session.set_baseline(
        RepoId("ext".to_string()),
        Baseline {
            repo_root: "/ext".into(),
            vcs_kind: "git".to_string(),
            vcs_state: b"def".to_vec(),
            ..Baseline::default()
        },
    );
    let mut stats = Stats::default();
    let committed = session.commit().unwrap();
    session.apply_stats(&mut stats);
    let reopened = GraphSession::open(&db_path, "/repo").unwrap();

    // Assert: all concurrent nodes and both per-repo baselines survive reopen.
    assert!(committed);
    assert!(stats.checkpoint_written);
    assert_eq!(
        reopened
            .list_keys_by_kind(KeyKind::SourceFile)
            .unwrap()
            .len(),
        8
    );
    assert_eq!(
        reopened
            .get_baseline(&RepoId::root())
            .unwrap()
            .vcs_state
            .as_slice(),
        b"abc"
    );
    assert_eq!(
        reopened
            .get_baseline(&RepoId("ext".to_string()))
            .unwrap()
            .vcs_state
            .as_slice(),
        b"def"
    );
}

#[test]
fn tree_manifests_across_action_exec_and_projection_are_deduplicated() {
    // Arrange: store one ActionExec and one ArtifactProjection referencing the same large directory manifest.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("graph.db");
    let entries: Vec<TreeEntry> = (0..32)
        .map(|idx| TreeEntry {
            rel_path: format!("sub/file_{idx:02}.bin"),
            digest: Digest {
                sha256: format!("{idx:064x}"),
                size_bytes: 128,
            },
            executable: false,
            symlink_target: None,
        })
        .collect();
    let manifest = TreeManifest::from_entries(entries).unwrap();
    let dir_val = ArtifactValue::Directory {
        manifest: manifest.clone(),
    };
    let session = GraphSession::open(&db_path, "/repo").unwrap();
    let action_rev = session.alloc_rev();
    session
        .put_node(
            NodeRecord {
                key: b"act".to_vec(),
                kind: KeyKind::ActionExec,
                state: NodeState::Valid,
                value_rev: action_rev,
                value: Some(Arc::new(Value::ActionExec(ActionResultValue {
                    action_digest: "deadbeef".to_string(),
                    outputs: [("out".to_string(), dir_val.clone())].into_iter().collect(),
                    duration_ms: 5,
                }))),
                error: None,
                updated_run_id: session.run_id(),
            },
            Some(Arc::from([])),
        )
        .unwrap();
    let proj_rev = session.alloc_rev();
    session
        .put_node(
            NodeRecord {
                key: b"proj".to_vec(),
                kind: KeyKind::ArtifactProjection,
                state: NodeState::Valid,
                value_rev: proj_rev,
                value: Some(Arc::new(Value::ArtifactProjection(dir_val.clone()))),
                error: None,
                updated_run_id: session.run_id(),
            },
            Some(Arc::from([])),
        )
        .unwrap();
    session.commit().unwrap();

    // Act: inspect raw SQLite row count, value_blob sizes, and reopen both nodes.
    let conn = Connection::open(&db_path).unwrap();
    let tree_count: i64 = conn
        .query_row("SELECT count(*) FROM tree_manifests", [], |r| r.get(0))
        .unwrap();
    let proj_blob_len = read_node_raw(&conn, b"proj")
        .unwrap()
        .unwrap()
        .value_blob
        .unwrap()
        .len();
    drop(conn);
    let reopened = GraphSession::open(&db_path, "/repo").unwrap();
    let loaded_proj = reopened.get_node(b"proj").unwrap().unwrap();

    // Assert: tree_manifests stores one normalized row, proj blob stays tiny, and hydration restores all entries.
    assert_eq!(tree_count, 1);
    assert!(proj_blob_len < 128, "unexpected blob len {proj_blob_len}");
    assert_eq!(
        loaded_proj.value.as_deref(),
        Some(&Value::ArtifactProjection(dir_val))
    );
}

#[test]
fn promote_node_valid_preserves_value_blob_and_edges_without_rewriting() {
    // Arrange: persist a node with an edge, reopen, mark suspect, then promote valid via state-only path.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("graph.db");
    let first = GraphSession::open(&db_path, "/repo").unwrap();
    first
        .put_node(
            valid_node(b"dep".to_vec(), KeyKind::SourceFile, 1, first.run_id()),
            Some(Arc::from([])),
        )
        .unwrap();
    first
        .put_node(
            valid_node(
                b"owner".to_vec(),
                KeyKind::TargetAnalysis,
                2,
                first.run_id(),
            ),
            Some(Arc::from([Edge {
                dep_key: b"dep".to_vec(),
                ordinal: 0,
                observed_rev: 1,
            }])),
        )
        .unwrap();
    first.commit().unwrap();
    let conn_before = Connection::open(&db_path).unwrap();
    let blob_before = read_node_raw(&conn_before, b"owner")
        .unwrap()
        .unwrap()
        .value_blob
        .unwrap();
    drop(conn_before);

    // Act: mark owner suspect, promote it back to valid, commit, and inspect persisted state.
    let second = GraphSession::open(&db_path, "/repo").unwrap();
    second.mark_downstream_suspect(&[b"dep".to_vec()]).unwrap();
    assert_eq!(
        second.get_node_state(b"owner").unwrap(),
        Some(NodeState::Suspect)
    );
    second
        .promote_node_valid(b"owner", second.run_id())
        .unwrap();
    second.commit().unwrap();
    let conn_after = Connection::open(&db_path).unwrap();
    let row_after = read_node_raw(&conn_after, b"owner").unwrap().unwrap();
    drop(conn_after);
    let reopened = GraphSession::open(&db_path, "/repo").unwrap();

    // Assert: state is Valid with updated run_id while value_blob and edges remain intact.
    assert_eq!(row_after.state, NodeState::Valid);
    assert_eq!(row_after.updated_run_id, second.run_id());
    assert_eq!(row_after.value_blob.unwrap(), blob_before);
    assert_eq!(reopened.get_forward_edges(b"owner").unwrap().len(), 1);
}

#[test]
fn tset_nodes_deduplicate_across_deep_chain_in_store() {
    // Arrange: register a 12-node linear TSet chain in GraphSession and commit.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("graph.db");
    let session = GraphSession::open(&db_path, "/repo").unwrap();
    let mut prev_id: Option<String> = None;
    for idx in 0..12 {
        let node = TSetNode {
            value: None,
            deps: prev_id.into_iter().collect(),
            args_projections: Default::default(),
            json_projections: [("step".to_string(), JsonData::Int(idx))]
                .into_iter()
                .collect(),
            json_projection_inputs: Default::default(),
        };
        let id = compute_tset_node_id(&node);
        session.put_tset_node(id.clone(), node).unwrap();
        prev_id = Some(id);
    }
    let root_id = prev_id.unwrap();
    session.commit().unwrap();

    // Act: reopen and count persisted tset_nodes rows while resolving root node.
    let conn = Connection::open(&db_path).unwrap();
    let count: i64 = conn
        .query_row("SELECT count(*) FROM tset_nodes", [], |r| r.get(0))
        .unwrap();
    drop(conn);
    let reopened = GraphSession::open(&db_path, "/repo").unwrap();
    let loaded = reopened.get_tset_node(&root_id).unwrap().unwrap();

    // Assert: each node is stored exactly once and resolves cleanly across reopen.
    assert_eq!(count, 12);
    assert_eq!(loaded.json_projections["step"], JsonData::Int(11));
}

#[test]
fn session_begin_run_reloads_after_external_db_commit_with_monotonic_rev() {
    // Arrange: warm daemon session and a separate writer session modifying graph.db externally.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("graph.db");
    let daemon_store = GraphSession::open(&db_path, "/repo").unwrap();
    let (r1, reloaded1) = daemon_store.begin_run().unwrap();
    let key = b"obs:shared".to_vec();
    let rev1 = daemon_store.alloc_rev();
    daemon_store
        .put_node(
            valid_node(key.clone(), KeyKind::RepoPackages, rev1, r1),
            Some(Arc::from([])),
        )
        .unwrap();
    daemon_store.commit().unwrap();
    let external = GraphSession::open(&db_path, "/repo").unwrap();
    let (r_ext, _) = external.begin_run().unwrap();
    let rev_ext = external.alloc_rev();
    external
        .put_node(
            valid_node(key.clone(), KeyKind::RepoPackages, rev_ext, r_ext),
            Some(Arc::from([])),
        )
        .unwrap();
    external.commit().unwrap();

    // Act: begin the next run on the warm daemon session.
    let (r2, reloaded2) = daemon_store.begin_run().unwrap();
    let rev2 = daemon_store.alloc_rev();
    let loaded = daemon_store.get_node(&key).unwrap().unwrap();

    // Assert: external commit triggers reload with strictly monotonic run_id and value_rev.
    assert!(!reloaded1);
    assert!(reloaded2);
    assert!(r2 > r_ext, "r2={r2} r_ext={r_ext}");
    assert!(rev2 > rev_ext, "rev2={rev2} rev_ext={rev_ext}");
    assert_eq!(loaded.value_rev, rev_ext);
    assert_eq!(
        loaded.value.as_deref(),
        Some(&Value::RepoPackages {
            packages: vec![rev_ext.to_string()]
        })
    );
}

#[test]
fn commit_external_db_modification_rejects_stale_overlay_and_reloads() {
    // Arrange: warm session with uncommitted overlay alongside an external session committing first.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("graph.db");
    let stale_session = GraphSession::open(&db_path, "/repo").unwrap();
    let (r1, _) = stale_session.begin_run().unwrap();
    let key = b"obs:shared".to_vec();
    let rev1 = stale_session.alloc_rev();
    stale_session
        .put_node(
            valid_node(key.clone(), KeyKind::RepoPackages, rev1, r1),
            Some(Arc::from([])),
        )
        .unwrap();
    stale_session.commit().unwrap();
    let (_, _) = stale_session.begin_run().unwrap();
    let stale_rev = stale_session.alloc_rev();
    stale_session
        .put_node(
            valid_node(key.clone(), KeyKind::RepoPackages, stale_rev, r1 + 1),
            Some(Arc::from([])),
        )
        .unwrap();
    let external = GraphSession::open(&db_path, "/repo").unwrap();
    let (r_ext, _) = external.begin_run().unwrap();
    let ext_rev = external.alloc_rev();
    external
        .put_node(
            valid_node(key.clone(), KeyKind::RepoPackages, ext_rev, r_ext),
            Some(Arc::from([])),
        )
        .unwrap();
    external.commit().unwrap();

    // Act: attempt to commit the stale overlay after the external writer committed.
    let commit_err = stale_session.commit();
    let reloaded = stale_session.get_node(&key).unwrap().unwrap();

    // Assert: commit refuses to overwrite newer DB state and reloads the external record.
    assert!(commit_err.is_err());
    assert_eq!(reloaded.value_rev, ext_rev);
}

#[test]
fn update_observation_if_changed_keeps_dirty_edges_empty_for_sqlite_cte() {
    // Arrange: persisted source -> target edge chain in SQLite reopened fresh.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("graph.db");
    let src_key = Key::SourceFile {
        repo: RepoId::root(),
        path: "a.txt".to_string(),
    };
    let src_encoded = src_key.encode();
    let dst_encoded = b"target:a".to_vec();
    {
        let store = GraphSession::open(&db_path, "/repo").unwrap();
        let (run_id, _) = store.begin_run().unwrap();
        let src_rev = store.alloc_rev();
        store
            .put_node(
                NodeRecord {
                    key: src_encoded.clone(),
                    kind: KeyKind::SourceFile,
                    state: NodeState::Valid,
                    value_rev: src_rev,
                    value: Some(Arc::new(Value::SourceFile(FileObservation::File {
                        sha256: "h1".to_string(),
                        executable: false,
                    }))),
                    error: None,
                    updated_run_id: run_id,
                },
                None,
            )
            .unwrap();
        store
            .put_node(
                valid_node(
                    dst_encoded.clone(),
                    KeyKind::TargetAnalysis,
                    store.alloc_rev(),
                    run_id,
                ),
                Some(Arc::from([Edge {
                    ordinal: 0,
                    dep_key: src_encoded.clone(),
                    observed_rev: src_rev,
                }])),
            )
            .unwrap();
        store.commit().unwrap();
    }

    // Act: reopen, update leaf observation, and mark downstream suspect.
    let store = GraphSession::open(&db_path, "/repo").unwrap();
    let _ = store.begin_run().unwrap();
    let updated = store
        .update_observation_if_changed(
            &src_key,
            Value::SourceFile(FileObservation::File {
                sha256: "h2".to_string(),
                executable: false,
            }),
        )
        .unwrap();
    let marked = store
        .mark_downstream_suspect(slice::from_ref(&src_encoded))
        .unwrap();

    // Assert: leaf update leaves dirty_edge_keys empty so the SQLite CTE marks downstream directly.
    assert!(updated.is_some());
    assert!(store.dirty_edge_keys.is_empty());
    assert_eq!(marked, 1);
    assert_eq!(
        store.get_node_state(&dst_encoded).unwrap(),
        Some(NodeState::Suspect)
    );
}

#[test]
fn session_open_cold_db_detects_external_commit_on_next_begin_run() {
    // Arrange: a fresh cold graph DB opened by session A (no pre-existing checkpoint_complete row).
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("graph.db");
    let session_a = GraphSession::open(&db_path, "/repo").unwrap();
    let _ = session_a.begin_run().unwrap();
    let ext_key = b"external:node".to_vec();

    // Act: external session B commits a node to disk, then session A starts its next run.
    let session_b = GraphSession::open(&db_path, "/repo").unwrap();
    let (run_b, _) = session_b.begin_run().unwrap();
    session_b
        .put_node(
            valid_node(
                ext_key.clone(),
                KeyKind::ConfigValue,
                session_b.alloc_rev(),
                run_b,
            ),
            None,
        )
        .unwrap();
    session_b.commit().unwrap();
    let (_, reloaded) = session_a.begin_run().unwrap();

    // Assert: session A captured an initial fingerprint on cold open and reloaded the external commit.
    assert!(reloaded);
    assert_eq!(
        session_a.get_node_state(&ext_key).unwrap(),
        Some(NodeState::Valid)
    );
}

fn target_decl_for(name: &str) -> TargetDecl {
    TargetDecl {
        label: CanonicalLabel::new(RepoId::root(), "", name).unwrap(),
        rule: RuleId {
            repo: RepoId::root(),
            bzl_path: "defs.bzl".to_string(),
            name: "my_rule".to_string(),
        },
        is_test: false,
        is_toolchain: false,
        visibility: Visibility::Public,
        target_compatible_with: None,
        exec_compatible_with: None,
        attrs: BTreeMap::new(),
    }
}

fn empty_analysis(providers: ProviderMap) -> AnalysisResult {
    AnalysisResult {
        providers,
        actions: Vec::new(),
        maps: Vec::new(),
        dynamics: Vec::new(),
        incompatible: false,
        has_transitive_validations: false,
    }
}

#[test]
fn graph_prune_dropped_target_deletes_downstream_without_false_suspect_promotion() {
    // Arrange: commit package with targets :dropped and :kept, plus downstream consumer depending on :dropped.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("graph.db");
    let store = GraphSession::open(&db_path, "/repo").unwrap();
    let (run_1, _) = store.begin_run().unwrap();
    let pkg_key = Key::BuildPackage {
        repo: RepoId::root(),
        pkg: String::new(),
    };
    let dropped_decl = target_decl_for("dropped");
    let kept_decl = target_decl_for("kept");
    let dropped_key = Key::TargetDecl {
        label: dropped_decl.label.clone(),
    };
    let kept_key = Key::TargetDecl {
        label: kept_decl.label.clone(),
    };
    let consumer_key = Key::TargetAnalysis {
        label: ConfiguredLabel {
            target: CanonicalLabel::new(RepoId::root(), "", "consumer").unwrap(),
            config: ConfigId("cfg".to_string()),
        },
    };
    let old_pkg_val = Value::BuildPackage {
        repo: RepoId::root(),
        pkg: String::new(),
        targets: BTreeMap::from([
            ("dropped".to_string(), dropped_decl.clone()),
            ("kept".to_string(), kept_decl.clone()),
        ]),
        loaded_bzl: Vec::new(),
    };
    let dropped_rev = store.alloc_rev();
    let kept_rev = store.alloc_rev();
    let consumer_rev = store.alloc_rev();
    store
        .put_node(
            NodeRecord {
                key: dropped_key.encode(),
                kind: KeyKind::TargetDecl,
                state: NodeState::Valid,
                value_rev: dropped_rev,
                value: Some(Arc::new(Value::TargetDecl(dropped_decl))),
                error: None,
                updated_run_id: run_1,
            },
            Some(Vec::new().into()),
        )
        .unwrap();
    store
        .put_node(
            NodeRecord {
                key: kept_key.encode(),
                kind: KeyKind::TargetDecl,
                state: NodeState::Valid,
                value_rev: kept_rev,
                value: Some(Arc::new(Value::TargetDecl(kept_decl.clone()))),
                error: None,
                updated_run_id: run_1,
            },
            Some(Vec::new().into()),
        )
        .unwrap();
    store
        .put_node(
            NodeRecord {
                key: consumer_key.encode(),
                kind: KeyKind::TargetAnalysis,
                state: NodeState::Suspect,
                value_rev: consumer_rev,
                value: Some(Arc::new(Value::TargetAnalysis(empty_analysis(
                    ProviderMap::new(),
                )))),
                error: None,
                updated_run_id: run_1,
            },
            Some(
                vec![Edge {
                    dep_key: dropped_key.encode(),
                    ordinal: 0,
                    observed_rev: dropped_rev,
                }]
                .into(),
            ),
        )
        .unwrap();
    store
        .put_node(
            NodeRecord {
                key: pkg_key.encode(),
                kind: KeyKind::BuildPackage,
                state: NodeState::Valid,
                value_rev: store.alloc_rev(),
                value: Some(Arc::new(old_pkg_val.clone())),
                error: None,
                updated_run_id: run_1,
            },
            Some(Vec::new().into()),
        )
        .unwrap();
    store.commit().unwrap();

    // Act: overwrite package dropping :dropped, seed pruned keys, and commit.
    let (run_2, _) = store.begin_run().unwrap();
    let new_pkg_val = Value::BuildPackage {
        repo: RepoId::root(),
        pkg: String::new(),
        targets: BTreeMap::from([("kept".to_string(), kept_decl)]),
        loaded_bzl: Vec::new(),
    };
    let seeds = collect_dropped_prune_seeds(&pkg_key, &old_pkg_val, &new_pkg_val);
    store
        .put_node(
            NodeRecord {
                key: pkg_key.encode(),
                kind: KeyKind::BuildPackage,
                state: NodeState::Valid,
                value_rev: store.alloc_rev(),
                value: Some(Arc::new(new_pkg_val)),
                error: None,
                updated_run_id: run_2,
            },
            Some(Vec::new().into()),
        )
        .unwrap();
    store.mark_prune_seeds(&seeds);
    store.commit().unwrap();

    // Assert: :dropped and its downstream consumer are deleted while :kept survives.
    let reopened = GraphSession::open(&db_path, "/repo").unwrap();
    assert_eq!(
        store
            .get_node(&dropped_key.encode())
            .unwrap()
            .map(|r| r.key),
        None
    );
    assert_eq!(
        store
            .get_node(&consumer_key.encode())
            .unwrap()
            .map(|r| r.key),
        None
    );
    assert_eq!(
        reopened.get_node_state(&dropped_key.encode()).unwrap(),
        None
    );
    assert_eq!(
        reopened.get_node_state(&consumer_key.encode()).unwrap(),
        None
    );
    assert_eq!(
        reopened.get_node_state(&kept_key.encode()).unwrap(),
        Some(NodeState::Valid)
    );
    let conn = Connection::open(&db_path).unwrap();
    let edge_count: i64 = conn
        .query_row("SELECT count(*) FROM edges", [], |r| r.get(0))
        .unwrap();
    assert_eq!(edge_count, 0);
}

#[test]
fn graph_prune_reclaims_orphaned_tree_manifests_and_tset_nodes() {
    // Arrange: graph holding one live tree+tset pair and one dead tree+tset pair.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("graph.db");
    let store = GraphSession::open(&db_path, "/repo").unwrap();
    let (run_1, _) = store.begin_run().unwrap();
    let live_tree = TreeManifest::from_entries(vec![TreeEntry {
        rel_path: "live.txt".to_string(),
        digest: Digest {
            sha256: "a".repeat(64),
            size_bytes: 4,
        },
        executable: false,
        symlink_target: None,
    }])
    .unwrap();
    let dead_tree = TreeManifest::from_entries(vec![TreeEntry {
        rel_path: "dead.txt".to_string(),
        digest: Digest {
            sha256: "b".repeat(64),
            size_bytes: 4,
        },
        executable: false,
        symlink_target: None,
    }])
    .unwrap();
    let live_leaf = TSetNode {
        value: Some(Box::new(ProviderValue::Str("live-leaf".to_string()))),
        deps: Vec::new(),
        args_projections: BTreeMap::new(),
        json_projections: BTreeMap::new(),
        json_projection_inputs: BTreeMap::new(),
    };
    let live_leaf_id = compute_tset_node_id(&live_leaf);
    let live_root = TSetNode {
        value: Some(Box::new(ProviderValue::Str("live-root".to_string()))),
        deps: vec![live_leaf_id.clone()],
        args_projections: BTreeMap::new(),
        json_projections: BTreeMap::new(),
        json_projection_inputs: BTreeMap::new(),
    };
    let live_root_id = compute_tset_node_id(&live_root);
    let dead_leaf = TSetNode {
        value: Some(Box::new(ProviderValue::Str("dead-leaf".to_string()))),
        deps: Vec::new(),
        args_projections: BTreeMap::new(),
        json_projections: BTreeMap::new(),
        json_projection_inputs: BTreeMap::new(),
    };
    let dead_leaf_id = compute_tset_node_id(&dead_leaf);
    store
        .put_tset_node(live_leaf_id.clone(), live_leaf)
        .unwrap();
    store
        .put_tset_node(live_root_id.clone(), live_root)
        .unwrap();
    store
        .put_tset_node(dead_leaf_id.clone(), dead_leaf)
        .unwrap();
    let live_owner = ConfiguredLabel {
        target: CanonicalLabel::new(RepoId::root(), "", "live").unwrap(),
        config: ConfigId("cfg".to_string()),
    };
    let dead_owner = ConfiguredLabel {
        target: CanonicalLabel::new(RepoId::root(), "", "dead").unwrap(),
        config: ConfigId("cfg".to_string()),
    };
    let mut live_providers = ProviderMap::new();
    live_providers.0.insert(
        CanonicalProviderId::default_info(),
        BTreeMap::from([(
            "set".to_string(),
            ProviderValue::TSet(TSet {
                root_id: live_root_id.clone(),
            }),
        )]),
    );
    store
        .put_node(
            NodeRecord {
                key: Key::TargetAnalysis {
                    label: live_owner.clone(),
                }
                .encode(),
                kind: KeyKind::TargetAnalysis,
                state: NodeState::Valid,
                value_rev: store.alloc_rev(),
                value: Some(Arc::new(Value::TargetAnalysis(empty_analysis(
                    live_providers,
                )))),
                error: None,
                updated_run_id: run_1,
            },
            Some(Vec::new().into()),
        )
        .unwrap();
    let dead_analysis_key = Key::TargetAnalysis {
        label: dead_owner.clone(),
    };
    let mut dead_providers = ProviderMap::new();
    dead_providers.0.insert(
        CanonicalProviderId::default_info(),
        BTreeMap::from([(
            "set".to_string(),
            ProviderValue::TSet(TSet {
                root_id: dead_leaf_id.clone(),
            }),
        )]),
    );
    store
        .put_node(
            NodeRecord {
                key: dead_analysis_key.encode(),
                kind: KeyKind::TargetAnalysis,
                state: NodeState::Valid,
                value_rev: store.alloc_rev(),
                value: Some(Arc::new(Value::TargetAnalysis(empty_analysis(
                    dead_providers,
                )))),
                error: None,
                updated_run_id: run_1,
            },
            Some(Vec::new().into()),
        )
        .unwrap();
    store
        .put_node(
            NodeRecord {
                key: Key::ActionExec {
                    owner: live_owner,
                    action_idx: 0,
                }
                .encode(),
                kind: KeyKind::ActionExec,
                state: NodeState::Valid,
                value_rev: store.alloc_rev(),
                value: Some(Arc::new(Value::ActionExec(ActionResultValue {
                    action_digest: "1".repeat(64),
                    outputs: BTreeMap::from([(
                        "dir".to_string(),
                        ArtifactValue::Directory {
                            manifest: live_tree.clone(),
                        },
                    )]),
                    duration_ms: 1,
                }))),
                error: None,
                updated_run_id: run_1,
            },
            Some(Vec::new().into()),
        )
        .unwrap();
    let dead_action_key = Key::ActionExec {
        owner: dead_owner,
        action_idx: 0,
    };
    store
        .put_node(
            NodeRecord {
                key: dead_action_key.encode(),
                kind: KeyKind::ActionExec,
                state: NodeState::Valid,
                value_rev: store.alloc_rev(),
                value: Some(Arc::new(Value::ActionExec(ActionResultValue {
                    action_digest: "2".repeat(64),
                    outputs: BTreeMap::from([(
                        "dir".to_string(),
                        ArtifactValue::Directory {
                            manifest: dead_tree.clone(),
                        },
                    )]),
                    duration_ms: 1,
                }))),
                error: None,
                updated_run_id: run_1,
            },
            Some(Vec::new().into()),
        )
        .unwrap();
    store.commit().unwrap();

    // Act: prune dead analysis and dead action nodes.
    let _ = store.begin_run().unwrap();
    store.mark_prune_seeds(&[dead_analysis_key.encode(), dead_action_key.encode()]);
    store.commit().unwrap();

    // Assert: orphaned tree manifest and tset node are deleted while live ones remain.
    assert!(
        store
            .get_tree_manifest(&live_tree.tree_digest.sha256)
            .unwrap()
            .is_some()
    );
    assert!(
        store
            .get_tree_manifest(&dead_tree.tree_digest.sha256)
            .unwrap()
            .is_none()
    );
    assert!(store.get_tset_node(&live_root_id).unwrap().is_some());
    assert!(store.get_tset_node(&live_leaf_id).unwrap().is_some());
    assert!(store.get_tset_node(&dead_leaf_id).unwrap().is_none());
}

#[test]
fn graph_prune_with_prune_cas_reclaims_unreferenced_blobs_keeping_live_sources() {
    // Arrange: graph referencing one live source blob and one dead action output blob, plus a stray tmp file.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("graph.db");
    let cache = LocalCache::open(dir.path()).unwrap();
    let live_src = cache.put_bytes(b"live-source").unwrap();
    let dead_out = cache.put_bytes(b"dead-output").unwrap();
    let stray_tmp = dir.path().join("cas/tmp/in-flight");
    fs::write(&stray_tmp, b"active").unwrap();
    let store = GraphSession::open(&db_path, "/repo").unwrap();
    let (run_1, _) = store.begin_run().unwrap();
    store
        .put_node(
            NodeRecord {
                key: Key::SourceFile {
                    repo: RepoId::root(),
                    path: "src.txt".to_string(),
                }
                .encode(),
                kind: KeyKind::SourceFile,
                state: NodeState::Valid,
                value_rev: store.alloc_rev(),
                value: Some(Arc::new(Value::SourceFile(FileObservation::File {
                    sha256: live_src.sha256.clone(),
                    executable: false,
                }))),
                error: None,
                updated_run_id: run_1,
            },
            None,
        )
        .unwrap();
    let dead_action_key = Key::ActionExec {
        owner: ConfiguredLabel {
            target: CanonicalLabel::new(RepoId::root(), "", "dead").unwrap(),
            config: ConfigId("cfg".to_string()),
        },
        action_idx: 0,
    };
    store
        .put_node(
            NodeRecord {
                key: dead_action_key.encode(),
                kind: KeyKind::ActionExec,
                state: NodeState::Valid,
                value_rev: store.alloc_rev(),
                value: Some(Arc::new(Value::ActionExec(ActionResultValue {
                    action_digest: "3".repeat(64),
                    outputs: BTreeMap::from([(
                        "out".to_string(),
                        ArtifactValue::File {
                            digest: dead_out.clone(),
                            executable: false,
                        },
                    )]),
                    duration_ms: 1,
                }))),
                error: None,
                updated_run_id: run_1,
            },
            Some(Vec::new().into()),
        )
        .unwrap();
    store.commit().unwrap();

    // Act: prune dead action with prune_cas enabled.
    let _ = store.begin_run().unwrap();
    store.mark_prune_seeds(&[dead_action_key.encode()]);
    let mut swept = None;
    store
        .commit_with_prune(
            || Ok(()),
            true,
            |live_refs| {
                swept = Some(cache.prune_unreferenced(live_refs)?);
                Ok(())
            },
        )
        .unwrap();

    // Assert: dead output blob is deleted while live source blob and cas/tmp file survive.
    assert!(swept.unwrap().entries_removed >= 1);
    assert!(cache.blob_path(&live_src.sha256).unwrap().is_file());
    assert!(!cache.blob_path(&dead_out.sha256).unwrap().exists());
    assert!(stray_tmp.is_file());
}

#[test]
fn graph_session_clock_eviction_caps_clean_nodes_preserves_dirty_and_reloads_from_sqlite() {
    // Arrange: a committed graph with 20 clean nodes, edges, and tsets, plus dirty overlay entries.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("graph.db");
    let session = GraphSession::open(&db_path, "/repo").unwrap();
    let (run_1, _) = session.begin_run().unwrap();
    let mut clean_keys = Vec::new();
    let mut tset_ids = Vec::new();
    for idx in 0..20usize {
        let key = format!("clean:{idx:02}").into_bytes();
        let dep_key = format!("clean:{:02}", (idx + 1) % 20).into_bytes();
        let edges: Arc<[Edge]> = vec![Edge {
            dep_key,
            ordinal: 0,
            observed_rev: 1,
        }]
        .into();
        let node = valid_node(
            key.clone(),
            KeyKind::ConfigValue,
            session.alloc_rev(),
            run_1,
        );
        session.put_node(node, Some(edges)).unwrap();
        let tset = TSetNode {
            value: None,
            deps: Vec::new(),
            args_projections: Default::default(),
            json_projections: [("idx".to_string(), JsonData::Int(idx as i64))]
                .into_iter()
                .collect(),
            json_projection_inputs: Default::default(),
        };
        let tset_id = compute_tset_node_id(&tset);
        session.put_tset_node(tset_id.clone(), tset).unwrap();
        clean_keys.push(key);
        tset_ids.push(tset_id);
    }
    session.commit().unwrap();
    let dirty_new_key = b"dirty:new".to_vec();
    let dirty_tset = TSetNode {
        value: None,
        deps: Vec::new(),
        args_projections: Default::default(),
        json_projections: [("idx".to_string(), JsonData::Int(-1))]
            .into_iter()
            .collect(),
        json_projection_inputs: Default::default(),
    };
    let dirty_tset_id = compute_tset_node_id(&dirty_tset);
    let dirty_edge_target = clean_keys[0].clone();
    session
        .put_node(
            valid_node(
                dirty_new_key.clone(),
                KeyKind::ConfigValue,
                session.alloc_rev(),
                run_1,
            ),
            Some(
                vec![Edge {
                    dep_key: dirty_edge_target,
                    ordinal: 0,
                    observed_rev: 1,
                }]
                .into(),
            ),
        )
        .unwrap();
    session
        .put_tset_node(dirty_tset_id.clone(), dirty_tset)
        .unwrap();
    let promoted_key = clean_keys[0].clone();
    session
        .promote_node_valid(&promoted_key, run_1 + 1)
        .unwrap();
    let suspect_key = clean_keys[1].clone();
    session
        .mark_single_suspect(&suspect_key, &mut None)
        .unwrap();
    session.set_max_cached_nodes(8);

    // Act: trigger clock eviction on begin_run, reload evicted clean entries, then commit pinned writes.
    let _ = session.begin_run().unwrap();
    let cached_nodes_after_evict = session.nodes.len();
    let cached_edges_after_evict = session.edges.len();
    let cached_tsets_after_evict = session.tset_nodes.len();
    let dirty_new_pinned = session.nodes.contains_key(&dirty_new_key);
    let promoted_pinned = session.nodes.contains_key(&promoted_key);
    let suspect_pinned = session.nodes.contains_key(&suspect_key);
    let dirty_edge_pinned = session.edges.contains_key(&dirty_new_key);
    let dirty_tset_pinned = session.tset_nodes.contains_key(&dirty_tset_id);
    let reloaded_nodes_ok = clean_keys
        .iter()
        .all(|key| session.get_node(key).unwrap().is_some());
    let reloaded_edges_ok = clean_keys
        .iter()
        .all(|key| session.get_forward_edges(key).unwrap().len() == 1);
    let reloaded_tsets_ok = tset_ids
        .iter()
        .all(|id| session.get_tset_node(id).unwrap().is_some());
    session.commit().unwrap();
    let reopened = GraphSession::open(&db_path, "/repo").unwrap();

    // Assert: clean entries are capped below max_nodes, dirty entries stay pinned and flush, and SQLite reloads cleanly.
    assert!(cached_nodes_after_evict <= 8);
    assert!(cached_edges_after_evict <= 8);
    assert!(cached_tsets_after_evict <= 8);
    assert!(dirty_new_pinned);
    assert!(promoted_pinned);
    assert!(suspect_pinned);
    assert!(dirty_edge_pinned);
    assert!(dirty_tset_pinned);
    assert!(reloaded_nodes_ok);
    assert!(reloaded_edges_ok);
    assert!(reloaded_tsets_ok);
    assert_eq!(
        reopened.get_node_state(&dirty_new_key).unwrap(),
        Some(NodeState::Valid)
    );
    assert_eq!(
        reopened.get_node_state(&suspect_key).unwrap(),
        Some(NodeState::Suspect)
    );
    assert_eq!(
        reopened
            .get_node(&promoted_key)
            .unwrap()
            .unwrap()
            .updated_run_id,
        run_1 + 1
    );
    assert!(reopened.get_tset_node(&dirty_tset_id).unwrap().is_some());
}

#[test]
fn get_node_and_list_nodes_concurrent_commit_with_manifest_do_not_deadlock() {
    // Arrange: persist a directory projection node whose decoding loads a normalized TreeManifest.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("graph.db");
    let session = Arc::new(GraphSession::open(&db_path, "/repo").unwrap());
    let (run_id, _) = session.begin_run().unwrap();
    let manifest = TreeManifest::from_entries(vec![TreeEntry {
        rel_path: "sub/out.txt".to_string(),
        digest: Digest {
            sha256: "a".repeat(64),
            size_bytes: 3,
        },
        executable: false,
        symlink_target: None,
    }])
    .unwrap();
    let key = Key::ArtifactProjection {
        owner: ConfiguredLabel {
            target: CanonicalLabel::new(RepoId::root(), "pkg", "gen").unwrap(),
            config: ConfigId("cfg".to_string()),
        },
        action_idx: 0,
        output_short_path: "out".to_string(),
        sub_path: String::new(),
    }
    .encode();
    session
        .put_node(
            NodeRecord {
                key: key.clone(),
                kind: KeyKind::ArtifactProjection,
                state: NodeState::Valid,
                value_rev: session.alloc_rev(),
                value: Some(Arc::new(Value::ArtifactProjection(
                    ArtifactValue::Directory { manifest },
                ))),
                error: None,
                updated_run_id: run_id,
            },
            Some(Arc::from([])),
        )
        .unwrap();
    session.commit().unwrap();
    let reader_session = Arc::clone(&session);
    let writer_session = Arc::clone(&session);

    // Act: hammer uncached manifest-hydrating reads concurrently with write-locked begin_run/commit.
    let reader = thread::spawn(move || {
        for _ in 0..50 {
            reader_session.nodes.clear();
            reader_session.tree_manifests.clear();
            assert!(reader_session.get_node(&key).unwrap().is_some());
            reader_session.nodes.clear();
            reader_session.tree_manifests.clear();
            assert_eq!(
                reader_session
                    .list_nodes_by_kind(KeyKind::ArtifactProjection)
                    .unwrap()
                    .len(),
                1
            );
        }
    });
    let writer = thread::spawn(move || {
        for _ in 0..50 {
            let _ = writer_session.begin_run().unwrap();
            let _ = writer_session.commit().unwrap();
        }
    });

    // Assert: both threads complete cleanly without re-entrant RwLock deadlock.
    reader.join().unwrap();
    writer.join().unwrap();
}

#[test]
fn commit_rollback_leaves_node_ids_unpoisoned_and_matches_sqlite_after_retry() {
    // Arrange: a fresh session with one dirty node carrying an unresolvable dependency edge.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("graph.db");
    let session = GraphSession::open(&db_path, "/repo").unwrap();
    let (run_id, _) = session.begin_run().unwrap();
    let key = b"node:owner".to_vec();
    let missing_dep = b"node:missing".to_vec();
    let record = valid_node(
        key.clone(),
        KeyKind::ConfigValue,
        session.alloc_rev(),
        run_id,
    );
    session
        .put_node(
            record.clone(),
            Some(
                vec![Edge {
                    dep_key: missing_dep,
                    ordinal: 0,
                    observed_rev: 1,
                }]
                .into(),
            ),
        )
        .unwrap();

    // Act: fail the first commit so SQLite rolls back, then fix the edge and commit again.
    let failed_commit = session.commit();
    let cached_after_rollback = session.node_ids.get(&key).map(|entry| *entry);
    session.put_node(record, Some(Arc::from([]))).unwrap();
    let retried_commit = session.commit().unwrap();

    // Assert: rolled-back node_id never leaked into the overlay and retry matches SQLite.
    assert!(failed_commit.is_err());
    assert!(cached_after_rollback.is_none());
    assert!(retried_commit);
    let conn = Connection::open(&db_path).unwrap();
    assert_eq!(
        session.node_ids.get(&key).map(|entry| *entry),
        read_node_id(&conn, &key).unwrap()
    );
}

#[test]
fn open_fresh_db_enables_incremental_auto_vacuum() {
    // Arrange: a temporary path for a brand-new SQLite graph database.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("graph.db");

    // Act: initialize the database through GraphSession::open and read PRAGMA auto_vacuum.
    let _session = GraphSession::open(&db_path, "/repo").unwrap();
    let conn = Connection::open(&db_path).unwrap();
    let mode: i64 = conn
        .query_row("PRAGMA auto_vacuum;", [], |row| row.get(0))
        .unwrap();

    // Assert: auto_vacuum is INCREMENTAL (2), not NONE (0).
    assert_eq!(mode, 2);
}

#[test]
fn load_all_baselines_corrupt_bytes_returns_error() {
    // Arrange: a valid graph database with one corrupt blob inserted into `baselines`.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("graph.db");
    let _session = GraphSession::open(&db_path, "/repo").unwrap();
    let conn = Connection::open(&db_path).unwrap();
    conn.execute(
        "INSERT INTO baselines (repo_id, data) VALUES (?1, ?2)",
        params!["bad", vec![0xffu8, 0xff, 0xff]],
    )
    .unwrap();

    // Act: attempt to load all baselines from SQLite.
    let result = load_all_baselines(&conn);

    // Assert: deserialization failure propagates instead of being silently dropped.
    assert!(result.is_err());
}

#[test]
fn prune_dropped_directory_output_deletes_subpath_projections() {
    // Arrange: ActionExec owning `out_dir` with a subpath projection wired directly to ActionExec.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("graph.db");
    let session = GraphSession::open(&db_path, "/repo").unwrap();
    let (run_id, _) = session.begin_run().unwrap();
    let owner = ConfiguredLabel {
        target: CanonicalLabel::new(RepoId::root(), "pkg", "gen").unwrap(),
        config: ConfigId("cfg".to_string()),
    };
    let exec_key = Key::ActionExec {
        owner: owner.clone(),
        action_idx: 0,
    };
    let root_proj_key = Key::ArtifactProjection {
        owner: owner.clone(),
        action_idx: 0,
        output_short_path: "out_dir".to_string(),
        sub_path: String::new(),
    };
    let sub_proj_key = Key::ArtifactProjection {
        owner,
        action_idx: 0,
        output_short_path: "out_dir".to_string(),
        sub_path: "sub/file.txt".to_string(),
    };
    let manifest = TreeManifest::from_entries(vec![TreeEntry {
        rel_path: "sub/file.txt".to_string(),
        digest: Digest {
            sha256: "b".repeat(64),
            size_bytes: 5,
        },
        executable: false,
        symlink_target: None,
    }])
    .unwrap();
    let old_exec_val = Value::ActionExec(ActionResultValue {
        action_digest: "d1".to_string(),
        outputs: BTreeMap::from([(
            "out_dir".to_string(),
            ArtifactValue::Directory {
                manifest: manifest.clone(),
            },
        )]),
        duration_ms: 1,
    });
    let new_exec_val = Value::ActionExec(ActionResultValue {
        action_digest: "d2".to_string(),
        outputs: BTreeMap::new(),
        duration_ms: 1,
    });
    session
        .put_node(
            NodeRecord {
                key: exec_key.encode(),
                kind: KeyKind::ActionExec,
                state: NodeState::Valid,
                value_rev: session.alloc_rev(),
                value: Some(Arc::new(old_exec_val.clone())),
                error: None,
                updated_run_id: run_id,
            },
            Some(Arc::from([])),
        )
        .unwrap();
    let exec_edge: Arc<[Edge]> = vec![Edge {
        dep_key: exec_key.encode(),
        ordinal: 0,
        observed_rev: 1,
    }]
    .into();
    session
        .put_node(
            NodeRecord {
                key: root_proj_key.encode(),
                kind: KeyKind::ArtifactProjection,
                state: NodeState::Valid,
                value_rev: session.alloc_rev(),
                value: Some(Arc::new(Value::ArtifactProjection(
                    ArtifactValue::Directory { manifest },
                ))),
                error: None,
                updated_run_id: run_id,
            },
            Some(Arc::clone(&exec_edge)),
        )
        .unwrap();
    session
        .put_node(
            NodeRecord {
                key: sub_proj_key.encode(),
                kind: KeyKind::ArtifactProjection,
                state: NodeState::Valid,
                value_rev: session.alloc_rev(),
                value: Some(Arc::new(Value::ArtifactProjection(ArtifactValue::File {
                    digest: Digest {
                        sha256: "b".repeat(64),
                        size_bytes: 5,
                    },
                    executable: false,
                }))),
                error: None,
                updated_run_id: run_id,
            },
            Some(exec_edge),
        )
        .unwrap();
    session.commit().unwrap();

    // Act: overwrite ActionExec without `out_dir`, seed dropped outputs, and commit with prune.
    let dropped = collect_dropped_prune_seeds(&exec_key, &old_exec_val, &new_exec_val);
    session
        .put_node(
            NodeRecord {
                key: exec_key.encode(),
                kind: KeyKind::ActionExec,
                state: NodeState::Valid,
                value_rev: session.alloc_rev(),
                value: Some(Arc::new(new_exec_val)),
                error: None,
                updated_run_id: run_id,
            },
            Some(Arc::from([])),
        )
        .unwrap();
    session.mark_prune_seeds(&dropped);
    session.commit().unwrap();

    // Assert: both root and subpath projections for the dropped output are deleted.
    assert!(session.get_node(&root_proj_key.encode()).unwrap().is_none());
    assert!(session.get_node(&sub_proj_key.encode()).unwrap().is_none());
}

#[test]
fn read_reverse_dependents_across_chunks_deduplicates_dependents() {
    // Arrange: one downstream node depending on 502 distinct upstream nodes spanning two SQL chunks.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("graph.db");
    let session = GraphSession::open(&db_path, "/repo").unwrap();
    let (run_id, _) = session.begin_run().unwrap();
    let mut dep_keys = Vec::new();
    let mut edges = Vec::new();
    for idx in 0..502usize {
        let key = format!("dep:{idx:04}").into_bytes();
        session
            .put_node(
                valid_node(
                    key.clone(),
                    KeyKind::ConfigValue,
                    session.alloc_rev(),
                    run_id,
                ),
                Some(Arc::from([])),
            )
            .unwrap();
        edges.push(Edge {
            dep_key: key.clone(),
            ordinal: idx,
            observed_rev: 1,
        });
        dep_keys.push(key);
    }
    let consumer_key = b"consumer".to_vec();
    session
        .put_node(
            valid_node(
                consumer_key.clone(),
                KeyKind::ConfigValue,
                session.alloc_rev(),
                run_id,
            ),
            Some(edges.into()),
        )
        .unwrap();
    session.commit().unwrap();
    let conn = Connection::open(&db_path).unwrap();
    let dep_ids: Vec<i64> = dep_keys
        .iter()
        .map(|key| read_node_id(&conn, key).unwrap().unwrap())
        .collect();

    // Act: query reverse dependents across all 502 dep IDs.
    let dependents = read_reverse_dependents(&conn, &dep_ids).unwrap();

    // Assert: the shared consumer appears exactly once across chunk boundaries.
    assert_eq!(dependents.len(), 1);
    assert_eq!(dependents[0].1, consumer_key);
}

#[test]
fn read_node_raw_unknown_kind_returns_error() {
    // Arrange: a persisted node row carrying an invalid KeyKind integer tag.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("graph.db");
    let _session = GraphSession::open(&db_path, "/repo").unwrap();
    let conn = Connection::open(&db_path).unwrap();
    conn.execute(
        "INSERT INTO nodes (key_blob, kind, state, value_rev, value_blob, error_text, updated_run_id)
         VALUES (?1, 999, 0, 1, NULL, NULL, 1)",
        params![b"bad:kind".as_slice()],
    )
    .unwrap();

    // Act: attempt to read the raw node row.
    let result = read_node_raw(&conn, b"bad:kind");

    // Assert: unknown kind errors instead of misclassifying as SourceFile.
    assert!(result.is_err());
}

#[test]
#[cfg(target_os = "linux")]
fn remove_sidecar_files_non_utf8_unix_path_removes_sidecars() {
    // Arrange: create -wal, -shm, and -journal sidecars for a DB path containing invalid UTF-8.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join(OsStr::from_bytes(b"graph-\xff.db"));
    let suffixes = [b"-journal".as_slice(), b"-wal", b"-shm"];
    let sidecars: Vec<_> = suffixes
        .iter()
        .map(|suffix| {
            let mut bytes = db_path.as_os_str().as_bytes().to_vec();
            bytes.extend_from_slice(suffix);
            let path = PathBuf::from(OsStr::from_bytes(&bytes));
            fs::write(&path, b"stale").unwrap();
            path
        })
        .collect();

    // Act: remove sidecar files using lossless OsString concatenation.
    remove_sidecar_files(&db_path).unwrap();

    // Assert: every non-UTF-8 sidecar file is removed.
    assert!(sidecars.iter().all(|path| !path.exists()));
}

#[test]
fn session_external_commit_without_meta_change_detected_on_first_check() {
    // Arrange: a warm DB opened by session A after an initial node exists.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("graph.db");
    let writer = GraphSession::open(&db_path, "/repo").unwrap();
    let (run_w, _) = writer.begin_run().unwrap();
    let key = b"meta-unchanged:node".to_vec();
    writer
        .put_node(
            valid_node(key.clone(), KeyKind::ConfigValue, writer.alloc_rev(), run_w),
            None,
        )
        .unwrap();
    writer.commit().unwrap();
    drop(writer);
    let session = GraphSession::open(&db_path, "/repo").unwrap();
    let _ = session.begin_run().unwrap();

    // Act: mutate SQLite directly without altering next_run_id or next_rev, then begin next run.
    let conn = Connection::open(&db_path).unwrap();
    conn.execute(
        "UPDATE nodes SET state = ?1 WHERE key_blob = ?2",
        params![NodeState::Suspect.as_i64(), key],
    )
    .unwrap();
    drop(conn);
    let (_, reloaded) = session.begin_run().unwrap();

    // Assert: data_version captured at open detects the external commit immediately.
    assert!(reloaded);
    assert_eq!(
        session.get_node_state(&key).unwrap(),
        Some(NodeState::Suspect)
    );
}

#[test]
fn session_rollback_uncommitted_after_repo_root_change_updates_rehomed() {
    // Arrange: a session opened against `/repo` whose DB initially matches `/repo`.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("graph.db");
    let session = GraphSession::open(&db_path, "/repo").unwrap();
    session.commit().unwrap();
    assert!(!session.is_rehomed());

    // Act: change saved repo_root on disk and reload the session.
    let conn = Connection::open(&db_path).unwrap();
    conn.execute(
        "INSERT OR REPLACE INTO meta (key, value) VALUES ('repo_root', '/other')",
        [],
    )
    .unwrap();
    drop(conn);
    session.rollback_uncommitted().unwrap();

    // Assert: rehomed reflects the reloaded database metadata.
    assert!(session.is_rehomed());
}

#[test]
fn extract_artifact_refs_from_blob_empty_or_unknown_tag_returns_error() {
    // Arrange: empty and unknown-tag blobs alongside empty output digest sets.
    let mut blobs = BTreeSet::new();
    let mut trees = BTreeSet::new();
    let mut actions = BTreeSet::new();

    // Act: extract artifact refs from both malformed blobs.
    let empty_err =
        extract_artifact_refs_from_blob(b"k", &[], &mut blobs, &mut trees, &mut actions);
    let unknown_err =
        extract_artifact_refs_from_blob(b"k", &[255, 1, 2], &mut blobs, &mut trees, &mut actions);

    // Assert: both malformed blobs fail instead of silently dropping live CAS refs.
    assert!(empty_err.is_err());
    assert!(unknown_err.is_err());
}

#[test]
fn collect_frontier_cas_refs_keeps_mutable_and_projected_boundary_evicting_immutable_internals() {
    // Arrange: mutable app depending on immutable internal -> boundary -> copy_file and a projected archive entry.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("graph.db");
    let cache = LocalCache::open(dir.path()).unwrap();
    let live_src = cache.put_bytes(b"live-root-src").unwrap();
    let ext_src = cache.put_bytes(b"ext-src").unwrap();
    let app_out = cache.put_bytes(b"app-out").unwrap();
    let boundary_out = cache.put_bytes(b"boundary-out").unwrap();
    let internal_out = cache.put_bytes(b"internal-out").unwrap();
    let tool_blob = cache.put_bytes(b"tool-bin").unwrap();
    let unused_doc = cache.put_bytes(b"unused-doc").unwrap();
    let full_archive = TreeManifest::from_entries(vec![
        TreeEntry {
            rel_path: "bin/tool".to_string(),
            digest: tool_blob.clone(),
            executable: true,
            symlink_target: None,
        },
        TreeEntry {
            rel_path: "docs/huge.txt".to_string(),
            digest: unused_doc.clone(),
            executable: false,
            symlink_target: None,
        },
    ])
    .unwrap();
    let store = GraphSession::open(&db_path, "/repo").unwrap();
    let (run_1, _) = store.begin_run().unwrap();
    let cfg = ConfigId("cfg".to_string());
    let ext_repo = RepoId::parse("ext").unwrap();
    let label = |repo: &RepoId, name: &str| ConfiguredLabel {
        target: CanonicalLabel::new(repo.clone(), "", name).unwrap(),
        config: cfg.clone(),
    };
    let app_label = label(&RepoId::root(), "app");
    let internal_label = label(&ext_repo, "internal");
    let boundary_label = label(&ext_repo, "boundary");
    let copy_label = label(&ext_repo, "copy");
    let extract_label = label(&ext_repo, "extract");
    let put_valid = |key: &Key, kind: KeyKind, value: Value, edges: Option<Vec<Edge>>| {
        store
            .put_node(
                NodeRecord {
                    key: key.encode(),
                    kind,
                    state: NodeState::Valid,
                    value_rev: store.alloc_rev(),
                    value: Some(Arc::new(value)),
                    error: None,
                    updated_run_id: run_1,
                },
                edges.map(Into::into),
            )
            .unwrap();
    };
    let run_spec = |idx: u32, short_path: &str| ActionSpec {
        idx,
        category: "Run".to_string(),
        identifier: short_path.to_string(),
        outputs: vec![DeclaredOutput {
            short_path: short_path.to_string(),
            is_dir: false,
        }],
        kind: ActionKind::Run {
            cmd: CmdArgsSpec::default(),
            env: BTreeMap::new(),
            cwd: None,
            local_only: false,
            allow_cache_upload: true,
        },
    };
    let copy_spec = ActionSpec {
        idx: 0,
        category: "Copy".to_string(),
        identifier: "copied".to_string(),
        outputs: vec![DeclaredOutput {
            short_path: "copied.txt".to_string(),
            is_dir: false,
        }],
        kind: ActionKind::CopyFile {
            src: ArtifactId::Declared {
                owner: boundary_label.clone(),
                action_idx: 0,
                short_path: "boundary.txt".to_string(),
                is_dir: false,
            },
            output_idx: 0,
        },
    };
    let extract_spec = ActionSpec {
        idx: 0,
        category: "Extract".to_string(),
        identifier: "archive".to_string(),
        outputs: vec![DeclaredOutput {
            short_path: "sdk".to_string(),
            is_dir: true,
        }],
        kind: ActionKind::ExtractArchive {
            archive: ArtifactId::Source {
                repo: ext_repo.clone(),
                path: "sdk.tar.gz".to_string(),
                package: String::new(),
            },
            strip_prefix: String::new(),
            format: None,
            output_idx: 0,
        },
    };
    let analysis_with = |action: ActionSpec| {
        let mut analysis = empty_analysis(ProviderMap::new());
        analysis.actions.push(action);
        Value::TargetAnalysis(analysis)
    };
    put_valid(
        &Key::SourceFile {
            repo: RepoId::root(),
            path: "main.rs".to_string(),
        },
        KeyKind::SourceFile,
        Value::SourceFile(FileObservation::File {
            sha256: live_src.sha256.clone(),
            executable: false,
        }),
        None,
    );
    put_valid(
        &Key::SourceFile {
            repo: ext_repo.clone(),
            path: "ext.txt".to_string(),
        },
        KeyKind::SourceFile,
        Value::SourceFile(FileObservation::File {
            sha256: ext_src.sha256.clone(),
            executable: false,
        }),
        None,
    );
    put_valid(
        &Key::TargetAnalysis {
            label: internal_label.clone(),
        },
        KeyKind::TargetAnalysis,
        analysis_with(run_spec(0, "internal.txt")),
        Some(Vec::new()),
    );
    put_valid(
        &Key::TargetAnalysis {
            label: boundary_label.clone(),
        },
        KeyKind::TargetAnalysis,
        analysis_with(run_spec(0, "boundary.txt")),
        Some(Vec::new()),
    );
    put_valid(
        &Key::TargetAnalysis {
            label: copy_label.clone(),
        },
        KeyKind::TargetAnalysis,
        analysis_with(copy_spec),
        Some(Vec::new()),
    );
    put_valid(
        &Key::TargetAnalysis {
            label: extract_label.clone(),
        },
        KeyKind::TargetAnalysis,
        analysis_with(extract_spec),
        Some(Vec::new()),
    );
    let internal_key = Key::ActionExec {
        owner: internal_label.clone(),
        action_idx: 0,
    };
    let internal_digest = "c".repeat(64);
    put_valid(
        &internal_key,
        KeyKind::ActionExec,
        Value::ActionExec(ActionResultValue {
            action_digest: internal_digest.clone(),
            outputs: BTreeMap::from([(
                "internal.txt".to_string(),
                ArtifactValue::File {
                    digest: internal_out.clone(),
                    executable: false,
                },
            )]),
            duration_ms: 1,
        }),
        Some(Vec::new()),
    );
    let boundary_key = Key::ActionExec {
        owner: boundary_label.clone(),
        action_idx: 0,
    };
    let boundary_digest = "b".repeat(64);
    let boundary_proj = Key::ArtifactProjection {
        owner: boundary_label,
        action_idx: 0,
        output_short_path: "boundary.txt".to_string(),
        sub_path: String::new(),
    };
    put_valid(
        &boundary_key,
        KeyKind::ActionExec,
        Value::ActionExec(ActionResultValue {
            action_digest: boundary_digest.clone(),
            outputs: BTreeMap::from([(
                "boundary.txt".to_string(),
                ArtifactValue::File {
                    digest: boundary_out.clone(),
                    executable: false,
                },
            )]),
            duration_ms: 1,
        }),
        Some(vec![Edge {
            ordinal: 0,
            dep_key: internal_key.encode(),
            observed_rev: 1,
        }]),
    );
    put_valid(
        &boundary_proj,
        KeyKind::ArtifactProjection,
        Value::ArtifactProjection(ArtifactValue::File {
            digest: boundary_out.clone(),
            executable: false,
        }),
        Some(vec![Edge {
            ordinal: 0,
            dep_key: boundary_key.encode(),
            observed_rev: 1,
        }]),
    );
    let copy_key = Key::ActionExec {
        owner: copy_label.clone(),
        action_idx: 0,
    };
    let copy_proj = Key::ArtifactProjection {
        owner: copy_label,
        action_idx: 0,
        output_short_path: "copied.txt".to_string(),
        sub_path: String::new(),
    };
    put_valid(
        &copy_key,
        KeyKind::ActionExec,
        Value::ActionExec(ActionResultValue {
            action_digest: String::new(),
            outputs: BTreeMap::from([(
                "copied.txt".to_string(),
                ArtifactValue::File {
                    digest: boundary_out.clone(),
                    executable: false,
                },
            )]),
            duration_ms: 1,
        }),
        Some(vec![Edge {
            ordinal: 0,
            dep_key: boundary_proj.encode(),
            observed_rev: 1,
        }]),
    );
    put_valid(
        &copy_proj,
        KeyKind::ArtifactProjection,
        Value::ArtifactProjection(ArtifactValue::File {
            digest: boundary_out.clone(),
            executable: false,
        }),
        Some(vec![Edge {
            ordinal: 0,
            dep_key: copy_key.encode(),
            observed_rev: 1,
        }]),
    );
    let extract_key = Key::ActionExec {
        owner: extract_label.clone(),
        action_idx: 0,
    };
    let tool_proj = Key::ArtifactProjection {
        owner: extract_label,
        action_idx: 0,
        output_short_path: "sdk".to_string(),
        sub_path: "bin/tool".to_string(),
    };
    put_valid(
        &extract_key,
        KeyKind::ActionExec,
        Value::ActionExec(ActionResultValue {
            action_digest: String::new(),
            outputs: BTreeMap::from([(
                "sdk".to_string(),
                ArtifactValue::Directory {
                    manifest: full_archive.clone(),
                },
            )]),
            duration_ms: 1,
        }),
        Some(Vec::new()),
    );
    put_valid(
        &tool_proj,
        KeyKind::ArtifactProjection,
        Value::ArtifactProjection(ArtifactValue::File {
            digest: tool_blob.clone(),
            executable: true,
        }),
        Some(vec![Edge {
            ordinal: 0,
            dep_key: extract_key.encode(),
            observed_rev: 1,
        }]),
    );
    let app_digest = "a".repeat(64);
    put_valid(
        &Key::ActionExec {
            owner: app_label,
            action_idx: 0,
        },
        KeyKind::ActionExec,
        Value::ActionExec(ActionResultValue {
            action_digest: app_digest.clone(),
            outputs: BTreeMap::from([(
                "app.txt".to_string(),
                ArtifactValue::File {
                    digest: app_out.clone(),
                    executable: false,
                },
            )]),
            duration_ms: 1,
        }),
        Some(vec![
            Edge {
                ordinal: 0,
                dep_key: copy_proj.encode(),
                observed_rev: 1,
            },
            Edge {
                ordinal: 1,
                dep_key: tool_proj.encode(),
                observed_rev: 1,
            },
        ]),
    );
    store.commit().unwrap();
    let immutable = HashSet::from([ext_repo]);

    // Act: compute frontier CAS refs from the committed graph database.
    let refs = collect_frontier_cas_refs_from_db(&db_path, &immutable).unwrap();

    // Assert: mutable + boundary + projected tool stay live; internal/unused archive/ext source drop; graph stays intact.
    assert!(refs.blobs.contains(&live_src.sha256));
    assert!(refs.blobs.contains(&app_out.sha256));
    assert!(refs.blobs.contains(&boundary_out.sha256));
    assert!(refs.blobs.contains(&tool_blob.sha256));
    assert!(!refs.blobs.contains(&internal_out.sha256));
    assert!(!refs.blobs.contains(&unused_doc.sha256));
    assert!(!refs.blobs.contains(&ext_src.sha256));
    assert!(!refs.trees.contains(&full_archive.tree_digest.sha256));
    assert!(refs.actions.contains(&app_digest));
    assert!(refs.actions.contains(&boundary_digest));
    assert!(!refs.actions.contains(&internal_digest));
    assert!(store.get_node(&internal_key.encode()).unwrap().is_some());
}

#[test]
fn mark_downstream_suspect_cte_skips_valueless_failed_node() {
    // Arrange: persist n1 (Failed, value=None) -> n0 (Valid), then reopen so n1 is uncached.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("graph.db");
    let root = dir.path().to_string_lossy().to_string();
    let first = GraphSession::open(&db_path, &root).unwrap();
    let run_id = first.run_id();
    first
        .put_node(
            valid_node(b"n0".to_vec(), KeyKind::SourceFile, 1, run_id),
            Some(Arc::from([])),
        )
        .unwrap();
    first
        .put_node(
            NodeRecord {
                key: b"n1".to_vec(),
                kind: KeyKind::ActionExec,
                state: NodeState::Failed,
                value_rev: 2,
                value: None,
                error: Some("boom".to_string()),
                updated_run_id: run_id,
            },
            Some(Arc::from([Edge {
                dep_key: b"n0".to_vec(),
                ordinal: 0,
                observed_rev: 1,
            }])),
        )
        .unwrap();
    first.commit().unwrap();

    // Act: reopen with empty dirty_edge_keys (CTE path) and mark downstream of n0 suspect.
    let second = GraphSession::open(&db_path, &root).unwrap();
    let marked = second.mark_downstream_suspect(&[b"n0".to_vec()]).unwrap();
    let state = second.get_node_state(b"n1").unwrap();

    // Assert: valueless Failed row is omitted by the CTE and reports None from get_node_state.
    assert_eq!(marked, 0);
    assert_eq!(state, None);
}
