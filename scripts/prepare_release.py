#!/usr/bin/env python3
"""Prepare a release commit for ipclue.

Runs git-cliff for the commit range since the latest release tag, merges any
manually maintained [Unreleased] entries, prepends the new CHANGELOG section,
bumps Cargo.toml/Cargo.lock, and updates the compare links.

Used by .github/workflows/prepare-release.yml and usable locally:

    python3 scripts/prepare_release.py 0.3.3
"""

from __future__ import annotations

import argparse
import os
import pathlib
import re
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
CHANGELOG = ROOT / "CHANGELOG.md"
CARGO_TOML = ROOT / "Cargo.toml"
CARGO_LOCK = ROOT / "Cargo.lock"
CLIFF_CONFIG = ROOT / "cliff.toml"

VERSION_PATTERN = r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)"
VERSION_RE = re.compile(rf"^{VERSION_PATTERN}$")
RELEASE_TAG_RE = re.compile(rf"^v{VERSION_PATTERN}$")
SECTION_HEADING_RE = re.compile(
    r"^## \[([^\]]+)\](?: - (\d{4}-\d{2}-\d{2}))?[ \t]*$", re.MULTILINE
)
GROUP_HEADING_RE = re.compile(r"^###[ \t]+(.+?)[ \t]*$")
LINK_DEF_RE = re.compile(r"^\[([^\]]+)\]:[ \t]*(\S+)[ \t]*$", re.MULTILINE)

GROUP_ORDER = ["Added", "Changed", "Deprecated", "Removed", "Fixed", "Security"]


def run(args: list[str], *, cwd: pathlib.Path = ROOT) -> str:
    result = subprocess.run(args, cwd=cwd, text=True, capture_output=True)
    if result.returncode != 0:
        raise SystemExit(
            f"command failed: {' '.join(args)}\n{result.stderr.strip()}"
        )
    return result.stdout


def normalize_version(raw: str) -> str:
    version = raw.strip()
    if version.startswith("v"):
        version = version[1:]
    if not VERSION_RE.match(version):
        raise SystemExit(
            f"invalid version {raw!r}: expected MAJOR.MINOR.PATCH (e.g. 0.3.3)"
        )
    return version


def version_tuple(raw: str) -> tuple[int, int, int]:
    normalized = raw.lstrip("v")
    match = VERSION_RE.match(normalized)
    assert match is not None, raw
    return tuple(int(part) for part in match.groups())


def ensure_clean_tracked_tree() -> None:
    dirty = run(["git", "status", "--porcelain", "--untracked-files=no"])
    if dirty.strip():
        raise SystemExit(
            "working tree has uncommitted tracked changes; commit or stash them first:\n"
            + dirty
        )


def latest_release_tag() -> str:
    tags = run(["git", "tag", "--merged", "HEAD", "--list", "v*", "--sort=-version:refname"])
    for line in tags.splitlines():
        tag = line.strip()
        if RELEASE_TAG_RE.match(tag):
            return tag
    raise SystemExit("no release tag (vX.Y.Z) reachable from HEAD")


def ensure_not_tagged(tag: str) -> None:
    existing = run(["git", "tag", "--list", tag]).strip()
    if existing:
        raise SystemExit(f"tag {tag} already exists")


def cargo_version_from_toml() -> str:
    text = CARGO_TOML.read_text()
    match = re.search(
        r'^\[package\]\s*$.*?^version[ \t]*=[ \t]*"([^"]+)"[ \t]*$',
        text,
        re.MULTILINE | re.DOTALL,
    )
    if not match:
        raise SystemExit("cannot find [package] version in Cargo.toml")
    return match.group(1)


def generate_section(base_tag: str, version: str) -> str:
    output = run(
        [
            "git-cliff",
            "--config",
            str(CLIFF_CONFIG),
            "--tag",
            f"v{version}",
            "--strip",
            "header",
            f"{base_tag}..HEAD",
        ]
    ).strip()
    if not output:
        raise SystemExit(
            f"git-cliff produced no entries for {base_tag}..HEAD; "
            "there may be no commits or they were all skipped"
        )
    heading = SECTION_HEADING_RE.search(output.splitlines()[0])
    if not heading or heading.group(1) != version or not heading.group(2):
        raise SystemExit(f"unexpected git-cliff output header: {output.splitlines()[0]!r}")
    if "\n- " not in output:
        raise SystemExit(
            f"git-cliff produced no changelog entries for {base_tag}..HEAD: release notes are empty"
        )
    return output


