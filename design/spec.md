# Weld Specification

Normative reference for Weld (`BUILD`, `BUILD.lock`, `.weld.local`, Weldlang, CLI, and runtime contracts).

---

## 1. Repository & Workspace Files

### 1.1 Discovery

1. Normalize `cwd` and walk upward.
2. The first `BUILD` containing `repo()` sets `repo_root`; the relative path from `repo_root` is `current_pkg`.
3. Continue upward until a `BUILD` containing `workspace()` sets `workspace_root`, then stop.
4. Scan immediate child directories of `workspace_root` for `BUILD` files declaring `repo(name: ...)`.
5. Duplicate `repo` names across a workspace are an error.

### 1.2 Manifest Directives (`BUILD` & `.weld.local`)

Duplicate `workspace()` or `repo()` calls in the same file fail. `cache(...)` is an alias for `storage(...)`. Phase-1 manifest splitting also recognizes `toolchain(...)`.

| Directive | Fields & defaults | Notes |
| --- | --- | --- |
| `workspace(...)` | `vcs = "git"`, `main_branch = "main"`, `ws_branch = ""`, `parent = ""`, `worktree = ""`, `members = []`, `gh = Gh { ... }` | `Gh`: `owner`, `license`, `template` (`""`), `host` (`"github.com"`), `protocol` (`"ssh"`), `visibility` (`"private"`). |
| `repo(...)` | `name` (or positional `0`), `toolchains = []`, `config = {}` | Declares repository boundary and registered toolchain targets. |
| `git_dep(...)` | `name`, `url`, and **exactly one** of `rev`, `branch`, or `branches` | `rev` is a full commit hash and is not written to `BUILD.lock`. |
| `local_repo(...)` | `name`, `path` (or positional `0`, `1`) | Normalized relative to the declaring file's directory. |
| `config(...)` | Single map `{ section: { key: str \| int \| bool } }` | `int` and `bool` values are converted to strings. |
| `storage(...)` / `cache(...)` | `stale_days = 14`, `remote_endpoint` (pos `0` / `address` / `endpoint`), `remote_instance` (`instance`), `upload = false`, `tls = false`, `ca_cert = ""` | Local frontier retention and frontier-only remote upload are always on. `stale_days` is a non-negative integer (`0` disables daily sweep). |
| `sandbox(...)` | `mode = "auto"` (or positional `0`) | Allowed values in `BUILD`: `"auto"` or `"strict"`. |

**`git_dep` `branches` resolution** (against active workspace branch `active`):

| Condition | Candidate branches tried via `git ls-remote` (in order) |
| --- | --- |
| `active != "default"` and exact key `active` exists | `[branches[active]]` only |
| `active` non-empty and `"*"` exists | `branches["*"].replace("*", active)`, then `branches["default"]` if present |
| Otherwise | `branches["default"]` if present |

- Resolves the first matching `refs/heads/<branch>` (an empty branch string resolves `HEAD`).
- **Existing-pin-wins:** `weld lock` keeps existing `BUILD.lock` pins matching `name` and normalized `origin(url)`; only `weld update [deps...]` refreshes them. Locking never consults local overlays.
- If `--locked` is set and a `git_dep` `rev` differs from `BUILD.lock`, resolution fails with locked revision drift; without `--locked`, `dep.rev` wins. Conflicting `origin(url)` revisions or `@name` paths fail.
- Inside transitive remote checkouts, `local_repo` targets must stay within that checkout's directory boundary.
- **Sparse blobless external checkouts:** External `git_dep` checkouts clone with `--filter=blob:none` and check out only `**/BUILD`, `**/*.weld`, and `/BUILD.lock` initially (recording tracked paths as NUL-separated bytes in `.git/weld-files`, keeping `glob()` and `...` free of subprocess calls). Individual external source files or directories are fetched lazily via `hydrate_file` only when required; under `--offline`, `git --no-lazy-fetch` (Git >= 2.40) prevents promisor fetches, restores `.git/info/sparse-checkout`, and fails with an explicit error.

### 1.3 `.weld.local` & Override Precedence

