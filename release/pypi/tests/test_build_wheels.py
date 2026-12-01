"""Unit tests for the wheel builder's archive staging and tagging helpers."""

import importlib.util
import io
import sys
import tarfile
import tempfile
from pathlib import Path

import pytest

BUILD_WHEELS = Path(__file__).resolve().parent.parent / "build_wheels.py"
_spec = importlib.util.spec_from_file_location("scythe_build_wheels", BUILD_WHEELS)
assert _spec is not None and _spec.loader is not None
build_wheels = importlib.util.module_from_spec(_spec)
sys.modules[_spec.name] = build_wheels
_spec.loader.exec_module(build_wheels)


def test_release_version_converts_the_pep_440_rc_spelling() -> None:
    assert build_wheels.release_version("0.21.0rc1") == "0.21.0-rc.1"
    assert build_wheels.release_version("0.21.0-rc.1") == "0.21.0-rc.1"
    assert build_wheels.release_version("0.21.0") == "0.21.0"


@pytest.mark.parametrize("name", ["scythe", "scythe-pg15-parser", "pg-parser-manifest.json", "LICENSE"])
def test_safe_member_accepts_the_flat_archive_layout(name: str) -> None:
    assert build_wheels._safe_member(name) is True


@pytest.mark.parametrize("name", ["../scythe", "/tmp/scythe", "dir/scythe", "", ".."])
def test_safe_member_rejects_traversal_and_nested_entries(name: str) -> None:
    assert build_wheels._safe_member(name) is False


def _make_tar_gz(destination: Path, members: dict[str, bytes]) -> Path:
    archive = destination / "scythe-x86_64-unknown-linux-gnu.tar.gz"
    with tarfile.open(archive, "w:gz") as tar:
        for name, payload in members.items():
            info = tarfile.TarInfo(name)
            info.size = len(payload)
            info.mode = 0o755
            tar.addfile(info, io.BytesIO(payload))
    return archive


def test_extract_archive_stages_the_full_release_not_just_the_binary() -> None:
    target = next(t for t in build_wheels.TARGETS if t.triple == "x86_64-unknown-linux-gnu")
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        archive = _make_tar_gz(
            root,
            {
                "scythe": b"binary",
                "scythe-pg15-parser": b"helper15",
                "scythe-pg18-parser": b"helper18",
                "pg-parser-manifest.json": b"{}",
                "THIRD_PARTY_LICENSES.txt": b"licenses",
                "PARSER_PROTOCOL.md": b"protocol",
                "CHANGELOG.md": b"changes",
                "LICENSE": b"MIT",
                "README.md": b"readme",
            },
        )

        binary = build_wheels.extract_archive(archive, target, root / "staged")

        assert binary.name == "scythe"
        assert binary.stat().st_mode & 0o777 == 0o755
        staged = {path.name for path in (root / "staged").iterdir()}
        assert staged == {
            "scythe",
            "scythe-pg15-parser",
            "scythe-pg18-parser",
            "pg-parser-manifest.json",
            "THIRD_PARTY_LICENSES.txt",
            "PARSER_PROTOCOL.md",
            "CHANGELOG.md",
            "LICENSE",
            "README.md",
        }, "the wheel must carry the helpers and notices, not only the executable"


def test_extract_archive_fails_when_the_binary_is_absent() -> None:
    target = next(t for t in build_wheels.TARGETS if t.triple == "x86_64-unknown-linux-gnu")
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        archive = _make_tar_gz(root, {"LICENSE": b"MIT"})

        with pytest.raises(SystemExit, match="contains no scythe"):
            build_wheels.extract_archive(archive, target, root / "staged")


def test_extract_archive_rejects_an_archive_that_dropped_the_helpers(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.delenv("SCYTHE_ALLOW_MISSING_HELPERS", raising=False)
    target = next(t for t in build_wheels.TARGETS if t.triple == "x86_64-unknown-linux-gnu")
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        archive = _make_tar_gz(root, {"scythe": b"binary", "LICENSE": b"MIT"})

        with pytest.raises(SystemExit, match="missing scythe-pg15-parser"):
            build_wheels.extract_archive(archive, target, root / "staged")


def test_extract_archive_allows_a_pre_0_20_archive_when_flagged(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("SCYTHE_ALLOW_MISSING_HELPERS", "1")
    target = next(t for t in build_wheels.TARGETS if t.triple == "x86_64-unknown-linux-gnu")
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        archive = _make_tar_gz(root, {"scythe": b"binary", "LICENSE": b"MIT"})

        assert build_wheels.extract_archive(archive, target, root / "staged").name == "scythe"


def test_platform_tags_match_the_release_matrix() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        binary = Path(tmp) / "scythe"
        binary.write_bytes(b"\x7fELF no symbols here")
        tags = {target.triple: build_wheels.platform_tag(target, binary) for target in build_wheels.TARGETS}

    assert tags["aarch64-apple-darwin"] == "macosx_11_0_arm64"
    assert tags["x86_64-apple-darwin"] == "macosx_10_12_x86_64"
    assert tags["x86_64-pc-windows-msvc"] == "win_amd64"
    assert tags["x86_64-unknown-linux-gnu"] == "manylinux_2_28_x86_64"
    assert tags["aarch64-unknown-linux-gnu"] == "manylinux_2_28_aarch64"


def test_platform_tag_reads_the_glibc_floor_out_of_the_binary() -> None:
    target = next(t for t in build_wheels.TARGETS if t.triple == "x86_64-unknown-linux-gnu")
    with tempfile.TemporaryDirectory() as tmp:
        binary = Path(tmp) / "scythe"
        binary.write_bytes(b"GLIBC_2.17 GLIBC_2.34 GLIBC_2.28")

        assert build_wheels.platform_tag(target, binary) == "manylinux_2_34_x86_64"
