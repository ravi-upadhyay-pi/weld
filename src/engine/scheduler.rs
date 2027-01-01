use std::cell::Cell;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::thread;

use anyhow::Error;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use dashmap::DashMap;
use parking_lot::Condvar;
use parking_lot::Mutex;

use crate::engine::EvictionDigestChanged;
use crate::model::ActionFailure;
use crate::model::Edge;
use crate::model::Key;
use crate::model::NodeRecord;
use crate::model::NodeState;
use crate::model::Value;
use crate::model::format_cycle;
use crate::store::GraphStore;
use crate::store::collect_dropped_prune_seeds;

/// Per-task active computation stack carried across parallel demands for cycle reporting.
#[derive(Debug, Clone, Default)]
pub struct CallStack {
    pub stack: Vec<Vec<u8>>,
    pub active: HashSet<Vec<u8>>,
}

impl CallStack {
    /// Returns a derived call stack with `key` pushed onto the active path.
    pub fn push(&self, key: &[u8]) -> Self {
        let mut next = self.clone();
        next.stack.push(key.to_vec());
        next.active.insert(key.to_vec());
        next
    }
}

/// Outcome describing whether `demand_verified` reused a node, cut off early, or changed its revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DemandStatus {
    Reused,
    RecomputedCutoff,
    RecomputedChanged,
}

/// Output produced by recomputing one graph node.
pub struct ComputedNode {
    pub value: Value,
    pub edges: Vec<Edge>,
}

thread_local! {
    static IN_WORKER: Cell<bool> = const { Cell::new(false) };
}

struct WorkerFlagGuard {
    prev: bool,
}

impl WorkerFlagGuard {
    fn enter() -> Self {
        Self {
            prev: IN_WORKER.replace(true),
        }
    }
}

impl Drop for WorkerFlagGuard {
    fn drop(&mut self) {
        IN_WORKER.set(self.prev);
    }
}

/// Parallel demand-driven DAG scheduler with single-flight deduplication and exact DICE verification.
pub struct Scheduler {
    jobs: usize,
    active_workers: AtomicUsize,
    in_flight: DashMap<Vec<u8>, Arc<InFlightSlot>>,
    wait_graph: Mutex<HashMap<Vec<u8>, HashMap<Vec<u8>, usize>>>,
}

struct WorkerPermit<'a> {
    scheduler: &'a Scheduler,
    count: usize,
}

impl<'a> WorkerPermit<'a> {
    fn take_one(&mut self) -> Self {
        self.count -= 1;
        Self {
            scheduler: self.scheduler,
            count: 1,
        }
    }
}

impl Drop for WorkerPermit<'_> {
    fn drop(&mut self) {
        if self.count > 0 {
            self.scheduler
                .active_workers
                .fetch_sub(self.count, Ordering::AcqRel);
        }
    }
}

/// Owned single-flight slot guard; publishes an error and wakes waiters if dropped before completing.
pub struct InFlightGuard<'a> {
    scheduler: &'a Scheduler,
    key: Vec<u8>,
    caller: Option<Vec<u8>>,
    slot: Arc<InFlightSlot>,
    completed: bool,
}

/// Result of attempting to claim ownership of a single-flight key.
pub enum SlotAcquire<'a> {
    Own(InFlightGuard<'a>),
    Wait(Arc<InFlightSlot>, Option<Vec<u8>>),
}

/// Structured single-flight failure preserving typed recovery and action failures across waiters.
#[derive(Debug, Clone)]
pub enum SlotError {
    EvictionDigestChanged(EvictionDigestChanged),
    ActionFailure(ActionFailure),
    Other(String),
}

impl SlotError {
    /// Converts an `anyhow::Error` while preserving typed errors structurally.
    pub fn from_anyhow(err: &Error) -> Self {
        if let Some(changed) = err.downcast_ref::<EvictionDigestChanged>() {
            return Self::EvictionDigestChanged(changed.clone());
        }
        if let Some(failure) = err.downcast_ref::<ActionFailure>() {
            return Self::ActionFailure(failure.clone());
        }
        Self::Other(format!("{err:#}"))
    }

    /// Reconstructs an `anyhow::Error` for a waiter blocked on `encoded`.
    pub fn into_anyhow(self, encoded: &[u8]) -> Error {
        match self {
            Self::EvictionDigestChanged(changed) => changed.into(),
            Self::ActionFailure(failure) => failure.into(),
            Self::Other(msg) => {
                anyhow!("upstream '{}' failed: {msg}", Key::display_encoded(encoded))
            }
        }
    }
}

