"""Generate a deterministic, deduplicated index from several word lists."""

def catalog(name, srcs):
    genrule(
        name = name,
        srcs = srcs,
        tools = ["//examples/catalog:catalog_tool"],
        outs = ["index.txt"],
        cmd = ["$(exe //examples/catalog:catalog_tool)", "index", "$(OUT index.txt)", "$(SRCS)"],
    )
