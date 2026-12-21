#!/usr/bin/env bash
set -euo pipefail

# Builds a clean 1-download Qlen.dmg containing Qlen.app (Concept D icon, Info.plist, permissions).
# Usage: ./packaging/macos/build_dmg.sh <path-to-Qlen-binary> <version> <arch> <output-dir>

BIN_PATH="${1:?missing Qlen binary path}"
VERSION="${2:?missing version}"
ARCH="${3:-arm64}"
OUT_DIR="${4:-dist}"

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
WORK_DIR="$(mktemp -d)"
trap 'rm -rf "$WORK_DIR"' EXIT

APP_DIR="$WORK_DIR/Qlen.app"
ICONSET_DIR="$WORK_DIR/Qlen.iconset"
STAGE_DIR="$WORK_DIR/dmg-stage"

mkdir -p "$APP_DIR/Contents/MacOS" "$APP_DIR/Contents/Resources" "$ICONSET_DIR" "$STAGE_DIR" "$OUT_DIR"

cp "$BIN_PATH" "$APP_DIR/Contents/MacOS/Qlen"
chmod +x "$APP_DIR/Contents/MacOS/Qlen"

sed "s/__QLEN_VERSION__/${VERSION}/g" "$REPO_ROOT/packaging/macos/Info.plist" > "$APP_DIR/Contents/Info.plist"

# Assemble macOS multi-resolution .icns from Concept D PNG masters.
PNG_DIR="$REPO_ROOT/assets/icons/png"
cp "$PNG_DIR/qlen-16.png"  "$ICONSET_DIR/icon_16x16.png"
cp "$PNG_DIR/qlen-32.png"  "$ICONSET_DIR/icon_16x16@2x.png"
cp "$PNG_DIR/qlen-32.png"  "$ICONSET_DIR/icon_32x32.png"
cp "$PNG_DIR/qlen-64.png"  "$ICONSET_DIR/icon_32x32@2x.png"
cp "$PNG_DIR/qlen-128.png" "$ICONSET_DIR/icon_128x128.png"
cp "$PNG_DIR/qlen-256.png" "$ICONSET_DIR/icon_128x128@2x.png"
cp "$PNG_DIR/qlen-256.png" "$ICONSET_DIR/icon_256x256.png"
cp "$PNG_DIR/qlen-512.png" "$ICONSET_DIR/icon_256x256@2x.png"
cp "$PNG_DIR/qlen-512.png" "$ICONSET_DIR/icon_512x512.png"
if [ -f "$PNG_DIR/qlen-1024.png" ]; then
  cp "$PNG_DIR/qlen-1024.png" "$ICONSET_DIR/icon_512x512@2x.png"
else
  sips -z 1024 1024 "$PNG_DIR/qlen-512.png" --out "$ICONSET_DIR/icon_512x512@2x.png" >/dev/null
fi
iconutil -c icns "$ICONSET_DIR" -o "$APP_DIR/Contents/Resources/Qlen.icns"

# Ad-hoc sign by default (or use APPLE_SIGNING_IDENTITY for Developer ID).
SIGN_ID="${APPLE_SIGNING_IDENTITY:--}"
codesign --force --deep --sign "$SIGN_ID" "$APP_DIR"

cp -R "$APP_DIR" "$STAGE_DIR/Qlen.app"
ln -s /Applications "$STAGE_DIR/Applications"

DMG_NAME="Qlen-${VERSION}-macos-${ARCH}.dmg"
DMG_PATH="$OUT_DIR/$DMG_NAME"
rm -f "$DMG_PATH"

hdiutil create \
  -volname "Qlen" \
  -srcfolder "$STAGE_DIR" \
  -ov \
  -format UDZO \
  "$DMG_PATH"

ls -lh "$DMG_PATH"
shasum -a 256 "$DMG_PATH"
