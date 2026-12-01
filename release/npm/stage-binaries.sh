#!/usr/bin/env bash
# Stage the published release archives into the five npm platform packages.
#
#   ./stage-binaries.sh --artifacts <dir> [--only <platform-or-triple>]
#   ./stage-binaries.sh --local <binary-dir-or-binary>
#
# The archives are the *published* ones: the files attached to the GitHub
# release and hashed into scythe_<version>_checksums.txt. Every archive is
# verified against that file before anything is unpacked. Re-building a binary
# here instead would ship bytes the release checksums do not cover.
#
# Each platform package receives the FULL archive contents, not just the
# executable: `scythe audit --cluster-scope` locates the PostgreSQL parser
# helpers beside the running binary, so the helpers, their manifest and the
# notices must travel with it.
#
# `--local` stages one locally built binary (or a directory holding the binary
# and its helpers) for the host platform, which is how the packaging is
# exercised without a release.
set -euo pipefail

PACKAGE_DIR="$(cd "$(dirname "$0")" && pwd)"
INVOCATION_DIR="$PWD"
REPO_ROOT="$(cd "$PACKAGE_DIR/../.." && pwd)"
LICENSE_FILE="$REPO_ROOT/LICENSE"

# ~keep Resolve through the package directory instead of interpolating an
# ~keep absolute path: Git Bash on Windows reports `/d/a/...`, which Node cannot
# ~keep resolve. `cd` plus a relative require works on every runner.
VERSION="$(cd "$PACKAGE_DIR" && node -p "require('./package.json').version")"

# platform-package-dir:release-triple
TARGETS=(
  "darwin-arm64:aarch64-apple-darwin"
  "darwin-x64:x86_64-apple-darwin"
  "linux-arm64-gnu:aarch64-unknown-linux-gnu"
  "linux-x64-gnu:x86_64-unknown-linux-gnu"
  "win32-x64:x86_64-pc-windows-msvc"
)

# Members every archive carries, whichever target it belongs to.
COMMON_MEMBERS=(LICENSE README.md CHANGELOG.md PARSER_PROTOCOL.md)
# Members a POSIX archive carries in addition.
POSIX_MEMBERS=(scythe-pg15-parser scythe-pg18-parser pg-parser-manifest.json)

usage() {
  echo "usage: $0 --artifacts <dir> [--only <platform-or-triple>] | --local <binary-dir-or-binary>" >&2
  exit 2
}

MODE=""
ARG=""
ONLY=""
while [ "$#" -gt 0 ]; do
  case "$1" in
  --artifacts | --local)
    [ "$#" -ge 2 ] || usage
    MODE="$1"
    ARG="$2"
    shift 2
    ;;
  --only)
    [ "$#" -ge 2 ] || usage
    ONLY="$2"
    shift 2
    ;;
  *) usage ;;
  esac
done
[ -n "$MODE" ] && [ -n "$ARG" ] || usage
[ "$MODE" != "--local" ] || [ -z "$ONLY" ] || usage

# ~keep Git Bash hands over a Windows path (`D:\a\...`, and `$GITHUB_WORKSPACE`
# ~keep is exactly that). The rest of this script treats `/...` as absolute, so
# ~keep convert first; `cygpath` only exists on MSYS/Cygwin and leaves a POSIX
# ~keep path unchanged.
if command -v cygpath >/dev/null 2>&1; then
  ARG="$(cygpath -u "$ARG")"
fi

