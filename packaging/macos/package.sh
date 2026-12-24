#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Build a macOS .app bundle and zip it for release.
#
# Usage:
#   packaging/macos/package.sh [--skip-build]
#
# Set MACOS_SIGN_IDENTITY to a Developer ID Application identity to sign for
# distribution; otherwise the bundle is ad-hoc signed and not notarized.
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
  arm64) ARCH="arm64" ;;
  x86_64) ARCH="x86_64" ;;
  *) ARCH="$(uname -m)" ;;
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
mkdir -p "$OUT"
NAME="OmniProg-rs-v${VERSION}-macos-${ARCH}"
STAGE="$OUT/$NAME"
APP="$STAGE/OmniProg-rs.app"
rm -rf "$STAGE"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"

install -m 0755 "$GUI" "$APP/Contents/MacOS/omniprog-workbench"
install -m 0755 "$CLI" "$APP/Contents/MacOS/omniprog"
install -m 0644 assets/omniprog.icns "$APP/Contents/Resources/omniprog.icns"
printf 'APPL????' > "$APP/Contents/PkgInfo"

cat > "$APP/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>zh_CN</string>
  <key>CFBundleDisplayName</key>
  <string>OmniProg-rs</string>
  <key>CFBundleExecutable</key>
  <string>omniprog-workbench</string>
  <key>CFBundleIconFile</key>
  <string>omniprog.icns</string>
  <key>CFBundleIdentifier</key>
  <string>io.github.physicsdolphin.omniprog</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>OmniProg-rs</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>${VERSION}</string>
  <key>CFBundleVersion</key>
  <string>${VERSION}</string>
  <key>LSApplicationCategoryType</key>
  <string>public.app-category.developer-tools</string>
  <key>LSMinimumSystemVersion</key>
  <string>11.0</string>
  <key>NSHighResolutionCapable</key>
  <true/>
</dict>
</plist>
EOF

copy_legal() {
  local dest="$1"
  mkdir -p "$dest/licenses"
  install -m 0644 LICENSE NOTICE.md THIRD_PARTY_NOTICES.md "$dest/"
  install -m 0644 licenses/* "$dest/licenses/"
}
copy_legal "$APP/Contents/Resources"
copy_legal "$STAGE"

# Convenience copy of the CLI and docs beside the app bundle.
install -m 0755 "$CLI" "$STAGE/omniprog"
cat > "$STAGE/README-macos.txt" <<EOF
OmniProg-rs ${VERSION} for macOS (${ARCH})

Run the app:
  open OmniProg-rs.app
  # or from a terminal:
  ./OmniProg-rs.app/Contents/MacOS/omniprog-workbench

CLI:
  ./omniprog --help

Notes:
  - macOS 11 or newer is required.
  - The AppKit backend is not sandboxed so it can claim USB interfaces
    directly. USB devices may still need user approval in System Settings.
  - XTW-5 firmware is not included. Obtain firmware from the hardware vendor.
  - This build is ad-hoc signed unless MACOS_SIGN_IDENTITY was provided at
    packaging time. For public distribution, sign with a Developer ID and
    notarize the app.
EOF

if command -v codesign >/dev/null 2>&1; then
  if [ -n "${MACOS_SIGN_IDENTITY:-}" ]; then
    codesign --force --deep --options runtime --timestamp \
      --sign "$MACOS_SIGN_IDENTITY" "$APP"
  else
    codesign --force --deep --sign - "$APP"
  fi
fi

( cd "$OUT" && ditto -c -k --sequesterRsrc --keepParent "$NAME" "$NAME.zip" )
rm -rf "$STAGE"

echo "Built macOS release archive in $OUT:"
ls -lh "$OUT/$NAME.zip"
