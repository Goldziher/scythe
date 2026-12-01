"""The console script must prefer the binary and helpers shipped in the platform wheel."""

from pathlib import Path

import pytest
from scythe_sql import cli


def _stage_binary(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> Path:
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    binary = bin_dir / cli._BINARY_NAME
    binary.write_text("#!/bin/sh\necho bundled\n")
    monkeypatch.setattr(cli, "_BIN_DIR", bin_dir)
    return binary


def test_bundled_binary_is_the_file_inside_the_wheel(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
    binary = _stage_binary(monkeypatch, tmp_path)

    assert cli.bundled_binary() == binary


def test_bundled_binary_is_none_for_the_fallback_wheel(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
    empty = tmp_path / "bin"
    empty.mkdir()
    monkeypatch.setattr(cli, "_BIN_DIR", empty)

    assert cli.bundled_binary() is None


def test_main_runs_the_bundled_binary_without_touching_the_downloader(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    binary = _stage_binary(monkeypatch, tmp_path)
    calls: list[tuple[str, list[str]]] = []
    monkeypatch.setattr(cli, "ensure_binary", _must_not_download)
    monkeypatch.setattr(cli.os, "execv", lambda path, argv: calls.append((path, argv)))
    monkeypatch.setattr(cli.sys, "argv", ["scythe", "--version"])

    cli.main()

    assert calls == [(str(binary), [str(binary), "--version"])]


def test_main_prefers_scythe_binary_over_the_bundled_binary(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
    _stage_binary(monkeypatch, tmp_path)
    executed: list[Path] = []
    monkeypatch.setattr(cli, "_run", lambda binary: executed.append(binary) or 0)
    monkeypatch.setenv("SCYTHE_BINARY", "/opt/scythe")

    assert cli.main() == 0
    assert executed == [Path("/opt/scythe")]


def test_main_falls_back_to_the_downloader_without_a_bundled_binary(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    empty = tmp_path / "bin"
    empty.mkdir()
    monkeypatch.setattr(cli, "_BIN_DIR", empty)
    monkeypatch.setattr(cli, "ensure_binary", lambda _version: Path("/cache/scythe"))
    executed: list[Path] = []
    monkeypatch.setattr(cli, "_run", lambda binary: executed.append(binary) or 0)

    assert cli.main() == 0
    assert executed == [Path("/cache/scythe")]


def _must_not_download(_version: str) -> Path:
    raise AssertionError("the bundled binary must be used without invoking the downloader")
