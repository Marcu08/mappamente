#!/usr/bin/env bash
# Builds a macOS .app bundle, a distributable zip and a DMG.
#
# Usage: build-app.sh <bin-dir> <version> <output-dir> <repo-root> [arch-label]
#
# Optional signing / notarisation environment:
#   MACOS_SIGNING_IDENTITY   Developer ID Application identity; omit for ad-hoc signing
#   MACOS_NOTARY_PROFILE     notarytool keychain profile (or use the Apple ID trio below)
#   MACOS_NOTARY_APPLE_ID, MACOS_NOTARY_TEAM_ID, MACOS_NOTARY_PASSWORD
set -euo pipefail

if [ "$#" -lt 4 ]; then
    echo "usage: $0 <bin-dir> <version> <output-dir> <repo-root> [arch-label]" >&2
    exit 2
fi

BIN_DIR="$1"
VERSION="$2"
OUT_DIR="$3"
REPO_ROOT="$4"
ARCH_LABEL="${5:-macos-arm64}"

APP_NAME="Mappamente"
APP="$OUT_DIR/$APP_NAME.app"
RESOURCES="$APP/Contents/Resources"
MACOS_DIR="$APP/Contents/MacOS"

rm -rf "$APP"
mkdir -p "$MACOS_DIR" "$RESOURCES"

cp "$BIN_DIR/mappamente-desktop" "$MACOS_DIR/mappamente-desktop"
cp "$BIN_DIR/mappamente" "$MACOS_DIR/mappamente"
cp "$BIN_DIR/mappamente-mcp" "$MACOS_DIR/mappamente-mcp"
chmod +x "$MACOS_DIR/mappamente-desktop" "$MACOS_DIR/mappamente" "$MACOS_DIR/mappamente-mcp"

sed "s/@VERSION@/$VERSION/g" "$REPO_ROOT/packaging/macos/Info.plist.in" > "$APP/Contents/Info.plist"

# Build the .icns from the shipped 256x256 PNG using the macOS-native tools.
ICONSET="$(mktemp -d)/mappamente.iconset"
mkdir -p "$ICONSET"
SOURCE_ICON="$REPO_ROOT/assets/icon.png"
for size in 16 32 128 256 512; do
    sips -z "$size" "$size" "$SOURCE_ICON" --out "$ICONSET/icon_${size}x${size}.png" >/dev/null
    double=$((size * 2))
    sips -z "$double" "$double" "$SOURCE_ICON" --out "$ICONSET/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$ICONSET" -o "$RESOURCES/mappamente.icns"

IDENTITY="${MACOS_SIGNING_IDENTITY:-}"
if [ -z "$IDENTITY" ]; then
    IDENTITY="$(security find-identity -v -p codesigning 2>/dev/null | awk '/Developer ID Application/ {print $2; exit}' || true)"
fi
if [ -z "$IDENTITY" ]; then
    echo "No Developer ID Application identity found: applying an ad-hoc signature."
    codesign --force --deep --sign - "$APP"
else
    echo "Signing with identity: $IDENTITY"
    codesign --force --deep --options runtime --timestamp --sign "$IDENTITY" "$APP"
fi

if [ -n "${MACOS_NOTARY_PROFILE:-}" ]; then
    NOTARY_ZIP="$(mktemp -d)/notarize.zip"
    ditto -c -k --keepParent "$APP" "$NOTARY_ZIP"
    xcrun notarytool submit "$NOTARY_ZIP" --keychain-profile "$MACOS_NOTARY_PROFILE" --wait
    xcrun stapler staple "$APP"
elif [ -n "${MACOS_NOTARY_APPLE_ID:-}" ] && [ -n "${MACOS_NOTARY_TEAM_ID:-}" ] && [ -n "${MACOS_NOTARY_PASSWORD:-}" ]; then
    NOTARY_ZIP="$(mktemp -d)/notarize.zip"
    ditto -c -k --keepParent "$APP" "$NOTARY_ZIP"
    xcrun notarytool submit "$NOTARY_ZIP" \
        --apple-id "$MACOS_NOTARY_APPLE_ID" \
        --team-id "$MACOS_NOTARY_TEAM_ID" \
        --password "$MACOS_NOTARY_PASSWORD" --wait
    xcrun stapler staple "$APP"
fi

ZIP_PATH="$OUT_DIR/Mappamente-$VERSION-$ARCH_LABEL.zip"
STAGE="$(mktemp -d)"
cp -R "$APP" "$STAGE/$APP_NAME.app"
cp "$BIN_DIR/mappamente" "$BIN_DIR/mappamente-mcp" "$STAGE/"
cp "$REPO_ROOT/README.md" "$REPO_ROOT/CHANGELOG.md" "$REPO_ROOT/LICENSE-MIT" "$REPO_ROOT/LICENSE-APACHE" "$STAGE/"
mkdir -p "$STAGE/docs"
cp "$REPO_ROOT/docs/BUILDING.md" "$REPO_ROOT/docs/cli.md" "$REPO_ROOT/docs/design.md" \
   "$REPO_ROOT/docs/file-format.md" "$REPO_ROOT/docs/logo.svg" \
   "$REPO_ROOT/docs/preview.png" "$REPO_ROOT/docs/preview-dark.png" "$STAGE/docs/"
(cd "$STAGE" && zip -q -r -y "$ZIP_PATH" .)

DMG_STAGE="$(mktemp -d)"
cp -R "$APP" "$DMG_STAGE/$APP_NAME.app"
ln -s /Applications "$DMG_STAGE/Applications"
DMG_PATH="$OUT_DIR/Mappamente-$VERSION-$ARCH_LABEL.dmg"
hdiutil create -volname "$APP_NAME $VERSION" -srcfolder "$DMG_STAGE" -ov -format UDZO "$DMG_PATH" >/dev/null

echo "Built:"
echo "  $ZIP_PATH"
echo "  $DMG_PATH"
