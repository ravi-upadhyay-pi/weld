use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::path::Path;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use rusqlite::Connection;
use rusqlite::Result as RusqliteResult;
use rusqlite::params;
use rusqlite::params_from_iter;

use crate::model::ConfiguredLabel;
use crate::model::FileObservation;
use crate::model::Key;
use crate::model::KeyKind;
use crate::model::RepoId;
use crate::model::TSetNode;
use crate::model::TreeManifest;
use crate::model::Value;
use crate::store::schema::SQL_CHUNK_SIZE;
use crate::store::schema::has_compatible_schema;
use crate::store::schema::open_read_conn;
use crate::store::sqlite::decode_value_blob;
use crate::store::sqlite::extract_artifact_refs_from_blob;
use crate::store::sqlite::sql_placeholders;

/// Content-addressed blob, tree manifest, and action digests referenced by surviving graph nodes.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LiveCasRefs {
    pub blobs: BTreeSet<String>,
    pub trees: BTreeSet<String>,
    pub actions: BTreeSet<String>,
}

#[derive(Default)]
pub(crate) struct PruneOutcome {
    pub(crate) deleted_keys: Vec<Vec<u8>>,
    pub(crate) deleted_tree_shas: Vec<String>,
    pub(crate) deleted_tset_ids: Vec<String>,
    pub(crate) cas_refs: Option<LiveCasRefs>,
}

/// Computes live CAS references from `db_path`, returning empty refs if the DB does not exist yet.
pub fn collect_live_cas_refs_from_db(db_path: &Path) -> Result<LiveCasRefs> {
    with_compatible_read_conn(db_path, |conn| {
        let mut refs = collect_live_artifact_refs(conn)?;
        collect_tree_entry_blobs(conn, &refs.trees, &mut refs.blobs)?;
        collect_source_blobs(conn, None, &mut refs.blobs)?;
        Ok(refs)
    })
}

/// Computes frontier CAS references from `db_path`, returning empty refs if the DB does not exist yet.
pub fn collect_frontier_cas_refs_from_db(
    db_path: &Path,
    immutable_repos: &HashSet<RepoId>,
) -> Result<LiveCasRefs> {
    with_compatible_read_conn(db_path, |conn| {
        collect_frontier_cas_refs(conn, immutable_repos)
    })
}

/// Computes CAS references for the mutable workspace and its direct immutable boundary while
/// keeping `graph.db` intact. Subpath directory projections retain only the projected entry.
pub fn collect_frontier_cas_refs(
    conn: &Connection,
    immutable_repos: &HashSet<RepoId>,
) -> Result<LiveCasRefs> {
    let mut refs = LiveCasRefs::default();
    collect_source_blobs(conn, Some(immutable_repos), &mut refs.blobs)?;
    collect_mutable_action_refs(conn, immutable_repos, &mut refs)?;
    if !immutable_repos.is_empty() {
        let mut queue = collect_mutable_to_immutable_seeds(conn, immutable_repos)?;
        let mut visited = HashSet::new();
        let mut forwarding_cache: HashMap<ConfiguredLabel, HashMap<u32, bool>> = HashMap::new();
        while let Some(key_blob) = queue.pop_front() {
            if visited.contains(&key_blob) {
                continue;
            }
            visited.insert(key_blob.clone());
            let Ok(key) = Key::decode(&key_blob) else {
                continue;
            };
            let Some((node_id, value_blob)) = read_node_id_and_blob(conn, &key_blob)? else {
                continue;
            };
            if let Some(blob) = value_blob {
                extract_artifact_refs_from_blob(
                    &key_blob,
                    &blob,
                    &mut refs.blobs,
                    &mut refs.trees,
                    &mut refs.actions,
                )?;
            }
            match key {
                Key::ArtifactProjection {
                    owner,
                    action_idx,
                    sub_path,
                    ..
                } => {
                    if sub_path.is_empty() && immutable_repos.contains(&owner.target.repo) {
                        queue.push_back(Key::ActionExec { owner, action_idx }.encode());
                    }
                }
                Key::ActionExec { owner, action_idx } => {
                    if is_forwarding_action(conn, &owner, action_idx, &mut forwarding_cache)? {
                        enqueue_immutable_artifact_deps(
                            conn,
                            node_id,
                            immutable_repos,
                            &mut queue,
                        )?;
                    }
                }
                _ => {}
            }
        }
    }
    collect_tree_entry_blobs(conn, &refs.trees, &mut refs.blobs)?;
    Ok(refs)
}

