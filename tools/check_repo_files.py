#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Reject private, firmware and internal files tracked by git."""

from __future__ import annotations

import re
import subprocess
import sys

PATTERN = re.compile(
    r"(^|/)(reference|firmware|docs/re|docs/internal|\.zcode)(/|$)"
    r"|\.(iap|bin|hex)$"
    r"|(^|/)tools/import_chip_db\.py$"
    r"|(^|/)docs/hardware-validation\.md$",
    re.IGNORECASE,
)


def main() -> int:
    files = subprocess.check_output(["git", "ls-files"], text=True).splitlines()
    bad = [path for path in files if PATTERN.search(path)]
    if bad:
        print("Forbidden files are tracked:", file=sys.stderr)
        for path in bad:
            print(f"  {path}", file=sys.stderr)
        return 1
    print(f"OK: no private or firmware files tracked ({len(files)} files checked)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
