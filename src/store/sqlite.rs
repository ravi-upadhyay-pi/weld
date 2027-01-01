use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashSet;
use std::sync::Arc;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use rusqlite::Connection;
use rusqlite::OptionalExtension;
use rusqlite::Result as RusqliteResult;
use rusqlite::params;
use rusqlite::params_from_iter;
use serde::Deserialize;
use serde::Serialize;

use crate::model::ActionResultValue;
use crate::model::ArtifactValue;
use crate::model::Baseline;
use crate::model::Digest;
use crate::model::Edge;
use crate::model::Key;
use crate::model::KeyKind;
use crate::model::NodeRecord;
use crate::model::NodeState;
use crate::model::RepoId;
use crate::model::TSetNode;
use crate::model::TreeManifest;
use crate::model::Value;
use crate::store::schema::SQL_CHUNK_SIZE;

const TAG_INLINE_VALUE: u8 = 0;
const TAG_ACTION_EXEC: u8 = 1;
const TAG_ARTIFACT_PROJECTION: u8 = 2;

#[derive(Serialize, Deserialize)]
enum StoredArtifactValue {
    File { digest: Digest, executable: bool },
    Directory { tree_digest: Digest },
}

#[derive(Serialize, Deserialize)]
struct StoredActionResult {
    action_digest: String,
    outputs: BTreeMap<String, StoredArtifactValue>,
    duration_ms: u64,
}

#[derive(Serialize)]
enum StoredArtifactValueRef<'a> {
    File {
        digest: &'a Digest,
        executable: bool,
    },
    Directory {
        tree_digest: &'a Digest,
    },
}

#[derive(Serialize)]
struct StoredActionResultRef<'a> {
    action_digest: &'a str,
    outputs: BTreeMap<&'a str, StoredArtifactValueRef<'a>>,
    duration_ms: u64,
}

pub(crate) struct RawNodeRow {
    pub(crate) node_id: i64,
    pub(crate) kind: KeyKind,
    pub(crate) state: NodeState,
    pub(crate) value_rev: u64,
    pub(crate) value_blob: Option<Vec<u8>>,
    pub(crate) error: Option<String>,
    pub(crate) updated_run_id: u64,
}

/// Reads all raw rows matching `kind` in one query so callers avoid N+1 `get_node` lookups.
pub(crate) fn read_nodes_by_kind(
    conn: &Connection,
    kind: KeyKind,
) -> Result<Vec<(Vec<u8>, RawNodeRow)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT node_id, key_blob, state, value_rev, value_blob, error_text, updated_run_id
         FROM nodes WHERE kind = ?1 ORDER BY key_blob",
    )?;
    let rows = stmt.query_map(params![kind.as_i64()], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, Vec<u8>>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, Option<Vec<u8>>>(4)?,
            r.get::<_, Option<String>>(5)?,
            r.get::<_, i64>(6)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (node_id, key_blob, state_raw, value_rev, value_blob, error, updated_run_id) = row?;
        out.push((
            key_blob,
            RawNodeRow {
                node_id,
                kind,
                state: NodeState::from_i64(state_raw).unwrap_or(NodeState::Suspect),
                value_rev: value_rev as u64,
                value_blob,
                error,
                updated_run_id: updated_run_id as u64,
            },
        ));
    }
    Ok(out)
}

/// Reads the raw serialized row for `key_blob` so callers can release the reader before decoding.
pub(crate) fn read_node_raw(conn: &Connection, key_blob: &[u8]) -> Result<Option<RawNodeRow>> {
    let mut stmt = conn.prepare_cached(
        "SELECT node_id, kind, state, value_rev, value_blob, error_text, updated_run_id
         FROM nodes WHERE key_blob = ?1",
    )?;
    let row = stmt
        .query_row(params![key_blob], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, Option<Vec<u8>>>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, i64>(6)?,
            ))
        })
        .optional()?;
    let Some((node_id, kind_raw, state_raw, value_rev, value_blob, error, updated_run_id)) = row
    else {
        return Ok(None);
    };
    Ok(Some(RawNodeRow {
        node_id,
        kind: KeyKind::from_i64(kind_raw).ok_or_else(|| {
            anyhow!(
                "unknown KeyKind {kind_raw} for '{}'",
                Key::display_encoded(key_blob)
            )
        })?,
        state: NodeState::from_i64(state_raw).unwrap_or(NodeState::Suspect),
        value_rev: value_rev as u64,
        value_blob,
        error,
        updated_run_id: updated_run_id as u64,
    }))
}

