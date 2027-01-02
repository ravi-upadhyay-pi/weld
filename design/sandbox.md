# Native Linux sandbox

Weld runs actions inside an in-process Linux sandbox implemented in [sandbox.blood](../exec/sandbox.blood) and [sandbox_linux.c](../exec/sandbox_linux.c). There is no external `bwrap` binary or wrapper process to install or spawn.

## Design

### Three kernel-enforced building blocks

Before a sandboxed process executes its first instruction, the Linux kernel locks in one or more of the following behaviors. The child cannot opt out or widen its own rules, regardless of language or runtime, and `PR_SET_NO_NEW_PRIVS` blocks privilege gain through setuid binaries.

1. **Path-based file gate** (`Landlock`): locks an allowlist of directories and files onto the process. Opening, reading, writing, creating, removing, renaming, or executing outside those paths fails with `EACCES`. On Linux 6.12 and newer (ABI v6), it also blocks sending signals to processes outside the sandbox and connecting to outside abstract local sockets.
2. **Network off-switch** (`seccomp-bpf`): inspects integer arguments to `socket()` at the kernel boundary. Local same-machine sockets (`AF_UNIX` and `AF_NETLINK`) remain allowed; every other family (IPv4, IPv6, raw, etc.) fails immediately with `EACCES`. Because it needs no namespace setup, it works even inside Docker and under restricted user-namespace defaults (such as Ubuntu 24.04/26.04 with `kernel.apparmor_restrict_unprivileged_userns=1`).
3. **Private mini-network** (`CLONE_NEWUSER` + `CLONE_NEWNET`, alongside `CLONE_NEWIPC` and `CLONE_NEWUTS`): gives the process its own network stack containing only an enabled loopback interface (`127.0.0.1` and `::1`) with no route outside. External traffic and services listening on the host's own loopback are unreachable (`ENETUNREACH`).

To keep child creation fast and thread-safe across parallel workers, the parent prepares the file-gate ruleset, caches opened host path descriptors, splits `argv`/`envp` buffers, and creates `O_CLOEXEC` pipes before spawning. The child executes only async-signal-safe syscalls. Build actions spawn with a memory-sharing child creation (`vfork`) so the kernel does not duplicate the parent's page tables.

### Two modes: build vs test/map

| Mode | Applies to | Filesystem | Networking | Spawn |
| --- | --- | --- | --- | --- |
| **Build** (`loopback = false`) | Non-test, non-map `run` actions | Path allowlist (file gate) | Network off-switch (`AF_UNIX` / `AF_NETLINK` only) | `vfork` |
| **Test / map** (`loopback = true`) | Test `run` actions and `map` runners | Path allowlist (file gate) | Private mini-network (own `127.0.0.1` / `::1`, no external route) | `fork` |

The `loopback` flag is set in [session.blood](../engine/session.blood) before computing the action fingerprint, so build and test cache keys stay distinct.

### Parallel tests as a feature

Because every test and map runner receives its own private loopback interface, 20 concurrent tests can all bind `127.0.0.1:18080` at the same time with zero port collisions and zero port-picker boilerplate. Each test sees only its own listeners and cannot accidentally talk to a developer's local database on host `127.0.0.1`.

### Policies and probing

`sandbox(mode: "strict")` (or `"auto"`, the default) in root `BUILD` sets the repository minimum; when the repo uses `"auto"`, disabling the sandbox is only allowed per invocation via CLI `--sandbox off` (for local debugging or benchmarking). Setting `sandbox(mode: "strict")` refuses `--sandbox off` as well. (`local_only` skips remote execution, remote cache upload, and local caching — it does **not** disable the local sandbox.)

- `strict`: requires Linux isolation for the requested mode. If the kernel blocks the required primitive (for example, unprivileged user namespaces for a test), Weld fails with the exact stage and `errno` and never retries unsandboxed.
- `auto` (default): lazily probes build mode and test-loopback mode separately on the first cache miss that needs each mode, caching the results across a daemon session. A host that permits the file gate and network off-switch but blocks user namespaces still sandboxes every build action.
- `off`: uses staging directories only, unless the repository sets `sandbox(mode: "strict")`.

Weld never retries a failed action without isolation.

### Filesystem allowlist and runtime profiles

`allowed_paths` in [sandbox.blood](../exec/sandbox.blood) builds four distinct path lists:

- **Writable + executable (`rw_exec`)**: the staged action work directory and scratch directory (plus `/dev/shm` when `runtime` includes `"chrome"`).
- **Read-only + executable (`ro_exec`)**: `/lib`, `/lib64`, `/usr/lib`, `/usr/lib64`, plus executable rules:
  - A staged executable receives **no** host command directory.
  - A host binary under `/bin` or `/usr/bin` receives only that single executable.
  - A shell command (`/bin/sh`, `/bin/bash`, or `runtime: ["shell"]`) receives `/bin` and `/usr/bin` so standard helpers resolve.
  - Fixed `runtime: [...]` profiles declared in [runtime.blood](../model/runtime.blood) (`clang`, `gcc`, `go`, `zig`, `jvm`, `ghc`, `node`, `chrome`, `shell`). Arbitrary host paths are rejected.
