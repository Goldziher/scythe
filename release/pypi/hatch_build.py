"""Hatchling hooks that turn the wheel into a platform wheel or the download fallback.

``build_wheels.py`` invokes the backend once per release target with
``SCYTHE_WHEEL_TAG`` and ``SCYTHE_WHEEL_DIR`` set: the build hook stamps the
wheel with that platform tag and embeds the full release archive contents, and
the metadata hook declares no dependencies. With neither set, the result is the
pure-Python ``py3-none-any`` fallback wheel, which downloads the binary on
first run and so depends on ``certifi``.
"""

from __future__ import annotations

import os
from pathlib import Path
from typing import Any

from hatchling.builders.hooks.plugin.interface import BuildHookInterface
from hatchling.metadata.plugin.interface import MetadataHookInterface

TAG_VARIABLE = "SCYTHE_WHEEL_TAG"
DIR_VARIABLE = "SCYTHE_WHEEL_DIR"

FALLBACK_DEPENDENCIES = ["certifi>=2024.2.2"]


def _platform_build() -> tuple[str, Path] | None:
    tag = os.environ.get(TAG_VARIABLE)
    directory = os.environ.get(DIR_VARIABLE)
    if not tag and not directory:
        return None
    if not (tag and directory):
        message = f"{TAG_VARIABLE} and {DIR_VARIABLE} must be set together"
        raise ValueError(message)
    return tag, Path(directory)


def _binary_name(tag: str) -> str:
    return "scythe.exe" if tag.startswith("win") else "scythe"


class CustomMetadataHook(MetadataHookInterface):
    """Declare the downloader's dependency only on the fallback wheel."""

    PLUGIN_NAME = "custom"

    def update(self, metadata: dict[str, Any]) -> None:
        metadata["dependencies"] = [] if _platform_build() else list(FALLBACK_DEPENDENCIES)


class CustomBuildHook(BuildHookInterface):
    """Stamp the wheel with a platform tag and embed the release contents."""

    PLUGIN_NAME = "custom"

    def initialize(self, version: str, build_data: dict[str, Any]) -> None:
        platform_build = _platform_build()
        if platform_build is None:
            return
        tag, directory = platform_build

        if not directory.is_dir():
            message = f"{DIR_VARIABLE} is not a directory: {directory}"
            raise FileNotFoundError(message)

        present = {path.name for path in directory.iterdir() if path.is_file()}
        missing = [name for name in (_binary_name(tag),) if name not in present]
        if missing:
            message = f"{directory} is missing {', '.join(missing)}"
            raise FileNotFoundError(message)

        build_data["pure_python"] = False
        build_data["infer_tag"] = False
        build_data["tag"] = f"py3-none-{tag}"
        for path in sorted(directory.iterdir()):
            if path.is_file():
                build_data["force_include"][str(path)] = f"scythe_sql/bin/{path.name}"
