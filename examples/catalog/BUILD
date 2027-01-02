load("//rules/blood:defs.weld", blood)
load("catalog.weld", catalog)

blood.binary(
    name: "catalog_tool",
    toolchain: "//:blood",
    cwd: "examples/catalog",
    srcs: ["package.blood", "src/main.blood"],
)

catalog.index(name: "index", tool: ":catalog_tool", srcs: glob(["*.words"]))
catalog.check(name: "check", tool: ":catalog_tool", actual: ":index", expected: "expected.txt")
