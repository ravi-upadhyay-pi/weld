# Benchmarks and scale framing

All sizes use binary units (`KiB`, `MiB`, `GiB`). Every fixture is defined up front, and **measured**, **analytical**, and **estimated** numbers are labeled explicitly.

## Design

### Host, binaries, and fixtures

- **Host:** Linux x86_64, `64` CPUs. Timing runs execute under `/tmp/` (`ext4`) or `/dev/shm` (`tmpfs`) to avoid IDE file-watcher `inotify` noise. Watchman was not installed, so Buck2 used `file_watcher = notify`.
- **Binaries:** Buck2 `2026-12-25-4feec865` (`142.95 MiB` / `149,896,448 B`); official Weld `v0.5.1` Linux x86_64 release (`10.96 MiB` / `11,496,120 B`, **`13.04×` smaller**). `v0.5.0` CI release was `10.93 MiB`; rotated `v0.5.0` timing used pre-tag `b94230e` (`11.61 MiB`); `v0.5.1` timing used local `11.65 MiB`; async-trash runs used `5484f5b`/`b882656`.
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
| Webapp (`kids-learning`) | `~523` | Measured | `525.5 MiB` single-config frontier; `8.8 s` warm CI build. |
| Medium OSS | `1,500` | Measured | `65.5 MiB` RSS; `13.7 MiB` cold disk; `245 ms` post-restart. |
| Large OSS | `10,000–25,000` | Measured | `180–440 MiB` RSS; `45–112.5 MiB` `graph.db`. |
| Hyperscale public monorepo (millions of files) | `100k–1M+` | Estimated | Full `//...` would need `~1.8–18 GiB+` RAM plus virtual FS (e.g. EdenFS) and RBE; Weld targets `<= 50k` targets first. |
