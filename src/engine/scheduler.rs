use std::cell::Cell;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::thread;

use anyhow::Error;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use parking_lot::Condvar;
use parking_lot::Mutex;

use crate::engine::EvictionDigestChanged;
use crate::model::ActionFailure;
use crate::model::Edge;
use crate::model::Key;
use crate::model::KeyKind;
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
    pub recovery_epoch: Option<u64>,
}

impl CallStack {
    /// Returns a derived call stack pinned to `recovery_epoch` for one eviction-retry attempt.
    pub fn with_recovery_epoch(&self, epoch: u64) -> Self {
        let mut next = self.clone();
        next.recovery_epoch = Some(epoch);
        next
    }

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

const ACTIVE_WORKERS_MASK: u64 = 0xffff_ffff;
const TOTAL_WORKERS_SHIFT: u32 = 32;

thread_local! {
    static ACTIVE_SCHEDULER: Cell<usize> = const { Cell::new(0) };
}

struct SlotState {
    in_flight: HashMap<Vec<u8>, Arc<InFlightSlot>>,
    wait_graph: HashMap<Vec<u8>, HashMap<Vec<u8>, usize>>,
}

/// Parallel demand-driven DAG scheduler with single-flight deduplication and exact DICE verification.
pub struct Scheduler {
    jobs: usize,
    max_total_workers: usize,
    /// Low 32 bits: active (unparked) workers; high 32 bits: total live worker permits.
    worker_counts: AtomicU64,
    slots: Mutex<SlotState>,
}

/// Owned single-flight slot guard; publishes an error and wakes waiters if dropped before completing.
pub struct InFlightGuard<'a> {
    scheduler: &'a Scheduler,
    key: Vec<u8>,
    caller: Option<Vec<u8>>,
    slot: Arc<InFlightSlot>,
    completed: bool,
}

/// Borrowed wait handle paired with an RAII guard that removes the wait-graph edge on drop.
pub struct SlotWait<'a> {
    slot: Arc<InFlightSlot>,
    _edge_guard: WaitEdgeGuard<'a>,
}

