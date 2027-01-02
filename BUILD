repo(name: "weld")

load("//rules/blood:defs.weld", blood)

blood.toolchain(
    name: "blood",
    compiler: select({
        "@weld//os:windows": ".blood/bootstrap/toolchain/blood.exe",
        "DEFAULT": ".blood/bootstrap/toolchain/blood",
    }),
    std: ".blood/bootstrap/toolchain/std-store",
    cc: read_config("blood", "cc", ""),
    path: read_config("blood", "path", "/usr/bin:/bin"),
    runtime: select({
        "@weld//os:windows": [],
        "DEFAULT": ["clang", "gcc", "shell"],
    }),
    is_windows: select({
        "@weld//os:windows": true,
        "DEFAULT": false,
    }),
    python: select({
        "@weld//os:windows": read_config("blood", "python", "python"),
        "DEFAULT": read_config("blood", "python", "python3"),
    }),
    lib: select({
        "@weld//os:windows": read_config("blood", "lib", ""),
        "DEFAULT": "",
    }),
    include: select({
        "@weld//os:windows": read_config("blood", "include", ""),
        "DEFAULT": "",
    }),
    system_root: select({
        "@weld//os:windows": read_config("blood", "system_root", ""),
        "DEFAULT": "",
    }),
)

alias(name: "blood_manifests", actual: "//third_party/blood:manifests")

blood.binary(
    name: "weld",
    toolchain: ":blood",
    manifests: ":blood_manifests",
    deps_dir: ".blood/bootstrap",
    srcs: ["src"],
)

blood.binary(
    name: "weld_release",
    toolchain: ":blood",
    manifests: ":blood_manifests",
    deps_dir: ".blood/bootstrap",
    srcs: ["src"],
    release: true,
)

blood.check(
    name: "check",
    toolchain: ":blood",
    manifests: ":blood_manifests",
    deps_dir: ".blood/bootstrap",
    srcs: ["src"],
    targets: ["src"],
)

blood.lint(
    name: "lint",
    toolchain: ":blood",
    manifests: ":blood_manifests",
    deps_dir: ".blood/bootstrap",
    srcs: ["src"],
    targets: ["src"],
)

blood.test(
    name: "test",
    toolchain: ":blood",
    manifests: ":blood_manifests",
    deps_dir: ".blood/bootstrap",
    srcs: ["src"],
    engine: "native",
    targets: ["src"],
)

blood.test(
    name: "test_windows",
    toolchain: ":blood",
    manifests: ":blood_manifests",
    deps_dir: ".blood/bootstrap",
    srcs: ["src"],
    engine: "native",
    targets: [
        "src/cli/args_tests.blood",
        "src/lang",
        "src/model",
        "src/engine/plan_tests.blood",
        "src/engine/query_tests.blood",
    ],
)
