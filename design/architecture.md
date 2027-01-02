# Weld's incremental build contract and architecture

Weld must produce the same result in a fresh checkout and in a workspace with prior state. A saved graph is an optimization: losing it must not change which targets exist, which tests pass, or which bytes a build produces.

See the [README](../README.md) for usage and [spec.md](spec.md) for the full normative contract. The three stores below are logical roles; the local SQLite graph also stores action results and deduplicated plan-cache entries.

## Design

### Three questions, three stores

| Question | State | If missing |
| --- | --- | --- |
| Which observations still hold? | Computation graph | Re-evaluate from source. |
| Has this exact work succeeded? | Result cache | Execute the action. |
| Where are the bytes? | Content-addressed store | Retrieve or reproduce them. |

A clean computation is not proof that a file exists. A present file is not proof that a computation is clean.

### A command observes one revision

A change source reports paths, not affected targets. An edit can change file contents, a directory listing, a package boundary, or the answer to a missing-file lookup. Consumers record which of these facts they used.

A Git baseline belongs to a checkout, not to a branch name. Weld compares against the saved commit and rechecks previously dirty paths even when Git now reports them as clean. If the delta is incomplete, Weld validates observations against disk or rebuilds cold.

During execution, Weld uses the same inputs that were fingerprinted. It never publishes a result for one revision using bytes from another.

### Invalidate downstream, demand upstream

Each computation has a stable key and a value revision. Each direct dependency records the revision that the computation observed. Direct edges are indexed in both directions without storing transitive dependency sets per target.

1. Mark computations affected by changed observations, preserving marks for work outside this command's scope.
2. Start at the requested targets. A valid answer needs no traversal of its dependencies.
3. Verify suspect answers in dependency order. Re-evaluate a changed selector before following an obsolete branch.
4. Replace observed dependencies even if the result is equal. Advance the value revision only if the observable result changed.
5. Checkpoint a consistent graph and baseline together. A failed or interrupted update must not expose an incomplete revision.

Parsing a package is separate from comparing its target declarations. Weld evaluates a changed package as a whole, checks duplicate names and errors, and compares declarations by label. A broken required module cannot supply stale exports.

### Independent results, shared execution

A command may produce multiple files without making each file an independent action. Keyed collections ([batched-actions.md](batched-actions.md)) are used when each result can be requested and reused independently:

- **Discovery** determines membership and item inputs. A name identifies the item; its fingerprint identifies the work.
- **Mapping** resolves cached hits first, then groups compatible, ready misses into one batch (or bounded batches).
- **Reduction** consumes the current selection (a linker requires successful artifacts; a test reporter accepts failed verdicts).

A valid mixed test report preserves passing verdicts locally and retries failures on the next command. A missing or malformed report is an execution error.

### Top-level module map

The repository uses flattened top-level module directories with explicit per-folder `BUILD` files (no `src/` wrapper):

1. [Dispatch](../app/main.blood) parses [CLI options](../cli/args.blood), discovers the checkout, and optionally forwards the request to the [Unix daemon](../daemon/client.blood). [Watch mode](../daemon/watch.blood) repeats the command on filesystem events.
2. [Discovery](../repo/discover.blood) walks upward through `BUILD` files. The [language front end](../lang/cone.blood) separates repository headers from target declarations. [Resolution](../repo/resolve.blood) applies local overrides before Git pins. Only [lock and update](../repo/lock.blood) write `BUILD.lock`. [Workspace commands](../ws/commands.blood) manage multi-repo checkouts.
3. [Loading](../engine/loading.blood) evaluates packages and `.weld` imports. [Analysis](../engine/analysis.blood) turns rule calls into providers and actions. The [planner](../engine/plan.blood) orders actions. [Queries](../engine/query.blood) inspect targets and actions without executing them.
4. The [session](../engine/session.blood) reconciles the [checkout baseline](../changes/reconcile.blood), checks the [plan cache](../engine/plan_cache.blood), and visits actions. The [scheduler](../engine/scheduler.blood) dispatches independent actions from a ready queue ordered by remaining critical-path depth.
5. On a miss, [staging](../exec/staging.blood) prepares declared inputs for [local execution](../exec/local.blood) inside the [sandbox](../exec/sandbox.blood), or dispatches over [REAPI v2](../cache/reapi.blood). The [content store](../cache/local.blood) captures outputs. [Mapped tests](../engine/mapped.blood) manage per-case pass caches. [Run and install](../install/run.blood) consume `RunInfo`.
6. The [ledger](../engine/ledger.blood) records values and direct edges and checkpoints them into the [SQLite graph](../store/graph.blood). [Snapshots](../store/snapshot.blood) transfer graph records without the content store. [Retention](../cache/retention.blood) enforces always-on frontier pruning and age sweeps.

### Acceptance checks

- Start a second process and request one unchanged target. Count package evaluations and action lookups, not just compiler invocations.
- Change a shared input, build one consumer, restart, and build a different consumer. Compare with a cold build.
- Replace a dependency with an equivalent one. Edit the old dependency, then the new one.
- Delete an output, then remove its stored bytes. Verify recovery or an explicit error, never a stale success.
- Add and remove a case and mix passing and failing results. Verify `--rerun` cannot reuse a previous pass.

## What Buck2 / Bazel does

Bazel (Skyframe) and Buck2 (DICE) implement the same core incremental contract (early cutoff, demand-driven verification, separate graph/result/CAS roles), but keep their computation graphs strictly in daemon RAM. Losing the daemon discards local graph state unless backed by a remote cache or remote execution cluster. Weld persists the graph directly in SQLite so short-lived CLI processes and ephemeral CI runners reuse prior observations immediately (see [persisted-graph.md](persisted-graph.md)).

## Tradeoffs and limitations

- **Current-plan memory:** Although `graph.db` lives on disk, `Session`, `Plan`, and `Memo` hold the currently requested build's plan in RAM rather than paging nodes lazily.
- **No interleaved loading and execution:** Like Bazel and Buck2, `load()` reads only checked-in `.weld` files; generated files expand via `ctx.actions.dynamic` with an already-loaded callback.
- **Target scale:** Weld is optimized for small-to-large repositories (tested up to `25,000` targets) rather than multi-million-file monorepos that require virtual filesystems such as EdenFS.

## Benchmark

Full fixtures and methodology live in [benchmarks.md](benchmarks.md). Key end-to-end highlights (`1,500`-target `mixed_1500_unique`, Linux x86_64, 64 CPUs):

| Metric | Buck2 (unsandboxed) | Weld (strict sandbox) | Comparison |
| --- | ---: | ---: | --- |
| Cold build (`ext4` / `tmpfs`) | `7,788.61` / `6,999.60 ms` | `5,904.82` / `5,181.83 ms` | `1.32×` / `1.35×` faster |
| Post-restart warm no-op | `7,614.71 ms` | `245.04 ms` | `31.08×` faster |
| Daemon total `VmRSS` | `317.22 MiB` | `65.47 MiB` | `4.85×` smaller |
| Cold output dir (allocated) | `60.24 MiB` | `13.67 MiB` | `4.41×` smaller |
