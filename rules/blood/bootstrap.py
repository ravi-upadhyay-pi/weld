"""Stage the pinned Blood toolchain and locked packages without mutating the repo."""

import argparse
import hashlib
import os
from pathlib import Path
import platform
import re
import shutil
import subprocess
import tarfile
import tempfile
import time
import urllib.error
import urllib.request
import zipfile

BLOOD_VERSION = "0.0.22"
RELEASE_ARCHIVES = {
    ("Linux", "x86_64"): (
        f"blood-{BLOOD_VERSION}-linux-x86_64.tar.gz",
        "f2189452575967f00d754e8a9c67dc6a915f9d8e8110b65514dcf52547e20b7b",
    ),
    ("Linux", "aarch64"): (
        f"blood-{BLOOD_VERSION}-linux-arm64.tar.gz",
        "2a40114ff137097ea3910351f8859762712af567d5d4387ccf92ed15071da468",
    ),
    ("Darwin", "arm64"): (
        f"blood-{BLOOD_VERSION}-macos-arm64.tar.gz",
        "c25990eff1787df0a1be04a66173f5f46c32d0c9c90766ec3b28a70d6f17d5c4",
    ),
    ("Windows", "AMD64"): (
        f"blood-{BLOOD_VERSION}-windows-x86_64.zip",
        "52292dd17861f8f33edab7b8f395e52487d184c5da01c6e2392d2cb2132cfbff",
    ),
}


def parse_lock(lock_path: Path) -> list[tuple[str, str, str]]:
    text = lock_path.read_text(encoding="utf-8")
    deps = []
    for block in text.split("LockedDep {")[1:]:
        name = re.search(r'name:\s*"([^"]+)"', block)
        digest = re.search(r'hash:\s*"blake3:([0-9a-f]{64})"', block)
        rel_path = re.search(r'path:\s*"([^"]+)"', block)
        if not name or not digest or not rel_path:
            raise ValueError(f"incomplete LockedDep entry in {lock_path}")
        deps.append((name.group(1), digest.group(1), rel_path.group(1)))
    if not deps:
        raise ValueError(f"no LockedDep entries found in {lock_path}")
    return deps


def verify_sha256(path: Path, expected: str) -> None:
    with path.open("rb") as f:
        actual = hashlib.file_digest(f, "sha256").hexdigest()
    if actual != expected:
        raise ValueError(f"sha256 mismatch for {path.name}: expected {expected}, got {actual}")


def link_or_copy(src: str | os.PathLike[str], dst: str | os.PathLike[str]) -> str | os.PathLike[str]:
    try:
        os.link(src, dst)
        return dst
    except OSError:
        return shutil.copy2(src, dst)


def find_toolchain_files(root: Path) -> tuple[Path, Path]:
    exe = "blood.exe" if platform.system() == "Windows" else "blood"
    compilers = [p for p in (root / exe, root / "bin" / exe) if p.is_file()]
    stds = [p for p in (root / "std-store", root / "share" / "blood" / "std-store") if p.is_dir()]
    if compilers and stds:
        return compilers[0], stds[0]
    raise FileNotFoundError(f"expected {exe} (or bin/{exe}) and std-store (or share/blood/std-store) under {root}")


def download_toolchain(dest: Path) -> tuple[Path, Path]:
    system = platform.system()
    machine = platform.machine()
    key = (system, machine)
    if key not in RELEASE_ARCHIVES:
        raise ValueError(f"no pinned Blood {BLOOD_VERSION} archive for {system} {machine}")
    archive_name, expected_sha = RELEASE_ARCHIVES[key]
    url = f"https://github.com/anomalyco/blood/releases/download/v{BLOOD_VERSION}/{archive_name}"
    with tempfile.TemporaryDirectory() as tmp:
        archive = Path(tmp) / archive_name
        for attempt in range(1, 4):
            try:
                urllib.request.urlretrieve(url, archive)
                break
            except urllib.error.URLError:
                if attempt == 3:
                    raise
                time.sleep(attempt)
        verify_sha256(archive, expected_sha)
        extract_dir = Path(tmp) / "unpacked"
        extract_dir.mkdir()
        if archive_name.endswith(".zip"):
            with zipfile.ZipFile(archive) as zf:
                zf.extractall(extract_dir)
        else:
            with tarfile.open(archive, "r:gz") as tf:
                tf.extractall(extract_dir)
        compiler, std = find_toolchain_files(extract_dir)
        return stage_toolchain(compiler, std, dest)


