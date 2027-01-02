#!/usr/bin/env python3
"""Validate relative file links across repository Markdown files."""

from __future__ import annotations

import argparse
from dataclasses import dataclass
from pathlib import Path
import re
import subprocess
import sys
from urllib.parse import unquote

FENCE_RE = re.compile(r"^\s*(`{3,}|~{3,})")
INLINE_CODE_RE = re.compile(r"(`+)(.+?)\1")
LINK_RE = re.compile(r"!?\[[^\]]*\]\(([^)]+)\)")
IGNORED_SCHEMES = (
    "http://",
    "https://",
    "mailto:",
    "file://",
    "conversation://",
    "data:",
)
SKIP_DIRS = {".git", "target", "node_modules"}


@dataclass(frozen=True)
class BrokenLink:
    """A relative Markdown link whose target is missing or escapes the repo root."""

    file: str
    line: int
    target: str
    reason: str


def collect_markdown_files(root: Path) -> list[Path]:
    """Return tracked Markdown files, falling back to a filesystem walk outside Git."""
    if (root / ".git").exists():
        result = subprocess.run(
            ["git", "-C", str(root), "ls-files", "-z", "*.md"],
            check=True,
            capture_output=True,
        )
        raw_paths = [
            entry.decode("utf-8")
            for entry in result.stdout.split(b"\0")
            if entry
        ]
        return sorted(root / rel for rel in raw_paths if (root / rel).is_file())

    found: list[Path] = []
    for path in root.rglob("*.md"):
        rel = path.relative_to(root)
        if any(part in SKIP_DIRS for part in rel.parts):
            continue
        found.append(path)
    return sorted(found)


def _normalize_target(raw_target: str) -> str:
    """Strip whitespace, optional Markdown link titles, and angle-bracket wrappers."""
    target = raw_target.strip()
    if target.startswith("<") and ">" in target:
        return target[1 : target.index(">")].strip()
    # Drop an optional title like `path.md "title"` or `path.md 'title'`.
    return re.split(r"\s+", target, maxsplit=1)[0]


def _extract_relative_path(raw_target: str) -> str | None:
    """Return the decoded relative filesystem path, or None for external/anchor links."""
    target = _normalize_target(raw_target)
    if not target or target.startswith("#"):
        return None
    lowered = target.lower()
    if lowered.startswith(IGNORED_SCHEMES):
        return None

    path_part = target.split("#", 1)[0].split("?", 1)[0]
    if not path_part:
        return None
    return unquote(path_part)


def find_broken_links(root: Path, md_files: list[Path]) -> tuple[int, list[BrokenLink]]:
    """Scan Markdown files and return `(checked_count, broken_links)`."""
    resolved_root = root.resolve()
    checked = 0
    broken: list[BrokenLink] = []

    for md_path in md_files:
        rel_md = md_path.resolve().relative_to(resolved_root).as_posix()
        lines = md_path.read_text(encoding="utf-8", errors="replace").splitlines()
        fence_char: str | None = None
        fence_len = 0

        for line_no, raw_line in enumerate(lines, start=1):
            fence_match = FENCE_RE.match(raw_line)
            if fence_match:
                marker = fence_match.group(1)
                if fence_char is None:
                    fence_char = marker[0]
                    fence_len = len(marker)
                elif marker[0] == fence_char and len(marker) >= fence_len:
                    fence_char = None
                    fence_len = 0
                continue
            if fence_char is not None:
                continue

            line_without_code = INLINE_CODE_RE.sub("", raw_line)
            for match in LINK_RE.finditer(line_without_code):
                raw_target = match.group(1)
                path_part = _extract_relative_path(raw_target)
                if path_part is None:
                    continue

                checked += 1
                target_path = (md_path.parent / path_part).resolve()
                try:
                    target_path.relative_to(resolved_root)
                except ValueError:
                    broken.append(
                        BrokenLink(
                            file=rel_md,
                            line=line_no,
                            target=_normalize_target(raw_target),
                            reason="escapes repository root",
                        )
                    )
                    continue
                if not target_path.exists():
                    broken.append(
                        BrokenLink(
                            file=rel_md,
                            line=line_no,
                            target=_normalize_target(raw_target),
                            reason="target does not exist",
                        )
                    )

    return checked, broken


def main(argv: list[str] | None = None) -> int:
    """CLI entry point for validating repository Markdown relative links."""
    parser = argparse.ArgumentParser(
        description="Validate relative file links across repository Markdown files."
    )
    parser.add_argument(
        "--root",
        type=Path,
        default=Path(__file__).resolve().parent.parent,
        help="Repository root to scan (defaults to the repo containing this script).",
    )
    args = parser.parse_args(argv)
    root = args.root.resolve()
    md_files = collect_markdown_files(root)
    checked, broken = find_broken_links(root, md_files)

    if broken:
        for item in broken:
            print(
                f"{item.file}:{item.line}: broken link '{item.target}' ({item.reason})",
                file=sys.stderr,
            )
        return 1

    print(f"Checked {checked} relative links across {len(md_files)} Markdown files.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
