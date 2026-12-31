use std::collections::BTreeMap;

use anyhow::Context;
use anyhow::Result;
use rusqlite::Connection;
use rusqlite::OptionalExtension;
use rusqlite::Result as RusqliteResult;
use rusqlite::params;
use rusqlite::params_from_iter;

use crate::model::ActionResultValue;
use crate::model::Baseline;
use crate::model::Edge;
use crate::model::NodeRecord;
use crate::model::NodeState;
use crate::model::RepoId;
use crate::model::Value;
use crate::store::schema::SQL_CHUNK_SIZE;

struct StoredNodeRow {
    kind: String,
    state: String,
    value_rev: i64,
    value_json: Option<String>,
    error: Option<String>,
    updated_run_id: i64,
}

/// Loads a single node record by encoded key from `conn`.
pub(crate) fn read_node(conn: &Connection, key: &str) -> Result<Option<NodeRecord>> {
    let mut stmt = conn.prepare_cached(
        "SELECT kind, state, value_rev, value_json, error_text, updated_run_id
         FROM nodes WHERE node_key = ?1",
    )?;
    let row = stmt
        .query_row(params![key], |r| {
            Ok(StoredNodeRow {
                kind: r.get(0)?,
                state: r.get(1)?,
                value_rev: r.get(2)?,
                value_json: r.get(3)?,
                error: r.get(4)?,
                updated_run_id: r.get(5)?,
            })
        })
        .optional()?;
    let Some(row) = row else {
        return Ok(None);
    };
    let value = match row.value_json {
        Some(raw) => Some(
            serde_json::from_str::<Value>(&raw)
                .with_context(|| format!("decode node value for {key}"))?,
        ),
        None => None,
    };
    Ok(Some(NodeRecord {
        key: key.to_string(),
        kind: row.kind,
        state: NodeState::parse(&row.state).unwrap_or(NodeState::Suspect),
        value_rev: row.value_rev as u64,
        value,
        error: row.error,
        updated_run_id: row.updated_run_id as u64,
    }))
}

/// Reads only the persisted state column for `key`, avoiding full JSON deserialization.
pub(crate) fn read_node_state(conn: &Connection, key: &str) -> Result<Option<NodeState>> {
    let mut stmt = conn.prepare_cached("SELECT state FROM nodes WHERE node_key = ?1")?;
    let raw: Option<String> = stmt.query_row(params![key], |r| r.get(0)).optional()?;
    Ok(raw.map(|text| NodeState::parse(&text).unwrap_or(NodeState::Suspect)))
}

/// Reads ordered forward edges (`node_key -> dep_key`) for `node_key`.
pub(crate) fn read_forward_edges(conn: &Connection, node_key: &str) -> Result<Vec<Edge>> {
    let mut stmt = conn.prepare_cached(
        "SELECT dep_key, ordinal, observed_rev
         FROM edges WHERE node_key = ?1 ORDER BY ordinal",
    )?;
    let rows = stmt.query_map(params![node_key], |r| {
        Ok(Edge {
            dep_key: r.get(0)?,
            ordinal: r.get::<_, i64>(1)? as usize,
            observed_rev: r.get::<_, i64>(2)? as u64,
        })
    })?;
    Ok(rows.collect::<RusqliteResult<Vec<_>>>()?)
}

/// Reads immediate downstream dependents (`consumer_key`s) referencing any key in `dep_keys`.
pub(crate) fn read_reverse_dependents(
    conn: &Connection,
    dep_keys: &[String],
) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for chunk in dep_keys.chunks(SQL_CHUNK_SIZE) {
        let placeholders = sql_placeholders(chunk.len());
        let sql = format!("SELECT DISTINCT node_key FROM edges WHERE dep_key IN ({placeholders})");
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(chunk.iter()), |r| r.get::<_, String>(0))?;
        out.extend(rows.collect::<RusqliteResult<Vec<_>>>()?);
    }
    Ok(out)
}

/// Marks all transitive downstream nodes of `seed_keys` suspect via an indexed recursive CTE.
pub(crate) fn mark_downstream_suspect_cte(
    conn: &Connection,
    seed_keys: &[String],
) -> Result<Vec<String>> {
    if seed_keys.is_empty() {
        return Ok(Vec::new());
    }
    conn.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS _suspect_seeds (seed_key TEXT PRIMARY KEY);
         DELETE FROM _suspect_seeds;",
    )?;
    {
        let mut insert =
            conn.prepare_cached("INSERT OR IGNORE INTO _suspect_seeds (seed_key) VALUES (?1)")?;
        for key in seed_keys {
            insert.execute(params![key])?;
        }
    }
    let mut query = conn.prepare_cached(
        "WITH RECURSIVE downstream(key) AS (
             SELECT e.node_key FROM edges e
             JOIN _suspect_seeds s ON e.dep_key = s.seed_key
             UNION
             SELECT e.node_key FROM edges e
             JOIN downstream d ON e.dep_key = d.key
         )
         SELECT key FROM downstream",
    )?;
    let rows = query.query_map([], |r| r.get::<_, String>(0))?;
    Ok(rows.collect::<RusqliteResult<Vec<_>>>()?)
}

