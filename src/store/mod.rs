mod pool;
mod prune;
mod schema;
pub mod snapshot;
mod sqlite;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::hash::Hash;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::thread;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use dashmap::DashMap;
use dashmap::DashSet;
use parking_lot::Mutex;
use parking_lot::RwLock;
use rusqlite::Connection;
use serde::de::DeserializeOwned;

use crate::fs_util::require_parent;
use crate::model::ArtifactValue;
use crate::model::Baseline;
use crate::model::DEFAULT_DAEMON_MAX_NODES;
use crate::model::Edge;
use crate::model::Key;
use crate::model::KeyKind;
use crate::model::NodeRecord;
use crate::model::NodeState;
use crate::model::RepoId;
use crate::model::Stats;
use crate::model::TSetNode;
use crate::model::TreeManifest;
use crate::model::Value;
use crate::store::pool::DbFingerprint;
use crate::store::pool::PooledReader;
use crate::store::pool::ReaderPool;
use crate::store::pool::read_db_fingerprint;
use crate::store::prune::PruneOutcome;
use crate::store::prune::collect_frontier_cas_refs;
use crate::store::prune::collect_owned_keys;
use crate::store::prune::prune_dead_nodes_in_tx;
use crate::store::schema::INCREMENTAL_VACUUM_PAGES;
use crate::store::schema::maybe_checkpoint_and_vacuum;
use crate::store::schema::open_or_init_db;
use crate::store::schema::open_read_conn;
use crate::store::schema::open_write_conn;
use crate::store::schema::read_meta_u64;
use crate::store::schema::write_meta;
use crate::store::sqlite::RawNodeRow;
use crate::store::sqlite::decode_value_blob;
use crate::store::sqlite::list_keys_by_kind;
use crate::store::sqlite::mark_node_ids_suspect;
use crate::store::sqlite::promote_node_state;
use crate::store::sqlite::read_downstream_suspect_candidates;
use crate::store::sqlite::read_forward_edges;
use crate::store::sqlite::read_node_id;
use crate::store::sqlite::read_node_raw;
use crate::store::sqlite::read_node_state;
use crate::store::sqlite::read_nodes_by_kind;
use crate::store::sqlite::read_reverse_dependents;
use crate::store::sqlite::read_tree_manifest_raw;
use crate::store::sqlite::read_tset_node_raw;
use crate::store::sqlite::replace_edges;
use crate::store::sqlite::upsert_baseline;
use crate::store::sqlite::upsert_node;
use crate::store::sqlite::upsert_tree_manifest;
use crate::store::sqlite::upsert_tset_node;

pub use crate::model::PersistencePolicy;
pub use crate::model::parse_persistence_policy;
pub use crate::store::prune::LiveCasRefs;
pub use crate::store::prune::collect_dropped_prune_seeds;
pub use crate::store::prune::collect_frontier_cas_refs as collect_frontier_cas_refs_conn;
pub use crate::store::prune::collect_frontier_cas_refs_from_db;
pub use crate::store::prune::collect_live_cas_refs_from_db;
pub(crate) use crate::store::schema::lock_state;

/// Boundary trait for reading, mutating, and committing the persisted dependency graph.
pub trait GraphStore: Send + Sync {
    fn run_id(&self) -> u64;
    fn is_cold_start(&self) -> bool;
    fn is_rehomed(&self) -> bool;
    fn set_max_cached_nodes(&self, max_nodes: usize);
    fn begin_run(&self) -> Result<(u64, bool)>;
    fn rollback_uncommitted(&self) -> Result<()>;
    fn get_node(&self, key: &[u8]) -> Result<Option<NodeRecord>>;
    fn get_node_state(&self, key: &[u8]) -> Result<Option<NodeState>>;
    fn get_forward_edges(&self, node_key: &[u8]) -> Result<Arc<[Edge]>>;
    fn list_keys_by_kind(&self, kind: KeyKind) -> Result<Vec<Vec<u8>>>;
    fn list_nodes_by_kind(&self, kind: KeyKind) -> Result<Vec<NodeRecord>>;
    fn alloc_rev(&self) -> u64;
    fn put_node(&self, record: NodeRecord, edges: Option<Arc<[Edge]>>) -> Result<()>;
    fn promote_node_valid(&self, key: &[u8], updated_run_id: u64) -> Result<()>;
    fn get_tree_manifest(&self, tree_sha256: &str) -> Result<Option<Arc<TreeManifest>>>;
    fn put_tree_manifest(&self, manifest: TreeManifest) -> Result<()>;
    fn get_tset_node(&self, node_id: &str) -> Result<Option<Arc<TSetNode>>>;
    fn put_tset_node(&self, node_id: String, node: TSetNode) -> Result<()>;
    fn get_baseline(&self, repo: &RepoId) -> Option<Baseline>;
    fn set_baseline(&self, repo: RepoId, baseline: Baseline);
    fn list_baselines(&self) -> BTreeMap<RepoId, Baseline>;
    fn mark_downstream_suspect(&self, seed_keys: &[Vec<u8>]) -> Result<u64>;
    fn mark_prune_seeds(&self, seeds: &[Vec<u8>]);
    fn update_observation_if_changed(
        &self,
        key: &Key,
        new_value: Value,
    ) -> Result<Option<NodeRecord>>;
    fn commit(&self) -> Result<bool>;
    fn commit_with_hook(&self, before_commit: &mut dyn FnMut() -> Result<()>) -> Result<bool>;
    fn commit_with_prune(
        &self,
        before_commit: &mut dyn FnMut() -> Result<()>,
        prune_cas: bool,
        on_prune_cas: &mut dyn FnMut(&LiveCasRefs) -> Result<()>,
    ) -> Result<bool>;
    fn with_frontier_cas_refs(
        &self,
        immutable_repos: &HashSet<RepoId>,
        on_refs: &mut dyn FnMut(&LiveCasRefs) -> Result<()>,
    ) -> Result<()>;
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

struct CachedEntry<T> {
    value: T,
    referenced: AtomicBool,
}

impl<T> CachedEntry<T> {
    fn new(value: T) -> Self {
        Self {
            value,
            referenced: AtomicBool::new(true),
        }
    }

