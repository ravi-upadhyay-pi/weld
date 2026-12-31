use std::fs;

use std::sync::Arc;

use rusqlite::Connection;
use tempfile::tempdir;

use super::restore_snapshot;
use super::save_snapshot;
use crate::model::ArtifactValue;
use crate::model::Digest;
use crate::model::JsonData;
use crate::model::KeyKind;
use crate::model::NodeRecord;
use crate::model::NodeState;
use crate::model::TSetNode;
use crate::model::TreeEntry;
use crate::model::TreeManifest;
use crate::model::Value;
use crate::model::compute_tset_node_id;
use crate::store::GraphSession;
use crate::store::GraphStore;

#[test]
fn save_and_restore_snapshot_gzip_round_trip_survives_relocation() {
    // Arrange: populate and commit a graph including normalized tree_manifests and tset_nodes.
    let src_dir = tempdir().unwrap();
    let dst_dir = tempdir().unwrap();
    let snap_dir = tempdir().unwrap();
    let snap_path = snap_dir.path().join("graph.db.gz");
    let session = GraphSession::open(&src_dir.path().join("graph.db"), "/old").unwrap();
    let manifest = TreeManifest::from_entries(vec![TreeEntry {
        rel_path: "bin/app".to_string(),
        digest: Digest {
            sha256: "a".repeat(64),
            size_bytes: 42,
        },
        executable: true,
        symlink_target: None,
    }])
    .unwrap();
    let tree_sha = manifest.tree_digest.sha256.clone();
    session.put_tree_manifest(manifest.clone()).unwrap();
    let tset_node = TSetNode {
        value: None,
        deps: Vec::new(),
        args_projections: Default::default(),
        json_projections: [("tag".to_string(), JsonData::String("snap".to_string()))]
            .into_iter()
            .collect(),
        json_projection_inputs: Default::default(),
    };
    let tset_id = compute_tset_node_id(&tset_node);
    session.put_tset_node(tset_id.clone(), tset_node).unwrap();
    let rev = session.alloc_rev();
    session
        .put_node(
            NodeRecord {
                key: b"pkg:demo".to_vec(),
                kind: KeyKind::ArtifactProjection,
                state: NodeState::Valid,
                value_rev: rev,
                value: Some(Arc::new(Value::ArtifactProjection(
                    ArtifactValue::Directory { manifest },
                ))),
                error: None,
                updated_run_id: session.run_id(),
            },
            Some(Arc::from([])),
        )
        .unwrap();
    session.commit().unwrap();

    // Act: save compressed snapshot and restore it into a fresh directory.
    save_snapshot(src_dir.path(), &snap_path).unwrap();
    let magic = &fs::read(&snap_path).unwrap()[..2];
    let restored_db = restore_snapshot(dst_dir.path(), &snap_path).unwrap();
    let reopened = GraphSession::open(&restored_db, "/new").unwrap();

    // Assert: snapshot is gzip-compressed and restores nodes, tree_manifests, and tset_nodes.
    assert_eq!(magic, &[0x1f, 0x8b]);
    assert!(!reopened.is_cold_start());
    assert!(reopened.is_rehomed());
    assert!(reopened.get_node(b"pkg:demo").unwrap().is_some());
    assert!(reopened.get_tree_manifest(&tree_sha).unwrap().is_some());
    assert!(reopened.get_tset_node(&tset_id).unwrap().is_some());
}

