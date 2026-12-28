#!/bin/sh
# The Mac part of a version: signed and notarised app in a disk image, and
# the signed update feed. PUBLISH=1 also signs the Windows/Linux manifest
# and publishes the verified CI draft. Set CONFIRM_UPDATE_COMMIT to the full
# SHA of the independently reviewed commit before publishing.
#
#   VERSION=0.0.2 BUILD=2 NOTARY_PROFILE=betterdrive-notary ./release.sh
#
# BUILD must increase with every version: it is what Sparkle compares.
# Prerequisite, once: `dist/tools/generate_keys` (creates the update signing
# key in the keychain and prints the public key, to pass here as
# UPDATE_PUBLIC_KEY or to write in Config.xcconfig).
set -eu
cd "$(dirname "$0")"
: "${VERSION:?set VERSION, for example 0.0.2}"
: "${BUILD:?set BUILD, an integer that increases with every version}"
: "${NOTARY_PROFILE:?set NOTARY_PROFILE: an update must be notarised}"
REPO="${UPDATE_REPO:-$(sed -n 's/^BD_UPDATE_REPO *= *//p' Config.xcconfig)}"
KEY="${UPDATE_PUBLIC_KEY:-$(sed -n 's/^BD_UPDATE_PUBLIC_KEY *= *//p' Config.xcconfig)}"
if [ -z "$KEY" ]; then
    echo "error: update public key missing (UPDATE_PUBLIC_KEY or Config.xcconfig)." >&2
    exit 1
fi

if [ "${PUBLISH:-0}" = "1" ]; then
    : "${CONFIRM_UPDATE_COMMIT:?set CONFIRM_UPDATE_COMMIT to the reviewed commit SHA}"
    if ! command -v cargo >/dev/null 2>&1; then
        export PATH="$HOME/.cargo/bin:/opt/homebrew/opt/rustup/bin:/usr/local/opt/rustup/bin:$PATH"
    fi
    python3 -I ../.github/release.py preflight "$REPO" "$VERSION"
fi

VERSION="$VERSION" BUILD="$BUILD" UPDATE_PUBLIC_KEY="$KEY" NOTARY_PROFILE="$NOTARY_PROFILE" ./package.sh

# The release carries a notarised disk image (also used by Sparkle auto-updates),
# plus an optional per-machine .pkg installer for MDM fleet deployment.
VERSION="$VERSION" NOTARY_PROFILE="$NOTARY_PROFILE" ./dmg.sh
DMG="BetterDrive-$VERSION-macos-universal.dmg"
PKG=""
if [ "${BUILD_PKG:-0}" = "1" ] || [ -n "${INSTALLER_SIGN_IDENTITY:-}" ]; then
    VERSION="$VERSION" NOTARY_PROFILE="$NOTARY_PROFILE" ./pkg.sh
    PKG="BetterDrive-$VERSION-macos-universal.pkg"
fi
FEED=dist/feed
rm -rf "$FEED"
mkdir -p "$FEED"
cp "dist/BetterDrive-$VERSION.dmg" "$FEED/$DMG"
# Signs the image with the keychain key and writes appcast.xml.
dist/tools/generate_appcast \
    --download-url-prefix "https://github.com/$REPO/releases/download/v$VERSION/" \
    "$FEED"

set -- "$FEED/$DMG" "$FEED/appcast.xml"
if [ -n "$PKG" ]; then
    cp "dist/$PKG" "$FEED/$PKG"
    set -- "$@" "$FEED/$PKG"
fi

if [ "${PUBLISH:-0}" = "1" ]; then
    python3 -I ../.github/release.py publish "$REPO" "$VERSION" "$@"
    echo "Published: https://github.com/$REPO/releases/tag/v$VERSION"
else
    echo "Mac files ready in $FEED. Nothing published."
    echo "Once tag CI has passed, re-run with PUBLISH=1 and CONFIRM_UPDATE_COMMIT=<reviewed full SHA>."
fi