- **Read-only (`ro`)**: `/proc`, `/sys/devices/system/cpu`, `/sys/devices/system/node`, `/etc/ld.so.cache`, `/etc/ld.so.conf`, `/etc/ld.so.conf.d`, `/etc/localtime`, `/usr/share/zoneinfo`, `/etc/ssl/openssl.cnf`, `/etc/ssl/openssl.cnf.d`, plus the process's own leaf cgroup v2 directory (read once per session, omitting `/sys/fs/cgroup` and sibling cgroups).
- **Device read/write (`dev_rw`)**: `/dev/null`, `/dev/zero`, `/dev/full`, `/dev/urandom`, `/dev/random`, `/dev/stdin`, `/dev/stdout`, `/dev/stderr`, `/dev/fd` (non-file/dir/char/block descriptors such as redirected pipes are skipped cleanly).

Passing hermetic toolchains as declared `File` inputs and invoking staged binaries directly removes `/bin`, `/usr/bin`, and host compiler profiles from the allowlist altogether.

### Staging location and short scratch paths

In [local.blood](../exec/local.blood), `action_tmp_root` keeps staging directories on the same filesystem as `weld-out/cas` so inputs are hardlinked instead of copied. When the system temp root already lives on that same device, Weld uses it directly to avoid `inotify` churn inside the repository; otherwise it falls back to `weld-out/tmp`. When `work_root` is longer than the system temp root on Unix, Weld allocates a separate short scratch directory under the system temp root (and uses single-character prefixes `w`, `r`, `t`) so Unix domain sockets inside scratch stay under Linux's 108-byte `sun_path` limit (for example, Chromium's `SingletonSocket`).

### Output capture and timeouts

Each run passes two 4 KiB inline buffers for `stdout` and `stderr`, avoiding heap allocation for small output. Larger streams spill to a heap buffer capped at 128 MiB per stream (still drained to EOF to prevent pipe deadlocks). When `timeout_ms` is set, the parent polls against a monotonic deadline and sends `SIGKILL` to the child's process group (`-pid`).

## What Buck2 / Bazel does

Bazel ships a mature Linux sandbox (`linux-sandbox`, a standalone C++ helper binary) using mount, PID, UTS, and network namespaces plus optional `tmpfs` and symlink/hardlink trees. Bazel hides outside paths completely by constructing a new mount namespace and supports macOS Seatbelt profiles natively. Buck2 relies primarily on symlink/hardlink materialization and optional external/remote execution (REAPI) for isolation rather than an always-on local Linux sandbox wrapper.

Compared to Bazel's `linux-sandbox`, Weld avoids spawning a separate helper executable, skips mount and user namespaces on build actions, and achieves much lower per-action overhead while still enforcing path allowlists and blocking all IP networking. Unlike Bazel, Weld keeps a shared root mount view rather than hiding the existence of outside paths.

## Tradeoffs and limitations

- **Hermeticity, not hostile code**: the sandbox catches undeclared inputs and accidental network calls. It does not defend against a malicious compiler or script exploiting kernel bugs, and it does not sandbox Weld itself, download actions, or `weld run`.
- **Existence checks (`stat` / `access`)**: the path-based file gate blocks opening, reading, writing, and executing outside files, but does not hide that a known path exists (`stat` or `test -e` can still succeed).
- **WASI preopens and hardcoded `/tmp`**: tools that preopen `/` at startup fail with `EACCES` unless restricted to declared directories (for example, passing `preopens: {}` when running a Wasm/WASI module). Tools that call `tempdir_in("/tmp")` instead of honoring `TMPDIR` fail because `/tmp` is not in `rw_exec`; fix the tool or set `TMPDIR`.
- **Non-Linux platforms**: `auto` falls back to staging directories without OS sandboxing on macOS and Windows. `strict` fails with an explicit error on non-Linux hosts.
- **No per-IP or per-domain filtering**: build mode blocks all non-`AF_UNIX`/`AF_NETLINK` sockets; test mode blocks all external IPs. Fine-grained egress allowlists are not implemented.
- **Restricted user namespaces on Linux**: if `kernel.apparmor_restrict_unprivileged_userns=1` is active, build mode still works, but test-loopback mode cannot create a private mini-network (`auto` falls back to unsandboxed tests; `strict` fails loudly).

## Benchmark

Measured on Linux (64 CPU, workspace under `/tmp/`):

| Scenario | Weld `v0.4.0` (`bwrap`) | Weld native default | Weld `--sandbox off` | Buck2 (unsandboxed) |
| --- | ---: | ---: | ---: | ---: |
| `N=100` cold build | `701.46 ms` | `145.76 ms` (`4.81×` faster) | `141.00 ms` (`+4.76 ms` total) | `278.39 ms` |
| `mixed_1500_unique` cold (`ext4`) | — | `5,904.82 ms` (`5484f5b`) | — | `7,788.61 ms` |
| `N=20` test suite (`/bin/true`) | `147.48 ms` | `64.34 ms` | `44.65 ms` | — |
| `N=20` parallel tests binding `127.0.0.1:18080` | `330.01 ms` | `245.24 ms` (`20/20` pass) | n/a (port collision) | n/a (port collision) |
| `N=20` parallel tests binding port `0` | `179.05 ms` | `93.91 ms` | `75.50 ms` | — |

On an `N=100` daemon 1-file incremental build, observed sandbox syscalls totaled `8` `landlock_create_ruleset` (`0.263 ms`), `125` `landlock_add_rule` (`3.101 ms`), `6` `landlock_restrict_self` (`0.312 ms`), and `0` `unshare` calls for build actions.
