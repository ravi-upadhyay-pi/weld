# Rust crates without Cargo in the build

`catalog/Cargo.toml` names only `itertools`. The generated catalog also pins
`either`, its transitive dependency. `words` imports `itertools` and `hello`
depends only on `words`. Weld runs `rustc` once per crate, supplying direct
`--extern` edges and staging the transitive rlibs for linking.

## Try it

Use a disposable directory outside the Weld checkout. From the checkout root:

```sh
weld_root=$PWD
project=$(mktemp -d)
mkdir "$project/src"
cat > "$project/src/words.rs" <<'EOF'
use itertools::Itertools;
pub fn unique(words: &[&str]) -> String {
    words.iter().unique().join(", ")
}
EOF
cat > "$project/src/main.rs" <<'EOF'
fn main() { println!("{}", words::unique(&["hello", "hello", "Weld"])); }
EOF
cp examples/languages/rust/BUILD.example "$project/BUILD"
mkdir "$project/catalog"
cp examples/languages/rust/catalog/Cargo.toml "$project/catalog/"
cp examples/languages/rust/catalog/BUILD.example "$project/catalog/BUILD"
cd "$project"
printf 'local_repo(name: "weld_rules", path: "%s")\n' "$weld_root" > .weld.local
mkdir -p toolchain/bin
cp "$(rustc --print sysroot)/bin/rustc" toolchain/bin/
cp -R "$(rustc --print sysroot)/lib" toolchain/
weld run @weld_rules//rules/rust:sync -- catalog
weld run @weld_rules//rules/rust:sync -- catalog --check
weld run //:hello                    # hello, Weld
weld --offline run //:hello          # reuse verified crate archives
```

The `rust.toolchain` target stages the real compiler (not the rustup shim)
and adjacent `lib` tree. By default it lets `rustc` invoke `cc` (using its
bundled `rust-lld` on supported Linux `x86_64` toolchains); pass `use_lld: false`
to pin `/usr/bin/gcc`, or set `linker`, `opt_level` (also configurable via
`rust.opt_level`), `codegen_units`, `strip`, and `flags`. `rlib` compiles omit
the linker and `gcc` runtime. Production repositories should supply those files
from a pinned toolchain.

## Update and consume

* Edit only `[dependencies]` in the catalog manifest. Use crates.io versions,
  `features` and `default-features`. Sync requires Python 3.11+, Cargo and rustc.
  `CARGO_NET_OFFLINE=true` restricts resolution to Cargo's local cache.
* Sync reuses and persists `catalog/Cargo.lock`, resolves `cargo metadata`
  across all five supported platforms with `--filter-platform` (emitting
  `select(...)` and `target_compatible_with` only where platforms differ), and
  reads archive SHA-256 values from `Cargo.lock`. Review and commit both
  `catalog/Cargo.lock` and `catalog/BUILD`. `--check` runs with `--locked`
  without writing; pass `--update` to refresh compatible versions. Direct
  dependencies get `PUBLIC` visibility and transitive-only crates get `PRIVATE`.
  A single version (or direct dep) gets `:name`; multiple transitive versions
  get `:name@version` labels.
* The first ordinary build fetches pinned crate archives into Weld's own cache.
  It does not run Cargo, read Cargo.toml or use Cargo's cache. `--offline` fails
  if a required blob is absent.
* For a shared catalog, move `catalog/` unchanged into a separate Weld repository
  and use `@third_party//catalog:itertools` instead of `//catalog:itertools`.
  Make `@weld_rules` available there and register the Rust toolchain in the consuming
  repository. The catalog's internal edges remain package-relative.

This subset supports Rust libraries, renamed transitive imports and Linux
host proc macros. Sync selects Cargo resolver 1 to unify features across host
macros and libraries in a single native graph. Non-registry sources and cross
compilation are unsupported. The compiler receives crate name, package name
and version fields, not Cargo's full environment. Local target names must be
valid Rust crate names unless you specify `crate`. Declare extra files in `srcs`.

For crates with build scripts, set `driver_src` on `rust.toolchain` to the
standalone Rust driver in the third-party repository (`rust_rules/rust_driver.rs`).
The toolchain bootstraps that driver and probes rustc's cfg. Weld compiles each
script with its own build dependencies, runs it in the extracted source tree,
and stages the generated files and Cargo directives for later compiler actions.
Scripts and proc macros execute code from the selected crates; review updates
before building. A merged compiler/standard library tree can be passed as
`sysroot: ":sysroot"` instead of `compiler` and `lib`.

From the Weld checkout, run `python3 -B rules/rust/test_sync.py` for offline tests.