/// Decodes a persisted `value_blob`, hydrating normalized directory manifests via `lookup_tree`.
pub(crate) fn decode_value_blob(
    key_blob: &[u8],
    blob: &[u8],
    lookup_tree: &impl Fn(&str) -> Result<Option<Arc<TreeManifest>>>,
) -> Result<Arc<Value>> {
    let Some((&tag, payload)) = blob.split_first() else {
        bail!("empty value blob for '{}'", Key::display_encoded(key_blob));
    };
    let decoded = match tag {
        TAG_INLINE_VALUE => decode_payload::<Value>(payload, "node value", key_blob)?,
        TAG_ACTION_EXEC => {
            let stored: StoredActionResult = decode_payload(payload, "action result", key_blob)?;
            let mut outputs = BTreeMap::new();
            for (name, val) in stored.outputs {
                outputs.insert(name, hydrate_artifact_value(val, lookup_tree)?);
            }
            Value::ActionExec(ActionResultValue {
                action_digest: stored.action_digest,
                outputs,
                duration_ms: stored.duration_ms,
            })
        }
        TAG_ARTIFACT_PROJECTION => {
            let stored: StoredArtifactValue =
                decode_payload(payload, "artifact projection", key_blob)?;
            Value::ArtifactProjection(hydrate_artifact_value(stored, lookup_tree)?)
        }
        other => bail!(
            "unknown value blob tag {other} for '{}'",
            Key::display_encoded(key_blob)
        ),
    };
    Ok(Arc::new(decoded))
}

/// Reads only the persisted state for `key_blob` when a value blob is present.
pub(crate) fn read_node_state(conn: &Connection, key_blob: &[u8]) -> Result<Option<NodeState>> {
    let mut stmt = conn
        .prepare_cached("SELECT state FROM nodes WHERE key_blob = ?1 AND value_blob IS NOT NULL")?;
    let raw: Option<i64> = stmt.query_row(params![key_blob], |r| r.get(0)).optional()?;
    Ok(raw.map(|val| NodeState::from_i64(val).unwrap_or(NodeState::Suspect)))
}

/// Looks up the integer `node_id` assigned to `key_blob`.
pub(crate) fn read_node_id(conn: &Connection, key_blob: &[u8]) -> Result<Option<i64>> {
    let mut stmt = conn.prepare_cached("SELECT node_id FROM nodes WHERE key_blob = ?1")?;
    stmt.query_row(params![key_blob], |r| r.get(0))
        .optional()
        .map_err(Into::into)
}

/// Reads ordered forward edges (`node -> dep`) for `key_blob`.
pub(crate) fn read_forward_edges(conn: &Connection, key_blob: &[u8]) -> Result<Vec<Edge>> {
    let mut stmt = conn.prepare_cached(
        "SELECT d.key_blob, e.ordinal, e.observed_rev
         FROM edges e
         JOIN nodes owner ON owner.node_id = e.node_id
         JOIN nodes d ON d.node_id = e.dep_id
         WHERE owner.key_blob = ?1
         ORDER BY e.ordinal",
    )?;
    let rows = stmt.query_map(params![key_blob], |r| {
        Ok(Edge {
            dep_key: r.get(0)?,
            ordinal: r.get::<_, i64>(1)? as usize,
            observed_rev: r.get::<_, i64>(2)? as u64,
        })
    })?;
    Ok(rows.collect::<RusqliteResult<Vec<_>>>()?)
}

