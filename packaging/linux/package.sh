#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Build Linux release artifacts: portable tar.gz and Debian package.
#
# Usage:
#   packaging/linux/package.sh [--skip-build]
#
# Requires a Linux host with Qt 6 Widgets development files for the build and
# `dpkg-deb` for the .deb. Outputs land in dist/release/.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT"

SKIP_BUILD=0
for arg in "$@"; do
  case "$arg" in
    --skip-build) SKIP_BUILD=1 ;;
    *) echo "unknown argument: $arg" >&2; exit 2 ;;
  esac
done

VERSION="${VERSION:-$(sed -n 's/^version = "\([^"]*\)"/\1/p' Cargo.toml | head -n1)}"
if [ -z "$VERSION" ]; then
  echo "could not determine workspace version" >&2
  exit 1
fi

case "$(uname -m)" in
  x86_64|amd64) ARCH="x86_64"; DEB_ARCH="amd64" ;;
  aarch64|arm64) ARCH="aarch64"; DEB_ARCH="arm64" ;;
  *) ARCH="$(uname -m)"; DEB_ARCH="$ARCH" ;;
esac

if [ "$SKIP_BUILD" -ne 1 ]; then
  cargo build --locked --release -p omniprog-workbench -p omniprog-cli
fi

GUI="target/release/omniprog-workbench"
CLI="target/release/omniprog"
for binary in "$GUI" "$CLI"; do
  if [ ! -f "$binary" ]; then
    echo "missing $binary; run without --skip-build first" >&2
    exit 1
  fi
done

OUT="$ROOT/dist/release"
rm -rf "$OUT"
mkdir -p "$OUT"