/// Computes encoded keys for owned downstream nodes dropped when overwriting `old` with `new`.
pub fn collect_dropped_prune_seeds(key: &Key, old: &Value, new: &Value) -> Vec<Vec<u8>> {
    let old_owned = collect_owned_keys(key, old);
    if old_owned.is_empty() {
        return Vec::new();
    }
    let new_owned = collect_owned_keys(key, new);
    old_owned.difference(&new_owned).cloned().collect()
}

/// Returns encoded keys of all owned nodes currently declared by `(key, value)`.
pub(crate) fn collect_owned_keys(key: &Key, value: &Value) -> BTreeSet<Vec<u8>> {
    let mut out = BTreeSet::new();
    match (key, value) {
        (Key::BuildPackage { .. }, Value::BuildPackage { targets, .. }) => {
            for decl in targets.values() {
                out.insert(
                    Key::TargetDecl {
                        label: decl.label.clone(),
                    }
                    .encode(),
                );
            }
        }
        (Key::BzlModule { repo, path }, Value::BzlModule { export_digests, .. }) => {
            for symbol in export_digests.keys() {
                out.insert(
                    Key::BzlExport {
                        repo: repo.clone(),
                        path: path.clone(),
                        symbol: symbol.clone(),
                    }
                    .encode(),
                );
            }
        }
        (Key::MapDiscover { owner, map_name }, Value::MapDiscover(discover)) => {
            for item_id in discover.cases.keys() {
                out.insert(
                    Key::MapItem {
                        owner: owner.clone(),
                        map_name: map_name.clone(),
                        item_id: item_id.clone(),
                    }
                    .encode(),
                );
            }
        }
        (Key::TargetAnalysis { label }, Value::TargetAnalysis(analysis)) => {
            for action in &analysis.actions {
                out.insert(
                    Key::ActionExec {
                        owner: label.clone(),
                        action_idx: action.idx,
                    }
                    .encode(),
                );
            }
            for dynamic in &analysis.dynamics {
                out.insert(
                    Key::DynamicPlan {
                        owner: label.clone(),
                        dynamic_idx: dynamic.dynamic_idx,
                    }
                    .encode(),
                );
            }
            for map in &analysis.maps {
                out.insert(
                    Key::MapDiscover {
                        owner: label.clone(),
                        map_name: map.map_name.clone(),
                    }
                    .encode(),
                );
            }
        }
        (Key::DynamicPlan { owner, .. }, Value::DynamicPlan { actions }) => {
            for action in actions {
                out.insert(
                    Key::ActionExec {
                        owner: owner.clone(),
                        action_idx: action.idx,
                    }
                    .encode(),
                );
            }
        }
        (Key::RepoPackages { repo }, Value::RepoPackages { packages }) => {
            for pkg in packages {
                out.insert(
                    Key::BuildPackage {
                        repo: repo.clone(),
                        pkg: pkg.clone(),
                    }
                    .encode(),
                );
            }
        }
        (Key::ActionExec { owner, action_idx }, Value::ActionExec(result)) => {
            for output_short_path in result.outputs.keys() {
                out.insert(
                    Key::ArtifactProjection {
                        owner: owner.clone(),
                        action_idx: *action_idx,
                        output_short_path: output_short_path.clone(),
                        sub_path: String::new(),
                    }
                    .encode(),
                );
            }
        }
        _ => {}
    }
    out
}

