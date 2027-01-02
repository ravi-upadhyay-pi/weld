# Go offline module example

This directory contains `BUILD.example` instead of `BUILD` so repository-wide
`//...` commands do not assume Go is installed.

To run it in a temporary copy of this repository (or a workspace root with
`repo(name: "weld")` and `rules/go/defs.weld`), copy `BUILD.example` to `BUILD`:

```sh
cp examples/languages/go/BUILD.example examples/languages/go/BUILD
weld build //examples/languages/go:hello --show-outputs
weld run //examples/languages/go:hello
weld test //examples/languages/go:greet_test
```

## Hosted Ubuntu CI

Install Go (Ubuntu 24.04 provides Go 1.22 at `/usr/lib/go`, matching `go.mod`):

```sh
sudo apt-get update && sudo apt-get install -y golang-go
cp examples/languages/go/BUILD.example examples/languages/go/BUILD
weld --no-daemon --sandbox auto build //examples/languages/go:hello
weld --no-daemon --sandbox auto run //examples/languages/go:hello
weld --no-daemon --sandbox auto test //examples/languages/go:greet_test
```

## Notes

- Uses Weld's fixed `runtime: ["go"]` profile (plus `"gcc"` when
  `go.toolchain(cgo: true)`) and per-action `$(scratch)` directories with
  `GOTOOLCHAIN=local`, `GOPROXY=off`, `GOSUMDB=off`, and `GO111MODULE=on`.
- On Debian/Ubuntu, `/usr/bin/go` is a symlink to `/usr/lib/go-*/bin/go`;
  `bwrap` mounts it as a regular file, so pass `goroot_dir: "/usr/lib/go"` (or
  `"/usr/local/go"` for tarball installs) when using a host Go binary under
  strict sandboxing.
- To hash the compiler bytes directly, pass staged `go` and `goroot` `File`
  inputs to `go.toolchain(name: "go", go: ..., goroot: ...)`. Without staged
  files, the host Go toolchain is mounted read-only and not hashed.
- External module downloads are disabled; all dependencies must be declared
  via `srcs`, `deps`, `go_mod`, and optional `go_sum`.
