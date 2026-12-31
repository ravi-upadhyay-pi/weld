use tempfile::tempdir;

use super::GraphStore;
use crate::model::Edge;
use crate::model::FileObservation;
use crate::model::NodeRecord;
use crate::model::NodeState;
use crate::model::Stats;
use crate::model::Value;

#[test]
fn mark_downstream_suspect_deep_chain_marks_transitively_and_persists() {
    // Arrange: a 10-node chain persisted across store reopen.
    let dir = tempdir().unwrap();
    let db = dir.path().join("graph.db");
    let mut store = GraphStore::open(&db, "/repo").unwrap();
    let mut stats = Stats::default();
    for idx in 0..10 {
        let key = format!("n{idx}");
        let edges = if idx == 0 {
            Some(Vec::new())
        } else {
            Some(vec![Edge {
                dep_key: format!("n{}", idx - 1),
                ordinal: 0,
                observed_rev: idx as u64,
            }])
        };
        store
            .put_node(
                NodeRecord {
                    key,
                    kind: "test".to_string(),
                    state: NodeState::Valid,
                    value_rev: (idx + 1) as u64,
                    value: Some(Value::SourceFile(FileObservation::Missing)),
                    error: None,
                    updated_run_id: 1,
                },
                edges,
                &mut stats,
            )
            .unwrap();
    }
    store.commit(&mut stats).unwrap();
    drop(store);

    // Act: reopen and invalidate the root node.
    let mut reopened = GraphStore::open(&db, "/repo").unwrap();
    let marked = reopened
        .mark_downstream_suspect(&["n0".to_string()], &mut stats)
        .unwrap();

    // Assert: all 9 downstream nodes are marked suspect while root stays valid until updated.
    assert_eq!(marked, 9);
    assert_eq!(
        reopened.get_node("n0", &mut stats).unwrap().unwrap().state,
        NodeState::Valid
    );
    assert_eq!(
        reopened.get_node("n9", &mut stats).unwrap().unwrap().state,
        NodeState::Suspect
    );
}

#[test]
fn open_incomplete_checkpoint_starts_cold() {
    // Arrange: create a database with incomplete checkpoint marker.
    let dir = tempdir().unwrap();
    let db = dir.path().join("graph.db");
    let mut store = GraphStore::open(&db, "/repo").unwrap();
    let mut stats = Stats::default();
    store
        .put_node(
            NodeRecord {
                key: "src:a".to_string(),
                kind: "source_file".to_string(),
                state: NodeState::Valid,
                value_rev: 1,
                value: Some(Value::SourceFile(FileObservation::Missing)),
                error: None,
                updated_run_id: 1,
            },
            Some(Vec::new()),
            &mut stats,
        )
        .unwrap();
    drop(store);

    // Act: reopen the database.
    let reopened = GraphStore::open(&db, "/repo").unwrap();

    // Assert: incomplete checkpoint triggers a cold start.
    assert!(reopened.cold_start);
    assert!(reopened.get_node("src:a", &mut stats).unwrap().is_none());
}

#[test]
fn open_corrupt_not_a_database_recovers_cold() {
    // Arrange: write non-SQLite garbage bytes to graph.db.
    let dir = tempdir().unwrap();
    let db = dir.path().join("graph.db");
    std::fs::write(&db, b"this is not a sqlite database").unwrap();

    // Act: open GraphStore against the corrupt file.
    let store = GraphStore::open(&db, "/repo").unwrap();

    // Assert: corrupt cache is replaced with a fresh cold database.
    assert!(store.cold_start);
    assert_eq!(store.run_id, 1);
}

#[test]
fn open_truncated_database_recovers_cold() {
    // Arrange: persist a valid DB then truncate it mid-header.
    let dir = tempdir().unwrap();
    let db = dir.path().join("graph.db");
    let mut store = GraphStore::open(&db, "/repo").unwrap();
    let mut stats = Stats::default();
    store
        .put_node(
            NodeRecord {
                key: "src:a".to_string(),
                kind: "source_file".to_string(),
                state: NodeState::Valid,
                value_rev: 1,
                value: Some(Value::SourceFile(FileObservation::Missing)),
                error: None,
                updated_run_id: 1,
            },
            Some(Vec::new()),
            &mut stats,
        )
        .unwrap();
    store.commit(&mut stats).unwrap();
    drop(store);
    let raw = std::fs::read(&db).unwrap();
    std::fs::write(&db, &raw[..raw.len().min(64)]).unwrap();

    // Act: reopen the truncated database.
    let reopened = GraphStore::open(&db, "/repo").unwrap();

    // Assert: truncated database recovers cleanly as a cold start.
    assert!(reopened.cold_start);
    assert!(reopened.get_node("src:a", &mut stats).unwrap().is_none());
}

#[test]
fn open_mismatched_columns_discards_incompatible_graph() {
    // Arrange: a schema mismatch with an otherwise valid header.
    let dir = tempdir().unwrap();
    let db = dir.path().join("graph.db");
    GraphStore::open(&db, "/repo")
        .unwrap()
        .commit(&mut Stats::default())
        .unwrap();
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute_batch("ALTER TABLE edges RENAME COLUMN ordinal TO position")
        .unwrap();

    // Act: open as a local cache rather than importing a snapshot.
    let fresh = GraphStore::open(&db, "/repo").unwrap();

    // Assert: an incompatible local cache cannot permanently block new builds.
    assert!(fresh.cold_start);
}
