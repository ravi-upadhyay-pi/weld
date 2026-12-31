use super::*;
use crate::model::Stats;
use crate::store::GraphStore;
use tempfile::tempdir;

#[test]
fn transfer_valid_checkpoint_survives_relocation() -> Result<()> {
    // Arrange: checkpoint an initialized graph and close the writer.
    let origin = tempdir()?;
    let other = tempdir()?;
    let snapshot = origin.path().join("saved.db");
    let graph = Path::new("weld-out/state/graph.db");
    GraphStore::open(&origin.path().join(graph), "original")?.commit(&mut Stats::default())?;

    // Act: seed another checkout using only the exported file.
    transfer(
        origin.path(),
        &StateCommand::Save {
            file: snapshot.clone(),
        },
    )?;
    transfer(
        other.path(),
        &StateCommand::Restore {
            file: snapshot.clone(),
        },
    )?;

    // Assert: the next writer sees the committed revision, not a fresh database.
    assert!(transfer(other.path(), &StateCommand::Restore { file: snapshot }).is_err());
    let reopened = GraphStore::open(&other.path().join(graph), "other")?;
    assert!(!reopened.cold_start);
    assert!(reopened.rehomed);
    assert_eq!(reopened.run_id, 2);
    Ok(())
}

#[test]
fn restore_unrelated_database_leaves_graph_absent() -> Result<()> {
    // Arrange: a valid SQLite file that is not a Weld checkpoint.
    let repo = tempdir()?;
    let file = repo.path().join("unrelated.db");
    Connection::open(&file)?.execute_batch("CREATE TABLE other (id INTEGER)")?;

    // Act: try to import the incompatible file.
    let result = transfer(repo.path(), &StateCommand::Restore { file });

    // Assert: no partial local graph is installed.
    assert!(result.is_err());
    assert!(!repo.path().join("weld-out/state/graph.db").exists());
    Ok(())
}

#[test]
fn restore_checkpoint_without_edges_rejects_partial_graph() -> Result<()> {
    // Arrange: a checkpoint with intact version metadata but missing topology.
    let repo = tempdir()?;
    let file = repo.path().join("missing-edges.db");
    GraphStore::open(&file, "origin")?.commit(&mut Stats::default())?;
    Connection::open(&file)?.execute_batch("DROP TABLE edges")?;

    // Act: try to restore it as the active graph.
    let result = transfer(repo.path(), &StateCommand::Restore { file });

    // Assert: reject it before it can block the next build.
    assert!(result.is_err());
    assert!(!repo.path().join("weld-out/state/graph.db").exists());
    Ok(())
}

#[test]
fn save_unbuilt_repository_leaves_destination_untouched() -> Result<()> {
    // Arrange: no build has created a graph in this checkout.
    let repo = tempdir()?;
    let destination = repo.path().join("export/checkpoint.sqlite");

    // Act: export before building anything.
    let result = transfer(repo.path(), &StateCommand::Save { file: destination });

    // Assert: neither the state directory nor the export directory was created.
    assert!(result.is_err());
    assert_eq!(fs::read_dir(repo.path())?.count(), 0);
    Ok(())
}

#[test]
fn restore_incompatible_columns_rejects_before_installation() -> Result<()> {
    // Arrange: the version metadata matches but a required column is absent.
    let repo = tempdir()?;
    let file = repo.path().join("bad-column.db");
    GraphStore::open(&file, "origin")?.commit(&mut Stats::default())?;
    Connection::open(&file)?
        .execute_batch("ALTER TABLE nodes RENAME COLUMN value_rev TO bad_rev")?;

    // Act: import the damaged schema.
    let result = transfer(repo.path(), &StateCommand::Restore { file });

    // Assert: leave the checkout free to start cold.
    assert!(result.is_err());
    assert!(!repo.path().join("weld-out/state/graph.db").exists());
    Ok(())
}
