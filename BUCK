_DEPS = [
    "third_party//rust/anyhow/1.0.105:anyhow",
    "third_party//rust/clap/4.6.10:clap",
    "third_party//rust/rusqlite/0.40.2:rusqlite",
    "third_party//rust/serde/1.0.230:serde",
    "third_party//rust/serde_json/1.0.157:serde_json",
    "third_party//rust/sha2/0.11.3:sha2",
    "third_party//rust/starlark/0.14.3:starlark",
    "third_party//rust/tempfile/3.27.0:tempfile",
]

rust_binary(
    name = "weld",
    srcs = glob(["src/**/*.rs"]),
    crate_root = "src/main.rs",
    edition = "2024",
    visibility = ["PUBLIC"],
    deps = _DEPS,
)

rust_test(
    name = "weld_test",
    srcs = glob([
        "src/**/*.rs",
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
    deps = ["third_party//rust/serde_json/1.0.157:serde_json"],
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
        "third_party//rust/serde_json/1.0.157:serde_json",
        "third_party//rust/tempfile/3.27.0:tempfile",
    ],
)