    fn touch(&self) {
        if !self.referenced.load(Ordering::Relaxed) {
            self.referenced.store(true, Ordering::Relaxed);
        }
    }
}

/// Thread-safe dependency graph session buffering writes in a `DashMap` overlay.
/// Holds `graph.lock` only during open and final atomic `BEGIN IMMEDIATE ... COMMIT`.
pub struct GraphSession {
    db_path: PathBuf,
    state_dir: PathBuf,
    repo_root: String,
    run_id: AtomicU64,
    cold_start: AtomicBool,
    has_run: AtomicBool,
    rehomed: AtomicBool,
    next_rev: AtomicU64,
    dirty: AtomicBool,
    max_cached_nodes: AtomicUsize,
    // Serializes `commit()` against concurrent overlay mutations without blocking parallel workers.
    commit_lock: RwLock<()>,
    reader_pool: ReaderPool,
    monitor_conn: Mutex<Connection>,
    last_fingerprint: Mutex<DbFingerprint>,
    node_ids: DashMap<Vec<u8>, i64>,
    nodes: DashMap<Vec<u8>, CachedEntry<NodeRecord>>,
    dirty_node_keys: DashSet<Vec<u8>>,
    dirty_promoted_keys: DashMap<Vec<u8>, u64>,
    edges: DashMap<Vec<u8>, CachedEntry<Arc<[Edge]>>>,
    dirty_edge_keys: DashSet<Vec<u8>>,
    dirty_suspect_keys: DashSet<Vec<u8>>,
    pending_prune_seeds: DashSet<Vec<u8>>,
    tree_manifests: DashMap<String, CachedEntry<Arc<TreeManifest>>>,
    dirty_tree_manifests: DashSet<String>,
    tset_nodes: DashMap<String, CachedEntry<Arc<TSetNode>>>,
    dirty_tset_nodes: DashSet<String>,
    baselines: DashMap<RepoId, Baseline>,
    dirty_baselines: DashSet<RepoId>,
    counters: StoreCounters,
}

impl GraphSession {
    /// Opens an existing compatible WAL graph or initializes a fresh schema, then releases `graph.lock`.
    pub fn open(db_path: &Path, repo_root: &str) -> Result<Self> {
        let state_dir = require_parent(db_path)?.to_path_buf();
        let mut opened = {
            let _lock = lock_state(&state_dir)?;
            open_or_init_db(db_path, repo_root)?
        };
        let monitor_conn = opened
            .read_conn
            .take()
            .map_or_else(|| open_read_conn(db_path), Ok)?;
        let initial_fp = read_db_fingerprint(db_path, &monitor_conn)?;
        let pool_size = thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(4);
        let reader_pool = ReaderPool::new(db_path.to_path_buf(), pool_size);
        let baselines = DashMap::new();
        for (repo, baseline) in opened.baselines {
            baselines.insert(repo, baseline);
        }
        Ok(Self {
            db_path: db_path.to_path_buf(),
            state_dir,
            repo_root: repo_root.to_string(),
            run_id: AtomicU64::new(opened.run_id),
            cold_start: AtomicBool::new(opened.cold_start),
            has_run: AtomicBool::new(false),
            rehomed: AtomicBool::new(opened.rehomed),
            next_rev: AtomicU64::new(opened.next_rev),
            dirty: AtomicBool::new(opened.cold_start),
            max_cached_nodes: AtomicUsize::new(DEFAULT_DAEMON_MAX_NODES),
            commit_lock: RwLock::new(()),
            reader_pool,
            monitor_conn: Mutex::new(monitor_conn),
            last_fingerprint: Mutex::new(initial_fp),
            node_ids: DashMap::new(),
            nodes: DashMap::new(),
            dirty_node_keys: DashSet::new(),
            dirty_promoted_keys: DashMap::new(),
            edges: DashMap::new(),
            dirty_edge_keys: DashSet::new(),
            dirty_suspect_keys: DashSet::new(),
            pending_prune_seeds: DashSet::new(),
            tree_manifests: DashMap::new(),
            dirty_tree_manifests: DashSet::new(),
            tset_nodes: DashMap::new(),
            dirty_tset_nodes: DashSet::new(),
            baselines,
            dirty_baselines: DashSet::new(),
            counters: StoreCounters::default(),
        })
    }

    /// Starts a new logical run against the warm overlay, reloading if `graph.db` changed externally.
    /// Returns `(run_id, db_reloaded)`.
    pub fn begin_run(&self) -> Result<(u64, bool)> {
        let _guard = self.commit_lock.write();
        self.evict_clean_if_over_cap_locked();
        self.counters.nodes_read.store(0, Ordering::Relaxed);
        self.counters.nodes_written.store(0, Ordering::Relaxed);
        self.counters
            .nodes_marked_suspect
            .store(0, Ordering::Relaxed);
        self.counters.forward_edges_read.store(0, Ordering::Relaxed);
        self.counters.reverse_edges_read.store(0, Ordering::Relaxed);
        self.counters
            .checkpoint_written
            .store(false, Ordering::Relaxed);
        if !self.has_run.swap(true, Ordering::AcqRel) {
            return Ok((self.run_id.load(Ordering::Acquire), false));
        }
        if self.external_modification_detected() {
            let run_id = self.reload_from_disk_locked()?;
            return Ok((run_id, true));
        }
        self.cold_start.store(false, Ordering::Release);
        Ok((self.run_id.fetch_add(1, Ordering::AcqRel) + 1, false))
    }

    /// Discards any uncommitted overlay changes and reloads the committed database state.
    pub fn rollback_uncommitted(&self) -> Result<()> {
        let _guard = self.commit_lock.write();
        let _ = self.reload_from_disk_locked()?;
        Ok(())
    }

    /// Commits pending graph mutations while running `before_commit` inside the commit lock boundary.
    pub fn commit_with_hook<F>(&self, before_commit: F) -> Result<bool>
    where
        F: FnOnce() -> Result<()>,
    {
        self.commit_with_prune(before_commit, false, |_| Ok(()))
    }