`.weld.local` may contain **only** manifest items (no package targets or `load`s). Allowed directives: `config`, `local_repo`, `cache`, `storage`.

Local-repository override precedence (lowest `1` to highest `6`):

1. Workspace `BUILD` `local_repo()` (only when `workspace_root != repo_root`).
2. Active repo `BUILD` `local_repo()`.
3. Auto-discovered immediate sibling directories under `workspace_root` (by `repo(name: ...)`).
4. Workspace `.weld.local` `local_repo()`.
5. Active repo `.weld.local` `local_repo()` (only when `repo_root != workspace_root`).
6. CLI `--override REPO=PATH`.

### 1.4 `weld-out/` Layout

| Path | Purpose |
| --- | --- |
| `graph.db` | Persisted SQLite build graph (`DELETE` journal mode). |
| `state.lock` | Exclusive file lock (`LOCK_EX`) serializing all commands on the repository. |
| `cas/sha256/<shard>/<hash>` | Read-only non-executable content-addressed blobs (`0o444` POSIX, `0o644` Windows). |
| `cas/exec/<shard>/<hash>` | Read-only executable content-addressed blobs (`0o555` POSIX). |
| `cas/tests/<scope>/` | Persistent scratch directories for batched test actions. |
| `gen/` | Published build outputs (hardlinked read-only to `cas/`). |
| `repos/` | Checked-out external `git_dep` repositories. |
| `.last_sweep` | Atomic wall-clock nanosecond timestamp marker for the daily `stale_days` auto-sweep. |

- **Action temp root:** Uses `/tmp` when it shares the same filesystem device (`stat.dev`) as `cas/`; otherwise falls back to `weld-out/tmp`. When a working directory path is longer than the temp root, per-action scratch stays in the shorter temp root (short `w` prefix with `r`/`t` subdirs) to respect Unix socket path limits.

---

## 2. Weldlang Syntax, Types & Builtins

### 2.1 Lexical & Module Basics (`.weld` and `BUILD`)

- **Comments:** `//` line comments only; `/* ... */` block comments are rejected.
- **Literals & interpolation:** Double-quoted strings support `${expr}` and `$ident` interpolation; integers, `true`, `false`, `None`.
- **Statements & expressions:** Newlines terminate statements. Keywords: `load`, `const`, `struct`, `enum`, `fn`, `rule`, `test_rule`, `let`, `for`, `in`, `if`, `else`, `match`, `return`, `true`, `false`, `None`. Supports list literals, map literals (bare identifier keys when unbound, or string expressions), and list comprehensions.
- **Top-level items:** `load`, `const`, `struct`, `enum`, `fn`, `rule`, `test_rule`, and bare statements (e.g. target calls in `BUILD`).
- **`load(...)`:**
  - `load(path, alias)` (one identifier) binds a module namespace alias (`alias.symbol`).
  - `load(path, a, b, ...)` (two or more identifiers) imports named symbols directly.
  - Wildcards (`*`), empty identifier lists, and duplicate identifiers are rejected.

### 2.2 Cone Separation & Per-Symbol Hashing

- Unified `BUILD` files are split into **Phase 1 (manifest header)** and **Phase 2 (package body)**.
- Phase 1 includes manifest calls (`workspace`, `repo`, `git_dep`, `local_repo`, `storage`, `sandbox`, `cache`, `config`, `toolchain`) plus only pure local `const`/`let` bindings they transitively reference. Editing Phase-2 targets does not change `manifest_hash`.
- Each top-level `.weld` definition gets a BLAKE3 `own_hash` (structural AST hash with comments, whitespace, and spans stripped) and a transitive `cone_hash` folding `own_hash` with all referenced local and resolved external definition `cone_hash`es.

### 2.3 Parameter Types & Toolchains

- **Types:** `any`, `bool`, `int`, `str`, `File`, `Dep`, `ExecDep`, `Artifact`, `Cmd`, `Providers`, `Vec<T>`, `Option<T>`, `Map<K, V>`, and named `struct` types.
- **Toolchain resolution:** `toolchain_dep(kind)` resolves against `repo(toolchains: [...])` in registration order, skipping targets incompatible with the host/target constraints.

### 2.4 Built-in Rules

