#!/usr/bin/env bash
# Builds dist/pg-blue.app (universal: Apple Silicon + Intel) and
# dist/pg-blue-<version>-macos.dmg.
#
#   packaging/package-macos.sh            # universal build
#   ARCHS=aarch64 packaging/package-macos.sh   # Apple Silicon only (faster)
#
# Signing: ad-hoc by default. Set SIGN_IDENTITY="Developer ID Application: ..."
# to sign with a real certificate (then notarize, see README).
set -euo pipefail
cd "$(dirname "$0")/.."

APP=pg-blue
VERSION=$(grep -m1 '^version' Cargo.toml | sed -E 's/.*"(.*)".*/\1/')
ARCHS=${ARCHS:-"aarch64 x86_64"}
SIGN_IDENTITY=${SIGN_IDENTITY:--}
DIST=dist
BUNDLE="$DIST/$APP.app"

echo "==> Building $APP $VERSION for: $ARCHS"
BINS=()
for arch in $ARCHS; do
    target="$arch-apple-darwin"
    rustup target add "$target" >/dev/null 2>&1 || true
    MACOSX_DEPLOYMENT_TARGET=11.0 cargo build --release --target "$target"
    BINS+=("target/$target/release/$APP")
done

echo "==> Assembling $BUNDLE"
rm -rf "$BUNDLE"
mkdir -p "$BUNDLE/Contents/MacOS" "$BUNDLE/Contents/Resources"
if [ ${#BINS[@]} -gt 1 ]; then
    lipo -create "${BINS[@]}" -output "$BUNDLE/Contents/MacOS/$APP"
else
    cp "${BINS[0]}" "$BUNDLE/Contents/MacOS/$APP"
fi
strip -x "$BUNDLE/Contents/MacOS/$APP" 2>/dev/null || true
sed "s/__VERSION__/$VERSION/g" packaging/Info.plist > "$BUNDLE/Contents/Info.plist"

# Icon: regenerate from assets/logo.jpg if the .icns is missing or older.
if [ ! -f packaging/AppIcon.icns ] || [ assets/logo.jpg -nt packaging/AppIcon.icns ]; then
    tmp=$(mktemp -d)
    swift packaging/make-icon.swift assets/logo.jpg "$tmp/icon.png"
    mkdir "$tmp/AppIcon.iconset"
    for s in 16 32 128 256 512; do
        sips -z $s $s "$tmp/icon.png" --out "$tmp/AppIcon.iconset/icon_${s}x${s}.png" >/dev/null
        sips -z $((s*2)) $((s*2)) "$tmp/icon.png" --out "$tmp/AppIcon.iconset/icon_${s}x${s}@2x.png" >/dev/null
    done
    iconutil -c icns "$tmp/AppIcon.iconset" -o packaging/AppIcon.icns
    rm -rf "$tmp"
fi
cp packaging/AppIcon.icns "$BUNDLE/Contents/Resources/AppIcon.icns"

echo "==> Signing ($SIGN_IDENTITY)"
if [ "$SIGN_IDENTITY" = "-" ]; then
    codesign --force --deep --sign - "$BUNDLE"
else
    codesign --force --deep --options runtime --timestamp --sign "$SIGN_IDENTITY" "$BUNDLE"
fi
codesign --verify --strict "$BUNDLE"

echo "==> Creating DMG"
DMG="$DIST/$APP-$VERSION-macos.dmg"
stage=$(mktemp -d)
cp -R "$BUNDLE" "$stage/"
ln -s /Applications "$stage/Applications"
rm -f "$DMG"
hdiutil create -volname "$APP $VERSION" -srcfolder "$stage" -ov -format UDZO "$DMG" >/dev/null
rm -rf "$stage"

lipo -info "$BUNDLE/Contents/MacOS/$APP"
ls -lh "$DMG"
echo "Done: $DMG"
