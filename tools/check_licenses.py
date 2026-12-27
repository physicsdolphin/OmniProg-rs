#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check every Cargo package's declared license against the allowed set."""

from __future__ import annotations

import json
import re
import subprocess
import sys
from pathlib import Path

ALLOWED = {
    "MIT",
    "Apache-2.0",
    "Apache-2.0 WITH LLVM-exception",
    "BSD-2-Clause",
    "BSD-3-Clause",
    "ISC",
    "Zlib",
    "BSL-1.0",
    "CC0-1.0",
    "Unicode-3.0",
    "Unicode-DFS-2016",
    "Unlicense",
    "LGPL-2.1-or-later",
    "LGPL-3.0-or-later",
    "GPL-2.0-or-later",
    "GPL-3.0-or-later",
}


def license_from_file(package: dict) -> str | None:
    """Derive an SPDX expression from a license-file manifest entry."""
    license_file = (package.get("license_file") or "").strip()
    manifest = package.get("manifest_path") or ""
    if not license_file or not manifest:
        return None
    path = Path(manifest).parent / license_file
    try:
        text = path.read_text(encoding="utf-8", errors="replace")
    except OSError:
        return None
    lowered = text.lower()
    if "apache license" in lowered and "version 2.0" in lowered:
        return "Apache-2.0"
    if "permission is hereby granted, free of charge" in lowered:
        return "MIT"
    if "redistribution and use in source and binary forms" in lowered:
        if "neither the name" in lowered:
            return "BSD-3-Clause"
        return "BSD-2-Clause"
    return None


def main() -> int:
    raw = subprocess.check_output(
        ["cargo", "metadata", "--format-version", "1", "--locked"],
        text=True,
        encoding="utf-8",
    )
    packages = json.loads(raw)["packages"]
    failures = []
    checked = 0
    for package in packages:
        checked += 1
        license_expr = (package.get("license") or "").strip()
        if not license_expr:
            license_expr = license_from_file(package) or ""
        if not license_expr:
            failures.append(f"{package['name']} {package['version']}: missing license")
            continue
        normalized = license_expr.replace("/", " OR ")
        tokens = [
            token.strip()
            for token in re.split(r"\s+(?:OR|AND)\s+", normalized)
            if token.strip()
        ]
        expanded = []
        for token in tokens:
            token = token.strip("()")
            if " WITH " in token:
                expanded.append(token)
            else:
                expanded.append(token)
        if not all(token in ALLOWED for token in expanded):
            failures.append(
                f"{package['name']} {package['version']}: disallowed license {license_expr!r}"
            )
    if failures:
        print("License check failed:", file=sys.stderr)
        for failure in failures:
            print(f"  {failure}", file=sys.stderr)
        return 1
    print(f"OK: license expressions allowed for {checked} Cargo packages")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
