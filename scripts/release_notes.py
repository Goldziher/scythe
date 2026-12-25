#!/usr/bin/env python3
"""Print the CHANGELOG.md section of one release, for use as GitHub release notes.

Usage: python3 scripts/release_notes.py <tag-or-version> [CHANGELOG.md]

Prints the body under the matching `## [X.Y.Z]` heading (the heading itself is omitted) up to the
next `## ` heading. Exits 1, printing nothing, when the section is missing or empty, so the caller
can fall back to generated notes.
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

# GitHub rejects release bodies longer than this.
BODY_LIMIT = 125_000
DEFAULT_CHANGELOG = Path(__file__).resolve().parent.parent / "CHANGELOG.md"


def section(changelog: str, version: str) -> str | None:
    version = version.removeprefix("v")
    heading = re.compile(rf"^## \[{re.escape(version)}\](?:\s|$)")
    lines = changelog.splitlines()
    start = next((i for i, line in enumerate(lines) if heading.match(line)), None)
    if start is None:
        return None
    end = next((i for i in range(start + 1, len(lines)) if lines[i].startswith("## ")), len(lines))
    body = "\n".join(lines[start + 1 : end]).strip()
    return body or None


def main(argv: list[str]) -> int:
    if len(argv) not in (2, 3):
        print(__doc__, file=sys.stderr)
        return 2
    path = Path(argv[2]) if len(argv) == 3 else DEFAULT_CHANGELOG
    try:
        text = path.read_text(encoding="utf-8")
    except OSError as error:
        print(f"cannot read {path}: {error}", file=sys.stderr)
        return 1
    body = section(text, argv[1])
    if body is None:
        print(f"no CHANGELOG section for {argv[1]}", file=sys.stderr)
        return 1
    if len(body) > BODY_LIMIT:
        notice = f"\n\nTruncated; see CHANGELOG.md at {argv[1]} for the full notes."
        # Cut at a line boundary; -1 leaves room for the newline print() adds.
        budget = BODY_LIMIT - len(notice) - 1
        end = body.rfind("\n", 0, budget)
        body = body[: budget if end == -1 else end] + notice
    print(body)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
