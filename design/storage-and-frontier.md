# Local storage, frontier retention, and disk usage

Content-addressed build caches grow rapidly when they keep every downloaded archive, extracted file, duplicate executable, and transitive `.rlib` forever. Weld combines read-only hardlinks, split executable storage, always-on frontier retention, sparse external Git checkouts, and automatic daily pruning to keep `weld-out/` compact without manual cleanup scripts.

> Items marked `*` below are **planned** and not yet implemented.

## Design

### Read-only `gen/` hardlinks and split `cas/sha256` vs `cas/exec`

Implemented in [local.blood](../cache/local.blood) and [local_gc.blood](../cache/local_gc.blood):

- **Read-only materialized outputs:** `Session.publish()` hardlinks `weld-out/gen/` outputs straight to read-only CAS blobs (`0` bytes copied). Fifty identical `1 MiB` outputs share **one** inode.
- **Single-copy executable storage:** POSIX stores one permission bitmask per inode. Non-executable blobs live under `cas/sha256/<shard>/<hash>` (`0o444` POSIX, `0o644` Windows); executable blobs live under `cas/exec/<shard>/<hash>` (`0o555` POSIX). Archive extraction, downloads, and remote hydration call `put_bytes_with_mode` to store executables directly in `cas/exec/` without creating a duplicate in `cas/sha256/`. Garbage collection tracks `LiveBlobs { sha, exec }` separately.

### Always-on frontier retention and action purity

Frontier retention is **always on** for both local disk and remote uploads — there is no toggle to disable it. In [frontier.blood](../engine/frontier.blood), Weld computes an `O(V + E)` immutable-origin purity closure and keeps active/root repositories, requested outputs, and their direct boundary inputs from pinned external repositories, while dropping reconstructible upstream intermediates.

`is_pure_action` is **decoupled from sandbox mode** (so macOS, Windows, and `--sandbox off` all get frontier pruning):

| Action kind / attribute | Pure? |
| --- | --- |
| `local_only` or empty `outputs` | `false` (always kept) |
| `.Download` | `true` |
| `.Write` | `true` iff owned by an external pinned repo (`OwnerScope.External`); never pure in active/root repos |
| `.Extract`, `.Copy`, `.Tree` | `true` iff `has_inputs` (`input_count > 0`) |
| `.Run` | `true` iff `has_inputs` (`input_count > 0`; `host_tools` and `runtime` are fingerprinted) |

```text
  [ext dl] -> [ext tar] -> [ext rlib] -> [root compile] -> [final site*]
   (pure)      (pure)     (boundary!)    (active repo)     (requested)
    DROP        DROP         KEEP            KEEP             KEEP
```

### Daily `.last_sweep`, auto-`VACUUM`, and manual cleanup

In [retention.blood](../cache/retention.blood):

- **Daily auto-prune (`prune_if_due`):** Stores a wall-clock nanosecond timestamp in `weld-out/.last_sweep` (`24 h` interval when `stale_days > 0`; default `14` in `storage()`). Frontier pruning triggers automatically after an external action executes; age-based sweeping runs when `.last_sweep` is due. Automatic `VACUUM` runs **only when SQLite freelist bytes `>= 16 MiB`**.
- **Manual cleanup:** `weld clean` removes everything in `weld-out/` except `state.lock`. `weld clean --stale [DAYS]` always prunes unreferenced and non-frontier blobs immediately, removes blobs older than `DAYS` when `DAYS > 0` (`DAYS` defaults to `storage.stale_days`), sweeps dead `ActionCache` rows, and always runs `VACUUM`.

### Sparse blobless external Git checkouts

External `git_dep` checkouts clone with `--filter=blob:none` and materialize only `**/BUILD`, `**/*.weld`, and `/BUILD.lock` initially (recording tracked paths in `.git/weld-files`). Because `.weld` files cannot be generated at execution time, loading and analysis are complete without fetching source blobs. Individual external source files are fetched lazily via `hydrate_file` only when an action actually reads them; under `--offline`, `git --no-lazy-fetch` prevents promisor fetches (Git >= 2.40), restores `.git/info/sparse-checkout`, and fails with an explicit error.

### SSD wear (honest estimate)

Hardlink `mkdir`, `linkat`, `unlink`, and `rmdir` copy **zero** file bytes — they mutate tiny metadata coalesced in Linux's page cache and `ext4`'s `5 s` journal commit, cancelling most short-lived staging directories in RAM before touching flash. Meaningful flash writes come from compiler outputs and `VACUUM` (gated at `>= 16 MiB` daily).

Against a typical `1 TB` consumer NVMe rated for **`600 TBW`** (decimal terabytes, `10¹² B`):

- `584 MiB/day` (100 Rust rebuilds/day) ≈ **`0.22 TB/year`** (`0.037%/year`).
- `10 GiB/day` ≈ **`3.92 TB/year`** (`0.65%/year`, `~153` years).

### Planned (`*`): global hardlinked CAS