/// Reads immediate downstream dependents referencing any `dep_id` in `dep_ids`.
pub(crate) fn read_reverse_dependents(
    conn: &Connection,
    dep_ids: &[i64],
) -> Result<Vec<(i64, Vec<u8>)>> {
    let mut out = Vec::new();
    let mut seen = (dep_ids.len() > SQL_CHUNK_SIZE).then(HashSet::new);
    for chunk in dep_ids.chunks(SQL_CHUNK_SIZE) {
        let placeholders = sql_placeholders(chunk.len());
        let sql = format!(
            "SELECT DISTINCT n.node_id, n.key_blob
             FROM edges e
             JOIN nodes n ON n.node_id = e.node_id
             WHERE e.dep_id IN ({placeholders})"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(chunk.iter()), |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?))
        })?;
        for row in rows {
            let (node_id, key_blob) = row?;
            if seen.as_mut().is_none_or(|ids| ids.insert(node_id)) {
                out.push((node_id, key_blob));
            }
        }
    }
    Ok(out)
}

/// Queries all transitive downstream nodes of `seed_ids` via an indexed integer recursive CTE.
/// When `skip_persisted_suspect` is true, persisted-`Suspect` rows are omitted to avoid N+1 state reads.
pub(crate) fn read_downstream_suspect_candidates(
    conn: &Connection,
    seed_ids: &[i64],
    skip_persisted_suspect: bool,
) -> Result<Vec<(i64, Vec<u8>)>> {
    if seed_ids.is_empty() {
        return Ok(Vec::new());
    }
    let state_filter = i64::from(skip_persisted_suspect);
    let suspect_state = NodeState::Suspect.as_i64();
    if seed_ids.len() <= SQL_CHUNK_SIZE {
        let placeholders = sql_placeholders(seed_ids.len());
        let sql = format!(
            "WITH RECURSIVE downstream(id) AS (
                 SELECT e.node_id FROM edges e
                 WHERE e.dep_id IN ({placeholders})
                 UNION
                 SELECT e.node_id FROM edges e
                 JOIN downstream d ON e.dep_id = d.id
             )
             SELECT n.node_id, n.key_blob
             FROM downstream d
             JOIN nodes n ON n.node_id = d.id
             WHERE (? = 0 OR n.state != ?)"
        );
        let mut query = conn.prepare(&sql)?;
        let params = seed_ids
            .iter()
            .copied()
            .chain([state_filter, suspect_state]);
        let rows = query.query_map(params_from_iter(params), |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?))
        })?;
        return Ok(rows.collect::<RusqliteResult<Vec<_>>>()?);
    }
    conn.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS _suspect_seeds (seed_id INTEGER PRIMARY KEY);
         DELETE FROM _suspect_seeds;",
    )?;
    let result = (|| -> Result<Vec<(i64, Vec<u8>)>> {
        for chunk in seed_ids.chunks(SQL_CHUNK_SIZE) {
            let placeholders = sql_placeholders(chunk.len());
            let sql =
                format!("INSERT OR IGNORE INTO _suspect_seeds (seed_id) VALUES {placeholders}")
                    .replace('?', "(?)");
            conn.execute(&sql, params_from_iter(chunk.iter()))?;
        }
        let mut query = conn.prepare_cached(
            "WITH RECURSIVE downstream(id) AS (
                 SELECT e.node_id FROM edges e
                 JOIN _suspect_seeds s ON e.dep_id = s.seed_id
                 UNION
                 SELECT e.node_id FROM edges e
                 JOIN downstream d ON e.dep_id = d.id
             )
             SELECT n.node_id, n.key_blob
             FROM downstream d
             JOIN nodes n ON n.node_id = d.id
             WHERE (?1 = 0 OR n.state != ?2)",
        )?;
        let rows = query.query_map(params![state_filter, suspect_state], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?))
        })?;
        Ok(rows.collect::<RusqliteResult<Vec<_>>>()?)
    })();
    let _ = conn.execute_batch("DELETE FROM _suspect_seeds;");
    result
}

