# Weld

Weld is a local incremental build tool. It reads Starlark build definitions and stores the observations behind each result. A new process can reuse an unchanged target without evaluating its build definitions again.

This checkout implements a Linux development slice. Run it only on repositories and tools you trust. Commands run in staged directories, **not** an operating-system sandbox.

## Build and test Weld

Use Buck2, Git and the Linux C/C++ toolchain. Buck2 fetches pinned Rust dependencies, including the Starlark interpreter and SQLite.

```console
buck2 build //:weld --show-output
buck2 test //...
buck2 run //:weld -- --help
```

Use the binary path printed by the first command as `weld` below. Run from the root of this checkout. The example uses GNU `sort` and `cmp`.

## Try a build across fresh processes

```console
weld build //examples/catalog:index
weld test //examples/catalog:check
weld test //examples/catalog:check --json
weld test //examples/catalog:check --rerun
```

A clean graph hit skips the action cache entirely. After an edit and revert, Weld also checks for an older matching `genrule` result. It reuses that result only when all recorded output bytes are still available. `action_cache_lookups` and `action_cache_hits` distinguish the two cases.

The [catalog](examples/catalog/BUILD) uses a [Starlark macro](examples/catalog/catalog.bzl) to sort two word lists. The test compares the result with a checked-in index.

1. Run the sequence above. The second test command should report a cached pass. The last one should run the test again.
2. Add another `ash` to [trees.words](examples/catalog/trees.words). The input changed. The sorted, unique index should not change.
3. Replace that extra line with `birch`. The index now differs. The test should fail.
4. Remove the extra line. Rerun the command to verify recovery.

`--json` includes test outcomes and counters. Compare `starlark_build_evals`, `actions_executed` and `nodes_marked_suspect`. An edit can mark many nodes without executing many tools. Use `--stats-json FILE` to write counters separately.

## Write a package

A Git root or a `REPO.weld` marker identifies a repository. Use `--repo DIR` to select one explicitly. A `BUILD` file declares a package. `//:name` names a root target. `//pkg:name` names a target in a package. `:name` is package-relative. `//...` selects the current repository.

```starlark
genrule(
    name = "sorted",
    srcs = ["input.txt"],
    outs = ["sorted.txt"],
    cmd = ["/usr/bin/sort", "-o", "$(OUT sorted.txt)", "$(SRCS)"],
    env = {"LC_ALL": "C"},
)
```

`cmd` is an argument list, not a shell expression. Use `$(SRCS)` or `$(OUTS)` as separate arguments to expand lists. `$(location :sorted)` selects a declared dependency with one output. `$(OUT sorted.txt)` names a declared output of the current action.

The initial rule set includes `export_file`, `filegroup`, `alias`, `genrule`, `test_rule` and `mapped_test_rule`. Use `load` for macros and `glob` for source lists. `weld run //:app -- ARG...` runs an executable after building it. Under `--json`, the program's output goes to stderr so stdout remains machine-readable.

## Select one output

A consumer of `:generate[api.txt]` observes just that file. Quote the brackets on the command line:

```console
weld build '//examples/catalog:index[index.txt]'
```

When a command declares multiple outputs, requesting two of them still runs the command at most once on a normal cache miss. If only another output changed, a consumer of `api.txt` can skip execution and its action-cache lookup. Selecting a single output does not remove other valid outputs. Removing the declaration itself invalidates that selection.

## Independent test cases

`mapped_test_rule` is the first application of keyed execution. The discovery tool describes cases. The runner executes requested misses. The command combines results by ID, including passes reused from previous processes. There is no need to declare a separate target per test.

- The discovery tool writes `WELD_MANIFEST`. Each case has a stable `id`, a `fingerprint` and optionally a list of declared `inputs`.
- The runner reads `WELD_REQUEST`. It writes `WELD_REPORT` with one result per requested ID. Each result contains `id`, `outcome` (`pass` or `fail`) and optional `diagnostics`, `stdout`, `stderr` and `duration_ms`.
- Use `--case ID` to select a case. Use `--rerun` to bypass Weld's verdict reuse. Test tools must not independently skip requested cases.
- Use `batch = True` only if each item gives the same result alone and alongside other items.
- By default, every `srcs` file affects every case. A trusted discovery adapter may declare `fingerprint_covered_srcs` as a subset of `srcs`. Its per-case fingerprint must fully account for those sources. Weld still hashes the other sources, explicit case inputs, tool, arguments, environment and dependencies.

See [integration tests](tests/cli_integration.rs) and the [Rust fixture tool](tests/fixture_tool.rs) for the complete protocol examples.

## Transfer a local checkpoint

After building in checkout A, choose a new file outside the checkout:

```console
weld state save ../baseline.sqlite
```

In a fresh checkout B of the same project, using the same Weld binary:

```console
weld state restore ../baseline.sqlite
weld test //examples/catalog:check --json
weld build //examples/catalog:index --json
```

Only restore trusted files. The graph can contain commands, paths, environment values and test output. This is not a public artifact. Save refuses to overwrite a file. Restore requires an empty graph destination. These commands copy the last committed graph, not the working tree or the artifact store.

A relocated checkout rechecks its observations. It can reuse a passing test without downloading the output. Requesting the actual index may run the producer again if its bytes are missing. Without a remote artifact store, the graph alone cannot eliminate that work.

## State and limits

Weld owns `weld-out/`. Keep it out of source control. Local graph state and content-addressed artifacts live under `weld-out/state/`. Requested outputs appear under `weld-out/out/`. Start cold by moving the entire output directory aside while no commands are running.

This release does not provide remote execution, shared CI snapshot publication, a resident watcher, cross-platform toolchains or general user-defined rule providers. It tracks loaded modules conservatively. The SQLite schema is private local state, not a portable interchange format. See [the design contract](DESIGN.md) for the intended invariants.
