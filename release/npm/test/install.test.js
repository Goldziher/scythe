"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const path = require("node:path");
const { test } = require("node:test");

const INSTALL_SCRIPT = path.join(__dirname, "..", "install.js");

function runInstall(env) {
  // Isolate the test from the caller's environment: the smoke job runs
  // `SCYTHE_SKIP_DOWNLOAD=1 pnpm test`, and inheriting that would make the
  // `SCYTHE_BINARY` case take the skip branch instead of the one under test.
  const inherited = { ...process.env };
  delete inherited.SCYTHE_SKIP_DOWNLOAD;
  delete inherited.SCYTHE_BINARY;
  return spawnSync(process.execPath, [INSTALL_SCRIPT], {
    encoding: "utf8",
    env: { ...inherited, ...env },
  });
}

test("install.js skips the download when SCYTHE_SKIP_DOWNLOAD=1", () => {
  const result = runInstall({ SCYTHE_SKIP_DOWNLOAD: "1" });

  assert.equal(result.status, 0);
  assert.match(result.stderr, /SCYTHE_SKIP_DOWNLOAD=1 set, skipping binary download/u);
});

test("install.js skips the download when SCYTHE_BINARY points at a binary", () => {
  const result = runInstall({ SCYTHE_BINARY: "/opt/scythe" });

  assert.equal(result.status, 0);
  assert.match(result.stderr, /SCYTHE_BINARY=\/opt\/scythe set, skipping binary download/u);
});
