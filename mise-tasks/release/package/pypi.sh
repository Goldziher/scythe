#!/usr/bin/env bash
#MISE description="Build the scythe-sql platform wheels and the download-fallback wheel"
#USAGE flag "--local <path>" help="A locally built scythe binary, or a directory holding it and its parser helpers"
#USAGE flag "--artifacts <dir>" help="The published release archives plus scythe_<version>_checksums.txt"
#USAGE flag "--only <target>" help="Build one wheel only (Rust triple or 'fallback')"
#USAGE flag "--no-fallback" help="Skip the py3-none-any fallback wheel"
# shellcheck disable=SC2154 # usage_* are set by mise from the #USAGE lines
set -euo pipefail

local_path="${usage_local:-}"
artifacts="${usage_artifacts:-}"
only="${usage_only:-}"

if [ -n "$local_path" ] && [ -n "$artifacts" ]; then
  echo "release:package:pypi: pass either --local or --artifacts, not both" >&2
  exit 2
fi
if [ -z "$local_path" ] && [ -z "$artifacts" ]; then
  echo "release:package:pypi: pass --local <path> (host build) or --artifacts <dir> (release archives)" >&2
  exit 2
fi

args=()
if [ -n "$local_path" ]; then args+=(--local "$local_path"); fi
if [ -n "$artifacts" ]; then args+=(--artifacts "$artifacts"); fi
if [ -n "$only" ]; then args+=(--only "$only"); fi
if [ "${usage_no_fallback:-false}" = "true" ]; then
  args+=(--no-fallback)
fi

# ~keep build_wheels.py invokes `python -m build --no-isolation`, so the
# ~keep interpreter needs `build` and `hatchling`; uv provides a throwaway
# ~keep environment instead of requiring them in the pinned toolchain.
uv run --no-project --with build --with hatchling python release/pypi/build_wheels.py "${args[@]}"
