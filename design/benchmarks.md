# Benchmarks and scale framing

All sizes use binary units (`KiB`, `MiB`, `GiB`). Every fixture is defined up front, and **measured**, **analytical**, and **estimated** numbers are labeled explicitly.

## Design

### Host, binaries, and fixtures

- **Host:** Linux x86_64, `64` CPUs. Timing runs execute under `/tmp/` (`ext4`) or `/dev/shm` (`tmpfs`) to avoid IDE file-watcher `inotify` noise. Watchman was not installed, so Buck2 used `file_watcher = notify`.
- **Binaries:** Buck2 `2026-12-25-4feec865` (`142.95 MiB` / `149,896,448 B`); official Weld `v0.6.0` Linux x86_64 release (`11.26 MiB` / `11,804,280 B`, **`12.70×` smaller**); `v0.5.1` release (`10.96 MiB` / `11,496,120 B`, **`13.04×` smaller**). `v0.5.0` CI release was `10.93 MiB`; rotated `v0.5.0` timing used pre-tag `b94230e` (`11.61 MiB`); `v0.5.1` timing used local `11.65 MiB` (and official `10.96 MiB` for the Vite comparison); async-trash runs used `5484f5b`/`b882656`.
- **Sandbox asymmetry:** Buck2 runs local actions **unsandboxed** in place. Weld runs with its native strict sandbox enabled by default (except `rustc_mixed`, where both ran unsandboxed).
- **Post-restart semantics:** Without remote execution, Buck2 re-runs **all** actions after `buck2 kill`. Weld reloads `graph.db` and executes `0` actions on warm restart.

| Fixture | Targets / Pkgs | Topology & workload | Mode & sandbox | RSS capture |
| --- | --- | --- | --- | --- |
| `N=10` / `N=100` | `10` or `100` / `1` | Shell actions (`sh` + `cat`); 1-file edit hits `2` or `5` tgts. | `nd` & daemon; Buck2 `off`, Weld def/`off`. | Post-warm (+ `forkserver`). |
| `50 identical 1 MiB outputs` | `50` / `1` | 50 targets emitting identical `1 MiB` file. | Disk (`du` allocated bytes). | — |
| `mixed_1500_unique` | `1,500` / `77` | `500`-deep chain, `500`-dep hub, `498` wide, `1` top aggregator staging `998` unique inputs. | Daemon (`nd` post-restart); Weld `auto` (Linux sandbox active), Buck2 `off`. | Post-cold/warm (+ `forkserver`). |
| `mixed_1500_shared` | `1,500` / `77` | Same topology; `997` inputs are hardlinks to `2` CAS inodes. | Daemon; Weld def/`off`, Buck2 `off`. | Post-warm. |
| `rustc_mixed` | `201` / multi | Real `rustc 1.101.0` crates: `100`-deep, hub, `20` mid, `79` wide, `1` bin. | Daemon; **both `off`**. | Weld post-cold; Buck2 post-edits. |
| `rust_100x_rebuilds` | `10` crates | `80` fns/lib, `debuginfo=2`; `100` rotating edits `lib0..lib2`. | `cargo 1.101.0` vs Weld `v0.5.0`. | — |
| `scale_10k` / `scale_25k` | `10k` / `100`, `25k` / `250` | `100` tgts/pkg; full `//...`, `uquery`, and 1-pkg subset. | Weld `v0.5.1` daemon & `nd`. | Post-cold & post-inc (`VmHWM`). |
| `kids-learning` (vs Vite) | `~523` (`11` libs) | SolidJS v2 + TS app (`54` `.ts`, `49` `.tsx`, `37` `.css`, `851` static/asset files; `15` tests excluded). | Vite `8.4.6` vs Weld `v0.5.1` daemon & `nd` (default sandbox). | — |

## What Buck2 / Bazel does

Buck2 keeps its DICE graph in RAM and pre-forks a separate `forkserver` helper process (`49–150 MiB` RSS) to launch commands without cloning the daemon's page tables. Weld skips a separate `forkserver` helper process and spawns actions directly via `vfork`/`fork` + `execve` (because Linux/POSIX has no single `CreateProcess` syscall). On hot-daemon large graphs, Buck2 wins warm no-op and large-fan-in in-place leaf edits; Weld wins cold `mixed_1500_unique` (while strictly sandboxed), `N=100` across the board, post-restart rebuilds, RAM, and disk.

## Tradeoffs and limitations

- **Load windows:** `v0.5.0` vs Buck2 `N=10`/`N=100` rotated together; `v0.5.1`, `tmpfs`, and `5484f5b` runs executed in subsequent sessions on the same host.
- **When `100 ms` is noise:** On a `100 s` cold build, `100 ms` is `0.1%`. Real developer/CI gains come from post-restart warm (`31×`), CI cold-runner BwtB (`693×` less download), `ctx.actions.map` batching, sub-second `uquery`, RAM (`4.85×–8.98×`), and disk (`2.47×–37.66×`).