/// Deletes `seeds` and their full transitive downstream closure inside an active transaction,
/// then cleans orphaned `tree_manifests` and `tset_nodes` only if at least one node was removed.
pub(crate) fn prune_dead_nodes_in_tx(
    conn: &Connection,
    seeds: &[Vec<u8>],
    collect_cas_refs: bool,
) -> Result<PruneOutcome> {
    if seeds.is_empty() {
        return Ok(PruneOutcome::default());
    }
    conn.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS _prune_seeds (key_blob BLOB PRIMARY KEY);
         DELETE FROM _prune_seeds;
         CREATE TEMP TABLE IF NOT EXISTS _dead_nodes (id INTEGER PRIMARY KEY, key_blob BLOB NOT NULL);
         DELETE FROM _dead_nodes;",
    )?;
    let expanded_seeds = expand_dropped_artifact_projections(conn, seeds)?;
    {
        let mut insert =
            conn.prepare_cached("INSERT OR IGNORE INTO _prune_seeds (key_blob) VALUES (?1)")?;
        for seed in seeds.iter().chain(&expanded_seeds) {
            insert.execute(params![seed])?;
        }
    }
    conn.execute_batch(
        "INSERT OR IGNORE INTO _dead_nodes (id, key_blob)
         WITH RECURSIVE dead(id) AS (
             SELECT n.node_id
             FROM nodes n
             JOIN _prune_seeds s ON n.key_blob = s.key_blob
             UNION
             SELECT e.node_id
             FROM edges e
             JOIN dead d ON e.dep_id = d.id
         )
         SELECT n.node_id, n.key_blob
         FROM dead d
         JOIN nodes n ON n.node_id = d.id;",
    )?;
    let deleted_keys = read_dead_keys(conn)?;
    if deleted_keys.is_empty() {
        conn.execute_batch("DELETE FROM _prune_seeds; DELETE FROM _dead_nodes;")?;
        return Ok(PruneOutcome::default());
    }
    conn.execute_batch(
        "DELETE FROM edges
         WHERE node_id IN (SELECT id FROM _dead_nodes)
            OR dep_id IN (SELECT id FROM _dead_nodes);
         DELETE FROM nodes WHERE node_id IN (SELECT id FROM _dead_nodes);
         DELETE FROM _prune_seeds;
         DELETE FROM _dead_nodes;",
    )?;
    let all_tree_shas = read_string_keys(conn, "SELECT tree_sha256 FROM tree_manifests")?;
    let mut cas_refs = if collect_cas_refs || !all_tree_shas.is_empty() {
        collect_live_artifact_refs(conn)?
    } else {
        LiveCasRefs::default()
    };
    let deleted_tree_shas = if all_tree_shas.is_empty() {
        Vec::new()
    } else {
        prune_orphaned_tree_manifests(conn, all_tree_shas, &cas_refs.trees)?
    };
    let deleted_tset_ids = prune_orphaned_tset_nodes(conn)?;
    let collected_cas = if collect_cas_refs {
        collect_tree_entry_blobs(conn, &cas_refs.trees, &mut cas_refs.blobs)?;
        collect_source_blobs(conn, None, &mut cas_refs.blobs)?;
        Some(cas_refs)
    } else {
        None
    };
    Ok(PruneOutcome {
        deleted_keys,
        deleted_tree_shas,
        deleted_tset_ids,
        cas_refs: collected_cas,
    })
}

fn with_compatible_read_conn(
    db_path: &Path,
    read: impl FnOnce(&Connection) -> Result<LiveCasRefs>,
) -> Result<LiveCasRefs> {
    if !db_path.is_file() {
        return Ok(LiveCasRefs::default());
    }
    let conn = open_read_conn(db_path)?;
    if !has_compatible_schema(&conn)? {
        bail!(
            "cannot prune unreferenced CAS entries: incompatible graph database at {}",
            db_path.display()
        );
    }
    read(&conn)
}

