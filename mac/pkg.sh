#!/bin/sh
# Builds a signed, per-machine macOS installer package (.pkg) targeting
# /Applications for MDM fleet deployment (Jamf Pro, Kandji, Intune, Munki).
# Preserves the Developer ID signature of BetterDrive.app without modifying Info.plist.
#
#   VERSION=0.3.31 INSTALLER_SIGN_IDENTITY="Developer ID Installer: ..." NOTARY_PROFILE=name ./pkg.sh
#
# Needs dist/BetterDrive-<version>.zip, made by package.sh or release.sh.
# Result: dist/BetterDrive-<version>-macos-universal.pkg
set -eu
cd "$(dirname "$0")"
: "${VERSION:?set VERSION, for example 0.3.31}"
export DEVELOPER_DIR="${DEVELOPER_DIR:-/Applications/Xcode.app/Contents/Developer}"
INSTALLER_IDENTITY="${INSTALLER_SIGN_IDENTITY:-Developer ID Installer}"
BUNDLE_ID="${BD_BUNDLE_ID:-$(sed -n 's/^BD_BUNDLE_ID *= *//p' Config.xcconfig)}"
BUNDLE_ID="${BUNDLE_ID:-io.github.keytrap-x86.betterdrive}"

ZIP="dist/BetterDrive-$VERSION.zip"
PKG="dist/BetterDrive-$VERSION-macos-universal.pkg"
COMPONENT_PKG="dist/BetterDrive-$VERSION-component.pkg"
STAGE="dist/pkg-root"

if [ ! -f "$ZIP" ]; then
    echo "error: $ZIP not found. Run package.sh first." >&2
    exit 1
fi

rm -rf "$STAGE" "$COMPONENT_PKG" "$PKG"
mkdir -p "$STAGE/Applications"
ditto -x -k "$ZIP" "$STAGE/Applications"

# Verify the signed app bundle is intact before wrapping it in the .pkg.
codesign --verify --deep --strict "$STAGE/Applications/BetterDrive.app"

# Disable bundle relocation so MDM upgrades always replace /Applications/BetterDrive.app.
COMPONENT_PLIST="dist/pkg-components.plist"
pkgbuild --analyze --root "$STAGE" "$COMPONENT_PLIST"
/usr/libexec/PlistBuddy -c "Set :0:BundleIsRelocatable false" "$COMPONENT_PLIST"

pkgbuild \
    --root "$STAGE" \
    --component-plist "$COMPONENT_PLIST" \
    --identifier "$BUNDLE_ID.pkg" \
    --version "$VERSION" \
    --install-location "/" \
    "$COMPONENT_PKG"

if [ -n "${UNSIGNED_PKG:-}" ]; then
    productbuild \
        --package "$COMPONENT_PKG" \
        "$PKG"
else
    productbuild \
        --package "$COMPONENT_PKG" \
        --sign "$INSTALLER_IDENTITY" \
        --timestamp \
        "$PKG"
fi

# Clean up staging copy so macOS never sees a duplicate bundle on the build Mac.
rm -rf "$STAGE" "$COMPONENT_PKG" "$COMPONENT_PLIST"

if [ -n "${NOTARY_PROFILE:-}" ]; then
    echo "--- Notarising .pkg (a few minutes)"
    xcrun notarytool submit "$PKG" --keychain-profile "$NOTARY_PROFILE" --wait
    xcrun stapler staple "$PKG"
    spctl --assess --type install --verbose=2 "$PKG"
else
    echo "--- Not notarised (NOTARY_PROFILE missing): Gatekeeper may warn on unmanaged Macs."
fi

echo "Ready: mac/$PKG"
