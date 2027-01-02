load("defs.weld", blood)

blood.bootstrap_tool(
    name: "bootstrap",
    script: "bootstrap.py",
    manifests: "//third_party/blood:manifests",
    python: select({
        "@weld//os:windows": read_config("blood", "python", "python"),
        "DEFAULT": read_config("blood", "python", "python3"),
    }),
)
