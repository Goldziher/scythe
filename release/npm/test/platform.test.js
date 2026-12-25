"use strict";

const assert = require("node:assert/strict");
const { test } = require("node:test");

const { resolveTarget, isMuslLinux, TRIPLES } = require("../lib/platform");

test("resolveTarget maps all four known platform/arch pairs", () => {
  assert.equal(resolveTarget({ platform: "linux", arch: "x64" }).target, "x86_64-unknown-linux-gnu");
  assert.equal(resolveTarget({ platform: "linux", arch: "arm64" }).target, "aarch64-unknown-linux-gnu");
  assert.equal(resolveTarget({ platform: "darwin", arch: "arm64" }).target, "aarch64-apple-darwin");
  assert.equal(resolveTarget({ platform: "win32", arch: "x64" }).target, "x86_64-pc-windows-msvc");
});

test("resolveTarget picks tar.gz for unix and zip for windows, with correct binary name", () => {
  assert.deepEqual(resolveTarget({ platform: "linux", arch: "x64" }), {
    target: "x86_64-unknown-linux-gnu",
    archiveExt: "tar.gz",
    binaryName: "scythe",
  });
  assert.deepEqual(resolveTarget({ platform: "win32", arch: "x64" }), {
    target: "x86_64-pc-windows-msvc",
    archiveExt: "zip",
    binaryName: "scythe.exe",
  });
});

test("resolveTarget hard-fails on musl linux, naming the platform and cargo fallback", () => {
  assert.throws(
    () => resolveTarget({ platform: "linux", arch: "x64", isMusl: () => true }),
    /musl libc.*cargo install scythe-cli/su,
  );
});

test("resolveTarget refuses Intel macOS and points at cargo", () => {
  assert.throws(() => resolveTarget({ platform: "darwin", arch: "x64" }), /Intel macOS.*cargo install scythe-cli/su);
});

function throwingIsMusl() {
  throw new Error("should not be called");
}

test("resolveTarget does not consult isMusl on non-linux platforms", () => {
  assert.doesNotThrow(() => resolveTarget({ platform: "darwin", arch: "arm64", isMusl: throwingIsMusl }));
});

test("resolveTarget falls back to x64 with a warning on win32/arm64", () => {
  const warnings = [];
  const result = resolveTarget({ platform: "win32", arch: "arm64", warn: (msg) => warnings.push(msg) });
  assert.deepEqual(result, { target: "x86_64-pc-windows-msvc", archiveExt: "zip", binaryName: "scythe.exe" });
  assert.equal(warnings.length, 1);
  assert.match(warnings[0], /ARM64/u);
});

test("resolveTarget hard-errors on unknown platform/arch, naming both", () => {
  assert.throws(() => resolveTarget({ platform: "freebsd", arch: "x64" }), /freebsd\/x64/u);
  assert.throws(() => resolveTarget({ platform: "linux", arch: "ia32" }), /linux\/ia32/u);
});

test("isMuslLinux detects absence of glibcVersionRuntime", () => {
  assert.equal(
    isMuslLinux(() => ({ header: {} })),
    true,
  );
  assert.equal(
    isMuslLinux(() => ({ header: { glibcVersionRuntime: "2.35" } })),
    false,
  );
  assert.equal(
    isMuslLinux(() => ({})),
    true,
  );
});

test("TRIPLES has no musl or windows-arm64 entries", () => {
  const keys = Object.keys(TRIPLES);
  assert.equal(
    keys.some((k) => k.includes("musl")),
    false,
  );
  assert.equal(keys.includes("win32-arm64"), false);
});
