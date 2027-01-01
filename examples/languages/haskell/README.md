# Haskell example

Native Weldlang rules in `//rules:haskell.weld` compile offline Haskell
libraries, binaries, and tests with GHC, `ghc-pkg`, and `ar`. Each library
outputs a relocatable static archive and `${pkgroot}`-based package database,
tracking explicit `srcs` and `deps` (`-hide-all-packages`, `-no-user-package-db`,
and `-package-env -`).

`BUILD.example` is kept without a checked-in `BUILD` so `//...` builds do not
require GHC. Copy it to `BUILD` in a checkout (or scratch copy) with GHC
installed under `/usr/bin` and `/var/lib/ghc`:

```sh
cp examples/languages/haskell/BUILD.example examples/languages/haskell/BUILD
weld build //examples/languages/haskell:app
weld run //examples/languages/haskell:app
weld test //examples/languages/haskell:greeting_test
```

Pass `tc: ":ghc"` (from `haskell.toolchain`, which configures `ghc`, `ghc_pkg`,
`ar`, `path`, and default `flags`) or omit `tc` to use defaults. Extra GHC boot
packages passed via `-package <name>` or `-package-id <id>` in `flags` are
recorded in each library's package `depends`.
