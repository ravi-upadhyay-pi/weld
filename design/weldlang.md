# Weldlang

Weldlang is Weld's embedded, typed configuration and rule language. It replaces the multi-file split of traditional build systems with one syntax across `BUILD` files, `.weld` rule modules, and `.weld.local` override files.

## Design

### Single language and module layout

The front end lives under `lang/`:

- [lexer.blood](../lang/lexer.blood) and [parser.blood](../lang/parser.blood) parse `BUILD` and `.weld` files into [ast.blood](../lang/ast.blood).
- [cone.blood](../lang/cone.blood) separates repository-level header declarations (`repo()`, `workspace()`, `git_dep()`, `local_repo()`, `storage()`, `cache()`, `config()`, `sandbox()`, `toolchain()`) from target declarations and computes per-symbol dependency-cone hashes.
- [eval.blood](../lang/eval.blood), [builtins.blood](../lang/builtins.blood), [value.blood](../lang/value.blood), and [diag.blood](../lang/diag.blood) evaluate packages and report span-accurate diagnostics.

Upward discovery reads only the repository header cone and stops at `workspace()`, so finding the active repository and applying overrides does not require evaluating target declarations or loading rule modules.

### Core language features

- **Explicit imports**: `load(path, a, b)` imports named symbols; `load(path, alias)` imports a module under an alias. Wildcard imports and duplicate symbol bindings are rejected.
- **Rules and tests**: `rule` and `test_rule` declare reusable build and test targets with typed attributes (such as `str`, `bool`, `File`, `Dep`, `ExecDep`, `Vec<T>`, `Option<T>`, `Map<K, V>`).
- **Providers**: rules return structured provider values — `DefaultInfo` (including `sub_targets`), `RunInfo`, `TestInfo`, and `ValidationInfo` — plus custom named providers.
- **Configuration and toolchains**: `select()` branches on `config_setting` matchers; `read_config` reads typed configuration flags with defaults; `toolchain_dep` resolves registered toolchains for the active execution/target configuration.
- **Actions** ([analysis.blood](../engine/analysis.blood)): `ctx.actions` provides `run`, `copy`, `write`, `write_json`, `download`, `extract`, `copied_dir`, `symlinked_dir`, `filtered_dir`, `merged_dir`, `dynamic` (runtime graph expansion from a produced file), and `map` (batched, independently cached test/item discovery and execution).
- **Visibility**: targets declare `visibility` lists restricting which packages can depend on them.

### Fine-grained cone separation and invalidation

When a `.weld` file exports multiple rules, `cone.blood` hashes each exported symbol together with only the helper definitions it transitively references. Editing an unrelated rule in a shared `.weld` file changes its own cone hash without invalidating targets that use other rules from the same file. Packages that use `glob()` also record the directory listing hash so membership changes invalidate the cached plan while unrelated file edits are skipped.

## What Buck2 / Bazel does

Bazel uses untyped Starlark (a deterministic Python dialect) split across `BUILD`, `.bzl`, and `MODULE.bazel` (plus legacy `WORKSPACE`). Buck2 adds optional type annotations and a faster Rust Starlark interpreter (`starlark-rust`), alongside `.buckconfig` INI files and lazy `tset` projections with deferred evaluation across targets.

Both Starlark implementations enjoy a huge existing library of community rules and idiomatic Python-like helpers. Weldlang trades that ecosystem for one unified syntax (no `.buckconfig` or separate `MODULE.bazel` grammar), built-in per-symbol cone hashing, and a tiny binary footprint without embedding a full Starlark runtime.

## Tradeoffs and limitations

- **No Starlark ecosystem**: existing Bazel `.bzl` and Buck2 rule repositories cannot be imported directly; rules must be written or adapted in Weldlang.
- **Smaller standard library**: some convenience helpers common in Starlark (such as `has_field`, `get`, `len`, and `zip`) are currently missing.
- **No cross-action lazy `tset` projections yet**: `tset` (`ctx.actions.tset`) supports acyclic DAG-structured command-line flattening without duplicates, but does not yet provide Buck2-style lazy projection callbacks or deferred cross-package serialization.
- **Limited editor tooling**: syntax highlighting and language-server support are minimal compared to Starlark/Buildifier.

## Benchmark and footprint

Measured on Linux x86_64:

| Metric | Weld `v0.5.1` | Buck2 | Comparison |
| --- | ---: | ---: | --- |
| Release binary size | `10.96 MiB` (`11,496,120 B`) | `142.95 MiB` (`149,896,448 B`) | `13.04×` smaller |
| `uquery` (`N=100` targets, cold, `v0.5.0`) | `6.55 ms` | `157.02 ms` | `23.97×` faster |
| `uquery` (`N=100` targets, daemon, `v0.5.0`) | `7.25 ms` | `25.27 ms` | `3.49×` faster |
