# Starter guides

Practical, copy-paste-ready guides for setting up new Weld projects across TypeScript/React, Rust, and Blood. Every rule name, attribute, and command below matches the current rule definitions. See [spec.md](spec.md) for the full language and CLI contract.

> **Prerequisite:** Install a `weld` binary (see the [README](../README.md)) and run commands from the repository root. Note that the repository name `weld` is reserved for built-in platform constraints (`@weld//os:*`, `@weld//cpu:*`), so always bind Weld's own repository as `weld_rules`.

---

## 1. React + TypeScript web app (`rules-rolldown` + npm)

[`rules-rolldown`](https://github.com/ravi-upadhyay-pi/rules-rolldown) bundles TypeScript, JSX/TSX, CSS, and CSS Modules with [Rolldown](https://rolldown.rs) and [Oxc](https://oxc.rs), type-checks with `rolldown-typecheck` (a separate Rust binary compiled with the toolchain), and runs tests in `happy-dom`, Node, or headless Chrome. Normal builds create no `node_modules` directory and never call `npm`.

> **First-build note:** The first build compiles `rolldown-runner` and `rolldown-typecheck` from Rust using `@third_party//:rust`. Subsequent builds reuse cached binaries, and Weld's always-on [frontier retention](storage-and-frontier.md) drops intermediate crates automatically.

### Directory layout

```text
my-web-app/
├── BUILD
├── third_party/
│   └── npm/
│       └── package.json
└── app/
    ├── BUILD
    ├── index.html
    ├── main.tsx
    ├── App.tsx
    ├── app.css
    ├── app.module.css
    └── app.test.tsx
```

### Root `BUILD`

Wire `weld_rules`, `third_party` (Rust and Node toolchains), and `rules_rolldown`. For a plain React + TypeScript app with no custom Rust bundler plugins, register the stock `@rules_rolldown//rules:rolldown` toolchain directly:

```text
repo(
    name: "my_web_app",
    toolchains: [
        "@third_party//:rust",
        "@rules_rolldown//rules:rolldown",
    ],
)

git_dep(
    name: "weld_rules",
    url: "https://github.com/ravi-upadhyay-pi/weld.git",
    branch: "main",
)

git_dep(
    name: "third_party",
    url: "https://github.com/ravi-upadhyay-pi/third-party.git",
    branch: "main",
)

git_dep(
    name: "rules_rolldown",
    url: "https://github.com/ravi-upadhyay-pi/rules-rolldown.git",
    branch: "main",
)
```

Pin exact revisions in `BUILD.lock` once (or replace `branch: "main"` with a full 40-character `rev`):

```sh
weld lock
```

### Declare and sync npm dependencies

Create `third_party/npm/package.json` with direct dependencies (requires Node.js and `npm` — or `WELD_NPM_CLI` — when syncing; see [examples/languages/npm/README.md](../examples/languages/npm/README.md)):

```json
{
  "name": "my-web-app-npm",
  "private": true,
  "dependencies": {
    "react": "19.3.1",
    "react-dom": "19.3.1",
    "@types/react": "19.3.4",
    "@types/react-dom": "19.3.0"
  }
}
```

Generate `third_party/npm/package-lock.json` and `third_party/npm/BUILD` (install scripts never execute):

```sh
weld run @weld_rules//rules/npm:sync -- third_party/npm
weld run @weld_rules//rules/npm:sync -- third_party/npm --check
```

`@weld_rules//rules/npm:sync` strips any leading `@`, replaces `/` with `__`, and appends `-<version>` (for example, `//third_party/npm:react-19.3.1` and `//third_party/npm:types__react-19.3.4`). Direct dependencies are `PUBLIC`; transitive-only packages are `PRIVATE`. Check the exact versions emitted in `third_party/npm/BUILD`, and pass `--include-dev` if you want root `devDependencies` included.

### Application files

`app/index.html`:

```html
<!doctype html>
<html lang="en">
  <head><meta charset="utf-8" /><title>My App</title></head>
  <body><div id="root"></div></body>
</html>
```

`app/app.css` and `app/app.module.css` (plain CSS and CSS Modules are handled natively by `lightningcss` — including lowering and minification in production):

```css
/* app/app.css */
body { font-family: system-ui, sans-serif; margin: 2rem; }
```

```css
/* app/app.module.css */
.card { padding: 1rem; border: 1px solid #ccc; border-radius: 0.5rem; }
```

`app/App.tsx`:

```tsx
import "./app.css";
import styles from "./app.module.css";

export function App() {
  return <main className={styles.card}>Hello from Weld + React</main>;
}
```

`app/main.tsx`:

```tsx
import { createRoot } from "react-dom/client";
import { App } from "./App";

createRoot(document.getElementById("root")!).render(<App />);
```

`app/app.test.tsx` (tests run under `happy-dom` by default and fail by throwing):

```tsx
import { act } from "react";
import { createRoot } from "react-dom/client";
import { App } from "./App";

(globalThis as any).IS_REACT_ACT_ENVIRONMENT = true;
const root = document.getElementById("root")!;
await act(async () => createRoot(root).render(<App />));
if (!(root.textContent ?? "").includes("Hello from Weld")) {
  throw new Error(`unexpected text: ${root.textContent}`);
}
```

### `app/BUILD`

A `rolldown_bundle` has **no `srcs` of its own** — it links an entry `rolldown_lib`. Wrap synced `npm_package` targets with `rolldown.rolldown_npm_lib` (zero-action wrappers):

```text
load("@rules_rolldown//rules:defs.weld", rolldown)

rolldown.rolldown_npm_lib(name: "react", pkg: "//third_party/npm:react-19.3.1")
rolldown.rolldown_npm_lib(name: "react-dom", pkg: "//third_party/npm:react-dom-19.3.1")
rolldown.rolldown_npm_lib(name: "types_react", pkg: "//third_party/npm:types__react-19.3.4")
rolldown.rolldown_npm_lib(name: "types_react_dom", pkg: "//third_party/npm:types__react-dom-19.3.0")

// Optional: defaults are already jsx: "react-jsx" and strict: true.
rolldown.tsconfig(
    name: "tsconfig",
    no_unchecked_indexed_access: true,
)

rolldown.rolldown_lib(
    name: "main",
    srcs: ["main.tsx", "App.tsx", "app.css", "app.module.css"],
    platforms: ["browser"],
    tsconfig: ":tsconfig",
    types: [":types_react", ":types_react_dom"],
    deps: [":react", ":react-dom"],
)

rolldown.html_plugin(
    name: "html",
    title: "My App",
    template: "index.html",
)

// Also generates `//app:app_dev` and `//app:app_dev_watch`.
rolldown.rolldown_bundle(
    name: "app",
    entry: ":main",
    plugins: [":html"],
    sourcemap: true,
    target: "es2020",
)

// Also generates `//app:app_test_watch`.
rolldown.rolldown_test(
    name: "app_test",
    srcs: ["app.test.tsx"],
    associates: [":main"],
    types: [":types_react", ":types_react_dom"],
    deps: [":react", ":react-dom"],
)
```

- **Type checking:** Attached as `ValidationInfo` on each `rolldown_lib` and `rolldown_test` using `rolldown-typecheck` (set `typecheck: false` per target, or `default_typecheck: false` on `rolldown.rolldown_toolchain`, to opt out). Weld runs `ValidationInfo` only on requested targets (not transitive dependencies), so run `weld build //app/...` or `weld test //...` to include library type checks — `weld build //app:app` builds the bundle without running upstream library `ValidationInfo`.
- **Test environments:** `env` defaults to `"happy-dom"`; pass `env: "node"` for server code or `env: "browser"` for headless Chrome (with optional `screenshot: true`).
- **Static assets:** Pass `static_dirs: [...]` or parallel `static_names: [...]` + `static_files: [...]` on `rolldown_bundle` (overlaid via `ctx.actions.merged_dir`).

### Build, test, and run the dev server

```sh
weld build //app:app --show-outputs   # Production bundle (minified; skips upstream lib typecheck)
weld build //app/...                  # Bundle + rolldown-typecheck on all libs in //app
weld test //...                       # Import check, typecheck, and happy-dom tests
weld run //app:app_dev_watch          # Live-reloading dev server on http://127.0.0.1:4173
weld run //app:app_dev                # Serves the built bundle without watching
weld run //app:app_test_watch         # Re-runs //app:app_test on edits
```

Pass `-- --host 0.0.0.0 --port 8083` to override the dev server's listen address or port.

### Note on Tailwind CSS and PostCSS

Tailwind CSS and PostCSS are **not built in** to `rules-rolldown`. `rules-rolldown` uses native Rust `lightningcss` for plain CSS, `*.module.css`, browser-target lowering, and minification.

As a **workaround** (not built in), you can wire a standalone CLI such as Tailwind v4 (`@tailwindcss/cli`) or the standalone Tailwind binary through a small `genrule` / `ctx.actions.run` action that emits a generated `.css` file (for example, `out: "tailwind.css"`), then pass that target into `rolldown_lib(srcs: [..., ":tailwind"])` and import it from `main.tsx`. Remember to declare every scanned source file in `srcs` so Weld invalidates the stylesheet on edits.

For real-world build timings, bundle sizes, and known local-rebuild bottlenecks vs Vite 8.4.6, see [benchmarks.md](benchmarks.md#9-rules-rolldown-vs-vite-846-kids-learning-measured).

---

## 2. Rust project (with Cargo crates)

Weld compiles each crate directly with `rustc` (using bundled `rust-lld` on supported Linux x86_64 toolchains by default), supplying only direct `--extern` edges and staging transitive `.rlib`s for linking. Normal builds never run Cargo or read `Cargo.toml`.

### Directory layout

```text
my-rust-app/
├── BUILD
├── third_party/
│   └── rust/
│       └── Cargo.toml
└── src/
    ├── words.rs
    └── main.rs
```

### Root `BUILD`

```text
repo(
    name: "my_rust_app",
    toolchains: ["@third_party//:rust"],
)

git_dep(
    name: "weld_rules",
    url: "https://github.com/ravi-upadhyay-pi/weld.git",
    branch: "main",
)

git_dep(
    name: "third_party",
    url: "https://github.com/ravi-upadhyay-pi/third-party.git",
    branch: "main",
)

load("@weld_rules//rules/rust:defs.weld", rust)

rust.library(
    name: "words",
    root: "src/words.rs",
    edition: "2024",
    deps: ["//third_party/rust:itertools"],
)

rust.binary(
    name: "app",
    root: "src/main.rs",
    edition: "2024",
    flags: ["-C", "strip=symbols"],
    deps: [":words"],
)

rust.test(
    name: "words_test",
    root: "src/words.rs",
    edition: "2024",
    deps: ["//third_party/rust:itertools"],
)
```

> **Local compiler without `third_party`:** You can also register your own `rust.toolchain(name: "rustc", toolchain_type: "rust", compiler: "toolchain/bin/rustc", lib: "toolchain/lib")` copied from `$(rustc --print sysroot)` (the real binary, not the rustup shim), as shown in [examples/languages/rust/README.md](../examples/languages/rust/README.md). Add `driver_src` if your crates use `build.rs` scripts.

> **CLI binary size tip:** Passing `flags: ["-C", "strip=symbols"]` on `rust.binary` keeps release binaries and your frontier cache small. You can also control optimization level globally with `-c rust.opt_level=2` (or `opt_level` / `strip` on `rust.toolchain`).

### Sync Cargo crates

Create `third_party/rust/Cargo.toml`:

```toml
[dependencies]
itertools = "0.14"
```

Run sync (requires Python 3.11+, Cargo, and `rustc`) and commit both `third_party/rust/Cargo.lock` and `third_party/rust/BUILD`:

```sh
weld lock
weld run @weld_rules//rules/rust:sync -- third_party/rust
weld run @weld_rules//rules/rust:sync -- third_party/rust --check
```

Direct dependencies are emitted as `PUBLIC` (`:itertools`); transitive-only crates are `PRIVATE`. If multiple transitive versions coexist, they receive `:name@version` labels.

### Build, test, run, and install

```sh
weld build //:app --show-outputs
weld test //...
weld run //:app -- arg1
weld install //:app --name my-rust-app   # Installs to ~/.local/bin (sandbox: unsandboxed)
```

---

## 3. Blood project (with pinned packages)

[`rules/blood/defs.weld`](../rules/blood/defs.weld) defines `blood.toolchain`, `blood.locked_manifest` (for packages sharing a Git repository/version/commit), `blood.manifest` + `blood.dep` (for mixed sources), `blood.bootstrap_tool`, `blood.binary`, `blood.check`, `blood.lint`, and `blood.test`. See Weld's own [BUILD](../BUILD) and [third_party/blood/BUILD](../third_party/blood/BUILD) for a live self-hosted example, or [examples/catalog/BUILD](../examples/catalog/BUILD) for a zero-dependency Blood package using `cwd`.

### Minimal `BUILD` with pinned packages

```text
repo(name: "my_blood_app")

git_dep(
    name: "weld_rules",
    url: "https://github.com/ravi-upadhyay-pi/weld.git",
    branch: "main",
)

load("@weld_rules//rules/blood:defs.weld", blood)

blood.toolchain(
    name: "blood",
    compiler: ".blood/bootstrap/toolchain/blood",
    std: ".blood/bootstrap/toolchain/std-store",
    runtime: ["clang", "gcc", "shell"],
)

blood.locked_manifest(
    name: "manifests",
    pkg_name: "my_blood_app",
    entry: "my_blood_app.main",
    url: "https://github.com/anomalyco/blood.git",
    version: "0.1.0",
    ref: "refs/tags/v0.0.22",
    commit: "0d07ddcf89721ce27cff19f8a346029fc0f28937",
    packages: [
        blood.pkg(
            name: "bsqlite",
            hash: "blake3:d9664b3cf23238c2b819a8b9f39324137f4204a72578e28e9c3a67285454ae14",
            caps: ["Clock", "Fs", "Stdio"],
        ),
    ],
)

// Stages Blood and pinned packages into `.blood/bootstrap` using `bootstrap.py`.
blood.bootstrap_tool(
    name: "bootstrap",
    script: "tools/bootstrap.py", // copy from rules/blood/bootstrap.py
    manifests: ":manifests",
)

const SRCS = glob(["src/**/*.blood"])

blood.binary(
    name: "app",
    toolchain: ":blood",
    manifests: ":manifests",
    deps_dir: ".blood/bootstrap",
    srcs: SRCS,
)

blood.binary(
    name: "app_release",
    toolchain: ":blood",
    manifests: ":manifests",
    deps_dir: ".blood/bootstrap",
    srcs: SRCS,
    release: true,
)

blood.check(
    name: "check",
    toolchain: ":blood",
    manifests: ":manifests",
    deps_dir: ".blood/bootstrap",
    srcs: SRCS,
    targets: ["src"],
)

blood.lint(
    name: "lint",
    toolchain: ":blood",
    manifests: ":manifests",
    deps_dir: ".blood/bootstrap",
    srcs: SRCS,
    targets: ["src"],
)

blood.test(
    name: "test",
    toolchain: ":blood",
    manifests: ":manifests",
    deps_dir: ".blood/bootstrap",
    srcs: SRCS,
    engine: "native",
    targets: ["src"],
)
```

> **Building inside the Weld repo itself:** Weld already exposes `//rules/blood:bootstrap`, so run `weld run //rules/blood:bootstrap -- --fetch --out .blood/bootstrap`. For a standalone Blood package without generated manifests, omit `manifests` and `deps_dir` and pass `cwd: "path/to/pkg"` on `blood.binary` (as in [examples/catalog/BUILD](../examples/catalog/BUILD)).

### Bootstrap, build, test, and install

```sh
weld lock
weld run //:bootstrap -- --fetch --out .blood/bootstrap
weld build //:app
weld test //...                              # Runs :check, :lint, and :test
weld install //:app_release --name my-app
```

---

## 4. Installing & sharing custom tools

Any target that returns `RunInfo` (including `rust.binary`, `blood.binary`, or a custom wrapper around a prebuilt executable) can be installed directly with `weld install //pkg:tool` or from a pinned Git repository via `weld install --git URL --rev REV //pkg:tool`, and shared across repositories by publishing it in a `weld` source repo. See [install-and-services.md](install-and-services.md) for bundle layout, atomic swaps, rollback, and planned\* runtime sandboxing and `systemd` service integration.