def parse_groups(body: str) -> dict[str, list[str]]:
    groups: dict[str, list[str]] = {}
    current: str | None = None
    for raw_line in body.splitlines():
        line = raw_line.rstrip()
        heading = GROUP_HEADING_RE.match(line)
        if heading:
            current = heading.group(1).strip()
            groups.setdefault(current, [])
            continue
        if not line.strip():
            continue
        if current is None:
            current = "Changed"
            groups.setdefault(current, [])
        groups[current].append(line.strip())
    return groups


def merge_groups(
    generated: dict[str, list[str]], manual: dict[str, list[str]]
) -> list[tuple[str, list[str]]]:
    merged: dict[str, list[str]] = {}
    for source in (generated, manual):
        for name, lines in source.items():
            target = merged.setdefault(name, [])
            for line in lines:
                if line not in target:
                    target.append(line)
    order = [name for name in GROUP_ORDER if name in merged]
    order.extend(name for name in merged if name not in order)
    return [(name, merged[name]) for name in order if merged[name]]


def render_groups(groups: list[tuple[str, list[str]]]) -> str:
    blocks = []
    for name, lines in groups:
        blocks.append(f"### {name}\n\n" + "\n".join(lines))
    return "\n\n".join(blocks)


def split_unreleased_and_links(text: str) -> tuple[str, str | None, str, str]:
    """Return (header, unreleased_body_or_None, released_sections, links)."""
    links_match = LINK_DEF_RE.search(text)
    links_start = links_match.start() if links_match else len(text)
    body_text = text[:links_start].rstrip() + "\n"
    links = text[links_start:].strip()

    first_heading = SECTION_HEADING_RE.search(body_text)
    if not first_heading:
        raise SystemExit("CHANGELOG.md has no version headings")
    header = body_text[: first_heading.start()].rstrip()

    headings = list(SECTION_HEADING_RE.finditer(body_text))
    sections: list[tuple[str, int, int]] = []
    for index, match in enumerate(headings):
        start = match.start()
        end = headings[index + 1].start() if index + 1 < len(headings) else len(body_text)
        sections.append((match.group(1), start, end))

    unreleased_body: str | None = None
    released_parts: list[str] = []
    for name, start, end in sections:
        block = body_text[start:end].strip()
        if name == "Unreleased":
            lines = body_text[start:end].splitlines()
            unreleased_body = "\n".join(lines[1:]).strip()
        else:
            released_parts.append(block)
    return header, unreleased_body, "\n\n".join(released_parts), links


def repo_url_from_links(links: str, base_version: str) -> str:
    match = re.search(
        r"^\[" + re.escape(base_version) + r"\]:[ \t]*(https://github\.com/[^/\s]+/[^/\s]+)/compare/",
        links,
        re.MULTILINE,
    )
    if match:
        return match.group(1)
    repo = os.environ.get("GITHUB_REPOSITORY")
    if repo:
        return f"https://github.com/{repo}"
    raise SystemExit(
        f"cannot determine repository URL from CHANGELOG link [{base_version}]"
    )


def update_links(links: str, repo_url: str, base_version: str, version: str) -> str:
    entries: list[tuple[str, str]] = []
    for match in LINK_DEF_RE.finditer(links):
        name, url = match.group(1), match.group(2)
        if name in ("Unreleased", version):
            continue
        entries.append((name, url))
    new_entries = [
        ("Unreleased", f"{repo_url}/compare/v{version}...HEAD"),
        (version, f"{repo_url}/compare/v{base_version}...v{version}"),
        *entries,
    ]
    return "\n".join(f"[{name}]: {url}" for name, url in new_entries)