## Benchmark

### 1. Synthetic `N=100` (measured, ms)

| Metric | Buck2 | Weld `v0.5.0` | Weld `v0.5.1` | Latest vs Buck2 |
| --- | ---: | ---: | ---: | --- |
| Cold (`--no-daemon`) | `278.39` | **`145.76`** | — | `1.91×` faster |
| Cold (daemon + build) | `278.39` | `189.90` | **`159.83`** | `1.74×` faster |
| Daemon warm no-op | `29.32` | **`9.95`** | `11.12` | `2.64×` faster |
| Daemon 1-file inc (`5` tgts) | `71.43` | `81.00` | **`62.62`** | `1.14×` faster |
| Post-restart warm (`nd`) | `282.85` | **`32.97`** | `47.80` | `5.92×` faster |
| Cold `uquery` | `157.02` | **`6.55`** | — | `23.97×` faster |

### 2. `mixed_1500_unique` (`ext4` & `tmpfs`, measured, ms)

| Metric | Buck2 (`ext4`) | Weld `5484f5b` (`ext4`) | Buck2 (`tmpfs`) | Weld `5484f5b` (`tmpfs`) |
| --- | ---: | ---: | ---: | ---: |
| Cold (daemon) | `7,788.61` | **`5,904.82`** (`1.32×`) | `6,999.60` | **`5,181.83`** (`1.35×`) |
| Warm no-op (daemon) | **`25.55`** | `62.15` | **`25.20`** | `58.13` |
| Leaf edit (`998` inputs) | **`201.24`** | `280.07` | **`159.59`** | `243.65` |
| Mid-chain (`749` tgts) | `3,794.68` | **`2,878.52`** (`1.32×`) | `3,593.15` | **`2,746.50`** (`1.31×`) |
| Hub (`999` tgts, parallel) | `1,505.62` | **`1,422.56`** (`1.06×`) | `1,408.97` | **`1,181.91`** (`1.19×`) |
| Deep root (`999` tgts) | `6,659.11` | **`5,588.18`** (`1.19×`) | `6,373.06` | **`5,330.04`** (`1.20×`) |
| Post-restart warm (`v0.5.1`) | `7,614.71` | **`245.04`** (`31.08×`) | — | — |
| Post-restart leaf (`v0.5.1`) | `7,521.11` | **`890.59`** (`8.45×`) | — | — |

RAM (`v0.5.1`, `ext4`): **`65.47 MiB`** vs Buck2 `317.22 MiB` (**`4.85×` smaller**). Cold allocated disk: **`13.67 MiB`** vs `60.24 MiB` (**`4.41×` smaller**).

### 3. `mixed_1500_shared` and same-inode `unlink()` (measured)

On `mixed_1500_shared` (`997` hardlinks to `2` CAS inodes), micro-benchmarking `500` `unlink()` calls showed repeated `i_nlink` updates on the **same** inode took **`1,287.0 ms`** (RO `ext4`) / **`1,622.6 ms`** (RW `tmpfs`), vs `76.7 ms` for distinct inodes and `63.2 ms` for symlinks. Deferring trash removal post-reply dropped `inc_leaf` from **`1,786.5 → 265.56 ms`** (**`6.73×` faster**).

### 4. `rustc_mixed` (201 real crates, both `off`, measured, ms)

| Metric | Buck2 | Weld `v0.5.1` (sync trash) | Weld `5484f5b` (`0`-sleep async) |
| --- | ---: | ---: | ---: |
| Cold (daemon) | **`7,039.19`** | `8,172.81` | `8,253.72` |
| Leaf edit (`wide0`) | **`336.53`** | `397.63` (settled) | `1,411.73`* |
| Hub (`101` tgts) | **`731.53`** | `880.61` | `1,069.15` |
| Deep tip (`101` tgts) | **`786.16`** | `17,016.30` | `1,901.92` |
| Deep mid (`150` tgts) | **`4,009.67`** | `18,339.99` | `6,304.43` |
| Deep root (`200` tgts) | **`6,571.83`** | `30,386.09` | `8,635.50` |
| Post-restart warm (`nd`) | `6,798.62` | **`272.96`** (`24.91×`) | — |
| Disk after edits (alloc) | `150.34 MiB` | **`60.94 MiB`** (`2.47×`) | — |
| Daemon total `VmRSS` | `569.41 MiB` (post-edits) | **`88.47 MiB`** (post-cold) | — |

*\*`inc_leaf_0sleep` ran `0 ms` after cold while `finish_post` committed `graph.db` under `state.lock`.*

