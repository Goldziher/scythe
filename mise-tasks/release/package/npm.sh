#!/usr/bin/env bash
#MISE description="Stage the release binaries into the npm platform packages"
#USAGE flag "--local <path>" help="A locally built scythe binary, or a directory holding it and its parser helpers"
#USAGE flag "--artifacts <dir>" help="The published release archives plus scythe_<version>_checksums.txt"
#USAGE flag "--only <target>" help="Stage one platform package only (platform name or Rust triple)"
# shellcheck disable=SC2154 # usage_* are set by mise from the #USAGE lines
set -euo pipefail

local_path="${usage_local:-}"
artifacts="${usage_artifacts:-}"
only="${usage_only:-}"

if [ -n "$local_path" ] && [ -n "$artifacts" ]; then
  echo "release:package:npm: pass either --local or --artifacts, not both" >&2
  exit 2
fi
if [ -z "$local_path" ] && [ -z "$artifacts" ]; then
  echo "release:package:npm: pass --local <path> (host build) or --artifacts <dir> (release archives)" >&2
  exit 2
fi

args=()
if [ -n "$local_path" ]; then args+=(--local "$local_path"); fi
if [ -n "$artifacts" ]; then args+=(--artifacts "$artifacts"); fi
if [ -n "$only" ]; then args+=(--only "$only"); fi

bash release/npm/stage-binaries.sh "${args[@]}"
