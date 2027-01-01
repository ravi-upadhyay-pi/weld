# Weld

Weld is a fast, content-addressed build system written in Rust. It models every source file, rule definition, target analysis, and build action as a dependency graph persisted in SQLite.

Most graph-based build systems keep their dependency graph only in RAM — great for a warm local daemon, slow every time a fresh CI runner starts. Weld persists the graph cleanly across processes and ships compact snapshots to cold CI runners, so both local builds and CI do work proportional to what actually changed.

## What makes Weld different

- **Persistent graph, fast without a daemon:** Target analysis, action digests, and test verdicts live in `weld-out/graph.db`. A fresh CLI invocation or cold CI runner restores a compressed snapshot (~5 MiB), asks Git (or the OS watcher) what changed, and verifies only the affected subgraph in O(changed) time.
- **Early cutoff at every boundary:** Edits to comments or unrelated exports inside `.bzl` rule files trigger zero target re-evaluations. When a build step emits identical output bytes, downstream actions stop immediately.
- **Lazy remote caching with eviction recovery and frontier scoping:** Over standard REAPI v2, Weld downloads only the bytes an action or final output actually needs (`--no-materialize` skips final output downloads too). Remote uploads default to `upload_scope = "frontier"` (caching mutable workspace outputs and boundary tools rather than immutable external intermediates), and `storage(cas_retention = "frontier")` trims local `weld-out/cas/` to the same frontier automatically. If a remote blob was evicted under LRU pressure, Weld transparently rebuilds only the missing producer — allowing remote caches to skip eager metadata probes.
- **Dynamic fan-out and batched incremental tests:** Rules can read an intermediate manifest to fan out per-shard compilation (`dynamic_output`), or split one test target into independently cached test cases executed in batches (`ctx.actions.map`).
- **Default-on Linux sandboxing:** On Linux 5.13+, build actions run inside a pure-Rust Landlock sandbox (no root, no containers) allowing only the staging directory, declared inputs, and system/tool roots while blocking undeclared reads of the repository and `$HOME` (`--sandbox=off` to disable).
- **Resident daemon and built-in `--watch`:** On Linux (`inotify`) and macOS (`FSEvents`), a background daemon keeps hot graph nodes in RAM (bounded by clock-sweep eviction back to SQLite) and powers `weld build --watch`, `weld test --watch`, and `weld run --watch` (restarting on changes, or streaming JSON-line notifications to persistent dev servers via `RunInfo(watch_notify = True)`).
- **Minimal, clean configuration:** Two build files (`WELD` and `BUILD`), `.gitignore` as the single source of truth for ignored paths, optional `.weld.local` and `~/.config/weld/config.weld`, and clean stderr output tailored for terminals, agents, and CI (`--ui`).

## Measured highlights

| Workload | Result | Notes |
|---|---|---|
| Warm no-op (daemon, `rules-rolldown`) | **`6 ms`** (`1 ms` engine) | Native `inotify` watcher |
| Warm no-op (fresh process, SQLite, no daemon) | **`72 ms`** | 0 files re-hashed |
| Cold CI runner + graph snapshot (0 edits / 1-file PR) | **`1.70 s`** / **`5.26 s`** | 0 Starlark evals, 1 file hashed |
| Remote cache with lazy downloads (4.58 GiB CAS) | **`6.77 MiB`** downloaded | 693× less data transferred |
| Sharded IR + semantic-cone tests (`rules-blood`, 1-line edit) | **`30/31`** shards skipped, **`1/14`** tests run | `dynamic_output` + `ctx.actions.map` |

## Quick start

```console
weld build //...
weld test //...
weld run //:app -- --help
weld install //:app
weld install --git https://github.com/org/repo.git --rev main //:tool
weld build --watch //...
weld test --watch //...
weld run --watch //:dev_server
```

Querying the declared, configured, and action graphs:

```console
weld uquery 'deps(//:app)'
weld cquery 'deps(//:app)'
weld aquery 'kind("run", deps(//:app))'
```

Common flags and commands:

