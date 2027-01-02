# <img src="assets/icon.svg" alt="" width="36" height="36" align="absmiddle">&nbsp;Weld

**A single-binary build system with a persisted graph, Git-native invalidation, and zero-helper Linux sandboxing.**

Weld brings Bazel and Buck2's core superpowers — hermetic, cross-language builds, content-addressed caching, early cutoff, and REAPI v2 remote caching and execution — into one standalone ~11 MiB native binary. Unlike daemon-only engines whose graph lives strictly in volatile RAM, Weld saves its dependency graph and Git baseline to SQLite so restarted laptops and ephemeral CI runners skip cold re-analysis and local re-execution without an external remote-execution cluster.

| **245 ms** | **11.26 MiB** | **~48 µs/action** | **0 external daemons** |
| :---: | :---: | :---: | :---: |
| Post-restart warm build<br>*(vs 7.61 s local Buck2, no RE — [details](#benchmarks-vs-buck2))* | Standalone native binary<br>*(v0.6.0 vs 142.95 MiB Buck2)* | In-process Linux sandbox<br>*(+4.8 ms across 100 actions)* | Links only libc/libm<br>*(no JVM or Watchman)* |

<sub>Early release (v0.6, Linux-first). Written in <a href="https://github.com/anomalyco/blood">Blood</a> (a compiled systems language). Local actions run unsandboxed on macOS and Windows. Items marked <code>*</code> are planned and not yet implemented.</sub>

## Install

Run the installer (resolves the latest release and checks `SHA256SUMS.txt` over HTTPS on Linux x86_64/arm64 and macOS arm64), or download the prebuilt binary directly from the [releases page](https://github.com/ravi-upadhyay-pi/weld/releases) (including Windows x86_64):

```sh
curl -fsSL https://raw.githubusercontent.com/ravi-upadhyay-pi/weld/main/install.sh | sh
```

<sub>Installs to `~/.local/bin/weld` (add it to `PATH`, then verify with `weld --version`). Override with `curl -fsSL ... | WELD_VERSION=v0.6.0 WELD_INSTALL_DIR=/custom/bin sh`. Linux binaries are built on Ubuntu 24.04 (glibc). Once installed, manage tools — including `weld` itself — with `weld install`, `weld source`, and `weld upgrade`.</sub>

## A quick tour

The core `weld` binary is completely language-agnostic — it contains **zero** hardcoded language rules. Standalone `.weld` rule sets for Rust, C/C++, Go, npm, Java/Kotlin, Zig, Haskell, Blood, TypeScript/Rolldown, and Protobuf are available as ordinary Weldlang code (see [Language rules & package generators](#supported-languages--package-generators)). When you need a custom rule, you write it in **Weldlang** — a small language with typed rule attributes and per-symbol BLAKE3 hashing, so editing a comment or an unrelated helper never invalidates untouched targets.

### 1. Define a rule in `.weld`

```rust
// cc.weld — `ctx` is implicit inside rule/test_rule; File values in `cmd` are tracked as inputs.
fn compile(ctx, srcs, hdrs) {
    return ctx.actions.run(
        cmd: ["gcc", "-O2", "-Wall"] + srcs + ["-o", "$(out)"],
        inputs: hdrs,
        env: { PATH: "/usr/bin" },
        runtime: ["gcc"],  // Host-tool allowlist for this minimal rule; built-in rules support pinned toolchains.
        out: ctx.name,
        executable: true,
    )
}

rule binary(srcs: Vec<File>, hdrs: Vec<File> = []) {
    let bin = compile(ctx, srcs, hdrs)
    return [DefaultInfo { outputs: [bin] }, RunInfo { args: [bin] }]
}

test_rule test(srcs: Vec<File>, hdrs: Vec<File> = []) {
    let bin = compile(ctx, srcs, hdrs)
    return [DefaultInfo { outputs: [bin] }, RunInfo { args: [bin] }, TestInfo { command: [bin] }]
}
```

### 2. Declare targets and tests in `BUILD`

Repository metadata and targets live in the same root `BUILD` — no separate `WORKSPACE` or `MODULE.bazel`. Create a `hello/` directory containing `cc.weld` above plus:

```rust
// BUILD
repo(name: "hello")
load("//:cc.weld", cc)

cc.binary(name: "hello", srcs: ["hello.c"], hdrs: ["math.h"])
cc.test(name: "hello_test", srcs: ["hello_test.c"], hdrs: ["math.h"])
```

<details>
<summary>One-paste setup for the entire <code>hello/</code> directory (all 5 files)</summary>

```sh
mkdir -p hello && cd hello
cat > cc.weld <<'EOF'
fn compile(ctx, srcs, hdrs) {
    return ctx.actions.run(
        cmd: ["gcc", "-O2", "-Wall"] + srcs + ["-o", "$(out)"],
        inputs: hdrs,
        env: { PATH: "/usr/bin" },
        runtime: ["gcc"],
        out: ctx.name,
        executable: true,
    )
}
rule binary(srcs: Vec<File>, hdrs: Vec<File> = []) {
    let bin = compile(ctx, srcs, hdrs)
    return [DefaultInfo { outputs: [bin] }, RunInfo { args: [bin] }]
}
test_rule test(srcs: Vec<File>, hdrs: Vec<File> = []) {
    let bin = compile(ctx, srcs, hdrs)
    return [DefaultInfo { outputs: [bin] }, RunInfo { args: [bin] }, TestInfo { command: [bin] }]
}
EOF
cat > BUILD <<'EOF'
repo(name: "hello")
load("//:cc.weld", cc)
cc.binary(name: "hello", srcs: ["hello.c"], hdrs: ["math.h"])
cc.test(name: "hello_test", srcs: ["hello_test.c"], hdrs: ["math.h"])
EOF
cat > math.h <<'EOF'
static inline int add(int a, int b) { return a + b; }
EOF
cat > hello.c <<'EOF'
#include "math.h"
#include <stdio.h>
int main(void) { printf("2 + 3 = %d\n", add(2, 3)); return 0; }
EOF
cat > hello_test.c <<'EOF'
#include "math.h"
#include <assert.h>
int main(void) { assert(add(2, 3) == 5); return 0; }
EOF
```

</details>

```sh
weld build //:hello   # `//:` = root package; `//...` = all packages below root
# build ok (1 actions, 0 cached, 82 ms)

weld run //:hello
# 2 + 3 = 5

weld test //...
# PASS //:hello_test (7 ms)          # test binary runtime
#   PASS hello_test-1 (7 ms)
# test ok: 1/1 passed (2 actions, 0 cached, 66 ms)  # includes compile
```

Edit `math.h` and both targets rebuild. Edit `hello.c` and `hello_test` stays cached. Edit an unrelated helper or comment in `cc.weld` and both stay cached.

### 3. Sandboxed by default (Linux) — parallel tests for free

Buck2 runs local actions unsandboxed by default. Bazel's `linux-sandbox` spawns an external helper that bind-mounts `/` read-only by default (and also isolates test networking unless tagged `requires-network`, plus adds macOS Seatbelt support). Weld applies isolation **in-process** with no external sandbox helper (`+4.8 ms` across 100 actions vs unsandboxed Weld, ~48 µs/action):

- **`weld build`:** Enforces a kernel file allowlist (`Landlock`, Linux 5.13+) restricting opens, writes, and execs to declared inputs, outputs, `$TMPDIR`, declared `runtime` paths, and minimal read-only system paths, plus a socket filter (`seccomp-bpf`) blocking IP/raw sockets with `EACCES` (local Unix/netlink sockets stay allowed). Because build mode needs no user namespaces, it works inside Docker and on Ubuntu 24.04+ with `kernel.apparmor_restrict_unprivileged_userns=1`.
- **`weld test`:** Applies the same file allowlist plus a private loopback-only virtual network (`CLONE_NEWUSER`/`CLONE_NEWNET`). Tests cannot reach the internet or host `localhost`, and **every test gets its own `127.0.0.1`**.

Hardcode `127.0.0.1:8080` in your integration tests and run them all concurrently — no port pickers, no "address already in use" flakes. In our test-isolation check, 20 parallel tests all binding `127.0.0.1:18080` passed in 245.2 ms.

> [!NOTE]
> The sandbox catches undeclared inputs and accidental network calls (it does not defend against hostile code or hide outside path existence from `stat`). In `auto` mode, if a Linux kernel lacks `Landlock` or disables unprivileged user namespaces, Weld runs the affected mode unsandboxed (when only user namespaces are blocked, `build` stays sandboxed); pass `--sandbox strict` (or set `sandbox(mode: "strict")`) to fail closed instead. macOS and Windows currently run unsandboxed. See [design/sandbox.md](design/sandbox.md).

### 4. Multi-repo workspaces that feel like a monorepo

Monorepos make cross-repo edits effortless and adding a new service a single `mkdir`, while separate Git repos keep ownership clean. Weld gives you both without symlinks, vendoring, or editing dependency pins.

Declare remote Git dependencies in a repo's root `BUILD` using a fixed `rev`, a `branch`, or a `branches` map. `BUILD.lock` pins the exact commit SHA so builds stay reproducible (only `weld lock` and `weld update [name]` contact remotes; `weld --locked` rejects drift in CI):

```rust
repo(name: "my_app")
git_dep(
    name: "shared_ui",
    url: "https://github.com/alice/shared-ui.git",
    // Exact branch wins; "*" tries the same branch name upstream; "default" is the fallback.
    branches: {"dev": "dev", "release": "stable", "*": "*", "default": "main"},
)
```

Create a parent workspace with `weld ws init` (which writes a `workspace(...)` block into `my-ws/BUILD`) and clone repos inside it:

```text
my-ws/
├── BUILD             # workspace(vcs: "git", main_branch: "main", ws_branch: "dev")
├── my-app/BUILD      # repo(name: "my_app"), depends on git_dep "shared_ui"
└── shared-ui/BUILD   # repo(name: "shared_ui")  ← linked by repo name, not folder
```

- **Automatic local linking:** Add `shared-ui` to `my-ws/` and every repo in the workspace depending on `shared_ui` immediately builds and tests against your local checkout — zero edits to `BUILD` or `BUILD.lock` (`weld lock` still ignores local overlays). Remove the checkout and every repo snaps back to its pinned commit.
- **New repos as easy as `mkdir` (on GitHub):** With the `gh` CLI authenticated and `gh: Gh { owner, ... }` configured, `weld ws gh add` creates the remote repo from your template, initializes its `BUILD`, and clones it straight into the workspace (paired with `gh rename` and `gh remove --yes`).

```sh
weld ws init my-ws --owner alice --main-branch main --ws-branch dev
cd my-ws
weld ws add my-app && weld ws add shared-ui # Auto-links shared_ui across my-app
weld ws gh add new-service --weld           # Create on GitHub (+ optional template) & clone
weld ws status                              # Branches, tracking, and dirty files
weld ws worktree new feat-auth --repos my-app
```

<sub>Optional `--but` GitButler mode, full `workspace(...)` / `Gh` config, `gh rename` / `gh remove --yes`, and override precedence: [design/workspaces-and-deps.md](design/workspaces-and-deps.md).</sub>

### 5. Install tools — and persistent services\*

#### CLI binaries (`weld install`)

Any target returning `RunInfo` (a single executable or a multi-file tool with runtime assets) installs into `~/.local/bin` from a local repo or directly from Git:

```sh
weld install //:hello --name hello
weld install --git https://github.com/alice/my-tool.git --rev v1.2.0 //:my-tool
# Installed my-tool at ~/.local/bin/my-tool (sandbox: unsandboxed)

weld install --list
weld uninstall hello
```

`--git` installs build inside a temporary directory and delete the entire clone and build cache immediately after installing (no stray daemon, no leftover scratch files). Reinstalls and uninstalls swap binaries atomically, refuse to overwrite hand-edited files without `--force`, and sweep old/orphaned bundles and empty state folders automatically. Planned\* opt-in `permissions` on `RunInfo` will sandbox installed binaries directly via `weld` (no separate wrapper binary).

#### Software catalogs (`weld source`)

Register any Git repository (with an optional `--path` scoping discovery to a subdirectory's `BUILD` files, such as `packages`) as a Homebrew-tap-style package catalog — cloned sparse and blobless, with zero new rule schema. Discovery is powered directly by `weld cquery 'provider(RunInfo, //...) - provider(TestInfo, //...)'`, so any non-test, non-`_` target returning `RunInfo` (prebuilt SHA-256 download or build-from-source, with `select()` per OS/arch) is automatically searchable and installable from any directory:

```rust
// packages/BUILD — plain targets; any non-test target returning RunInfo is installable.
load("//rules:pkg.weld", pkg)
pkg.prebuilt(name: "jq", url: select({...}), sha256: select({...}))  // fast download + SHA-256
rust.binary(name: "my-cli", root: "my_cli/main.rs", deps: [...])     // or build from source
```

```sh
weld source add core https://github.com/alice/weld-packages.git --path packages
weld search jq                  # lists core/jq  //packages:jq (runs cquery locally)
weld install jq                 # builds/downloads, installs, and drops temporary build outputs
weld source update              # syncs catalog Git repos (keeps `weld update` for BUILD.lock)
weld upgrade                    # upgrades only packages whose analyzed spec actually changed
```

#### Persistent services & daemon mode\*

Because a target already models its binary, runtime files, and config, planned\* extensions let you attach an optional `service` block directly to any `RunInfo` target (no separate service rule family) to generate hardened `systemd` units, decrypt cross-OS `age`-encrypted secrets into RAM-only `tmpfs`, and roll out configs via atomic generation deploys. See [design/install-and-services.md](design/install-and-services.md).

### 6. Light on disk — even for Rust

Rust projects routinely accumulate tens of gigabytes in `target/` as you tweak `RUSTFLAGS`, add features, and pull hundreds of crates with no built-in garbage collector (Cargo overwrites a single profile in place, so one-flag loops stay small, while every new flag/feature forks a fresh artifact set — even on our 10-crate test below, 4 `RUSTFLAGS` grew Cargo from 11.14 to 29.04 MiB). Bazel and Buck2 also retain transitive archives and `.rlib`s locally unless explicitly cleaned (`buck2 clean --stale` or Bazel `--disk_cache` GC).

**Measured disk usage — real repos (unpruned pre-`v0.5.0` Weld vs `v0.5.1`):**

| Repository | Unpruned Weld | Weld `v0.5.1` | Change |
| --- | ---: | ---: | --- |
| [`rules-rolldown`](https://github.com/ravi-upadhyay-pi/rules-rolldown) *(Rolldown/Oxc Rust build)* | 19.68 GiB | **5.60 GiB** | **-71.5%** |
| 523-target TypeScript/Solid web app *(private, depends on above)* | 6.88 GiB | **2.74 GiB** *(322.9 MiB `//...` frontier)* | **-60.2%** *(total dir)* |

**Measured disk usage — synthetic comparisons (apples-to-apples):**

| Workload | Baseline | Weld | Notes |
| --- | ---: | ---: | --- |
| 100 Rust rebuilds (10 crates, `debuginfo=2`, 1 profile) | 11.14 MiB Cargo | **583.73 MiB** unpruned →<br>**7.49 MiB** after `clean --stale 0` | CAS keeps all 100 historical builds until the 14-day prune (Cargo overwrites in place); `clean --stale 0` drops history while **keeping** the active frontier (unlike `cargo clean`). `v0.5.0`; 65.3 s vs 40.9 s Cargo. |
| 50 identical 1 MiB outputs | 53.54 MiB Buck2 *(50 output inodes)* | **1.42 MiB** *(1 output inode)* | **37.7× smaller** (`v0.5.0`; 60 vs 3 total dir inodes). |

**How Weld keeps `weld-out/` compact automatically:**

- **Always-on frontier retention:** Weld keeps your active repo's intermediates (so your edits stay incremental), requested outputs, and only the **direct boundary outputs** consumed from pinned external repos. Reconstructible upstream archives, extracted trees, and `.rlib`s sitting behind compiled external tool binaries are dropped automatically (crates your own code links directly against remain kept):

  ```text
  [ext download] -> [ext extract] -> [ext tool/rlib] -> [your compile] -> [final app]
  (reconstructible) (reconstructible)   (boundary)       (active repo)    (requested)
       DROP              DROP             KEEP               KEEP            KEEP
  ```

- **Sparse blobless external Git checkouts:** External `git_dep` repos clone with `--filter=blob:none`, checking out only `**/BUILD`, `**/*.weld`, and `/BUILD.lock` initially and fetching individual source files lazily only when an action reads them.
- **Read-only hardlinks & single-copy `cas/exec/`:** Outputs in `weld-out/gen/` hardlink directly to read-only CAS blobs (0 bytes copied), and executables go straight into `cas/exec/` (`0o555`) with no duplicate in `cas/sha256/` (`0o444`).
- **Daily auto-prune & `VACUUM`:** Once every 24 hours, Weld sweeps blobs older than `stale_days` (default 14) and compacts SQLite only when freelist bytes reach 16 MiB, keeping SSD writes low. Run `weld clean --stale 0` anytime to prune immediately without wiping your active frontier.

<sub>SSD wear math, full frontier breakdown, and planned\* lock-free global hardlinked CAS (`~/.cache/weld/cas/`): [design/storage-and-frontier.md](design/storage-and-frontier.md).</sub>

## Under the hood: why Weld is fast

### 1. Persisted build graph & Git-integrated watcher

Buck2's DICE engine and Bazel's Skyframe hold their dependency graph in volatile daemon RAM (Bazel uses OS file watching/statting and persists an on-disk action cache; Buck2 uses Watchman or `notify` and has no built-in cross-restart local action cache without an external RE server). After a restart or on a fresh CI runner, the in-memory graph is gone.

Weld persists its graph, action verdicts, and Git baseline in `weld-out/graph.db` (SQLite):

```text
Fresh CI runner / restarted daemon
├── Buck2 (no local persistent cache): empty graph → re-run locally         (7.61 s)
└── Weld (persisted graph.db):         load DB + Git diff → dirty nodes only (0.25 s)
```

- **Git-native invalidation:** On restart or in CI, Weld diffs the saved baseline against Git's current commit, status/index, and untracked files (so edits made while stopped are caught) and invalidates only affected subgraphs instead of re-statting the whole tree. Outside Git, Weld falls back to filesystem scanning; in daemon mode, an OS watcher plus `.git` metadata stamps skip `git status` when idle.
- **Low-latency persistence:** Weld uses SQLite `DELETE` mode (avoiding WAL's +7.7–9.1 ms close tax on one-shot `--no-daemon` runs), buffers writes in memory, flushes `graph.db` and runs due pruning **after** replying to the CLI, and deletes temporary staging directories on a background worker thread. `--no-daemon` flushes synchronously; if a daemon is `SIGKILL`ed mid-flush, SQLite stays on the last committed snapshot and the next Git diff catches up.
- **Lean execution & linear scaling:** Build actions spawn directly via `vfork` + `execve` (no separate forkserver) and single-ready serial chains run inline. Post-restart DB load scales linearly (~160 µs/target) while invalidation touches only changed subgraphs: at 25,000 targets, Weld takes 6.15 s cold, 3.98 s post-restart, 112.5 MiB `graph.db` (4.61 KiB/target on disk), and ~17 KiB/target in RAM after a cold build (full 10k/25k table and details in [design/persisted-graph.md](design/persisted-graph.md)).

### 2. Batched granular testing (`ctx.actions.map`)

For test suites with heavy startup (runtimes, browsers, databases, or compilers with function-to-test tracking), standard build tools force a bad choice: run one monolithic action (rerunning all `N` tests on any edit) or emit `N` separate actions (paying startup `K` times for `K` dirty tests). `ctx.actions.map` caches pass verdicts **per individual test case** (locally) and sends only the `K` dirty cases to a single batched invocation (or sequential bounded batches):

```rust
// Inside a test_rule: discover writes per-case IDs + fingerprints to $WELD_MANIFEST;
// batch receives only cache-missed cases in $WELD_REQUEST and writes $WELD_REPORT.
ctx.actions.map(
    inputs: srcs,
    discover_cmd: [runner, "--list"],
    batch_cmd: [runner, "--run-batch"],
)
```

For example, with 100 tests at 15 s shared startup + 5 s/test (analytical model, CPU-seconds): when 10 tests are dirty, Weld spends **65 CPU-s** vs 200 CPU-s unbatched and 515 CPU-s monolithic (at 26 dirty tests, unbatched reaches 520 CPU-s — worse than monolithic). Note the parallelism tradeoff: on 8 workers, 10 unbatched runs finish in 40 s wall time (200 CPU-s) vs 65 s wall time in one batch. See [design/batched-actions.md](design/batched-actions.md).

### 3. REAPI v2 remote cache, remote execution & lazy recovery

Weld includes a standard REAPI v2 gRPC-over-HTTP/2 client supporting remote caching, remote execution, TLS (with custom CA roots; never downgrades to cleartext), and CLI-only auth headers (redacted in errors, never persisted or fingerprinted).

- **Build-without-the-Bytes (BwtB):** Remote hits return digests only and download bytes on demand (including individual projected files, and remote-to-remote BwtB via `FindMissingBlobs` so consecutive remote actions never bounce intermediates through the client).
- **Per-producer eviction recovery:** If a cache drops a blob mid-build, Weld replays only that single producer inside the same invocation rather than failing the build — letting CI skip unchanged base layers without pinning evicted intermediates forever.
- **GitHub Actions integration:** Pair with [`setup-ci`](https://github.com/ravi-upadhyay-pi/setup-ci) (`ravi-upadhyay-pi/setup-ci/weld@weld-v0.6.0`) and [`reapi-cache`](https://github.com/ravi-upadhyay-pi/reapi-cache) (packs tiny blobs into 96 MiB chunks inside GitHub's 10 GiB / 100 calls/min limits). On the 523-target TypeScript/Solid web app above (private, 1,014 tracked files), an incremental `v0.5.1` CI run built in **8.8 s** (1,522 cached, 413 executed; vs 98.1 s `v0.5.0` cold, 1,935 actions) and ran 15/15 tests in **16.9 s** (vs 47.4 s cold), adding **4.43 MiB** (0.07 MiB delta pack) to the 749.58 MiB cache.

> [!IMPORTANT]
> TLS is powered by Blood's `pkg/tls`, which is **pre-alpha and unaudited**. For sensitive credentials or production environments, terminate TLS at a trusted local proxy/sidecar or stay on a private network. See [design/remote-cache-ci.md](design/remote-cache-ci.md).

## Benchmarks vs Buck2

Measured on Linux x86_64 (64 CPUs, `/tmp/` `ext4` unless noted) against Buck2 `2026-12-25` (Watchman not installed, so Buck2 used `file_watcher = notify`). Buck2 ran local actions unsandboxed; Weld ran in default `auto` mode (Linux Landlock + seccomp-bpf active), except the 201-crate Rust graph where both ran unsandboxed (`--sandbox off`) for an apples-to-apples compiler-invocation comparison. Buck2's post-restart times reflect having no built-in cross-restart local action cache without an external RE server.

*Fixtures:* **100-target** = 20×5 dependency chains; **1,500-target mixed** = 77 packages (500-deep chain, 500-leaf hub, 498 wide, and a 998-input root; unique outputs); **201-crate Rust** = real `rustc 1.101.0` graph (100-deep chain, hub, 20 mid crates, 79 wide crates, 1 binary). Measured on `v0.5.1` (`†` = post-`v0.5.1` `main` `5484f5b` with async staging cleanup).

| Metric | Buck2 | Weld | Ratio |
| --- | ---: | ---: | --- |
| Release binary (Linux x86_64) | 142.95 MiB | **11.26 MiB** (v0.6.0) | 12.7× smaller |
| 100-target cold (daemon + build) | 278 ms | **160 ms** | 1.7× faster |
| 100-target daemon 1-file inc (5 tgts) | 71 ms | **63 ms** | 1.1× faster |
| 1,500-target mixed cold (`ext4` / `tmpfs`) | 7,789 / 7,000 ms | **5,905 / 5,182 ms** † | 1.3× / 1.4× faster |
| 1,500-target mixed post-restart warm | 7,615 ms | **245 ms** | 31.1× faster |
| 1,500-target mixed post-restart leaf | 7,521 ms | **891 ms** | 8.4× faster |
| 1,500-target mixed daemon `VmRSS` | 317.2 MiB | **65.5 MiB** | 4.8× smaller |
| 1,500-target mixed cold disk (alloc) | 60.2 MiB | **13.7 MiB** | 4.4× smaller |
| 201-crate Rust post-restart warm | 6,799 ms | **273 ms** | 24.9× faster |
| 201-crate Rust disk after edits | 150.3 MiB | **60.9 MiB** | 2.5× smaller |
| *Where Buck2 leads* | | | |
| 1,500-target warm no-op | **26 ms** | 62 ms † | **Buck2 2.4×** |
| 1,500-target leaf edit (998 inputs) | **201 ms** | 280 ms † | **Buck2 1.4×** |
| 201-crate Rust cold (both unsandboxed) | **7,039 ms** | 8,254 ms † | **Buck2 1.2×** |

**Where Buck2 still leads:** hot-daemon warm no-ops and wide-fan-in leaf edits (Buck2 runs in-place without input staging), 201-crate Rust compile latency — both cold and incremental edits (e.g., settled leaf 337 vs 398 ms, hub 732 vs 1,069 ms, deep tip 786 vs 1,902 ms; Weld does not do `.rmeta` pipelining yet), Starlark ecosystem maturity, and hyperscale monorepo tooling such as EdenFS.

<sub>Full methodology, unrounded figures, back-to-back vs settled Rust runs, scaling tables, and the `rules-rolldown` vs Vite 8.4.6 benchmark: [design/benchmarks.md](design/benchmarks.md).</sub>

## Supported languages & package generators

| Language | Rules | Example |
| --- | --- | --- |
| Rust (Cargo) | [rules/rust/defs.weld](rules/rust/defs.weld) | [Cargo crates](examples/languages/rust/) |
| C and C++ | [rules/cc.weld](rules/cc.weld) | [Mixed libraries](examples/languages/cc/) |
| Go | [rules/go/defs.weld](rules/go/defs.weld) | [Go modules](examples/languages/go/) |
| TypeScript / JS (npm / Rolldown) | [rules/npm/defs.weld](rules/npm/defs.weld) · [rules-rolldown](https://github.com/ravi-upadhyay-pi/rules-rolldown) | [npm packages](examples/languages/npm/) |
| Java & Kotlin (JVM) | [rules/jvm.weld](rules/jvm.weld) | [Mixed JVM](examples/languages/jvm/) |
| Zig | [rules/zig.weld](rules/zig.weld) | [Module graph](examples/languages/zig/) |
| Haskell | [rules/haskell.weld](rules/haskell.weld) | [Libraries](examples/languages/haskell/) |
| Blood | [rules/blood/defs.weld](rules/blood/defs.weld) | [Catalog](examples/catalog/) |

<sub>Rust, TypeScript/JS (via `rules-rolldown`), and Blood (self-hosted) are exercised on multi-hundred-target builds; C/C++, Go, Java/Kotlin, Zig, and Haskell are newer, CI example-tested rule sets.</sub>

After binding this repository as `git_dep(name: "weld_rules", url: "https://github.com/ravi-upadhyay-pi/weld.git", ...)`, run the explicit sync tools to resolve package manifests into plain, pinned `BUILD` targets (no implicit registry solver during builds):

```sh
weld run @weld_rules//rules/rust:sync -- third_party/rust  # resolves Cargo.toml
weld run @weld_rules//rules/go:sync -- third_party/go      # reads go.mod + go.sum
weld run @weld_rules//rules/npm:sync -- third_party/npm    # resolves package.json
```

See [design/guides.md](design/guides.md) for copy-paste starter layouts covering **React + TypeScript (`rules-rolldown` + npm)**, **Rust + Cargo**, and **Blood** (including the workaround for Tailwind CSS, which is not built in to `rules-rolldown` — plain CSS and CSS Modules use native `lightningcss`).

**Showcase — `rules-rolldown` vs native Vite 8.4.6 (honest baseline):** On a real 523-target SolidJS v2 + TypeScript app (`866` output files, `40.50 MiB` allocated, identical output parity), [`rules-rolldown`](https://github.com/ravi-upadhyay-pi/rules-rolldown) eliminates `node_modules` (`114.50 MiB`), runs hermetic sandboxed builds, checks types with parallel `rolldown-typecheck` (`+2.05 s` clean vs `tsc --noEmit` `+2.40 s`), and cuts warm CI to `8.8 s` (`4.43 MiB` cache delta; `322.93 MiB` pruned single-config frontier incl. hermetic Node and stripped Rust CLIs). On single-app local rebuilds today, **Vite 8.4.6 wins** (`1.22 s` clean vs `7.10 s` Weld daemon; `1.34 s` entry edit vs `4.44 s`; `1.31 s` warm no-op vs `1.85 s`, though Weld beats non-incremental `tsc --noEmit && vite build` on warm no-op: `1.94 s` vs `3.62 s`) — driven by two known bottlenecks rather than sandboxing (`~96 ms`): a `1.85 s` warm no-op baseline across `1,647` cached actions and per-action Node + WASI SolidJS compiler spawns (Vite 8 runs Rolldown 1.6.0 + native `@solidjs/compiler` in-process). Full table and caveats: [design/benchmarks.md](design/benchmarks.md#9-rules-rolldown-vs-vite-846-kids-learning-measured).

## Build from source

Weld is self-hosted in [Blood](https://github.com/anomalyco/blood), so bootstrapping requires an existing `weld` release binary, Git, Python 3, Clang 16+, and a linker:

```sh
git clone https://github.com/ravi-upadhyay-pi/weld.git && cd weld
weld run //rules/blood:bootstrap -- --fetch --out .blood/bootstrap  # fetches Blood compiler
mkdir -p .blood/bin
weld build //:weld_release --out .blood/bin/weld                    # or //:weld for debug
export PATH="$PWD/.blood/bin:$PATH"
weld --locked test //...
```

## Documentation

| Document | Topic |
| --- | --- |
| [design/spec.md](design/spec.md) | Normative specification: `BUILD`, `BUILD.lock`, `.weld.local`, Weldlang, CLI, runtime contracts |
| [design/architecture.md](design/architecture.md) | Incremental build contract, three logical stores, top-level module map |
| [design/persisted-graph.md](design/persisted-graph.md) | Persisted SQLite graph, `DELETE` mode, post-reply flushing, Git reconciliation |
| [design/sandbox.md](design/sandbox.md) | Native two-mode Linux sandbox (`Landlock`, `seccomp-bpf`, private loopback, `vfork`) |
| [design/batched-actions.md](design/batched-actions.md) | `ctx.actions.map` discovery, per-case pass cache, batching cost model |
| [design/remote-cache-ci.md](design/remote-cache-ci.md) | REAPI v2 cache & execution, TLS, headers, BwtB, eviction recovery, GitHub Actions |
| [design/storage-and-frontier.md](design/storage-and-frontier.md) | RO hardlinks, `cas/exec`, always-on frontier retention, sparse Git, auto-prune, SSD wear |
| [design/workspaces-and-deps.md](design/workspaces-and-deps.md) | Unified root `BUILD`, `git_dep`, `BUILD.lock`, `weld ws`, override precedence |
| [design/weldlang.md](design/weldlang.md) | Embedded typed language, static phase separation, per-symbol BLAKE3 hashing |
| [design/install-and-services.md](design/install-and-services.md) | `weld install`, software catalogs, planned\* sandboxed CLIs, unified `RunInfo` services, and `age` secrets |
| [design/guides.md](design/guides.md) | Copy-paste starter guides for React + TypeScript (`rules-rolldown`), Rust, and Blood |
| [design/benchmarks.md](design/benchmarks.md) | Full benchmark fixtures, `rules-rolldown` vs Vite 8.4.6, scaling tables, real-world framing |
