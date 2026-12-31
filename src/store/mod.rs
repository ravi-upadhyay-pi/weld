pub mod snapshot;
mod sqlite;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use anyhow::Context;
use anyhow::Result;
use dashmap::DashMap;
use parking_lot::Mutex;
use rusqlite::Connection;

use crate::model::ActionResultValue;
use crate::model::Baseline;
use crate::model::Edge;
use crate::model::Key;
use crate::model::NodeRecord;
use crate::model::NodeState;
use crate::model::RepoId;
use crate::model::Stats;
use crate::model::Value;
use crate::store::sqlite::list_keys_by_kind;
use crate::store::sqlite::lock_state;
use crate::store::sqlite::mark_downstream_suspect_cte;
use crate::store::sqlite::mark_keys_suspect;
use crate::store::sqlite::open_or_init_db;
use crate::store::sqlite::open_read_conn;
use crate::store::sqlite::open_write_conn;
use crate::store::sqlite::read_action_result;
use crate::store::sqlite::read_forward_edges;
use crate::store::sqlite::read_node;
use crate::store::sqlite::read_reverse_dependents;
use crate::store::sqlite::replace_edges;
use crate::store::sqlite::upsert_action_result;
use crate::store::sqlite::upsert_baseline;
use crate::store::sqlite::upsert_node;
use crate::store::sqlite::write_meta;

/// Boundary trait for reading, mutating, and committing the persisted dependency graph.
pub trait GraphStore: Send + Sync {
    fn run_id(&self) -> u64;
    fn is_cold_start(&self) -> bool;
    fn is_rehomed(&self) -> bool;
    fn get_node(&self, key: &str) -> Result<Option<NodeRecord>>;
    fn get_forward_edges(&self, node_key: &str) -> Result<Vec<Edge>>;
    fn list_keys_by_kind(&self, kind: &str) -> Result<Vec<String>>;
    fn alloc_rev(&self) -> u64;
    fn put_node(&self, record: NodeRecord, edges: Option<Vec<Edge>>) -> Result<()>;
    fn get_baseline(&self, repo: &RepoId) -> Option<Baseline>;
    fn set_baseline(&self, repo: RepoId, baseline: Baseline);
    fn list_baselines(&self) -> BTreeMap<RepoId, Baseline>;
    fn mark_downstream_suspect(&self, seed_keys: &[String]) -> Result<u64>;
    fn get_action_result(&self, action_digest: &str) -> Result<Option<ActionResultValue>>;
    fn put_action_result(&self, action_digest: &str, result: &ActionResultValue) -> Result<()>;
    fn update_observation_if_changed(
        &self,
        key: &Key,
        new_value: Value,
    ) -> Result<Option<NodeRecord>>;
    fn commit(&self) -> Result<bool>;
    fn apply_stats(&self, stats: &mut Stats);
}

#[derive(Default)]
struct StoreCounters {
    nodes_read: AtomicU64,
    nodes_written: AtomicU64,
    nodes_marked_suspect: AtomicU64,
    forward_edges_read: AtomicU64,
    reverse_edges_read: AtomicU64,
    checkpoint_written: AtomicBool,
}

/// Thread-safe dependency graph session buffering writes in a `DashMap` overlay.
/// Holds `graph.lock` only during open and final atomic `BEGIN IMMEDIATE ... COMMIT`.
pub struct GraphSession {
    db_path: PathBuf,
    state_dir: PathBuf,
    repo_root: String,
    run_id: u64,
    cold_start: bool,
    rehomed: bool,
    next_rev: AtomicU64,
    dirty: AtomicBool,
    reader: Mutex<Connection>,
    nodes: DashMap<String, NodeRecord>,
    dirty_node_keys: DashMap<String, ()>,
    edges: DashMap<String, Vec<Edge>>,
    dirty_edge_keys: DashMap<String, ()>,
    dirty_suspect_keys: DashMap<String, ()>,
    baselines: DashMap<RepoId, Baseline>,
    dirty_baselines: DashMap<RepoId, ()>,
    action_results: DashMap<String, ActionResultValue>,
    dirty_actions: DashMap<String, ()>,
    counters: StoreCounters,
}