/// Lists all persisted node keys matching `kind`.
pub(crate) fn list_keys_by_kind(conn: &Connection, kind: KeyKind) -> Result<Vec<Vec<u8>>> {
    let mut stmt =
        conn.prepare_cached("SELECT key_blob FROM nodes WHERE kind = ?1 ORDER BY key_blob")?;
    let rows = stmt.query_map(params![kind.as_i64()], |r| r.get::<_, Vec<u8>>(0))?;
    Ok(rows.collect::<RusqliteResult<Vec<_>>>()?)
}

/// Upserts a node record into `nodes`, collecting normalized directory manifests into `manifests_out`.
pub(crate) fn upsert_node(
    conn: &Connection,
    record: &NodeRecord,
    manifests_out: &mut Vec<TreeManifest>,
) -> Result<i64> {
    let value_blob = record
        .value
        .as_deref()
        .map(|val| encode_value_blob(val, manifests_out))
        .transpose()?;
    let mut stmt = conn.prepare_cached(
        "INSERT INTO nodes (key_blob, kind, state, value_rev, value_blob, error_text, updated_run_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(key_blob) DO UPDATE SET
           kind = excluded.kind,
           state = excluded.state,
           value_rev = excluded.value_rev,
           value_blob = excluded.value_blob,
           error_text = excluded.error_text,
           updated_run_id = excluded.updated_run_id
         RETURNING node_id",
    )?;
    let node_id: i64 = stmt.query_row(
        params![
            &record.key,
            record.kind.as_i64(),
            record.state.as_i64(),
            record.value_rev as i64,
            value_blob,
            &record.error,
            record.updated_run_id as i64,
        ],
        |r| r.get(0),
    )?;
    Ok(node_id)
}

/// Updates only validity metadata for a node verified clean without rewriting blobs or edges.
pub(crate) fn promote_node_state(
    conn: &Connection,
    node_id: i64,
    updated_run_id: u64,
) -> Result<()> {
    let mut stmt = conn.prepare_cached(
        "UPDATE nodes SET state = ?1, error_text = NULL, updated_run_id = ?2 WHERE node_id = ?3",
    )?;
    stmt.execute(params![
        NodeState::Valid.as_i64(),
        updated_run_id as i64,
        node_id
    ])?;
    Ok(())
}

/// Replaces all forward edges owned by `node_id`.
pub(crate) fn replace_edges(
    conn: &Connection,
    node_id: i64,
    edges: &[Edge],
    resolve_id: &mut impl FnMut(&[u8]) -> Result<i64>,
) -> Result<()> {
    let mut delete_stmt = conn.prepare_cached("DELETE FROM edges WHERE node_id = ?1")?;
    delete_stmt.execute(params![node_id])?;
    let mut insert_stmt = conn.prepare_cached(
        "INSERT INTO edges (node_id, ordinal, dep_id, observed_rev) VALUES (?1, ?2, ?3, ?4)",
    )?;
    for edge in edges {
        let dep_id = resolve_id(&edge.dep_key)?;
        insert_stmt.execute(params![
            node_id,
            edge.ordinal as i64,
            dep_id,
            edge.observed_rev as i64,
        ])?;
    }
    Ok(())
}

/// Bulk-marks the provided `node_ids` as `Suspect` when not already `Suspect`.
pub(crate) fn mark_node_ids_suspect(conn: &Connection, node_ids: &[i64]) -> Result<u64> {
    let suspect_state = NodeState::Suspect.as_i64();
    let mut marked = 0u64;
    for chunk in node_ids.chunks(SQL_CHUNK_SIZE) {
        let placeholders = sql_placeholders(chunk.len());
        let sql =
            format!("UPDATE nodes SET state = ? WHERE state != ? AND node_id IN ({placeholders})");
        let params = [suspect_state, suspect_state]
            .into_iter()
            .chain(chunk.iter().copied());
        let changed = conn.execute(&sql, params_from_iter(params))?;
        marked += changed as u64;
    }
    Ok(marked)
}

