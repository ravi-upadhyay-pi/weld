# Installed binaries and services

Weld installs built executables directly into a user's `bin` directory today, and has a planned design (`*`) to extend that same build graph and Linux sandbox to least-privilege installed CLIs, `systemd`-backed persistent services, environments, secrets, and atomic deploys.

> Sections marked `*` below are **planned** and are not yet implemented.

## Design

### Shipped: `weld install`

Implemented in [install.blood](../install/install.blood), [run.blood](../install/run.blood), and [checkout.blood](../install/checkout.blood):

- `weld install //pkg:tool [--name ...] [--bin-dir ...]` installs a target providing `RunInfo`.
- `weld install --git URL --rev REV --subdir DIR //pkg:tool` checks out a remote Git revision into a temporary directory, builds it, and installs it without keeping the checkout.
- `weld install --list` lists installed tools, source labels, and target paths.
- `weld uninstall NAME` removes an installed entry and its unused bundle.
- **Explicit sandbox status:** Every install prints the active sandbox mode directly (for example, `Installed word-catalog at ~/.local/bin/word-catalog (sandbox: unsandboxed)`) rather than emitting a noisy warning banner.

By default, installations go to `~/.local/bin` (with metadata stored under `~/.local/bin/.weld/manifest.json` guarded by an exclusive lock).

- **Single-file binaries:** When `RunInfo` contains one executable artifact, Weld copies it directly into the destination as a writable `0o755` executable via atomic write-and-rename (independent of read-only hardlinks inside `weld-out/gen/`).
- **Multi-file bundles:** When `RunInfo` references sibling runfiles, Weld copies them into `~/.local/bin/.weld/bundles/<name>/<sha256>/` preserving canonical artifact paths, and writes a small launcher script (`#!/bin/sh` on Unix, `.cmd` on Windows).
- **Safety and rollback:** Unless `--force` is passed, Weld refuses to overwrite unmanaged files, tools installed from a different target, or installed files whose SHA-256 changed after installation. The swap is atomic; if writing the manifest fails, Weld restores the previous binary and deletes staging. After every install or uninstall (on both success and failure, while holding `.weld/lock`), `sweep_state` reconciles `.weld/` against the committed `manifest.json`, deleting unreferenced or orphaned bundle directories, empty `bundles/<name>/` and `bundles/` directories, stale `tmp-*` staging directories, and `manifest.json` when no tools remain (keeping only the 0-byte `lock` file to avoid `open(O_CREAT)` inode races).

### Shipped: Git-backed software catalogs (`weld source`, `search`, `upgrade`)

Implemented in [source.blood](../install/source.blood), reusing sparse blobless Git checkouts ([lock.blood](../repo/lock.blood)) and `cquery`'s `provider(Name, expr)` predicate ([query.blood](../engine/query.blood)):

- **Registry & cache layout:** Sources are stored in `${XDG_CONFIG_HOME:-$HOME/.config}/weld/sources.json` (guarded by `sources.lock`; `%APPDATA%/weld/` on Windows) and sparsely cloned into `${XDG_CACHE_HOME:-$HOME/.cache}/weld/sources/<name>` (`%LOCALAPPDATA%/weld/cache/sources/<name>` on Windows), checking out only `**/BUILD`, `**/*.weld`, and `/BUILD.lock`.
- **Commands (work from any directory, no `BUILD` needed in `cwd`):**
  - `weld source add <name> <url> [--path <dir>] [--branch <branch>]` — registers and sparsely clones a catalog repo (`--path` defaults to the repo root `//...` and scopes discovery to `//<dir>/...`, normalizing any trailing `/BUILD`).
  - `weld source list` / `weld source remove <name>` — lists or removes a source and its sparse cache.
  - `weld source update [name]` — fetches sparse updates and refreshes `.git/weld-files` without touching installed binaries (leaving `weld update` strictly for repo `BUILD.lock`).
  - `weld search [query] [--source <name>]` — runs `cquery 'provider(RunInfo, <scope>) - provider(TestInfo, <scope>)'` offline, filters compatible non-test, non-`_` targets, and prints `<source>/<name>\t<label>`.
  - `weld install <name>` (or `<source>/<name>`) — resolves and builds/downloads the target, records `source:<name>`, `rev`, and `spec_hash` in `manifest.json`, then deletes `weld-out/{cas,gen,.last_sweep,graph.db*}` (keeping `state.lock` and tiny sparse `weld-out/repos/`) and re-applies default sparse patterns.
  - `weld upgrade [name] [--bin-dir <dir>] [--force]` — skips tools whose source `rev` or analyzed `spec_hash` (transitive actions, providers, external repo `HEAD` revs, and referenced root-repo `git ls-tree` blob OIDs) is unchanged, rebuilding and atomically swapping only changed packages.

### Planned (`*`): sandboxed installed binaries

Today, an installed binary runs with full access to the user's account. The planned design lets any `RunInfo` target declare opt-in `permissions` (`read`, `write`, `env`, `net`, `exec`, `tty`, `limits`) enforced on launch using the same three Linux kernel behaviors described in [sandbox.md](sandbox.md):

1. **Path-based file gate** (`Landlock`): allows reading the tool's own binary/bundle and only declared paths (such as the current working directory or explicit config/cache paths), blocking other accesses with `EACCES`.
2. **Network off-switch** (`seccomp-bpf`): blocks all non-`AF_UNIX` IP sockets when `net: "none"` (the default).
3. **Private mini-network** (`CLONE_NEWUSER` + `CLONE_NEWNET`): gives `net: "loopback"` its own isolated `127.0.0.1` / `::1` with zero external access.

