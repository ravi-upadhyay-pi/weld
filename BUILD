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

const WELD_MODULES = [
    "cache",
    "changes",
    "cli",
    "daemon",
    "engine",
    "exec",
    "install",
    "lang",
    "model",
    "repo",
    "store",
    "ws",
]

const WELD_ROOT_FILES = ["error.blood", "main.blood", "session_tests.blood"]

const WELD_SRC_GROUPS = ["//$m:srcs" for m in WELD_MODULES]

const WELD_TARGETS = WELD_ROOT_FILES + WELD_MODULES

blood.binary(
    name: "weld",
    toolchain: ":blood",
    manifests: ":blood_manifests",
    deps_dir: ".blood/bootstrap",
    srcs: WELD_ROOT_FILES,
    src_groups: WELD_SRC_GROUPS,
)

blood.binary(
    name: "weld_release",
    toolchain: ":blood",
    manifests: ":blood_manifests",
    deps_dir: ".blood/bootstrap",
    srcs: WELD_ROOT_FILES,
    src_groups: WELD_SRC_GROUPS,
    release: true,
)

blood.check(
    name: "check",
    toolchain: ":blood",
    manifests: ":blood_manifests",
    deps_dir: ".blood/bootstrap",
    srcs: WELD_ROOT_FILES,
    src_groups: WELD_SRC_GROUPS,
    targets: WELD_TARGETS,
)

blood.lint(
    name: "lint",
    toolchain: ":blood",
    manifests: ":blood_manifests",
    deps_dir: ".blood/bootstrap",
    srcs: WELD_ROOT_FILES,
    src_groups: WELD_SRC_GROUPS,
    targets: WELD_TARGETS,
)

blood.test(
    name: "test",
    toolchain: ":blood",
    manifests: ":blood_manifests",
    deps_dir: ".blood/bootstrap",
    srcs: WELD_ROOT_FILES,
    src_groups: WELD_SRC_GROUPS,
    engine: "native",
    targets: WELD_TARGETS,
)

blood.test(
    name: "test_windows",
    toolchain: ":blood",
    manifests: ":blood_manifests",
    deps_dir: ".blood/bootstrap",
    srcs: WELD_ROOT_FILES,
    src_groups: WELD_SRC_GROUPS,
    engine: "native",
    targets: [
        "cli/args_tests.blood",
        "lang",
        "model",
        "engine/plan_tests.blood",
        "engine/query_tests.blood",
    ],
)