    /// Commits pending graph mutations, prunes dropped dead subgraphs, and optionally invokes
    /// `on_prune_cas` with surviving CAS references while holding `commit_lock` and `graph.lock`.
    pub fn commit_with_prune<F, P>(
        &self,
        before_commit: F,
        prune_cas: bool,
        on_prune_cas: P,
    ) -> Result<bool>
    where
        F: FnOnce() -> Result<()>,
        P: FnOnce(&LiveCasRefs) -> Result<()>,
    {
        let _guard = self.commit_lock.write();
        if !self.dirty.load(Ordering::Acquire) {
            before_commit()?;
            self.evict_clean_if_over_cap_locked();
            return Ok(false);
        }
        let _lock = lock_state(&self.state_dir)?;
        if self.external_modification_detected() {
            self.reload_from_disk_under_lock()?;
            bail!(
                "graph {} was modified externally; reloaded state from disk",
                self.db_path.display()
            );
        }
        before_commit()?;
        let conn = open_write_conn(&self.db_path)?;
        conn.execute_batch("BEGIN IMMEDIATE;")?;
        let (outcome, pending_node_ids, next_rev) = match self.flush_to_db(&conn, prune_cas) {
            Ok(flushed) => flushed,
            Err(err) => {
                let _ = conn.execute_batch("ROLLBACK;");
                return Err(err);
            }
        };
        conn.execute_batch("COMMIT;")
            .with_context(|| format!("commit graph {}", self.db_path.display()))?;
        self.next_rev.fetch_max(next_rev, Ordering::AcqRel);
        for (key, node_id) in pending_node_ids {
            self.node_ids.insert(key, node_id);
        }
        if !outcome.deleted_keys.is_empty() {
            let _ = conn.execute_batch(&format!(
                "PRAGMA incremental_vacuum({INCREMENTAL_VACUUM_PAGES});"
            ));
            self.evict_pruned_overlay(&outcome);
        }
        self.clear_dirty();
        self.evict_clean_if_over_cap_locked();
        self.counters
            .checkpoint_written
            .store(true, Ordering::Relaxed);
        let checkpoint_result = maybe_checkpoint_and_vacuum(&conn, &self.db_path);
        // Refresh even if checkpoint/vacuum failed so a partial vacuum is not misread as external mutation.
        if let Ok(fingerprint) = self.refresh_monitor_fingerprint() {
            *self.last_fingerprint.lock() = fingerprint;
        }
        checkpoint_result?;
        if let Some(live_refs) = outcome.cas_refs.as_ref() {
            on_prune_cas(live_refs)?;
        }
        Ok(true)
    }

    /// Computes frontier CAS references while holding `commit_lock` and `graph.lock`.
    pub fn with_frontier_cas_refs<T>(
        &self,
        immutable_repos: &HashSet<RepoId>,
        on_refs: impl FnOnce(&LiveCasRefs) -> Result<T>,
    ) -> Result<T> {
        let _guard = self.commit_lock.write();
        let _lock = lock_state(&self.state_dir)?;
        let refs = if !self.db_path.is_file() {
            LiveCasRefs::default()
        } else {
            let conn = open_read_conn(&self.db_path)?;
            collect_frontier_cas_refs(&conn, immutable_repos)?
        };
        on_refs(&refs)
    }

    fn refresh_monitor_fingerprint(&self) -> Result<DbFingerprint> {
        let monitor = self.monitor_conn.lock();
        read_db_fingerprint(&self.db_path, &monitor)
    }

    fn external_modification_detected(&self) -> bool {
        let Ok(current) = self.refresh_monitor_fingerprint() else {
            return true;
        };
        let mut last = self.last_fingerprint.lock();
        let modified = *last != current;
        if !modified {
            *last = current;
        }
        modified
    }

    fn reload_from_disk_locked(&self) -> Result<u64> {
        let _lock = lock_state(&self.state_dir)?;
        self.reload_from_disk_under_lock()
    }

    fn reload_from_disk_under_lock(&self) -> Result<u64> {
        let mut opened = open_or_init_db(&self.db_path, &self.repo_root)?;
        self.reader_pool.reset();
        let fresh_monitor = opened
            .read_conn
            .take()
            .map_or_else(|| open_read_conn(&self.db_path), Ok)?;
        let fingerprint = read_db_fingerprint(&self.db_path, &fresh_monitor)?;
        *self.monitor_conn.lock() = fresh_monitor;
        *self.last_fingerprint.lock() = fingerprint;
        self.node_ids.clear();
        self.nodes.clear();
        self.edges.clear();
        self.tree_manifests.clear();
        self.tset_nodes.clear();
        self.baselines.clear();
        self.clear_dirty();
        for (repo, baseline) in opened.baselines {
            self.baselines.insert(repo, baseline);
        }
        self.run_id.store(opened.run_id, Ordering::Release);
        self.next_rev.store(opened.next_rev, Ordering::Release);
        self.cold_start.store(opened.cold_start, Ordering::Release);
        self.rehomed.store(opened.rehomed, Ordering::Release);
        self.dirty.store(opened.cold_start, Ordering::Release);
        Ok(opened.run_id)
    }

    fn get_node_unlocked(&self, key: &[u8]) -> Result<Option<NodeRecord>> {
        if let Some(cached) = self.nodes.get(key) {
            cached.touch();
            return Ok(Some(cached.value.clone()));
        }
        let raw = {
            let reader = self.reader_pool.checkout()?;
            read_node_raw(reader.conn(), key)?
        };
        let Some(row) = raw else {
            return Ok(None);
        };
        Ok(Some(self.cache_loaded_node(key.to_vec(), row)?))
    }

    fn cache_loaded_node(&self, key: Vec<u8>, row: RawNodeRow) -> Result<NodeRecord> {
        self.node_ids.insert(key.clone(), row.node_id);
        let value = row
            .value_blob
            .as_deref()
            .map(|blob| decode_value_blob(&key, blob, &|sha| self.get_tree_manifest_unlocked(sha)))
            .transpose()?;
        let loaded = NodeRecord {
            key: key.clone(),
            kind: row.kind,
            state: row.state,
            value_rev: row.value_rev,
            value,
            error: row.error,
            updated_run_id: row.updated_run_id,
        };
        let entry = self.nodes.entry(key).or_insert_with(|| {
            let mut record = loaded;
            if self.dirty_suspect_keys.contains(&record.key) {
                record.state = NodeState::Suspect;
            } else if let Some(run_id) = self.dirty_promoted_keys.get(&record.key) {
                record.state = NodeState::Valid;
                record.error = None;
                record.updated_run_id = *run_id;
            }
            CachedEntry::new(record)
        });
        entry.touch();
        Ok(entry.value.clone())
    }