/// Opaque handle to an active single-flight computation slot.
pub struct InFlightSlot {
    result: Mutex<Option<Result<NodeRecord, SlotError>>>,
    ready: Condvar,
    #[cfg(test)]
    waiters: AtomicUsize,
}

struct WaitEdgeGuard<'a> {
    scheduler: &'a Scheduler,
    caller: Option<Vec<u8>>,
    target: Vec<u8>,
}

impl Drop for WaitEdgeGuard<'_> {
    fn drop(&mut self) {
        self.scheduler
            .remove_wait_edge(self.caller.as_deref(), &self.target);
    }
}

impl<'a> InFlightGuard<'a> {
    /// Publishes the resolved result to all waiters and releases the slot.
    pub fn complete(mut self, outcome: Result<NodeRecord, SlotError>) {
        self.completed = true;
        {
            let mut guard = self.slot.result.lock();
            *guard = Some(outcome);
            self.slot.ready.notify_all();
        }
        self.scheduler
            .release_slot(&self.key, self.caller.as_deref());
    }
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        let err = SlotError::Other(format!(
            "computation panicked or aborted for '{}'",
            Key::display_encoded(&self.key)
        ));
        {
            let mut guard = self.slot.result.lock();
            *guard = Some(Err(err));
            self.slot.ready.notify_all();
        }
        self.scheduler
            .release_slot(&self.key, self.caller.as_deref());
    }
}

impl Scheduler {
    /// Creates a scheduler bounding concurrent scoped worker threads to `jobs`.
    pub fn new(jobs: usize) -> Result<Self> {
        Ok(Self {
            jobs: jobs.max(1),
            active_workers: AtomicUsize::new(0),
            in_flight: DashMap::new(),
            wait_graph: Mutex::new(HashMap::new()),
        })
    }

    /// Returns the configured maximum worker concurrency for this scheduler.
    pub fn jobs(&self) -> usize {
        self.jobs
    }

    /// Returns true when called from a thread already executing inside a scoped worker frame.
    pub fn in_worker_pool(&self) -> bool {
        IN_WORKER.with(Cell::get)
    }

    /// Returns true when at least one worker slot below `jobs` is currently idle.
    pub fn has_idle_workers(&self) -> bool {
        self.active_workers.load(Ordering::Acquire) < self.jobs
    }

    /// Runs `worker_count` concurrent worker invocations on dedicated scoped OS threads.
    pub fn scope_workers(&self, worker_count: usize, worker: impl Fn() + Sync) {
        if worker_count == 0 {
            return;
        }
        if worker_count == 1 {
            worker();
            return;
        }
        let in_worker = self.in_worker_pool();
        let mut reserved = self.try_reserve_up_to(if in_worker {
            worker_count - 1
        } else {
            worker_count
        });
        if reserved.count == 0 || (!in_worker && reserved.count == 1) {
            let _flag = (!in_worker && reserved.count > 0).then(WorkerFlagGuard::enter);
            worker();
            return;
        }
        let _flag = WorkerFlagGuard::enter();
        let extra = if in_worker {
            reserved.count
        } else {
            reserved.count - 1
        };
        thread::scope(|s| {
            for _ in 0..extra {
                let permit = reserved.take_one();
                s.spawn(|| {
                    let _permit = permit;
                    let _worker_flag = WorkerFlagGuard::enter();
                    worker();
                });
            }
            worker();
        });
    }

    /// Evaluates independent `items` in parallel using dedicated scoped OS threads below `jobs`.
    /// Avoids work-stealing onto waiting stacks so slot owners can never deadlock on unrelated tasks.
    pub fn map_parallel<T, R, F>(&self, items: Vec<T>, func: F) -> Vec<Result<R>>
    where
        T: Send,
        R: Send,
        F: Fn(T) -> Result<R> + Sync + Send,
    {
        if items.len() <= 1 {
            return items.into_iter().map(func).collect();
        }
        let in_worker = self.in_worker_pool();
        let mut reserved = self.try_reserve_up_to(if in_worker {
            items.len() - 1
        } else {
            items.len()
        });
        if reserved.count == 0 || (!in_worker && reserved.count == 1) {
            let _flag = (!in_worker && reserved.count > 0).then(WorkerFlagGuard::enter);
            return items.into_iter().map(func).collect();
        }
        let extra = if in_worker {
            reserved.count
        } else {
            reserved.count - 1
        };
        self.run_bounded_items(items, extra, &mut reserved, func)
    }

