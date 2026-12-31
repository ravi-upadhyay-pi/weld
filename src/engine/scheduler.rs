use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use dashmap::DashMap;
use parking_lot::Condvar;
use parking_lot::Mutex;
use rayon::ThreadPool;
use rayon::ThreadPoolBuilder;

use crate::model::Edge;
use crate::model::Key;
use crate::model::NodeRecord;
use crate::model::NodeState;
use crate::model::Value;
use crate::model::format_cycle;
use crate::store::GraphStore;

/// Per-task active computation stack carried across parallel demands for cycle reporting.
#[derive(Debug, Clone, Default)]
pub struct CallStack {
    pub stack: Vec<String>,
    pub active: HashSet<String>,
}

impl CallStack {
    /// Returns a child call stack with `key` pushed onto the active path.
    pub fn push(&self, key: &str) -> Self {
        let mut next = self.clone();
        next.stack.push(key.to_string());
        next.active.insert(key.to_string());
        next
    }
}

/// Output produced by recomputing one graph node.
pub struct ComputedNode {
    pub value: Value,
    pub edges: Vec<Edge>,
}

/// Parallel demand-driven DAG scheduler with single-flight deduplication and exact DICE verification.
pub struct Scheduler {
    pool: ThreadPool,
    in_flight: DashMap<String, Arc<InFlightSlot>>,
    waiters: Mutex<HashMap<String, String>>,
}

struct InFlightSlot {
    result: Mutex<Option<Result<NodeRecord, String>>>,
    ready: Condvar,
}

