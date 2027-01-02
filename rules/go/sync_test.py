#!/usr/bin/env python3
"""Unit and offline integration tests for rules/go/sync.py."""

from __future__ import annotations

import io
import json
import os
import pathlib
import subprocess
import sys
import tempfile
import unittest
import zipfile

REPO_ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO_ROOT / "rules" / "go"))
import sync  # noqa: E402

CATALOG_DIR = REPO_ROOT / "examples" / "languages" / "go" / "catalog"
FIXTURE_MODULES = [
    (
        "example.com/sub",
        "v1.0.0",
        {
            "go.mod": b"module example.com/sub\n\ngo 1.22\n",
            "sub.go": b'package sub\n\nfunc Tag() string { return "sub-v1" }\n',
        },
    ),
    (
        "example.com/MyDep",
        "v1.2.3",
        {
            "go.mod": b"module example.com/MyDep\n\ngo 1.22\n\nrequire example.com/sub v1.0.0\n",
            "dep.go": b'package mydep\n\nimport "example.com/sub"\n\nfunc Msg() string { return "dep:" + sub.Tag() }\n',
        },
    ),
]


def build_proxy(proxy_dir: pathlib.Path) -> tuple[str, str]:
    """Builds a deterministic offline Go module proxy from source dicts."""
    sum_lines: list[str] = []
    for mod_path, ver, files in FIXTURE_MODULES:
        vdir = proxy_dir / sync.escape_go_token(mod_path) / "@v"
        vdir.mkdir(parents=True, exist_ok=True)
        buf = io.BytesIO()
        entries: list[str] = []
        with zipfile.ZipFile(buf, "w", compression=zipfile.ZIP_DEFLATED) as zf:
            for rel, data in sorted(files.items()):
                name = f"{mod_path}@{ver}/{rel}"
                zi = zipfile.ZipInfo(name, date_time=(1980, 1, 1, 0, 0, 0))
                zi.external_attr = 0o100644 << 16
                zf.writestr(zi, data)
                entries.append(f"{sync.sha256_bytes(data)}  {name}\n")
        (vdir / f"{ver}.zip").write_bytes(buf.getvalue())
        (vdir / f"{ver}.mod").write_bytes(files["go.mod"])
        (vdir / f"{ver}.info").write_text(json.dumps({"Version": ver, "Time": "2026-01-01T00:00:00Z"}) + "\n", encoding="utf-8")
        (vdir / "list").write_text(ver + "\n", encoding="utf-8")
        sum_lines.append(f"{mod_path} {ver} {sync.h1_digest(entries)}")
        mod_h1 = sync.h1_digest([f"{sync.sha256_bytes(files['go.mod'])}  go.mod\n"])
        sum_lines.append(f"{mod_path} {ver}/go.mod {mod_h1}")
    go_mod = (
        "module example.com/catalogapp\n\ngo 1.22\n\n"
        "require (\n\texample.com/MyDep v1.2.3\n\texample.com/sub v1.0.0 // indirect\n)\n"
    )
    return go_mod, "\n".join(sorted(sum_lines)) + "\n"