/// Reads a normalized `TreeManifest` by its SHA-256 digest.
pub(crate) fn read_tree_manifest_raw(
    conn: &Connection,
    tree_sha256: &str,
) -> Result<Option<Vec<u8>>> {
    let mut stmt = conn.prepare_cached("SELECT data FROM tree_manifests WHERE tree_sha256 = ?1")?;
    stmt.query_row(params![tree_sha256], |r| r.get(0))
        .optional()
        .map_err(Into::into)
}

/// Persists a normalized `TreeManifest` once keyed by its SHA-256 digest.
pub(crate) fn upsert_tree_manifest(conn: &Connection, manifest: &TreeManifest) -> Result<()> {
    let data = postcard::to_allocvec(manifest).context("serialize tree manifest")?;
    let mut stmt = conn.prepare_cached(
        "INSERT OR IGNORE INTO tree_manifests (tree_sha256, data) VALUES (?1, ?2)",
    )?;
    stmt.execute(params![&manifest.tree_digest.sha256, data])?;
    Ok(())
}

/// Reads raw `postcard` bytes for a normalized `TSetNode`.
pub(crate) fn read_tset_node_raw(conn: &Connection, node_id: &str) -> Result<Option<Vec<u8>>> {
    let mut stmt = conn.prepare_cached("SELECT data FROM tset_nodes WHERE node_id = ?1")?;
    stmt.query_row(params![node_id], |r| r.get(0))
        .optional()
        .map_err(Into::into)
}

/// Persists a normalized `TSetNode` once keyed by its content-addressed ID.
pub(crate) fn upsert_tset_node(conn: &Connection, node_id: &str, node: &TSetNode) -> Result<()> {
    let data = postcard::to_allocvec(node).context("serialize tset node")?;
    let mut stmt =
        conn.prepare_cached("INSERT OR IGNORE INTO tset_nodes (node_id, data) VALUES (?1, ?2)")?;
    stmt.execute(params![node_id, data])?;
    Ok(())
}

/// Loads all per-repo baselines from `baselines`.
pub(crate) fn load_all_baselines(conn: &Connection) -> Result<BTreeMap<RepoId, Baseline>> {
    let mut stmt = conn.prepare_cached("SELECT repo_id, data FROM baselines")?;
    let rows = stmt.query_map([], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
    })?;
    let mut baselines = BTreeMap::new();
    for row in rows {
        let (repo_raw, bytes) = row?;
        let baseline: Baseline = postcard::from_bytes(&bytes)
            .with_context(|| format!("decode baseline for '{repo_raw}'"))?;
        baselines.insert(RepoId(repo_raw), baseline);
    }
    Ok(baselines)
}

/// Upserts a single repository baseline into `baselines`.
pub(crate) fn upsert_baseline(conn: &Connection, repo: &RepoId, baseline: &Baseline) -> Result<()> {
    let data = postcard::to_allocvec(baseline).context("serialize baseline")?;
    let mut stmt = conn.prepare_cached(
        "INSERT INTO baselines (repo_id, data) VALUES (?1, ?2)
         ON CONFLICT(repo_id) DO UPDATE SET data = excluded.data",
    )?;
    stmt.execute(params![repo.as_str(), data])?;
    Ok(())
}

