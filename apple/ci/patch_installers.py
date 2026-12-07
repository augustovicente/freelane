#!/usr/bin/env python3
"""Install both binaries from the darwin archives.

cargo-dist only knows about the Rust binary. The release job adds
lanemux-apple to the darwin archive after dist builds it; this script teaches
the generated Homebrew formula and shell installer about it. Linux archives do
not contain the helper, so only the darwin blocks are changed.
"""

from __future__ import annotations

import pathlib
import sys


def patch_formula(path: pathlib.Path) -> None:
    text = path.read_text()
    for cpu in ("arm", "intel"):
        old = (
            f"    if OS.mac? && Hardware::CPU.{cpu}?\n"
            '      bin.install "lanemux"\n'
            "    end"
        )
        new = (
            f"    if OS.mac? && Hardware::CPU.{cpu}?\n"
            '      bin.install "lanemux"\n'
            '      bin.install "lanemux-apple" if File.exist?("lanemux-apple")\n'
            "    end"
        )
        if old not in text:
            raise SystemExit(f"formula macOS {cpu} block not found in {path}")
        text = text.replace(old, new)
    path.write_text(text)


def patch_installer(path: pathlib.Path) -> None:
    lines = path.read_text().splitlines(keepends=True)
    darwin = False
    seen = 0
    for index, line in enumerate(lines):
        if '"lanemux-' in line and 'apple-darwin.tar.xz")' in line:
            darwin = True
        elif '"lanemux-' in line and 'tar.' in line:
            darwin = False
        if darwin and '_bins="lanemux"' in line:
            lines[index] = line.replace('_bins="lanemux"', '_bins="lanemux lanemux-apple"')
            seen += 1
        elif darwin and "_bins_js_array='\"lanemux\"'" in line:
            lines[index] = line.replace(
                "_bins_js_array='\"lanemux\"'",
                "_bins_js_array='\"lanemux\",\"lanemux-apple\"'",
            )
            seen += 1
    if seen < 4:
        raise SystemExit(f"expected four darwin installer entries, patched {seen}")
    path.write_text("".join(lines))


def main() -> int:
    root = pathlib.Path("target/distrib")
    formula = root / "lanemux.rb"
    installer = root / "lanemux-installer.sh"
    if not formula.is_file():
        raise SystemExit(f"missing {formula}")
    if not installer.is_file():
        raise SystemExit(f"missing {installer}")
    patch_formula(formula)
    patch_installer(installer)
    return 0


if __name__ == "__main__":
    sys.exit(main())
