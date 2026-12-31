# Weld's incremental build contract

Weld should produce the same result in a fresh checkout and in a workspace with prior state. A saved graph is an optimization. Losing it must not change which targets exist, which tests pass, or which bytes a build produces.

This document defines the contract. The README describes the implemented subset.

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

Layer stack (strictly acyclic, top-to-bottom):

```text
fs_util
  -> model
    -> config
      -> store, cache
        -> exec, changes
          -> starlark
            -> repo
              -> cli
                -> engine
                  -> daemon
                    -> main
```

Extension traits:

- `GraphStore` (`src/store/mod.rs`): graph reads/writes, `begin_run`, `rollback_uncommitted`, `commit`, and `commit_with_hook`.
- `CasStore`, `ActionCache`, `ArtifactCache`, `RemoteCache` (`src/cache/mod.rs`): local and pluggable remote cache boundaries beneath `LayeredCache`.
- `ChangeSource` (`src/changes/mod.rs`): delta reconciliation, file/dir observation, `filter_ignored_paths`, `record_new_sources`, and watcher invalidation; `WatchChangeSource` wraps any fallback `Arc<dyn ChangeSource>`.
- `PersistenceTrigger` (`src/model/policy.rs`): pluggable flush policy implemented by `PersistencePolicy`.
- `RepoResolver` (`src/repo/mod.rs`) and `ActionExecutor` (`src/exec/mod.rs`).

Modules:

- `src/fs_util.rs`: leaf filesystem, hashing, `FileStamp`, private cache dir, path, symlink validation, and glob helpers.
- `src/model/`: core types (`label.rs` incl. `ConfigId`, `artifact.rs` incl. `validate_manifest_symlinks`, `decl.rs` incl. VCS-agnostic `Baseline`, `key.rs`, `policy.rs`, `action.rs`, `provider.rs`, `report.rs`).
- `src/config/`: configuration resolution, `select()` evaluation (`select.rs`), and toolchain matching (`toolchain.rs`).
- `src/store/`: `GraphStore` trait and `GraphSession` RAM overlay (`mod.rs`), reader pool & DB fingerprint (`pool.rs`), schema/SQLite helpers (`schema.rs`, `sqlite.rs`), and snapshot transfer (`snapshot.rs`).
- `src/cache/`: layered CAS/AC and `RemoteCache` trait (`mod.rs`), local blob store (`local.rs`), binary action cache (`action_cache.rs`), persisted stat stamps (`stamps.rs`), immutable `TreeCache` (`tree.rs`), and cleartext `h2c` REAPI v2 client (`h2c.rs`, `hpack.rs`, `proto.rs`, `reapi.rs`, `reapi_codec.rs`, `reapi_transfer.rs`).
- `src/changes/`: `ChangeSource` trait (`mod.rs`), Git delta & `GitBaseline` (`git.rs`), disk observers (`observe.rs`), and native OS watchers (`watch/mod.rs`, `watch/linux.rs`, `watch/macos.rs`).
- `src/exec/`: action execution, staging, archive extraction, builtin ops, and mapped-test protocol.
- `src/starlark/`: Starlark dialect, builtins, evaluator, and span-free per-export `.bzl` digest extractor (`bzl_exports.rs`).
- `src/repo/`: `RepoGraph`, `RepoResolver`, and `find_repo_root` (`mod.rs`), resolver state machine (`resolve.rs`), manifest/lock parsing (`manifest.rs`), Git fetching (`git_fetch.rs`), and read-only inspection/conflict diagnostics (`inspect.rs`).
- `src/cli/`: argument parsing (`mod.rs`), UI mode detection (`ui.rs`), client-side `UiEvent` renderer (`progress.rs`), and stdout/stderr formatters (`render.rs`).
- `src/engine/`: runtime/session wiring (`mod.rs`), DAG action execution (`action_dag.rs`, `exec_action.rs`), queries (`query/mod.rs`, `query/parser.rs`, `query/graph.rs`), batched materialization (`materialize.rs`), testing (`testing.rs`, `mapped_test.rs`), and bounded nested scheduler (`scheduler.rs`).
- `src/daemon/`: Unix-socket facade (`mod.rs`), framed wire protocol (`protocol.rs`), thin client (`client.rs`), and resident server (`server.rs`).
