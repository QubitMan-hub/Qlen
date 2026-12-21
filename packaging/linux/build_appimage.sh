#!/usr/bin/env bash
set -euo pipefail

# Builds a clean 1-download Linux Qlen.AppImage (or validates Qlen.AppDir with --appdir-only).
# Usage: ./packaging/linux/build_appimage.sh <Qlen-bin> <qlen-kms-helper-bin> <version> <arch> <out-dir> [--appdir-only]

QLEN_BIN="${1:?missing Qlen binary path}"
KMS_BIN="${2:?missing qlen-kms-helper binary path}"
VERSION="${3:?missing version}"
ARCH="${4:-x86_64}"
OUT_DIR="${5:-dist}"
MODE="${6:-appimage}"

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
APPDIR="$OUT_DIR/Qlen.AppDir"

rm -rf "$APPDIR"
mkdir -p \
  "$APPDIR/usr/bin" \
  "$APPDIR/usr/share/applications" \
  "$APPDIR/usr/share/metainfo" \
  "$APPDIR/usr/share/icons/hicolor/16x16/apps" \
  "$APPDIR/usr/share/icons/hicolor/32x32/apps" \
  "$APPDIR/usr/share/icons/hicolor/64x64/apps" \
  "$APPDIR/usr/share/icons/hicolor/128x128/apps" \
  "$APPDIR/usr/share/icons/hicolor/256x256/apps" \
  "$APPDIR/usr/share/icons/hicolor/512x512/apps" \
  "$APPDIR/usr/share/icons/hicolor/scalable/apps"

cp "$QLEN_BIN" "$APPDIR/usr/bin/Qlen"
cp "$KMS_BIN" "$APPDIR/usr/bin/qlen-kms-helper"
chmod +x "$APPDIR/usr/bin/Qlen" "$APPDIR/usr/bin/qlen-kms-helper"

cat > "$APPDIR/AppRun" <<'EOF'
#!/usr/bin/env bash
HERE="$(dirname "$(readlink -f "${0}")")"
export PATH="$HERE/usr/bin:$PATH"
exec "$HERE/usr/bin/Qlen" "$@"
EOF
chmod +x "$APPDIR/AppRun"

DESKTOP_SRC="$REPO_ROOT/packaging/linux/com.qubitman.Qlen.desktop"
cp "$DESKTOP_SRC" "$APPDIR/com.qubitman.Qlen.desktop"
cp "$DESKTOP_SRC" "$APPDIR/usr/share/applications/com.qubitman.Qlen.desktop"
cp "$REPO_ROOT/packaging/linux/com.qubitman.Qlen.metainfo.xml" "$APPDIR/usr/share/metainfo/com.qubitman.Qlen.metainfo.xml"

PNG_DIR="$REPO_ROOT/assets/icons/png"
cp "$PNG_DIR/qlen-16.png"  "$APPDIR/usr/share/icons/hicolor/16x16/apps/com.qubitman.Qlen.png"
cp "$PNG_DIR/qlen-32.png"  "$APPDIR/usr/share/icons/hicolor/32x32/apps/com.qubitman.Qlen.png"
cp "$PNG_DIR/qlen-64.png"  "$APPDIR/usr/share/icons/hicolor/64x64/apps/com.qubitman.Qlen.png"
cp "$PNG_DIR/qlen-128.png" "$APPDIR/usr/share/icons/hicolor/128x128/apps/com.qubitman.Qlen.png"
cp "$PNG_DIR/qlen-256.png" "$APPDIR/usr/share/icons/hicolor/256x256/apps/com.qubitman.Qlen.png"
cp "$PNG_DIR/qlen-512.png" "$APPDIR/usr/share/icons/hicolor/512x512/apps/com.qubitman.Qlen.png"
cp "$REPO_ROOT/assets/icons/qlen-app.svg" "$APPDIR/usr/share/icons/hicolor/scalable/apps/com.qubitman.Qlen.svg"
cp "$PNG_DIR/qlen-256.png" "$APPDIR/com.qubitman.Qlen.png"
ln -sf com.qubitman.Qlen.png "$APPDIR/.DirIcon"

if command -v desktop-file-validate >/dev/null 2>&1; then
  desktop-file-validate "$APPDIR/com.qubitman.Qlen.desktop"
fi

if [ "$MODE" = "--appdir-only" ]; then
  echo "PASS Qlen.AppDir validated at $APPDIR"
  exit 0
fi

TOOL="${APPIMAGETOOL:-appimagetool}"
OUT_APPIMAGE="$OUT_DIR/Qlen-${VERSION}-linux-${ARCH}.AppImage"
rm -f "$OUT_APPIMAGE"

ARCH="$ARCH" "$TOOL" --appimage-extract-and-run "$APPDIR" "$OUT_APPIMAGE"
chmod +x "$OUT_APPIMAGE"
ls -lh "$OUT_APPIMAGE"
sha256sum "$OUT_APPIMAGE"
