"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { test } = require("node:test");

const {
  PLATFORM_PACKAGES,
  candidatePackages,
  detectLibc,
  downloadedBinaryPath,
  missingBinaryMessage,
  resolveBinaryPath,
  resolveDownloadedBinary,
  resolvePlatformBinary,
  selectPlatformPackages,
} = require("../index.js");

/** @param {import("node:test").TestContext} t */
function tempDir(t) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "scythe-cli-index-"));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  return dir;
}

/** Builds a fake installed platform package and returns its package.json path. */
function fakePlatformPackage(t, pkgName, { withBinary = true } = {}) {
  const dir = path.join(tempDir(t), "node_modules", pkgName);
  fs.mkdirSync(path.join(dir, "bin"), { recursive: true });
  fs.writeFileSync(path.join(dir, "package.json"), JSON.stringify({ name: pkgName, version: "1.2.3" }));
  if (withBinary) {
    fs.writeFileSync(path.join(dir, "bin", "scythe"), "binary", { mode: 0o755 });
  }
  return path.join(dir, "package.json");
}

test("the platform package names are the unscoped published names", () => {
  assert.deepEqual(
    PLATFORM_PACKAGES.map((entry) => entry.pkg),
    ["scythe-cli-darwin-arm64", "scythe-cli-linux-arm64-gnu", "scythe-cli-linux-x64-gnu", "scythe-cli-windows-x64"],
  );
});

test("selectPlatformPackages picks exactly the matching host", () => {
  assert.deepEqual(selectPlatformPackages({ platform: "darwin", arch: "arm64", libc: null }), [
    "scythe-cli-darwin-arm64",
  ]);
  assert.deepEqual(selectPlatformPackages({ platform: "linux", arch: "x64", libc: "glibc" }), [
    "scythe-cli-linux-x64-gnu",
  ]);
  assert.deepEqual(selectPlatformPackages({ platform: "linux", arch: "x64", libc: "musl" }), []);
  assert.deepEqual(selectPlatformPackages({ platform: "win32", arch: "x64", libc: null }), ["scythe-cli-windows-x64"]);
});

test("candidatePackages resolves the host without touching the require cache", () => {
  assert.deepEqual(candidatePackages({ platform: "darwin", arch: "x64", libc: null }), []);
});

test("detectLibc reports musl only when the report shows no glibc", () => {
  assert.equal(
    detectLibc("linux", () => ({ header: { glibcVersionRuntime: "2.39" } })),
    "glibc",
  );
  assert.equal(
    detectLibc("linux", () => ({ header: {} })),
    "musl",
  );
  assert.equal(
    detectLibc("linux", () => null),
    "glibc",
    "an unavailable report must not force the fallback",
  );
  assert.equal(
    detectLibc("linux", () => {
      throw new Error("no report");
    }),
    "glibc",
  );
  assert.equal(
    detectLibc("darwin", () => ({ header: {} })),
    null,
  );
});

test("resolvePlatformBinary finds the binary inside the installed platform package", (t) => {
  const packageJson = fakePlatformPackage(t, "scythe-cli-darwin-arm64");

  const resolved = resolvePlatformBinary({
    platform: "darwin",
    arch: "arm64",
    libc: null,
    resolvePackageJson: (name) =>
      name === "scythe-cli-darwin-arm64" ? packageJson : assert.fail(`unexpected ${name}`),
  });

  assert.equal(resolved, path.join(path.dirname(packageJson), "bin", "scythe"));
});

test("resolvePlatformBinary returns null when the package resolves but has no binary", (t) => {
  const packageJson = fakePlatformPackage(t, "scythe-cli-linux-x64-gnu", { withBinary: false });

  const resolved = resolvePlatformBinary({
    platform: "linux",
    arch: "x64",
    libc: "glibc",
    resolvePackageJson: () => packageJson,
    exists: fs.existsSync,
  });

  assert.equal(resolved, null);
});

test("resolvePlatformBinary returns null when no platform package is installed", () => {
  const resolved = resolvePlatformBinary({
    platform: "linux",
    arch: "x64",
    libc: "glibc",
    resolvePackageJson: () => {
      throw new Error("MODULE_NOT_FOUND");
    },
  });

  assert.equal(resolved, null);
});

