#!/usr/bin/env node
"use strict";

// Postinstall download FALLBACK. The primary source of the scythe binary is
// the platform package npm installs from `optionalDependencies` (see
// index.js); when one resolved, this script does nothing and needs no
// network. It downloads only when no platform package is present: optional
// dependencies were skipped, or the host has no platform package (musl Linux,
// Windows arm64). A failed download never fails `npm install`; the launcher
// then prints the install hint.

const os = require("node:os");

const pkg = require("./package.json");
const { downloadedBinaryPath, resolvePlatformBinary } = require("./index.js");
const { isUsableCachedBinary } = require("./lib/cache");
const { parseChecksums, expectedChecksum, verifyChecksum } = require("./lib/checksum");
const { downloadBuffer, downloadText } = require("./lib/download");
const { extractTarGz, extractZip } = require("./lib/extract");
const { resolveTarget, isMuslLinux } = require("./lib/platform");
const { assertRealVersion, binaryReleaseVersion } = require("./lib/version");

const REPO = "https://github.com/Goldziher/scythe";

const log = (message) => process.stderr.write(message);

async function installBinary() {
  const version = binaryReleaseVersion(pkg);
  assertRealVersion(version);

  const { target, archiveExt, binaryName } = resolveTarget({
    platform: process.platform,
    arch: process.arch,
    isMusl: () => (process.platform === "linux" ? isMuslLinux(() => process.report.getReport()) : false),
  });

  const destPath = downloadedBinaryPath({
    env: process.env,
    platform: process.platform,
    homedir: os.homedir(),
    packageVersion: version,
  });

  if (isUsableCachedBinary(destPath, process.platform)) {
    process.stderr.write(`scythe-cli: scythe ${version} already cached at ${destPath}.\n`);
    return;
  }

  const assetName = `scythe-${target}.${archiveExt}`;
  const checksumsName = `scythe_${version}_checksums.txt`;
  const baseUrl = `${REPO}/releases/download/v${version}`;
  const assetUrl = `${baseUrl}/${assetName}`;
  const checksumsUrl = `${baseUrl}/${checksumsName}`;

  process.stderr.write(`scythe-cli: downloading scythe ${version} for ${target}...\n`);

  const checksumsText = await downloadText(checksumsUrl, { log });
  const checksums = parseChecksums(checksumsText);
  const expected = expectedChecksum(checksums, assetName, checksumsUrl);

  const assetBuffer = await downloadBuffer(assetUrl, { log });
  verifyChecksum(assetBuffer, expected, assetUrl);

  // Extraction publishes the binary atomically, already executable, so no
  // partially written or non-runnable file is ever visible at destPath.
  const mode = process.platform === "win32" ? undefined : 0o755;
  if (archiveExt === "zip") {
    await extractZip(assetBuffer, binaryName, destPath, mode);
  } else {
    await extractTarGz(assetBuffer, binaryName, destPath, mode);
  }

  process.stderr.write(`scythe-cli: installed scythe ${version} to ${destPath}\n`);
}

async function main() {
  if (process.env.SCYTHE_SKIP_DOWNLOAD === "1") {
    process.stderr.write("scythe-cli: SCYTHE_SKIP_DOWNLOAD=1 set, skipping binary download.\n");
    return;
  }
  if (process.env.SCYTHE_BINARY) {
    process.stderr.write(`scythe-cli: SCYTHE_BINARY=${process.env.SCYTHE_BINARY} set, skipping binary download.\n`);
    return;
  }
  if (resolvePlatformBinary() !== null) {
    // The platform package supplied the binary; nothing to download.
    return;
  }

  process.stderr.write(
    "scythe-cli: no platform package installed for this host; downloading the release binary instead.\n",
  );
  await installBinary();
}

function run() {
  main().catch((error) => {
    // Exit 0 on purpose: a missing binary is reported by the launcher at run
    // time with the reinstall hint, and failing here would abort the whole
    // install, leaving the user unable to even set SCYTHE_BINARY.
    process.stderr.write(`scythe-cli: fallback download failed: ${error.message}\n`);
    process.stderr.write("scythe-cli: the `scythe` command will report how to install the binary when run.\n");
  });
}

queueMicrotask(run);
