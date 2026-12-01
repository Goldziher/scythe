"""Entry point installed as the `scythe` console script.

The binary comes from one of three places, in order:

1. ``SCYTHE_BINARY``. An explicit path always wins; it is the documented escape
   hatch for a binary the user manages themselves.
2. The platform wheel. Each published platform wheel carries the full release
   archive contents under ``scythe_sql/bin/`` -- the binary, the PostgreSQL
   parser helpers, their manifest and the notices -- so nothing is downloaded
   and the wheel hash pip already verified covers the binaries. The helpers sit
   beside the binary because ``scythe audit --cluster-scope`` looks for them
   there.
3. The download fallback. The pure-Python ``py3-none-any`` wheel, which pip
   picks only when no platform wheel matches the host, carries no binary;
   ``scythe_sql.download`` fetches the release archive on first run and caches
   it outside ``site-packages``.

Either way this module execs the resolved binary, forwarding argv and letting
the kernel propagate the exit code.
"""

import os
import sys
from pathlib import Path

from scythe_sql import __version__
from scythe_sql.download import ensure_binary
from scythe_sql.errors import ScytheSqlError

_BIN_DIR = Path(__file__).resolve().parent / "bin"
_BINARY_NAME = "scythe.exe" if os.name == "nt" else "scythe"


def bundled_binary() -> Path | None:
    """Return the binary shipped in this platform wheel, or ``None`` for the fallback wheel."""
    candidate = _BIN_DIR / _BINARY_NAME
    return candidate if candidate.is_file() else None


def _run(binary_path: Path) -> int:
    """Exec (POSIX) or spawn (Windows) the resolved binary with the current argv."""
    argv = [str(binary_path), *sys.argv[1:]]

    # Windows has no real exec: its `os.execv` spawns a new process and kills
    # this one, so the shell regains control immediately with exit code 0 while
    # scythe is still running. Every failure would be reported as success --
    # `scythe check` could never fail a Windows CI job. Wait on a child instead
    # and hand back its status.
    if os.name == "nt":
        import subprocess  # noqa: PLC0415 -- POSIX execs and never needs this

        try:
            return subprocess.run(argv, check=False).returncode  # noqa: S603 -- resolved via the wheel or our cache
        except OSError as exc:
            print(f"scythe-sql: failed to execute {binary_path}: {exc}", file=sys.stderr)
            return 1

    # POSIX: exec is strictly better than spawning -- no extra process sits in
    # the tree, and signals reach scythe directly rather than this wrapper.
    try:
        os.execv(str(binary_path), argv)  # noqa: S606 -- resolved via the wheel or our cache
    except OSError as exc:
        print(f"scythe-sql: failed to execute {binary_path}: {exc}", file=sys.stderr)
        return 1


def main() -> int:
    """Resolves the pinned scythe binary and execs it with the current argv."""
    override = os.environ.get("SCYTHE_BINARY")
    binary_path = Path(override) if override else bundled_binary()
    if binary_path is not None:
        return _run(binary_path)

    try:
        binary_path = ensure_binary(__version__)
    except ScytheSqlError as exc:
        # Every error in this hierarchy already carries the `scythe-sql:` prefix
        # and its own remediation advice; re-wrapping it below would double the
        # prefix. Catching the shared base rather than naming subclasses is what
        # keeps checksum and platform failures on this branch as they are added.
        print(str(exc), file=sys.stderr)
        return 1
    except Exception as exc:  # noqa: BLE001 -- surface any unexpected failure with context
        print(f"scythe-sql: failed to resolve the scythe binary: {exc}", file=sys.stderr)
        return 1

    return _run(binary_path)


if __name__ == "__main__":
    sys.exit(main())