# Resolve the caller's path against the directory the script was invoked from,
# before anything changes directory.
[[ "$ARG" == /* ]] || ARG="$INVOCATION_DIR/$ARG"

# Every platform package and every optionalDependencies pin must carry the
# umbrella's version, or the umbrella would install binaries from another release.
check_versions() {
  (
    cd "$PACKAGE_DIR" && node - . "$VERSION" "${TARGETS[@]}" <<'JS'
const path = require("node:path");
const [root, version, ...targets] = process.argv.slice(2);
const umbrella = require(path.resolve(root, "package.json"));
const pins = umbrella.optionalDependencies || {};
const errors = [];
const names = new Set();
for (const target of targets) {
  const dir = target.split(":")[0];
  const pkg = require(path.resolve(root, "platforms", dir, "package.json"));
  names.add(pkg.name);
  if (pkg.version !== version) errors.push(`${pkg.name} is ${pkg.version}, expected ${version}`);
  if (pins[pkg.name] !== version) errors.push(`optionalDependencies pins ${pkg.name}@${pins[pkg.name]}, expected ${version}`);
}
for (const name of Object.keys(pins)) {
  if (!names.has(name)) errors.push(`optionalDependencies names ${name}, which has no platform package`);
}
if (errors.length > 0) {
  console.error(errors.map((e) => `error: ${e}`).join("\n"));
  process.exit(1);
}
JS
  )
}

sha256_check() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum -c -
  else
    shasum -a 256 -c -
  fi
}

archive_name() {
  local triple="$1"
  if [[ "$triple" == *windows* ]]; then
    echo "scythe-$triple.zip"
  else
    echo "scythe-$triple.tar.gz"
  fi
}

manifest_path() {
  echo "$1/scythe_${VERSION}_checksums.txt"
}

verify_archive() {
  local archive_dir="$1" triple="$2"
  local manifest archive line
  manifest="$(manifest_path "$archive_dir")"
  [[ -f "$manifest" ]] || {
    echo "error: missing checksum manifest $manifest" >&2
    return 1
  }
  archive="$(archive_name "$triple")"
  line="$(awk -v name="$archive" '$2 == name || $2 == "*" name { print; exit }' "$manifest")"
  [[ -n "$line" ]] || {
    echo "error: $manifest lists no checksum for $archive" >&2
    return 1
  }
  (cd "$archive_dir" && sha256_check <<<"$line" >/dev/null) || {
    echo "error: $archive does not match $manifest" >&2
    return 1
  }
  echo "  ✓ $archive matches $(basename "$manifest")"
}

zip_extract() {
  local archive="$1" dest="$2"
  local python_bin archive_arg dest_arg
  python_bin="$(command -v python3 || command -v python)"
  archive_arg="$archive"
  dest_arg="$dest"
  # ~keep Python is a native Windows binary under Git Bash: it cannot open an
  # ~keep MSYS `/d/...` path, so hand it the Windows spelling.
  if command -v cygpath >/dev/null 2>&1; then
    archive_arg="$(cygpath -w "$archive")"
    dest_arg="$(cygpath -w "$dest")"
  fi
  "$python_bin" -m zipfile -e "$archive_arg" "$dest_arg"
}

prepare_dest() {
  local name="$1"
  local dest="$PACKAGE_DIR/platforms/$name/bin"
  rm -rf "$dest"
  mkdir -p "$dest"
  [[ -f "$LICENSE_FILE" ]] || {
    echo "error: missing license file $LICENSE_FILE" >&2
    return 1
  }
  cp "$LICENSE_FILE" "$PACKAGE_DIR/platforms/$name/LICENSE"
  echo "$dest"
}

assert_binary() {
  local dest="$1" triple="$2"
  if [[ "$triple" == *windows* ]]; then
    [[ -f "$dest/scythe.exe" ]] || {
      echo "error: $triple archive contained no scythe.exe" >&2
      return 1
    }
    chmod +x "$dest/scythe.exe" 2>/dev/null || true
  else
    [[ -x "$dest/scythe" ]] || {
      echo "error: $triple archive contained no executable scythe" >&2
      return 1
    }
  fi
}

assert_members() {
  local dest="$1" triple="$2"
  local members=("${COMMON_MEMBERS[@]}") missing=() member

  assert_binary "$dest" "$triple" || return 1
  if [[ "$triple" == *windows* ]]; then
    members=("PARSER_HELPERS_UNAVAILABLE.txt" "${members[@]}")
  else
    members=("${POSIX_MEMBERS[@]}" "${members[@]}")
    if [ "${SCYTHE_ALLOW_MISSING_HELPERS:-0}" = "1" ]; then
      # ~keep Re-runs of releases older than 0.20.0 carry no parser helpers; the
      # ~keep publish job sets this only for those tags.
      members=("${COMMON_MEMBERS[@]}")
    fi
  fi

  for member in "${members[@]}"; do
    [[ -e "$dest/$member" ]] || missing+=("$member")
  done
  if [ "${#missing[@]}" -ne 0 ]; then
    echo "error: $triple archive is missing ${missing[*]}" >&2
    return 1
  fi
}

stage_from_archive() {
  local name="$1" triple="$2" archive_dir="$3"
  local dest archive
  dest="$(prepare_dest "$name")"
  archive="$archive_dir/$(archive_name "$triple")"

  if [[ "$triple" == *windows* ]]; then
    zip_extract "$archive" "$dest"
  else
    tar xzf "$archive" -C "$dest"
  fi
  assert_members "$dest" "$triple"
  echo "  ✓ $name ← $(basename "$archive") ($(find "$dest" -maxdepth 1 -type f | wc -l | tr -d ' ') files)"
}

selected_targets() {
  local target name triple
  for target in "${TARGETS[@]}"; do
    name="${target%%:*}"
    triple="${target##*:}"
    if [ -z "$ONLY" ] || [ "$ONLY" = "$name" ] || [ "$ONLY" = "$triple" ]; then
      selected+=("$target")
    fi
  done
}

check_versions

if [[ "$MODE" == "--artifacts" ]]; then
  [[ -d "$ARG" ]] || {
    echo "error: not a directory: $ARG" >&2
    exit 1
  }
  ARCHIVE_DIR="$(cd "$ARG" && pwd)"
  selected=()
  selected_targets
  [ "${#selected[@]}" -gt 0 ] || {
    echo "error: --only '$ONLY' matches no release target" >&2
    exit 1
  }
  echo "Staging scythe $VERSION binaries from $ARCHIVE_DIR"
  for target in "${selected[@]}"; do
    verify_archive "$ARCHIVE_DIR" "${target##*:}"
  done
  for target in "${selected[@]}"; do
    stage_from_archive "${target%%:*}" "${target##*:}" "$ARCHIVE_DIR"
  done
  exit 0
fi

# --local: one binary (or a directory of them), for testing the packaging end
# to end without a release.
name=""
case "$(uname -s)/$(uname -m)" in
Darwin/arm64) name="darwin-arm64" ;;
Darwin/x86_64) name="darwin-x64" ;;
Linux/aarch64) name="linux-arm64-gnu" ;;
Linux/x86_64) name="linux-x64-gnu" ;;
MINGW* | MSYS* | CYGWIN*) name="win32-x64" ;;
*)
  echo "error: --local has no platform package for $(uname -s)/$(uname -m)" >&2
  exit 1
  ;;
esac
triple=""
for target in "${TARGETS[@]}"; do
  [ "${target%%:*}" = "$name" ] && triple="${target##*:}"
done

dest="$(prepare_dest "$name")"
if [ -d "$ARG" ]; then
  cp -R "$ARG/." "$dest/"
  echo "  ✓ $name ← $ARG (local build directory; host platform only)"
else
  [ -x "$ARG" ] || {
    echo "error: not an executable: $ARG" >&2
    exit 1
  }
  cp "$ARG" "$dest/$(basename "$ARG")"
  chmod +x "$dest/$(basename "$ARG")"
  echo "  ✓ $name ← $ARG (local build; host platform only)"
fi
# A local build may be the executable alone; helpers are only guaranteed when a
# directory holding the packaged set was passed.
assert_binary "$dest" "$triple"
