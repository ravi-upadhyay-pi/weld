repo("windows_smoke")

rule executable(src: File) {
    let bin = ctx.actions.copy(src: src, out: "tool.exe", executable: true)
    return [DefaultInfo { outputs: [bin] }, RunInfo { args: [bin] }]
}

executable(name: "tool", src: "input.exe")
test(name: "version", cmd: ["$(exe :tool)", "--version"])

rule version(src: File) {
    return [RunInfo { args: [src, "--version"] }]
}

version(name: "version_tool", src: "input.exe")
