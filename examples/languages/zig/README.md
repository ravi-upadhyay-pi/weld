# Zig rules example

This directory contains a fixture for [rules/zig.weld](../../../rules/zig.weld).
It uses `BUILD.example` instead of `BUILD` so repository-wide `weld build //...`
and `weld test //...` runs do not fail when `zig` is not installed.

The example targets Zig 0.13/0.14 (`--dep`, `-M<name>=<path>`, `--test-no-exec`,
`-femit-bin=<path>`, and `std.io.getStdOut()`).

## What it builds

- `:math` (`zig.library`): module `math` with explicit `root: "src/math.zig"` and
  helper `srcs: ["src/helper.zig"]`; emits `libmath.a` and publishes `ZigInfo`.
- `:hello` (`zig.binary`): depends on `:math`, compiles with `-O ReleaseSafe`,
  and returns `RunInfo { args: [exe] }`.
- `:math_test` (`zig.test`): compiles a standalone test binary with
  `--test-no-exec` (optional `timeout_ms`) and runs it via `TestInfo`.

`tc` defaults to `None` (using host `zig` via `runtime: ["zig"]`); pass
`tc: ":<toolchain>"` to select a `zig.toolchain` target. Compilation runs
offline with per-action scratch cache directories (`HOME`,
`ZIG_GLOBAL_CACHE_DIR`, and `ZIG_LOCAL_CACHE_DIR` under `$(scratch)`).

## Hosted Ubuntu 24.04 CI bootstrap

Required packages: `curl`, `xz-utils` (for `tar -xJf`).

```sh
curl -fsSL --retry 3 \
  https://ziglang.org/download/0.14.0/zig-linux-x86_64-0.14.0.tar.xz \
  -o "$RUNNER_TEMP/zig.tar.xz"
echo "473ec26806133cf4d1918caf1a410f8403a13d979726a9045b421b685031a982  $RUNNER_TEMP/zig.tar.xz" | sha256sum -c -
sudo mkdir -p /opt/zig
sudo tar -xJf "$RUNNER_TEMP/zig.tar.xz" --strip-components=1 -C /opt/zig
/opt/zig/zig version
```

## Run in an isolated checkout

With `zig` installed at a path covered by Weld's `zig` runtime profile
(`/usr/bin/zig`, `/usr/local/bin/zig`, `/usr/local/lib/zig`, or `/opt/zig`),
copy `BUILD.example` to `BUILD` inside the package (either in a copy of the
repository or in a standalone checkout):

```sh
cp examples/languages/zig/BUILD.example examples/languages/zig/BUILD
weld --sandbox auto build //examples/languages/zig:math //examples/languages/zig:hello
weld --sandbox auto run //examples/languages/zig:hello
weld --sandbox auto test //examples/languages/zig:math_test
weld aquery 'deps(//examples/languages/zig:math_test)'
```

Each target passes `tc: ":zig"` explicitly, so `BUILD.example` omits `repo(...)`
and works directly as a subpackage inside a Weld repository.

## Explicit staged compiler

To use a staged Zig toolchain instead of the host `zig` runtime, pass
`compiler_file` and optional `lib` to `zig.toolchain` (and set `tc: ":<name>"`
on targets). When `compiler_file` is set, rules omit `runtime: ["zig"]` and pass
`--zig-lib-dir` when a library directory artifact is provided. Use `path` on
`zig.toolchain` to override the host `PATH` (for example `/opt/homebrew/bin`).
