# Java and Kotlin/JVM example

This directory uses `BUILD.example` instead of `BUILD` so `weld build //...`
does not require `javac` or `kotlinc` on every host.

## Run locally

Stage a JDK and Kotlin compiler under `examples/languages/jvm/toolchain/`
(`toolchain/jdk` and `toolchain/kotlinc`), then copy `BUILD.example` to `BUILD`:

```sh
cp examples/languages/jvm/BUILD.example examples/languages/jvm/BUILD
weld --sandbox strict build //examples/languages/jvm:hello //examples/languages/jvm:hello_kt
weld --sandbox strict run //examples/languages/jvm:hello -- Weld
weld --sandbox strict run //examples/languages/jvm:hello_kt -- Weld
weld --sandbox strict test //examples/languages/jvm:greeter_test //examples/languages/jvm:format_test
```

Without staging `toolchain/`, omit `tc: ":jdk"` to use system tools via
`runtime: ["jvm"]`, or inspect the action graph with `aquery`:

```sh
weld aquery 'deps(//examples/languages/jvm:format_test)'
```

## Toolchains

`BUILD.example` defines a `jvm.toolchain` target pointing at
`toolchain/jdk` and `toolchain/kotlinc`:

- `javac`, `jar`, and `java` run with `runtime: []` (only declared inputs and
  shared libraries are visible under strict sandboxing). `jar` passes
  `--date=2000-01-01T00:00:00Z` (JDK 17+) for deterministic archives.
- `kotlinc_home` runs `java -jar kotlinc/lib/kotlin-compiler.jar` directly (no
  shell wrapper) and auto-adds `lib/kotlin-stdlib.jar` to `JvmInfo.classpath`.
  Pure-Java actions and `RunInfo.hidden` do not stage `kotlinc_home`.

Without `tc`, rules invoke system `javac`, `jar`, `java` (`runtime: ["jvm"]`)
and host `kotlinc` (`runtime: ["jvm", "shell"]`, passing `-include-runtime`
when `kotlin_stdlib` is unset).

To register a toolchain globally instead of passing `tc: ":jdk"`, add it to
`repo(toolchains: [...])` and pass `tc: toolchain_dep("jvm")`.

Test targets run `java -ea` against `main_class` so Java assertions fail the
test without external test-runner jars. Binary and test targets expose typed
argv directly through `RunInfo` (using `cmd_args` for `-cp`) with no shell
launcher wrapper.
