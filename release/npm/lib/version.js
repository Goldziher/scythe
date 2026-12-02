"use strict";

const VERSION_RE = /(\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?)/u;

/**
 * Permissively extracts a semver-ish version string from arbitrary CLI
 * output such as `scythe --version`. The exact output format of the real
 * binary has not been independently pinned by design, so this deliberately
 * does not anchor to the full line -- it just finds the first
 * `MAJOR.MINOR.PATCH[-pre][+build]` token.
 *
 * @param {string} output
 * @returns {string | null}
 */
function extractVersion(output) {
  const match = output.match(VERSION_RE);
  return match ? match[1] : null;
}

/**
 * Refuses to proceed when the package was published with the placeholder
 * `0.0.0` version, which means it was built from a dirty/unversioned
 * checkout and any download URL derived from it would be nonsense.
 *
 * @param {string} version
 * @throws {Error}
 */
function assertRealVersion(version) {
  if (version === "0.0.0") {
    throw new Error(
      "scythe-cli: this package was built incorrectly -- it still carries the placeholder " +
        'version "0.0.0". The publish workflow must inject the real release version before ' +
        "packing. Please report this at https://github.com/Goldziher/scythe/issues.",
    );
  }
}

/**
 * The release version whose GitHub artifacts this package downloads. It is
 * normally the package version; a packaging-only umbrella release pins an
 * older `binaryVersion` so its fallback still resolves a published release.
 *
 * @param {{ version: string, binaryVersion?: string }} pkg
 * @returns {string}
 */
function binaryReleaseVersion(pkg) {
  return pkg.binaryVersion ?? pkg.version;
}

module.exports = { extractVersion, assertRealVersion, binaryReleaseVersion, VERSION_RE };
