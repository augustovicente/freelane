#!/usr/bin/env python3
"""Checks for the static project page under site/.

Three failure modes that a page like this actually has:

1. an asset referenced in index.html that is not in site/ (a 404 at
   /lanemux/), including a path that resolves to a directory;
2. an absolute /-rooted asset path, which breaks the project subpath
   (GitHub Pages serves the page at /lanemux/, not /);
3. a page that quietly grows past its budget (index + css < 60 KB).

Also refuses a runtime external request: no remote stylesheet, script,
font, image or CSS @import. Plain <a> links to GitHub are navigation, not
requests, so they are allowed.

Standard library only, so CI needs no install step. Exit code 1 shows every
problem found, not just the first.
"""

from __future__ import annotations

import re
import sys
from pathlib import Path
from urllib.parse import urlsplit

SITE = Path(__file__).resolve().parent
INDEX = SITE / "index.html"
CSS = SITE / "style.css"
SIZE_BUDGET = 60 * 1024

# Tags that make the browser fetch something. Anything external here is a
# runtime request; we allow none.
ASSET_TAG = re.compile(
    r"""<(link|script|img|source|video|audio|iframe|object|embed)\b[^>]*?"""
    r"""\b(?:href|src)\s*=\s*["']([^"']+)["']""",
    re.IGNORECASE | re.DOTALL,
)
# Anchors navigate rather than fetch, but an <a href="/x"> is still broken at
# /lanemux/, so the subpath rule checks them too.
ANCHOR = re.compile(r"""<a\b[^>]*?\bhref\s*=\s*["']([^"']+)["']""", re.IGNORECASE)
CSS_URL = re.compile(r"""url\(\s*["']?([^"')]+)["']?\s*\)""", re.IGNORECASE)
CSS_IMPORT = re.compile(r"""@import\s+(?:url\()?\s*["']([^"']+)["']""", re.IGNORECASE)

REMOTE_PREFIXES = ("http://", "https://", "//")
NON_ASSET_PREFIXES = ("#", "mailto:", "tel:", "data:", "javascript:")


def local_target(value: str) -> str | None:
    """Return the relative path a value points at, or None if it is not local."""
    value = value.strip()
    if not value or value.startswith(NON_ASSET_PREFIXES):
        return None
    if value.startswith(REMOTE_PREFIXES):
        return None
    return urlsplit(value).path


def check_local(source: str, value: str, base: Path, problems: list[str]) -> None:
    relative = local_target(value)
    if relative is None:
        return
    if relative.startswith("/"):
        problems.append(f"{source}: absolute /-rooted path breaks /lanemux/: {value}")
        return

    target = (base / relative).resolve()
    try:
        target.relative_to(SITE)
    except ValueError:
        problems.append(f"{source}: path escapes site/: {value}")
        return
    if not target.is_file():
        problems.append(f"{source}: referenced file does not exist: {value}")


def check_remote(source: str, value: str, problems: list[str]) -> None:
    if value.strip().startswith(REMOTE_PREFIXES):
        problems.append(f"{source}: external runtime request: {value}")


def main() -> int:
    problems: list[str] = []

    for path in (INDEX, CSS):
        if not path.is_file():
            problems.append(f"missing required file: {path.name} in site/")
    if problems:
        print("\n".join(problems))
        return 1

    html = INDEX.read_text(encoding="utf-8")
    css = CSS.read_text(encoding="utf-8")

    for tag, value in ASSET_TAG.findall(html):
        check_remote(f"index.html <{tag}>", value, problems)
        check_local(f"index.html <{tag}>", value, SITE, problems)

    for value in ANCHOR.findall(html):
        check_local("index.html <a>", value, SITE, problems)

    for value in CSS_URL.findall(css):
        check_remote("style.css url()", value, problems)
        check_local("style.css url()", value, SITE, problems)
    for value in CSS_IMPORT.findall(css):
        check_remote("style.css @import", value, problems)
        check_local("style.css @import", value, SITE, problems)

    size = len(INDEX.read_bytes()) + len(CSS.read_bytes())
    if size >= SIZE_BUDGET:
        problems.append(
            f"size budget: index.html + style.css = {size} bytes, "
            f"must stay under {SIZE_BUDGET}"
        )

    if problems:
        print("\n".join(problems))
        return 1

    assets = len(ASSET_TAG.findall(html))
    print(f"assets: ok ({assets} asset references, all present in site/)")
    print("paths: ok (relative only, no /-rooted paths)")
    print(f"size: {size} bytes ({size / 1024:.1f} KB) < {SIZE_BUDGET / 1024:.0f} KB")
    return 0


if __name__ == "__main__":
    sys.exit(main())
