"""Generate a deterministic, deduplicated index from several word lists."""

def catalog(name, srcs):
    genrule(
        name = name,
        srcs = srcs,
        outs = ["index.txt"],
        cmd = ["/usr/bin/sort", "-u", "-o", "$(OUT index.txt)", "$(SRCS)"],
        env = {"LC_ALL": "C"},
    )