impl Scheduler {
    /// Creates a scheduler backed by a bounded `rayon` pool with `jobs` worker threads.
    pub fn new(jobs: usize) -> Result<Self> {
        let threads = jobs.max(1);
        let pool = ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|idx| format!("weld-worker-{idx}"))
            .build()
            .map_err(|err| anyhow!("create worker pool: {err}"))?;
        Ok(Self {
            pool,
            in_flight: DashMap::new(),
            waiters: Mutex::new(HashMap::new()),
        })
    }

    /// Executes `work` inside the bounded worker pool.
    pub fn install<R: Send>(&self, work: impl FnOnce() -> R + Send) -> R {
        self.pool.install(work)
    }

    /// Evaluates independent `items` in parallel inside the bounded worker pool.
    pub fn map_parallel<T, R, F>(&self, items: Vec<T>, func: F) -> Vec<Result<R>>
    where
        T: Send,
        R: Send,
        F: Fn(T) -> Result<R> + Sync + Send,
    {
        if items.len() <= 1 {
            return items.into_iter().map(func).collect();
        }
        self.pool.install(|| {
            use rayon::prelude::*;
            items.into_par_iter().map(func).collect()
        })
    }

    /// Demands `key` with single-flight deduplication, cycle checking, and DICE verification.
    pub fn demand<F>(
        &self,
        store: &dyn GraphStore,
        key: &Key,
        stack: &CallStack,
        force_recompute: bool,
        compute: F,
    ) -> Result<NodeRecord>
    where
        F: FnOnce(&CallStack) -> Result<ComputedNode>,
    {
        let encoded = key.encode();
        if stack.active.contains(&encoded) {
            bail!(
                "dependency cycle detected: {}",
                format_cycle(&stack.stack, &encoded)
            );
        }
        let slot = match self.acquire_slot(&encoded, stack)? {
            SlotAcquire::Wait(existing) => return wait_for_slot(&existing, &encoded, self, stack),
            SlotAcquire::Own(created) => created,
        };
        let child_stack = stack.push(&encoded);
        let outcome =
            self.compute_with_dice(store, key, &encoded, &child_stack, force_recompute, compute);
        let mapped = outcome.map_err(|err| format!("{err:#}"));
        {
            let mut guard = slot.result.lock();
            *guard = Some(mapped.clone());
            slot.ready.notify_all();
        }
        self.in_flight.remove(&encoded);
        mapped.map_err(|msg| anyhow!("{msg}"))
    }

    /// Demands `key` without consulting persisted validity (used by `--rerun` or CAS recovery).
    pub fn recompute<F>(
        &self,
        store: &dyn GraphStore,
        key: &Key,
        stack: &CallStack,
        compute: F,
    ) -> Result<NodeRecord>
    where
        F: FnOnce(&CallStack) -> Result<ComputedNode>,
    {
        self.demand(store, key, stack, true, compute)
    }

    fn compute_with_dice<F>(
        &self,
        store: &dyn GraphStore,
        key: &Key,
        encoded: &str,
        child_stack: &CallStack,
        force_recompute: bool,
        compute: F,
    ) -> Result<NodeRecord>
    where
        F: FnOnce(&CallStack) -> Result<ComputedNode>,
    {
        let existing = store.get_node(encoded)?;
        if !force_recompute
            && let Some(record) = existing.as_ref()
            && record.state == NodeState::Valid
            && record.value.is_some()
        {
            return Ok(record.clone());
        }
        if !force_recompute
            && let Some(record) = existing.as_ref()
            && record.state == NodeState::Suspect
            && record.value.is_some()
        {
            // Verify recorded dependencies via callback? Callers verify upstream before invoking compute
            // when needed; here we keep Suspect verification inside `verify_suspect`.
            let _ = child_stack;
        }
        let computed = compute(child_stack)?;
        let value_rev = match existing
            .as_ref()
            .and_then(|prev| prev.value.as_ref().map(|val| (prev.value_rev, val)))
        {
            Some((prev_rev, prev_val)) if prev_val.semantic_eq(&computed.value) => prev_rev,
            _ => store.alloc_rev(),
        };
        let record = NodeRecord {
            key: encoded.to_string(),
            kind: key.kind().to_string(),
            state: NodeState::Valid,
            value_rev,
            value: Some(computed.value),
            error: None,
            updated_run_id: store.run_id(),
        };
        store.put_node(record.clone(), Some(computed.edges))?;
        Ok(record)
    }

    /// Verifies a `Suspect` node against its recorded forward edges, promoting if all upstream match.
    pub fn try_verify_suspect<F>(
        &self,
        store: &dyn GraphStore,
        record: &NodeRecord,
        stack: &CallStack,
        mut demand_dep: F,
    ) -> Result<Option<NodeRecord>>
    where
        F: FnMut(&Key, &CallStack) -> Result<NodeRecord>,
    {
        if record.state != NodeState::Suspect || record.value.is_none() {
            return Ok(None);
        }
        let edges = store.get_forward_edges(&record.key)?;
        for dep_edge in &edges {
            let dep_key = Key::decode(&dep_edge.dep_key)?;
            let dep_rec = demand_dep(&dep_key, stack)?;
            if dep_rec.value_rev > dep_edge.observed_rev {
                return Ok(None);
            }
        }
        let promoted = NodeRecord {
            state: NodeState::Valid,
            error: None,
            updated_run_id: store.run_id(),
            ..record.clone()
        };
        store.put_node(promoted.clone(), None)?;
        Ok(Some(promoted))
    }

    fn acquire_slot(&self, encoded: &str, stack: &CallStack) -> Result<SlotAcquire> {
        let mut waiters = self.waiters.lock();
        if let Some(existing) = self.in_flight.get(encoded) {
            if let Some(caller) = stack.stack.last() {
                if creates_wait_cycle(&waiters, encoded, caller) {
                    bail!(
                        "dependency cycle detected: {}",
                        format_cycle(&stack.stack, &encoded.to_string())
                    );
                }
                waiters.insert(caller.clone(), encoded.to_string());
            }
            return Ok(SlotAcquire::Wait(existing.clone()));
        }
        let created = Arc::new(InFlightSlot {
            result: Mutex::new(None),
            ready: Condvar::new(),
        });
        self.in_flight.insert(encoded.to_string(), created.clone());
        Ok(SlotAcquire::Own(created))
    }

    fn release_waiter(&self, stack: &CallStack) {
        if let Some(caller) = stack.stack.last() {
            self.waiters.lock().remove(caller);
        }
    }
}

/// Builds a forward edge entry pointing to `dep_record`.
pub fn make_edge(ordinal: usize, dep_record: &NodeRecord) -> Edge {
    Edge {
        dep_key: dep_record.key.clone(),
        ordinal,
        observed_rev: dep_record.value_rev,
    }
}

enum SlotAcquire {
    Own(Arc<InFlightSlot>),
    Wait(Arc<InFlightSlot>),
}

fn wait_for_slot(
    slot: &InFlightSlot,
    encoded: &str,
    scheduler: &Scheduler,
    stack: &CallStack,
) -> Result<NodeRecord> {
    let mut guard = slot.result.lock();
    while guard.is_none() {
        slot.ready.wait(&mut guard);
    }
    scheduler.release_waiter(stack);
    match guard.as_ref().expect("slot resolved") {
        Ok(record) => Ok(record.clone()),
        Err(msg) => bail!("upstream '{encoded}' failed: {msg}"),
    }
}

fn creates_wait_cycle(waiters: &HashMap<String, String>, start: &str, target: &str) -> bool {
    let mut cursor = start;
    let mut seen = HashSet::new();
    while seen.insert(cursor) {
        if cursor == target {
            return true;
        }
        let Some(next) = waiters.get(cursor) else {
            return false;
        };
        cursor = next.as_str();
    }
    false
}
