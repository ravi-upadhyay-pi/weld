# Weld

Weld is a native, content-addressed build system written in Rust. Like Bazel and Buck2, it builds, tests, runs, and queries dependency graphs hermetically — without a JVM.

It supports the full daily workflow out of the box: incremental `build`, `test`, and `run`; `uquery`, `cquery`, and `aquery`; a resident daemon with native file watching; `--watch` mode; remote caching; and action sandboxing. On Linux 5.13+, actions run inside a pure-Rust Landlock sandbox with no root and no containers. Each action can read only its declared inputs, staging directory, and core read-only system roots — blocking undeclared reads of `$HOME`, sibling repos, and the rest of your repository.

---

## Why Weld

- **Persisted build graph & CI-first incremental builds:** Daemon-only engines lose their graph on restart or on fresh CI runners. Weld saves the graph alongside its Git commit, so cold processes and fresh CI runners verify only what changed.
- **Batched incremental tests (`ctx.actions.map`):** Traditional build tools re-run whole test files or pay startup cost per test. Weld caches verdicts per test case and runs only dirty cases together in one batch.
- **Ultra-lean REAPI v2 caching for GitHub Actions:** Lazy downloads and automatic eviction recovery pair with [`setup-ci`](https://github.com/ravi-upadhyay-pi/setup-ci) and [`reapi-cache`](https://github.com/ravi-upadhyay-pi/reapi-cache) to cache a real Rust + npm web app in **~42 MiB** inside GitHub's free 10 GiB cache.
- **Branch-tracked dependencies with reproducible locks:** Follow upstream repos by commit, stable branch, or declarative branch map (`dev -> dev`, fallback `main`). Builds stay pinned to `WELD.lock` until you run `weld update`.
- **Monorepo ergonomics across separate Git repos:** Drop a `WELD` file in a parent folder (or use [`ww`](https://github.com/ravi-upadhyay-pi/weld-workspace)) to build across local checkouts, manage GitHub repos like folders, and create multi-repo worktrees.
- **Light on disk and remote cache:** Frontier scoping keeps only your workspace outputs and the boundary artifacts consumed from upstream repos. Unused stale artifacts are reclaimed automatically.
- **Global tool installs (`weld install`):** Install any runnable target into `~/.local/bin` from a local repo or Git URL — just like `cargo install` or `npm install -g`.
- **Faster than Buck2 — locally and in CI:** Cold builds run **1.39×** faster locally (**1.4–4.5×** faster on cold CI), and warm daemon no-ops hit **`6 ms`** vs Buck2's `29 ms`.

---

## Quick start

Prebuilt binaries for Linux (`x86_64`, `aarch64`), macOS (`aarch64`), and Windows (`x86_64`) are published under [`weld-latest`](https://github.com/ravi-upadhyay-pi/weld/releases/tag/weld-latest).

```console
weld build //...
weld test //...
weld run //:app -- --help

weld uquery 'deps(//:app)'
weld cquery 'deps(//:app)'
weld aquery 'kind("run", deps(//:app))'

weld build --watch //...
weld test --watch //...
weld run --watch //:dev_server

weld lock
weld update
weld install //:app
weld install --git https://github.com/ravi-upadhyay-pi/weld-workspace.git //:ww
```

---

## 1. Persisted Build Graph & CI-First Execution

Daemon-only engines (Bazel, Buck2) keep their dependency graph only in RAM. If the daemon exits — or whenever a fresh CI runner boots — they lose that graph and re-parse build files, re-analyze targets, and re-hash inputs from the bottom up.

Weld persists its build graph on disk together with the exact Git commit it was built at. Locally, a resident daemon (`inotify` on Linux, `FSEvents` on macOS) keeps hot graph nodes in RAM for millisecond no-ops. Even without a daemon, a fresh CLI process asks Git what changed since the saved commit, invalidates only the affected subgraph, and verifies requested targets top-down.

In CI, restoring a compact compressed graph snapshot (~5–6 MiB) gives every fresh ephemeral runner the exact same VCS-driven invalidation as a warm local machine.

```console
# Export and restore build graph state across ephemeral CI runners:
weld state save graph.sqlite.gz
weld state restore graph.sqlite.gz

# Force one-shot VCS mode (no daemon) or explicit VCS reconciliation:
weld --no-daemon build //...
weld --watcher vcs build //...
```

| Scenario (interactive SolidJS learning-games web app) | Wall time | Work done |
|---|---:|---|
| Warm no-op (resident daemon, OS watcher) | **`41 ms`** | 0 hashed, 0 build-file evals, 0 actions |
| Warm no-op (fresh process, no daemon, persisted graph + Git delta) | **`67 – 169 ms`** | 0 hashed, 0 build-file evals, 0 actions (`//:site` / `//...`) |
| Cold CI runner + restored `6.3 MiB` graph snapshot (0 edits) | **`0.71 – 1.70 s`** | 0 build-file evals, 0 target re-analyses |
| Cold CI runner + restored snapshot (1-file PR edit) | **`5.26 – 7.50 s`** | 0 build-file evals, 1 file hashed, only edited bundle rebuilt |

---

## 2. Batched Incremental Tests (`ctx.actions.map`)

Traditional build systems treat a test file as one atomic action. Edit one helper function, and every test in that file re-runs.

Languages with symbol-level dependency tracking (such as [Blood](https://github.com/ravi-upadhyay-pi/rules-blood)) know *exactly* which tests depend on an edited function. Splitting each test into a separate dynamic action (the best Buck2 can express) falls short because each dirty test runs in its own action and pays compiler, linker, or runtime startup every time. On fast unit tests, that per-test overhead is slower than running the whole file in one batch.

Weld adds **batched granular mapping (`ctx.actions.map`)**:
1. Discover each test case and its exact upstream symbol dependencies.
2. Reuse cached verdicts for untouched test cases immediately.
3. Run **only** the dirty test cases together in **one single batch** (paying startup once).
4. Merge the fresh verdicts back with cached verdicts into one clean per-target report.

Measured on a 12-test Blood suite (`rules-blood`; unbatched column shows cumulative time across separate per-test invocations):

| Suite & change | Monolithic (all 12 in 1 run) | Unbatched per-test (separate run per dirty test) | Weld `ctx.actions.map` (dirty cases in 1 batch) |
|---|---:|---:|---:|
| Fast unit tests — 1/12 dirty | `0.97 s` (12 run) | `0.96 s` (1 run) | **`1.50 s`** (1 run, 11 cached) |
| Fast unit tests — 6/12 dirty | `0.97 s` (12 run) | `5.77 s` (**5.9× slower** than monolithic) | **`1.49 s`** (1 batch, startup paid once) |
| Compute-heavy tests (~3.5 s/test) — 1/12 dirty | `7.95 s` (12 run) | `4.41 s` (1 run) | **`4.92 s`** (**1.6× faster** than monolithic) |
| Compute-heavy tests (~3.5 s/test) — 3/12 dirty | `7.95 s` (12 run) | `13.23 s` (**1.7× slower** than monolithic) | **`4.96 s`** (**2.7× faster** than unbatched) |
| Slow integration/browser tests (12 × 30 s) — 1/12 dirty | `6 min` (12 run) | `~31 s` (1 run) | **`~31 s`** (**~12× faster**, 11 cached in `0 ms`) |

On trivial sub-second unit suites, `ctx.actions.map` pays a fixed ~0.5 s discovery/batch step, so monolithic execution is slightly faster; it still prevents the 5.9× unbatched blowup and pulls far ahead as soon as individual tests take seconds or minutes. On the real `rules-blood` test suite (`//tests:runner_tests`), a 1-line edit skips **30/31** compiled IR shards and runs only **1/14** test cases.

---

## 3. REAPI v2 Caching & Native GitHub Actions CI

Weld speaks standard REAPI v2 (`--remote-cache`, `--remote-cache-upload`) with lazy downloads (Build-without-the-Bytes). Remote cache hits download only the bytes actually needed by a local action or final output (`--no-materialize` skips final output downloads too).

If a remote artifact was evicted under LRU pressure, Weld does not fail the build. It transparently rebuilds only the missing producer. That lets remote caches like [`reapi-cache`](https://github.com/ravi-upadhyay-pi/reapi-cache) skip eager startup validation probes (`0 ms` validation overhead) and keep GitHub Actions API calls minimal.

Add one step to GitHub Actions via [`setup-ci`](https://github.com/ravi-upadhyay-pi/setup-ci):

```yaml
- uses: ravi-upadhyay-pi/setup-ci/weld@main
  env:
    POST_JOB_STATUS: ${{ job.status }}
- run: weld build //... && weld test //...
```

### Real-world CI scale & GitHub's 10 GiB cap

Measured on an interactive SolidJS learning-games web app (building the full Rolldown Rust bundler and SolidJS compiler plugin from source):

- **Scale:** **437** transitive Rust crates, **33** npm package targets, **135** TS/TSX/CSS source files, **557** media assets, **997** transitive targets, and **2,386** build actions (`4,578 MiB` / `4.47 GiB` raw outputs).
- **Remote cache size (frontier upload):** **`41.84 MiB` zstd** (`108 MiB` raw, `737` blobs) — **20.8× smaller** than uploading all intermediates (`868.6 MiB` zstd, `31,113` blobs).
- **GitHub Actions RPCs:** **1 compressed archive ("pack")** and **2 metadata calls** on cold upload; **2–9 metadata calls** on PR rebuilds (well below GitHub's 100/min rate limit).
- **10 GiB cap capacity:** A full cold baseline uses `< 0.5%` of GitHub's 10 GiB repo limit. Each PR adds only a **`~7–50 KiB`** delta pack plus a **`~6 MiB`** graph snapshot, comfortably supporting hundreds of branches and thousands of PR runs with zero throttling.
- **Chunk packing order:** `reapi-cache` groups blobs by package path alongside dedicated directory-tree chunks (`:trees`) and merges nearby reads into coalesced HTTP `Range:` requests. Benchmarked against topological and DFS post-order DAG packing on the same 997-target graph, package-path ordering needed **2× fewer range requests** and **3× fewer bytes** (`2.53 MiB` vs `7.62 MiB`) for warm-graph direct outputs while still hitting **97–99%** chunk utilization on full closures. It also keeps `reapi-cache` 100% standard REAPI v2 for Weld, Buck2, and Bazel.

---

## 4. Branch-Tracked Dependencies & `WELD.lock`

External repositories do not need to be managed exclusively by manual commit hashes. In `WELD`, each `git_dep` can pin a commit, follow a stable release branch, or map your active Git branch dynamically to an upstream branch:

```python
repo(name = "my_app")

# 1. Exact commit pin
git_dep("third_party", "https://github.com/org/third-party.git", rev = "82713ab7...")

# 2. Fixed branch (like tracking a stable release line)
git_dep("rules_proto", "https://github.com/org/rules-proto.git", branch = "release")

# 3. Declarative branch map (internal repos follow matching branches)
git_dep(
    "shared_ui",
    "https://github.com/org/shared-ui.git",
    branches = {
        "dev": "dev",
        "release": "release",
        "*": "*",
        "default": "main",
    },
)
```

Commit `WELD.lock` for reproducible builds across every developer and CI runner:

```console
weld lock               # Lock newly added dependencies without bumping existing pins
weld update             # Refresh all branch-tracked dependencies and rewrite WELD.lock
weld update shared_ui   # Refresh only one named dependency
weld build --locked //...
```

Normal `weld build` and `weld test` runs stay pinned to `WELD.lock` until you explicitly run `weld update`.

---

## 5. Multi-Repo Workspaces (`WELD` + `ww`)

Place a `WELD` file in a parent workspace directory with `local_repo(...)` overrides to get a monorepo experience across separate Git repositories. Add a dependency repo to the workspace, and every downstream repo builds and tests against your local checkout immediately. Remove it, and downstream repos fall back cleanly to their remote pins.

[`weld-workspace` (`ww`)](https://github.com/ravi-upadhyay-pi/weld-workspace) manages the full workspace lifecycle:

```console
# Install ww globally from Git in one command:
weld install --git https://github.com/ravi-upadhyay-pi/weld-workspace.git //:ww

# Create a workspace with GitHub, branch, template, and GitButler defaults:
ww init my-ws --but --owner alice --main-branch main --ws-branch dev --template repo-template
cd my-ws

# Add repos — clones, checks out ws_branch, and wires WELD overrides:
ww add shared-ui
ww add my-app
ww status                        # Unified view: branches, dirty files, GitButler stacks, [weld:...] overrides

# Create, rename, or delete GitHub repos like folders in a monorepo:
ww gh add new-service            # Copies local or GitHub template ({{REPO_NAME}}, {{OWNER}}, {{MAIN_BRANCH}})
ww gh rename new-service core-api
ww gh remove core-api --yes

# Linked multi-repo worktrees (full or sparse) sharing Git object storage:
ww worktree new feat-auth --repos my-app
cd ../feat-auth
ww worktree add shared-ui        # Attach another repo on demand inside the worktree
cd ../my-ws
ww worktree list
ww worktree remove feat-auth

# Remove a repo when done — downstream repos fall back cleanly to their remote pin:
ww remove shared-ui
```

---

## 6. Light on Disk & Remote Cache (Frontier Retention)

Think of a Java service depending on `log4j`, or a web app depending on a Rust bundler like Rolldown. Your app needs only the final `log4j.jar` or `rolldown` binary — never the hundreds of intermediate `.class`, `.rlib`, or IR files used to compile that upstream dependency.

- **Remote cache (`upload_scope = "frontier"`, default):** Weld uploads only your mutable workspace outputs and the direct boundary artifacts consumed from immutable external repos.
- **Local disk (`storage(cas_retention = "frontier")`, opt-in):** Applies the same boundary pruning to `weld-out/` automatically after builds (default is `"all"`). On the 437-crate learning-games web app, `weld-out/` drops from **`3.56 GiB` to `268 MiB` (`13.6×` smaller)** while keeping **`67 ms`** one-shot no-ops and **`3.1 s`** incremental app rebuilds with zero Rust recompiles.
- **Automatic stale cleanup:** Because Weld always verifies top-down, artifacts untouched across all branches for weeks can be deleted safely. The resident daemon automatically sweeps cached artifacts untouched for 14 days (configurable via `storage(stale_cas_days = ...)`), or you can prune explicitly at any time:

```console
weld clean --stale        # Sweep cached artifacts older than stale_cas_days (default: 14 days)
weld clean --stale 0      # Prune unreferenced artifacts (and non-frontier intermediates when cas_retention = "frontier")
weld clean                # Remove weld-out/ completely
```

---

## 7. Global Tool Installs (`weld install`)

`weld install` installs any runnable target (`RunInfo`) onto your machine — like `cargo install` or `npm install -g` — from a local repository or directly from a Git URL:

```console
weld install //:my_cli
weld install --name ww --force //:weld_workspace
weld install --git https://github.com/org/tools.git --rev v1.2.0 --subdir cli //:tool

weld install --list
weld uninstall my_cli
```

- **Single-file binaries** (Rust, C/C++, Blood executables) install atomically into `~/.local/bin` (configurable via `install(bin_dir = ...)` or `--bin-dir`).
- **Multi-file tools** (Node.js CLIs, scripts with runtime data or fixed arguments) install as content-addressed bundles with a self-contained launcher wrapper.
- Installed tools are independent of `weld-out/` and keep working after `weld clean` or deleting the source checkout.

---

## 8. Supported Languages & Third-Party Packages

Weld already builds real Rust, C/C++, TypeScript/SolidJS web apps, Protobuf, and Blood repositories with hermetic third-party package workflows:

| Ecosystem | Repositories | Third-party dependency workflow |
|---|---|---|
| **Rust & Cargo** | [`third-party`](https://github.com/ravi-upadhyay-pi/third-party) | Hermetic Rust toolchain + **475** pinned Cargo crate targets (436 crates) generated from `rust/crates.toml` via `weld run //rust/sync:sync -- add <crate> <ver>` (zero crate sources checked in) |
| **TypeScript / SolidJS Web Apps & npm** | [`rules-rolldown`](https://github.com/ravi-upadhyay-pi/rules-rolldown), [`rolldown-plugin-solid`](https://github.com/ravi-upadhyay-pi/rolldown-plugin-solid), [`third-party-npm`](https://github.com/ravi-upadhyay-pi/third-party-npm) | Full Rolldown bundler + SolidJS + headless Chrome tests; versioned npm targets generated via `weld run @rules_rolldown//:npm -- add <package> --dir npm` (zero `node_modules` checked in) |
| **C/C++, Zig & Node.js** | [`third-party`](https://github.com/ravi-upadhyay-pi/third-party) | System C/C++ toolchain (`//:cxx`), pinned Zig + `wasm-ld`, and standalone Node.js LTS |
| **Protobuf** | [`rules-proto`](https://github.com/ravi-upadhyay-pi/rules-proto), [`third-party-proto`](https://github.com/ravi-upadhyay-pi/third-party-proto) | Strict unused-dependency checking across `.proto` targets |
| **Blood** | [`rules-blood`](https://github.com/ravi-upadhyay-pi/rules-blood), [`rules-blood-proto`](https://github.com/ravi-upadhyay-pi/rules-blood-proto) | Sharded LLVM IR compilation (`dynamic_output`) + symbol-level batched incremental tests (`ctx.actions.map`) |

Example `BUILD` targets using shared Cargo and npm dependencies:

```python
# Rust binary using Cargo crates from @third_party
load("@third_party//rust_rules:defs.bzl", "rust_binary")

rust_binary(
    name = "server",
    srcs = ["src/main.rs"],
    deps = [
        "@third_party//rust/anyhow/1.0.105:anyhow",
        "@third_party//rust/serde/1.0.230:serde",
    ],
)

# TypeScript / SolidJS web app using npm packages from @third_party_npm
load("@rules_rolldown//:defs.bzl", "rolldown_bundle", "rolldown_lib")

rolldown_lib(
    name = "web",
    srcs = ["app/index.tsx"],
    platforms = ["browser"],
    deps = [
        "@third_party_npm//npm/solid-js/2.0.6:solid-js",
        "@third_party_npm//npm/scopes/solidjs/web/2.0.6:web",
    ],
)

rolldown_bundle(
    name = "site",
    entry = ":web",
)
```

---

## 9. Benchmarks vs. Buck2 (and Why Weld Is Faster)

| Workload | Buck2 | Weld | Speedup |
|---|---:|---:|---|
| SolidJS web app (437 Rust crates) — local cold build | `129.2 s` | **`92.7 s`** | **1.39× faster** |
| SolidJS web app — warm no-op (no daemon / cold daemon) | `2.34 s` | **`169 ms`** | **13.8× faster** |
| `rules-rolldown` — warm no-op (resident daemon) | `29 ms` | **`6 ms`** | **4.8× faster** |
| `rolldown-plugin-solid` — cold GitHub Actions CI (0 cache) | `9m 13s – 11m 18s` | **`1m 56s – 2m 28s`** | **~4.5× faster** |
| SolidJS web app + Chrome tests — cold GitHub Actions CI | `5m 43s – 8m 34s` | **`2m 31s – 3m 32s`** | **~2.3–2.4× faster** |
| `rules-rolldown` (48 tests + Chrome) — cold GitHub Actions CI | `9m 41s – 14m 20s` | **`4m 10s`** | **~2.3–3.4× faster** |
| `rules-blood` — cold GitHub Actions CI | `2m 24s – 3m 23s` | **`1m 47s – 2m 18s`** | **~1.4–1.5× faster** |
| `reapi-cache` (macOS 15 arm64) — cold GitHub Actions CI | `46m 15s` | **`11m 43s`** | **3.9× faster** |

### Why Weld wins on both cold and incremental runs

- **Single-pass streaming archive extraction:** Archives (`.tar.gz`, `.tar.zst`, `.zip`) stream directly into content-addressed storage in one pass, skipping the unpack -> walk -> rehash -> delete double-I/O cycle.
- **In-memory builtin actions:** Roughly half of build actions (flag files, JSON specs, symlink/merged directories, copies) execute directly in memory without spawning a sandbox or hitting the action cache.
- **Critical-path scheduling:** Weld schedules actions in reverse-topological critical-path order using recorded action durations, launching heavy compilations and link steps first instead of FIFO order.
- **Fast output checks & granular `.bzl` invalidation:** Re-verifying 50–100 MB output binaries takes ~2 µs instead of full re-hashing, and per-export `.bzl` tracking ensures comment or helper edits never re-evaluate unrelated targets.
- **Lazy remote downloads + frontier caching:** Cold-cache rebuilds fetch only the blobs actually read (`6.77 MiB` vs `4.47 GiB` raw outputs on a cold-graph warm-cache rebuild — **676× less data**).

---

## 10. Where Weld Can Be Even Better

Weld delivers strong speed and hermeticity without day-to-day friction, and there are clear paths to push even further:

- **Eliminating host `/etc` and `/bin` from the sandbox:** Today, Linux Landlock grants read-only access to standard system roots (`/usr`, `/lib`, `/bin`, `/etc`) so dynamic loaders, TLS certificates, and `/bin/sh` work on any Linux host with zero setup. Moving to Linux user+mount namespaces with a minimal pinned sysroot (or static musl/Zig toolchains with bundled CA certs) can remove host `/bin` and `/etc` dependencies completely without hurting speed.
- **OS-enforced sandboxing on macOS and Windows:** Adding macOS Seatbelt / Endpoint Security and Windows AppContainer / Job Object isolation will bring Linux's kernel-level filesystem enforcement to every platform.
- **Single-file workspace config:** Merging `ww`'s `weld-workspace.toml` settings directly into `WELD` (or shipping workspace commands directly on top of Weld) will leave every repository and workspace with a single configuration format.
- **Broader language & IDE ecosystem:** First-class Go and Python rules, plus built-in `rust-analyzer`, `compile_commands.json`, and TypeScript IDE project sync.

---

## 11. When NOT to Use Weld

Consider Bazel, Buck2, or a language-native tool instead if you need:

- **Remote Build Execution (RBE):** Weld supports remote *caching* (REAPI v2), not distributed remote *execution*. All actions execute locally.
- **Kernel sandboxing on macOS or Windows today:** Linux 5.13+ enforces filesystem isolation via Landlock; macOS and Windows currently isolate actions in per-action staging directories without OS-level read blocking.
- **Drop-in Bazel or Buck2 rule compatibility:** Weld implements a lean Starlark dialect rather than the Bazel Central Registry or Buck2's prelude. Existing `BUILD`/`BUCK` rule sets require thin Weld rules.
- **Windows daemon or `--watch`:** Windows supports one-shot builds, tests, installs, and CI snapshots (via NTFS junctions and hardlinks), while the resident daemon and `--watch` are Linux/macOS-only today.
- **Turnkey IDE sync and mature community:** Weld is early-stage (`0.x`) without built-in IDE project generators yet. Weld also assumes trusted repositories and trusted CI graph snapshots.

---

## Configuration & Self-Hosting

Configuration precedence: `CLI flags` > `.weld.local` (repo-local, untracked) > `~/.config/weld/config.weld` (user global; override or disable with `WELD_CONFIG=""`) > `WELD` (repo manifest) > defaults.

Example `~/.config/weld/config.weld`:

```python
storage(
    stale_cas_days = 14,       # Auto-sweep cached artifacts untouched for 14 days
    cas_retention = "frontier", # Prune immutable external intermediates from local weld-out/
    daemon_max_nodes = 50000,  # Cap hot graph nodes kept in daemon RAM
)
sandbox(mode = "auto")
build(materialize = True)
install(bin_dir = "~/.local/bin")
ui(mode = "auto")
```

Weld builds and tests itself across Linux, macOS, and Windows:

```console
weld build //:weld --show-outputs
weld test //...
weld test //examples/catalog:check
```

See [DESIGN.md](DESIGN.md) for architecture and graph invariants.