| Rule | Key parameters | Purpose |
| --- | --- | --- |
| `alias` | `actual` | Forwards to another target label. |
| `export_file` | `src` (defaults to target name) | Exports a source file as a target. |
| `filegroup` | `srcs` | Groups multiple sources/targets. |
| `test_suite` | `tests` | Aggregates test targets. |
| `http_file` | `url`, `urls`, `sha256`, `size_bytes`, `out`, `executable` | Downloads a verified file. |
| `http_archive` | `url`, `urls`, `sha256`, `size_bytes`, `out`, `strip_prefix`, `sub_targets` | Downloads and extracts a verified archive. |
| `config_setting` | `values`, `constraint_values` | Named configuration matcher for `select()`. |
| `genrule` | Direct action rule | Runs a command producing declared output(s). |
| `test` | Direct action rule | Runs an executable/command as a test target. |

`constraint_setting`, `constraint_value`, and `platform` are **not** built-in rules; Weld provides built-in `@weld//*` constraint labels instead.

### 2.5 Configuration & Visibility

- **Built-in constraints:** `@weld//os:linux`, `@weld//os:macos`, `@weld//os:windows`; `@weld//cpu:x86_64`, `@weld//cpu:arm64` (`@weld//cpu:aarch64` aliases `arm64`); `@weld//platforms:<os>_<cpu>` (expands to both OS and CPU).
- **`select({...})`:** Keys are `config_setting` labels, `@weld//*` constraint labels, or `"DEFAULT"`. A matching candidate **refines** another iff it has strictly more total keys (`values` + `constraint_values`) and is a superset of all keys in the other. Multiple maximal matches fail as ambiguous; zero matches without `"DEFAULT"` fail.
- **Config & helpers:** `read_config(section, key, default)`, `read_root_config(section, key, default)`, `glob(...)`, `tset(...)` / `ctx.actions.tset(...)`, `cmd_args(...)`.
- **Compatibility:** `target_compatible_with` and `exec_compatible_with` (checked against the host platform).
- **Visibility:** `"PUBLIC"`, `"PRIVATE"`, `//pkg:target`, `//pkg` (implies `:all`), `//pkg/...`.

### 2.6 Actions, Templates, Artifacts & Providers

- **`ctx.actions.*`:** `run`, `copy`, `write`, `write_json`, `download`, `extract`, `copied_dir`, `symlinked_dir`, `filtered_dir`, `merged_dir`, `dynamic`, `map`.
- **`cmd_args`:** Accepts `args` (or positional `0`), optional `format` (replaces `{}` per item, default `"{}"`), optional `delimiter` (joins formatted items into one literal), and `hidden` (dependencies staged without appearing on the command line).
- **Command templates:** First output binds `$(out)`; each declared output binds `$(out:<name>)`; single-output deps bind `$(location <label>)` and `$(exe <label>)`; `$(scratch)` expands to the action scratch directory.
- **Artifacts:** Fields `.path` (canonical repo-relative path), `.short_path` (package/declared relative path), `.basename`, `.dirname`, `.extension` (includes leading `.` or `""`). Method `.project(sub)` returns a normalized sub-path artifact inside a source, declared, or projected artifact.
- **Providers & sub-targets:**

| Provider | Fields |
| --- | --- |
| `DefaultInfo` | `outputs`, `sub_targets` (addressed via `//pkg:tool[sub]`) |
| `RunInfo` | `args`, `hidden` |
| `TestInfo` | `command`, `hidden`, `env`, `runtime`, `run_from_project_root` |
| `ValidationInfo` | `validations` |

---

## 3. CLI Commands, Flags & Environment Variables

### 3.1 Global Flags & Environment

