# Weld

**One native, reproducible build graph across your Git repositories.**

Weld is a single native binary written in Blood — no JVM, **`10.96 MiB`** (`11,496,120 B`) on Linux x86_64 (`13.04×` smaller than Buck2's `142.95 MiB`). Like Buck2 and Bazel, it gives you hermetic, cross-language builds with content-addressed caching and early cutoff, while being built from the ground up for Git, ephemeral CI/CD runners, global binary installs, and declarative persistent services\* (configs, sandboxing\*, and secrets\*).

> \* Items marked with `*` are planned and not yet implemented.

---

## 1. Persisted build graph & Git-integrated watcher

Instead of holding the computation graph solely in volatile daemon RAM and rebuilding from the bottom up after every restart, Weld persists its graph and baseline in SQLite (`weld-out/graph.db`).

- **Top-down Git invalidation:** On restart or in CI, Weld checks the saved Git baseline and previously dirty paths directly — no external Watchman daemon required. In daemon mode, a resident OS watcher plus `.git` metadata stamps skip `git status` entirely when nothing changed.
- **CI/CD-first without losing local speed:** On a `1,500`-target graph (`mixed_1500_unique`), post-restart warm no-op finishes in **`245.0 ms`** vs Buck2's **`7,614.7 ms`** (**`31.1×` faster**). Locally, post-reply `Ledger.flush()` and an async background trash worker keep interactive incremental builds fast (`62.6 ms` on `N=100` vs Buck2 `71.4 ms`).

Details: [design/persisted-graph.md](design/persisted-graph.md).

---

## 2. Batched granular computation (`ctx.actions.map`)

Standard build tools force a bad choice for large test suites: run one monolithic action (rerunning all `N` tests on any edit) or emit `N` separate actions (paying process startup, runtime boot, or compilation setup `K` times for `K` dirty tests).

Weld's `ctx.actions.map` caches verdicts **per individual test case** while executing only the `K` dirty cases together in **one** batched process (or bounded batches).

- **Analytical example (`N = 100`, `15 s` shared startup + `5 s`/test, `K = 10` dirty):** **`65 s`** batched vs `200 s` unbatched (`3.1×` faster) and `515 s` monolithic (`7.9×` faster). At `K = 26`, naive unbatched actions already exceed the monolithic cost (`520` vs `515` CPU-s).

Details: [design/batched-actions.md](design/batched-actions.md).

---

## 3. Stricter native sandbox (and parallel tests without port clashes)

On Linux, Weld isolates every action in-process with no external `bwrap` helper and no mount namespace overhead (`+4.76 ms` across `100` actions — `48 µs`/action):

- **`weld build`:** Locks each process to a kernel-enforced **file allowlist** (`Landlock`) covering only declared inputs, outputs, `$TMPDIR`, and runtime libraries, plus a kernel **socket filter** (`seccomp-bpf`) blocking all IP and loopback networking.
- **`weld test` / `map`:** Applies the same file allowlist plus a **private loopback-only virtual network** (`CLONE_NEWUSER` / `CLONE_NEWNET`). Tests cannot reach the internet or host `localhost`, and **parallel tests can bind the exact same port** (`20/20` binding `127.0.0.1:18080` in `245.2 ms`) with zero port collisions or port-picker boilerplate.

Details: [design/sandbox.md](design/sandbox.md).

---

## 4. CI/CD scalability & REAPI v2

Weld includes a standard REAPI v2 client supporting **remote caching**, **remote execution** (`--remote-exec`, `--remote-platform`), **TLS** (`grpcs://`, `https://`, `--remote-tls`, `--remote-ca-cert`; never downgrades to cleartext), and CLI-only `--remote-header` auth metadata.

- **Build-without-the-Bytes (BwtB) & lazy recovery:** Remote hits return digests only and hydrate blobs on demand (including remote-to-remote BwtB via `FindMissingBlobs`). If a backing cache evicts a blob mid-build, Weld replays only that single producer inside the same invocation — so unchanged base layers stay skipped without pinning evicted intermediates forever.
- **GitHub Actions integration:** Pair with [`ravi-upadhyay-pi/setup-ci`](https://github.com/ravi-upadhyay-pi/setup-ci) and [`ravi-upadhyay-pi/reapi-cache`](https://github.com/ravi-upadhyay-pi/reapi-cache) to stay well inside GitHub's `10 GiB` cap and `100` calls/min metadata limit.
  - Real `kids-learning` webapp (`523` targets): warm `v0.5.1` CI build ran in **`8.8 s`** (`1,522` cached, `413` executed), `15/15` tests in **`16.9 s`**, adding only **`4.43 MiB`** (`0.07 MiB` delta pack) to the cache (down from `2m 43s` cold baseline).
- **Sparse external Git checkouts:** External `git_dep` repositories clone blobless (`--filter=blob:none`), checking out only `**/BUILD`, `**/*.weld`, and `/BUILD.lock` initially and fetching individual source files lazily only when needed.

Details: [design/remote-cache-ci.md](design/remote-cache-ci.md).

---

## 5. Light local disk usage

- **Read-only hardlinks & split executable store:** Materialized outputs in `weld-out/gen/` hardlink directly to read-only CAS blobs (`50 identical 1 MiB outputs` take **`1.42 MiB`** on `1` inode vs Buck2's `53.54 MiB`). Executables live directly in `cas/exec/` (`0o555`) with zero cross-bucket duplication.
- **Always-on frontier retention & daily auto-prune:** Weld keeps active repos, requested outputs, and their direct boundary inputs from pinned external repos, dropping reconstructible upstream intermediates automatically (decoupled from sandbox mode, so macOS and Windows get it too). Daily `prune_if_due` cleans blobs older than `stale_days` (default `14`) and runs `VACUUM` automatically when SQLite freelist bytes reach `16 MiB`.
- **Real numbers:**
  - `100` Rust rebuilds (`rust_100x_rebuilds`): **`7.49 MiB`** after `weld clean --stale 0` vs Cargo `11.14 MiB` (single profile, `-32.7%`) and `29.04 MiB` (4 `RUSTFLAGS`, `-74.2%`, no built-in GC).
  - `rules-rolldown`: `19.68 GiB` → **`5.60 GiB`** (`-71.5%`).
  - `kids-learning`: `6.88 GiB` → **`3.01 GiB`** (`525.5 MiB` exact single-config frontier, `13.4×` smaller).

Details: [design/storage-and-frontier.md](design/storage-and-frontier.md).

---

## 6. Branch-tracked dependencies & `BUILD.lock`

Declare repository metadata and targets in the **same root `BUILD`**. Each `git_dep` accepts a fixed `rev`, one `branch`, or a `branches` map keyed by the active Git branch (exact match, `*` wildcard, or `default` fallback):

```text
repo(name: "my_app")
git_dep(
    name: "shared_ui",
    url: "https://github.com/alice/shared-ui.git",
    branches: {"dev": "dev", "release": "stable", "*": "*", "default": "main"},
)
```

An existing pin in `BUILD.lock` **always wins** during builds — only `weld lock` and `weld update [name]` query remotes and rewrite `BUILD.lock`. Use `weld --locked` in CI to reject drift.

---

## 7. Multi-repo workspaces (`BUILD` + `weld ws`)

Weld uses no separate `WORKSPACE` or `MODULE.bazel` file. Put `workspace(...)` in the parent directory's `BUILD` file (or generate it with `weld ws init`):

```text
workspace(
    vcs: "git",
    main_branch: "main",
    ws_branch: "dev",
    gh: Gh {
        owner: "alice",
        host: "github.com",
        protocol: "ssh",
        visibility: "private",
        license: "Apache-2.0",
        template: "repo-template",
    },
)
```

Immediate child repositories are discovered by their declared `repo(name: ...)` (not directory name) and automatically override matching `git_dep` pins for monorepo-style cross-repo edits and tests.

```sh
weld ws init my-ws --owner alice --main-branch main --ws-branch dev --template repo-template
weld ws init my-ws --but              # GitButler-compatible workspace mode
cd my-ws
weld ws add my-app && weld ws add shared-ui
weld ws status                        # Git branches & dirty files
weld ws worktree new feat-auth --repos my-app
weld ws gh add new-service --weld     # Create & clone via GitHub CLI
```

Details: [design/workspaces-and-deps.md](design/workspaces-and-deps.md).

---

## 8. Global tool installs & persistent services\*

Install any target returning `RunInfo` into `~/.local/bin` (from the current repo or directly from `--git URL --rev REV`), atomically with rollback on failure:

```sh
weld install //examples/catalog:catalog_tool --name word-catalog
# Installed word-catalog at ~/.local/bin/word-catalog (sandbox: unsandboxed)
weld install --list
weld uninstall word-catalog
```

Planned extensions (`*`):
- **Sandboxed `weld install`\*:** Opt-in `permissions` on `RunInfo` enforced via `weld` directly (no separate wrapper binary) using the same Linux file allowlist and network filters.
- **Unified `RunInfo` services\*:** Add an optional `service` field to any `RunInfo` target (no separate service rule family) to generate hardened `systemd` units, cross-OS `age`-encrypted secrets\* decrypted into RAM-only `tmpfs`, and atomic generation deploys\*.

Details: [design/install-and-services.md](design/install-and-services.md).

---

## 9. Supported languages & package generators

| Language | Rules | Example |
| --- | --- | --- |
| Blood | [rules/blood/defs.weld](rules/blood/defs.weld) | [Catalog](examples/catalog/) |
| Rust (Cargo) | [rules/rust/defs.weld](rules/rust/defs.weld) | [Cargo crates](examples/languages/rust/) |
| Go | [rules/go/defs.weld](rules/go/defs.weld) | [Go modules](examples/languages/go/) |
| TypeScript / JavaScript (npm / Rolldown) | [rules/npm/defs.weld](rules/npm/defs.weld) · [rules-rolldown](https://github.com/ravi-upadhyay-pi/rules-rolldown) | [npm packages](examples/languages/npm/) |
| C and C++ | [rules/cc.weld](rules/cc.weld) | [Mixed libraries](examples/languages/cc/) |
| Zig | [rules/zig.weld](rules/zig.weld) | [Module graph](examples/languages/zig/) |
| Java & Kotlin (JVM) | [rules/jvm.weld](rules/jvm.weld) | [Mixed JVM](examples/languages/jvm/) |
| Haskell | [rules/haskell.weld](rules/haskell.weld) | [Libraries](examples/languages/haskell/) |

Explicit sync tools read ecosystem lockfiles and emit plain, pinned `BUILD` targets (no implicit registry solver during builds):

```sh
weld run @weld_rules//rules/rust:sync -- third_party/rust  # Cargo.toml
weld run @weld_rules//rules/go:sync -- third_party/go      # go.mod
weld run @weld_rules//rules/npm:sync -- third_party/npm    # package.json
```

---

## 10. Benchmark snapshot (vs Buck2)

Measured on Linux x86_64 (`64` CPUs, `/tmp/` `ext4` unless noted). Buck2 ran local actions **unsandboxed**; Weld ran with its **native strict sandbox** (except `rustc_mixed`, where both ran unsandboxed).

| Metric | Buck2 | Weld | Comparison |
| --- | ---: | ---: | --- |
| Release binary (Linux x86_64) | `142.95 MiB` | **`10.96 MiB`** | `13.04×` smaller |
| `N=100` cold (daemon + build) | `278.39 ms` | **`159.83 ms`** | `1.74×` faster |
| `N=100` daemon 1-file inc | `71.43 ms` | **`62.62 ms`** | `1.14×` faster |
| `mixed_1500_unique` cold (`ext4` / `tmpfs`) | `7,788.6` / `6,999.6 ms` | **`5,904.8` / `5,181.8 ms`** | `1.32×` / `1.35×` faster |
| `mixed_1500_unique` post-restart warm | `7,614.7 ms` | **`245.0 ms`** | `31.08×` faster |
| `mixed_1500_unique` daemon `VmRSS` | `317.2 MiB` | **`65.5 MiB`** | `4.85×` smaller |
| `mixed_1500_unique` cold disk (alloc) | `60.2 MiB` | **`13.7 MiB`** | `4.41×` smaller |
| `50 identical 1 MiB outputs` (alloc) | `53.54 MiB` | **`1.42 MiB`** | `37.66×` smaller |
| `mixed_1500_unique` daemon warm no-op | **`25.6 ms`** | `62.2 ms` | Buck2 `2.43×` |
| `mixed_1500_unique` leaf edit (`998` inputs) | **`201.2 ms`** | `280.1 ms` | Buck2 `1.39×` |
| `rustc_mixed` cold (`201` crates, both `off`) | **`7,039.2 ms`** | `8,253.7 ms` | Buck2 `1.17×` |

Where Buck2 still leads: hot-daemon warm no-op and large-fan-in in-place leaf edits (no input staging), `rustc_mixed` raw compile latency (no `.rmeta` pipelining yet), Starlark ecosystem maturity, and hyperscale monorepo tooling (EdenFS).

Full fixtures, `rustc_mixed`, `10k`/`25k` linear scaling, and analytical models: [design/benchmarks.md](design/benchmarks.md).

---

## 11. Quick start

GitHub [releases](https://github.com/ravi-upadhyay-pi/weld/releases) ship `weld-linux-x86_64`, `weld-linux-aarch64`, `weld-macos-aarch64`, `weld-windows-x86_64.exe`, and `SHA256SUMS.txt`.

```sh
set -eu
version=0.5.1
base="https://github.com/ravi-upadhyay-pi/weld/releases/download/v$version"
bin=$(mktemp -d)
(
  cd "$bin"
  curl -fsSLO "$base/weld-linux-x86_64"
  curl -fsSLO "$base/SHA256SUMS.txt"
  grep '  weld-linux-x86_64$' SHA256SUMS.txt | sha256sum --check --strict -
  mv weld-linux-x86_64 weld && chmod +x weld
)
export PATH="$bin:$PATH"
weld --locked test //...
```

**Build from source** (requires a release `weld` binary, Git, Python 3, Clang 16+, and a linker):

```sh
weld run //rules/blood:bootstrap -- --fetch --out .blood/bootstrap
mkdir -p .blood/bin
weld build //:weld --out .blood/bin/weld
export PATH="$PWD/.blood/bin:$PATH"
```

---

## 12. Design & specification index

| Document | Topic |
| --- | --- |
| [design/spec.md](design/spec.md) | Normative specification: `BUILD`, `BUILD.lock`, `.weld.local`, Weldlang, CLI, runtime contracts |
| [design/architecture.md](design/architecture.md) | Incremental build contract, three logical stores, top-level module map |
| [design/persisted-graph.md](design/persisted-graph.md) | SQLite `DELETE` mode, `Ledger`, `ServeStep`, async `trash_worker`, Git reconciliation |
| [design/sandbox.md](design/sandbox.md) | Native two-mode Linux sandbox (`Landlock`, `seccomp-bpf`, private loopback, `vfork`) |
| [design/batched-actions.md](design/batched-actions.md) | `ctx.actions.map` discovery, per-case pass cache, batching cost model |
| [design/remote-cache-ci.md](design/remote-cache-ci.md) | REAPI v2 cache & execution, TLS, headers, BwtB, eviction recovery, GitHub Actions |
| [design/storage-and-frontier.md](design/storage-and-frontier.md) | RO hardlinks, `cas/exec`, always-on frontier retention, sparse Git, auto-prune, SSD wear |
| [design/workspaces-and-deps.md](design/workspaces-and-deps.md) | Unified root `BUILD`, `git_dep`, `BUILD.lock`, `weld ws`, override precedence |
| [design/weldlang.md](design/weldlang.md) | Embedded typed language, cone separation, per-symbol BLAKE3 hashing |
| [design/install-and-services.md](design/install-and-services.md) | `weld install`, planned\* sandboxed CLIs, unified `RunInfo` services, `age` secrets |
| [design/benchmarks.md](design/benchmarks.md) | Full benchmark fixtures, `mixed_1500`, `rustc_mixed`, `10k`/`25k` scale, CUJ framing |