- `--show-outputs` / `--out PATH`: print materialized output paths, or copy a single output atomically to `PATH`.
- `--no-materialize`: execute and cache actions/validations without writing final outputs to `weld-out/gen/`.
- `--sandbox auto|off`: control Linux Landlock action sandboxing (default `auto`).
- `--override REPO=PATH` / `-c SECTION.KEY=VALUE`: override a dependency with a local checkout or set a build config value.
- `--ui auto|interactive|agent|ci|quiet`: choose stderr rendering (`WELD_UI`).
- `--remote-cache HOST:PORT` / `--remote-cache-upload` / `--remote-cache-upload-scope frontier|all`: read/write REAPI v2 cache and choose frontier vs full upload scope.
- `weld install [TARGET]` / `weld uninstall NAME`: install single-file executables directly or multi-file runtime bundles into `~/.local/bin` (configurable via `install(bin_dir = ...)` or `--bin-dir`), from local targets or `--git URL [--rev REV]`.
- `--persistence always|on-demand|on-success`: control SQLite flush timing (`weld state flush` forces a flush).
- `--watcher auto|os|vcs` / `--no-daemon`: select OS watcher vs Git delta reconciliation, or run one-shot (`WELD_NO_DAEMON=1`).
- `--json` / `--stats-json FILE`: emit machine-readable output and incremental counters.
- `weld clean` / `weld clean --stale [DAYS]`: wipe `weld-out/`, or reclaim stale CAS/tree/AC entries (default 14 days; `0` prunes unreferenced entries only).
- `weld state save FILE.sqlite.gz` / `weld state restore FILE.sqlite.gz`: export/import CI graph snapshots (see [setup-ci](https://github.com/ravi-upadhyay-pi/setup-ci) for GitHub Actions).

## Configuration precedence

`CLI flags` > `.weld.local` (repo-local, untracked) > `~/.config/weld/config.weld` (user global, override path or disable with `WELD_CONFIG=""`) > `WELD` (repo manifest) > defaults.

Example `~/.config/weld/config.weld`:

```python
storage(stale_cas_days = 14, cas_retention = "frontier", daemon_max_nodes = 50000)
sandbox(mode = "auto")
build(materialize = True)
install(bin_dir = "~/.local/bin")
ui(mode = "auto")
```

## When NOT to use Weld

Weld makes deliberate tradeoffs. Consider Bazel, Buck2, or a native tool instead if you need:

- **Remote Build Execution (RBE):** Weld supports remote *caching* (REAPI v2), not distributed remote *execution*. All actions run on the local machine.
- **Kernel sandboxing on macOS or Windows:** Linux 5.13+ enforces filesystem isolation via Landlock; macOS and Windows currently isolate actions in per-action staging directories (`weld-out/exec/`) without OS-level filesystem enforcement.
- **Drop-in Bazel or Buck2 rule compatibility:** Weld implements a lean Starlark dialect rather than the Bazel Central Registry or Buck2's prelude. Existing `BUILD`/`BUCK` ecosystems require porting or thin Weld rules.
- **Windows daemon or `--watch`:** Windows supports one-shot builds, tests, and CI snapshots (via NTFS junctions and hardlinks), while the resident daemon and `--watch` are Unix-only today.
- **Turnkey IDE integration and mature ecosystem:** Weld is early-stage (`0.x`) with a small community and no built-in `rust-analyzer` / `compile_commands.json` / IDE sync plugins yet. Also note that Weld assumes trusted repositories and trusted CI snapshots.

## Repository layout & self-hosting

- `WELD`: repository contract (`repo(...)`, `git_dep(...)`, `local_dep(...)`) or workspace overrides (`workspace(...)`, `local_repo(...)` — managed by [weld-workspace](https://github.com/ravi-upadhyay-pi/weld-workspace)).
- `BUILD` / `*.bzl`: Starlark target declarations and rule definitions.
- `WELD.lock`: optional JSON lockfile generated by `weld lock` (`--locked`, `--offline`).
- `weld-out/`: Weld-owned build state (`graph.db`, `cas/`, `trees/`, `ac/`, `exec/`, `gen/`, `logs/`).

Weld builds and tests itself:

```console
weld build //:weld --show-output
weld test //...
weld test //examples/catalog:check
```

See [DESIGN.md](DESIGN.md) for architecture and graph invariants.