- **Global hardlinked CAS (`~/.cache/weld/cas/`) + `weld clean --global` `*`:** Deduplicate identical blobs (such as `node` `121.1 MiB`) across repositories and `weld install` via hardlinks (`nlink` counts live references with zero central registry), falling back to repo-local `cas/` on cross-device `EXDEV`. Runs **lock-free with no time-based grace window**: `put` writes `repo/cas/` first (`rename(tmp, repo)` then `link(repo, global)`, so global entries are born with `nlink == 2`), `promote` calls `link(global, repo)` directly (treating `ENOENT` as a cache miss, avoiding `exists()` → `unlink()` → `link()`), and `weld clean --global` unlinks entries with `nlink == 1` (a concurrent `stat(nlink == 1)` → `link` → `unlink` cannot corrupt the repo copy since `repo`'s `nlink` stays `1`; it only drops one dedup entry until the next `put`).

## What Buck2 / Bazel does

Buck2 and Bazel retain transitive intermediate outputs in their caches without built-in frontier purity pruning or `VACUUM`-gated SQLite compaction. On `50 identical 1 MiB outputs`, Buck2 hardlinks alias names (`100 → 50` inodes) yet still allocates `50` separate inodes (`53.54 MiB` vs Weld's `1.42 MiB`). Cargo overwrites outputs in place for a single profile (staying tiny), but accumulates separate directories across `RUSTFLAGS` with no built-in garbage collector.

## Tradeoffs and limitations

- **Read-only materialized files:** Tools cannot mutate a file under `weld-out/gen/` in place without unlinking it first.
- **Mode-changing copies:** Copying a non-exec (`0o444`) input to an exec (`0o555`) output keeps two separate inodes (`cas/sha256` and `cas/exec`).
- **Upgrading pinned deps:** Changing a pinned external toolchain or dependency rebuilds dropped upstream intermediates once.
- **Unstripped CLI binaries:** External Rust CLI tools compiled without `-C strip=symbols` inflate the frontier (adding `flags: ["-C", "strip=symbols"]` to `rust.binary` cut the 3 Rolldown CLIs by `47.8%` below without stripping tests or recompiling `.rlib`s).

## Benchmark

Full fixtures live in [benchmarks.md](benchmarks.md).

- **`50 identical 1 MiB outputs`:** `1.42 MiB` (`1` shared inode) vs Buck2 `53.54 MiB` (**`37.66×` smaller**).
- **`rust_100x_rebuilds` vs Cargo (`v0.5.0`, pre-auto-sweep):** Cargo `11.11 → 11.14 MiB` (single profile), `29.04 MiB` (4 `RUSTFLAGS`, no GC); Weld `6.28 → 583.73 MiB` unpruned → **`7.49 MiB`** after `clean --stale 0` (**`-32.7%`** vs 1-flag Cargo, **`-74.2%`** vs 4-flag Cargo).
- **`rules-rolldown`:** `19.68 GiB` (pre-`v0.5.0`) → `8.87 GiB` (`v0.5.0`) → **`5.60 GiB`** (`v0.5.1`, **`-71.5%`** total; `dup_both = 0.0 MiB`, `graph.db` `335.7 → 63.5 → 50 MiB`).
- **`kids-learning`:** `6.88 GiB` → **`3.01 GiB`** (`-56.2%`, `dup_both = 0.0 MiB`, `graph.db` `262 → 77 MiB`). Exact single-config frontier (pre-strip baseline): **`525.5 MiB`** (`8,062` blobs, `1,301 / 3,070` nodes — **`13.4×` smaller** than `6.88 GiB`; the extra `~2.4 GiB` stayed locally only due to an older unvisited `v0.4.0` config). Zero `.rlib`s, zero `libLLVM.so`, zero `librustc_driver.so`; **`79.4%` (`417.3 MiB`)** is 4 single binaries:

| Size | Blobs | What it is |
| ---: | ---: | --- |
| `138.5 MiB` | `2,338` | `@third_party//node` (`bin/node` alone is `121.1 MiB`) |
| `111.0 MiB` | `1` | `toolchain_runner` (`@rolldown_plugin_solid`, unstripped Rust binary) |
| `110.6 MiB` | `1` | `rolldown-runner` (`@rules_rolldown`, unstripped Rust binary) |
| `62.2 MiB` | `1,142` | App TS/TSX/CSS + built bundles + `.mjs.map` sourcemaps |
| `57.2 MiB` | `1` | `rolldown-typecheck` (`@rules_rolldown`, unstripped Rust binary) |
| `21.0 MiB` | `1,101` | All npm packages (`solid-js`, `happy-dom`, Solid WASI compiler `5.9 MiB`) |
| `12.9 MiB` | `3,311` | `@rules_rolldown` helper files |
| `10.0 MiB` | `143` | App `.mp3` / `.webp` media |
| `1.9 MiB` | `22` | App WASM TTS assets |
| `0.3 MiB` | `1` | `@rolldown_plugin_solid` JS/other |

**Post-strip update (`rules-rolldown` #20, `-C strip=symbols` on the 3 `rust.binary` CLI targets only, keeping `rust.test` symbols and reusing `.rlib`s):**

| Binary | Before | After | Reduction |
| --- | ---: | ---: | ---: |
| `toolchain_runner` | `110.95 MiB` | **`57.58 MiB`** | `-48.1%` (`-53.37 MiB`) |
| `rolldown-runner` | `110.62 MiB` | **`57.42 MiB`** | `-48.1%` (`-53.20 MiB`) |
| `rolldown-typecheck` | `57.18 MiB` | **`30.45 MiB`** | `-46.7%` (`-26.73 MiB`) |
| **Total (3 CLIs)** | `278.76 MiB` | **`145.46 MiB`** | **`-47.8%` (`-133.30 MiB`)** |

After rolling the stripped CLIs into `kids-learning`, local `weld-out/` dropped to **`2.74 GiB`** (`2,803.90 MiB`, `-60.2%` vs `6.88 GiB`) after auto-prune, and the single-config `build //...` frontier (`41` published targets; `rolldown-runner` is pruned because `happy_dom` is immutable) is **`322.93 MiB`** (`4,760` unique blobs — top blobs: `node` `121.07 MiB`, `toolchain_runner` `57.58 MiB`, `rolldown-typecheck` `30.45 MiB`). CI stored just **2** new compressed blobs (`22.40 MiB` pack, `+27.04 MiB` total GHA cache delta including graph and index).