/// Extracts referenced file blob, tree manifest, and action digests directly from a persisted row
/// without hydrating `tree_manifests`.
pub(crate) fn extract_artifact_refs_from_blob(
    key_blob: &[u8],
    blob: &[u8],
    blobs_out: &mut BTreeSet<String>,
    trees_out: &mut BTreeSet<String>,
    actions_out: &mut BTreeSet<String>,
) -> Result<()> {
    let Some((&tag, payload)) = blob.split_first() else {
        return Ok(());
    };
    match tag {
        TAG_ACTION_EXEC => {
            let stored: StoredActionResult =
                decode_payload(payload, "action result refs", key_blob)?;
            if !stored.action_digest.is_empty() {
                actions_out.insert(stored.action_digest);
            }
            for val in stored.outputs.into_values() {
                record_stored_artifact_ref(val, blobs_out, trees_out);
            }
        }
        TAG_ARTIFACT_PROJECTION => {
            let stored: StoredArtifactValue =
                decode_payload(payload, "artifact projection refs", key_blob)?;
            record_stored_artifact_ref(stored, blobs_out, trees_out);
        }
        _ => {}
    }
    Ok(())
}

pub(crate) fn sql_placeholders(count: usize) -> String {
    let mut out = String::with_capacity(count * 2);
    for idx in 0..count {
        if idx > 0 {
            out.push(',');
        }
        out.push('?');
    }
    out
}

fn decode_payload<'a, T: Deserialize<'a>>(
    payload: &'a [u8],
    label: &str,
    key_blob: &[u8],
) -> Result<T> {
    postcard::from_bytes(payload)
        .with_context(|| format!("decode {label} for '{}'", Key::display_encoded(key_blob)))
}

fn encode_value_blob(value: &Value, manifests_out: &mut Vec<TreeManifest>) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    match value {
        Value::ActionExec(res) => {
            out.push(TAG_ACTION_EXEC);
            let mut outputs = BTreeMap::new();
            for (name, val) in &res.outputs {
                outputs.insert(name.as_str(), dehydrate_artifact_value(val, manifests_out));
            }
            let stored = StoredActionResultRef {
                action_digest: &res.action_digest,
                outputs,
                duration_ms: res.duration_ms,
            };
            postcard::to_extend(&stored, out).map_err(Into::into)
        }
        Value::ArtifactProjection(val) => {
            out.push(TAG_ARTIFACT_PROJECTION);
            let stored = dehydrate_artifact_value(val, manifests_out);
            postcard::to_extend(&stored, out).map_err(Into::into)
        }
        other => {
            out.push(TAG_INLINE_VALUE);
            postcard::to_extend(other, out).map_err(Into::into)
        }
    }
}

fn dehydrate_artifact_value<'a>(
    value: &'a ArtifactValue,
    manifests_out: &mut Vec<TreeManifest>,
) -> StoredArtifactValueRef<'a> {
    match value {
        ArtifactValue::File { digest, executable } => StoredArtifactValueRef::File {
            digest,
            executable: *executable,
        },
        ArtifactValue::Directory { manifest } => {
            manifests_out.push(manifest.clone());
            StoredArtifactValueRef::Directory {
                tree_digest: &manifest.tree_digest,
            }
        }
    }
}

fn hydrate_artifact_value(
    stored: StoredArtifactValue,
    lookup_tree: &impl Fn(&str) -> Result<Option<Arc<TreeManifest>>>,
) -> Result<ArtifactValue> {
    match stored {
        StoredArtifactValue::File { digest, executable } => {
            Ok(ArtifactValue::File { digest, executable })
        }
        StoredArtifactValue::Directory { tree_digest } => {
            let manifest = lookup_tree(&tree_digest.sha256)?.ok_or_else(|| {
                anyhow!("missing normalized tree manifest '{}'", tree_digest.sha256)
            })?;
            Ok(ArtifactValue::Directory {
                manifest: manifest.as_ref().clone(),
            })
        }
    }
}

fn record_stored_artifact_ref(
    stored: StoredArtifactValue,
    blobs_out: &mut BTreeSet<String>,
    trees_out: &mut BTreeSet<String>,
) {
    match stored {
        StoredArtifactValue::File { digest, .. } => {
            blobs_out.insert(digest.sha256);
        }
        StoredArtifactValue::Directory { tree_digest } => {
            trees_out.insert(tree_digest.sha256);
        }
    }
}