#[test]
fn restore_snapshot_stale_sidecars_are_removed_before_install() {
    // Arrange: create a valid snapshot and place stale -wal/-shm/-journal files in destination dir.
    let src_dir = tempdir().unwrap();
    let dst_dir = tempdir().unwrap();
    let snap_dir = tempdir().unwrap();
    let snap_path = snap_dir.path().join("graph.db.gz");
    let session = GraphSession::open(&src_dir.path().join("graph.db"), "/old").unwrap();
    let rev = session.alloc_rev();
    session
        .put_node(
            NodeRecord {
                key: b"pkg:clean".to_vec(),
                kind: KeyKind::RepoPackages,
                state: NodeState::Valid,
                value_rev: rev,
                value: Some(Arc::new(Value::RepoPackages {
                    packages: vec!["clean".to_string()],
                })),
                error: None,
                updated_run_id: session.run_id(),
            },
            Some(Arc::from([])),
        )
        .unwrap();
    session.commit().unwrap();
    save_snapshot(src_dir.path(), &snap_path).unwrap();
    for suffix in ["-wal", "-shm", "-journal"] {
        fs::write(dst_dir.path().join(format!("graph.db{suffix}")), b"stale").unwrap();
    }

    // Act: restore snapshot into directory with stale sidecars and reopen.
    let restored_db = restore_snapshot(dst_dir.path(), &snap_path).unwrap();
    let reopened = GraphSession::open(&restored_db, "/new").unwrap();

    // Assert: stale journal is removed and restored database opens warm with snapshot data.
    assert!(!dst_dir.path().join("graph.db-journal").exists());
    assert!(!reopened.is_cold_start());
    assert!(reopened.get_node(b"pkg:clean").unwrap().is_some());
}

#[test]
fn restore_snapshot_raw_sqlite_file_succeeds() {
    // Arrange: build a committed raw SQLite graph database.
    let src_dir = tempdir().unwrap();
    let dst_dir = tempdir().unwrap();
    let raw_db = src_dir.path().join("graph.db");
    let session = GraphSession::open(&raw_db, "/repo").unwrap();
    session.commit().unwrap();
    drop(session);
    let conn = Connection::open(&raw_db).unwrap();
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    drop(conn);

    // Act: restore directly from the uncompressed SQLite file.
    let restored_db = restore_snapshot(dst_dir.path(), &raw_db).unwrap();
    let reopened = GraphSession::open(&restored_db, "/repo").unwrap();

    // Assert: raw SQLite snapshot restores cleanly without gzip wrapper.
    assert!(!reopened.is_cold_start());
}

#[test]
fn restore_snapshot_unrelated_database_leaves_graph_absent() {
    // Arrange: create a valid SQLite database with unrelated tables.
    let src_dir = tempdir().unwrap();
    let dst_dir = tempdir().unwrap();
    let bad_db = src_dir.path().join("other.db");
    let conn = Connection::open(&bad_db).unwrap();
    conn.execute("CREATE TABLE unrelated (id INTEGER PRIMARY KEY)", [])
        .unwrap();
    drop(conn);

    // Act: attempt to restore the unrelated database.
    let result = restore_snapshot(dst_dir.path(), &bad_db);

    // Assert: restore rejects the database and leaves graph.db absent.
    assert!(result.is_err());
    assert!(!dst_dir.path().join("graph.db").exists());
}

#[test]
fn restore_snapshot_missing_edges_table_rejects_partial_graph() {
    // Arrange: create a partial database missing the edges table.
    let src_dir = tempdir().unwrap();
    let dst_dir = tempdir().unwrap();
    let partial = src_dir.path().join("partial.db");
    let conn = Connection::open(&partial).unwrap();
    conn.execute_batch(
        "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
         CREATE TABLE nodes (
             node_key TEXT PRIMARY KEY, kind TEXT NOT NULL, state TEXT NOT NULL,
             value_rev INTEGER NOT NULL, value_json TEXT, error_text TEXT, updated_run_id INTEGER NOT NULL
         );
         CREATE TABLE repo_baselines (repo_id TEXT PRIMARY KEY, baseline_json TEXT NOT NULL);",
    )
    .unwrap();
    drop(conn);

    // Act: attempt to restore the partial graph.
    let result = restore_snapshot(dst_dir.path(), &partial);

    // Assert: restore fails before installing graph.db.
    assert!(result.is_err());
    assert!(!dst_dir.path().join("graph.db").exists());
}

#[test]
fn save_snapshot_unbuilt_repository_leaves_destination_untouched() {
    // Arrange: point save_snapshot at an empty state directory.
    let empty_dir = tempdir().unwrap();
    let snap_dir = tempdir().unwrap();
    let dest = snap_dir.path().join("out.db.gz");

    // Act: attempt to save a non-existent graph database.
    let result = save_snapshot(empty_dir.path(), &dest);

    // Assert: save errors and does not create the output file.
    assert!(result.is_err());
    assert!(!dest.exists());
}
