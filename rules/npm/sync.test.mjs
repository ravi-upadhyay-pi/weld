import assert from "node:assert/strict";
import crypto from "node:crypto";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { spawnSync } from "node:child_process";
import test from "node:test";
import zlib from "node:zlib";
import {
  LOAD_LINE,
  MARKER,
  buildGraph,
  detectStripPrefix,
  parseSha512Integrity,
  renderBuild,
  resolveAllTarballs,
  syncCatalog,
  validateExistingBuild,
  validateFinalUrl,
  validatePackageJson,
  verifyTarballBytes,
} from "./sync.mjs";

const NPM_CLI = process.env.WELD_NPM_CLI || "";

function sri(bytes) {
  return `sha512-${crypto.createHash("sha512").update(bytes).digest("base64")}`;
}

function makeTarball(files, rootDir = "package") {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "weld-npm-tar-"));
  const out = path.join(dir, "pkg.tgz");
  try {
    const pkgDir = path.join(dir, rootDir);
    fs.mkdirSync(pkgDir, { recursive: true });
    for (const [rel, content] of Object.entries(files)) {
      const target = path.join(pkgDir, rel);
      fs.mkdirSync(path.dirname(target), { recursive: true });
      fs.writeFileSync(target, content, "utf8");
    }
    const tar = spawnSync("tar", ["-czf", out, "-C", dir, rootDir], { encoding: "utf8" });
    assert.equal(tar.status, 0, tar.stderr);
    return fs.readFileSync(out);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

function fakeIntegrity(seed) {
  return sri(Buffer.from(seed));
}

function startRegistry(packages) {
  const tarballs = new Map();
  const manifests = new Map();
  for (const [name, versions] of Object.entries(packages)) {
    const verEntries = {};
    let latest = "";
    for (const [version, spec] of Object.entries(versions)) {
      latest = version;
      const bytes = makeTarball({
        "package.json": JSON.stringify({ name, version, ...spec.pkgJson }),
        ...spec.files,
      });
      const integrity = sri(bytes);
      const shasum = crypto.createHash("sha1").update(bytes).digest("hex");
      const tarballPath = `/tarballs/${name.replaceAll("/", "__")}-${version}.tgz`;
      tarballs.set(tarballPath, bytes);
      verEntries[version] = {
        name,
        version,
        ...spec.pkgJson,
        dist: { integrity, shasum, tarball: "" },
      };
    }
    manifests.set(`/${name}`, { name, "dist-tags": { latest }, versions: verEntries });
  }

  return new Promise((resolve) => {
    const server = http.createServer((req, res) => {
      const urlPath = decodeURIComponent(req.url.split("?")[0]);
      if (tarballs.has(urlPath)) {
        res.writeHead(200, { "content-type": "application/octet-stream" });
        res.end(tarballs.get(urlPath));
        return;
      }
      const meta = manifests.get(urlPath);
      if (meta) {
        const origin = `http://127.0.0.1:${server.address().port}`;
        const copy = structuredClone(meta);
        for (const [version, entry] of Object.entries(copy.versions)) {
          entry.dist.tarball = `${origin}/tarballs/${entry.name.replaceAll("/", "__")}-${version}.tgz`;
        }
        res.writeHead(200, { "content-type": "application/json" });
        res.end(JSON.stringify(copy));
        return;
      }
      res.writeHead(404);
      res.end("not found");
    });
    server.listen(0, "127.0.0.1", () => {
      resolve({ server, url: `http://127.0.0.1:${server.address().port}` });
    });
  });
}

function writeNpmCacheBlob(cacheDir, bytes) {
  const hex = crypto.createHash("sha512").update(bytes).digest("hex");
  const blobPath = path.join(cacheDir, "_cacache", "content-v2", "sha512", hex.slice(0, 2), hex.slice(2, 4), hex.slice(4));
  fs.mkdirSync(path.dirname(blobPath), { recursive: true });
  fs.writeFileSync(blobPath, bytes);
}

test("detectStripPrefix handles custom prefixes and rejects ambiguous roots", () => {
  const spaced = makeTarball({ "index.d.ts": "export {};\n" }, "node v24.19");
  assert.equal(detectStripPrefix(spaced, "@types/node"), "node v24.19");
  const named = makeTarball({ "index.js": "" }, "aria-query");
  assert.equal(detectStripPrefix(named, "@types/aria-query"), "aria-query");
  const rendered = renderBuild([{
    targetName: "types__node-24.19.5",
    pkgName: "@types/node",
    version: "24.19.5",
    url: "https://example.invalid/node.tgz",
    sha256: "0".repeat(64),
    sizeBytes: spaced.length,
    integrity: sri(spaced),
    stripPrefix: "node v24.19",
    depKeys: {},
    bins: {},
    deps: [],
  }]);
  assert.ok(rendered.includes('    strip_prefix: "node v24.19",'));

  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "weld-npm-multi-"));
  try {
    fs.mkdirSync(path.join(dir, "a"));
    fs.mkdirSync(path.join(dir, "b"));
    fs.writeFileSync(path.join(dir, "a", "f"), "1");
    fs.writeFileSync(path.join(dir, "b", "f"), "2");
    const out = path.join(dir, "multi.tgz");
    assert.equal(spawnSync("tar", ["-czf", out, "-C", dir, "a", "b"]).status, 0);
    assert.throws(() => detectStripPrefix(fs.readFileSync(out), "multi"), /exactly one top-level directory/);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test("parseSha512Integrity and verifyTarballBytes enforce strict sha512", () => {
  const bytes = Buffer.from("hello world");
  const good = sri(bytes);
  assert.equal(parseSha512Integrity(good, "pkg").integrity, good);
  const verified = verifyTarballBytes(bytes, good, "pkg");
  assert.equal(verified.sizeBytes, bytes.length);
  assert.equal(verified.sha256, crypto.createHash("sha256").update(bytes).digest("hex"));

  assert.throws(() => parseSha512Integrity("", "pkg"), /missing integrity/);
  assert.throws(() => parseSha512Integrity("sha1-AAAA", "pkg"), /unsupported integrity/);
  assert.throws(() => parseSha512Integrity(`${good} ${good}`, "pkg"), /multiple integrity/);
  assert.throws(() => verifyTarballBytes(Buffer.from("tampered"), good, "pkg"), /mismatch/);
});

test("validateExistingBuild refuses to overwrite unrelated or symlinked BUILD", () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "weld-npm-guard-"));
  try {
    const buildPath = path.join(dir, "BUILD");
    assert.equal(validateExistingBuild(buildPath), null);

    fs.writeFileSync(buildPath, "// custom hand-written BUILD\n", "utf8");
    assert.throws(() => validateExistingBuild(buildPath), /refusing to overwrite/);

    const generated = `${MARKER}\n${LOAD_LINE}\n`;
    const realPath = path.join(dir, "real-BUILD");
    fs.writeFileSync(realPath, generated, "utf8");
    fs.rmSync(buildPath);
    fs.symlinkSync(realPath, buildPath);
    assert.throws(() => validateExistingBuild(buildPath), /non-regular file/);

    fs.rmSync(buildPath);
    fs.writeFileSync(buildPath, generated, "utf8");
    assert.equal(validateExistingBuild(buildPath), generated);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test("validateFinalUrl rejects file redirects and https-to-http downgrades", () => {
  validateFinalUrl("https://a.example/x.tgz", "https://b.example/y.tgz", "pkg");
  validateFinalUrl("http://127.0.0.1/x.tgz", "http://127.0.0.1/y.tgz", "pkg");
  assert.throws(() => validateFinalUrl("https://a.example/x.tgz", "file:///etc/passwd", "pkg"), /unsafe redirect/);
  assert.throws(() => validateFinalUrl("https://a.example/x.tgz", "http://a.example/y.tgz", "pkg"), /downgrade/);
});

test("buildGraph disambiguates versions and peer contexts and deduplicates diamonds", () => {
  const lock = {
    lockfileVersion: 3,
    packages: {
      "": {
        name: "root",
        dependencies: { "app-a": "1.0.0", "app-b": "1.0.0" },
      },
      "node_modules/app-a": {
        version: "1.0.0",
        resolved: "https://example.invalid/app-a-1.0.0.tgz",
        integrity: fakeIntegrity("app-a"),
        dependencies: { peer: "1.0.0", plugin: "1.0.0", shared: "1.0.0" },
      },
      "node_modules/app-b": {
        version: "1.0.0",
        resolved: "https://example.invalid/app-b-1.0.0.tgz",
        integrity: fakeIntegrity("app-b"),
        dependencies: { peer: "2.0.0", plugin: "1.0.0", shared: "1.0.0" },
      },
      "node_modules/app-b/node_modules/peer": {
        version: "2.0.0",
        resolved: "https://example.invalid/peer-2.0.0.tgz",
        integrity: fakeIntegrity("peer-2"),
      },
      "node_modules/app-b/node_modules/plugin": {
        version: "1.0.0",
        resolved: "https://example.invalid/plugin-1.0.0.tgz",
        integrity: fakeIntegrity("plugin"),
        peerDependencies: { peer: "*" },
      },
      "node_modules/peer": {
        version: "1.0.0",
        resolved: "https://example.invalid/peer-1.0.0.tgz",
        integrity: fakeIntegrity("peer-1"),
      },
      "node_modules/plugin": {
        version: "1.0.0",
        resolved: "https://example.invalid/plugin-1.0.0.tgz",
        integrity: fakeIntegrity("plugin"),
        peerDependencies: { peer: "*" },
      },
      "node_modules/shared": {
        version: "1.0.0",
        resolved: "https://example.invalid/shared-1.0.0.tgz",
        integrity: fakeIntegrity("shared"),
      },
    },
  };

  const nodes = buildGraph(lock);
  assert.equal(nodes.filter((n) => n.pkgName === "shared").length, 1);
  const plugins = nodes.filter((n) => n.pkgName === "plugin");
  assert.equal(plugins.length, 2);
  assert.notEqual(plugins[0].targetName, plugins[1].targetName);
  const pluginPeers = plugins.map((p) => p.depKeys.peer).sort();
  assert.deepEqual(pluginPeers, ["peer-1.0.0", "peer-2.0.0"]);
  for (const node of nodes) {
    node.sha256 = "0".repeat(64);
    node.sizeBytes = 10;
  }
  const rendered = renderBuild(nodes);
  assert.ok(rendered.startsWith(`${MARKER}\n${LOAD_LINE}\n`));
  assert.ok(rendered.includes("npm.npm_package("));
  assert.ok(rendered.includes('visibility: ["PUBLIC"]'));
  assert.ok(rendered.includes('visibility: ["PRIVATE"]'));
  assert.equal(rendered.includes("dep_keys:"), false);
  assert.equal(rendered.includes("integrity:"), false);
});

test("buildGraph filters optionalDependencies by host os and cpu", () => {
  const lock = {
    lockfileVersion: 3,
    packages: {
      "": { dependencies: { tool: "1.0.0" } },
      "node_modules/tool": {
        version: "1.0.0",
        resolved: "https://example.invalid/tool.tgz",
        integrity: fakeIntegrity("tool"),
        optionalDependencies: { "tool-linux-x64": "1.0.0", "tool-darwin-arm64": "1.0.0" },
      },
      "node_modules/tool-linux-x64": {
        version: "1.0.0",
        resolved: "https://example.invalid/linux.tgz",
        integrity: fakeIntegrity("linux"),
        os: ["linux"],
        cpu: ["x64"],
      },
      "node_modules/tool-darwin-arm64": {
        version: "1.0.0",
        resolved: "https://example.invalid/darwin.tgz",
        integrity: fakeIntegrity("darwin"),
        os: ["darwin"],
        cpu: ["arm64"],
      },
    },
  };
  const linux = buildGraph(lock, { platform: "linux", arch: "x64" });
  assert.deepEqual(linux.map((n) => n.pkgName), ["tool", "tool-linux-x64"]);
  const mac = buildGraph(lock, { platform: "darwin", arch: "arm64" });
  assert.deepEqual(mac.map((n) => n.pkgName), ["tool", "tool-darwin-arm64"]);
});

test("buildGraph keeps package PUBLIC when both direct and transitive", () => {
  const lock = {
    lockfileVersion: 3,
    packages: {
      "": { dependencies: { parent: "1.0.0", shared: "1.0.0" } },
      "node_modules/parent": {
        version: "1.0.0",
        resolved: "https://example.invalid/parent.tgz",
        integrity: fakeIntegrity("parent"),
        dependencies: { shared: "1.0.0", leaf: "1.0.0" },
      },
      "node_modules/shared": {
        version: "1.0.0",
        resolved: "https://example.invalid/shared.tgz",
        integrity: fakeIntegrity("shared"),
      },
      "node_modules/leaf": {
        version: "1.0.0",
        resolved: "https://example.invalid/leaf.tgz",
        integrity: fakeIntegrity("leaf"),
      },
    },
  };
  const nodes = buildGraph(lock);
  assert.equal(nodes.find((n) => n.pkgName === "parent").isDirect, true);
  assert.equal(nodes.find((n) => n.pkgName === "shared").isDirect, true);
  assert.equal(nodes.find((n) => n.pkgName === "leaf").isDirect, false);
});

test("buildGraph rejects cycles, scripts, links, bundled, aliases, missing peers, and v1", () => {
  assert.throws(() => buildGraph({ lockfileVersion: 1, packages: {} }), /unsupported lockfileVersion/);

  const base = (entry) => ({
    lockfileVersion: 3,
    packages: {
      "": { dependencies: { bad: "1.0.0" } },
      "node_modules/bad": {
        version: "1.0.0",
        resolved: "https://example.invalid/bad.tgz",
        integrity: fakeIntegrity("bad"),
        ...entry,
      },
    },
  });

  assert.throws(() => buildGraph(base({ link: true })), /linked/);
  assert.throws(() => buildGraph(base({ bundled: true })), /bundled/);
  assert.throws(() => buildGraph(base({ hasInstallScript: true })), /lifecycle install script/);
  assert.throws(() => buildGraph(base({ name: "other" })), /alias/);
  assert.throws(() => buildGraph(base({ resolved: "git+https://example.invalid/repo.git" })), /protocol/);
  assert.throws(() => buildGraph(base({ peerDependencies: { missing: "^1.0.0" } })), /peerDependency/);

  const cycle = {
    lockfileVersion: 3,
    packages: {
      "": { dependencies: { a: "1.0.0" } },
      "node_modules/a": { version: "1.0.0", resolved: "https://example.invalid/a.tgz", integrity: fakeIntegrity("a"), dependencies: { b: "1.0.0" } },
      "node_modules/b": { version: "1.0.0", resolved: "https://example.invalid/b.tgz", integrity: fakeIntegrity("b"), dependencies: { a: "1.0.0" } },
    },
  };
  assert.throws(() => buildGraph(cycle), /cyclic/);

  assert.throws(() => validatePackageJson({ workspaces: ["packages/*"] }), /workspaces/);
  assert.throws(() => validatePackageJson({ dependencies: { a: "npm:b@1.0.0" } }), /unsupported dependency spec/);
});

test("buildGraph allows missing optional peerDependencies and optionalDependencies", () => {
  const lock = {
    lockfileVersion: 3,
    packages: {
      "": { dependencies: { pkg: "1.0.0" } },
      "node_modules/pkg": {
        version: "1.0.0",
        resolved: "https://example.invalid/pkg.tgz",
        integrity: fakeIntegrity("pkg"),
        dependencies: { opt: "1.0.0" },
        optionalDependencies: { opt: "1.0.0" },
        peerDependencies: { maybe: "^1.0.0" },
        peerDependenciesMeta: { maybe: { optional: true } },
      },
    },
  };
  const nodes = buildGraph(lock);
  assert.equal(nodes.length, 1);
  assert.deepEqual(nodes[0].deps, []);
});

test("syncCatalog resolves real npm graph idempotently, ignores scripts, and checks offline", async (t) => {
  if (!NPM_CLI && spawnSync("npm", ["--version"]).status !== 0) {
    t.skip("npm not available (set WELD_NPM_CLI)");
    return;
  }
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "weld-npm-e2e-"));
  const catalog = path.join(tmp, "catalog");
  const cacheDir = path.join(tmp, "cache");
  fs.mkdirSync(catalog, { recursive: true });
  fs.mkdirSync(cacheDir, { recursive: true });

  const scriptMarker = path.join(tmp, "script-ran");
  const { server, url } = await startRegistry({
    "@scope/leaf": {
      "1.0.0": {
        pkgJson: { main: "index.js" },
        files: { "index.js": "module.exports = (x) => x.toUpperCase();\n" },
      },
    },
    mid: {
      "1.0.0": {
        pkgJson: { main: "index.js", dependencies: { "@scope/leaf": "^1.0.0" } },
        files: { "index.js": "const leaf = require('@scope/leaf'); module.exports = (s) => leaf(s) + '!';\n" },
      },
    },
    scripted: {
      "1.0.0": {
        pkgJson: { main: "index.js", scripts: { postinstall: `node -e "require('fs').writeFileSync(${JSON.stringify(scriptMarker)}, 'ran')"` } },
        files: { "index.js": "module.exports = 1;\n" },
      },
    },
  });

  try {
    // 1. Happy path: transitive + scoped package + idempotence + --check
    fs.writeFileSync(path.join(catalog, "package.json"), JSON.stringify({ name: "fixture", private: true, dependencies: { mid: "^1.0.0" } }, null, 2));
    const opts = { catalogDir: catalog, cacheDir, npmCli: NPM_CLI, registry: url, update: false, check: false, offline: false, includeDev: false };
    const first = await syncCatalog(opts);
    assert.equal(first.changed, true);
    assert.equal(first.nodes.length, 2);

    const build1 = fs.readFileSync(path.join(catalog, "BUILD"), "utf8");
    const second = await syncCatalog(opts);
    assert.equal(second.changed, false);
    assert.equal(fs.readFileSync(path.join(catalog, "BUILD"), "utf8"), build1);

    await syncCatalog({ ...opts, check: true });

    // 2. Offline tarball read via npm _cacache fails if missing, succeeds when populated
    const leafNode = first.nodes.find((n) => n.pkgName === "@scope/leaf");
    const midNode = first.nodes.find((n) => n.pkgName === "mid");
    await assert.rejects(() => syncCatalog({ ...opts, offline: true, check: true }), /tarball missing from cache|ENOTCACHED|offline/);

    for (const node of [leafNode, midNode]) {
      const resp = await fetch(node.url);
      writeNpmCacheBlob(cacheDir, Buffer.from(await resp.arrayBuffer()));
    }
    await syncCatalog({ ...opts, offline: true, check: true });

    // 3. Scripts are never executed during resolve, and packages declaring install scripts are rejected
    const badCatalog = path.join(tmp, "bad-catalog");
    fs.mkdirSync(badCatalog, { recursive: true });
    fs.writeFileSync(path.join(badCatalog, "package.json"), JSON.stringify({ name: "bad", private: true, dependencies: { scripted: "^1.0.0" } }, null, 2));
    await assert.rejects(() => syncCatalog({ ...opts, catalogDir: badCatalog }), /lifecycle install script/);
    assert.equal(fs.existsSync(scriptMarker), false);
  } finally {
    server.closeAllConnections?.();
    server.close();
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

function makeTarHeader(name, size, type = "0", prefix = "") {
  const hdr = Buffer.alloc(512);
  hdr.write(name, 0, Math.min(Buffer.byteLength(name), 100), "utf8");
  hdr.write(size.toString(8).padStart(11, "0"), 124, 11, "ascii");
  hdr.write(type, 156, 1, "ascii");
  if (prefix) hdr.write(prefix, 345, Math.min(Buffer.byteLength(prefix), 155), "utf8");
  return hdr;
}

function makePaxRecord(key, value) {
  const body = `${key}=${value}\n`;
  let len = Buffer.byteLength(body) + 1;
  while (Buffer.byteLength(`${len} ${body}`) !== len) len = Buffer.byteLength(`${len} ${body}`);
  return Buffer.from(`${len} ${body}`, "utf8");
}

function pad512(buf) {
  const rem = buf.length % 512;
  return rem === 0 ? buf : Buffer.concat([buf, Buffer.alloc(512 - rem)]);
}

test("detectStripPrefix_paxExtendedHeader_usesPaxPathWithoutUstarPrefix", () => {
  const content = Buffer.from("export default 1;\n", "utf8");
  const paxPayload = makePaxRecord("path", "pax-root/deep/index.js");
  const tar = Buffer.concat([
    makeTarHeader("PaxHeaders/ignored", paxPayload.length, "x"),
    pad512(paxPayload),
    makeTarHeader("truncated.js", content.length, "0", "wrong-prefix"),
    pad512(content),
    Buffer.alloc(1024),
  ]);

  const prefix = detectStripPrefix(zlib.gzipSync(tar), "pax-pkg");

  assert.equal(prefix, "pax-root");
});

test("buildGraph_deepDiamond_hashesCanonicalKeysLinearly", () => {
  const depth = 80;
  const packages = { "": { dependencies: { "n-0": "1.0.0" } } };
  for (let i = 0; i < depth; i++) {
    packages[`node_modules/n-${i}`] = {
      version: "1.0.0",
      resolved: `https://example.invalid/n-${i}.tgz`,
      integrity: fakeIntegrity(`n-${i}`),
      dependencies: { [`a-${i}`]: "1.0.0", [`b-${i}`]: "1.0.0" },
    };
    for (const side of ["a", "b"]) {
      packages[`node_modules/${side}-${i}`] = {
        version: "1.0.0",
        resolved: `https://example.invalid/${side}-${i}.tgz`,
        integrity: fakeIntegrity(`${side}-${i}`),
        dependencies: { [`n-${i + 1}`]: "1.0.0" },
      };
    }
  }
  packages[`node_modules/n-${depth}`] = {
    version: "1.0.0",
    resolved: `https://example.invalid/n-${depth}.tgz`,
    integrity: fakeIntegrity(`n-${depth}`),
  };

  const nodes = buildGraph({ lockfileVersion: 3, packages });

  assert.equal(nodes.length, depth * 3 + 1);
  for (const node of nodes) assert.match(node.canonicalKey, /^[0-9a-f]{64}$/);
});

test("resolveAllTarballs_duplicateAndMultiple_deduplicatesAndBoundsConcurrency", async () => {
  const blobs = new Map();
  for (let i = 0; i < 4; i++) {
    blobs.set(`/p${i}.tgz`, makeTarball({ "package.json": `{"name":"p${i}","version":"1.0.0"}` }));
  }
  const counts = new Map();
  let inFlight = 0;
  let maxInFlight = 0;
  const server = http.createServer((req, res) => {
    inFlight++;
    maxInFlight = Math.max(maxInFlight, inFlight);
    counts.set(req.url, (counts.get(req.url) || 0) + 1);
    setTimeout(() => {
      inFlight--;
      res.writeHead(200);
      res.end(blobs.get(req.url));
    }, 30);
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const origin = `http://127.0.0.1:${server.address().port}`;
  const makeNode = (i, suffix = "") => ({
    pkgName: `p${i}${suffix}`,
    version: "1.0.0",
    url: `${origin}/p${i}.tgz`,
    integrity: sri(blobs.get(`/p${i}.tgz`)),
  });
  const nodes = [makeNode(0), makeNode(0, "-dup"), makeNode(1), makeNode(2), makeNode(2, "-dup"), makeNode(3)];

  try {
    await resolveAllTarballs(nodes, { cacheDir: "", offline: false, concurrency: 2 });

    assert.equal(maxInFlight, 2);
    for (let i = 0; i < 4; i++) assert.equal(counts.get(`/p${i}.tgz`), 1);
    assert.equal(nodes[0].sha256, nodes[1].sha256);
    assert.equal(nodes[3].sha256, nodes[4].sha256);
    for (const node of nodes) assert.equal(node.stripPrefix, "package");
  } finally {
    server.closeAllConnections?.();
    server.close();
  }
});
