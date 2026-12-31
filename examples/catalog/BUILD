load(":catalog.bzl", "catalog")

catalog(
    name = "index",
    srcs = glob(["*.words"]),
)

test_rule(
    name = "check",
    tool = "/usr/bin/cmp",
    args = ["$(location :index)", "$(location expected.txt)"],
    srcs = ["expected.txt"],
    deps = [":index"],
)
