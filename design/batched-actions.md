# Batched actions (`ctx.actions.map`)

A standard `test` target reruns its entire suite whenever any declared input changes. Fine-grained language toolchains (such as Blood) can identify the exact `K` affected cases out of `N`, yet lowering those `K` cases into `K` separate actions pays process startup, runtime initialization, and compilation setup `K` times. Weld solves this with `ctx.actions.map` ([mapped.blood](../engine/mapped.blood)): it caches verdicts per individual test case while executing only the `K` dirty cases together in one batch (or a bounded sequence of batches).

## Design

A rule registers a mapped test action via `ctx.actions.map` ([analysis.blood](../engine/analysis.blood)), providing `discover_cmd`, `batch_cmd`, shared `hidden` inputs (runner binary, compiler, shared data), per-case tracked `inputs` / `srcs`, optional `fingerprint_covered_inputs`, and optional `batch` / `max_batch_size` bounds.

### Execution flow

1. **Scope and discovery cache:** Weld fingerprints the target owner, action identifier, commands, environment, and `hidden` inputs (excluding per-case `inputs` and `fingerprint_covered_inputs`) to pick a local cache directory `cache_dir`. It also computes a discovery digest covering all inputs. If `discovery-<digest>.json` already exists in `cache_dir` and `--rerun` is not set, Weld reuses it without running `discover_cmd`.
2. **Discovery (`discover_cmd`):** On a discovery miss, Weld runs `discover_cmd` with `WELD_MANIFEST` pointing to a JSON file path inside the step scratch directory. The tool writes:

   ```json
   {
     "cases": [
       { "id": "pkg.mod.test_a", "fingerprint": "...", "inputs": ["path/to/fixture"] }
     ]
   }
   ```

   Every `id` must be non-empty and unique; every optional entry in `inputs` must match a declared `inputs`, `srcs`, or `fingerprint_covered_inputs` artifact. Weld sorts cases by `id`, applies any `--case` (exact match; fails if unknown) or `--filter` (substring) selector, and saves the manifest atomically.
3. **Per-case cache check (zero-staging fast path):** For each selected case, Weld hashes `(scope, id, fingerprint, sorted declared case inputs + content identities)` into a case key and checks `<cache_dir>/<key>.json`. If every selected case has a cached `"pass"` verdict and `--rerun` is not set, `mapped.cached` returns the `TestReport` directly without staging any inputs or spawning any process.
4. **Batched execution (`batch_cmd`):** Only the `K` missing or previously failed cases (or all selected cases on `--rerun`, whose existing pass files are deleted before spawning so an aborted runner never leaves stale passes) are sent to `batch_cmd`. Weld splits the list according to `max_batch_size` (`0` means one unbounded batch; `batch: false` lowers to `max_batch_size = 1`). For each batch, Weld writes `WELD_REQUEST` (`{"cases": [{"id", "fingerprint"}]}`) and reads `WELD_REPORT` (`{"results": [{"id", "outcome", "diagnostics"?, "stdout"?, "stderr"?, "duration_ms"?}]}`).
5. **Scratch isolation:** Each discovery or batch step receives its own `WELD_SCRATCH_PATH` (also exported as `TMPDIR`, and `TEMP` / `TMP` on Windows) plus a shared `WELD_MAP_SCRATCH` directory preserved across discovery and all batches within the same mapped invocation. Under strict sandboxing, Weld binds the outer map scratch directory so both paths remain visible.
6. **Mixed-report semantics:** `batch_cmd` may exit `0` (all passed) or `1` when at least one case reports `"fail"` and `WELD_REPORT` is present and complete (an exit `1` with an all-pass report, missing/duplicate/unexpected case IDs, or any other exit code fails the action without saving verdicts). Weld persists each newly passing case verdict atomically, leaves failing cases uncached so they rerun next time, and marks the target failed whenever any selected case failed.

### The `K` vs `N` cost model

Let a target contain `N` tests with shared startup cost `S` (launching the runner, loading a store/VM, or compiling a shared harness) and per-test execution cost `T`. When `K` of `N` tests are dirty:

| Strategy | Invocations | Total CPU time | Serial wall time |
| --- | --- | --- | --- |
| Monolithic target | `1` | `S + N * T` | `S + N * T` |
| Unbatched (`K` actions) | `K` | `K * (S + T)` | `K * (S + T)` |
| Weld batched (`1` batch, `K > 0`) | `1` | `S + K * T` | `S + K * T` |
| Weld batched (`B` batches via `max_batch_size`) | `B` | `B * S + K * T` | `B * S + K * T` |

Unbatched per-test actions actually spend *more* total CPU than a monolithic run whenever `K * (S + T) > S + N * T`, i.e., `K > (S + N * T) / (S + T)`.

## What Buck2 / Bazel does

Neither Buck2 nor Bazel caches individual test cases inside a single dynamically batched action:

