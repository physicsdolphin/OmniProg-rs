#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Reject forbidden files in release trees and ZIP archives."""

from __future__ import annotations

import argparse
import sys
import zipfile
from pathlib import Path, PurePosixPath

FORBIDDEN_EXTENSIONS = {".iap", ".bin", ".hex"}
FORBIDDEN_SEGMENTS = {"reference", "firmware", ".zcode"}
REQUIRED = ("LICENSE", "NOTICE.md", "THIRD_PARTY_NOTICES.md")
FORBIDDEN_PATHS = {
    "docs/re",
    "docs/internal",
    "docs/hardware-validation.md",
    "tools/import_chip_db.py",
}


def check_names(names: list[str], expected_exe: str, label: str) -> list[str]:
    errors = []
    normalized = []
    for name in names:
        name = name.replace("\\", "/").lstrip("/")
        if not name or name.endswith("/"):
            continue
        normalized.append(name)
        parts = [part for part in PurePosixPath(name).parts if part not in (".", "..")]
        lowered = name.lower()
        if any(part.lower() in FORBIDDEN_SEGMENTS for part in parts):
            errors.append(f"{label}: forbidden directory in {name}")
        if lowered in FORBIDDEN_PATHS or any(lowered.startswith(p + "/") for p in FORBIDDEN_PATHS):
            errors.append(f"{label}: forbidden path {name}")
        if PurePosixPath(name).suffix.lower() in FORBIDDEN_EXTENSIONS:
            errors.append(f"{label}: forbidden firmware/binary extension in {name}")
        if "imsprog" in PurePosixPath(name).name.lower():
            errors.append(f"{label}: old project name in filename {name}")
    for required in (*REQUIRED, expected_exe):
        if required not in normalized:
            errors.append(f"{label}: missing required file {required}")
    return errors


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("paths", nargs="+", type=Path, help="release directory or ZIP")
    parser.add_argument("--exe", required=True, help="expected executable name in each release")
    args = parser.parse_args()
    errors: list[str] = []
    for path in args.paths:
        if path.is_dir():
            names = [
                item.relative_to(path).as_posix()
                for item in path.rglob("*")
                if item.is_file()
            ]
            errors.extend(check_names(names, args.exe, str(path)))
        elif path.is_file() and zipfile.is_zipfile(path):
            with zipfile.ZipFile(path) as archive:
                names = archive.namelist()
            errors.extend(check_names(names, args.exe, str(path)))
        else:
            errors.append(f"{path}: not a directory or ZIP file")
    if errors:
        for error in errors:
            print(f"ERROR: {error}", file=sys.stderr)
        return 1
    print(f"OK: release contents verified for {len(args.paths)} path(s)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
