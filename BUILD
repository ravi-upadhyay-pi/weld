repo(name: "weld")

load("blood.weld", blood)

blood.toolchain(
    name: "blood",
    compiler: ".blood/toolchain/blood",
    std: ".blood/toolchain/std-store",
)

blood.binary(
    name: "weld",
    toolchain: ":blood",
    cwd: ".",
    srcs: ["package.blood", "package.lock", ".blood/pkgs", "src"] + glob([
        ".blood/pkg-cache/.git-*",
        ".blood/pkg-cache/.tag-*",
        ".blood/pkg-cache/.ws-*",
    ]),
)
