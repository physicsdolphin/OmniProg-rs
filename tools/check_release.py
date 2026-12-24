#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Reject forbidden files in release trees, ZIP, tar.gz and .deb archives."""

from __future__ import annotations

import argparse
import io
import sys
import tarfile
import zipfile
from pathlib import Path, PurePosixPath

FORBIDDEN_EXTENSIONS = {".iap", ".bin", ".hex"}
FORBIDDEN_SEGMENTS = {"reference", "firmware", ".zcode", ".git"}
REQUIRED = ("LICENSE", "NOTICE.md", "THIRD_PARTY_NOTICES.md")
FORBIDDEN_PATHS = {
    "docs/re",
    "docs/internal",
    "docs/hardware-validation.md",
    "tools/import_chip_db.py",
}


def normalize(name: str) -> str:
    name = name.replace("\\", "/")
    while name.startswith("./"):
        name = name[2:]
    return name.lstrip("/").rstrip("/")


def check_names(names: list[str], expected_exes: list[str], label: str) -> list[str]:
    errors = []
    normalized = []
    for raw in names:
        name = normalize(raw)
        if not name or raw.endswith("/"):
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

    basenames = {PurePosixPath(name).name for name in normalized}
    for required in REQUIRED:
        if required not in basenames:
            errors.append(f"{label}: missing required file {required}")
    for exe in expected_exes:
        if exe not in basenames:
            errors.append(f"{label}: missing required executable {exe}")
    return errors


def tar_names(fileobj: io.BytesIO) -> list[str]:
    with tarfile.open(fileobj=fileobj, mode="r:*") as archive:
        return [member.name for member in archive.getmembers() if member.isfile()]


def deb_names(path: Path) -> list[str]:
    data = path.read_bytes()
    if not data.startswith(b"!<arch>\n"):
        raise ValueError("not an ar archive")
    pos = 8
    while pos + 60 <= len(data):
        header = data[pos : pos + 60]
        pos += 60
        name = header[:16].decode("ascii", "replace").strip().rstrip("/")
        size = int(header[48:58].decode("ascii").strip())
        body = data[pos : pos + size]
        pos += size + (size & 1)
        if name.startswith("data.tar"):
            return tar_names(io.BytesIO(body))
    raise ValueError("missing data.tar member")


def archive_or_dir_names(path: Path) -> list[str]:
    if path.is_dir():
        return [
            item.relative_to(path).as_posix()
            for item in path.rglob("*")
            if item.is_file()
        ]
    if zipfile.is_zipfile(path):
        with zipfile.ZipFile(path) as archive:
            return archive.namelist()
    if path.name.lower().endswith(".deb"):
        return deb_names(path)
    if path.name.lower().endswith((".tar.gz", ".tgz", ".tar")):
        with tarfile.open(path, mode="r:*") as archive:
            return archive.getnames()
    raise ValueError("not a directory, ZIP, tar.gz or .deb file")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("paths", nargs="+", type=Path, help="release directory or archive")
    parser.add_argument(
        "--exe",
        action="append",
        required=True,
        help="expected executable basename in each release (repeatable)",
    )
    args = parser.parse_args()
    errors: list[str] = []
    for path in args.paths:
        try:
            names = archive_or_dir_names(path)
        except (OSError, ValueError, tarfile.TarError, zipfile.BadZipFile) as exc:
            errors.append(f"{path}: {exc}")
            continue
        errors.extend(check_names(names, args.exe, str(path)))
    if errors:
        for error in errors:
            print(f"ERROR: {error}", file=sys.stderr)
        return 1
    print(f"OK: release contents verified for {len(args.paths)} path(s)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
