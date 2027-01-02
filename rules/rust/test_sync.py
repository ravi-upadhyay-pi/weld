"""Offline unit tests for Cargo catalog generation."""

from pathlib import Path
import json
import shutil
import tempfile
import threading
import unittest
from unittest import mock

import sync


def package(name, version):
    return dict(id=f"{name}@{version}", name=name, version=version, source=sync.REGISTRY,
                manifest_path="/cargo/cache/Cargo.toml", targets=[
                    dict(kind=["lib"], name=name, edition="2021", src_path="/cargo/cache/src/lib.rs")
                ])


class CatalogTest(unittest.TestCase):
    def setUp(self):
        packages = [package("z", "3"), package("a", "2"), package("a", "1")]
        nodes = [dict(id=p["id"], features=[], deps=[]) for p in packages]
        nodes[0].update(features=["std", "alloc"], deps=[dict(name="a", pkg="a@2", dep_kinds=[dict(kind=None)])])
        self.graph = dict(packages=packages, resolve=dict(root="root", nodes=nodes))
        self.lock = dict(package=[dict(p, checksum=p["version"] * 64) for p in packages])

    def render(self):
        return sync.render({platform: self.graph for platform in sync.PLATFORMS.values()}, self.lock)

    def test_versions_and_edges_are_stable_across_metadata_order(self):
        result = self.render()
        self.graph["packages"].reverse()
        self.graph["resolve"]["nodes"].reverse()
        self.lock["package"].reverse()

        self.assertEqual(self.render(), result)
        self.assertLess(result.index('name: "a@1"'), result.index('name: "a@2"'))
        self.assertIn('deps: [":a@2"]', result)
        self.assertIn('features: ["alloc", "std"]', result)
        self.assertIn('sha256: "' + "2" * 64 + '"', result)
        self.assertNotIn("/cargo/cache", result)

    def test_build_dependencies_do_not_leak_into_normal_externs(self):
        self.graph["packages"][0]["targets"].append(dict(kind=["custom-build"], src_path="/cargo/cache/build.rs"))
        self.graph["resolve"]["nodes"][0]["deps"][0]["dep_kinds"] = [dict(kind="build")]

        output = self.render()

        self.assertIn('build_script: "build.rs"', output)
        self.assertIn('build_deps: [":a@2"]', output)
        self.assertNotIn('    deps: [":a@2"]', output)

    def test_renamed_proc_macro_uses_library_identity_and_import_name(self):
        self.graph["packages"][1]["targets"][0]["kind"] = ["proc-macro"]
        self.graph["resolve"]["nodes"][0]["deps"][0]["name"] = "derive"

        output = self.render()

        self.assertIn('proc_macro: true', output)
        self.assertIn('externs: {"a@2": "derive"}', output)

    def test_direct_and_transitive_visibility(self):
        self.graph["resolve"]["nodes"].append(dict(id="root", deps=[dict(pkg="z@3"), dict(pkg="a@2")]))
        output = self.render()

        self.assertEqual(output.count('visibility: ["PUBLIC"]'), 2)
        self.assertEqual(output.count('visibility: ["PRIVATE"]'), 1)
        self.assertIn('name: "a"', output)
        self.assertNotIn('name: "a@2"', output)
        self.assertNotIn('target:', output)
        self.assertNotIn('select(', output)

    def test_platform_specific_crate_and_edges_emit_select(self):
        win = sync.PLATFORMS["x86_64-pc-windows-msvc"]
        win_pkg = package("winapi", "1")
        base = self.graph
        win_graph = dict(
            packages=base["packages"] + [win_pkg],
            resolve=dict(root="root", nodes=[
                dict(id="z@3", features=["std", "win"], deps=[
                    dict(name="a", pkg="a@2", dep_kinds=[dict(kind=None)]),
                    dict(name="w", pkg="winapi@1", dep_kinds=[dict(kind=None)]),
                ]),
                dict(id="a@2", features=[], deps=[]),
                dict(id="a@1", features=[], deps=[]),
                dict(id="winapi@1", features=[], deps=[]),
            ]),
        )
        graphs = {p: (win_graph if p == win else base) for p in sync.PLATFORMS.values()}
        lock = dict(package=self.lock["package"] + [dict(win_pkg, checksum="4" * 64)])

        output = sync.render(graphs, lock)

        self.assertIn(f'target_compatible_with: select({{"{win}": [], "DEFAULT": ["{win}"]}})', output)
        self.assertIn('deps: select(', output)
        self.assertIn('features: select(', output)
        self.assertIn('externs: select(', output)
        self.assertIn(f'"{win}": {{"a@2": "a", "winapi": "w"}}', output)

    def test_check_requires_existing_cargo_lock(self):
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            (directory / "Cargo.toml").write_text("[dependencies]\n")
            with self.assertRaisesRegex(ValueError, "missing .*Cargo.lock"):
                sync.sync(directory, check=True)

    def test_duplicate_aliases_are_rejected(self):
        edges = self.graph["resolve"]["nodes"][0]["deps"]
        edges.append(dict(edges[0], name="second"))
        with self.assertRaisesRegex(ValueError, "duplicate dependency aliases"):
            self.render()

    def test_missing_checksum_is_rejected(self):
        self.lock["package"].pop()
        with self.assertRaisesRegex(ValueError, "SHA-256"):
            self.render()

    @unittest.skipUnless(shutil.which("cargo") and shutil.which("rustc"), "needs Rust")
    def test_empty_catalog_is_idempotent_and_check_never_writes(self):
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            (directory / "Cargo.toml").write_text("[dependencies]\n")
            build = directory / "BUILD"

            sync.sync(directory)
            first = build.read_bytes()
            sync.sync(directory, check=True)
            sync.sync(directory)
            self.assertEqual(build.read_bytes(), first)
            self.assertTrue((directory / "Cargo.lock").exists())

            build.write_bytes(first + b"// drift\n")
            with self.assertRaisesRegex(ValueError, "out of date"):
                sync.sync(directory, check=True)
            self.assertEqual(build.read_bytes(), first + b"// drift\n")

    def test_handwritten_build_is_preserved(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "BUILD"
            path.write_text("// manual\n")

            with self.assertRaisesRegex(ValueError, "handwritten"):
                sync.sync(path.parent)

            self.assertEqual(path.read_text(), "// manual\n")

    def test_path_dependency_is_rejected_before_resolution(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "Cargo.toml"
            path.write_text('[dependencies]\nfoo = {path = "../foo"}\n')
            with self.assertRaisesRegex(ValueError, "crates.io"):
                sync.sync(path.parent)

    def test_resolve_graphs_runs_locked_platforms_in_parallel_preserving_order(self):
        triples = list(sync.PLATFORMS)
        barrier = threading.Barrier(len(triples), timeout=5)
        commands = []
        guard = threading.Lock()

        def fake_output(cmd, cwd):
            triple = cmd[cmd.index("--filter-platform") + 1]
            with guard:
                commands.append(cmd)
            barrier.wait()
            return json.dumps({"triple": triple}).encode()

        with mock.patch.object(sync.subprocess, "check_output", side_effect=fake_output):
            graphs = sync.resolve_graphs(Path("/tmp"), None, locked=True)

        self.assertEqual(list(graphs), list(sync.PLATFORMS.values()))
        self.assertEqual([g["triple"] for g in graphs.values()], triples)
        self.assertTrue(all("--locked" in cmd for cmd in commands))

    def test_resolve_graphs_unlocks_only_first_platform_when_unlocked(self):
        triples = list(sync.PLATFORMS)
        first_done = threading.Event()
        barrier = threading.Barrier(len(triples) - 1, timeout=5)
        locked_flags = {}

        def fake_output(cmd, cwd):
            triple = cmd[cmd.index("--filter-platform") + 1]
            is_locked = "--locked" in cmd
            locked_flags[triple] = is_locked
            if triple == triples[0]:
                first_done.set()
            else:
                self.assertTrue(first_done.is_set(), "locked query ran before initial resolve finished")
                barrier.wait()
            return json.dumps({"triple": triple}).encode()

        with mock.patch.object(sync.subprocess, "check_output", side_effect=fake_output):
            graphs = sync.resolve_graphs(Path("/tmp"), None, locked=False)

        self.assertEqual(list(graphs), list(sync.PLATFORMS.values()))
        self.assertFalse(locked_flags[triples[0]])
        self.assertTrue(all(locked_flags[t] for t in triples[1:]))


if __name__ == "__main__":
    unittest.main()
