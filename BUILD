load("@third_party//rust_rules:defs.bzl", "rust_binary", "rust_test")

_DEPS = [
    "@third_party//rust/allocative/0.3.7:allocative",
    "@third_party//rust/anyhow/1.0.105:anyhow",
    "@third_party//rust/base64/0.23.1:base64",
    "@third_party//rust/clap/4.6.10:clap",
    "@third_party//rust/dashmap/6.2.1:dashmap",
    "@third_party//rust/flate2/1.1.11:flate2",
    "@third_party//rust/libc/0.2.192:libc",
    "@third_party//rust/parking_lot/0.12.5:parking_lot",
    "@third_party//rust/postcard/1.2.0:postcard",
    "@third_party//rust/rusqlite/0.40.2:rusqlite",
    "@third_party//rust/serde/1.0.230:serde",
    "@third_party//rust/serde_json/1.0.157:serde_json",
    "@third_party//rust/sha2/0.11.3:sha2",
    "@third_party//rust/starlark/0.14.3:starlark",
    "@third_party//rust/tar/0.4.47:tar",
    "@third_party//rust/tempfile/3.27.0:tempfile",
    "@third_party//rust/url/2.5.9:url",
]

rust_binary(
    name = "weld",
    srcs = glob(["src/**/*.rs", "src/starlark/prelude.bzl"]),
    crate_root = "src/main.rs",
    edition = "2024",
    rustc_flags = ["-C", "opt-level=3"],
    visibility = ["PUBLIC"],
    deps = _DEPS,
)

rust_test(
    name = "weld_test",
    srcs = glob([
        "src/**/*.rs",
        "src/starlark/prelude.bzl",
        "tests/unit_*.rs",
    ]),
    crate_root = "src/main.rs",
    edition = "2024",
    deps = _DEPS,
)

rust_binary(
    name = "fixture_tool",
    srcs = ["tests/fixture_tool.rs"],
    crate_root = "tests/fixture_tool.rs",
    edition = "2024",
    visibility = [],
    deps = ["@third_party//rust/serde_json/1.0.157:serde_json"],
)

rust_test(
    name = "cli_integration_test",
    srcs = ["tests/cli_integration.rs"],
    crate_root = "tests/cli_integration.rs",
    edition = "2024",
    env = {
        "WELD_BIN": "$(location :weld)",
        "WELD_FIXTURE": "$(location :fixture_tool)",
    },
    deps = [
        "@third_party//rust/serde_json/1.0.157:serde_json",
        "@third_party//rust/tempfile/3.27.0:tempfile",
    ],
)
