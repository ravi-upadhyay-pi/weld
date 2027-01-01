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

By default, rules in `//rules:jvm.weld` declare `runtime: ["jvm"]` and invoke
`javac`, `jar`, `java`, and `kotlinc` from `/usr/bin` with `HOME="$(scratch)"`.

To use a staged JDK and Kotlin compiler directory (no shell wrapper needed;
runs `java -jar kotlinc/lib/kotlin-compiler.jar` directly and automatically
picks up `lib/kotlin-stdlib.jar`), define a `jvm.toolchain` target and pass it
via `tc` (or register it with `repo(toolchains: [":jdk"])` and use
`tc: toolchain_dep("jvm")`):

```weld
load("//rules:jvm.weld", jvm)

jvm.toolchain(
    name: "jdk",
    jdk: "toolchain/jdk",
    kotlinc_home: "toolchain/kotlinc",
)

jvm.java_library(
    name: "greeter",
    srcs: ["src/main/java/example/Greeter.java"],
    tc: ":jdk",
)
```

When `jdk` is staged, actions run with `runtime: []` (only declared inputs and
shared libraries are visible under strict sandboxing).

Test targets run `java -ea` against `main_class` so Java assertions fail the
test without external test-runner jars.
