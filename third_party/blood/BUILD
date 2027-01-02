// Single declarative catalog of Weld's pinned Blood package dependencies.
load("//rules/blood:defs.weld", blood)

const DIFF_CALLBACKS = [
    "blood_diff_abi_version",
    "blood_diff_lines",
    "blood_diff_patch",
    "blood_diff_unified",
    "blood_differ_free",
    "blood_differ_lines",
    "blood_differ_new",
    "blood_differ_unified",
    "blood_edit_find",
    "blood_edit_replace",
]

blood.locked_manifest(
    name: "manifests",
    pkg_name: "weld",
    entry: "weld.main",
    ffi_symbols: ["weld_sandbox_probe", "weld_sandbox_run", "weld_sandbox_take", "weld_sandbox_free"],
    ffi_linux_c_sources: ["src/exec/sandbox_linux.c"],
    url: "https://github.com/anomalyco/blood.git",
    version: "0.1.0",
    ref: "refs/tags/v0.0.22",
    commit: "0d07ddcf89721ce27cff19f8a346029fc0f28937",
    packages: [
        blood.pkg(name: "bsqlite", hash: "blake3:d9664b3cf23238c2b819a8b9f39324137f4204a72578e28e9c3a67285454ae14", caps: ["Clock", "Fs", "Stdio"]),
        blood.pkg(name: "watch", hash: "blake3:2856a72989535c6f96e0cd200a8f0d6d89eac68aa585d8e75c7527e7003f3449", deps: ["walk"], caps: ["Clock", "Env", "Fs"], allow_ffi: true),
        blood.pkg(name: "walk", hash: "blake3:14ec80639c2090879535b767baa20d2f0edaffce7158dc5f09e23c4c4adf6c3e", caps: ["Env", "Fs"], allow_ffi: true),
        blood.pkg(name: "git", hash: "blake3:fe40ffdf3d239788d058cf45be46047ad8c4d9745528ce57dfc03a0837566be5", deps: ["diff", "walk"], caps: ["Env", "Fs"]),
        blood.pkg(name: "diff", hash: "blake3:87cbf798c8b66683df05f2beb3fbdf5af171364860f054f1c29c2f641bb5ae97", allow_ffi: true, allow_callbacks: DIFF_CALLBACKS, direct: false),
        blood.pkg(name: "tar", hash: "blake3:0793dff2a856bc2dfbad3e01cb8819d193375964300d2e648b3b76d31800b588"),
        blood.pkg(name: "zip", hash: "blake3:951c1133ef0bbb5eb0bc53469f510a1b6b005c0ef0e2cbe7f255a96318cc5caa"),
        blood.pkg(name: "xz", hash: "blake3:9328ffaf78ee753e183ec47264e797011f53cbed82fa166dbf80772772292af4"),
        blood.pkg(name: "http", hash: "blake3:8d0f58c94baea36e66b64c931426f3673f28a199db947d452310556f4c67a2ed", deps: ["schedule", "tls", "tls.io"], caps: ["Clock", "Fs", "Net", "Process", "Random", "Scheduler"]),
        blood.pkg(name: "schedule", hash: "blake3:be58b0059f69df33adeb0fc3751e03c27b0e687d43dd29049095d7ae8fe3979d", caps: ["Clock"], direct: false),
        blood.pkg(name: "tls", hash: "blake3:db457f8da8459849adaf68b9cf0b01a1ccba421094795c0dd6b8e22b614e0be9", caps: ["Fs"]),
        blood.pkg(name: "tls.io", hash: "blake3:5b889cde0120ac9d0461bdd60bffd7ac3787cf22d3fb78521d266d775a959403", path: "pkg/tls/io", deps: ["tls"], caps: ["Fs", "Net"], direct: false),
        blood.pkg(name: "grpc", hash: "blake3:d22707bcd7fcc40d7647118e320a12d2faf938f6681f90aba885fdcf954ad72d", deps: ["http", "proto"], caps: ["Clock", "Fs", "Net", "Process", "Random", "Scheduler"]),
        blood.pkg(name: "proto", hash: "blake3:dfb959e8c8c49993b2bed696ea277723ee2680dcf99e37c8852206644191d219"),
        blood.pkg(name: "verify", hash: "blake3:dc40d281d9ab28f910596b38fd177a0c8042bfa2a74fbcf88ef51d1455dc1e67", test_only: true),
    ],
    grants: [
        blood.grant(via: ["http", "schedule"], caps: ["Clock"]),
        blood.grant(via: ["http", "tls.io"], caps: ["Fs", "Net"]),
        blood.grant(via: ["git", "diff"], allow_ffi: true, allow_callbacks: DIFF_CALLBACKS),
    ],
)