class GoSyncUnitTest(unittest.TestCase):
    def test_escapeGoToken_uppercase_bangEscapes(self) -> None:
        self.assertEqual(sync.escape_go_token("github.com/BurntSushi/toml"), "github.com/!burnt!sushi/toml")
        self.assertEqual(sync.escape_go_token("example.com/sub"), "example.com/sub")

    def test_assignTargetNames_fullPath_isStableAcrossAdditions(self) -> None:
        # Arrange: baseline module set and expanded set sharing leaf name.
        before = sync.assign_target_names(["alpha.example/util", "example.com/foo/v2"])
        after = sync.assign_target_names(["alpha.example/util", "beta.example/util", "example.com/foo/v2"])

        # Assert: existing target names never shift when siblings are added.
        self.assertEqual(before["alpha.example/util"], "alpha.example_util")
        self.assertEqual(before["alpha.example/util"], after["alpha.example/util"])
        self.assertEqual(after["beta.example/util"], "beta.example_util")
        self.assertEqual(after["example.com/foo/v2"], "example.com_foo_v2")

    def test_parseGraphEdges_filtersPseudoModulesAndNonSelected(self) -> None:
        # Arrange: graph includes go/toolchain pseudo-modules and unselected version.
        raw = "\n".join([
            "example.com/app example.com/a@v1.0.0",
            "example.com/a@v1.0.0 example.com/b@v1.0.0",
            "example.com/a@v1.0.0 example.com/a@v1.0.0",
            "example.com/a@v1.0.0 go@1.22",
            "example.com/a@v0.9.0 example.com/old@v0.1.0",
            "go@1.22 toolchain@go1.22",
        ])
        selected = {"example.com/a": "v1.0.0", "example.com/b": "v1.0.0"}

        # Act: parse edges.
        edges = sync.parse_graph_edges(raw, selected)

        # Assert: only selected non-self module edges remain.
        self.assertEqual(edges, {"example.com/a": ["example.com/b"], "example.com/b": []})

    def test_rejectCycles_diamondAllowedAndCycleRejected(self) -> None:
        sync.reject_cycles({"a": ["b", "c"], "b": ["d"], "c": ["d"], "d": []})
        with self.assertRaisesRegex(sync.SyncError, "cycle"):
            sync.reject_cycles({"a": ["b"], "b": ["a"]})

    def test_validateProxyUrl_validAndUnsupported(self) -> None:
        self.assertEqual(sync.validate_proxy_url("https://proxy.golang.org/"), "https://proxy.golang.org")
        self.assertEqual(sync.validate_proxy_url("file:///tmp/proxy"), "file:///tmp/proxy")
        for bad in ("", "off", "direct", "https://proxy.golang.org,direct", "https://a.example|https://b.example", "ftp://a.example"):
            with self.subTest(bad=bad), self.assertRaises(sync.SyncError):
                sync.validate_proxy_url(bad)

    def test_readManagedBuild_refusesUnrelatedOrSymlink(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            build = root / "BUILD"
            self.assertIsNone(sync.read_managed_build(build))
            build.write_text('repo(name: "handwritten")\n', encoding="utf-8")
            with self.assertRaisesRegex(sync.SyncError, "unrelated BUILD"):
                sync.read_managed_build(build)
            build.unlink()
            target = root / "other"
            target.write_text(sync.MARKER + "\n", encoding="utf-8")
            build.symlink_to(target)
            with self.assertRaisesRegex(sync.SyncError, "non-regular"):
                sync.read_managed_build(build)

    def test_verifyZipAndH1_rejectsTraversalAndSymlink(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            bad_zip = pathlib.Path(tmp) / "bad.zip"
            with zipfile.ZipFile(bad_zip, "w") as zf:
                zf.writestr("example.com/a@v1.0.0/../escape.go", b"package x\n")
            with self.assertRaisesRegex(sync.SyncError, "traversal"):
                sync.verify_zip_and_h1(bad_zip, "example.com/a", "v1.0.0", "h1:x")
            sym_zip = pathlib.Path(tmp) / "sym.zip"
            with zipfile.ZipFile(sym_zip, "w") as zf:
                info = zipfile.ZipInfo("example.com/a@v1.0.0/link")
                info.create_system = 3
                info.external_attr = 0o120777 << 16
                zf.writestr(info, "target")
            with self.assertRaisesRegex(sync.SyncError, "symlink"):
                sync.verify_zip_and_h1(sym_zip, "example.com/a", "v1.0.0", "h1:x")

    def test_verifyModAndH1_mismatchFailsClosed(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            mod_file = pathlib.Path(tmp) / "go.mod"
            mod_file.write_bytes(b"module example.com/a\n\ngo 1.22\n")
            with self.assertRaisesRegex(sync.SyncError, "dirhash mismatch"):
                sync.verify_mod_and_h1(mod_file, "example.com/a", "v1.0.0", "h1:bad")


class GoSyncIntegrationTest(unittest.TestCase):
    def _make_fixture(self, dest: pathlib.Path) -> tuple[pathlib.Path, pathlib.Path, dict[str, str]]:
        proxy = dest / "proxy"
        go_mod, go_sum = build_proxy(proxy)
        cat = dest / "cat"
        cat.mkdir(parents=True)
        (cat / "go.mod").write_text(go_mod, encoding="utf-8")
        (cat / "go.sum").write_text(go_sum, encoding="utf-8")
        # Deliberately poison ambient GOPROXY and GOMODCACHE to verify isolation.
        env = {
            **os.environ,
            "GOPROXY": "off",
            "GOSUMDB": "off",
            "GOWORK": "off",
            "GOTOOLCHAIN": "local",
            "GOMODCACHE": str(dest / "poisoned-gomodcache"),
            "GOCACHE": str(dest / ".gocache"),
            "GOPATH": str(dest / ".gopath"),
        }
        return cat, proxy, env

    def _run_sync(self, args: list[str], env: dict[str, str]) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [sys.executable, "-B", str(REPO_ROOT / "rules" / "go" / "sync.py"), *args],
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )

    def test_sync_generatesDeterministicIdempotentBuildMatchingExample(self) -> None:
        # Arrange: fresh offline proxy and poisoned ambient GOPROXY/GOMODCACHE.
        with tempfile.TemporaryDirectory() as tmp:
            cat, proxy, env = self._make_fixture(pathlib.Path(tmp))
            proxy_arg = f"--proxy=file://{proxy}"

            # Act: generate BUILD twice and run --check.
            first = self._run_sync([proxy_arg, str(cat)], env)
            first_text = (cat / "BUILD").read_text(encoding="utf-8")
            second = self._run_sync([proxy_arg, str(cat)], env)
            checked = self._run_sync([proxy_arg, "--check", str(cat)], env)

            # Assert: idempotent, visibility set, matches catalog BUILD.example, ambient cache unused.
            self.assertEqual(first.returncode, 0, first.stderr)
            self.assertEqual(second.returncode, 0, second.stderr)
            self.assertEqual(checked.returncode, 0, checked.stderr)
            self.assertFalse((pathlib.Path(tmp) / "poisoned-gomodcache").exists())
            self.assertEqual(first_text, (cat / "BUILD").read_text(encoding="utf-8"))
            self.assertIn('visibility: ["PUBLIC"]', first_text)
            self.assertIn('visibility: ["PRIVATE"]', first_text)
            self.assertNotIn("go_mod_sum", first_text)
            self.assertEqual((cat / "go.mod").read_text(encoding="utf-8"), (CATALOG_DIR / "go.mod").read_text(encoding="utf-8"))
            self.assertEqual((cat / "go.sum").read_text(encoding="utf-8"), (CATALOG_DIR / "go.sum").read_text(encoding="utf-8"))
            expected = (CATALOG_DIR / "BUILD.example").read_text(encoding="utf-8")
            self.assertEqual(first_text.replace(f"file://{proxy}", "file:///<CATALOG_DIR>/proxy"), expected)

    def test_sync_checkDetectsDriftAndRefusesUnrelatedBuild(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            cat, proxy, env = self._make_fixture(pathlib.Path(tmp))
            proxy_arg = f"--proxy=file://{proxy}"
            self.assertEqual(self._run_sync([proxy_arg, str(cat)], env).returncode, 0)
            build = cat / "BUILD"
            build.write_text(sync.MARKER + "\n// drifted\n", encoding="utf-8")
            self.assertNotEqual(self._run_sync([proxy_arg, "--check", str(cat)], env).returncode, 0)
            unrelated = 'repo(name: "unrelated")\n'
            build.write_text(unrelated, encoding="utf-8")
            refused = self._run_sync([proxy_arg, str(cat)], env)
            self.assertNotEqual(refused.returncode, 0)
            self.assertIn("unrelated BUILD", refused.stderr)
            self.assertEqual(build.read_text(encoding="utf-8"), unrelated)

    def test_sync_missingOrIncompleteGoSum_failsClosed(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            cat, proxy, env = self._make_fixture(pathlib.Path(tmp))
            proxy_arg = f"--proxy=file://{proxy}"
            go_sum = cat / "go.sum"
            original = go_sum.read_text(encoding="utf-8")
            go_sum.unlink()
            missing = self._run_sync([proxy_arg, str(cat)], env)
            self.assertNotEqual(missing.returncode, 0)
            self.assertIn("go.sum", missing.stderr)
            # Dropping only the zip hash forces sync.py's own completeness check.
            go_sum.write_text("\n".join(line for line in original.splitlines() if not line.startswith("example.com/sub v1.0.0 h1:")) + "\n", encoding="utf-8")
            no_zip = self._run_sync([proxy_arg, str(cat)], env)
            self.assertNotEqual(no_zip.returncode, 0)
            self.assertIn("missing or mismatched go.sum entry", no_zip.stderr)
            # Dropping /go.mod is also rejected by native go list.
            go_sum.write_text("\n".join(line for line in original.splitlines() if "example.com/sub " not in line) + "\n", encoding="utf-8")
            no_mod = self._run_sync([proxy_arg, str(cat)], env)
            self.assertNotEqual(no_mod.returncode, 0)
            self.assertIn("missing go.sum entry", no_mod.stderr)

    def test_sync_unsupportedGoModDirectives_failClosed(self) -> None:
        for directive in ("replace example.com/sub => ./local\n", "exclude example.com/sub v0.0.1\n"):
            with self.subTest(directive=directive), tempfile.TemporaryDirectory() as tmp:
                cat, proxy, env = self._make_fixture(pathlib.Path(tmp))
                go_mod = cat / "go.mod"
                go_mod.write_text(go_mod.read_text(encoding="utf-8") + "\n" + directive, encoding="utf-8")
                res = self._run_sync([f"--proxy=file://{proxy}", str(cat)], env)
                self.assertNotEqual(res.returncode, 0)
                self.assertIn("unsupported go.mod directive", res.stderr)

    def test_sync_tamperedGoSumOrProxyFile_failClosed(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            cat, proxy, env = self._make_fixture(pathlib.Path(tmp))
            go_sum = cat / "go.sum"
            go_sum.write_text(go_sum.read_text(encoding="utf-8").replace("h1:", "h1:BAD", 1), encoding="utf-8")
            self.assertNotEqual(self._run_sync([f"--proxy=file://{proxy}", str(cat)], env).returncode, 0)
        with tempfile.TemporaryDirectory() as tmp:
            cat, proxy, env = self._make_fixture(pathlib.Path(tmp))
            proxy_arg = f"--proxy=file://{proxy}"
            self.assertEqual(self._run_sync([proxy_arg, str(cat)], env).returncode, 0)
            proxy_zip = proxy / "example.com" / "sub" / "@v" / "v1.0.0.zip"
            buf = io.BytesIO()
            with zipfile.ZipFile(buf, "w", compression=zipfile.ZIP_DEFLATED) as zf:
                zf.writestr("example.com/sub@v1.0.0/go.mod", b"module example.com/sub\n\ngo 1.22\n")
                zf.writestr("example.com/sub@v1.0.0/sub.go", b'package sub\n\nfunc Tag() string { return "tampered" }\n')
            proxy_zip.write_bytes(buf.getvalue())
            res = self._run_sync([proxy_arg, str(cat)], env)
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("checksum mismatch", res.stderr)

    def test_sync_ignoresPollutedAmbientModcache(self) -> None:
        # Arrange: pre-populate ambient GOMODCACHE with a differently compressed zip having identical contents.
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            cat, proxy, env = self._make_fixture(root)
            stale_zip = root / "poisoned-gomodcache" / "cache" / "download" / "example.com" / "sub" / "@v" / "v1.0.0.zip"
            stale_zip.parent.mkdir(parents=True)
            buf = io.BytesIO()
            with zipfile.ZipFile(buf, "w", compression=zipfile.ZIP_STORED) as zf:
                for rel, data in sorted(FIXTURE_MODULES[0][2].items()):
                    zi = zipfile.ZipInfo(f"example.com/sub@v1.0.0/{rel}", date_time=(1980, 1, 1, 0, 0, 0))
                    zf.writestr(zi, data)
            stale_zip.write_bytes(buf.getvalue())
            real_zip = proxy / "example.com" / "sub" / "@v" / "v1.0.0.zip"
            real_sha = sync.sha256_bytes(real_zip.read_bytes())

            # Act: run sync against proxy.
            res = self._run_sync([f"--proxy=file://{proxy}", str(cat)], env)

            # Assert: BUILD pins the proxy zip sha256, not the stale ambient cache zip.
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertIn(f'sha256: "{real_sha}"', (cat / "BUILD").read_text(encoding="utf-8"))
            self.assertNotEqual(real_sha, sync.sha256_bytes(stale_zip.read_bytes()))

    def test_sync_invalidProxyFlag_failsClosed(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            cat, _proxy, env = self._make_fixture(pathlib.Path(tmp))
            res = self._run_sync(["--proxy=off", str(cat)], env)
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("--proxy", res.stderr)


if __name__ == "__main__":
    unittest.main()