def update_changelog(
    text: str,
    base_version: str,
    version: str,
    generated_section: str,
) -> str:
    header, unreleased_body, released, links = split_unreleased_and_links(text)

    released_headings = re.findall(r"^## \[([^\]]+)\]", released, re.MULTILINE)
    if not released_headings:
        raise SystemExit("CHANGELOG.md has no released version section")
    if released_headings[0] != base_version:
        raise SystemExit(
            f"latest CHANGELOG version is {released_headings[0]!r}, but latest git tag is v{base_version}; "
            "they must match before preparing a release"
        )
    if version in released_headings:
        raise SystemExit(f"CHANGELOG.md already contains version {version}")

    generated_lines = generated_section.splitlines()
    generated_heading = SECTION_HEADING_RE.search(generated_lines[0])
    assert generated_heading is not None and generated_heading.group(2) is not None
    date = generated_heading.group(2)
    generated_groups = parse_groups("\n".join(generated_lines[1:]))
    manual_groups = parse_groups(unreleased_body or "")
    groups = merge_groups(generated_groups, manual_groups)

    new_section = f"## [{version}] - {date}\n\n{render_groups(groups)}"
    repo_url = repo_url_from_links(links, base_version)
    new_links = update_links(links, repo_url, base_version, version)

    parts = []
    if header:
        parts.append(header.rstrip())
    parts.append("## [Unreleased]")
    parts.append(new_section.rstrip())
    if released.strip():
        parts.append(released.strip())
    if new_links.strip():
        parts.append(new_links.strip())
    return "\n\n".join(parts).rstrip() + "\n"


def update_cargo_files(version: str) -> None:
    cargo = CARGO_TOML.read_text()
    new_cargo, count = re.subn(
        r'(^\[package\]\s*$.*?^version[ \t]*=[ \t]*")[^"]+(")',
        lambda m: f"{m.group(1)}{version}{m.group(2)}",
        cargo,
        count=1,
        flags=re.MULTILINE | re.DOTALL,
    )
    if count != 1:
        raise SystemExit("cannot update [package] version in Cargo.toml")
    CARGO_TOML.write_text(new_cargo)

    lock = CARGO_LOCK.read_text()
    new_lock, count = re.subn(
        r'(\[\[package\]\]\s*\nname = "ipclue"\s*\nversion = ")[^"]+(")',
        lambda m: f"{m.group(1)}{version}{m.group(2)}",
        lock,
        count=1,
    )
    if count != 1:
        raise SystemExit('cannot update ipclue package version in Cargo.lock')
    CARGO_LOCK.write_text(new_lock)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("version", help="next release version, e.g. 0.3.3 or v0.3.3")
    parser.add_argument(
        "--base",
        help="base release tag (default: latest vX.Y.Z tag reachable from HEAD)",
    )
    args = parser.parse_args()

    version = normalize_version(args.version)
    ensure_clean_tracked_tree()

    tag = f"v{version}"
    ensure_not_tagged(tag)

    base_tag = args.base or latest_release_tag()
    base_match = RELEASE_TAG_RE.match(base_tag)
    if not base_match:
        raise SystemExit(f"invalid base tag {base_tag!r}: expected vX.Y.Z")
    if tag == base_tag:
        raise SystemExit("new version must differ from the base tag")
    if version_tuple(version) <= version_tuple(base_tag):
        raise SystemExit(
            f"new version {version} must be greater than base tag {base_tag}"
        )
    base_version = base_match.group(0).lstrip("v")
    current_cargo = cargo_version_from_toml()
    if current_cargo != base_version:
        raise SystemExit(
            f"Cargo.toml version {current_cargo} does not match base tag {base_tag}"
        )

    generated_section = generate_section(base_tag, version)
    old_changelog = CHANGELOG.read_text()
    new_changelog = update_changelog(old_changelog, base_version, version, generated_section)
    CHANGELOG.write_text(new_changelog)
    update_cargo_files(version)

    print(f"prepared v{version}:")
    print(f"  base tag: {base_tag}")
    print(f"  CHANGELOG.md: added [{version}] section (Unreleased folded in)")
    print(f"  Cargo.toml / Cargo.lock: bumped to {version}")
    print("next: review the diff, commit, and create a pull request titled")
    print(f'  chore(release): prepare v{version}')


if __name__ == "__main__":
    try:
        main()
    except KeyboardInterrupt:
        sys.exit(130)