fn expand_dropped_artifact_projections(
    conn: &Connection,
    seeds: &[Vec<u8>],
) -> Result<Vec<Vec<u8>>> {
    let mut dropped_roots = HashSet::new();
    for seed in seeds {
        if let Ok(Key::ArtifactProjection {
            owner,
            action_idx,
            output_short_path,
            sub_path,
        }) = Key::decode(seed)
            && sub_path.is_empty()
        {
            dropped_roots.insert((owner, action_idx, output_short_path));
        }
    }
    if dropped_roots.is_empty() {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare_cached("SELECT key_blob FROM nodes WHERE kind = ?1")?;
    let mut rows = stmt.query(params![KeyKind::ArtifactProjection.as_i64()])?;
    let mut extra = Vec::new();
    while let Some(row) = rows.next()? {
        let key_blob = row.get_ref(0)?.as_blob()?;
        if let Ok(Key::ArtifactProjection {
            owner,
            action_idx,
            output_short_path,
            sub_path,
        }) = Key::decode(key_blob)
            && !sub_path.is_empty()
            && dropped_roots.contains(&(owner, action_idx, output_short_path))
        {
            extra.push(key_blob.to_vec());
        }
    }
    Ok(extra)
}

fn read_dead_keys(conn: &Connection) -> Result<Vec<Vec<u8>>> {
    let mut stmt = conn.prepare_cached("SELECT key_blob FROM _dead_nodes")?;
    let rows = stmt.query_map([], |row| row.get::<_, Vec<u8>>(0))?;
    Ok(rows.collect::<RusqliteResult<Vec<_>>>()?)
}

fn collect_live_artifact_refs(conn: &Connection) -> Result<LiveCasRefs> {
    let mut refs = LiveCasRefs::default();
    for_each_node_blob_by_kinds(
        conn,
        &[KeyKind::ActionExec, KeyKind::ArtifactProjection],
        |key_blob, blob| {
            extract_artifact_refs_from_blob(
                key_blob,
                blob,
                &mut refs.blobs,
                &mut refs.trees,
                &mut refs.actions,
            )
        },
    )?;
    Ok(refs)
}

fn collect_tree_entry_blobs(
    conn: &Connection,
    live_trees: &BTreeSet<String>,
    blobs_out: &mut BTreeSet<String>,
) -> Result<()> {
    if live_trees.is_empty() {
        return Ok(());
    }
    let shas: Vec<&str> = live_trees.iter().map(String::as_str).collect();
    for chunk in shas.chunks(SQL_CHUNK_SIZE) {
        let placeholders = sql_placeholders(chunk.len());
        let sql = format!(
            "SELECT tree_sha256, data FROM tree_manifests WHERE tree_sha256 IN ({placeholders})"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query(params_from_iter(chunk.iter().copied()))?;
        while let Some(row) = rows.next()? {
            let sha = row.get_ref(0)?.as_str()?;
            let manifest: TreeManifest = postcard::from_bytes(row.get_ref(1)?.as_blob()?)
                .with_context(|| format!("decode tree '{sha}'"))?;
            for entry in manifest.entries.iter() {
                if entry.symlink_target.is_none() {
                    blobs_out.insert(entry.digest.sha256.clone());
                }
            }
        }
    }
    Ok(())
}

fn collect_source_blobs(
    conn: &Connection,
    immutable_repos: Option<&HashSet<RepoId>>,
    blobs_out: &mut BTreeSet<String>,
) -> Result<()> {
    let filter_repos = immutable_repos.filter(|repos| !repos.is_empty());
    for_each_node_blob_by_kinds(conn, &[KeyKind::SourceFile], |key_blob, blob| {
        if let Some(repos) = filter_repos {
            let Ok(Key::SourceFile { repo, .. }) = Key::decode(key_blob) else {
                return Ok(());
            };
            if repos.contains(&repo) {
                return Ok(());
            }
        }
        let decoded = decode_value_blob(key_blob, blob, &|_| Ok(None))?;
        if let Value::SourceFile(FileObservation::File { sha256, .. }) = decoded.as_ref() {
            blobs_out.insert(sha256.clone());
        }
        Ok(())
    })
}

fn collect_mutable_action_refs(
    conn: &Connection,
    immutable_repos: &HashSet<RepoId>,
    refs: &mut LiveCasRefs,
) -> Result<()> {
    let skip_filter = immutable_repos.is_empty();
    for_each_node_blob_by_kinds(conn, &[KeyKind::ActionExec], |key_blob, blob| {
        if !skip_filter {
            let Ok(Key::ActionExec { owner, .. }) = Key::decode(key_blob) else {
                return Ok(());
            };
            if immutable_repos.contains(&owner.target.repo) {
                return Ok(());
            }
        }
        extract_artifact_refs_from_blob(
            key_blob,
            blob,
            &mut refs.blobs,
            &mut refs.trees,
            &mut refs.actions,
        )
    })
}

fn collect_mutable_to_immutable_seeds(
    conn: &Connection,
    immutable_repos: &HashSet<RepoId>,
) -> Result<VecDeque<Vec<u8>>> {
    let mut stmt = conn.prepare_cached(
        "SELECT owner.key_blob, dep.key_blob
         FROM edges e
         JOIN nodes owner ON owner.node_id = e.node_id
         JOIN nodes dep ON dep.node_id = e.dep_id
         WHERE owner.kind IN (?1, ?2, ?3, ?4, ?5)
           AND dep.kind IN (?6, ?7)",
    )?;
    let mut rows = stmt.query(params![
        KeyKind::ActionExec.as_i64(),
        KeyKind::TargetAnalysis.as_i64(),
        KeyKind::MapDiscover.as_i64(),
        KeyKind::DynamicPlan.as_i64(),
        KeyKind::MapItem.as_i64(),
        KeyKind::ActionExec.as_i64(),
        KeyKind::ArtifactProjection.as_i64(),
    ])?;
    let mut queue = VecDeque::new();
    while let Some(row) = rows.next()? {
        let owner_blob = row.get_ref(0)?.as_blob()?;
        let dep_blob = row.get_ref(1)?.as_blob()?;
        let (Ok(owner_key), Ok(dep_key)) = (Key::decode(owner_blob), Key::decode(dep_blob)) else {
            continue;
        };
        if key_repo(&owner_key).is_some_and(|repo| !immutable_repos.contains(repo))
            && key_repo(&dep_key).is_some_and(|repo| immutable_repos.contains(repo))
        {
            queue.push_back(dep_blob.to_vec());
        }
    }
    Ok(queue)
}

fn enqueue_immutable_artifact_deps(
    conn: &Connection,
    node_id: i64,
    immutable_repos: &HashSet<RepoId>,
    queue: &mut VecDeque<Vec<u8>>,
) -> Result<()> {
    let mut stmt = conn.prepare_cached(
        "SELECT dep.key_blob
         FROM edges e
         JOIN nodes dep ON dep.node_id = e.dep_id
         WHERE e.node_id = ?1
           AND dep.kind IN (?2, ?3)",
    )?;
    let mut rows = stmt.query(params![
        node_id,
        KeyKind::ActionExec.as_i64(),
        KeyKind::ArtifactProjection.as_i64(),
    ])?;
    while let Some(row) = rows.next()? {
        let dep_blob = row.get_ref(0)?.as_blob()?;
        if let Ok(dep_key) = Key::decode(dep_blob)
            && key_repo(&dep_key).is_some_and(|repo| immutable_repos.contains(repo))
        {
            queue.push_back(dep_blob.to_vec());
        }
    }
    Ok(())
}

fn is_forwarding_action(
    conn: &Connection,
    owner: &ConfiguredLabel,
    action_idx: u32,
    cache: &mut HashMap<ConfiguredLabel, HashMap<u32, bool>>,
) -> Result<bool> {
    if let Some(actions) = cache.get(owner) {
        return Ok(actions.get(&action_idx).copied().unwrap_or(false));
    }
    let mut actions_map = HashMap::new();
    let analysis_key = Key::TargetAnalysis {
        label: owner.clone(),
    }
    .encode();
    if let Some((_, Some(blob))) = read_node_id_and_blob(conn, &analysis_key)?
        && let Value::TargetAnalysis(analysis) =
            decode_value_blob(&analysis_key, &blob, &|_| Ok(None))?.as_ref()
    {
        for action in &analysis.actions {
            actions_map.insert(action.idx, action.kind.forwards_input_blobs());
        }
        for dynamic in &analysis.dynamics {
            let dyn_key = Key::DynamicPlan {
                owner: owner.clone(),
                dynamic_idx: dynamic.dynamic_idx,
            }
            .encode();
            if let Some((_, Some(dyn_blob))) = read_node_id_and_blob(conn, &dyn_key)?
                && let Value::DynamicPlan { actions } =
                    decode_value_blob(&dyn_key, &dyn_blob, &|_| Ok(None))?.as_ref()
            {
                for action in actions {
                    actions_map.insert(action.idx, action.kind.forwards_input_blobs());
                }
            }
        }
    }
    let result = actions_map.get(&action_idx).copied().unwrap_or(false);
    cache.insert(owner.clone(), actions_map);
    Ok(result)
}

fn read_node_id_and_blob(
    conn: &Connection,
    key_blob: &[u8],
) -> Result<Option<(i64, Option<Vec<u8>>)>> {
    let mut stmt =
        conn.prepare_cached("SELECT node_id, value_blob FROM nodes WHERE key_blob = ?1")?;
    let mut rows = stmt.query(params![key_blob])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    Ok(Some((row.get(0)?, row.get(1)?)))
}

fn key_repo(key: &Key) -> Option<&RepoId> {
    match key {
        Key::SourceFile { repo, .. } => Some(repo),
        Key::ActionExec { owner, .. }
        | Key::ArtifactProjection { owner, .. }
        | Key::MapDiscover { owner, .. }
        | Key::MapItem { owner, .. }
        | Key::DynamicPlan { owner, .. } => Some(&owner.target.repo),
        Key::TargetAnalysis { label } => Some(&label.target.repo),
        _ => None,
    }
}

fn prune_orphaned_tree_manifests(
    conn: &Connection,
    all_shas: Vec<String>,
    live_trees: &BTreeSet<String>,
) -> Result<Vec<String>> {
    let orphaned: Vec<String> = all_shas
        .into_iter()
        .filter(|sha| !live_trees.contains(sha))
        .collect();
    delete_by_string_key(conn, "tree_manifests", "tree_sha256", &orphaned)?;
    Ok(orphaned)
}

fn prune_orphaned_tset_nodes(conn: &Connection) -> Result<Vec<String>> {
    let all_nodes = read_all_tset_nodes(conn)?;
    if all_nodes.is_empty() {
        return Ok(Vec::new());
    }
    let mut frontier = collect_live_tset_roots(conn)?;
    let mut live_ids = BTreeSet::new();
    while let Some(node_id) = frontier.pop() {
        if live_ids.contains(&node_id) {
            continue;
        }
        if let Some(node) = all_nodes.get(&node_id) {
            for dep in &node.deps {
                if !live_ids.contains(dep) {
                    frontier.push(dep.clone());
                }
            }
            node.collect_nested_tset_ids(&mut frontier);
        }
        live_ids.insert(node_id);
    }
    let orphaned: Vec<String> = all_nodes
        .into_keys()
        .filter(|id| !live_ids.contains(id))
        .collect();
    delete_by_string_key(conn, "tset_nodes", "node_id", &orphaned)?;
    Ok(orphaned)
}

fn collect_live_tset_roots(conn: &Connection) -> Result<Vec<String>> {
    let mut roots = Vec::new();
    for_each_node_blob_by_kinds(
        conn,
        &[KeyKind::TargetAnalysis, KeyKind::DynamicPlan],
        |key_blob, blob| {
            let decoded = decode_value_blob(key_blob, blob, &|_| Ok(None))?;
            match decoded.as_ref() {
                Value::TargetAnalysis(analysis) => analysis.collect_tset_ids(&mut roots),
                Value::DynamicPlan { actions } => {
                    for action in actions {
                        action.kind.collect_tset_ids(&mut roots);
                    }
                }
                _ => {}
            }
            Ok(())
        },
    )?;
    Ok(roots)
}

fn read_all_tset_nodes(conn: &Connection) -> Result<BTreeMap<String, TSetNode>> {
    let mut stmt = conn.prepare_cached("SELECT node_id, data FROM tset_nodes")?;
    let mut rows = stmt.query([])?;
    let mut nodes = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let node_id = row.get_ref(0)?.as_str()?.to_string();
        let node: TSetNode = postcard::from_bytes(row.get_ref(1)?.as_blob()?)
            .with_context(|| format!("decode tset '{node_id}'"))?;
        nodes.insert(node_id, node);
    }
    Ok(nodes)
}

fn for_each_node_blob_by_kinds(
    conn: &Connection,
    kinds: &[KeyKind],
    mut on_row: impl FnMut(&[u8], &[u8]) -> Result<()>,
) -> Result<()> {
    let placeholders = sql_placeholders(kinds.len());
    let sql = format!(
        "SELECT key_blob, value_blob
         FROM nodes
         WHERE kind IN ({placeholders}) AND value_blob IS NOT NULL"
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(params_from_iter(kinds.iter().map(|kind| kind.as_i64())))?;
    while let Some(row) = rows.next()? {
        on_row(row.get_ref(0)?.as_blob()?, row.get_ref(1)?.as_blob()?)?;
    }
    Ok(())
}

fn read_string_keys(conn: &Connection, sql: &str) -> Result<Vec<String>> {
    let mut stmt = conn.prepare_cached(sql)?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    Ok(rows.collect::<RusqliteResult<Vec<_>>>()?)
}

fn delete_by_string_key(
    conn: &Connection,
    table: &str,
    column: &str,
    keys: &[String],
) -> Result<()> {
    for chunk in keys.chunks(SQL_CHUNK_SIZE) {
        let placeholders = sql_placeholders(chunk.len());
        let sql = format!("DELETE FROM {table} WHERE {column} IN ({placeholders})");
        conn.execute(&sql, params_from_iter(chunk.iter()))?;
    }
    Ok(())
}
