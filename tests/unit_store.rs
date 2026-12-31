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