    fn alloc_rev_unlocked(&self) -> u64 {
        self.dirty.store(true, Ordering::Release);
        self.next_rev.fetch_add(1, Ordering::AcqRel)
    }

    fn put_node_unlocked(&self, record: NodeRecord, edges: Option<Arc<[Edge]>>) {
        let key = record.key.clone();
        self.cache_embedded_manifests(&record);
        self.pending_prune_seeds.remove(&key);
        if !self.pending_prune_seeds.is_empty()
            && let Some(value) = record.value.as_deref()
            && let Ok(parsed_key) = Key::decode(&key)
        {
            for owned in collect_owned_keys(&parsed_key, value) {
                self.pending_prune_seeds.remove(&owned);
            }
        }
        self.nodes.insert(key.clone(), CachedEntry::new(record));
        self.dirty_node_keys.insert(key.clone());
        self.dirty_promoted_keys.remove(&key);
        self.dirty_suspect_keys.remove(&key);
        if let Some(edge_list) = edges {
            self.edges.insert(key.clone(), CachedEntry::new(edge_list));
            self.dirty_edge_keys.insert(key);
        }
        self.counters.nodes_written.fetch_add(1, Ordering::Relaxed);
        self.dirty.store(true, Ordering::Release);
    }

    fn promote_node_valid_unlocked(&self, key: &[u8], updated_run_id: u64) {
        // Record promotion before removing suspect so concurrent readers never observe neither set.
        if !self.dirty_node_keys.contains(key) {
            self.dirty_promoted_keys
                .insert(key.to_vec(), updated_run_id);
        }
        self.dirty_suspect_keys.remove(key);
        if let Some(mut cached) = self.nodes.get_mut(key) {
            cached.touch();
            cached.value.state = NodeState::Valid;
            cached.value.error = None;
            cached.value.updated_run_id = updated_run_id;
        }
        self.dirty.store(true, Ordering::Release);
    }

    fn cache_embedded_manifests(&self, record: &NodeRecord) {
        let Some(value) = record.value.as_deref() else {
            return;
        };
        match value {
            Value::ActionExec(res) => {
                for val in res.outputs.values() {
                    if let ArtifactValue::Directory { manifest } = val
                        && !self
                            .tree_manifests
                            .contains_key(&manifest.tree_digest.sha256)
                    {
                        self.cache_tree_manifest(manifest.clone());
                    }
                }
            }
            Value::ArtifactProjection(ArtifactValue::Directory { manifest }) => {
                if !self
                    .tree_manifests
                    .contains_key(&manifest.tree_digest.sha256)
                {
                    self.cache_tree_manifest(manifest.clone());
                }
            }
            _ => {}
        }
    }

    fn get_or_load_postcard<T: DeserializeOwned + Send + Sync + 'static>(
        &self,
        cache: &DashMap<String, CachedEntry<Arc<T>>>,
        key: &str,
        label: &str,
        read_raw: impl FnOnce(&Connection, &str) -> Result<Option<Vec<u8>>>,
    ) -> Result<Option<Arc<T>>> {
        if let Some(cached) = cache.get(key) {
            cached.touch();
            return Ok(Some(Arc::clone(&cached.value)));
        }
        let raw = {
            let reader = self.reader_pool.checkout()?;
            read_raw(reader.conn(), key)?
        };
        let Some(bytes) = raw else {
            return Ok(None);
        };
        let decoded: T =
            postcard::from_bytes(&bytes).with_context(|| format!("decode {label} '{key}'"))?;
        let entry = cache
            .entry(key.to_string())
            .or_insert_with(|| CachedEntry::new(Arc::new(decoded)));
        entry.touch();
        Ok(Some(Arc::clone(&entry.value)))
    }

    fn get_tree_manifest_unlocked(&self, tree_sha256: &str) -> Result<Option<Arc<TreeManifest>>> {
        self.get_or_load_postcard(
            &self.tree_manifests,
            tree_sha256,
            "tree",
            read_tree_manifest_raw,
        )
    }

    fn cache_tree_manifest(&self, manifest: TreeManifest) -> bool {
        let sha = manifest.tree_digest.sha256.clone();
        insert_cached_if_absent(
            &self.tree_manifests,
            &self.dirty_tree_manifests,
            sha,
            manifest,
        )
    }

    fn get_or_checkout<'r, 's>(
        &'s self,
        slot: &'r mut Option<PooledReader<'s>>,
    ) -> Result<&'r PooledReader<'s>> {
        if slot.is_none() {
            *slot = Some(self.reader_pool.checkout()?);
        }
        Ok(slot.as_ref().expect("reader checked out"))
    }

