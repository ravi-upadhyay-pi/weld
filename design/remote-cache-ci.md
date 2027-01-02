# Remote cache, execution, and CI

CI runners start with an empty disk on every job, and hosted cache services such as the GitHub Actions Cache API enforce tight storage (`10 GiB`) and metadata rate limits (`100` calls/min). Weld ships a compact, standard REAPI v2 client covering remote caching, remote execution, TLS, custom headers, Build-without-the-Bytes (BwtB), and per-producer lazy eviction recovery.

## Design

### REAPI v2 client and TLS

Weld implements a standard REAPI v2 gRPC-over-HTTP/2 client (`h2` and `h2c`) across [reapi.blood](../cache/reapi.blood), [reapi_exec.blood](../cache/reapi_exec.blood), [reapi_codec.blood](../cache/reapi_codec.blood), and [reapi_tree.blood](../cache/reapi_tree.blood), wrapped by [remote.blood](../cache/remote.blood). It speaks five standard services:

- `build.bazel.remote.execution.v2.Capabilities` (`GetCapabilities`, lazily querying the server's batch size limit, defaulting to `2 MiB`)
- `build.bazel.remote.execution.v2.ActionCache` (`GetActionResult`, `UpdateActionResult`)
- `build.bazel.remote.execution.v2.ContentAddressableStorage` (`FindMissingBlobs`, `BatchUpdateBlobs`, `GetTree`)
- `google.bytestream.ByteStream` (`Read`, `Write` in `256 KiB` chunks over a dedicated HTTP/2 socket that pumps `WINDOW_UPDATE` frames)
- `build.bazel.remote.execution.v2.Execution` (`Execute`, `WaitExecution` server-streaming, resuming via `WaitExecution` up to `2` times if the stream ends before the operation finishes)

**CLI flags and manifest fields** ([args.blood](../cli/args.blood), [manifest.blood](../repo/manifest.blood)):

| Flag / field | Purpose |
| --- | --- |
| `--remote-cache <url>` | Enables remote cache reads (read-only by default). Also `storage(remote_endpoint: ...)`. |
| `--remote-cache-upload` | Opts into remote writes (always frontier-only; also `storage(upload: true)`). Queries `FindMissingBlobs`, uploads missing blobs, and calls `UpdateActionResult` last so partial uploads never publish dangling results. |
| `--remote-exec <url>` | Enables REAPI v2 remote execution (`Execute` / `WaitExecution`). Supports split `--remote-cache` and `--remote-exec` endpoints. |
| `--remote-platform KEY=VALUE` | Repeatable execution platform property. Sorted before fingerprinting; remote actions exclude the local `strict` sandbox probe so macOS and Linux clients share identical action digests. |
| `--remote-tls` | Forces TLS (`https://` / `grpcs://`). `grpcs://` and `https://` enable TLS automatically; passing `--remote-tls` with explicit `grpc://` or `http://` fails immediately (Weld **never** downgrades TLS to cleartext). Also `storage(tls: true)`. |
| `--remote-ca-cert <path>` | Custom PEM trust anchor file (otherwise uses system TLS root certificates). Also `storage(ca_cert: ...)` / `cache(ca_cert: ...)`. |
| `--remote-header KEY=VALUE` | Repeatable custom gRPC metadata header (for example, auth tokens). **CLI-only** (not in `BUILD`), keys must match lowercase ASCII `[a-z0-9_.-]`, values are redacted in error messages, and headers are never persisted or included in action fingerprints. |
| `--offline` | Disables remote fetches and fails on uncached downloads or unhydrated sparse files. |
| `--no-materialize` | Skips materializing requested `build` outputs to `weld-out/gen/` (useful for verification-only builds). |

**Remote execution safeguards:**

- **Stdio cap:** Remote `stdout` and `stderr` digest hydrations are capped at `16 MiB` per stream (larger streams are omitted with a marker rather than fetched).
- **Directory outputs:** Supports `tree_digest` output directories (not `root_directory_digest`) in addition to individual output files.
- **Output containment:** Declared outputs must live under any non-empty `cwd` (REAPI v2 forbids `..` in `output_paths`), and returned output paths are validated strictly against the declared action outputs.

### Build-without-the-Bytes (BwtB)

Remote `ActionCache` and `Execution` results return output digests and directory tree manifests without downloading file contents. Weld records the action's recipe as deferred and hydrates blobs from the remote CAS only when a local downstream consumer executes or when the user materializes an output (for a projected child of a directory artifact, only the projected file or sub-manifest is hydrated). For consecutive remote actions, Weld uses `FindMissingBlobs` for remote-to-remote BwtB without bouncing intermediate bytes through the local client, and handles split `--remote-cache` / `--remote-exec` hydration transparently.

### Lazy eviction recovery

In [recovery.blood](../engine/recovery.blood), Weld never assumes that a blob referenced by the local graph or a remote `ActionCache` entry is still present. Before executing a consumer or materializing an output, `ensure_bytes` checks the local CAS (and calls `remote.hydrate` if the producer is deferred and not `local_only`, placing blobs directly into `cas/sha256/` or `cas/exec/` by their `executable` flag). If any required blob is missing:

1. Weld removes the producer's deferred recipe before replaying it, bounding recovery to at most one execution per producer even across diamond dependencies.
2. It recursively ensures bytes for the producer's inputs, reruns only that producer, and verifies the reproduced outputs.
3. For a `.Run` producer, if replay produces different bytes (from a nondeterministic tool), Weld updates `values`, records updated edges and revisions in the ledger, clears stale cached projections, and returns `changed = true` so callers refresh downstream digests. For non-`.Run` actions, mismatched bytes fail immediately.
4. When uploads are enabled and the producer is in the frontier (and not `local_only`), Weld re-uploads the recovered result.

### Pairing with `reapi-cache` and `setup-ci` on GitHub Actions

On GitHub Actions, Weld pairs with two companion repositories:

- [`ravi-upadhyay-pi/reapi-cache`](https://github.com/ravi-upadhyay-pi/reapi-cache) — a standard REAPI v2 proxy backed by the GitHub Actions Cache API.
- [`ravi-upadhyay-pi/setup-ci`](https://github.com/ravi-upadhyay-pi/setup-ci) (`ravi-upadhyay-pi/setup-ci/weld@weld-v0.6.0`) — installs Weld, starts `reapi-cache` as a local sidecar, and restores/saves the `graph.db` snapshot.

Instead of uploading tens of thousands of tiny blobs as individual cache entries, `reapi-cache` packs small blobs into `96 MiB` packs grouped by `package_dir` alongside dedicated `:trees` chunks, and serves reads via coalesced HTTP `Range:` GETs (`512 KiB` max gap) with `--pack-validation=lazy`. On warm `graph.db` + cold CAS runs, `package_dir` packing achieved `97%` chunk utilization while staying well below GitHub Actions' `100` calls/min limit.

## What Buck2 / Bazel does

- Both Buck2 and Bazel ship mature REAPI v2 remote execution and remote caching with TLS, mTLS, OAuth/gRPC authentication, and BwtB (`--remote_download_minimal` in Bazel, lazy materialization in Buck2).
- On GitHub Actions without a dedicated remote cache server, teams typically rely on third-party wrappers or `actions/cache` over whole repository/disk caches.
- When a remote cache advertises a digest and later drops the blob mid-build, Bazel and Buck2 fail the build rather than replaying a single producer in place (Bazel provides `--experimental_remote_cache_eviction_retries`, which restarts the invocation). Weld recovers per producer within the same invocation, making `--pack-validation=lazy` safe.

## Tradeoffs and limitations

- **`pkg/tls` is pre-alpha and unaudited:** TLS transport is powered by Blood's `pkg/tls` library, which is pre-alpha and has not undergone an independent security audit. Prefer private networks or audited TLS-terminating proxies for highly sensitive environments.
- **No mTLS or credential helper plugins yet:** Authentication uses explicit `--remote-header` values on the CLI rather than mutual TLS client certificates or interactive OAuth helpers.
- **Remote upload is always frontier-only:** Intermediate blobs derived solely from pinned external repositories are intentionally excluded from remote uploads (see [storage-and-frontier.md](storage-and-frontier.md)).
- **Baseline mismatch in M1–M4:** The controlled fake-GHA M1–M4 matrix below is from the Rust-era baseline (`eda7090`) and has not yet been re-run on Blood `v0.5.1`.

## Benchmark

### Real GitHub Actions CI — `kids-learning` (`523` targets, `1,014` tracked files)

| Metric | Cold baseline (`v0.5.0`, run `53287651339`) | Warm CI (`v0.5.1`, run `53299488117`) |
| --- | --- | --- |
| Total job time | `2m 43s` | — |
| `build` | `98.1 s` (`1,935` actions) | **`8.8 s`** (`413` actions, `1,522` cached) |
| `test //...` (`15/15`) | `47.4 s` (`//letter_cove:sound_browser_test` `44.7 s`) | **`16.9 s`** (`//letter_cove:sound_browser_test` **`14.8 s`**) |
| Deploy artifact | `36.36 MiB` (`38,127,793 B`) | — |
| `weld-*` GHA cache total | `10` entries, `710.22 MiB` (`6.9%` of `10 GiB`) | `18` entries, `749.58 MiB` |
| New bytes added by run | `710.22 MiB` (`2.84 MiB` graph, `1.53 MiB` index, `705.84 MiB` packs) | **`4.43 MiB`** (`2.82 MiB` graph, `1.54 MiB` index, **`0.07 MiB`** delta pack) |

### Controlled fake-GHA matrix (Rust-era `eda7090` baseline)

*Measured against a simulated GitHub Actions Cache API (`35 ms` RTT, `200 MiB/s`-class throughput) on the Rust-era `eda7090` baseline; not yet re-run on Blood `v0.5.1`.*

| Scenario | Time | Hits / work | Transfer / packs | Meta calls | Chunk util |
| --- | --- | --- | --- | ---: | ---: |
| **M1** Cold build + flush | `88.3 s` + `8.45 s` | `0` hits | `868.6 MiB` up, `11` packs | `25` | — |
| **M2** Warm `graph.db`, cold CAS | `1.70 s` | `0` actions | `24.14 MiB` down, `9` range GETs | `2` | `97%` |
| **M3** Warm `graph.db`, 1-file edit | `5.26 s` | `1` file hashed | `6.6 KiB` delta pack | `9` | `97%` |
| **M4** No `graph.db`, cold CAS (`-j 16`) | `8.51 s` | `1,233/1,233` hits | `6.77 MiB` down (vs `4.58 GiB` raw CAS, `693×` less) | — | — |
