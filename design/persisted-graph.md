# Persisted build graph and daemon

Most local build systems treat the computation graph as ephemeral daemon memory: kill the daemon or boot a fresh CI runner, and local state vanishes. Weld stores its graph durably in SQLite (`weld-out/graph.db`) so restarts and ephemeral CI runners resume directly from saved observations.

## Design

### SQLite `DELETE` mode (and why `WAL` was slower)

Weld stores `SourceFile`, compressed `TargetAnalysis`, `ActionExec`, and `ActionCache` rows plus bidirectional direct edges in [graph.blood](../store/graph.blood), serialized across callers by an exclusive lock on `weld-out/state.lock` (`LOCK_EX`).

- **Why `DELETE` instead of `WAL`:** In early profiling, enabling `PRAGMA journal_mode = WAL` *added* `7.7–9.1 ms` to every short-lived invocation. Closing a SQLite connection cleanly triggers a checkpoint that removes the `-shm` sidecar and calls `fsync()` on the `weld-out/` directory on `ext4`. Because `state.lock` already serializes concurrent writers, `WAL` provides no concurrency gain here.
- **Resident daemon handle:** Switching to `DELETE` mode with `PRAGMA synchronous = NORMAL`, `PRAGMA user_version = 1` (skipping repeated DDL checks), and keeping a resident SQLite connection in the daemon (`Resources.db`, keyed by `(db_path, stat_stamp)`) removes the close-checkpoint overhead on both daemon and `--no-daemon` runs.
- **Read snapshots & exact-hit shortcuts:** Reads run inside a single `BEGIN`/`ROLLBACK` snapshot. Exact valid cache hits skip re-encoding result JSON and avoid redundant `edges()` queries.

### `Ledger` overlay, `ServeStep`, and async `trash_worker`

During a build, [ledger.blood](../engine/ledger.blood) buffers updated node values, revisions, and direct edges in memory rather than issuing per-action SQLite writes.

- **Post-reply flush (`ServeStep`):** In [server.blood](../daemon/server.blood), the daemon loop runs a single-closure `ServeStep` (no nested callback). As soon as a command finishes, the daemon transmits the reply to the client, then runs `Ledger.flush()` and any due pruning while still holding `state.lock`.
- **Async `trash_worker`:** Finished action staging directories are `rename`d into a per-session trash directory and handed off to a background `trash_worker` thread outside `state.lock` (so deleting hundreds of hardlinks never blocks either the reply or the next back-to-back command).
- **Daemon lifecycle:** Started explicitly with `weld daemon start`, listens on a `0o600` Unix domain socket (requests up to `4 MiB`), checks peer credentials and binary identity (exiting as stale when `weld` changes), and exits automatically after `900 s` (`15` min) idle.

```text
DAEMON REQUEST FLOW:
  client -> sock -> acquire state.lock -> run (Ledger in RAM) -> send reply
                        |                                          |
                        +-- Ledger.flush() + prune -> release      +-- trash_worker
                                                                       (async rm)
```

### VCS / Git-integrated reconciliation

Instead of requiring a separate filesystem-watching daemon such as Watchman, [reconcile.blood](../changes/reconcile.blood) tracks edits top-down from the saved Git baseline:

- **Offline / restart:** Runs `/usr/bin/git status --porcelain=v2`, compares against the saved commit, and rechecks previously dirty paths even if they are now clean. Non-Git directories fall back to filesystem scanning.
- **Resident daemon:** Opens a kernel file watcher **before** reconciling, drains queued events non-blocking (`wait_batch(..., 0)`), and checks `.git` metadata stamps (`HEAD`, `index`, `packed-refs`, `info/exclude`, active ref, and `.git/reftable/tables.list` for reftable repos). When the watcher is empty and `.git` stamps match (`pre == post` TOCTOU guard), `git status` is skipped completely (`0 ms`).

## What Buck2 / Bazel does

Buck2's DICE and Bazel's Skyframe keep the entire computation graph in daemon RAM. Avoiding SQLite paging makes warm-daemon no-op queries very fast, and pairs naturally with Watchman and enterprise remote execution (RBE) clusters. However, stopping the daemon or starting a fresh CI runner discards all local graph state, forcing either a full local rebuild or a warm remote cache/RBE lookup of every action.

## Tradeoffs and limitations

- **Current-plan RAM:** Even though `graph.db` persists on disk, `Session`, `Plan`, and `Memo` still load and hold the *currently requested* build's plan in RAM rather than paging nodes lazily (`~17 KiB`/target post-cold on synthetic graphs).
- **Zero-sleep post-cold flush contention:** If a second daemon command arrives `0 ms` after a large cold build, it waits until the prior `Ledger.flush()` releases `state.lock` (see `rustc_mixed` `inc_leaf_0sleep` in [benchmarks.md](benchmarks.md)).
- **Warm no-op on large graphs:** On a `1,500`-target graph with a hot daemon, Buck2's in-RAM DICE (`25.55 ms`) stays faster than Weld (`62.15 ms`).
- **Dynamic callbacks:** Provider values persist across restarts, while plans containing `ctx.actions.dynamic` callbacks are re-analyzed after a restart.

## Benchmark

Full fixtures and methodology live in [benchmarks.md](benchmarks.md).

| Metric | Buck2 | Weld | Comparison |
| --- | ---: | ---: | --- |
| `N=100` daemon 1-file inc (`v0.5.0` → `v0.5.1`) | `71.43 ms` | `81.00` → **`62.62 ms`** | `1.14×` faster |
| `mixed_1500_unique` post-restart warm | `7,614.71 ms` | **`245.04 ms`** | **`31.08×` faster** |
| `mixed_1500_unique` post-restart leaf | `7,521.11 ms` | **`890.59 ms`** | **`8.45×` faster** |
| `rustc_mixed` post-restart warm | `6,798.62 ms` | **`272.96 ms`** | **`24.91×` faster** |

**Linear scale (`results_scale.json`, Weld `v0.5.1`):**

| Targets (`pkgs`) | `uquery` (`nd`) | Cold (daemon) | Steady warm | `VmRSS` (cold / inc) | `graph.db` |
| --- | ---: | ---: | ---: | ---: | ---: |
| `10,000` (`100`) | `78.68 ms` | `2.45 s` | `505.5 ms` | `171.1` / `180.5 MiB` | `45.0 MiB` |
| `25,000` (`250`) | `192.69 ms` | `6.15 s` | `1.36 s` | `399.5` / `439.9 MiB` | `112.5 MiB` |
