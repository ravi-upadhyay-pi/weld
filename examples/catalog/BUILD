load("@third_party//rust_rules:defs.bzl", "rust_binary")
load(":catalog.bzl", "catalog")

rust_binary(
    name = "catalog_tool",
    srcs = ["catalog_tool.rs"],
    crate_root = "catalog_tool.rs",
    edition = "2024",
)

catalog(
    name = "index",
    srcs = glob(["*.words"]),
)

test_rule(
    name = "check",
    cmd = ["$(exe :catalog_tool)", "check", "$(location :index)", "$(location expected.txt)"],
    srcs = ["expected.txt"],
    deps = [":index"],
    tools = [":catalog_tool"],
)
