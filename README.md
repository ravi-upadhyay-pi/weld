# Weld

**Incremental builds, even on a fresh CI runner.**

Change one line of TypeScript. Your CI job starts on a new machine. Should it
have to rediscover how to build the Rust bundler?

Weld saves the dependency graph alongside the Git revision that produced it.
On a [997-target web app](#sizing-the-ci-cache), a fresh runner restored a
6.3 MiB graph, hashed one changed file, and rebuilt the affected bundle in
**5.26–7.50 seconds**. It didn't evaluate a single build file.

[Try the catalog](#quick-start) · [Compare timings](#9-benchmarks-vs-buck2) · [Check the trade-offs](#11-when-not-to-use-weld)

## Why Weld

Weld is a native build system with Bazel-style labels and Starlark rules.
Declare repositories in `WELD` and targets in `BUILD`. Actions run locally;
a remote cache lets other machines reuse their results.

| When you… | Weld can… |
|---|---|
| Restart your build daemon | Reuse the graph on disk instead of analyzing the project from scratch. |
| Edit a helper used by 3 of 12 tests | Reuse 9 passes and run the other 3 in one process, when the rule tracks per-case dependencies. |
| Change a library and its app together | Test the app against a sibling checkout without pushing the library or changing the lockfile. |
| Build your own compiler or bundler | Cache the finished tool without storing every intermediate from its dependencies. |

This guide covers the Rust release. The Blood rewrite is under development and uses a different build language.

## Quick start

Download `weld` from [weld-latest](https://github.com/ravi-upadhyay-pi/weld/releases/tag/weld-latest)
and put it on `PATH`. Binaries are available for Linux (x86-64 and arm64),
macOS (arm64), and Windows (x86-64). With Git installed, try the catalog in
this repository:

```sh
git clone https://github.com/ravi-upadhyay-pi/weld.git
cd weld
weld build //examples/catalog:index --show-outputs
weld test //examples/catalog:check
weld uquery 'deps(//examples/catalog:check)'
```

In `//examples/catalog:index`, `examples/catalog` is the package directory
and `index` is the target in its [BUILD file](examples/catalog/BUILD).
The [catalog rule](examples/catalog/catalog.bzl) runs a Rust tool to sort and
deduplicate the lines in `*.words`. The build prints the path to `index.txt`;
`check` compares it with [expected.txt](examples/catalog/expected.txt).

Run the test again to reuse the result. On Linux or macOS, try
`weld test --watch //examples/catalog:check`. Add a new word to
`garden.words` and save. The check should fail until you undo the edit or
update the expected output.

Use `uquery` for declared dependencies, `cquery` for dependencies after
configuration, and `aquery` for actions. `//...` selects targets recursively
from the repository root.

## 1. Persisted build graph and CI

Weld records the Git revision with the graph. It uses changed paths to mark
computations for verification, then checks dependencies starting from the
requested targets. If the saved commit is unavailable, as in a shallow clone,
Weld rechecks recorded inputs instead of assuming nothing changed. On Linux
and macOS, a daemon watches files and keeps graph nodes in memory. Use
`weld --no-daemon build //...` to run without it.

To reuse graph state across CI jobs:

1. After a build, run `weld state save graph.sqlite.gz` and publish the file
   as a CI artifact.
2. In a fresh checkout, download a **trusted** snapshot and run
   `weld state restore graph.sqlite.gz` before the first build.
3. Run the build or tests as usual. Without an artifact cache, Weld may need
   to rebuild missing outputs.

Restore only snapshots from trusted jobs. Weld checks the database schema and
integrity, not who produced the graph or whether its cached results are true.

Reported wall times for a SolidJS application with a 6.3 MiB graph snapshot:

| Scenario | Time | Work observed |
|---|---:|---|
| No edits, resident daemon | 41 ms | No actions executed |
| No edits, fresh process with local graph | 67–169 ms | No actions executed |
| No edits, fresh CI runner with restored graph | 0.71–1.70 s | No build files evaluated or targets reanalyzed |
| One file edited, fresh CI runner with restored graph | 5.26–7.50 s | One file hashed; affected bundle rebuilt |

## 2. Batched incremental tests (`ctx.actions.map`)

A rule can use `ctx.actions.map` to cache results by test case rather than by
suite. The rule supplies discovery and execution commands. Discovery identifies
cases and their fingerprints. The rule determines which source changes
affect each case; Weld does not infer this from source code. If a test calls
`parse()` through a helper, its fingerprint must cover both functions, not
just the test body.

Weld reuses matching passes and runs the remaining cases in **one batch** by
default. A rule can cap `max_batch_size` or set `batch = False`. If a valid
report contains both passes and failures, the target fails, but unchanged
passes remain reusable. Failed cases run again on the next test.

Reported timings for a 12-case [Blood](https://github.com/ravi-upadhyay-pi/rules-blood)
suite. The separate-runs column sums individual invocations, not parallel wall
time.

| Workload | Run all 12 together | Run changed cases separately | Batch changed cases |
|---|---:|---:|---:|
| Fast, 1 changed | 0.97 s | 0.96 s | 1.50 s |
| Fast, 6 changed | 0.97 s | 5.77 s | 1.49 s |
| Compute-heavy, 1 changed | 7.95 s | 4.41 s | 4.92 s |
| Compute-heavy, 3 changed | 7.95 s | 13.23 s | 4.96 s |

For the fast suite, discovery cost more than running all the tests. For longer
tests, skipping unchanged cases can matter more. **Estimate, not a measurement:**
12 serial browser tests at 30 seconds each take six minutes. Running just one
would take 30 seconds plus discovery and startup.

## 3. REAPI v2 caching and GitHub Actions

Use `--remote-cache host:port` to read from a REAPI v2 cache. Add
`--remote-cache-upload` to publish results. Weld downloads cached outputs
when a local action needs them or when you request the files. Use
`weld build --no-materialize //...` to skip writing final outputs. If a
cached blob has been evicted, Weld can rerun its producer.

For GitHub Actions, add these steps after checkout using
[setup-ci](https://github.com/ravi-upadhyay-pi/setup-ci) and
[reapi-cache](https://github.com/ravi-upadhyay-pi/reapi-cache):

```yaml
- uses: ravi-upadhyay-pi/setup-ci/weld@main
  env:
    POST_JOB_STATUS: ${{ job.status }}
- run: weld build //... && weld test //...
```

### Sizing the CI cache

The SolidJS application built Rolldown and its compiler plugin from source.
The build included 437 Rust crates and 33 npm package targets. Its 997 targets
produced 4.47 GiB of raw outputs across 2,386 actions.

| What the build uploaded | Blobs | Compressed size |
|---|---:|---:|
| All intermediate and final outputs | 31,113 | 868.6 MiB |
| Application outputs and the upstream artifacts they consume (the *frontier*) | 737 | 41.84 MiB |

The smaller upload used about 0.4% of a 10 GiB repository cache budget.
It took two GitHub cache metadata calls; PR rebuilds made two to nine.
Those counts exclude data transfers. Graph snapshots, subsequent uploads,
and other workflows share the budget, so these figures don't imply a fixed
number of PRs per repository.

## 4. Branch-tracked dependencies and `WELD.lock`

In the repository's `WELD` file, use `rev` for a fixed commit, `branch` for
one upstream branch, or `branches` to select a branch by the current Git
branch of the root repository. Choose one selector per dependency.

```python
repo(name = "my_app")

git_dep(
    name = "shared_ui",
    url = "https://github.com/alice/shared-ui.git",
    branches = {"my-branch": "upstream-branch", "*": "*", "default": "main"},
)
```

**For branch-tracked dependencies, the lock takes precedence over branch
selection.** Switching branches does not move an existing pin. When first
locking `shared_ui` or explicitly updating it, Weld applies this policy:

| Local checkout | Upstream branch |
|---|---|
| `my-branch` | Only `upstream-branch`. If missing, resolution fails. There is no fallback. |
| Any other named branch | Try the same name upstream. If absent, try `main`. |
| Detached `HEAD` | Use `main` directly. |

A network error is not a missing branch and does not trigger fallback.

```sh
weld lock              # Resolve new dependencies; keep existing branch pins.
weld update shared_ui  # Refresh just this dependency.
weld update            # Refresh all branch-tracked dependencies.
weld build --locked //...
```

Review and commit `WELD.lock` with the manifest. Neither ordinary nor
`--locked` builds fetch a branch tip when its lock entry is missing; run
`weld lock` first. For a fixed `rev`, an ordinary build uses the manifest
revision. `--locked` also accepts that revision without a lock entry but
rejects a conflicting entry.

## 5. Multi-repo workspaces (`WELD` + `ww`)

To test `my-app` against a sibling checkout of `shared-ui`, put this `WELD`
file in their parent directory, separate from each repository's manifest:

```python
workspace(members = ["my-app", "shared-ui"])
local_repo("shared_ui", "shared-ui")
```

Run builds from `my-app` or a subdirectory. Weld searches upward for the
repository root (`WELD` or `.git`), skipping workspace-only manifests. It
then looks above that root for the nearest workspace `WELD`.

`members` lists directories for `weld workspace status`; membership alone
does not redirect dependencies. `local_repo` maps the `shared_ui` dependency
to a workspace-relative path **before** Git revision selection. Remove the
override to use the remote pin again.

Alternatively, [weld-workspace (`ww`)](https://github.com/ravi-upadhyay-pi/weld-workspace)
can manage the checkouts and parent `WELD` file. Start a new workspace:

```sh
weld install --git https://github.com/ravi-upadhyay-pi/weld-workspace.git //:ww
ww init my-ws --owner alice --main-branch main --ws-branch dev
cd my-ws
```

`ww init` writes the workspace `WELD` and saves your defaults in
`weld-workspace.toml`. Here is an example with additional GitHub settings:

```toml
vcs = "git"
main_branch = "main"
ws_branch = "dev"

[gh]
owner = "alice"
visibility = "private"
protocol = "ssh"
license = "Apache-2.0"
template = "repo-template"
host = "github.com"
```

`ww add` resolves short names using the owner, host, and protocol. When
`ws_branch` is set, it tracks the matching remote branch or creates a local
branch from `main_branch` or `HEAD`. A linked worktree stays detached if that
branch is already checked out elsewhere. Replace `alice` and the repository
names with your own.

```sh
ww add my-app
ww add shared-ui
ww status
ww worktree new feat-auth --repos my-app
ww worktree list
```

`ww worktree new` creates a sibling workspace sharing Git object storage.
From `../feat-auth`, run `ww worktree add shared-ui` to attach the other
repository. From the primary workspace, `ww worktree remove feat-auth`
removes the linked worktrees.

- `ww remove shared-ui` removes the **local checkout and override**. It
  checks for unsaved or unpushed work and leaves the remote repository intact.
- `ww gh add` and `ww gh rename` create and rename GitHub repositories.
  **`ww gh remove shared-ui --yes` deletes the remote GitHub repository**
  as well as the local checkout and override. Only `ww gh` commands need `gh`.

## 6. Disk and remote cache usage (frontier retention)

If your app uses a bundler built in an external repository, it needs the
bundler executable, not every object file used to link it. The *frontier*
keeps outputs from mutable repositories (the root and local checkouts) and
outputs they consume directly from immutable repositories (Git dependencies
resolved to a revision).

- **Remote:** uploads default to `frontier`. Use
  `--remote-cache-upload-scope all` to include intermediate results.
- **Local:** retention defaults to `all`. Set `storage(cas_retention = "frontier")`
  to prune external intermediates when a command that executed actions flushes
  graph state. A no-op does not trigger this pruning. Missing files may need
  to be downloaded or rebuilt.

In the SolidJS example, frontier retention reduced `weld-out/` from 3.56 GiB
to 268 MiB. Separately, the idle daemon sweeps stale entries after 14 days
by default. To reclaim space manually:

```sh
weld clean --stale    # Use the configured age threshold (default: 14 days).
weld clean --stale 0  # Prune unreferenced entries without an age delay.
weld clean            # Delete weld-out/, including the local graph.
```

## 7. Global tool installs (`weld install`)

Install a runnable target from a checkout or Git. The target must provide
`RunInfo`. For example, from this repository:

```sh
weld install --name catalog-tool //examples/catalog:catalog_tool
weld install --list
weld uninstall catalog-tool
```

To install from Git without a local checkout:

```sh
weld install --git https://github.com/ravi-upadhyay-pi/weld-workspace.git //:ww
```

Use `--rev` for a commit, tag, or branch and `--subdir` for a repository
nested inside the checkout. Weld installs single binaries directly and
uses a launcher and bundle for tools with
runtime files or fixed arguments. Both survive `weld clean`.

Add the installation directory to `PATH`. It defaults to `~/.local/bin` on
Unix and `%LOCALAPPDATA%\weld\bin` on Windows. Override it with `--bin-dir`
or `install(bin_dir = ...)` in your user or local configuration.

## 8. Supported languages and third-party packages

Language rules and package definitions live in external repositories. The
[catalog BUILD file](examples/catalog/BUILD) shows how to load `rust_binary`
from the `third_party` dependency pinned in [WELD](WELD).

| Ecosystem | Rules and packages |
|---|---|
| Rust | [third-party](https://github.com/ravi-upadhyay-pi/third-party) provides the toolchain and Cargo targets generated from `rust/crates.toml`. |
| TypeScript and SolidJS | [rules-rolldown](https://github.com/ravi-upadhyay-pi/rules-rolldown), [rolldown-plugin-solid](https://github.com/ravi-upadhyay-pi/rolldown-plugin-solid), and [third-party-npm](https://github.com/ravi-upadhyay-pi/third-party-npm) provide bundling and versioned npm targets. |
| C/C++, Zig, and Node.js | [third-party](https://github.com/ravi-upadhyay-pi/third-party) exposes the system C/C++ toolchain, Zig, `wasm-ld`, and Node.js. |
| Protobuf | [rules-proto](https://github.com/ravi-upadhyay-pi/rules-proto) and [third-party-proto](https://github.com/ravi-upadhyay-pi/third-party-proto) provide rules and dependencies. |
| Blood | [rules-blood](https://github.com/ravi-upadhyay-pi/rules-blood) and [rules-blood-proto](https://github.com/ravi-upadhyay-pi/rules-blood-proto) support sharded compilation and mapped tests. |

## 9. Benchmarks vs. Buck2

These are reported timings for specific workloads, not expected speedups for
other projects. A warm no-op requests an unchanged target after a successful
build. The fresh-process comparison starts Weld without a daemon and Buck2
with a cold daemon. The cold CI timings do not establish that runner hardware,
cache state, or work performed were identical across jobs.

| Workload | Buck2 | Weld |
|---|---:|---:|
| SolidJS app, 437 Rust crates, cold local build | 129.2 s | 92.7 s |
| SolidJS app, warm no-op, fresh process | 2.34 s | 169 ms |
| `rules-rolldown`, warm no-op, resident daemon | 29 ms | 6 ms |
| `rolldown-plugin-solid`, cold GitHub Actions | 9m 13s–11m 18s | 1m 56s–2m 28s |
| SolidJS app and Chrome tests, cold GitHub Actions | 5m 43s–8m 34s | 2m 31s–3m 32s |
| `rules-rolldown`, 48 tests and Chrome, cold GitHub Actions | 9m 41s–14m 20s | 4m 10s |
| `rules-blood`, cold GitHub Actions | 2m 24s–3m 23s | 1m 47s–2m 18s |
| `reapi-cache`, macOS 15 arm64, cold GitHub Actions | 46m 15s | 11m 43s |

### Interpreting the results

Graph reuse matters on repeat builds. Cold builds instead depend on work such
as extracting archives, scheduling compilation and linking, and moving data.
These end-to-end measurements do not isolate the contribution of each factor.

## 10. Areas for improvement

Potential improvements include reducing the Linux sandbox's dependence on
host system directories, enforcing filesystem isolation on macOS and Windows,
and consolidating workspace configuration. Other gaps include first-party
Go and Python rules and IDE project generation.

## 11. When not to use Weld

Consider another tool if you need:

- **Remote execution.** The remote service caches results; workers do not
  execute actions remotely.
- **Isolation from untrusted code.** Use trusted repositories and snapshots.
  On Linux, `sandbox(mode = "auto")` uses Landlock when available and allows
  reads from system directories such as `/usr` and `/etc`. If Landlock is
  unavailable, actions use staging directories without OS-enforced read
  restrictions, as on macOS and Windows.
- **Existing Bazel or Buck2 rules without changes.** Weld uses Starlark but
  has its own rule APIs.
- **A Windows daemon or watch mode.** Use one-shot commands on Windows.

## Configuration and self-hosting

For settings available at multiple levels, precedence is CLI flags, then
`.weld.local`, user configuration, repository `WELD`, and built-in defaults.
Keep `.weld.local` out of version control. Set `WELD_CONFIG` to a custom user
configuration path or to an empty string to disable user configuration.

Example `~/.config/weld/config.weld`:

```python
storage(stale_cas_days = 14, cas_retention = "frontier", daemon_max_nodes = 50000)
sandbox(mode = "auto")
build(materialize = True)
ui(mode = "auto")
```

To build and test Weld itself, run these commands from the repository root
with an existing `weld` binary on `PATH`:

```sh
weld build //:weld --show-outputs
weld test //...
```

See [DESIGN.md](DESIGN.md) for the graph model and correctness checks.