/// Result of attempting to claim ownership of a single-flight key.
pub enum SlotAcquire<'a> {
    Own(InFlightGuard<'a>),
    Wait(SlotWait<'a>),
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

impl<'a> InFlightGuard<'a> {
    /// Releases the single-flight slot and publishes the resolved result to all waiters.
    pub fn complete(mut self, outcome: Result<NodeRecord, SlotError>) {
        self.finish(outcome);
    }

    fn finish(&mut self, outcome: Result<NodeRecord, SlotError>) {
        if self.completed {
            return;
        }
        self.completed = true;
        // Release before notifying so woken force-recompute callers cannot observe a stale slot.
        self.scheduler
            .release_slot(&self.key, self.caller.as_deref());
        let mut guard = self.slot.result.lock();
        *guard = Some(outcome);
        self.slot.ready.notify_all();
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
        self.finish(Err(err));
    }
}

impl Scheduler {
    /// Creates a scheduler bounding concurrent scoped worker threads to `jobs`.
    pub fn new(jobs: usize) -> Self {
        let jobs = jobs.max(1);
        Self {
            jobs,
            max_total_workers: jobs.saturating_mul(2),
            worker_counts: AtomicU64::new(0),
            slots: Mutex::new(SlotState {
                in_flight: HashMap::new(),
                wait_graph: HashMap::new(),
            }),
        }
    }

    fn scheduler_id(&self) -> usize {
        (self as *const Self) as usize
    }

    /// Returns the configured maximum worker concurrency for this scheduler.
    pub fn jobs(&self) -> usize {
        self.jobs
    }

    /// Returns true when called from a thread already executing inside a scoped worker frame.
    pub fn in_worker_pool(&self) -> bool {
        ACTIVE_SCHEDULER.with(Cell::get) == self.scheduler_id()
    }

    /// Returns true when at least one worker slot below `jobs` and `max_total_workers` is idle.
    pub fn has_idle_workers(&self) -> bool {
        let current = self.worker_counts.load(Ordering::Acquire);
        let active = (current & ACTIVE_WORKERS_MASK) as usize;
        let total = (current >> TOTAL_WORKERS_SHIFT) as usize;
        active < self.jobs && total < self.max_total_workers
    }

    /// Runs `worker_count` concurrent worker invocations on dedicated scoped OS threads.
    pub fn scope_workers(&self, worker_count: usize, worker: impl Fn() + Sync) {
        if worker_count == 0 {
            return;
        }
        let (mut reserved, extra, _flag) = self.reserve_worker_scope(worker_count);
        if extra == 0 {
            worker();
            return;
        }
        self.run_scoped_workers(&mut reserved, extra, worker);
    }

    /// Temporarily yields this worker's concurrency permit while blocked waiting for other work.
    pub fn while_parked<R>(&self, wait: impl FnOnce() -> R) -> R {
        let _guard = self.in_worker_pool().then(|| {
            let prev = ACTIVE_SCHEDULER.replace(0);
            self.worker_counts.fetch_sub(1, Ordering::AcqRel);
            ParkedWorkerGuard {
                scheduler: self,
                prev,
            }
        });
        wait()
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
        let (mut reserved, extra, _flag) = self.reserve_worker_scope(items.len());
        if extra == 0 {
            return items.into_iter().map(func).collect();
        }
        let total = items.len();
        let slots: Vec<Mutex<Option<T>>> = items
            .into_iter()
            .map(|item| Mutex::new(Some(item)))
            .collect();
        let results: Vec<Mutex<Option<Result<R>>>> = (0..total).map(|_| Mutex::new(None)).collect();
        let next_idx = AtomicUsize::new(0);
        self.run_scoped_workers(&mut reserved, extra, || {
            loop {
                let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                if idx >= total {
                    return;
                }
                let item = slots[idx].lock().take().expect("work item claimed once");
                *results[idx].lock() = Some(func(item));
            }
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
        if !force_recompute
            && let Some(record) = store.get_node(&encoded)?
            && record.state == NodeState::Valid
            && record.value.is_some()
        {
            return Ok((record, DemandStatus::Reused));
        }
        if stack.active.contains(&encoded) {
            bail!(
                "dependency cycle detected: {}",
                format_encoded_cycle(&stack.stack, &encoded)
            );
        }
        let guard = match self.acquire_slot_for(&encoded, stack, force_recompute)? {
            OwnedOrDone::Done(rec) => return Ok((rec, DemandStatus::Reused)),
            OwnedOrDone::Owned(owned) => owned,
        };
        let next_stack = stack.push(&encoded);
        let outcome = compute_with_dice(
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
        let mut slots = self.slots.lock();
        if let Some(existing) = slots.in_flight.get(encoded) {
            let existing = existing.clone();
            if let Some(caller_key) = caller.as_deref() {
                if creates_wait_cycle(&slots.wait_graph, encoded, caller_key) {
                    bail!(
                        "dependency cycle detected: {}",
                        format_encoded_cycle(stack, encoded)
                    );
                }
                add_wait_edge(&mut slots.wait_graph, caller_key, encoded);
            }
            return Ok(SlotAcquire::Wait(SlotWait {
                slot: existing,
                _edge_guard: WaitEdgeGuard {
                    scheduler: self,
                    caller,
                    target: encoded.to_vec(),
                },
            }));
        }
        if let Some(caller_key) = caller.as_deref() {
            add_wait_edge(&mut slots.wait_graph, caller_key, encoded);
        }
        let created = Arc::new(InFlightSlot {
            result: Mutex::new(None),
            ready: Condvar::new(),
            #[cfg(test)]
            waiters: AtomicUsize::new(0),
        });
        slots.in_flight.insert(encoded.to_vec(), created.clone());
        Ok(SlotAcquire::Own(InFlightGuard {
            scheduler: self,
            key: encoded.to_vec(),
            caller,
            slot: created,
            completed: false,
        }))
    }

    /// Waits for a slot claimed by another thread and removes the wait-graph edge on return.
    pub fn wait_for_slot(&self, wait: SlotWait<'_>, encoded: &[u8]) -> Result<NodeRecord> {
        let _edge_guard = wait._edge_guard;
        let mut guard = wait.slot.result.lock();
        while guard.is_none() {
            #[cfg(test)]
            wait.slot.waiters.fetch_add(1, Ordering::AcqRel);
            self.while_parked(|| wait.slot.ready.wait(&mut guard));
        }
        match guard.as_ref().expect("slot resolved") {
            Ok(record) => Ok(record.clone()),
            Err(err) => Err(err.clone().into_anyhow(encoded)),
        }
    }

    #[cfg(test)]
    pub(crate) fn waiter_count(&self, key: &Key) -> usize {
        self.slots
            .lock()
            .in_flight
            .get(&key.encode())
            .map_or(0, |slot| slot.waiters.load(Ordering::Acquire))
    }

    fn reserve_worker_scope(
        &self,
        requested: usize,
    ) -> (WorkerPermit<'_>, usize, Option<WorkerFlagGuard>) {
        let in_worker = self.in_worker_pool();
        let max_permits = if in_worker {
            requested.saturating_sub(1)
        } else {
            requested
        };
        let reserved = self.try_reserve_up_to(max_permits);
        let extra = if in_worker {
            reserved.count
        } else {
            reserved.count.saturating_sub(1)
        };
        let flag =
            (!in_worker && reserved.count > 0).then(|| WorkerFlagGuard::enter(self.scheduler_id()));
        (reserved, extra, flag)
    }

    fn try_reserve_up_to(&self, max: usize) -> WorkerPermit<'_> {
        if max == 0 {
            return WorkerPermit {
                scheduler: self,
                count: 0,
            };
        }
        let mut count = 0;
        let mut current = self.worker_counts.load(Ordering::Acquire);
        loop {
            let active = (current & ACTIVE_WORKERS_MASK) as usize;
            let total = (current >> TOTAL_WORKERS_SHIFT) as usize;
            if active >= self.jobs || total >= self.max_total_workers {
                break;
            }
            let grant = (self.jobs - active)
                .min(self.max_total_workers - total)
                .min(max);
            if grant == 0 {
                break;
            }
            let next =
                (((total + grant) as u64) << TOTAL_WORKERS_SHIFT) | ((active + grant) as u64);
            match self.worker_counts.compare_exchange_weak(
                current,
                next,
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
        WorkerPermit {
            scheduler: self,
            count,
        }
    }

    fn run_scoped_workers(
        &self,
        reserved: &mut WorkerPermit<'_>,
        extra: usize,
        worker: impl Fn() + Sync,
    ) {
        let scheduler_id = self.scheduler_id();
        let worker_ref = &worker;
        thread::scope(|s| {
            for _ in 0..extra {
                let permit = reserved.take_one();
                s.spawn(move || {
                    let _permit = permit;
                    let _worker_flag = WorkerFlagGuard::enter(scheduler_id);
                    worker_ref();
                });
            }
            worker_ref();
        });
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
                SlotAcquire::Wait(wait) => {
                    let result = self.wait_for_slot(wait, encoded);
                    // On forced recompute, discard stale in-flight outcomes (including errors) and re-claim.
                    if !force_recompute {
                        return Ok(OwnedOrDone::Done(result?));
                    }
                }
            }
        }
    }

    fn release_slot(&self, key: &[u8], caller: Option<&[u8]>) {
        let mut slots = self.slots.lock();
        slots.in_flight.remove(key);
        remove_wait_edge_locked(&mut slots.wait_graph, caller, key);
    }

    fn remove_wait_edge(&self, caller: Option<&[u8]>, target: &[u8]) {
        let mut slots = self.slots.lock();
        remove_wait_edge_locked(&mut slots.wait_graph, caller, target);
    }
}

/// Persists a newly computed graph value with early-cutoff revision reuse and prune-seed tracking.
pub(crate) fn commit_computed_node(
    store: &dyn GraphStore,
    kind: KeyKind,
    encoded: &[u8],
    existing: Option<&NodeRecord>,
    value: Value,
    edges: Vec<Edge>,
    decode_key: impl FnOnce() -> Result<Key>,
) -> Result<(NodeRecord, DemandStatus)> {
    let prev_value =
        existing.and_then(|prev| prev.value.as_deref().map(|val| (prev.value_rev, val)));
    let (value_rev, status) = match prev_value {
        Some((prev_rev, prev_val)) if prev_val.semantic_eq(&value) => {
            (prev_rev, DemandStatus::RecomputedCutoff)
        }
        _ => (store.alloc_rev(), DemandStatus::RecomputedChanged),
    };
    let dropped_seeds = match prev_value {
        Some((_, old_val)) => {
            let key = decode_key()?;
            collect_dropped_prune_seeds(&key, old_val, &value)
        }
        None => Vec::new(),
    };
    let record = NodeRecord {
        key: encoded.to_vec(),
        kind,
        state: NodeState::Valid,
        value_rev,
        value: Some(Arc::new(value)),
        error: None,
        updated_run_id: store.run_id(),
    };
    store.put_node(record.clone(), Some(edges.into()))?;
    if !dropped_seeds.is_empty() {
        store.mark_prune_seeds(&dropped_seeds);
    }
    Ok((record, status))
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

struct WorkerFlagGuard {
    prev: usize,
}

impl WorkerFlagGuard {
    fn enter(scheduler_id: usize) -> Self {
        Self {
            prev: ACTIVE_SCHEDULER.replace(scheduler_id),
        }
    }
}

impl Drop for WorkerFlagGuard {
    fn drop(&mut self) {
        ACTIVE_SCHEDULER.set(self.prev);
    }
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
            let delta = ((self.count as u64) << TOTAL_WORKERS_SHIFT) | (self.count as u64);
            self.scheduler
                .worker_counts
                .fetch_sub(delta, Ordering::AcqRel);
        }
    }
}

struct ParkedWorkerGuard<'a> {
    scheduler: &'a Scheduler,
    prev: usize,
}

impl Drop for ParkedWorkerGuard<'_> {
    fn drop(&mut self) {
        self.scheduler.worker_counts.fetch_add(1, Ordering::AcqRel);
        ACTIVE_SCHEDULER.set(self.prev);
    }
}

enum OwnedOrDone<'a> {
    Owned(InFlightGuard<'a>),
    Done(NodeRecord),
}

fn compute_with_dice<V, F>(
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
    commit_computed_node(
        store,
        key.kind_id(),
        encoded,
        existing.as_ref(),
        computed.value,
        computed.edges,
        || Ok(key.clone()),
    )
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