- **Buck2 `dynamic_output`** lets a rule inspect an artifact and emit follow-up actions, so it can emit either one monolithic test action (losing per-case caching) or `N` separate per-test actions (paying `S` up to `K` times on every edit). It does not merge the `K` cache-missed cases back into a single invocation after cache lookup.
- **Bazel test sharding (`shard_count`)** partitions a test target into a fixed count of static shards distributed by index, not by per-case input fingerprints. A single-line edit still reruns every test in every shard whose inputs changed. **Bazel persistent workers** amortize `S` across actions on a warm local machine, but require a long-lived worker protocol, do not eliminate `S` on fresh ephemeral CI runners, and still cache at action granularity rather than per discovered case.

## Tradeoffs and limitations

- **Complete input declarations are the rule's job:** Weld cannot infer undeclared dependencies read by a test. Any shared runner, compiler, toolchain, or fixture affecting verdicts must be declared in `hidden` (for shared invalidation) or `inputs` / `srcs` / `fingerprint_covered_inputs` (for per-case invalidation).
- **Order and batch independence:** `batch_cmd` must produce identical pass/fail outcomes whether a case runs alone, reordered, or alongside any subset of sibling cases.
- **Overhead on tiny suites:** When `N * T` is already smaller than the cost of discovery JSON serialization and spawning `discover_cmd`, a plain `test` target is faster.
- **Local pass cache only:** Per-case verdict files and discovery manifests live under the local CAS `tests/` directory and are not uploaded to REAPI.
- **Sequential batch loop today:** In [mapped.blood](../engine/mapped.blood), `evaluate` runs batches split by `max_batch_size` sequentially inside one mapped action (`while start < request.cases.len()`). `max_batch_size` therefore bounds per-invocation memory, timeout, and failure blast radius today rather than fanning batches out across multiple worker threads automatically.

## Benchmark

### Measured (`rules-blood`, Rust-era baseline)

*These numbers were measured on the Rust-era Weld baseline for `rules-blood` and have not been re-run on Blood `v0.5.0` or side by side against Buck2 `dynamic_output`.*

- **Fast unit tests (`6/12` dirty):** `1.49 s` batched vs `5.77 s` unbatched (`3.87×` faster).
- **Compute-heavy tests (`3/12` dirty):** `4.96 s` batched vs `7.95 s` monolithic (`1.60×` faster) and `13.23 s` unbatched (`2.67×` faster).
- **Real `rules-blood //tests:runner_tests` (1-line edit):** `30/31` IR shards skipped, `1/14` test executed.

### Analytical worked model (not a measurement)

*The table below is an analytical calculation—not a benchmark measurement—for a hypothetical suite of `N = 100` tests with `S = 15 s` shared startup and `T = 5 s` per test (`20 s` per unbatched action, `515 s` monolithic), assuming a cached discovery hit when `K = 0`.*

| Dirty `K` | Monolithic | Unbatched (serial / CPU) | Weld 1-batch | Speedup vs monolithic | Speedup vs unbatched |
| ---: | ---: | ---: | ---: | ---: | ---: |
| `0` | `515 s` | `0 s` | `0 s` | — | — |
| `1` | `515 s` | `20 s` | `20 s` | `25.75×` | `1.00×` |
| `3` | `515 s` | `60 s` | `30 s` | `17.17×` | `2.00×` |
| `10` | `515 s` | `200 s` | `65 s` | `7.92×` | `3.08×` |
| `25` | `515 s` | `500 s` | `140 s` | `3.68×` | `3.57×` |
| `26` *(crossover)* | `515 s` | `520 s` | `145 s` | `3.55×` | `3.59×` |
| `50` | `515 s` | `1,000 s` | `265 s` | `1.94×` | `3.77×` |
| `100` | `515 s` | `2,000 s` | `515 s` | `1.00×` | `3.88×` |

Notice the crossover at `K = 26`: unbatched per-test actions spend `26 * 20 = 520` CPU-s, already exceeding the `515 s` monolithic run—which is why naive unbatched per-test actions frequently lose to monolithic runs in total compute.

**8-worker wall-clock and CPU-seconds caveat (`K = 10`):** With `8` parallel workers, unbatched actions (`ceil(10 / 8) * 20 s`) finish in `40 s` wall time while spending `200` CPU-s. A single Weld batch takes `65 s` wall time while spending only `65` CPU-s. Splitting the `10` cases across `8` parallel batches (`1–2` cases per batch) finishes in `15 + 2 * 5 = 25 s` wall time at `8 * 15 + 10 * 5 = 170` CPU-s (and `max_batch_size = ceil(10 / 8) = 2` yields `5` batches of `2`, taking `25 s` wall and `125` CPU-s if dispatched in parallel; note the sequential batch-loop limitation above). Batching therefore saves *both* wall time and CPU-seconds on small CI runners (`2–4` vCPU), and continues to save CPU-seconds on wider runners.
