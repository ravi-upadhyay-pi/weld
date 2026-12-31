use std::fs;
use std::fs::OpenOptions;
use std::sync::Arc;
use std::thread;

use rusqlite::Connection;
use tempfile::tempdir;

use super::GraphSession;
use super::GraphStore;
use crate::model::Baseline;
use crate::model::Edge;
use crate::model::FileObservation;
use crate::model::Key;
use crate::model::NodeRecord;
use crate::model::NodeState;
use crate::model::RepoId;
use crate::model::SCHEMA_VERSION;
use crate::model::SEMANTICS_VERSION;
use crate::model::Stats;
use crate::model::Value;

fn valid_node(key: String, kind: &str, rev: u64, run_id: u64) -> NodeRecord {
    NodeRecord {
        key,
        kind: kind.to_string(),
        state: NodeState::Valid,
        value_rev: rev,
        value: Some(Value::RepoPackages {
            packages: vec![rev.to_string()],
        }),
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
        let edges = if idx == 0 {
            Some(Vec::new())
        } else {
            Some(vec![Edge {
                dep_key: format!("n{}", idx - 1),
                ordinal: 0,
                observed_rev: rev - 1,
            }])
        };
        session
            .put_node(
                valid_node(format!("n{idx}"), "target_decl", rev, run_id),
                edges,
            )
            .unwrap();
    }
    session.commit().unwrap();

    // Act: reopen, mark downstream of n0 suspect, commit, and reload.
    let reopened = GraphSession::open(&db_path, &root).unwrap();
    let marked = reopened
        .mark_downstream_suspect(&["n0".to_string()])
        .unwrap();
    reopened.commit().unwrap();
    let verify = GraphSession::open(&db_path, &root).unwrap();

    // Assert: n1, n2, n3 are marked suspect while seed n0 remains valid.
    assert_eq!(marked, 3);
    assert_eq!(
        verify.get_node("n0").unwrap().unwrap().state,
        NodeState::Valid
    );
    assert_eq!(
        verify.get_node("n1").unwrap().unwrap().state,
        NodeState::Suspect
    );
    assert_eq!(
        verify.get_node("n2").unwrap().unwrap().state,
        NodeState::Suspect
    );
    assert_eq!(
        verify.get_node("n3").unwrap().unwrap().state,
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
            valid_node("n0".to_string(), "source_file", 1, run_id),
            Some(vec![]),
        )
        .unwrap();
    first
        .put_node(
            valid_node("n2".to_string(), "source_file", 2, run_id),
            Some(vec![]),
        )
        .unwrap();
    first
        .put_node(
            valid_node("n1".to_string(), "target_decl", 3, run_id),
            Some(vec![Edge {
                dep_key: "n0".to_string(),
                ordinal: 0,
                observed_rev: 1,
            }]),
        )
        .unwrap();
    first.commit().unwrap();

    // Act: replace n1's edge with n2 and mark downstream of n0 and n2 suspect.
    let second = GraphSession::open(&db_path, &root).unwrap();
    second
        .put_node(
            valid_node("n1".to_string(), "target_decl", 4, second.run_id()),
            Some(vec![Edge {
                dep_key: "n2".to_string(),
                ordinal: 0,
                observed_rev: 2,
            }]),
        )
        .unwrap();
    let from_n0 = second.mark_downstream_suspect(&["n0".to_string()]).unwrap();
    let from_n2 = second.mark_downstream_suspect(&["n2".to_string()]).unwrap();

    // Assert: n0 no longer invalidates n1, while n2 does.
    assert_eq!(from_n0, 0);
    assert_eq!(from_n2, 1);
    assert_eq!(
        second.get_node("n1").unwrap().unwrap().state,
        NodeState::Suspect
    );
}

#[test]
fn open_incomplete_checkpoint_starts_cold() {
    // Arrange: create a database with compatible tables but checkpoint_complete = '0'.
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
             node_key TEXT NOT NULL, ordinal INTEGER NOT NULL, dep_key TEXT NOT NULL,
             observed_rev INTEGER NOT NULL, PRIMARY KEY (node_key, ordinal)
         );
         CREATE TABLE repo_baselines (repo_id TEXT PRIMARY KEY, baseline_json TEXT NOT NULL);
         CREATE TABLE action_results (action_digest TEXT PRIMARY KEY, result_json TEXT NOT NULL) WITHOUT ROWID;",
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
            valid_node("k1".to_string(), "source_file", rev, first.run_id()),
            Some(vec![]),
        )
        .unwrap();
    first.commit().unwrap();
    let len = fs::metadata(&db_path).unwrap().len();
    let file = OpenOptions::new().write(true).open(&db_path).unwrap();
    file.set_len(len / 2).unwrap();
    drop(file);

    // Act: reopen the truncated database.
    let recovered = GraphSession::open(&db_path, "/repo").unwrap();

    // Assert: truncated database recovers cleanly as a cold start.
    assert!(recovered.is_cold_start());
    assert!(recovered.get_node("k1").unwrap().is_none());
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
         CREATE TABLE repo_baselines (repo_id TEXT PRIMARY KEY, baseline_json TEXT NOT NULL);
         CREATE TABLE action_results (action_digest TEXT PRIMARY KEY, result_json TEXT NOT NULL);",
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
            valid_node("seed".to_string(), "source_file", seed_rev, run_id),
            Some(vec![]),
        )
        .unwrap();
    let dep_rev = session.alloc_rev();
    session
        .put_node(
            valid_node("dep".to_string(), "target_decl", dep_rev, run_id),
            Some(vec![Edge {
                dep_key: "seed".to_string(),
                ordinal: 0,
                observed_rev: seed_rev,
            }]),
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
                        valid_node(key.encode(), "source_file", rev, shared.run_id()),
                        Some(vec![]),
                    )
                    .unwrap();
                if iter % 3 == 0 {
                    let _ = shared.mark_downstream_suspect(&["seed".to_string()]);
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
        .mark_downstream_suspect(&["seed".to_string()])
        .unwrap();
    let final_rev = session.alloc_rev();
    session
        .put_node(
            valid_node(
                "dep".to_string(),
                "target_decl",
                final_rev,
                session.run_id(),
            ),
            Some(vec![Edge {
                dep_key: "seed".to_string(),
                ordinal: 0,
                observed_rev: seed_rev,
            }]),
        )
        .unwrap();
    session.commit().unwrap();
    let reopened = GraphSession::open(&db_path, "/repo").unwrap();

    // Assert: all 80 writes survived, `dep` stayed Valid, and next_rev strictly exceeds final_rev.
    assert_eq!(reopened.list_keys_by_kind("source_file").unwrap().len(), 81);
    assert_eq!(
        reopened.get_node("dep").unwrap().unwrap().state,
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
            repo_root: "/repo".to_string(),
            git_head: Some("abc".to_string()),
            ..Baseline::default()
        },
    );
    session.set_baseline(
        RepoId("ext".to_string()),
        Baseline {
            repo_root: "/ext".to_string(),
            git_head: Some("def".to_string()),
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
    assert_eq!(reopened.list_keys_by_kind("source_file").unwrap().len(), 8);
    assert_eq!(
        reopened
            .get_baseline(&RepoId::root())
            .unwrap()
            .git_head
            .as_deref(),
        Some("abc")
    );
    assert_eq!(
        reopened
            .get_baseline(&RepoId("ext".to_string()))
            .unwrap()
            .git_head
            .as_deref(),
        Some("def")
    );
}
