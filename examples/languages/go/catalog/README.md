# Go module catalog example

Text-only catalog fixture (`go.mod`, `go.sum`, `BUILD.example`) exercising
uppercase module path escaping (`example.com/MyDep` -> `!my!dep`) and an
explicit transitive dependency (`example.com/MyDep` -> `example.com/sub`).

No binary `.zip` fixtures or `BUILD` file are checked in: `file:///` proxy
URLs are machine-local, repository-wide `//...` builds do not assume Go is
installed, and `rules/go/sync_test.py` synthesizes the deterministic offline
proxy from plain-text Go source literals and verifies `BUILD.example` matches.

## Offline fixture verification

Run the unit and offline integration tests (no network required):

```sh
python3 -B rules/go/sync_test.py -v
```

## Outbound demo (`https://proxy.golang.org`)

From another repository referencing Weld, `@weld` target labels are currently
reserved for platform constraints in Weld core. Configure a non-`weld` alias in
your repo root `BUILD` and load the rules with that alias:

```text
repo(name: "demo")
local_repo(name: "weld_rules", path: "/path/to/weld")
load("@weld_rules//rules/go:defs.weld", go)

go.toolchain(name: "go", goroot_dir: "/usr/lib/go")

go.binary(
    name: "hello",
    go_mod: "go.mod",
    go_sum: "go.sum",
    srcs: ["main.go"],
    deps: ["//third_party/go:rsc.io_quote"],
    tc: ":go",
)
```

Initialize a tiny app using `rsc.io/quote`, generate `third_party/go/BUILD`
from `https://proxy.golang.org` (the default `--proxy`), and build offline from
Weld's cache:

```sh
mkdir -p third_party/go
cat > main.go <<'EOF'
package main

import (
    "fmt"
    "rsc.io/quote"
)

func main() {
    fmt.Println(quote.Go())
}
EOF
go mod init example.com/demo
go get rsc.io/quote
go mod tidy
cp go.mod go.sum third_party/go/
weld run @weld_rules//rules/go:sync -- --proxy https://proxy.golang.org third_party/go
weld run @weld_rules//rules/go:sync -- --proxy https://proxy.golang.org --check third_party/go
weld build //:hello
weld run //:hello
weld --offline build //:hello
```

Note: inside the Weld repository itself, run `weld run //rules/go:sync -- <catalog-dir>`.
The outbound demo requires network access to `https://proxy.golang.org` during
`go get`/`sync` and the initial `weld build`.