`weld install` prints the requested permissions and installs with `(sandbox: restricted)`. Rather than shipping a second launcher binary, Weld **reuses `weld` directly** to apply the policy and `execve` the target (avoiding a separate companion executable).

### Planned (`*`): unified `RunInfo` services compiled to `systemd`

Weld does **not** introduce a separate `service` rule family. Instead, any target returning `RunInfo` (such as a `binary`, or a tiny `RunInfo` wrapper around a prebuilt tool like `nginx` or `reapi-cache`) may carry an optional `service` field (`restart`, `after`, `wants`, `requires`, `wanted_by`, `state_dir`, etc.) alongside `permissions`:

- When `service` is omitted, `weld install` installs a normal CLI binary.
- When `service` is set, `weld install` also generates and installs the matching `systemd` unit file — reusing `systemd` for restarts, `journald` logging, cgroup v2 accounting, socket activation, and rootless user services (`systemctl --user`).

The same `permissions` declaration maps directly to `systemd` hardening directives:

| Declared `permissions` | Generated `systemd` directive |
| --- | --- |
| Default (no extra writes) | `ProtectSystem=strict`, `ProtectHome=yes`, `NoNewPrivileges=yes`, `PrivateTmp=yes` |
| `read: [...]` | `BindReadOnlyPaths=...` |
| `write: [...]` | `ReadWritePaths=...` |
| `state_dir: "api"` | `StateDirectory=api` |
| `net: "none"` | `PrivateNetwork=yes`, `RestrictAddressFamilies=AF_UNIX` |
| `net: "loopback"` | `PrivateNetwork=yes` |
| `limits` | `MemoryMax=...`, `CPUQuota=...` |
| `secrets` | `LoadCredential=...` / `LoadCredentialEncrypted=...` |

### Planned (`*`): environments and `age` secrets

- **Environments:** Reuse `config_setting` and `select()` (for example, `-c env=staging` and `-c env=prod`) to render and validate every binary, config, and unit file locally or in CI before touching a host.
- **Cross-OS `age` secrets default:** Plaintext secrets (API keys, database passwords, TLS private keys) never enter `BUILD`, Git, `weld-out/cas`, `graph.db`, or remote caches.
  - Weld defaults to the **`age` encrypted file format** (works identically on Linux, macOS, and Windows; no daemon; offline-friendly): a public key (open padlock) encrypts files safely in Git/CI, while the private key stays only on the target laptop or server (for example, `/etc/weld/host.agekey` with mode `0o600`, or an OS keychain on developer laptops).
  - At launch, Weld decrypts the secret into a RAM-only `tmpfs` file (never written to persistent disk, never passed on `argv`, and passed by file path rather than env var so `/proc/<pid>/environ` does not expose it).
  - `systemd-creds` (including TPM2 binding) is planned as an optional Linux-only backend, while `SOPS` and cloud KMS/Vault remain optional integrations for teams that need them.

### Planned (`*`): atomic generation deploys and rollback

Deploys (local or over SSH) write immutable, content-addressed generations:

1. Build the target bundle and `manifest.json` (unit names, digests, and file hashes).
2. Diff against `current/manifest.json` on the target host and transfer only missing blobs (`0` bytes for unchanged binaries).
3. Stage a new generation directory hardlinked into the host store and flip `current` with one atomic rename.
4. Run `systemctl daemon-reload`, stop removed units, start added units, and restart only units whose digest (or required dependency) changed.
5. Run health checks; on failure, flip `current` back to the previous generation and restart reverted units.

## What Buck2 / Bazel does

Neither Buck2 nor Bazel ships a global user-tool installer with per-binary runtime permission enforcement, unified `RunInfo` `systemd` unit generation, or atomic generation deploys. `bazel run` and `buck2 run` execute binaries from the workspace directly; packaging and deployment are delegated to external rule sets (`rules_pkg`, `rules_oci`) and orchestrators.

Among standalone installers, `cargo install` and `npm install -g` install binaries with unrestricted ambient authority; Deno restricts only its JS/TS runtime; Flatpak targets desktop GUI apps. Weld's planned model applies OS-level enforcement uniformly to native compiled binaries regardless of language.

## Tradeoffs and limitations

- **Planned features are unimplemented (`*`):** Currently `weld install` installs binaries with standard ambient user permissions and prints `(sandbox: unsandboxed)`.
- **Linux-first runtime enforcement:** The planned CLI sandbox and `systemd` generator target Linux first; non-Linux hosts fail loudly when installing a binary that requires runtime enforcement unless overridden.
- **No policy for arbitrary host scripts:** Runtime permissions apply only to binaries installed and launched through Weld's launcher, and users still audit requested permissions.
- **Existence checks and AppArmor:** Like the build sandbox, the path-based file gate does not hide whether outside paths exist (`stat`), and `net: "loopback"` for unprivileged CLIs requires unprivileged user namespaces.
- **Stateful migrations:** Atomic generation rollback reverts binaries and configs, not database schemas or persistent files inside `state_dir`.

## Benchmark

`weld install`, `weld uninstall`, and `weld run` ship inside the single `10.96 MiB` (`11,496,120 B`) `weld` `v0.5.1` Linux x86_64 binary (`13.04×` smaller than Buck2's `142.95 MiB`). Dedicated microbenchmarks for `weld install` and the planned `systemd`/deploy flow are not yet recorded.