### 5. `rust_100x_rebuilds` vs Cargo (measured, `v0.5.0`)

- Cargo `1.101.0`: `11.11 → 11.14 MiB` (single profile, `40.92 s`), `29.04 MiB` after 4 `RUSTFLAGS` (no built-in GC).
- Weld `v0.5.0`: `6.28 → 583.73 MiB` unpruned (`65.30 s`) → **`7.49 MiB`** after `clean --stale 0` (`-32.7%` vs 1-flag Cargo, `-74.2%` vs 4-flag Cargo).

### 6. Large-graph scale (measured, Weld `v0.5.1`)

| Targets (`pkgs`) | `uquery` (`nd`) | Cold (`d`) | Steady warm (`d`) | 1-pkg warm (`nd`/`d`) | `VmRSS` (cold/inc) | `VmHWM` | `graph.db` |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `10,000` (`100`) | `78.68 ms` | `2.45 s` | `505.5 ms` | `37.7` / `39.7 ms` | `171.1` / `180.5 MiB` | `171.1 MiB` | `45.0 MiB` |
| `25,000` (`250`) | `192.69 ms` | `6.15 s` | `1.36 s` | `65.8` / `82.5 ms` | `399.5` / `439.9 MiB` | `457.7 MiB` | `112.5 MiB` |

### 7. `ctx.actions.map` analytical model (not measured)

For `N = 100` tests, `S = 15 s` shared startup, `T = 5 s`/test (see [batched-actions.md](batched-actions.md) for 8-worker split notes): `K = 10` dirty takes `65 s` batched vs `200 s` unbatched vs `515 s` monolithic; unbatched crosses monolithic at **`K = 26`** (`520` vs `515` CPU-s).

### 8. Public scale tiers (measured vs estimated)

| Tier | Targets | Status | Profile |
| --- | --- | --- | --- |
| Small CLI / lib | `10–200` | Measured | `24–88 MiB` RSS; `1–61 MiB` disk; `11–68 ms` warm. |
| Webapp (`kids-learning`) | `~523` | Measured | `322.93 MiB` `build //...` frontier (`525.5 MiB` pre-strip); `8.8 s` warm CI build. |
| Medium OSS | `1,500` | Measured | `65.5 MiB` RSS; `13.7 MiB` cold disk; `245 ms` post-restart. |
| Large OSS | `10,000–25,000` | Measured | `180–440 MiB` RSS; `45–112.5 MiB` `graph.db`. |
| Hyperscale public monorepo (millions of files) | `100k–1M+` | Estimated | Full `//...` would need `~1.8–18 GiB+` RAM plus virtual FS (e.g. EdenFS) and RBE; Weld targets `<= 50k` targets first. |

### 9. `rules-rolldown` vs Vite `8.4.6` (`kids-learning`, measured)

Isolated `/tmp/` comparison on the `kids-learning` SolidJS v2 + TypeScript app (`54` `.ts`, `49` `.tsx`, `37` `.css`, `617` `.mp3`, `219` `.webp`, `9` `.json`, `3` `.wasm`, `1` `.woff2`, `1` `.png`, `1` `.html`; `15` test files excluded; `11` `rolldown_lib` targets with `4` using `prebundle: true`, `3` `asset_dir` targets, and `//:site`). Both used matching flags (`base: "./"`, `target: "safari15.6"`, `minify: true`, `sourcemap: false`, DOM mode) and `solid-js 2.0.6` / `@solidjs/web 2.0.6`. Host load average was `6.23 → 3.02`.

- **Toolchains:** Vite `8.4.6` (using Rolldown `1.6.0` natively) + `@solidjs/vite-plugin 3.0.1` (default native `@solidjs/compiler 2.0.5`, Babel-free) + `typescript 5.9.3` (with `allowImportingTsExtensions: true`) vs official Weld `v0.5.1` (`10.96 MiB`, default Linux Landlock sandbox) + `rules-rolldown` + `@rolldown_plugin_solid` (`@solidjs/compiler-wasm32-wasi 2.0.5` inside Node).
- **Output parity:** Identical **`866` files** (`38.62 MiB` apparent: `40,500,173 B` Vite vs `40,500,980 B` Weld; `40.50 MiB` / `42,463,232 B` allocated for both). JS: `275.70 KiB` (`87.53 KiB` gzip) Vite vs `279.79 KiB` (`88.77 KiB` gzip) Weld. CSS: `103.57 KiB` (`21.55 KiB` gzip) Vite vs `100.33 KiB` (`20.30 KiB` gzip) Weld.
- **Type-check scope (`ValidationInfo`):** Verified empirically by injecting a `TS2322` error in `app/main.tsx`: `weld build //:site` exited `0` (Weld executes `ValidationInfo` only on requested targets, not transitive dependencies), whereas `weld build //app:web` exited `1`. Rows marked **+ TC** therefore compare `tsc --noEmit && vite build` (non-incremental `tsc`) against `weld build //:site <all 11 rolldown_lib targets>` (or `//:site //app:web` for entry edits).
- **Clean-build definition:** Rust toolchains stayed warm; one source file in each of the `11` `rolldown_lib` targets plus the asset-copy script in `site.weld` were invalidated (`16` actions for `//:site`, `64` with TC). Medians of `n = 5` runs (`n = 3` for Weld clean daemon, clean code-only, and clean + TC).