def stage_toolchain(compiler: Path, std: Path, dest: Path) -> tuple[Path, Path]:
    exe = "blood.exe" if platform.system() == "Windows" else "blood"
    dest.mkdir(parents=True, exist_ok=True)
    out_compiler = dest / exe
    out_std = dest / "std-store"
    if platform.system() != "Windows" and (compiler.stat().st_mode & 0o777) != 0o755:
        shutil.copy2(compiler, out_compiler)
        out_compiler.chmod(0o755)
    else:
        link_or_copy(compiler, out_compiler)
    # Windows zip layouts place blood.exe and any sibling DLLs inside bin/.
    if compiler.parent.name == "bin":
        for entry in compiler.parent.iterdir():
            if entry.is_file() and entry.suffix.lower() == ".dll":
                link_or_copy(entry, dest / entry.name)
    shutil.copytree(std, out_std, copy_function=link_or_copy)
    return out_compiler, out_std


def fetch_packages(compiler: Path, package_path: Path, lock_path: Path, cache_dir: Path) -> None:
    cache_dir.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory() as tmp:
        proj = Path(tmp)
        shutil.copy2(package_path, proj / "package.blood")
        shutil.copy2(lock_path, proj / "package.lock")
        env = os.environ.copy()
        env["BLOOD_PKG_CACHE"] = str(cache_dir)
        subprocess.run([str(compiler), "pkg", "fetch"], cwd=proj, env=env, check=True)


def stage_packages(deps: list[tuple[str, str, str]], cache_dir: Path, out_dir: Path) -> None:
    for name, digest, rel_path in deps:
        src = cache_dir / digest
        if not src.is_dir():
            raise FileNotFoundError(f"missing cached package '{name}' ({digest}) in {cache_dir}")
        dst = out_dir / rel_path
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copytree(src, dst, copy_function=link_or_copy)


def replace_dir(staged: Path, out_dir: Path) -> None:
    out_dir.parent.mkdir(parents=True, exist_ok=True)
    if out_dir.exists():
        shutil.rmtree(out_dir)
    staged.replace(out_dir)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--package", required=True, type=Path, help="Generated package.blood path")
    parser.add_argument("--lock", required=True, type=Path, help="Generated package.lock path")
    parser.add_argument("--out", default=".blood/bootstrap", type=Path, help="Output bootstrap directory")
    parser.add_argument("--toolchain", type=Path, help="Existing local Blood toolchain directory")
    parser.add_argument("--pkg-cache", type=Path, help="Existing local Blood package cache directory")
    parser.add_argument("--fetch", action="store_true", help="Download pinned Blood release and run `blood pkg fetch`")
    args = parser.parse_args()
    if args.fetch and (args.toolchain or args.pkg_cache):
        parser.error("--fetch cannot be combined with --toolchain or --pkg-cache")
    if not args.fetch and (not args.toolchain or not args.pkg_cache):
        parser.error("pass --fetch, or pass both --toolchain and --pkg-cache")
    deps = parse_lock(args.lock)
    out_dir = args.out.resolve()
    out_dir.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=out_dir.parent) as tmp:
        staged = Path(tmp) / "bootstrap"
        tc_dir = staged / "toolchain"
        if args.fetch:
            compiler, _ = download_toolchain(tc_dir)
            cache_dir = Path(tmp) / "pkg-cache"
            fetch_packages(compiler, args.package, args.lock, cache_dir)
        else:
            compiler, std = find_toolchain_files(args.toolchain.resolve())
            stage_toolchain(compiler, std, tc_dir)
            cache_dir = args.pkg_cache.resolve()
        stage_packages(deps, cache_dir, staged)
        replace_dir(staged, out_dir)
    print(f"staged Blood {BLOOD_VERSION} and {len(deps)} packages into {out_dir}")


if __name__ == "__main__":
    main()
