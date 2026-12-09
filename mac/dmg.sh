#!/bin/sh
# Wraps the packaged app in a disk image, the usual way to install a Mac app:
# open the image, drag BetterDrive to Applications.
#
#   VERSION=0.1.0 NOTARY_PROFILE=name ./dmg.sh
#
# Needs dist/BetterDrive-<version>.zip, made by package.sh or release.sh.
# With NOTARY_PROFILE or App Store Connect API key credentials, the image
# itself is notarised and stapled so that it opens without a warning on
# another Mac. Result: dist/BetterDrive-<version>.dmg
set -eu
cd "$(dirname "$0")"
# shellcheck source=mac/ci-helpers.sh
. ./ci-helpers.sh
trap bd_cleanup_signing_env EXIT INT TERM

VERSION="$(bd_derive_version || true)"
: "${VERSION:?set VERSION, for example 0.1.0}"
export DEVELOPER_DIR="${DEVELOPER_DIR:-/Applications/Xcode.app/Contents/Developer}"
IDENTITY="${SIGN_IDENTITY:-Developer ID Application}"
ZIP="dist/BetterDrive-$VERSION.zip"
DMG="dist/BetterDrive-$VERSION.dmg"
STAGE=dist/dmg
if [ ! -f "$ZIP" ]; then
    echo "error: $ZIP not found. Run package.sh first." >&2
    exit 1
fi

bd_setup_ephemeral_keychain

rm -rf "$STAGE" "$DMG"
mkdir -p "$STAGE"
ditto -x -k "$ZIP" "$STAGE"
ln -s /Applications "$STAGE/Applications"
hdiutil create -volname "BetterDrive" -srcfolder "$STAGE" -fs APFS -format UDZO -ov "$DMG"
# The copy of the app in the staging folder must not stay: a second copy with
# the same identifier can confuse macOS on the development machine.
rm -rf "$STAGE"
if [ -n "${KEYCHAIN_PATH:-}" ]; then
    codesign -s "$IDENTITY" --keychain "$KEYCHAIN_PATH" --timestamp "$DMG"
else
    codesign -s "$IDENTITY" --timestamp "$DMG"
fi

if bd_has_notary_credentials; then
    echo "--- Notarisation (a few minutes)"
    bd_notarize_file "$DMG"
    xcrun stapler staple "$DMG"
    spctl --assess --type open --context context:primary-signature --verbose=2 "$DMG"
else
    echo "--- Not notarised (no NOTARY_PROFILE or App Store Connect API key): macOS will warn when the image is opened on another Mac."
fi
echo "Ready: mac/$DMG"
