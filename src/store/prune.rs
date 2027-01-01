use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use rusqlite::Connection;
use rusqlite::Result as RusqliteResult;
use rusqlite::params;
use rusqlite::params_from_iter;

use crate::model::ActionKind;
use crate::model::CmdArgPart;
use crate::model::CmdArgsSpec;
use crate::model::FileObservation;
use crate::model::Key;
use crate::model::KeyKind;
use crate::model::ProviderValue;
use crate::model::TSetNode;
use crate::model::TreeManifest;
use crate::model::Value;
use crate::model::WriteContent;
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

pub(crate) struct PruneOutcome {
    pub(crate) deleted_keys: Vec<Vec<u8>>,
    pub(crate) deleted_tree_shas: Vec<String>,
    pub(crate) deleted_tset_ids: Vec<String>,
    pub(crate) cas_refs: Option<LiveCasRefs>,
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
        return Ok(PruneOutcome::empty());
    }
    conn.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS _prune_seeds (key_blob BLOB PRIMARY KEY);
         DELETE FROM _prune_seeds;
         CREATE TEMP TABLE IF NOT EXISTS _dead_nodes (id INTEGER PRIMARY KEY, key_blob BLOB NOT NULL);
         DELETE FROM _dead_nodes;",
    )?;
    {
        let mut insert =
            conn.prepare_cached("INSERT OR IGNORE INTO _prune_seeds (key_blob) VALUES (?1)")?;
        for seed in seeds {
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
        return Ok(PruneOutcome::empty());
    }
    conn.execute_batch(
        "DELETE FROM edges
         WHERE node_id IN (SELECT id FROM _dead_nodes)
            OR dep_id IN (SELECT id FROM _dead_nodes);
         DELETE FROM nodes WHERE node_id IN (SELECT id FROM _dead_nodes);
         DELETE FROM _prune_seeds;
         DELETE FROM _dead_nodes;",
    )?;
    let mut cas_refs = collect_live_artifact_refs(conn)?;
    let deleted_tree_shas = prune_orphaned_tree_manifests(conn, &cas_refs.trees)?;
    let deleted_tset_ids = prune_orphaned_tset_nodes(conn)?;
    let collected_cas = if collect_cas_refs {
        collect_tree_entry_blobs(conn, &cas_refs.trees, &mut cas_refs.blobs)?;
        collect_live_source_blobs(conn, &mut cas_refs.blobs)?;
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

/// Computes live CAS references from `db_path`, returning empty refs if the DB does not exist yet.
pub fn collect_live_cas_refs_from_db(db_path: &Path) -> Result<LiveCasRefs> {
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
    collect_live_cas_refs_conn(&conn)
}

/// Computes all live CAS blob, tree manifest, and action digests referenced by surviving rows.
pub(crate) fn collect_live_cas_refs_conn(conn: &Connection) -> Result<LiveCasRefs> {
    let mut refs = collect_live_artifact_refs(conn)?;
    collect_tree_entry_blobs(conn, &refs.trees, &mut refs.blobs)?;
    collect_live_source_blobs(conn, &mut refs.blobs)?;
    Ok(refs)
}

impl PruneOutcome {
    fn empty() -> Self {
        Self {
            deleted_keys: Vec::new(),
            deleted_tree_shas: Vec::new(),
            deleted_tset_ids: Vec::new(),
            cas_refs: None,
        }
    }
}

fn read_dead_keys(conn: &Connection) -> Result<Vec<Vec<u8>>> {
    let mut stmt = conn.prepare_cached("SELECT key_blob FROM _dead_nodes")?;
    let rows = stmt.query_map([], |row| row.get::<_, Vec<u8>>(0))?;
    Ok(rows.collect::<RusqliteResult<Vec<_>>>()?)
}

fn collect_live_artifact_refs(conn: &Connection) -> Result<LiveCasRefs> {
    let mut refs = LiveCasRefs::default();
    let mut stmt = conn.prepare_cached(
        "SELECT key_blob, value_blob
         FROM nodes
         WHERE kind IN (?1, ?2) AND value_blob IS NOT NULL",
    )?;
    let rows = stmt.query_map(
        params![
            KeyKind::ActionExec.as_i64(),
            KeyKind::ArtifactProjection.as_i64()
        ],
        |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?)),
    )?;
    for row in rows {
        let (key_blob, blob) = row?;
        extract_artifact_refs_from_blob(
            &key_blob,
            &blob,
            &mut refs.blobs,
            &mut refs.trees,
            &mut refs.actions,
        )?;
    }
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
    let mut stmt = conn.prepare_cached("SELECT tree_sha256, data FROM tree_manifests")?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
    })?;
    for row in rows {
        let (sha, data) = row?;
        if !live_trees.contains(&sha) {
            continue;
        }
        let manifest: TreeManifest =
            postcard::from_bytes(&data).with_context(|| format!("decode tree '{sha}'"))?;
        for entry in manifest.entries.iter() {
            if entry.symlink_target.is_none() {
                blobs_out.insert(entry.digest.sha256.clone());
            }
        }
    }
    Ok(())
}

fn collect_live_source_blobs(conn: &Connection, blobs_out: &mut BTreeSet<String>) -> Result<()> {
    let mut stmt = conn.prepare_cached(
        "SELECT key_blob, value_blob
         FROM nodes
         WHERE kind = ?1 AND value_blob IS NOT NULL",
    )?;
    let rows = stmt.query_map(params![KeyKind::SourceFile.as_i64()], |row| {
        Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?))
    })?;
    for row in rows {
        let (key_blob, blob) = row?;
        let decoded = decode_value_blob(&key_blob, &blob, &|_| Ok(None))?;
        if let Value::SourceFile(FileObservation::File { sha256, .. }) = decoded.as_ref() {
            blobs_out.insert(sha256.clone());
        }
    }
    Ok(())
}

