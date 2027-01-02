# Weld

**One build graph across your Git repositories.**

You're changing a UI library in one checkout and an app in another. Will the
app's tests pass? Try the library as you edit it, without publishing a package,
pushing a branch, or touching the app's lockfile:

```sh
weld --override shared_ui=../shared-ui test --watch //app/...
```

Save a change in `shared-ui` and Weld checks the affected app tests. Stop the
watcher and omit `--override` to use the pinned library again in a standalone
checkout. To work this way every day, put both repositories in a workspace.

Weld is a build system written in [Blood](https://github.com/anomalyco/blood).
Declare repositories and targets in `BUILD` files and define rules in `.weld`
modules. Actions run locally. You can share results through a remote cache.

**Alpha:** Weld 0.3 is written in Blood. It uses a unified `BUILD` file and
Weldlang rules. Before upgrading an existing project, port its `WELD` manifest
and Starlark rules, start with an empty `weld-out`, and update CI cache keys.
Old graph snapshots and `.bzl` rules are not compatible.

## Why Weld

Weld stores the build graph separately from the files it produces. A new
process can check previous work against the current checkout. If a cached
output is missing, Weld can fetch it or run the action again.

A rule can also reuse individual test results while running the remaining
cases together. And if a change spans two repositories, you can test them
side by side without changing the dependency pin that CI uses.

## Quick start

GitHub [releases](https://github.com/ravi-upadhyay-pi/weld/releases) include
`weld-linux-x86_64`, `weld-linux-aarch64`, `weld-macos-aarch64`, `weld-windows-x86_64.exe`, and
`SHA256SUMS.txt`. Pin the version in CI. For example, on Linux x86-64:

```sh
set -eu
version=0.4.0
base="https://github.com/ravi-upadhyay-pi/weld/releases/download/v$version"
bin=$(mktemp -d)
(
  cd "$bin"
  curl -fsSLO "$base/weld-linux-x86_64"
  curl -fsSLO "$base/SHA256SUMS.txt"
  grep '  weld-linux-x86_64$' SHA256SUMS.txt | sha256sum --check --strict -
  mv weld-linux-x86_64 weld
  chmod +x weld
)
export PATH="$bin:$PATH" WELD_NO_DAEMON=1
[ "$(weld --version)" = "$version" ]
weld --locked test //...
```

### Build from source

Start at the root of this checkout with a release `weld` binary (above), Git, Python 3, Clang 16+, and a linker installed.
The bootstrap step downloads [Blood 0.0.22](https://github.com/anomalyco/blood/releases/tag/v0.0.22) and the pinned packages in [third_party/blood/BUILD](third_party/blood/BUILD) into `.blood/bootstrap` (or pass `--toolchain` and `--pkg-cache` when offline).

```sh
weld run //rules/blood:bootstrap -- --fetch --out .blood/bootstrap
mkdir -p .blood/bin
weld build //:weld --out .blood/bin/weld
export PATH="$PWD/.blood/bin:$PATH"
```

### Try a change across two repositories

Here's a small Linux example. The app requires the library's stylesheet to
contain `navy`. Weld finds the library by its declared name, `shared_ui`,
even though its directory is called `ui`.

```sh
mkdir demo && mkdir demo/app demo/ui
printf 'workspace()\n' > demo/BUILD
cat > demo/ui/BUILD <<'EOF'
repo(name: "shared_ui")
rule stylesheet(src: File) {
    return ctx.actions.copy(src: src, out: "theme.css")
}
stylesheet(name: "theme", src: "theme.css")
EOF
cat > demo/app/BUILD <<'EOF'
repo(name: "app")
test(name: "contrast", cmd: ["/usr/bin/grep", "navy", "$(location @shared_ui//:theme)"])
EOF
(
    cd demo/app
    echo navy > ../ui/theme.css
    weld test //:contrast          # Passes.
    weld test //:contrast --json   # Two cache hits, zero actions executed.
    echo red > ../ui/theme.css
    weld test //:contrast          # Fails: the library changed, the app didn't.
)
```

The rule declares one file input and returns a generated artifact. `$(location …)`
puts that artifact on the test command line and makes it a dependency. Change
`red` back to `navy` and rerun the test to see it pass again.

### Build a Blood program

To run the catalog example, stage the pinned Blood toolchain and packages into
`.blood/bootstrap` (or pass `--toolchain` and `--pkg-cache` when offline).

```sh
weld run //rules/blood:bootstrap -- --fetch --out .blood/bootstrap
weld build //examples/catalog:index --show-outputs
weld test //examples/catalog:check
weld uquery 'deps(//examples/catalog:check)'
```

In `//examples/catalog:index`, `examples/catalog` is the package directory
and `index` is a target in its [BUILD file](examples/catalog/BUILD). The
[catalog rule](examples/catalog/catalog.weld) runs a Blood tool to sort and
deduplicate words. The build prints the path to `index.txt`. The test compares
it with [expected.txt](examples/catalog/expected.txt).

Run the test again to reuse the result. Try `weld test --watch //examples/catalog:check`
and add a word to [garden.words](examples/catalog/garden.words). The check
should fail until you undo the edit or update the expected output.

Use `uquery` for declarations, `cquery` for analyzed targets, and `aquery`
for actions. `:index` names a target in the current package; `//...` selects
targets recursively. Use `weld run //pkg:tool -- arg` to pass an argument to
a runnable target. `weld run --watch //pkg:tool` restarts the program after
successful rebuilds. Add `--watch-notify` to keep it running and receive
newline-delimited JSON events on stdin instead. `--show-outputs` prints a
label and path per line; `--json` returns paths in `outputs`.

## 1. Persisted build graph and CI

Weld saves the build plan, observed inputs, and action results in
`weld-out/graph.db`. A new process can reuse a plan after checking its build
files and glob matches. Independent local actions run in parallel (`-j` sets
the limit). A cached action must match its declaration, platform and declared
inputs. Weld fingerprints host executables and the compiler binaries in
runtime profiles. It does not infer all libraries, headers or helpers used by
a process. Declare a complete toolchain as inputs for reproducible builds.
With Git, it considers committed changes and both the old and current lists
of dirty paths. If it cannot establish a reliable delta, it rechecks inputs.

To carry the graph across CI jobs, save it after building and transfer the
snapshot to a fresh checkout:

```sh
# After building in the first checkout:
weld state save graph.snapshot

# In a fresh checkout, before the first build:
weld state restore graph.snapshot
weld --locked build //examples/catalog:index
```

Neither command overwrites its destination. The snapshot contains graph
records, **not artifact bytes**. Provide the same toolchain and inputs in
each job. Use a remote cache to share the bytes.

`--persistence always` checkpoints the graph synchronously by default.
`on-success` skips the checkpoint on failing test verdicts. `on-demand`
stages only changed records and invalidations in a local SQLite journal,
shared by daemon and one-shot commands. Subsequent on-demand builds reuse
pending results. `weld state flush`, `weld state save`, or the next synchronous
build promotes pending changes atomically. `weld clean` discards both the
checkpoint and the journal.

On Unix, `weld daemon start` starts a server for builds, tests, and queries.
Use `weld daemon status`, `weld daemon stop`, or `weld --no-daemon build //pkg:app`.
Set `WELD_NO_DAEMON=1` to skip daemon requests for every command.

`--watch` uses native filesystem events by default (`--watcher os`).
`--watcher vcs` instead polls Git and checks the contents of modified and
untracked files, falling back to a tree scan for non-Git checkouts. It does
not require OS watch descriptors.

## 2. Batched incremental tests (`ctx.actions.map`)

For a large suite, a `test_rule` can declare a discovery command and a batch
runner. For example, given a runner file and a list of case inputs:

```text
test_rule suite(runner: File, srcs: Vec<File>) {
    ctx.actions.map(
        inputs: srcs,
        discover_cmd: [runner, "discover"],
        batch_cmd: [runner, "run"],
    )
}
```

1. Discovery writes JSON to the path in `WELD_MANIFEST`, for example
   `{"cases":[{"id":"parse","fingerprint":"v1","inputs":["sample.txt"]}]}`.
2. Weld checks the fingerprint and listed inputs against locally cached passes.
   It sends misses through `WELD_REQUEST`, with `id` and
   `fingerprint` for each requested case.
3. The runner writes `WELD_REPORT`, for example
   `{"results":[{"id":"parse","outcome":"pass"}]}`. Return exactly one
   `pass` or `fail` per requested ID. A mixed report fails the target but
   preserves its passes. Failed cases run again next time.

The rule must account for everything that can change a verdict, including
shared helpers. Weld cannot infer those dependencies from test code. For
short tests, discovery can cost more than rerunning the suite. Weld caches
discovery by the full input digest. Set `max_batch_size` to bound each request
or `batch: false` to run one case at a time. Both stages honor `env`,
`timeout_ms` and `runtime`. `--rerun` forces fresh discovery and verdicts.

## 3. REAPI v2 caching and GitHub Actions

Use a trusted REAPI v2 cache on a private network. The client uses cleartext
HTTP/2, not TLS. Reads do not enable uploads. For GitHub Actions, after
installing Weld and staging the toolchain, a read-only step is:

```yaml
- run: weld --remote-cache "$CACHE_HOST_PORT" test //examples/catalog:check
```

Set `CACHE_HOST_PORT` to a reachable `host:port`. Add `--remote-cache-upload`
for trusted writers. `--offline` disables remote cache access and requires
Git dependencies to be available locally. `build --no-materialize` skips
writing final outputs. A hit supplies metadata first. Weld fetches the file
only when another action needs its contents or you ask for the output. If
the blob has been evicted, Weld reruns its producer and verifies that the
new bytes match the recorded digest.

### Sizing the CI cache

Measure stored bytes and transfers for your own workload. Compare the default
`frontier` upload scope with `--remote-cache-upload-scope all` on separate
cold runs. Budget for graph snapshots separately.

## 4. Branch-tracked dependencies and `BUILD.lock`

Put repository settings and target declarations in the **same root `BUILD`**.
For each `git_dep`, choose a full commit hash (`rev`), one upstream `branch`,
or a `branches` map keyed by the consuming repository's current Git branch:

```text
repo(name: "my_app")
git_dep(
    name: "shared_ui",
    url: "https://github.com/alice/shared-ui.git",
    branches: {"release": "stable", "*": "*", "default": "main"},
)
```

**An existing pin wins.** Switching branches does not refresh it. When
creating or refreshing a pin, Weld applies this example as follows:

| Local checkout | Upstream selection |
|---|---|
| `release` | Require `stable`. An exact mapping has no fallback. |
| Another named branch | Try the same name, then `main` if absent. |
| Detached `HEAD` | Use `main` directly. |

A network error is not a missing branch. It stops resolution.

```sh
weld lock              # Fill missing pins; preserve matching branch pins.
weld update shared_ui  # Refresh just this dependency.
weld update            # Refresh all branch-tracked dependencies.
weld --locked build //...
```

Commit the root `BUILD.lock` when tracking branches. Builds never write missing
branch pins. A fixed Git revision needs no duplicate record. Generated package
catalogs pin archives and transitive edges directly in their own `BUILD` files.
When migrating from 0.3.0, rename `WELD.lock` to `BUILD.lock` before running
`weld lock` to preserve existing branch pins.
An explicit `rev` works without a lock entry, but `--locked` rejects a
conflicting pin. Local overrides do not change what `weld lock` resolves.

## 5. Multi-repo workspaces (`BUILD` + `weld ws`)

To test `my-app` against a sibling checkout of `shared-ui`, put a `BUILD`
file in their parent directory. Only `workspace()` is required. For example:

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

Run builds from `my-app` or a subdirectory. Weld looks upward for `repo()`
and the enclosing `workspace()`. It discovers immediate child repositories
by their declared names, **not directory names**. If `shared-ui/BUILD` says
`repo(name: "shared_ui")`, that checkout replaces the Git pin for `@shared_ui`.
Duplicate names are an error. No separate workspace settings file is needed.

Alternatively, create the workspace with the built-in CLI. Replace `alice`
and the repository names with your own:

```sh
weld ws init my-ws --owner alice --main-branch main --ws-branch dev
cd my-ws
weld ws add my-app
weld ws add shared-ui
weld ws status
weld workspace status
weld ws worktree new feat-auth --repos my-app
weld ws worktree list
```

`weld ws status` reports Git branches and changes. `weld workspace status`
shows Weld's view of the workspace. `weld repo inspect` shows repository
settings. Short clone names use the configured GitHub owner, host, and protocol.
With `ws_branch` set, `weld ws add` switches to that branch or creates it
from the cloned checkout's current commit.

`worktree new` creates a sibling workspace sharing Git object storage. From
`../feat-auth`, use `weld ws worktree add shared-ui` to attach another checkout.
From the primary workspace, `weld ws worktree remove feat-auth` removes the
linked worktrees.

- `weld ws remove shared-ui` removes the local checkout, not its origin.
- `weld ws gh add` and `weld ws gh rename` use the GitHub CLI. **`weld ws gh
  remove shared-ui --yes` also deletes the remote GitHub repository.**

## 6. Disk and remote cache usage (frontier retention)

If your app uses a bundler from a pinned dependency, you may want to keep the
bundler executable without keeping every object file used to link it. The
*frontier* includes work in the root and local checkouts, plus its direct
inputs from pinned repositories.

By default, Weld retains all local artifacts and limits remote uploads to the
frontier. To prune local intermediates too, add this to the root `BUILD`:

```text
storage(cas_retention: "frontier", upload_scope: "frontier", stale_days: 14)
```

Pruning saves space but can cause a later rebuild or download. With no other
writers active, `weld clean --stale` prunes by age (14 days by default).
`weld clean` removes **all of `weld-out`**, including the graph and Git checkouts.

## 7. Global tool installs (`weld install`)

Install a target that returns `RunInfo`. With the catalog toolchain staged:

```sh
weld install //examples/catalog:catalog_tool --name word-catalog
weld install --list
weld uninstall word-catalog
```

The default destination is `~/.local/bin`. Use `--bin-dir` consistently for
a different directory. `--git URL` builds from a temporary checkout; `--rev`
selects a revision and `--subdir` selects the repository within it. Install
only from sources you trust.

## 8. Supported languages and third-party packages

The [root BUILD](BUILD) declares the repository, imports [Blood rules](rules/blood/defs.weld),
and defines the compiler target in one file:

```text
repo(name: "weld")
load("//rules/blood:defs.weld", blood)

blood.toolchain(
    name: "blood",
    compiler: ".blood/bootstrap/toolchain/blood",
    std: ".blood/bootstrap/toolchain/std-store",
)
```

The [catalog](examples/catalog/BUILD) uses `//:blood` to compile a binary and
adds its own index and test rules. Other toolchains are opt-in: copy a
fixture's `BUILD.example` to `BUILD` and follow its toolchain instructions.

| Language | Rules | Example |
|---|---|---|
| Blood | [Blood rules](rules/blood/defs.weld) | [Catalog](examples/catalog/) |
| C and C++ | [cc.weld](rules/cc.weld) | [Mixed libraries, generated headers](examples/languages/cc/) |
| Go | [Go rules](rules/go/defs.weld) | [Go modules](examples/languages/go/) · [Catalog](examples/languages/go/catalog/) |
| Rust | [Rust rules](rules/rust/defs.weld) | [Cargo crates](examples/languages/rust/) |
| JavaScript | [npm rules](rules/npm/defs.weld) | [npm packages](examples/languages/npm/) |
| Haskell | [haskell.weld](rules/haskell.weld) | [Library dependencies](examples/languages/haskell/) |
| Java and Kotlin | [jvm.weld](rules/jvm.weld) | [Mixed JVM project](examples/languages/jvm/) |
| Zig | [zig.weld](rules/zig.weld) | [Module graph](examples/languages/zig/) |

For example, with GCC and binutils installed:

```sh
cp examples/languages/cc/BUILD.example examples/languages/cc/BUILD
weld run //examples/languages/cc:hello
weld test //examples/languages/cc:all
```

The [language integration workflow](.github/workflows/languages.yml) shows
the exact compiler setup and build, run and test commands used in CI.

### Third-party packages

Declare direct dependencies in a dedicated catalog directory. Run the matching
update tool explicitly; it resolves the transitive graph and writes ordinary
`BUILD` targets with exact versions, download digests and dependency edges.
Check the generated file into Git alongside the resolver inputs. Review changes
like any other dependency update. A normal build fetches pinned archives as
needed, but doesn't ask a registry to select versions.

In a consuming repository, declare the checkout containing these rules as
`weld_rules` (the name `weld` is reserved for platform constraints). For
example, use `local_repo(name: "weld_rules", path: "../weld")` for local
experiments. Run the relevant command from the repository root:

```sh
weld run @weld_rules//rules/rust:sync -- third_party/rust  # Cargo.toml
weld run @weld_rules//rules/go:sync -- third_party/go      # go.mod
weld run @weld_rules//rules/npm:sync -- third_party/npm    # package.json
```

To share a catalog, run the same command in a dedicated third-party repository
and pin that repository in the application. Only the target label changes:
`//third_party/rust:itertools` becomes `@third_party//rust:itertools` if the
shared repository stores crates under `rust/`. Use `--offline` for builds only
after the required toolchains, repositories and archives are available locally.

npm supplies a package graph and a `node_modules` tree. A bundler such as
Rolldown can consume those artifacts, but the catalog itself requires no bundler.
See the examples above for supported package shapes and prerequisites.

### Rule building blocks

- `load(path, sym_a, sym_b)` imports named rules, functions, and constants for
  bare use; wildcards and duplicates are rejected. Single-name `load(path, alias)`
  keeps `alias.member` and also resolves `alias` bare when exported.
- `export_file`, `filegroup` and `alias` expose existing inputs. `http_file`
  and `http_archive` require a SHA-256 and accept a `url` or ordered `urls`.
- `ctx.actions.run(outs: ["a", "b"], ...)` returns ordered artifact handles.
  Reference them in commands with `$(out:a)` and `$(out:b)`. `$(out)` selects
  the first output. `cmd_args` supports `format`, `delimiter` and `hidden`.
- Use `ctx.actions.copied_dir`, `filtered_dir` and `merged_dir` to compose
  trees, then `tree.project("path")` to consume a file or subtree. An
  artifact's `path` is its staged path; `short_path` is its declared name.
- `ctx.actions.write_json` serializes artifacts as staged paths. Pass
  `with_inputs: true` to track their contents. `ctx.actions.dynamic` passes
  text inputs and optional `captures` to a callback. Intermediate actions
  have independent cache keys; the last action must emit the declared outputs.
- Return `DefaultInfo { outputs: [bin], sub_targets: {"data": [data]} }`
  to expose `//pkg:tool[data]`. `RunInfo`, `TestInfo` and `ValidationInfo`
  can coexist. `TestInfo.command` runs on request; `ValidationInfo.command`
  also runs during builds. `test_suite` groups test labels.

## 9. Measuring build performance

Compare cold builds, warm no-ops, and edits separately. Keep hardware,
toolchains, daemon state, and cache contents comparable. For example,
`weld --stats-json stats.json build //examples/catalog:index` records action
and cache counts alongside elapsed build time.

## 10. Areas for improvement

The daemon keeps the last validated plan and schedule in memory. Provider
values persist across restarts, but plans with dynamic callbacks are analyzed
again after a restart. The scheduler runs independent local actions together, but
waits for each group to finish before starting the next. A slow action can
therefore delay unrelated work. The daemon serializes requests; it doesn't
keep the entire build graph in memory.

## 11. When not to use Weld

Choose another tool if you need a stable Starlark ecosystem, remote execution,
TLS to the cache, or isolation for untrusted code. The default `auto` mode
uses Weld's native Linux sandbox (Landlock filesystem allowlists plus seccomp
or isolated private loopback) when supported by the kernel, and staging
otherwise. `--sandbox off` requests staging only unless the project requires
strict mode. Weld never retries a failed action without isolation.

For stricter declared-input checking, use `sandbox(mode: "strict")` in
`BUILD` or pass `--sandbox strict`. On Linux this requires Landlock (and, for
test/map actions, unprivileged user and network namespaces for private
loopback) with no external sandbox helper binary. Launch failures never
fall back to direct execution. Build actions see the writable staged worktree
and scratch, minimal read-only system libraries and `/proc`/`/dev` entries, and
no IP networking (only `AF_UNIX`/`AF_NETLINK`). Test and map actions receive the
same filesystem allowlist plus an isolated private loopback interface
(`127.0.0.1`/`::1`) with no external network access. A staged executable does
not get host command directories. A host program under `/bin` or `/usr/bin` gets
its own executable. Shell commands get `/bin` and `/usr/bin` for helpers.

For additional read-only system tools, declare `runtime: ["clang"]` (or
`gcc`, `go`, `zig`, `jvm`, `ghc`, `node`, `chrome`, `shell`) on `ctx.actions.run`
or `ctx.actions.map`. These are [fixed profiles](src/model/runtime.blood), not
arbitrary mount paths. They do not set `PATH` or inherit host variables. For
example, set `env: { PATH: "/usr/bin", HOME: "$(scratch)" }` to give a tool a
private writable home. Profiles and their executable hashes affect the action
key. An executable started indirectly by a script must be declared separately.

This is not a boundary for hostile builds.
It does not sandbox Weld itself, repository operations, downloads or the
program started by `weld run`.

## Configuration and self-hosting

Select target attributes using repository defaults, `--config section.key=value`
(or `-c`), and host constraints such as `@weld//os:linux` and `@weld//cpu:arm64`:

```text
repo("app", config: {build: {mode: "debug"}})
config_setting(name: "opt", values: {"build.mode": "release"})
genrule(name: "mode", out: "mode.txt",
        cmd: "echo " + select({":opt": "fast", DEFAULT: "debug"}) + " > $(out)")
```

Run `weld -c build.mode=release build :mode`. Later overrides win. A setting
matches when all its `values` and `constraint_values` match. The most specific
matching condition wins; incomparable matches are an error. `DEFAULT` handles
no match. `uquery` sees every branch and condition; `cquery` and `aquery` see
only selected dependencies.

`read_config("build", "mode", "debug")` reads an effective value with an
optional fallback. Register provider targets in order with
`repo("app", toolchains: [":linux_cc", ":generic_cc"])`, declare each with
`toolchain_type: "cc"`, then use `cc: ExecDep = toolchain_dep("cc")` as a rule
parameter. The first compatible target supplies its providers. Execution and
target platforms both use the host. Set `exec_compatible_with` or
`target_compatible_with` to a list of OS, CPU or combined constraints such as
`@weld//platforms:linux_x86_64`. Wildcards skip incompatible targets; explicit
builds fail. Use `visibility: []` for package-private targets or list allowed
patterns, for example `visibility: ["//clients/..."]`.

Use `BUILD` for shared settings. Keep personal overrides in an untracked
`.weld.local` at the workspace or repository root. It accepts `local_repo`,
`config`, `cache`, and `storage`, for example:

```text
local_repo(name: "shared_ui", path: "../experimental-ui")
cache(endpoint: "cache.example.org:8980", instance: "dev")
```

Paths are relative to the declaring file. For local repositories, later
settings win: workspace `BUILD`, repository `BUILD`, discovered siblings,
workspace `.weld.local`, repository `.weld.local`, then `--override shared_ui=PATH`.
A command-line path is relative to the current directory.

The [root BUILD](BUILD) builds Weld from the pinned packages in
[third_party/blood/BUILD](third_party/blood/BUILD). Stage the toolchain and
packages into `.blood/bootstrap`, and `//:weld` invokes the staged compiler
offline:

```sh
weld run //rules/blood:bootstrap -- --fetch --out .blood/bootstrap
weld run //:weld -- --version
```

See [DESIGN.md](DESIGN.md) for the incremental build contract and source map.