copy_legal() {
  local dest="$1"
  mkdir -p "$dest/licenses"
  install -m 0644 LICENSE NOTICE.md THIRD_PARTY_NOTICES.md "$dest/"
  install -m 0644 licenses/* "$dest/licenses/"
}

# ---- Portable tarball -----------------------------------------------------
NAME="OmniProg-rs-v${VERSION}-linux-${ARCH}"
STAGE="$OUT/$NAME"
mkdir -p "$STAGE/share/applications" "$STAGE/share/icons/hicolor/scalable/apps" "$STAGE/share/icons/hicolor/256x256/apps" "$STAGE/udev/headless"
install -m 0755 "$GUI" "$STAGE/omniprog-workbench"
install -m 0755 "$CLI" "$STAGE/omniprog"
install -m 0644 packaging/linux/omniprog-rs.desktop "$STAGE/share/applications/"
install -m 0644 assets/omniprog.svg "$STAGE/share/icons/hicolor/scalable/apps/omniprog-rs.svg"
install -m 0644 assets/omniprog-256.png "$STAGE/share/icons/hicolor/256x256/apps/omniprog-rs.png"
install -m 0644 packaging/linux/udev/99-omniprog-xtw5.rules packaging/linux/udev/99-omniprog-ch341a.rules "$STAGE/udev/"
install -m 0644 packaging/linux/udev/headless/*.rules "$STAGE/udev/headless/"
install -m 0644 packaging/linux/udev/README.md "$STAGE/udev/"
copy_legal "$STAGE"
cat > "$STAGE/README-linux.txt" <<EOF
OmniProg-rs ${VERSION} for Linux (${ARCH})

Run:
  ./omniprog-workbench          # GUI (Qt 6 Widgets)
  ./omniprog --help             # CLI

Runtime requirements:
  - Qt 6 Widgets runtime (libqt6widgets6, libqt6gui6, libqt6core6) and a
    graphical session (X11 or Wayland).
  - Noto Sans CJK fonts are recommended for Chinese text.
  - USB permissions for XTW-5 (1a86:1001) and CH341A (1a86:5512): see
    udev/README.md. Do not run as root and do not use 0666.

The desktop entry and icon are under share/ for manual installation. The
Debian package installs them system-wide along with the udev rules.
EOF
tar -C "$OUT" -czf "$OUT/$NAME.tar.gz" "$NAME"
rm -rf "$STAGE"

# ---- Debian package -------------------------------------------------------
if command -v dpkg-deb >/dev/null 2>&1; then
  PKG="$OUT/deb-root"
  mkdir -p \
    "$PKG/DEBIAN" \
    "$PKG/usr/bin" \
    "$PKG/usr/share/applications" \
    "$PKG/usr/share/icons/hicolor/scalable/apps" \
    "$PKG/usr/share/icons/hicolor/256x256/apps" \
    "$PKG/usr/lib/udev/rules.d" \
    "$PKG/usr/share/doc/omniprog-rs"
  install -m 0755 "$GUI" "$PKG/usr/bin/omniprog-workbench"
  install -m 0755 "$CLI" "$PKG/usr/bin/omniprog"
  install -m 0644 packaging/linux/omniprog-rs.desktop "$PKG/usr/share/applications/"
  install -m 0644 assets/omniprog.svg "$PKG/usr/share/icons/hicolor/scalable/apps/omniprog-rs.svg"
  install -m 0644 assets/omniprog-256.png "$PKG/usr/share/icons/hicolor/256x256/apps/omniprog-rs.png"
  install -m 0644 packaging/linux/udev/99-omniprog-xtw5.rules packaging/linux/udev/99-omniprog-ch341a.rules "$PKG/usr/lib/udev/rules.d/"
  copy_legal "$PKG/usr/share/doc/omniprog-rs"
  cat > "$PKG/usr/share/doc/omniprog-rs/copyright" <<EOF
Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/
Upstream-Name: OmniProg-rs
Source: https://github.com/physicsdolphin/OmniProg-rs

Files: *
Copyright: OmniProg-rs contributors
License: GPL-3.0-or-later
 On Debian systems the full text of the GNU General Public License version 3
 can be found in /usr/share/common-licenses/GPL-3. The complete license text
 is also shipped as LICENSE in this directory.
EOF
  cat > "$PKG/DEBIAN/control" <<EOF
Package: omniprog-rs
Version: ${VERSION}
Section: utils
Priority: optional
Architecture: ${DEB_ARCH}
Maintainer: OmniProg-rs contributors <physicsdolphin@users.noreply.github.com>
Installed-Size: $(du -sk "$PKG/usr" | cut -f1)
Depends: libc6 (>= 2.38), libstdc++6, libqt6widgets6 (>= 6.4), libqt6gui6 (>= 6.4), libqt6core6 | libqt6core6t64, libgl1
Recommends: fonts-noto-cjk, udev
Description: native cross-platform chip programmer workbench (CH341A / XTW-5)
 OmniProg-rs provides a native Qt 6 workbench and CLI for CH341A and XTW-5
 programmers, with SPI NOR, I2C/Microwire EEPROM and SPI NAND support.
EOF
  cat > "$PKG/DEBIAN/postinst" <<'EOF'
#!/bin/sh
set -e
if [ "$1" = "configure" ] && command -v udevadm >/dev/null 2>&1; then
  udevadm control --reload-rules >/dev/null 2>&1 || true
  udevadm trigger --subsystem-match=usb --attr-match=idVendor=1a86 >/dev/null 2>&1 || true
fi
EOF
  cat > "$PKG/DEBIAN/postrm" <<'EOF'
#!/bin/sh
set -e
if command -v udevadm >/dev/null 2>&1; then
  udevadm control --reload-rules >/dev/null 2>&1 || true
fi
EOF
  chmod 0755 "$PKG/DEBIAN/postinst" "$PKG/DEBIAN/postrm"
  dpkg-deb -Zgzip --build --root-owner-group "$PKG" "$OUT/OmniProg-rs-v${VERSION}-linux-${ARCH}.deb"
  rm -rf "$PKG"
else
  echo "warning: dpkg-deb not found; skipping .deb package" >&2
fi

echo "Built Linux release artifacts in $OUT:"
ls -lh "$OUT"