| Flag / Env | Type & default | Notes |
| --- | --- | --- |
| `-j`, `--jobs` | `u64`, `0` | `0` uses host CPU count. |
| `-c`, `--config` | `SECTION.KEY=VALUE` | Repeatable. |
| `--override` | `REPO=PATH` | Repeatable; disables daemon forwarding. |
| `--repo` | `str`, `""` | Overrides discovered repository path. |
| `--locked` / `--offline` | `bool`, `false` | Enforce `BUILD.lock` / forbid network fetches. |
| `--no-daemon` | `bool`, `false` | Run in-process without forwarding to daemon. |
| `--json` | `bool`, `false` | Machine-readable JSON output. |
| `--remote-cache` | `str`, `""` | REAPI v2 cache endpoint (`http://`, `https://`, `grpc://`, `grpcs://`, or `host:port`). |
| `--remote-cache-upload` | `bool`, `false` | Opt in to uploading frontier action results and blobs. |
| `--remote-exec` | `str`, `""` | REAPI v2 execution endpoint (`Execute` / `WaitExecution`). |
| `--remote-platform` | `KEY=VALUE` | Repeatable execution platform property (sorted in fingerprint). |
| `--remote-tls` | `bool`, `false` | Require TLS (fails if combined with explicit `http://` or `grpc://`). |
| `--remote-ca-cert` | `PATH`, `""` | Custom PEM trust-anchor file (defaults to system root store). |
| `--remote-header` | `KEY=VALUE` | Repeatable CLI-only gRPC metadata header (`[a-z0-9_.-]` keys; redacted in errors; never persisted or fingerprinted). |
| `--ui` | `auto` (default) | `auto \| interactive \| ci \| agent \| quiet`. |
| `--persistence` | `always \| on-success \| on-demand` | Valid on `build`, `test`, `run`, and `install` (without `--list`). |
| `--watcher` | `auto \| os \| vcs` | Requires `--watch`. |
| `--sandbox` | `auto \| strict \| off` | CLI override (cannot weaken a repository's `sandbox(mode: "strict")`). |
| `--stats-json` | `str`, `""` | Valid on `build`, `test`, `run`, `install` (without `--list`), and `*query`; disables daemon forwarding. |
| `WELD_NO_DAEMON=1` | Env var | Disables daemon forwarding. |
| `CI` | Env var | Consulted when `--ui auto` selects output mode. |

Daemon forwarding is used only for `build`, `test`, and `uquery`/`cquery`/`aquery` when `--out`, `--stats-json`, `--override`, and `--no-daemon` (and `WELD_NO_DAEMON=1`) are all unset.

### 3.2 Subcommands

| Command | Arguments & flags |
| --- | --- |
| `build` | `[targets...]` `--show-outputs` / `--show-output`, `--out <path>`, `--materialize`, `--no-materialize`, `--watch` |
| `test` | `[targets...]` `--case <name>`, `--filter <pat>`, `--rerun`, `--watch` |
| `run` | `<target>` `--watch`, `--watch-notify`, `-- <args...>` |
| `install` | `[target \| name \| source/name]` `--git <url>`, `--rev <rev>`, `--subdir <dir>`, `--name <name>`, `--bin-dir <dir>`, `--force`, `--list` (prints `(sandbox: unsandboxed)`) |
| `uninstall` | `<name>` `--bin-dir <dir>` |
| `upgrade` | `[name]` `--bin-dir <dir>`, `--force` (upgrades catalog-installed tools whose analyzed `spec_hash` changed) |
| `source` | `add <name> <url> [--path <dir>] [--branch <branch>]` \| `remove <name>` \| `list` \| `update [name]` |
| `search` | `[query]` `--source <name>` (offline `cquery` discovery of non-test `RunInfo` targets) |
| `uquery` / `cquery` / `aquery` | `<expr>` |
| `clean` | `--stale [DAYS]` (omitting `--stale` deletes everything in `weld-out/` except `state.lock`; with `--stale`, always prunes unreferenced/non-frontier blobs immediately, removes blobs older than `DAYS` when `DAYS > 0`, and always runs `VACUUM`; `DAYS` defaults to `storage.stale_days`) |
| `lock` | Resolve and write `BUILD.lock` (preserving existing pins) |
| `update` | `[deps...]` Refresh pinned revisions in `BUILD.lock` |
| `repo inspect` | `--dir <path>` |
| `workspace status` | `--dir <path>` |
| `state` | `save <path>` \| `restore <path>` \| `flush` |
| `daemon` | `start` \| `stop` \| `status` \| `serve` |
| `help` | `[cmd]` |
| `ws init` | `<name>` `--but`, `--owner`, `--host`, `--protocol`, `--visibility`, `--license`, `--template`, `--main-branch`, `--ws-branch` |
| `ws add` | `<target>` `-u`/`--user`, `--https` |
| `ws remove` | `<repo>` `-f`/`--force` |
| `ws status` | `-r`/`--remote` (default `"origin"`) |
| `ws worktree` | `new <name> [--path] [--repos ...]`, `add <repo>`, `list`, `remove <name> [-f\|--force]` |
| `ws gh` | `add <name> [-u\|--owner] [--private\|--public\|--internal] [--https\|--ssh] [--desc] [--license] [--template\|--no-template] [--main-branch] [--weld]`, `remove <repo> [-f\|--force] [--yes]`, `rename <old_name> <new_name>` |

### 3.3 Query Language (`uquery` / `cquery` / `aquery`)

Results are sorted and deduplicated. Set operators are left-associative: `^` (intersection, precedence `2`) binds tighter than `+` (union) and `-` (difference, precedence `1`). Operators inside unquoted labels (such as `:my-test`) stay part of the word.

- `set(a b ...)` — literal target set.
- `kind(pattern, expr)` — filter by rule/declaration kind pattern.
- `provider(name, expr)` — filter to compatible targets returning the exact named provider (`cquery` only; lazily analyzes each target once per query).
- `deps(expr[, depth])` — transitive dependencies, optionally bounded to `depth`.
- `rdeps(universe, targets[, depth])` — reverse dependencies inside `universe`, optionally bounded to `depth`.
- `inputs(expr)` / `outputs(expr)` — action inputs or outputs (`aquery` only).

### 3.4 Exit Codes & Output Formatting

- `0`: success (including passing tests).
- `1`: build error, test failure, or invalid CLI usage.
- `weld clean --stale`, `build`, and `test` print binary byte units (`B`/`KiB`/`MiB`/`GiB`/`TiB`) and human-readable durations (`ms`, `s`, `Xm Ys`).
- Git clones print `Fetching <url> (<short_rev>)...`; `weld install` prints `(sandbox: unsandboxed)`.
- `weld install` and `weld uninstall` reconcile `$bin/.weld/` against the committed `manifest.json` under the exclusive `$bin/.weld/lock` after both success and failure, removing unreferenced/orphaned bundle directories, empty `bundles/<name>/` and `bundles/` directories, stale `tmp-*` staging directories, and `manifest.json` when no tools remain (keeping the 0-byte `lock` file to avoid `open(O_CREAT)` inode races).

---

## 4. Core Runtime Behaviors

### 4.1 Sandbox & Isolation (Plain Behavior First)

Weld restricts what each action process can open, execute, and talk to on Linux without creating a separate filesystem mount namespace:

- **Modes:** `auto` (default; probes kernel support lazily and caches `build` and `test` capability separately), `strict` (requires Linux kernel file-allowlist support; fails on non-Linux hosts), `off` (direct unsandboxed execution).
- **No silent fallback:** If sandbox setup fails when launching an action, Weld returns an error (`sandbox <stage> failed (errno N)`) rather than running unsandboxed.
- **`build` mode:** Enforces a per-process file allowlist (kernel `Landlock`), IPC/signal scoping, and a socket filter allowing only local Unix/netlink sockets (`AF_UNIX`/`AF_NETLINK`) with **no IP or loopback network** (`seccomp-bpf`), using a fast child spawn that briefly shares parent memory mappings until `exec` (`vfork`).
- **`test` and `map` mode:** Enforces the same file allowlist plus a private loopback-only virtual network with `lo` up (unprivileged `CLONE_NEWUSER`/`CLONE_NEWNET`). Actions cannot reach the internet or host `localhost`, and parallel tests can bind the same port without collisions.
- **`/bin` and `/usr/bin` rules:** Staged binaries receive **no** host bin directory. A normalized executable directly under `/bin` or `/usr/bin` exposes only that single binary. If the tool is `/bin/sh`, `/usr/bin/sh`, `/bin/bash`, `/usr/bin/bash`, or `runtime` contains `"shell"`, both `/bin` and `/usr/bin` are exposed read-only.
- **Base paths:** Read-only + execute: `/lib`, `/lib64`, `/usr/lib`, `/usr/lib64`. Read-only: `/proc`, `/sys/devices/system/cpu`, `/sys/devices/system/node`, `/etc/ld.so.cache`, `/etc/ld.so.conf`, `/etc/ld.so.conf.d`, `/etc/localtime`, `/usr/share/zoneinfo`, `/etc/ssl/openssl.cnf`, `/etc/ssl/openssl.cnf.d`, plus the process's leaf cgroup v2 directory if present. Device read/write: `/dev/null`, `/dev/zero`, `/dev/full`, `/dev/urandom`, `/dev/random`, `/dev/stdin`, `/dev/stdout`, `/dev/stderr`, `/dev/fd`. Read/write + execute: action `root` and `scratch` (plus `/dev/shm` when `runtime` includes `"chrome"`).
- **`TMPDIR` requirement:** Because there is no mount namespace, actions and tests must write temporary files under `$TMPDIR` rather than hardcoded `/tmp`.
- **Non-Linux:** `auto` runs unsandboxed; `strict` fails with an explicit error.

**Fixed `runtime` profiles:**

| Profile | Extra read-only + execute host paths |
| --- | --- |
| `shell` | `/bin`, `/usr/bin` |
| `clang` | `/usr/bin/clang`, `clang++`, `ld`, `ld.lld`, `clang-16..23`, `clang++-16..23` |
| `gcc` | `/usr/bin/cc`, `c++`, `gcc`, `g++`, `x86_64-linux-gnu-gcc`, `aarch64-linux-gnu-gcc`, `as`, `ld`, `ld.bfd`, `ar`, `ranlib`, `/usr/include`, `/usr/libexec/gcc` |
| `go` | `/usr/bin/go`, `/usr/local/go`, `/usr/share/go-1.20..28` |
| `zig` | `/usr/bin/zig`, `/usr/local/bin/zig`, `/usr/local/lib/zig`, `/opt/zig` |
| `jvm` | `/usr/bin/java`, `javac`, `jar`, `kotlinc`, `/usr/share/java`, `/usr/share/kotlin`, `/etc/java-{17,21,25}-openjdk` |
| `ghc` | `/usr/bin/ghc`, `ghc-pkg`, `/var/lib/ghc` |
| `node` | `/usr/bin/node`, `/usr/local/bin/node`, `/usr/share/nodejs` |
| `chrome` | `/opt/google/chrome`, `/usr/share/fonts`, `/usr/share/fontconfig`, `/etc/fonts` (also adds `/dev/shm` read/write) |

### 4.2 Persistence & Daemon

- **Persistence policy (`--persistence`):** `always` writes `graph.db` after every run; `on-success` writes only when the command succeeds; `on-demand` writes only via `weld state flush` (or `save`).
- **Locking & journal:** `graph.db` uses SQLite `DELETE` journal mode (avoiding `-wal`/`-shm` checkpoint overhead on short runs); concurrent callers serialize on `weld-out/state.lock` (`LOCK_EX`).
- **Daemon lifecycle:** Started explicitly with `weld daemon start` (stopped via `weld daemon stop`). Listens on a `0o600` Unix domain socket, accepts requests up to `4 MiB`, checks client peer credentials and binary identity (exiting as stale when the `weld` binary changes), and exits automatically after `900` s (`15` min) idle.
- **Post-reply flush (`v0.5.1`+):** `serve` uses a single-closure `ServeStep` (no nested callback), sending the reply back to the client as soon as the command finishes, then completing `graph.db` flush and due pruning under `state.lock`, while an asynchronous daemon `trash_worker` thread removes renamed staging directories outside `state.lock`.

### 4.3 Change Detection & Watching

- **Watcher mode (`--watcher`):** `auto` selects the OS file watcher when available, otherwise `vcs`; `os` forces OS events; `vcs` uses Git status baseline reconciliation plus previously dirty paths (falling back to filesystem scanning outside Git repos).
- **`run --watch-notify` protocol:** Starts the child with `WELD_WATCH=1` and a piped `stdin`. After each rebuild, Weld writes one newline-delimited JSON line: `{"event":"rebuilt","ok":true,"target":"...","outputs":["..."]}`. If writing fails (pipe closed), Weld restarts the child process.

### 4.4 Frontier Retention, Action Purity & Pruning (`v0.5.1`)

- **Action purity (`is_pure_action`):** Returns `false` if `local_only` is set or `outputs` is empty. Otherwise:
  - `.Download`: always `true`.
  - `.Write`: `true` iff owned by an external pinned repo (`OwnerScope.External`); never pure in active/root repos.
  - `.Extract`, `.Copy`, `.Tree`: `true` iff `input_count > 0`.
  - `.Run`: `true` iff `has_inputs` (`input_count > 0`) — decoupled from sandbox mode (macOS/Windows and `--sandbox off` also get frontier pruning; `host_tools` and `runtime` are fingerprinted).
  - All other action kinds: `false`.
- **Immutable-origin closure:** Frontier retention is always on for both local disk and remote uploads: intermediate blobs reconstructible purely from immutable origins can be evicted once downstream frontier artifacts are kept.
- **Automatic pruning & sweeps:** Frontier pruning triggers automatically when an external action executes. Daily `prune_if_due` checks the wall-clock nanosecond timestamp stored in `weld-out/.last_sweep` (`24` h / `86_400` s interval) when `stale_days > 0`, runs `VACUUM` automatically only when freelist bytes `>= 16 MiB`, and atomically rewrites `.last_sweep`.
- **Manual cleanup:** `weld clean` removes everything under `weld-out/` except `state.lock`. `weld clean --stale [DAYS]` always prunes unreferenced/non-frontier blobs immediately, removes blobs older than `DAYS` when `DAYS > 0` (omitted = `storage.stale_days`), sweeps dead `ActionCache` rows, and always runs `VACUUM` to reclaim freelist space.

### 4.5 Batched Actions (`ctx.actions.map`)

- **Environment variables:** `WELD_MANIFEST`, `WELD_REQUEST`, `WELD_REPORT`, `WELD_SCRATCH_PATH`, `WELD_MAP_SCRATCH`.
- **Mixed-report semantics:** A batch command exiting `1` with `WELD_REPORT` (`report.json`) present is treated as a mixed per-case pass/fail report; any other non-zero exit (or missing report) is a tool failure.
- **Scoping & rerun:** `inputs`/`covered` files are excluded from per-case scope; pass shared dependencies via `hidden:`. Passing `--rerun` bypasses both discovery and per-case caches.

### 4.6 Remote Cache & Execution (REAPI v2)

- **Transport & TLS:** Supports HTTP/2 (`h2` and `h2c`). `grpcs://` and `https://` enable TLS automatically; `--remote-tls` requires TLS and fails if given explicit `grpc://` or `http://` (never downgrades to cleartext). Custom trust anchors use `--remote-ca-cert` or `storage(ca_cert: ...)`. Custom headers (`--remote-header`) are CLI-only, restricted to lowercase ASCII `[a-z0-9_.-]` keys, redacted in errors, and never persisted or fingerprinted.
- **Caching & BwtB:** Read-only by default; `--remote-cache-upload` (or `storage(upload: true)`) uploads frontier results only. Blobs hydrate lazily on demand into `cas/sha256/` or `cas/exec/` matching their `executable` flag. Consecutive remote actions use `FindMissingBlobs` for remote-to-remote BwtB, and split `--remote-cache` / `--remote-exec` endpoints hydrate transparently.
- **Execution & safety:** `--remote-exec` runs `Execution.Execute` and resumes `WaitExecution` up to `2` times on disconnect. `--remote-platform` properties are sorted in the action fingerprint, and remote actions exclude the local `strict` sandbox probe so macOS and Linux clients share digests. Remote `stdout`/`stderr` are capped at `16 MiB` per stream, `tree_digest` directory outputs are supported, and returned output paths must stay contained within `cwd`.
- **Eviction recovery:** If a remote blob is evicted before download, Weld replays its producer once (and refreshes downstream consumers if a nondeterministic `.Run` yields different bytes).
