#!/usr/bin/env node
"use strict";

// Stamps the release version into the committed 0.0.0 placeholders.
//
// Committed manifests always carry `0.0.0` -- never a real version in git.
// The publish workflow runs this right before staging and publishing, so the
// umbrella, every platform package and the umbrella's exact
// `optionalDependencies` pins all carry the release version. A mismatch
// between any of those would let the umbrella install a binary from another
// release, so the final assertion refuses to finish unless they agree.
//
// Never run this against a checkout you intend to commit.

const fs = require("node:fs");
const path = require("node:path");

const ROOT = __dirname;
const PLATFORMS_DIR = path.join(ROOT, "platforms");
const UMBRELLA = path.join(ROOT, "package.json");

function readJson(file) {
  return JSON.parse(fs.readFileSync(file, "utf8"));
}

function writeJson(file, value) {
  fs.writeFileSync(file, `${JSON.stringify(value, null, 2)}\n`);
}

function platformDirs() {
  return fs
    .readdirSync(PLATFORMS_DIR, { withFileTypes: true })
    .filter((entry) => entry.isDirectory())
    .map((entry) => path.join(PLATFORMS_DIR, entry.name))
    .filter((dir) => fs.existsSync(path.join(dir, "package.json")))
    .toSorted();
}

function fail(message) {
  process.stderr.write(`set-version: ${message}\n`);
  process.exit(1);
}

function main() {
  const version = process.argv[2] || process.env.VERSION || process.env.RELEASE_VERSION;
  if (!version) {
    fail("pass the version as an argument or set VERSION/RELEASE_VERSION");
  }
  if (!/^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/u.test(version)) {
    fail(`"${version}" is not a release version`);
  }
  if (version === "0.0.0") {
    fail("refusing to set the placeholder version 0.0.0");
  }

  const dirs = platformDirs();
  if (dirs.length === 0) {
    fail(`found no platform packages under ${PLATFORMS_DIR}`);
  }

  const umbrella = readJson(UMBRELLA);
  umbrella.version = version;
  umbrella.binaryVersion = version;
  umbrella.optionalDependencies = umbrella.optionalDependencies || {};

  const names = [];
  for (const dir of dirs) {
    const file = path.join(dir, "package.json");
    const manifest = readJson(file);
    manifest.version = version;
    writeJson(file, manifest);
    names.push(manifest.name);
    umbrella.optionalDependencies[manifest.name] = version;
  }

  const pinned = Object.keys(umbrella.optionalDependencies).toSorted();
  const missing = names.filter((name) => !pinned.includes(name));
  const extra = pinned.filter((name) => !names.includes(name));
  if (missing.length > 0 || extra.length > 0) {
    fail(
      [
        missing.length > 0 ? `platform packages missing from optionalDependencies: ${missing.join(", ")}` : "",
        extra.length > 0 ? `optionalDependencies without a platform package: ${extra.join(", ")}` : "",
      ]
        .filter(Boolean)
        .join("; "),
    );
  }
  writeJson(UMBRELLA, umbrella);

  const errors = [];
  const stampedUmbrella = readJson(UMBRELLA);
  for (const dir of dirs) {
    const manifest = readJson(path.join(dir, "package.json"));
    if (manifest.version !== version) {
      errors.push(`${manifest.name} is ${manifest.version}, expected ${version}`);
    }
    if (stampedUmbrella.optionalDependencies[manifest.name] !== version) {
      errors.push(
        `optionalDependencies pins ${manifest.name}@${stampedUmbrella.optionalDependencies[manifest.name]}, expected ${version}`,
      );
    }
  }
  if (stampedUmbrella.version !== version) {
    errors.push(`the umbrella is ${stampedUmbrella.version}, expected ${version}`);
  }
  if (stampedUmbrella.binaryVersion !== version) {
    errors.push(`the umbrella binary version is ${stampedUmbrella.binaryVersion}, expected ${version}`);
  }
  if (errors.length > 0) {
    fail(errors.join("\n"));
  }

  process.stdout.write(`set-version: stamped ${names.length} platform package(s) and the umbrella to ${version}\n`);
}

main();
