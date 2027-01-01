# Word catalog

From the Weld repository root, stage an installed Blood 0.0.22 toolchain once.
The compiler and its adjacent standard library are build inputs; the host must
also provide Clang 16+ and a linker on the search path in `blood.weld`.

```sh
mkdir -p .blood/toolchain
cp -R "$HOME/.blood/default/blood" "$HOME/.blood/default/std-store" .blood/toolchain/
weld build //examples/catalog:index --show-outputs
weld test //examples/catalog:check
```

`index` passes each matching `*.words` file as a separate argument to the Blood
program. It sorts the lines, keeps one copy of each word, and writes `index.txt`.
`check` compares that output with `expected.txt`, ignoring CRLF differences.
Add a word to `garden.words` and rerun the test to see the mismatch.
