# Weld's incremental build contract

Weld should produce the same result in a fresh checkout and in a workspace with prior state. A saved graph is an optimization. Losing it must not change which targets exist, which tests pass, or which bytes a build produces.

This is the design contract, not a claim that the Blood alpha implements every
optimization below. See the [README](README.md) for current behavior. The
three stores are logical roles: the local graph also holds action results.

## Three questions, three stores

| Question | State | If missing |
| --- | --- | --- |
| Which observations still hold? | Computation graph | Re-evaluate from source. |
| Has this exact work succeeded? | Result cache | Execute the action. |
| Where are the bytes? | Content-addressed store | Retrieve or reproduce them. |

A clean computation is not proof that a file exists. A present file is not proof that a computation is clean.

## A command observes one revision

A change source reports paths, not affected targets. An edit can change file contents, a directory listing, a package boundary, or the answer to a missing-file lookup. Consumers record which of these facts they used.

A Git baseline belongs to a checkout, not to a branch name. Compare against the saved commit. Recheck previously dirty paths even when Git now reports them as clean. If the delta is incomplete, validate observations against disk or rebuild cold.

During execution, use the same inputs that were fingerprinted. Never publish a result for one revision using bytes from another.

## Invalidate downstream, demand upstream

Each computation has a stable key. Its value has a revision. Each direct dependency records the revision that the computation observed. Index direct edges in both directions. Do not store the full set of transitive dependencies for each target.

1. Mark computations affected by changed observations. Preserve marks for work outside this command's scope.
2. Start at the requested targets. A valid answer needs no traversal of its dependencies.
3. Verify suspect answers in dependency order. Re-evaluate a changed selector before following an obsolete branch.
4. Replace the observed dependencies even if the result is equal. Advance the value revision only if the observable result changed.
5. Checkpoint a consistent graph and baseline together. A failed or interrupted update must not expose an incomplete revision.

For example, a target switches from `:left` to `:right`. Both supply the same bytes. Consumers may reuse their results. The next edit to `:right` must reach the target. An edit to `:left` must not.

Parsing a package is separate from comparing its target declarations. Evaluate a changed package as a whole. Check duplicate names and errors. Compare declarations by label. A broken required module cannot supply stale exports. Prefer broad invalidation to an incomplete dependency list.

## Independent results, shared execution

A command may produce multiple files without making each file an independent action. Use a keyed collection only when each result can be requested and reused independently.

- Discovery determines membership and item inputs. A name identifies the item. Its fingerprint identifies the work.
- Mapping computes the requested items. Resolve hits first. Group only compatible, ready misses. Never wait for an entire collection to become ready.
- Reduction consumes the current selection. A linker requires successful artifacts. A test reporter must also accept failed verdicts.

An executor must return the same outcome for an item alone, in a different order, or alongside other items. Weld can validate response IDs. It cannot prove that an executor obeys this contract. Test adapters against solo and reordered runs.

A valid mixed test report can preserve passing verdicts locally. Retry failures on the next command. A missing or malformed report is an execution error. Do not infer success from partial output. Keep shared logs separate from individual diagnostics.

## Acceptance checks

- Start a second process. Request one unchanged target. Count package evaluations and action lookups, not just compiler invocations.
- Change a shared input. Build one consumer. Restart and build a different consumer. Compare with a cold build.
- Replace a dependency with an equivalent one. Edit the old dependency and then the new one.
- Delete an output, then remove its stored bytes. Verify recovery or an explicit error, never a stale success.
- Add and remove a case. Mix passing and failing results. Verify that a forced rerun cannot reuse a previous pass.
- Increase the size of an unrelated graph. Measure reads separately from the cost of change detection and state transfer.

## Module map

Follow a build of `//examples/catalog:index` through the Blood implementation:

1. [Dispatch](src/main.blood) parses [CLI options](src/cli/args.blood),
   discovers the checkout, and optionally forwards the request to the
   [Unix daemon](src/daemon/client.blood). [Watch mode](src/daemon/watch.blood)
   repeats the command after filesystem events.
2. [Discovery](src/repo/discover.blood) walks upward through `BUILD` files.
   The [language front end](src/lang/cone.blood) separates repository settings
   from target declarations. [Resolution](src/repo/resolve.blood) applies local
   overrides before Git pins. Only [lock and update](src/repo/lock.blood)
   write `BUILD.lock`. [Workspace commands](src/ws/commands.blood) manage checkouts.
3. [Loading](src/engine/loading.blood) evaluates the catalog package and its
   `.weld` imports. [Analysis](src/engine/analysis.blood) turns rule calls into
   providers and actions. The [planner](src/engine/plan.blood) orders the tool
   build before the index action. [Queries](src/engine/query.blood) inspect
   targets and actions without executing them.
4. The [session](src/engine/session.blood) reconciles the [checkout baseline](src/changes/reconcile.blood)
   and visits actions in plan order. It fingerprints the action and its inputs,
   checks the previous result and optional [remote cache](src/cache/remote.blood),
   and verifies that the output bytes are available. The [plan cache](src/engine/plan_cache.blood)
   checks definitions and glob membership before reusing analysis. The
   [scheduler](src/engine/scheduler.blood) groups independent local actions by depth.
5. On a miss, [staging](src/exec/staging.blood) prepares declared inputs for
   [local execution](src/exec/local.blood). The [content store](src/cache/local.blood)
   captures outputs. [Mapped tests](src/engine/mapped.blood) use a separate
   local pass cache. [Run and install](src/install/run.blood) consume `RunInfo`.
6. The [ledger](src/engine/ledger.blood) records source and action values and
   direct edges. It checkpoints them with the baseline in the [SQLite graph](src/store/graph.blood).
   [Snapshots](src/store/snapshot.blood) transfer graph records, not the
   content store. [Retention](src/cache/retention.blood) decides which bytes to keep.