    fn try_reserve_up_to(&self, max: usize) -> WorkerPermit<'_> {
        let mut count = 0;
        if max > 0 {
            let mut current = self.active_workers.load(Ordering::Acquire);
            while current < self.jobs {
                let grant = (self.jobs - current).min(max);
                match self.active_workers.compare_exchange_weak(
                    current,
                    current + grant,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {
                        count = grant;
                        break;
                    }
                    Err(actual) => current = actual,
                }
            }
        }
        WorkerPermit {
            scheduler: self,
            count,
        }
    }

    fn run_bounded_items<T, R, F>(
        &self,
        items: Vec<T>,
        extra_workers: usize,
        reserved: &mut WorkerPermit<'_>,
        func: F,
    ) -> Vec<Result<R>>
    where
        T: Send,
        R: Send,
        F: Fn(T) -> Result<R> + Sync + Send,
    {
        let _flag = WorkerFlagGuard::enter();
        let total = items.len();
        let slots: Vec<Mutex<Option<T>>> = items
            .into_iter()
            .map(|item| Mutex::new(Some(item)))
            .collect();
        let results: Vec<Mutex<Option<Result<R>>>> = (0..total).map(|_| Mutex::new(None)).collect();
        let next_idx = AtomicUsize::new(0);
        let run_worker = || {
            loop {
                let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                if idx >= total {
                    return;
                }
                let item = slots[idx].lock().take().expect("work item claimed once");
                *results[idx].lock() = Some(func(item));
            }
        };
        thread::scope(|s| {
            for _ in 0..extra_workers {
                let permit = reserved.take_one();
                s.spawn(|| {
                    let _permit = permit;
                    let _worker_flag = WorkerFlagGuard::enter();
                    run_worker();
                });
            }
            run_worker();
        });
        results
            .into_iter()
            .map(|slot| slot.into_inner().expect("work item completed"))
            .collect()
    }

    /// Demands `key` with single-flight deduplication and cycle checking (no `Suspect` verifier).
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
        self.demand_verified(
            store,
            key,
            stack,
            force_recompute,
            |_dep, _next_stack| bail!("suspect verifier unavailable for '{}'", key.display_short()),
            compute,
        )
        .map(|(rec, _)| rec)
    }

    /// Demands `key` with single-flight deduplication, cycle checking, and in-slot `Suspect` verification.
    pub fn demand_verified<V, F>(
        &self,
        store: &dyn GraphStore,
        key: &Key,
        stack: &CallStack,
        force_recompute: bool,
        verify_dep: V,
        compute: F,
    ) -> Result<(NodeRecord, DemandStatus)>
    where
        V: FnMut(&Key, &CallStack) -> Result<NodeRecord>,
        F: FnOnce(&CallStack) -> Result<ComputedNode>,
    {
        let encoded = key.encode();
        if stack.active.contains(&encoded) {
            bail!(
                "dependency cycle detected: {}",
                format_encoded_cycle(&stack.stack, &encoded)
            );
        }
        let guard = match self.acquire_slot_for(&encoded, stack, force_recompute)? {
            OwnedOrDone::Done(rec) => return Ok((*rec, DemandStatus::Reused)),
            OwnedOrDone::Owned(owned) => owned,
        };
        let next_stack = stack.push(&encoded);
        let outcome = self.compute_with_dice(
            store,
            key,
            &encoded,
            &next_stack,
            force_recompute,
            verify_dep,
            compute,
        );
        match outcome {
            Ok((rec, status)) => {
                guard.complete(Ok(rec.clone()));
                Ok((rec, status))
            }
            Err(err) => {
                guard.complete(Err(SlotError::from_anyhow(&err)));
                Err(err)
            }
        }
    }

    /// Forces recomputation of `key` without joining an in-flight stale computation.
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

    /// Acquires a single-flight slot directly for iterative `TargetAnalysis` evaluation.
    pub fn acquire_slot<'a>(
        &'a self,
        encoded: &[u8],
        stack: &[Vec<u8>],
    ) -> Result<SlotAcquire<'a>> {
        let caller = stack.last().cloned();
        let mut wait_graph = self.wait_graph.lock();
        if let Some(existing) = self.in_flight.get(encoded) {
            if let Some(caller_key) = caller.as_deref() {
                if creates_wait_cycle(&wait_graph, encoded, caller_key) {
                    bail!(
                        "dependency cycle detected: {}",
                        format_encoded_cycle(stack, encoded)
                    );
                }
                add_wait_edge(&mut wait_graph, caller_key, encoded);
            }
            return Ok(SlotAcquire::Wait(existing.clone(), caller));
        }
        if let Some(caller_key) = caller.as_deref() {
            add_wait_edge(&mut wait_graph, caller_key, encoded);
        }
        let created = Arc::new(InFlightSlot {
            result: Mutex::new(None),
            ready: Condvar::new(),
            #[cfg(test)]
            waiters: AtomicUsize::new(0),
        });
        self.in_flight.insert(encoded.to_vec(), created.clone());
        Ok(SlotAcquire::Own(InFlightGuard {
            scheduler: self,
            key: encoded.to_vec(),
            caller,
            slot: created,
            completed: false,
        }))
    }

    /// Waits for a slot claimed by another thread and removes the wait-graph edge on return.
    pub fn wait_for_slot(
        &self,
        slot: &Arc<InFlightSlot>,
        encoded: &[u8],
        caller: Option<Vec<u8>>,
    ) -> Result<NodeRecord> {
        let _edge_guard = WaitEdgeGuard {
            scheduler: self,
            caller,
            target: encoded.to_vec(),
        };
        let mut guard = slot.result.lock();
        while guard.is_none() {
            #[cfg(test)]
            slot.waiters.fetch_add(1, Ordering::AcqRel);
            slot.ready.wait(&mut guard);
        }
        match guard.as_ref().expect("slot resolved") {
            Ok(record) => Ok(record.clone()),
            Err(err) => Err(err.clone().into_anyhow(encoded)),
        }
    }

    /// Exposes `in_flight` wait resolution for iterative target analysis callers.
    pub fn wait_for_target(
        &self,
        slot: Arc<InFlightSlot>,
        encoded: &[u8],
        caller: Option<Vec<u8>>,
    ) -> Result<NodeRecord> {
        self.wait_for_slot(&slot, encoded, caller)
    }

    #[cfg(test)]
    pub(crate) fn waiter_count(&self, key: &Key) -> usize {
        self.in_flight
            .get(&key.encode())
            .map_or(0, |slot| slot.waiters.load(Ordering::Acquire))
    }

    fn acquire_slot_for<'a>(
        &'a self,
        encoded: &[u8],
        stack: &CallStack,
        force_recompute: bool,
    ) -> Result<OwnedOrDone<'a>> {
        loop {
            match self.acquire_slot(encoded, &stack.stack)? {
                SlotAcquire::Own(guard) => return Ok(OwnedOrDone::Owned(guard)),
                SlotAcquire::Wait(existing, caller) => {
                    let record = self.wait_for_slot(&existing, encoded, caller)?;
                    if !force_recompute {
                        return Ok(OwnedOrDone::Done(Box::new(record)));
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn compute_with_dice<V, F>(
        &self,
        store: &dyn GraphStore,
        key: &Key,
        encoded: &[u8],
        next_stack: &CallStack,
        force_recompute: bool,
        verify_dep: V,
        compute: F,
    ) -> Result<(NodeRecord, DemandStatus)>
    where
        V: FnMut(&Key, &CallStack) -> Result<NodeRecord>,
        F: FnOnce(&CallStack) -> Result<ComputedNode>,
    {
        let existing = store.get_node(encoded)?;
        if !force_recompute
            && let Some(record) = existing.as_ref()
            && record.state == NodeState::Valid
            && record.value.is_some()
        {
            return Ok((record.clone(), DemandStatus::Reused));
        }
        if !force_recompute
            && let Some(record) = existing.as_ref()
            && record.state == NodeState::Suspect
            && record.value.is_some()
            && let Some(promoted) = try_verify_suspect(store, record, next_stack, verify_dep)?
        {
            return Ok((promoted, DemandStatus::Reused));
        }
        let computed = compute(next_stack)?;
        let (value_rev, status) = match existing
            .as_ref()
            .and_then(|prev| prev.value.as_deref().map(|val| (prev.value_rev, val)))
        {
            Some((prev_rev, prev_val)) if prev_val.semantic_eq(&computed.value) => {
                (prev_rev, DemandStatus::RecomputedCutoff)
            }
            _ => (store.alloc_rev(), DemandStatus::RecomputedChanged),
        };
        let dropped_seeds = existing
            .as_ref()
            .and_then(|prev| prev.value.as_deref())
            .map(|old_val| collect_dropped_prune_seeds(key, old_val, &computed.value))
            .unwrap_or_default();
        let record = NodeRecord {
            key: encoded.to_vec(),
            kind: key.kind_id(),
            state: NodeState::Valid,
            value_rev,
            value: Some(Arc::new(computed.value)),
            error: None,
            updated_run_id: store.run_id(),
        };
        store.put_node(record.clone(), Some(computed.edges.into()))?;
        if !dropped_seeds.is_empty() {
            store.mark_prune_seeds(&dropped_seeds);
        }
        Ok((record, status))
    }

    fn release_slot(&self, key: &[u8], caller: Option<&[u8]>) {
        let mut wait_graph = self.wait_graph.lock();
        self.in_flight.remove(key);
        remove_wait_edge_locked(&mut wait_graph, caller, key);
    }

    fn remove_wait_edge(&self, caller: Option<&[u8]>, target: &[u8]) {
        let mut wait_graph = self.wait_graph.lock();
        remove_wait_edge_locked(&mut wait_graph, caller, target);
    }
}

/// Formats a dependency cycle trace using human-readable labels for encoded graph keys.
pub fn format_encoded_cycle(stack: &[Vec<u8>], repeated: &[u8]) -> String {
    let readable_stack: Vec<String> = stack.iter().map(|raw| Key::display_encoded(raw)).collect();
    let readable_repeated = Key::display_encoded(repeated);
    format_cycle(&readable_stack, &readable_repeated)
}

/// Builds a forward edge entry pointing to `dep_record`.
pub fn make_edge(ordinal: usize, dep_record: &NodeRecord) -> Edge {
    Edge {
        dep_key: dep_record.key.clone(),
        ordinal,
        observed_rev: dep_record.value_rev,
    }
}

enum OwnedOrDone<'a> {
    Owned(InFlightGuard<'a>),
    Done(Box<NodeRecord>),
}

fn try_verify_suspect<V>(
    store: &dyn GraphStore,
    record: &NodeRecord,
    next_stack: &CallStack,
    mut demand_dep: V,
) -> Result<Option<NodeRecord>>
where
    V: FnMut(&Key, &CallStack) -> Result<NodeRecord>,
{
    let edges = store.get_forward_edges(&record.key)?;
    for dep_edge in edges.iter() {
        let dep_key = Key::decode(&dep_edge.dep_key)?;
        let dep_rec = demand_dep(&dep_key, next_stack)?;
        if dep_rec.value_rev > dep_edge.observed_rev {
            return Ok(None);
        }
    }
    let updated_run_id = store.run_id();
    store.promote_node_valid(&record.key, updated_run_id)?;
    Ok(Some(NodeRecord {
        state: NodeState::Valid,
        error: None,
        updated_run_id,
        ..record.clone()
    }))
}

fn add_wait_edge(
    wait_graph: &mut HashMap<Vec<u8>, HashMap<Vec<u8>, usize>>,
    caller: &[u8],
    target: &[u8],
) {
    *wait_graph
        .entry(caller.to_vec())
        .or_default()
        .entry(target.to_vec())
        .or_insert(0) += 1;
}

fn remove_wait_edge_locked(
    wait_graph: &mut HashMap<Vec<u8>, HashMap<Vec<u8>, usize>>,
    caller: Option<&[u8]>,
    target: &[u8],
) {
    let Some(caller_key) = caller else {
        return;
    };
    let Some(targets) = wait_graph.get_mut(caller_key) else {
        return;
    };
    let Some(count) = targets.get_mut(target) else {
        return;
    };
    if *count <= 1 {
        targets.remove(target);
    } else {
        *count -= 1;
    }
    if targets.is_empty() {
        wait_graph.remove(caller_key);
    }
}

fn creates_wait_cycle(
    wait_graph: &HashMap<Vec<u8>, HashMap<Vec<u8>, usize>>,
    start: &[u8],
    target: &[u8],
) -> bool {
    let mut queue = VecDeque::from([start]);
    let mut seen = HashSet::new();
    while let Some(cursor) = queue.pop_front() {
        if !seen.insert(cursor) {
            continue;
        }
        if cursor == target {
            return true;
        }
        if let Some(next_nodes) = wait_graph.get(cursor) {
            for next in next_nodes.keys() {
                queue.push_back(next.as_slice());
            }
        }
    }
    false
}