fn prune_orphaned_tree_manifests(
    conn: &Connection,
    live_trees: &BTreeSet<String>,
) -> Result<Vec<String>> {
    let all_shas = read_string_keys(conn, "SELECT tree_sha256 FROM tree_manifests")?;
    let orphaned: Vec<String> = all_shas
        .into_iter()
        .filter(|sha| !live_trees.contains(sha))
        .collect();
    delete_by_string_key(conn, "tree_manifests", "tree_sha256", &orphaned)?;
    Ok(orphaned)
}

fn prune_orphaned_tset_nodes(conn: &Connection) -> Result<Vec<String>> {
    let roots = collect_live_tset_roots(conn)?;
    let all_nodes = read_all_tset_nodes(conn)?;
    if all_nodes.is_empty() {
        return Ok(Vec::new());
    }
    let mut live_ids = BTreeSet::new();
    let mut frontier = roots;
    while let Some(node_id) = frontier.pop() {
        if !live_ids.insert(node_id.clone()) {
            continue;
        }
        let Some(node) = all_nodes.get(&node_id) else {
            continue;
        };
        for dep in &node.deps {
            if !live_ids.contains(dep) {
                frontier.push(dep.clone());
            }
        }
        if let Some(value) = node.value.as_deref() {
            collect_tset_ids_from_provider(value, &mut frontier);
        }
        for spec in node.args_projections.values() {
            collect_tset_ids_from_cmd_args(spec, &mut frontier);
        }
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
    let mut stmt = conn.prepare_cached(
        "SELECT key_blob, value_blob
         FROM nodes
         WHERE kind IN (?1, ?2) AND value_blob IS NOT NULL",
    )?;
    let rows = stmt.query_map(
        params![
            KeyKind::TargetAnalysis.as_i64(),
            KeyKind::DynamicPlan.as_i64()
        ],
        |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?)),
    )?;
    for row in rows {
        let (key_blob, blob) = row?;
        let decoded = decode_value_blob(&key_blob, &blob, &|_| Ok(None))?;
        collect_tset_ids_from_value(decoded.as_ref(), &mut roots);
    }
    Ok(roots)
}

fn collect_tset_ids_from_value(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::TargetAnalysis(analysis) => {
            for fields in analysis.providers.0.values() {
                for field_val in fields.values() {
                    collect_tset_ids_from_provider(field_val, out);
                }
            }
            for action in &analysis.actions {
                collect_tset_ids_from_action_kind(&action.kind, out);
            }
            for map in &analysis.maps {
                collect_tset_ids_from_cmd_args(&map.discover_cmd, out);
                collect_tset_ids_from_cmd_args(&map.run_cmd, out);
                for env_spec in map.env.values() {
                    collect_tset_ids_from_cmd_args(env_spec, out);
                }
            }
            for dynamic in &analysis.dynamics {
                for captured in dynamic.captured_args.values() {
                    collect_tset_ids_from_provider(captured, out);
                }
            }
        }
        Value::DynamicPlan { actions } => {
            for action in actions {
                collect_tset_ids_from_action_kind(&action.kind, out);
            }
        }
        _ => {}
    }
}

fn collect_tset_ids_from_action_kind(kind: &ActionKind, out: &mut Vec<String>) {
    match kind {
        ActionKind::Run { cmd, env, .. } => {
            collect_tset_ids_from_cmd_args(cmd, out);
            for env_spec in env.values() {
                collect_tset_ids_from_cmd_args(env_spec, out);
            }
        }
        ActionKind::Write {
            content: WriteContent::CmdArgs(spec),
            ..
        } => {
            collect_tset_ids_from_cmd_args(spec, out);
        }
        _ => {}
    }
}

fn collect_tset_ids_from_provider(value: &ProviderValue, out: &mut Vec<String>) {
    match value {
        ProviderValue::TSet(handle) => out.push(handle.root_id.clone()),
        ProviderValue::CmdArgs(spec) => collect_tset_ids_from_cmd_args(spec, out),
        ProviderValue::List(items) | ProviderValue::Tuple(items) => {
            for item in items {
                collect_tset_ids_from_provider(item, out);
            }
        }
        ProviderValue::Dict(map)
        | ProviderValue::Struct(map)
        | ProviderValue::Provider { fields: map, .. } => {
            for item in map.values() {
                collect_tset_ids_from_provider(item, out);
            }
        }
        _ => {}
    }
}

fn collect_tset_ids_from_cmd_args(spec: &CmdArgsSpec, out: &mut Vec<String>) {
    for part in &spec.parts {
        match part {
            CmdArgPart::Nested(nested) => collect_tset_ids_from_cmd_args(nested, out),
            CmdArgPart::TSetProjection { root_id, .. } => out.push(root_id.clone()),
            _ => {}
        }
    }
    for hidden in &spec.hidden_projections {
        out.push(hidden.root_id.clone());
    }
}

fn read_all_tset_nodes(conn: &Connection) -> Result<BTreeMap<String, TSetNode>> {
    let mut stmt = conn.prepare_cached("SELECT node_id, data FROM tset_nodes")?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
    })?;
    let mut nodes = BTreeMap::new();
    for row in rows {
        let (node_id, data) = row?;
        let node: TSetNode =
            postcard::from_bytes(&data).with_context(|| format!("decode tset '{node_id}'"))?;
        nodes.insert(node_id, node);
    }
    Ok(nodes)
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
