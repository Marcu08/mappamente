#!/usr/bin/env bash
# Builds a Debian package for Mappamente.
#
# Usage: build-deb.sh <bin-dir> <version> <arch> <output-dir> <repo-root>
set -euo pipefail

if [ "$#" -lt 5 ]; then
    echo "usage: $0 <bin-dir> <version> <arch> <output-dir> <repo-root>" >&2
    exit 2
fi

BIN_DIR="$1"
VERSION="$2"
ARCH="$3"
OUT_DIR="$4"
REPO_ROOT="$5"

STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT

install -Dm755 "$BIN_DIR/mappamente-desktop" "$STAGE/usr/bin/mappamente-desktop"
install -Dm755 "$BIN_DIR/mappamente" "$STAGE/usr/bin/mappamente"
install -Dm755 "$BIN_DIR/mappamente-mcp" "$STAGE/usr/bin/mappamente-mcp"
install -Dm644 "$REPO_ROOT/packaging/linux/mappamente.desktop" "$STAGE/usr/share/applications/mappamente.desktop"
install -Dm644 "$REPO_ROOT/packaging/linux/mappamente.xml" "$STAGE/usr/share/mime/packages/mappamente.xml"
install -Dm644 "$REPO_ROOT/assets/icon.png" "$STAGE/usr/share/icons/hicolor/256x256/apps/mappamente.png"

DOC_DIR="$STAGE/usr/share/doc/mappamente"
mkdir -p "$DOC_DIR/docs"
cp "$REPO_ROOT/README.md" "$REPO_ROOT/CHANGELOG.md" "$REPO_ROOT/LICENSE-MIT" "$REPO_ROOT/LICENSE-APACHE" "$DOC_DIR/"
cp "$REPO_ROOT/docs/BUILDING.md" "$REPO_ROOT/docs/cli.md" "$REPO_ROOT/docs/design.md" \
   "$REPO_ROOT/docs/file-format.md" "$REPO_ROOT/docs/logo.svg" \
   "$REPO_ROOT/docs/preview.png" "$REPO_ROOT/docs/preview-dark.png" "$DOC_DIR/docs/"
gzip -9 -n -c "$REPO_ROOT/CHANGELOG.md" > "$DOC_DIR/changelog.gz"

mkdir -p "$STAGE/DEBIAN"
cat > "$STAGE/DEBIAN/control" <<EOF
Package: mappamente
Version: $VERSION
Section: editors
Priority: optional
Architecture: $ARCH
Depends: libc6 (>= 2.31), libgcc-s1, libx11-6, libxkbcommon0, libwayland-client0, libgl1, libvulkan1, xdg-utils
Recommends: fonts-dejavu-core, desktop-file-utils
Maintainer: Mappamente contributors
Homepage: https://github.com/Marcu08/mappamente
Description: Lightweight native mind map editor
 Mappamente is a native mind map editor written in Rust. It edits .mappa JSON
 documents with notes, colors and links, exports SVG/PNG/PDF/JPEG and includes
 an optional AI assistant and a stdio MCP server.
EOF

(cd "$STAGE" && find usr -type f -print0 | sort -z | xargs -0 md5sum > DEBIAN/md5sums)

mkdir -p "$OUT_DIR"
DEB_PATH="$OUT_DIR/Mappamente-$VERSION-linux-x64.deb"
dpkg-deb --root-owner-group --build "$STAGE" "$DEB_PATH"
echo "Built: $DEB_PATH"
