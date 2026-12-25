"use strict";

// Resolves the native scythe binary for this host.
//
// Three sources, in order:
//
// 1. SCYTHE_BINARY. An explicit path always wins; it is the documented escape
//    hatch for a binary the user manages themselves.
// 2. The platform package. Each of the four packages listed under
//    `optionalDependencies` ships the full release archive contents (the
//    binary, the parser helpers, the manifest and the notices), and npm
//    installs only the one whose `os`/`cpu`/`libc` match the host. No network
//    is needed beyond the registry, so this works in sandboxes and offline
//    mirrors, and the registry's integrity hashes cover the binaries.
// 3. The download fallback. When no platform package is present (optional
//    dependencies were skipped, or the host has no package, such as musl
//    Linux or Windows arm64), `install.js` fetches the release archive from
//    GitHub, verifies it against the release checksums and places the binary
//    in the cache directory.

const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");

const { cachedBinaryPath, isUsableCachedBinary } = require("./lib/cache");
const { INTEL_MAC_UNSUPPORTED } = require("./lib/platform");
const { binaryReleaseVersion } = require("./lib/version");
const pkg = require("./package.json");
const binaryVersion = binaryReleaseVersion(pkg);

// One entry per release target. `libc` only matters on Linux: the Linux
// binaries are glibc-linked and fail to start on musl.
const PLATFORM_PACKAGES = [
  { pkg: "scythe-cli-darwin-arm64", platform: "darwin", arch: "arm64", libc: null },
  { pkg: "scythe-cli-linux-arm64-gnu", platform: "linux", arch: "arm64", libc: "glibc" },
  { pkg: "scythe-cli-linux-x64-gnu", platform: "linux", arch: "x64", libc: "glibc" },
  { pkg: "scythe-cli-windows-x64", platform: "win32", arch: "x64", libc: null },
];

/** Name of the executable inside a platform package's bin/ directory. */
function binaryNameFor(platform) {
  return platform === "win32" ? "scythe.exe" : "scythe";
}

function defaultReport() {
  return typeof process.report?.getReport === "function" ? process.report.getReport() : null;
}

/**
 * Report whether a Linux host runs glibc or musl.
 *
 * `process.report.getReport().header.glibcVersionRuntime` is present only when
 * the running Node was linked against glibc. When the report is unavailable
 * the host is assumed glibc, matching `lib/platform.js`, so a broken report
 * never turns a supported host into a fallback download.
 */
function detectLibc(platform = process.platform, report = defaultReport) {
  if (platform !== "linux") return null;
  try {
    const data = report();
    if (data && data.header && data.header.glibcVersionRuntime) return "glibc";
    if (data) return "musl";
  } catch {
    // Fall through to the default below.
  }
  return "glibc";
}

/** The platform packages that could serve a host, in preference order. */
function selectPlatformPackages({ platform, arch, libc, packages = PLATFORM_PACKAGES }) {
  return packages
    .filter(
      (entry) => entry.platform === platform && entry.arch === arch && (entry.libc === null || entry.libc === libc),
    )
    .map((entry) => entry.pkg);
}

/** The platform packages that could serve the running host. */
function candidatePackages(options = {}) {
  const platform = options.platform ?? process.platform;
  const arch = options.arch ?? process.arch;
  const libc = options.libc ?? detectLibc(platform, options.report);
  return selectPlatformPackages({ platform, arch, libc, packages: options.packages });
}

/** Absolute path of the binary from an installed platform package, or `null`. */
function resolvePlatformBinary(options = {}) {
  const platform = options.platform ?? process.platform;
  const resolvePackageJson = options.resolvePackageJson ?? ((name) => require.resolve(`${name}/package.json`));
  const exists = options.exists ?? fs.existsSync;

  for (const pkg of candidatePackages(options)) {
    let packageJson;
    try {
      packageJson = resolvePackageJson(pkg);
    } catch {
      continue;
    }
    const candidate = path.join(path.dirname(packageJson), "bin", binaryNameFor(platform));
    if (exists(candidate)) return candidate;
  }
  return null;
}

/** Absolute path where the download fallback places the binary. */
function downloadedBinaryPath(options = {}) {
  const platform = options.platform ?? process.platform;
  return cachedBinaryPath({
    env: options.env ?? process.env,
    platform,
    homedir: options.homedir ?? os.homedir(),
    version: options.packageVersion ?? binaryVersion,
    binaryName: binaryNameFor(platform),
  });
}

/** Absolute path of the binary the download fallback placed, or `null`. */
function resolveDownloadedBinary(options = {}) {
  const platform = options.platform ?? process.platform;
  const candidate = downloadedBinaryPath(options);
  const statSync = options.statSync ?? fs.statSync;
  return isUsableCachedBinary(candidate, platform, statSync) ? candidate : null;
}

/** The binary to run: SCYTHE_BINARY, then the platform package, then the downloaded one. */
function resolveBinaryPath(options = {}) {
  const env = options.env ?? process.env;
  if (env.SCYTHE_BINARY) return env.SCYTHE_BINARY;
  return resolvePlatformBinary(options) ?? resolveDownloadedBinary(options);
}

/** Explain why no binary was found and how to get one. */
function missingBinaryMessage(options = {}) {
  const platform = options.platform ?? process.platform;
  const arch = options.arch ?? process.arch;
  if (platform === "darwin" && arch === "x64") {
    return `${INTEL_MAC_UNSUPPORTED}\nAlready have a binary? Point SCYTHE_BINARY at it.`;
  }
  const libc = options.libc ?? detectLibc(platform, options.report);
  const host = `${platform}/${arch}${libc ? ` (${libc})` : ""}`;
  const expected = candidatePackages({ ...options, platform, arch, libc });
  const source =
    expected.length === 0
      ? `No platform package is published for ${host}, and the download fallback did not install a binary.`
      : `The platform package for ${host} (${expected.join(", ")}) is not installed, ` +
        "and the download fallback did not install a binary.";

  return [
    `scythe-cli: the native scythe binary is missing. ${source}`,
    "",
    "Reinstall with optional dependencies enabled (the platform package needs no download),",
    "or install scythe with cargo instead:",
    "  cargo install scythe-cli",
  ].join("\n");
}

module.exports = {
  PLATFORM_PACKAGES,
  binaryNameFor,
  candidatePackages,
  detectLibc,
  downloadedBinaryPath,
  missingBinaryMessage,
  resolveBinaryPath,
  resolveDownloadedBinary,
  resolvePlatformBinary,
  selectPlatformPackages,
};