| Workload | Vite `8.4.6` (ms) | Weld `v0.5.1` daemon (ms) | Weld `nd` (ms) | Actions (daemon) | Ratio (daemon) |
| --- | ---: | ---: | ---: | ---: | --- |
| Clean app build (no TC, code + assets) | **`1,223.90`** | `7,103.42` | `7,148.91`\* | `16` | **Vite `5.80×`** |
| Clean app build + TC | **`3,622.88`** | `9,154.38` | `9,304.21` | `64` | **Vite `2.53×`** |
| Warm no-op (no TC) | **`1,305.40`** | `1,847.19` | `2,355.89` | `0` (`1,647` hits) | **Vite `1.42×`** |
| Warm no-op + TC | `3,622.88`† | **`1,938.14`** | `2,192.01` | `0` (`1,791` hits) | **Weld `1.87×`** |
| 1-file edit — entry (`app/main.tsx`, no TC) | **`1,341.23`** | `4,440.53`‡ | `4,517.92`‡ | `2` | **Vite `3.31×`** |
| 1-file edit — entry + TC | **`3,622.88`**† | `4,550.97` | — | `6` | **Vite `1.26×`** |
| 1-file edit — leaf (`BoardRouter.tsx`, no TC) | **`1,283.22`** | `4,932.58`‡ | `4,810.97`‡ | `4` | **Vite `3.84×`** |
| 1-file edit — leaf + TC | **`3,622.88`**† | `7,061.63` | — | `12` | **Vite `1.95×`** |

*\*Code-only `nd` (excluding the `6` asset-copy actions): `6,267.35 ms` (`10` actions), or `7,263.53 ms` with TC (`58` actions). Standalone `tsc --noEmit` median was `2,398.66 ms`; `rolldown-typecheck` added `+2,050.96 ms` on clean builds, `+110.44 ms` on entry edits, and `+2,129.05 ms` on leaf edits.*
*†Measured `tsc --noEmit && vite build` baseline (`tsc` ran non-incrementally without `--incremental`; Vite rebuilds the full bundle on no-op).*
*‡Bimodal across the 5 samples under host load (e.g., entry edit `4.38–5.83 s` daemon, `4.46–5.90 s` `nd`).*

**Disk:** Vite `node_modules` is **`114.50 MiB`** allocated (`3,080` files, including `11.27 MiB` of unused `@babel` + `@solidjs/babel-plugin` peer deps; excludes system Node/`npm` and holds no cross-restart build cache). The copied Weld `weld-out/` held **`3.88 GiB`** (`3.59 GiB` CAS, `408.72 MiB` `gen/`, `92.39 MiB` `graph.db`, `11.43 MiB` `repos/`) after `clean --stale 0` because it retained two historical config prefixes; as detailed in [storage-and-frontier.md](storage-and-frontier.md), the pruned single-config `build //...` frontier (with stripped Rust CLIs) is **`322.93 MiB`** (`4,760` blobs, dominated by hermetic `node` `121.07 MiB`, `toolchain_runner` `57.58 MiB`, and `rolldown-typecheck` `30.45 MiB`).

**Where the extra time goes (not the sandbox):**
1. **Sandbox overhead is ~2% (`~96 ms`):** A single `--no-daemon --sandbox off` entry-edit diagnostic (`n = 1`) ran in `4,421.57 ms` (`3,665 ms` internal) vs the `4,517.92 ms` (`3,733 ms` internal) Landlock median.
2. **`1,847 ms` daemon warm no-op on `0` actions:** `1,406 ms` median inside the daemon plus `~441 ms` client/IPC overhead across `1,647` cached actions (vs `62.15 ms` on `mixed_1500_unique`) — the largest remaining engine-side bottleneck to profile.
3. **`~2.6 s` for 2 actions on an entry edit:** `@rolldown_plugin_solid` spawns Node + `@solidjs/compiler-wasm32-wasi` out-of-process per action (whereas Vite 8 runs native `@solidjs/compiler 2.0.5` in-process inside Rolldown `1.6.0`), plus `site` merges `866` static asset files (`40.50 MiB` allocated).