impl GraphSession {
    /// Opens an existing compatible WAL graph or initializes a fresh schema, then releases `graph.lock`.
    pub fn open(db_path: &Path, repo_root: &str) -> Result<Self> {
        let state_dir = db_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let opened = {
            let _lock = lock_state(&state_dir)?;
            open_or_init_db(db_path, repo_root)?
        };
        let reader = open_read_conn(db_path)?;
        let baselines = DashMap::new();
        for (repo, baseline) in opened.baselines {
            baselines.insert(repo, baseline);
        }
        Ok(Self {
            db_path: db_path.to_path_buf(),
            state_dir,
            repo_root: repo_root.to_string(),
            run_id: opened.run_id,
            cold_start: opened.cold_start,
            rehomed: opened.rehomed,
            next_rev: AtomicU64::new(opened.next_rev),
            dirty: AtomicBool::new(opened.cold_start),
            reader: Mutex::new(reader),
            nodes: DashMap::new(),
            dirty_node_keys: DashMap::new(),
            edges: DashMap::new(),
            dirty_edge_keys: DashMap::new(),
            dirty_suspect_keys: DashMap::new(),
            baselines,
            dirty_baselines: DashMap::new(),
            action_results: DashMap::new(),
            dirty_actions: DashMap::new(),
            counters: StoreCounters::default(),
        })
    }

    fn collect_downstream_with_overlay(&self, seed_keys: &[String]) -> Result<HashSet<String>> {
        let mut overlay_reverse: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for entry in self.dirty_edge_keys.iter() {
            if let Some(edge_list) = self.edges.get(entry.key()) {
                for edge in edge_list.iter() {
                    overlay_reverse
                        .entry(edge.dep_key.clone())
                        .or_default()
                        .push(entry.key().clone());
                }
            }
        }
        let mut visited: HashSet<String> = seed_keys.iter().cloned().collect();
        let mut frontier: Vec<String> = visited.iter().cloned().collect();
        while !frontier.is_empty() {
            let db_deps = read_reverse_dependents(&self.reader.lock(), &frontier)?;
            let mut next = Vec::new();
            for dep in db_deps {
                if self.dirty_edge_keys.contains_key(&dep) {
                    continue;
                }
                self.counters
                    .reverse_edges_read
                    .fetch_add(1, Ordering::Relaxed);
                if visited.insert(dep.clone()) {
                    next.push(dep);
                }
            }
            for seed in &frontier {
                let Some(dependents) = overlay_reverse.get(seed) else {
                    continue;
                };
                for dep in dependents {
                    self.counters
                        .reverse_edges_read
                        .fetch_add(1, Ordering::Relaxed);
                    if visited.insert(dep.clone()) {
                        next.push(dep.clone());
                    }
                }
            }
            frontier = next;
        }
        Ok(visited)
    }

    fn mark_single_suspect(&self, key: &str) -> Result<bool> {
        let mut record = if let Some(cached) = self.nodes.get(key) {
            cached.clone()
        } else {
            let Some(loaded) = read_node(&self.reader.lock(), key)? else {
                return Ok(false);
            };
            loaded
        };
        if record.state == NodeState::Suspect {
            return Ok(false);
        }
        record.state = NodeState::Suspect;
        self.nodes.insert(key.to_string(), record);
        self.dirty_suspect_keys.insert(key.to_string(), ());
        Ok(true)
    }

    fn flush_to_db(&self, conn: &Connection) -> Result<()> {
        for entry in self.dirty_node_keys.iter() {
            if let Some(record) = self.nodes.get(entry.key()) {
                upsert_node(conn, &record)?;
            }
        }
        for entry in self.dirty_edge_keys.iter() {
            if let Some(edge_list) = self.edges.get(entry.key()) {
                replace_edges(conn, entry.key(), &edge_list)?;
            }
        }
        let suspect_keys: Vec<String> = self
            .dirty_suspect_keys
            .iter()
            .map(|entry| entry.key().clone())
            .collect();
        if !suspect_keys.is_empty() {
            mark_keys_suspect(conn, &suspect_keys)?;
        }
        for entry in self.dirty_baselines.iter() {
            if let Some(baseline) = self.baselines.get(entry.key()) {
                upsert_baseline(conn, entry.key(), &baseline)?;
            }
        }
        for entry in self.dirty_actions.iter() {
            if let Some(result) = self.action_results.get(entry.key()) {
                upsert_action_result(conn, entry.key(), &result)?;
            }
        }
        write_meta(conn, "repo_root", &self.repo_root)?;
        write_meta(
            conn,
            "next_rev",
            &self.next_rev.load(Ordering::Acquire).to_string(),
        )?;
        write_meta(conn, "next_run_id", &(self.run_id + 1).to_string())?;
        write_meta(conn, "checkpoint_complete", "1")?;
        Ok(())
    }