    fn lookup_node_id_with_reader<'s>(
        &'s self,
        key: &[u8],
        reader: &mut Option<PooledReader<'s>>,
    ) -> Result<Option<i64>> {
        if let Some(id) = self.node_ids.get(key) {
            return Ok(Some(*id));
        }
        let id = read_node_id(self.get_or_checkout(reader)?.conn(), key)?;
        if let Some(found) = id {
            self.node_ids.insert(key.to_vec(), found);
        }
        Ok(id)
    }

    fn snapshot_dirty_edges(&self) -> (HashSet<Vec<u8>>, HashMap<Vec<u8>, Vec<Vec<u8>>>) {
        let mut dirty_edge_snapshot = HashSet::new();
        let mut overlay_reverse: HashMap<Vec<u8>, Vec<Vec<u8>>> = HashMap::new();
        for entry in self.dirty_edge_keys.iter() {
            let key = entry.key().clone();
            if let Some(edge_list) = self.edges.get(&key) {
                for edge in edge_list.value.iter() {
                    overlay_reverse
                        .entry(edge.dep_key.clone())
                        .or_default()
                        .push(key.clone());
                }
            }
            dirty_edge_snapshot.insert(key);
        }
        (dirty_edge_snapshot, overlay_reverse)
    }

    fn mark_downstream_suspect_via_cte(
        &self,
        seed_keys: &[Vec<u8>],
        seed_set: &HashSet<&[u8]>,
    ) -> Result<u64> {
        let skip_persisted_suspect = self.dirty_promoted_keys.is_empty();
        let db_downstream = {
            let mut reader = None;
            let mut seed_ids = Vec::new();
            for key in seed_keys {
                if let Some(id) = self.lookup_node_id_with_reader(key, &mut reader)? {
                    seed_ids.push(id);
                }
            }
            if seed_ids.is_empty() {
                Vec::new()
            } else {
                read_downstream_suspect_candidates(
                    self.get_or_checkout(&mut reader)?.conn(),
                    &seed_ids,
                    skip_persisted_suspect,
                )?
            }
        };
        self.counters
            .reverse_edges_read
            .fetch_add(db_downstream.len() as u64, Ordering::Relaxed);
        let mut reader = None;
        let mut marked = 0u64;
        for (id, key) in db_downstream {
            self.node_ids.insert(key.clone(), id);
            if seed_set.contains(key.as_slice()) {
                continue;
            }
            if skip_persisted_suspect {
                // CTE already filters `state != Suspect AND value_blob IS NOT NULL`, avoiding N+1 `read_node_state` queries.
                if self.mark_known_non_suspect(&key) {
                    marked += 1;
                }
            } else if self.mark_single_suspect(&key, &mut reader)? {
                marked += 1;
            }
        }
        Ok(marked)
    }

    fn collect_downstream_with_overlay(
        &self,
        seed_keys: &[Vec<u8>],
        dirty_edge_snapshot: &HashSet<Vec<u8>>,
        overlay_reverse: &HashMap<Vec<u8>, Vec<Vec<u8>>>,
    ) -> Result<HashSet<Vec<u8>>> {
        let mut visited: HashSet<Vec<u8>> = seed_keys.iter().cloned().collect();
        let mut frontier: Vec<Vec<u8>> = visited.iter().cloned().collect();
        while !frontier.is_empty() {
            let db_deps = {
                let mut reader = None;
                let mut db_ids = Vec::new();
                for key in &frontier {
                    if let Some(id) = self.lookup_node_id_with_reader(key, &mut reader)? {
                        db_ids.push(id);
                    }
                }
                if db_ids.is_empty() {
                    Vec::new()
                } else {
                    read_reverse_dependents(self.get_or_checkout(&mut reader)?.conn(), &db_ids)?
                }
            };
            let mut next = Vec::new();
            for (dep_id, dep_key) in db_deps {
                self.node_ids.insert(dep_key.clone(), dep_id);
                if dirty_edge_snapshot.contains(&dep_key) {
                    continue;
                }
                self.counters
                    .reverse_edges_read
                    .fetch_add(1, Ordering::Relaxed);
                if visited.insert(dep_key.clone()) {
                    next.push(dep_key);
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

    fn mark_known_non_suspect(&self, key: &[u8]) -> bool {
        self.try_mark_cached_suspect(key)
            .unwrap_or_else(|| self.mark_suspect_in_overlay(key))
    }

    fn mark_single_suspect<'s>(
        &'s self,
        key: &[u8],
        reader: &mut Option<PooledReader<'s>>,
    ) -> Result<bool> {
        if let Some(marked) = self.try_mark_cached_suspect(key) {
            return Ok(marked);
        }
        if self.dirty_suspect_keys.contains(key) {
            return Ok(false);
        }
        let db_state = read_node_state(self.get_or_checkout(reader)?.conn(), key)?;
        if db_state.is_none()
            || (db_state == Some(NodeState::Suspect) && !self.dirty_promoted_keys.contains_key(key))
        {
            return Ok(false);
        }
        Ok(self.mark_suspect_in_overlay(key))
    }

    fn try_mark_cached_suspect(&self, key: &[u8]) -> Option<bool> {
        let mut cached = self.nodes.get_mut(key)?;
        cached.touch();
        if cached.value.state == NodeState::Suspect {
            return Some(false);
        }
        cached.value.state = NodeState::Suspect;
        self.dirty_promoted_keys.remove(key);
        self.dirty_suspect_keys.insert(key.to_vec());
        Some(true)
    }

    fn mark_suspect_in_overlay(&self, key: &[u8]) -> bool {
        self.dirty_promoted_keys.remove(key);
        let newly_marked = self.dirty_suspect_keys.insert(key.to_vec());
        if let Some(mut cached) = self.nodes.get_mut(key) {
            cached.touch();
            cached.value.state = NodeState::Suspect;
        }
        newly_marked
    }

    fn lookup_node_id_on_conn(
        &self,
        conn: &Connection,
        key: &[u8],
        pending_node_ids: &mut HashMap<Vec<u8>, i64>,
    ) -> Result<Option<i64>> {
        if let Some(id) = pending_node_ids.get(key) {
            return Ok(Some(*id));
        }
        if let Some(id) = self.node_ids.get(key) {
            return Ok(Some(*id));
        }
        let id = read_node_id(conn, key)?;
        if let Some(found) = id {
            pending_node_ids.insert(key.to_vec(), found);
        }
        Ok(id)
    }

    fn resolve_db_node_id(
        &self,
        conn: &Connection,
        key: &[u8],
        pending_node_ids: &mut HashMap<Vec<u8>, i64>,
    ) -> Result<i64> {
        self.lookup_node_id_on_conn(conn, key, pending_node_ids)?
            .ok_or_else(|| anyhow!("missing node_id for '{}'", Key::display_encoded(key)))
    }

    fn flush_to_db(
        &self,
        conn: &Connection,
        prune_cas: bool,
    ) -> Result<(PruneOutcome, HashMap<Vec<u8>, i64>, u64)> {
        let mut flushed_tree_shas = HashSet::new();
        for entry in self.dirty_tree_manifests.iter() {
            if let Some(manifest) = self.tree_manifests.get(entry.key()) {
                upsert_tree_manifest(conn, manifest.value.as_ref())?;
                flushed_tree_shas.insert(entry.key().clone());
            }
        }
        for entry in self.dirty_tset_nodes.iter() {
            if let Some(node) = self.tset_nodes.get(entry.key()) {
                upsert_tset_node(conn, entry.key(), node.value.as_ref())?;
            }
        }
        let mut pending_node_ids = HashMap::new();
        let mut embedded_manifests = Vec::new();
        for entry in self.dirty_node_keys.iter() {
            if let Some(record) = self.nodes.get(entry.key()) {
                let node_id = upsert_node(conn, &record.value, &mut embedded_manifests)?;
                pending_node_ids.insert(record.value.key.clone(), node_id);
            }
        }
        for manifest in embedded_manifests {
            if !flushed_tree_shas.contains(&manifest.tree_digest.sha256) {
                upsert_tree_manifest(conn, &manifest)?;
                flushed_tree_shas.insert(manifest.tree_digest.sha256);
            }
        }
        for entry in self.dirty_edge_keys.iter() {
            if let Some(edge_list) = self.edges.get(entry.key()) {
                let owner_id = self.resolve_db_node_id(conn, entry.key(), &mut pending_node_ids)?;
                replace_edges(conn, owner_id, &edge_list.value, &mut |dep_key| {
                    self.resolve_db_node_id(conn, dep_key, &mut pending_node_ids)
                })?;
            }
        }
        for entry in self.dirty_promoted_keys.iter() {
            if self.dirty_node_keys.contains(entry.key()) {
                continue;
            }
            if let Some(id) =
                self.lookup_node_id_on_conn(conn, entry.key(), &mut pending_node_ids)?
            {
                promote_node_state(conn, id, *entry.value())?;
            }
        }
        let mut suspect_ids = Vec::new();
        for entry in self.dirty_suspect_keys.iter() {
            let still_suspect = self
                .nodes
                .get(entry.key())
                .is_none_or(|record| record.value.state == NodeState::Suspect);
            if still_suspect
                && let Some(id) =
                    self.lookup_node_id_on_conn(conn, entry.key(), &mut pending_node_ids)?
            {
                suspect_ids.push(id);
            }
        }
        if !suspect_ids.is_empty() {
            mark_node_ids_suspect(conn, &suspect_ids)?;
        }
        for entry in self.dirty_baselines.iter() {
            if let Some(baseline) = self.baselines.get(entry.key()) {
                upsert_baseline(conn, entry.key(), &baseline)?;
            }
        }
        let seeds: Vec<Vec<u8>> = self
            .pending_prune_seeds
            .iter()
            .map(|entry| entry.key().clone())
            .collect();
        let prune_outcome = prune_dead_nodes_in_tx(conn, &seeds, prune_cas)?;
        let db_next_rev = read_meta_u64(conn, "next_rev")?.unwrap_or(1);
        let next_rev = db_next_rev.max(self.next_rev.load(Ordering::Acquire));
        let db_next_run_id = read_meta_u64(conn, "next_run_id")?.unwrap_or(1);
        let next_run_id = db_next_run_id.max(self.run_id.load(Ordering::Acquire) + 1);
        write_meta(conn, "repo_root", &self.repo_root)?;
        write_meta(conn, "next_rev", &next_rev.to_string())?;
        write_meta(conn, "next_run_id", &next_run_id.to_string())?;
        write_meta(conn, "checkpoint_complete", "1")?;
        Ok((prune_outcome, pending_node_ids, next_rev))
    }

    fn evict_pruned_overlay(&self, outcome: &PruneOutcome) {
        for key in &outcome.deleted_keys {
            self.nodes.remove(key);
            self.node_ids.remove(key);
            self.edges.remove(key);
        }
        for sha in &outcome.deleted_tree_shas {
            self.tree_manifests.remove(sha);
        }
        for node_id in &outcome.deleted_tset_ids {
            self.tset_nodes.remove(node_id);
        }
    }

    fn load_keys_by_kind_unlocked(&self, kind: KeyKind) -> Result<BTreeSet<Vec<u8>>> {
        let mut keys: BTreeSet<Vec<u8>> = {
            let reader = self.reader_pool.checkout()?;
            list_keys_by_kind(reader.conn(), kind)?
                .into_iter()
                .collect()
        };
        for entry in self.dirty_node_keys.iter() {
            if let Some(record) = self.nodes.get(entry.key())
                && record.value.kind == kind
            {
                keys.insert(entry.key().clone());
            }
        }
        self.counters
            .nodes_read
            .fetch_add(keys.len() as u64, Ordering::Relaxed);
        Ok(keys)
    }

    fn clear_dirty(&self) {
        self.dirty_node_keys.clear();
        self.dirty_promoted_keys.clear();
        self.dirty_edge_keys.clear();
        self.dirty_suspect_keys.clear();
        self.pending_prune_seeds.clear();
        self.dirty_tree_manifests.clear();
        self.dirty_tset_nodes.clear();
        self.dirty_baselines.clear();
        self.dirty.store(false, Ordering::Release);
    }

    fn is_node_pinned(&self, key: &[u8]) -> bool {
        self.dirty_node_keys.contains(key)
            || self.dirty_promoted_keys.contains_key(key)
            || self.dirty_suspect_keys.contains(key)
    }

    fn evict_clean_if_over_cap_locked(&self) {
        let max_nodes = self.max_cached_nodes.load(Ordering::Relaxed);
        if max_nodes == 0 {
            return;
        }
        let tree_cap = (max_nodes / 2).max(1024);
        let node_id_cap = max_nodes.saturating_mul(2);
        if self.nodes.len() <= max_nodes
            && self.edges.len() <= max_nodes
            && self.tree_manifests.len() <= tree_cap
            && self.tset_nodes.len() <= max_nodes
            && self.node_ids.len() <= node_id_cap
        {
            return;
        }
        evict_clock_map(&self.nodes, max_nodes, |key| self.is_node_pinned(key));
        self.evict_edges_locked(max_nodes);
        evict_clock_map(&self.tree_manifests, tree_cap, |key| {
            self.dirty_tree_manifests.contains(key)
        });
        evict_clock_map(&self.tset_nodes, max_nodes, |key| {
            self.dirty_tset_nodes.contains(key)
        });
        if self.node_ids.len() > node_id_cap {
            self.node_ids
                .retain(|key, _| self.nodes.contains_key(key) || self.is_node_pinned(key));
        }
    }

    fn evict_edges_locked(&self, max_nodes: usize) {
        if self.edges.len() <= max_nodes {
            return;
        }
        let target = max_nodes.saturating_mul(3) / 4;
        let mut to_evict = self.edges.len().saturating_sub(target);
        self.edges.retain(|key, _| {
            if to_evict == 0 || self.dirty_edge_keys.contains(key) || self.nodes.contains_key(key) {
                return true;
            }
            to_evict -= 1;
            false
        });
        evict_clock_to_target(&self.edges, target, |key| {
            self.dirty_edge_keys.contains(key)
        });
    }
}

fn insert_cached_if_absent<T: Send + Sync + 'static>(
    cache: &DashMap<String, CachedEntry<Arc<T>>>,
    dirty: &DashSet<String>,
    key: String,
    value: T,
) -> bool {
    if cache.contains_key(&key) {
        return false;
    }
    cache.insert(key.clone(), CachedEntry::new(Arc::new(value)));
    dirty.insert(key);
    true
}

fn evict_clock_map<K, V, F>(map: &DashMap<K, CachedEntry<V>>, cap: usize, is_pinned: F)
where
    K: Eq + Hash,
    F: Fn(&K) -> bool,
{
    if map.len() > cap {
        evict_clock_to_target(map, cap.saturating_mul(3) / 4, is_pinned);
    }
}

fn evict_clock_to_target<K, V, F>(map: &DashMap<K, CachedEntry<V>>, target: usize, is_pinned: F)
where
    K: Eq + Hash,
    F: Fn(&K) -> bool,
{
    let mut to_evict = map.len().saturating_sub(target);
    if to_evict == 0 {
        return;
    }
    map.retain(|key, entry| {
        if to_evict == 0 || is_pinned(key) {
            return true;
        }
        if entry.referenced.swap(false, Ordering::Relaxed) {
            return true;
        }
        to_evict -= 1;
        false
    });
    if to_evict == 0 {
        return;
    }
    map.retain(|key, _| {
        if to_evict == 0 || is_pinned(key) {
            return true;
        }
        to_evict -= 1;
        false
    });
}

impl GraphStore for GraphSession {
    fn run_id(&self) -> u64 {
        self.run_id.load(Ordering::Acquire)
    }

    fn is_cold_start(&self) -> bool {
        self.cold_start.load(Ordering::Acquire)
    }

    fn is_rehomed(&self) -> bool {
        self.rehomed.load(Ordering::Acquire)
    }

    fn set_max_cached_nodes(&self, max_nodes: usize) {
        self.max_cached_nodes.store(max_nodes, Ordering::Relaxed);
    }

    fn begin_run(&self) -> Result<(u64, bool)> {
        GraphSession::begin_run(self)
    }

    fn rollback_uncommitted(&self) -> Result<()> {
        GraphSession::rollback_uncommitted(self)
    }

    fn get_node(&self, key: &[u8]) -> Result<Option<NodeRecord>> {
        let _guard = self.commit_lock.read();
        self.counters.nodes_read.fetch_add(1, Ordering::Relaxed);
        self.get_node_unlocked(key)
    }

    fn get_node_state(&self, key: &[u8]) -> Result<Option<NodeState>> {
        let _guard = self.commit_lock.read();
        if let Some(cached) = self.nodes.get(key) {
            cached.touch();
            return Ok(cached.value.value.is_some().then_some(cached.value.state));
        }
        if self.dirty_suspect_keys.contains(key) {
            return Ok(Some(NodeState::Suspect));
        }
        let reader = self.reader_pool.checkout()?;
        let db_state = read_node_state(reader.conn(), key)?;
        if db_state.is_some() && self.dirty_promoted_keys.contains_key(key) {
            return Ok(Some(NodeState::Valid));
        }
        Ok(db_state)
    }

    fn get_forward_edges(&self, node_key: &[u8]) -> Result<Arc<[Edge]>> {
        let _guard = self.commit_lock.read();
        if let Some(cached) = self.edges.get(node_key) {
            cached.touch();
            self.counters
                .forward_edges_read
                .fetch_add(cached.value.len() as u64, Ordering::Relaxed);
            return Ok(Arc::clone(&cached.value));
        }
        let loaded: Arc<[Edge]> = {
            let reader = self.reader_pool.checkout()?;
            read_forward_edges(reader.conn(), node_key)?.into()
        };
        self.counters
            .forward_edges_read
            .fetch_add(loaded.len() as u64, Ordering::Relaxed);
        let entry = self
            .edges
            .entry(node_key.to_vec())
            .or_insert_with(|| CachedEntry::new(Arc::clone(&loaded)));
        entry.touch();
        Ok(Arc::clone(&entry.value))
    }

    fn list_keys_by_kind(&self, kind: KeyKind) -> Result<Vec<Vec<u8>>> {
        let _guard = self.commit_lock.read();
        Ok(self.load_keys_by_kind_unlocked(kind)?.into_iter().collect())
    }

    fn list_nodes_by_kind(&self, kind: KeyKind) -> Result<Vec<NodeRecord>> {
        let _guard = self.commit_lock.read();
        let rows = {
            let reader = self.reader_pool.checkout()?;
            read_nodes_by_kind(reader.conn(), kind)?
        };
        let mut by_key = BTreeMap::new();
        for (key, row) in rows {
            if let Some(cached) = self.nodes.get(&key) {
                cached.touch();
                by_key.insert(key, cached.value.clone());
                continue;
            }
            let record = self.cache_loaded_node(key.clone(), row)?;
            by_key.insert(key, record);
        }
        for entry in self.dirty_node_keys.iter() {
            if !by_key.contains_key(entry.key())
                && let Some(record) = self.nodes.get(entry.key())
                && record.value.kind == kind
            {
                by_key.insert(entry.key().clone(), record.value.clone());
            }
        }
        self.counters
            .nodes_read
            .fetch_add(by_key.len() as u64, Ordering::Relaxed);
        Ok(by_key.into_values().collect())
    }

    fn alloc_rev(&self) -> u64 {
        let _guard = self.commit_lock.read();
        self.alloc_rev_unlocked()
    }

    fn put_node(&self, record: NodeRecord, edges: Option<Arc<[Edge]>>) -> Result<()> {
        let _guard = self.commit_lock.read();
        self.put_node_unlocked(record, edges);
        Ok(())
    }

    fn promote_node_valid(&self, key: &[u8], updated_run_id: u64) -> Result<()> {
        let _guard = self.commit_lock.read();
        self.promote_node_valid_unlocked(key, updated_run_id);
        Ok(())
    }

    fn get_tree_manifest(&self, tree_sha256: &str) -> Result<Option<Arc<TreeManifest>>> {
        let _guard = self.commit_lock.read();
        self.get_tree_manifest_unlocked(tree_sha256)
    }

    fn put_tree_manifest(&self, manifest: TreeManifest) -> Result<()> {
        let _guard = self.commit_lock.read();
        if self.cache_tree_manifest(manifest) {
            self.dirty.store(true, Ordering::Release);
        }
        Ok(())
    }

    fn get_tset_node(&self, node_id: &str) -> Result<Option<Arc<TSetNode>>> {
        let _guard = self.commit_lock.read();
        self.get_or_load_postcard(&self.tset_nodes, node_id, "tset", read_tset_node_raw)
    }

    fn put_tset_node(&self, node_id: String, node: TSetNode) -> Result<()> {
        let _guard = self.commit_lock.read();
        if insert_cached_if_absent(&self.tset_nodes, &self.dirty_tset_nodes, node_id, node) {
            self.dirty.store(true, Ordering::Release);
        }
        Ok(())
    }

    fn get_baseline(&self, repo: &RepoId) -> Option<Baseline> {
        let _guard = self.commit_lock.read();
        self.baselines.get(repo).map(|entry| entry.clone())
    }

    fn set_baseline(&self, repo: RepoId, baseline: Baseline) {
        let _guard = self.commit_lock.read();
        let unchanged = self
            .baselines
            .get(&repo)
            .is_some_and(|existing| *existing == baseline);
        if !unchanged {
            self.baselines.insert(repo.clone(), baseline);
            self.dirty_baselines.insert(repo);
            self.dirty.store(true, Ordering::Release);
        }
    }

    fn list_baselines(&self) -> BTreeMap<RepoId, Baseline> {
        let _guard = self.commit_lock.read();
        self.baselines
            .iter()
            .map(|entry| (entry.key().clone(), entry.value().clone()))
            .collect()
    }

    fn mark_downstream_suspect(&self, seed_keys: &[Vec<u8>]) -> Result<u64> {
        if seed_keys.is_empty() {
            return Ok(0);
        }
        let _guard = self.commit_lock.read();
        let (dirty_edge_snapshot, overlay_reverse) = self.snapshot_dirty_edges();
        let seed_set: HashSet<&[u8]> = seed_keys.iter().map(Vec::as_slice).collect();
        let marked = if dirty_edge_snapshot.is_empty() {
            self.mark_downstream_suspect_via_cte(seed_keys, &seed_set)?
        } else {
            let affected = self.collect_downstream_with_overlay(
                seed_keys,
                &dirty_edge_snapshot,
                &overlay_reverse,
            )?;
            let mut reader = None;
            let mut count = 0u64;
            for key in affected {
                if !seed_set.contains(key.as_slice())
                    && self.mark_single_suspect(&key, &mut reader)?
                {
                    count += 1;
                }
            }
            count
        };
        self.counters
            .nodes_marked_suspect
            .fetch_add(marked, Ordering::Relaxed);
        if marked > 0 {
            self.dirty.store(true, Ordering::Release);
        }
        Ok(marked)
    }

    fn mark_prune_seeds(&self, seeds: &[Vec<u8>]) {
        if seeds.is_empty() {
            return;
        }
        let _guard = self.commit_lock.read();
        for seed in seeds {
            self.pending_prune_seeds.insert(seed.clone());
        }
        self.dirty.store(true, Ordering::Release);
    }

    fn update_observation_if_changed(
        &self,
        key: &Key,
        new_value: Value,
    ) -> Result<Option<NodeRecord>> {
        let _guard = self.commit_lock.read();
        let encoded = key.encode();
        self.counters.nodes_read.fetch_add(1, Ordering::Relaxed);
        let current_run_id = self.run_id.load(Ordering::Acquire);
        if let Some(existing) = self.get_node_unlocked(&encoded)?
            && existing
                .value
                .as_deref()
                .is_some_and(|prev| prev.semantic_eq(&new_value))
        {
            if existing.state != NodeState::Valid {
                self.promote_node_valid_unlocked(&encoded, current_run_id);
            }
            return Ok(None);
        }
        let record = NodeRecord {
            key: encoded,
            kind: key.kind_id(),
            state: NodeState::Valid,
            value_rev: self.alloc_rev_unlocked(),
            value: Some(Arc::new(new_value)),
            error: None,
            updated_run_id: current_run_id,
        };
        // Leaf observation nodes carry no forward edges; passing `None` keeps `dirty_edge_keys` empty so the SQLite CTE stays active.
        self.put_node_unlocked(record.clone(), None);
        Ok(Some(record))
    }

    fn commit(&self) -> Result<bool> {
        self.commit_with_hook(|| Ok(()))
    }

    fn commit_with_hook(&self, before_commit: &mut dyn FnMut() -> Result<()>) -> Result<bool> {
        GraphSession::commit_with_hook(self, || before_commit())
    }

    fn commit_with_prune(
        &self,
        before_commit: &mut dyn FnMut() -> Result<()>,
        prune_cas: bool,
        on_prune_cas: &mut dyn FnMut(&LiveCasRefs) -> Result<()>,
    ) -> Result<bool> {
        GraphSession::commit_with_prune(
            self,
            || before_commit(),
            prune_cas,
            |refs| on_prune_cas(refs),
        )
    }

    fn with_frontier_cas_refs(
        &self,
        immutable_repos: &HashSet<RepoId>,
        on_refs: &mut dyn FnMut(&LiveCasRefs) -> Result<()>,
    ) -> Result<()> {
        GraphSession::with_frontier_cas_refs(self, immutable_repos, |refs| on_refs(refs))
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
