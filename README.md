# Weld

Weld is a fast, CI-friendly incremental build system written in Rust. It evaluates Starlark build definitions (`BUILD`, `.bzl`, `WELD`), persists the fine-grained dependency graph in SQLite, and supports cold-runner CI acceleration via compressed graph snapshots, Git delta invalidation, Build-without-the-Bytes REAPI v2 remote caching, and a resident workspace daemon.

Run Weld only on repositories and tools you trust. Actions execute in isolated per-action staging directories (`weld-out/exec/`), not an OS container sandbox.

## Features

- **Persistent DICE-style incremental graph:** Stores target analysis, action results, and test verdicts in `weld-out/graph.db` so fresh processes skip Starlark evaluation and unchanged actions in O(changed) work.
- **Cold CI acceleration:** `weld state save` and `weld state restore` transfer gzipped graph snapshots between CI runners; Git delta reconciliation validates relocated or shallow checkouts without re-hashing unchanged trees.
- **Parallel topological execution:** Executes ready actions across all available cores with content-addressed local CAS (`0444`/`0555` hardlinks), immutable `TreeCache`, and early cutoff on identical output digests.
- **Build-without-the-Bytes (REAPI v2):** Built-in `h2c` client (`--remote-cache`, `--remote-cache-upload`, or `cache(...)` in `.weld.local`) keeps remote action-cache hits lazy until staging or final materialization, batches directory reads/probes, caps concurrent connections, and retries transient `UNAVAILABLE` errors.
- **Adaptive UX modes:** `--ui=auto|interactive|agent|ci|quiet` auto-detects terminals, AI agents, and CI environments (including GitHub Actions annotations), keeping data strictly on stdout and progress/summaries/failures on stderr.
- **Query parity:** `uquery` (declared targets across all `select()` branches), `cquery` (configured targets respecting `select()` and skipping incompatible targets), and `aquery` (action graph `kind`, `inputs`, `outputs`, `deps`, `rdeps`).
- **Declarative Starlark manifests:** Repositories declare metadata, toolchains, persistence (`persistence(mode = ...)`), watcher backend (`watcher(mode = ...)`), and pinned `git_dep` dependencies in `WELD`; machine-local overrides live in `.weld.local`. `.gitignore` is the single source of truth for ignored paths.
- **Keyed incremental tests:** `mapped_test_rule` caches and reruns individual test cases with optional batching (`WELD_MANIFEST`, `WELD_REQUEST`, `WELD_REPORT`).
- **Workspace inspection:** `weld repo inspect --json` and `weld workspace status --json` expose structured dependency metadata for external workspace managers.

## Quick start

```console
weld build //...
weld test //...
weld run //:app -- --help
weld uquery 'deps(//:app)'
weld cquery 'deps(//:app)'
weld aquery 'kind("run", deps(//:app))'
```

Useful flags:

- `--show-output` / `--show-outputs`: print materialized output paths per built target on stdout.
- `--out PATH`: copy a single materialized file output atomically to `PATH` (preserving executable permissions).
- `--override REPO=PATH`: override a `git_dep` with a local checkout.
- `-c SECTION.KEY=VALUE`: override a repository configuration key.
- `--ui auto|interactive|agent|ci|quiet`: control stderr progress, colors, truncation, and CI annotations (or set `WELD_UI`).
- `--persistence always|on-demand|on-success`: control when dirty graph overlays and CAS stamps flush to SQLite (or configure `persistence(mode = ...)` in `WELD`/`.weld.local`). Run `weld state flush` to persist an `on_demand` daemon overlay immediately.
- `--watcher auto|os|vcs`: choose native OS watching (Linux `inotify`, macOS `FSEvents`) or Git delta checks (or set `WELD_WATCHER` / `watcher(mode = ...)`).
- `--no-daemon`: run directly in the current process instead of reusing the resident workspace daemon (`weld daemon start|stop|status`).
- `--json` / `--stats-json FILE`: emit machine-readable results and incremental counters (`baseline_mode`, `starlark_build_evals`, `actions_executed`, `action_cache_hits`, `action_cache_local_hits`, `action_cache_remote_hits`).
- `--remote-cache HOST:PORT` / `--remote-cache-upload`: read/write REAPI v2 action cache and CAS.
- `--locked` / `--offline`: enforce `WELD.lock` and disable network fetches.

## Build and test Weld itself

Weld is self-hosting:

```console
weld build //:weld --show-output
weld test //...
weld test //examples/catalog:check
```

## CI state snapshots

Save a compressed graph snapshot after a clean build on a trusted branch (flushing any live daemon overlay first):

```console
weld state save baseline.sqlite.gz
```

Restore it on a fresh runner checkout before running `weld build` or `weld test`:

```console
weld state restore baseline.sqlite.gz
weld test //... --json
```

Only restore snapshots from trusted CI builds. For GitHub Actions, see [ravi-upadhyay-pi/setup-ci](https://github.com/ravi-upadhyay-pi/setup-ci) (`weld/` action).

## Repository layout

- `WELD`: repository manifest (`repo(...)`, `git_dep(...)`, `local_dep(...)`, `cache(...)`, `persistence(...)`, `watcher(...)`) or enclosing workspace manifest (`workspace(...)`, `local_repo(...)`).
- `WELD.lock`: optional JSON lockfile generated by `weld lock`.
- `.weld.local`: optional untracked machine/CI config (`cache(...)`, `config(...)`, `local_repo(...)`, `persistence(...)`, `watcher(...)`).
- `weld-out/`: Weld-owned build state (`graph.db`, `cas/`, `trees/`, `ac/`, `exec/`, `gen/`, `logs/`). Keep out of version control.

See [DESIGN.md](DESIGN.md) for architecture and invariants.
