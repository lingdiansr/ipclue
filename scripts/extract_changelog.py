#!/usr/bin/env python3
"""Extract one released version section from CHANGELOG.md for a GitHub Release body."""

from __future__ import annotations

import argparse
import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
CHANGELOG = ROOT / "CHANGELOG.md"

SECTION_HEADING_RE = re.compile(
    r"^## \[([^\]]+)\](?: - (\d{4}-\d{2}-\d{2}))?[ \t]*$", re.MULTILINE
)
LINK_DEF_RE = re.compile(r"^\[([^\]]+)\]:[ \t]*(\S+)[ \t]*$", re.MULTILINE)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("version", help="release version or tag, e.g. v0.3.3")
    parser.add_argument(
        "--changelog",
        type=pathlib.Path,
        default=CHANGELOG,
        help="path to CHANGELOG.md (default: repository CHANGELOG.md)",
    )
    parser.add_argument(
        "--check-latest",
        action="store_true",
        help="require the first non-Unreleased section to be the requested version",
    )
    args = parser.parse_args()

    version = args.version.strip().lstrip("v")
    text = args.changelog.read_text()

    headings = list(SECTION_HEADING_RE.finditer(text))
    if args.check_latest:
        latest = next(
            (heading for heading in headings if heading.group(1) != "Unreleased"), None
        )
        if latest is not None and latest.group(1) != version:
            raise SystemExit(
                f"latest CHANGELOG section is {latest.group(1)}, expected {version}"
            )
    for index, heading in enumerate(headings):
        if args.check_latest and heading.group(1) == "Unreleased":
            continue
        if heading.group(1) != version:
            continue
        start = heading.end()
        next_heading = headings[index + 1].start() if index + 1 < len(headings) else len(text)
        link_match = LINK_DEF_RE.search(text, start)
        end = min(next_heading, link_match.start()) if link_match else next_heading
        body = text[start:end].strip()
        if not body:
            raise SystemExit(f"CHANGELOG section for {version} is empty")
        print(body)
        link = re.search(
            r"^\[" + re.escape(version)
            + r"\]:[ \t]*(\S+/compare/([^/\s]+)\.\.\.([^/\s]+))[ \t]*$",
            text,
            re.MULTILINE,
        )
        if link and link.group(3) == f"v{version}":
            url = link.group(1)
            previous = link.group(2)
            print(f"\n**Full Changelog**: [{previous} -> v{version}]({url})")
        return

    raise SystemExit(f"CHANGELOG.md has no section for version {version}")


if __name__ == "__main__":
    try:
        main()
    except KeyboardInterrupt:
        sys.exit(130)