/// Lists all persisted node keys matching `kind`.
pub(crate) fn list_keys_by_kind(conn: &Connection, kind: &str) -> Result<Vec<String>> {
    let mut stmt =
        conn.prepare_cached("SELECT node_key FROM nodes WHERE kind = ?1 ORDER BY node_key")?;
    let rows = stmt.query_map(params![kind], |r| r.get::<_, String>(0))?;
    Ok(rows.collect::<RusqliteResult<Vec<_>>>()?)
}

/// Upserts a node record into `nodes`.
pub(crate) fn upsert_node(conn: &Connection, record: &NodeRecord) -> Result<()> {
    let value_json = record
        .value
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;
    let mut stmt = conn.prepare_cached(
        "INSERT INTO nodes (node_key, kind, state, value_rev, value_json, error_text, updated_run_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(node_key) DO UPDATE SET
           kind = excluded.kind,
           state = excluded.state,
           value_rev = excluded.value_rev,
           value_json = excluded.value_json,
           error_text = excluded.error_text,
           updated_run_id = excluded.updated_run_id",
    )?;
    stmt.execute(params![
        record.key,
        record.kind,
        record.state.as_str(),
        record.value_rev as i64,
        value_json,
        record.error,
        record.updated_run_id as i64,
    ])?;
    Ok(())
}

/// Replaces all forward edges owned by `node_key`.
pub(crate) fn replace_edges(conn: &Connection, node_key: &str, edges: &[Edge]) -> Result<()> {
    let mut delete_stmt = conn.prepare_cached("DELETE FROM edges WHERE node_key = ?1")?;
    delete_stmt.execute(params![node_key])?;
    let mut insert_stmt = conn.prepare_cached(
        "INSERT INTO edges (node_key, ordinal, dep_key, observed_rev) VALUES (?1, ?2, ?3, ?4)",
    )?;
    for edge in edges {
        insert_stmt.execute(params![
            node_key,
            edge.ordinal as i64,
            edge.dep_key,
            edge.observed_rev as i64,
        ])?;
    }
    Ok(())
}

/// Bulk-marks the provided `node_keys` as `suspect` when not already `suspect`.
pub(crate) fn mark_keys_suspect(conn: &Connection, node_keys: &[String]) -> Result<u64> {
    let mut marked = 0u64;
    for chunk in node_keys.chunks(SQL_CHUNK_SIZE) {
        let placeholders = sql_placeholders(chunk.len());
        let sql = format!(
            "UPDATE nodes SET state = 'suspect' WHERE state != 'suspect' AND node_key IN ({placeholders})"
        );
        let changed = conn.execute(&sql, params_from_iter(chunk.iter()))?;
        marked += changed as u64;
    }
    Ok(marked)
}

/// Loads all per-repo Git baselines from `repo_baselines`.
pub(crate) fn load_all_baselines(conn: &Connection) -> Result<BTreeMap<RepoId, Baseline>> {
    let mut stmt = conn.prepare_cached("SELECT repo_id, baseline_json FROM repo_baselines")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    let mut baselines = BTreeMap::new();
    for row in rows {
        let (repo_raw, json) = row?;
        if let Ok(baseline) = serde_json::from_str::<Baseline>(&json) {
            baselines.insert(RepoId(repo_raw), baseline);
        }
    }
    Ok(baselines)
}

/// Upserts a single repository baseline into `repo_baselines`.
pub(crate) fn upsert_baseline(conn: &Connection, repo: &RepoId, baseline: &Baseline) -> Result<()> {
    let mut stmt = conn.prepare_cached(
        "INSERT INTO repo_baselines (repo_id, baseline_json) VALUES (?1, ?2)
         ON CONFLICT(repo_id) DO UPDATE SET baseline_json = excluded.baseline_json",
    )?;
    stmt.execute(params![repo.as_str(), serde_json::to_string(baseline)?])?;
    Ok(())
}

/// Loads a cached `ActionResultValue` by action digest.
pub(crate) fn read_action_result(
    conn: &Connection,
    action_digest: &str,
) -> Result<Option<ActionResultValue>> {
    let mut stmt =
        conn.prepare_cached("SELECT result_json FROM action_results WHERE action_digest = ?1")?;
    let raw: Option<String> = stmt
        .query_row(params![action_digest], |r| r.get(0))
        .optional()?;
    Ok(raw.and_then(|json| serde_json::from_str(&json).ok()))
}

/// Upserts an `ActionResultValue` keyed strictly by `action_digest`.
pub(crate) fn upsert_action_result(
    conn: &Connection,
    action_digest: &str,
    result: &ActionResultValue,
) -> Result<()> {
    let mut stmt = conn.prepare_cached(
        "INSERT INTO action_results (action_digest, result_json) VALUES (?1, ?2)
         ON CONFLICT(action_digest) DO UPDATE SET result_json = excluded.result_json",
    )?;
    stmt.execute(params![action_digest, serde_json::to_string(result)?])?;
    Ok(())
}

fn sql_placeholders(count: usize) -> String {
    let mut out = String::with_capacity(count * 2);
    for idx in 0..count {
        if idx > 0 {
            out.push(',');
        }
        out.push('?');
    }
    out
}
