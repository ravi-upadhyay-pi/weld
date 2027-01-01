# C and C++ example

This directory uses `BUILD.example` instead of `BUILD` so unrelated `weld build //...`
runs do not require a host C/C++ compiler.

## Run

Copy `BUILD.example` to `BUILD` in a checkout with `gcc`, `g++`, and `ar` on `PATH`:

```sh
cp examples/languages/cc/BUILD.example examples/languages/cc/BUILD
weld build //examples/languages/cc:hello --show-outputs
weld run //examples/languages/cc:hello
weld test //examples/languages/cc:hello_test //examples/languages/cc:diamond_test //examples/languages/cc:gen_hdr_test //examples/languages/cc:gen_srcs_test
```

## Rules (`//rules:cc.weld`)

- `cc.toolchain`: configures `cc`, `cxx`, `ar`, `cflags`, `cxxflags`, `ldflags`, `runtime` (defaults to `["gcc"]`; use `["clang", "gcc"]` for Clang), and `group_archives` (defaults to `true` for GNU `ld` `--start-group`/`--end-group`; set `false` on macOS `ld64`).
- `cc.library`: compiles `srcs` into object files (keyed by canonical `src.path` so generated sources with identical basenames do not collide), archives them as `lib<name>.a`, and exports `CcInfo` (headers, include dirs, defines, archives, grouped link flag lists, `needs_cxx`). Header-only libraries (`srcs: []`) skip compilation and archiving.
- `cc.binary`: compiles `srcs`, links transitive archives and `link_flags` (selecting `cxx` when any source or dep uses C++), and returns `DefaultInfo` and `RunInfo`.
- `cc.test`: builds the test executable and returns `DefaultInfo`, `RunInfo`, and `TestInfo` (with optional `args`, `data`, and `timeout_ms`).

## Limitations

- Generated and external-repo `hdrs` work via canonical `Artifact.dirname` (requires `0e96611` or newer; `cmd_args` only substitutes full paths and has no `dirname` mode). Explicit `includes` entries are still prefixed only with `ctx.label.package` (no external-repo prefix).
- Runtime profiles declare tool names (e.g. `runtime: ["gcc"]`) with `env: { PATH: "/usr/bin" }`; host compiler bytes are not fingerprinted unless staged as explicit file inputs.
