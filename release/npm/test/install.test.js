"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const path = require("node:path");
const { test } = require("node:test");

const INSTALL_SCRIPT = path.join(__dirname, "..", "install.js");

function runInstall(env) {
  return spawnSync(process.execPath, [INSTALL_SCRIPT], {
    encoding: "utf8",
    env: { ...process.env, ...env },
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