    fn clear_dirty(&self) {
        self.dirty_node_keys.clear();
        self.dirty_edge_keys.clear();
        self.dirty_suspect_keys.clear();
        self.dirty_baselines.clear();
        self.dirty_actions.clear();
        self.dirty.store(false, Ordering::Release);
    }
}

impl GraphStore for GraphSession {
    fn run_id(&self) -> u64 {
        self.run_id
    }

    fn is_cold_start(&self) -> bool {
        self.cold_start
    }

    fn is_rehomed(&self) -> bool {
        self.rehomed
    }

    fn get_node(&self, key: &str) -> Result<Option<NodeRecord>> {
        self.counters.nodes_read.fetch_add(1, Ordering::Relaxed);
        if let Some(cached) = self.nodes.get(key) {
            return Ok(Some(cached.clone()));
        }
        let loaded = read_node(&self.reader.lock(), key)?;
        if let Some(record) = &loaded {
            self.nodes.insert(key.to_string(), record.clone());
        }
        Ok(loaded)
    }

    fn get_forward_edges(&self, node_key: &str) -> Result<Vec<Edge>> {
        if let Some(cached) = self.edges.get(node_key) {
            self.counters
                .forward_edges_read
                .fetch_add(cached.len() as u64, Ordering::Relaxed);
            return Ok(cached.clone());
        }
        let loaded = read_forward_edges(&self.reader.lock(), node_key)?;
        self.counters
            .forward_edges_read
            .fetch_add(loaded.len() as u64, Ordering::Relaxed);
        self.edges.insert(node_key.to_string(), loaded.clone());
        Ok(loaded)
    }

    fn list_keys_by_kind(&self, kind: &str) -> Result<Vec<String>> {
        let mut keys: BTreeSet<String> = list_keys_by_kind(&self.reader.lock(), kind)?
            .into_iter()
            .collect();
        for entry in self.dirty_node_keys.iter() {
            if let Some(record) = self.nodes.get(entry.key())
                && record.kind == kind
            {
                keys.insert(entry.key().clone());
            }
        }
        self.counters
            .nodes_read
            .fetch_add(keys.len() as u64, Ordering::Relaxed);
        Ok(keys.into_iter().collect())
    }

    fn alloc_rev(&self) -> u64 {
        self.dirty.store(true, Ordering::Release);
        self.next_rev.fetch_add(1, Ordering::AcqRel)
    }

    fn put_node(&self, record: NodeRecord, edges: Option<Vec<Edge>>) -> Result<()> {
        let key = record.key.clone();
        self.nodes.insert(key.clone(), record);
        self.dirty_node_keys.insert(key.clone(), ());
        self.dirty_suspect_keys.remove(&key);
        if let Some(edge_list) = edges {
            self.edges.insert(key.clone(), edge_list);
            self.dirty_edge_keys.insert(key, ());
        }
        self.counters.nodes_written.fetch_add(1, Ordering::Relaxed);
        self.dirty.store(true, Ordering::Release);
        Ok(())
    }

    fn get_baseline(&self, repo: &RepoId) -> Option<Baseline> {
        self.baselines.get(repo).map(|entry| entry.clone())
    }

    fn set_baseline(&self, repo: RepoId, baseline: Baseline) {
        let unchanged = self
            .baselines
            .get(&repo)
            .is_some_and(|existing| *existing == baseline);
        if !unchanged {
            self.baselines.insert(repo.clone(), baseline);
            self.dirty_baselines.insert(repo, ());
            self.dirty.store(true, Ordering::Release);
        }
    }

    fn list_baselines(&self) -> BTreeMap<RepoId, Baseline> {
        self.baselines
            .iter()
            .map(|entry| (entry.key().clone(), entry.value().clone()))
            .collect()
    }

