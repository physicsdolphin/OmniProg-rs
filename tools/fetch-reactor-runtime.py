#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Prefetch and unpack the Windows App Runtime caches used by windows-reactor-setup.

windows-reactor-setup's build script downloads the NuGet packages with a single
curl connection and a 172 MB package can take a very long time on throttled
links. This script populates the exact cache layout that the crate expects,
using parallel HTTP range requests, before running cargo.

Usage:
    python -I tools/fetch-reactor-runtime.py [--workers 16]
"""

from __future__ import annotations

import argparse
import concurrent.futures
import os
import shutil
import subprocess
import sys
import time
import urllib.request
from pathlib import Path

RUNTIME_PKG = "Microsoft.WindowsAppSDK.Runtime"
RUNTIME_VER = "2.6.4"
WEBVIEW2_PKG = "Microsoft.Web.WebView2"
WEBVIEW2_VER = "1.0.4078.44"
CHUNK = 2 * 1024 * 1024


def cache_root() -> Path:
    base = os.environ.get("LOCALAPPDATA")
    if not base:
        raise SystemExit("LOCALAPPDATA is not set")
    root = Path(base) / "windows-reactor-setup" / "temp" / "v1"
    root.mkdir(parents=True, exist_ok=True)
    return root


def package_url(name: str, version: str) -> str:
    lower_name = name.lower()
    lower_ver = version.lower()
    return (
        f"https://api.nuget.org/v3-flatcontainer/{lower_name}/{lower_ver}/"
        f"{lower_name}.{lower_ver}.nupkg"
    )


def probe_size(url: str) -> int:
    request = urllib.request.Request(url, method="HEAD")
    with urllib.request.urlopen(request, timeout=30) as response:
        length = response.headers.get("Content-Length")
    if not length:
        raise RuntimeError(f"no Content-Length for {url}")
    return int(length)


def fetch_range(url: str, start: int, end: int, timeout: int = 90) -> bytes:
    last_error: Exception | None = None
    for attempt in range(5):
        try:
            request = urllib.request.Request(url, headers={"Range": f"bytes={start}-{end}"})
            with urllib.request.urlopen(request, timeout=timeout) as response:
                data = response.read()
            if len(data) != end - start + 1:
                raise RuntimeError(
                    f"short range {start}-{end}: got {len(data)} bytes"
                )
            return data
        except Exception as error:  # noqa: BLE001 - retry every transport error
            last_error = error
            time.sleep(1.5 * (attempt + 1))
    raise RuntimeError(f"range {start}-{end} failed: {last_error}")


def parallel_download(url: str, dest: Path, workers: int) -> None:
    size = probe_size(url)
    print(f"Downloading {url}\n  -> {dest} ({size / 1048576:.1f} MiB, {workers} workers)")
    ranges = [(start, min(start + CHUNK - 1, size - 1)) for start in range(0, size, CHUNK)]
    parts: dict[int, bytes] = {}
    started = time.time()
    with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as pool:
        futures = {
            pool.submit(fetch_range, url, start, end): (index, start, end)
            for index, (start, end) in enumerate(ranges)
        }
        done_bytes = 0
        for future in concurrent.futures.as_completed(futures):
            index, start, _end = futures[future]
            data = future.result()
            parts[index] = data
            done_bytes += len(data)
            elapsed = max(time.time() - started, 0.001)
            print(
                f"\r  {done_bytes / 1048576:6.1f} / {size / 1048576:.1f} MiB "
                f"({done_bytes / 1024 / elapsed:6.0f} KiB/s)",
                end="",
                flush=True,
            )
    print()
    with dest.open("wb") as out:
        for index in range(len(ranges)):
            out.write(parts[index])
    if dest.stat().st_size != size:
        raise RuntimeError("assembled archive has the wrong size")


def tar_extract(archive: Path, dest: Path, strip_components: int = 0) -> None:
    tar = Path(os.environ.get("SystemRoot", r"C:\Windows")) / "System32" / "tar.exe"
    command = [str(tar), "-xf", str(archive), "-C", str(dest)]
    if strip_components:
        command.append(f"--strip-components={strip_components}")
    subprocess.run(command, check=True)


def stage_package(root: Path, name: str, version: str, required: Path, workers: int) -> Path:
    final = root / f"{name}-{version}"
    if (final / required).is_file():
        print(f"Cached: {final}")
        return final
    partial = root / f"{name}-{version}.partial"
    if partial.exists():
        shutil.rmtree(partial)
    partial.mkdir(parents=True)
    nupkg = partial / "package.nupkg"
    parallel_download(package_url(name, version), nupkg, workers)
    tar_extract(nupkg, partial, strip_components=1)
    nupkg.unlink()
    if not (partial / required).is_file():
        raise RuntimeError(f"extracted package is missing {required}")
    partial.rename(final)
    print(f"Ready: {final}")
    return final


def ensure_msix_extracted(runtime: Path, arch: str) -> Path:
    extract = runtime / f".msix_extract-{arch}"
    if (extract / "Microsoft.WindowsAppRuntime.dll").is_file() and (
        extract / "Microsoft.ui.xaml.dll"
    ).is_file():
        print(f"Cached: {extract}")
        return extract
    if extract.exists():
        shutil.rmtree(extract)
    msix = runtime / "MSIX" / f"win10-{arch}" / "Microsoft.WindowsAppRuntime.2.msix"
    if not msix.is_file():
        raise RuntimeError(f"missing {msix}")
    extract.mkdir(parents=True)
    tar_extract(msix, extract)
    if not (extract / "Microsoft.WindowsAppRuntime.dll").is_file() or not (
        extract / "Microsoft.ui.xaml.dll"
    ).is_file():
        raise RuntimeError("MSIX extraction is incomplete")
    print(f"Ready: {extract}")
    return extract


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--workers", type=int, default=16)
    args = parser.parse_args()
    root = cache_root()
    runtime = stage_package(
        root,
        RUNTIME_PKG,
        RUNTIME_VER,
        Path("MSIX") / "win10-x64" / "Microsoft.WindowsAppRuntime.2.msix",
        args.workers,
    )
    ensure_msix_extracted(runtime, "x64")
    ensure_msix_extracted(runtime, "arm64")
    webview2 = stage_package(
        root,
        WEBVIEW2_PKG,
        WEBVIEW2_VER,
        Path("win-x64") / "native_uap" / "Microsoft.Web.WebView2.Core.dll",
        args.workers,
    )
    for arch in ("x64", "arm64"):
        required = Path(f"win-{arch}") / "native_uap" / "Microsoft.Web.WebView2.Core.dll"
        if not (webview2 / required).is_file():
            raise RuntimeError(f"WebView2 package is missing {required}")
    print("All Reactor runtime caches are populated.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