test("resolvePlatformBinary never resolves a package for an uncovered host", () => {
  const resolved = resolvePlatformBinary({
    platform: "linux",
    arch: "x64",
    libc: "musl",
    resolvePackageJson: () => assert.fail("must not resolve a glibc package on musl"),
  });

  assert.equal(resolved, null);
});

test("resolveBinaryPath prefers SCYTHE_BINARY over every other source", () => {
  assert.equal(
    resolveBinaryPath({
      env: { SCYTHE_BINARY: "/opt/scythe" },
      resolvePackageJson: () => {
        throw new Error("MODULE_NOT_FOUND");
      },
    }),
    "/opt/scythe",
  );
});

test("resolveBinaryPath prefers the platform package over the download cache", (t) => {
  const packageJson = fakePlatformPackage(t, "scythe-cli-darwin-arm64");

  const resolved = resolveBinaryPath({
    platform: "darwin",
    arch: "arm64",
    libc: null,
    env: { SCYTHE_CACHE_DIR: tempDir(t) },
    resolvePackageJson: () => packageJson,
  });

  assert.equal(resolved, path.join(path.dirname(packageJson), "bin", "scythe"));
});

// The cache completeness check consults the POSIX executable bit for a
// "linux" host, which Windows cannot represent; covered on Linux and macOS.
test(
  "resolveBinaryPath falls back to a downloaded binary in the cache",
  { skip: process.platform === "win32" },
  (t) => {
    const cacheRoot = tempDir(t);
    const cached = path.join(cacheRoot, "9.9.9", "scythe");
    fs.mkdirSync(path.dirname(cached), { recursive: true });
    fs.writeFileSync(cached, "binary", { mode: 0o755 });

    const resolved = resolveBinaryPath({
      platform: "linux",
      arch: "x64",
      libc: "musl",
      env: { SCYTHE_CACHE_DIR: cacheRoot },
      packageVersion: "9.9.9",
    });

    assert.equal(resolved, cached);
  },
);

test("resolveBinaryPath returns null when neither source has a usable binary", (t) => {
  const resolved = resolveBinaryPath({
    platform: "linux",
    arch: "x64",
    libc: "musl",
    env: { SCYTHE_CACHE_DIR: tempDir(t) },
    resolvePackageJson: () => {
      throw new Error("MODULE_NOT_FOUND");
    },
  });

  assert.equal(resolved, null);
});

test("resolveDownloadedBinary rejects a truncated cache entry", (t) => {
  const cacheRoot = tempDir(t);
  const cached = path.join(cacheRoot, "9.9.9", "scythe");
  fs.mkdirSync(path.dirname(cached), { recursive: true });
  fs.writeFileSync(cached, "");

  assert.equal(
    resolveDownloadedBinary({ platform: "linux", env: { SCYTHE_CACHE_DIR: cacheRoot }, packageVersion: "9.9.9" }),
    null,
  );
});

test("downloadedBinaryPath honours SCYTHE_CACHE_DIR", (t) => {
  const cacheRoot = tempDir(t);
  assert.equal(
    downloadedBinaryPath({ platform: "linux", env: { SCYTHE_CACHE_DIR: cacheRoot }, packageVersion: "1.0.0" }),
    path.join(cacheRoot, "1.0.0", "scythe"),
  );
});

test("missingBinaryMessage names the host and the platform package", () => {
  const message = missingBinaryMessage({ platform: "linux", arch: "x64", libc: "glibc" });

  assert.match(message, /linux\/x64 \(glibc\)/u);
  assert.match(message, /scythe-cli-linux-x64-gnu/u);
  assert.match(message, /cargo install scythe-cli/u);
});

test("missingBinaryMessage reports an uncovered host without inventing a package", () => {
  const message = missingBinaryMessage({ platform: "linux", arch: "x64", libc: "musl" });

  assert.match(message, /No platform package is published for linux\/x64 \(musl\)/u);
});

test("missingBinaryMessage points an Intel Mac at cargo", () => {
  const message = missingBinaryMessage({ platform: "darwin", arch: "x64" });

  assert.match(message, /Intel macOS/u);
  assert.match(message, /cargo install scythe-cli/u);
});