    fn mark_downstream_suspect(&self, seed_keys: &[String]) -> Result<u64> {
        if seed_keys.is_empty() {
            return Ok(0);
        }
        let affected = if self.dirty_edge_keys.is_empty() {
            let db_downstream = mark_downstream_suspect_cte(&self.reader.lock(), seed_keys)?;
            self.counters
                .reverse_edges_read
                .fetch_add(db_downstream.len() as u64, Ordering::Relaxed);
            db_downstream.into_iter().collect::<HashSet<String>>()
        } else {
            self.collect_downstream_with_overlay(seed_keys)?
        };
        let seed_set: HashSet<&str> = seed_keys.iter().map(String::as_str).collect();
        let mut marked = 0u64;
        for key in affected {
            if seed_set.contains(key.as_str()) {
                continue;
            }
            if self.mark_single_suspect(&key)? {
                marked += 1;
            }
        }
        self.counters
            .nodes_marked_suspect
            .fetch_add(marked, Ordering::Relaxed);
        if marked > 0 {
            self.dirty.store(true, Ordering::Release);
        }
        Ok(marked)
    }

    fn get_action_result(&self, action_digest: &str) -> Result<Option<ActionResultValue>> {
        if let Some(cached) = self.action_results.get(action_digest) {
            return Ok(Some(cached.clone()));
        }
        let loaded = read_action_result(&self.reader.lock(), action_digest)?;
        if let Some(result) = &loaded {
            self.action_results
                .insert(action_digest.to_string(), result.clone());
        }
        Ok(loaded)
    }

    fn put_action_result(&self, action_digest: &str, result: &ActionResultValue) -> Result<()> {
        self.action_results
            .insert(action_digest.to_string(), result.clone());
        self.dirty_actions.insert(action_digest.to_string(), ());
        self.dirty.store(true, Ordering::Release);
        Ok(())
    }

    fn update_observation_if_changed(
        &self,
        key: &Key,
        new_value: Value,
    ) -> Result<Option<NodeRecord>> {
        let encoded = key.encode();
        if let Some(existing) = self.get_node(&encoded)?
            && existing
                .value
                .as_ref()
                .is_some_and(|prev| prev.semantic_eq(&new_value))
        {
            if existing.state != NodeState::Valid {
                let restored = NodeRecord {
                    state: NodeState::Valid,
                    error: None,
                    updated_run_id: self.run_id,
                    ..existing
                };
                self.put_node(restored, Some(Vec::new()))?;
            }
            return Ok(None);
        }
        let record = NodeRecord {
            key: encoded,
            kind: key.kind().to_string(),
            state: NodeState::Valid,
            value_rev: self.alloc_rev(),
            value: Some(new_value),
            error: None,
            updated_run_id: self.run_id,
        };
        self.put_node(record.clone(), Some(Vec::new()))?;
        Ok(Some(record))
    }

    fn commit(&self) -> Result<bool> {
        if !self.dirty.load(Ordering::Acquire) {
            return Ok(false);
        }
        let _lock = lock_state(&self.state_dir)?;
        let conn = open_write_conn(&self.db_path)?;
        conn.execute_batch("BEGIN IMMEDIATE;")?;
        let flush = self.flush_to_db(&conn);
        if let Err(err) = flush {
            let _ = conn.execute_batch("ROLLBACK;");
            return Err(err);
        }
        conn.execute_batch("COMMIT;")
            .with_context(|| format!("commit graph {}", self.db_path.display()))?;
        self.clear_dirty();
        self.counters
            .checkpoint_written
            .store(true, Ordering::Relaxed);
        Ok(true)
    }

    fn apply_stats(&self, stats: &mut Stats) {
        stats.nodes_read += self.counters.nodes_read.load(Ordering::Relaxed);
        stats.nodes_written += self.counters.nodes_written.load(Ordering::Relaxed);
        stats.nodes_marked_suspect += self.counters.nodes_marked_suspect.load(Ordering::Relaxed);
        stats.forward_edges_read += self.counters.forward_edges_read.load(Ordering::Relaxed);
        stats.reverse_edges_read += self.counters.reverse_edges_read.load(Ordering::Relaxed);
        stats.checkpoint_written |= self.counters.checkpoint_written.load(Ordering::Relaxed);
    }
}

#[cfg(test)]
#[path = "../../tests/unit_store.rs"]
mod tests;
