#!/bin/sh
# The Mac part of a version: signed and notarised app in a disk image, and
# the signed update feed. With PUBLISH=1 they are added to the draft release
# the CI made for the tag, which is then published.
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

if [ -n "$PKG" ]; then
    cp "dist/$PKG" "$FEED/$PKG"
    echo "--- Ready: $FEED/$DMG, $FEED/$PKG and $FEED/appcast.xml"
else
    echo "--- Ready: $FEED/$DMG and $FEED/appcast.xml"
fi
# Pushing the tag v$VERSION makes the CI prepare a draft release with the
# Windows and Linux files and the notes. This adds the Mac files to it and
# publishes it.
if [ "${PUBLISH:-0}" = "1" ]; then
    if [ -n "$PKG" ]; then
        gh release upload "v$VERSION" "$FEED/$DMG" "$FEED/$PKG" "$FEED/appcast.xml" --repo "$REPO" --clobber
    else
        gh release upload "v$VERSION" "$FEED/$DMG" "$FEED/appcast.xml" --repo "$REPO" --clobber
    fi
    gh release edit "v$VERSION" --repo "$REPO" --draft=false --latest
    echo "Published: https://github.com/$REPO/releases/tag/v$VERSION"
    echo "GitHub Actions (publish-packages.yml) will now update the APT repository, Winget, Scoop, and Homebrew Cask."
else
    echo "Not published. Once the draft release v$VERSION exists (CI, on the tag):"
    if [ -n "$PKG" ]; then
        echo "  gh release upload v$VERSION $FEED/$DMG $FEED/$PKG $FEED/appcast.xml --repo $REPO --clobber"
    else
        echo "  gh release upload v$VERSION $FEED/$DMG $FEED/appcast.xml --repo $REPO --clobber"
    fi
    echo "  gh release edit v$VERSION --repo $REPO --draft=false --latest"
    echo "Publishing the release triggers publish-packages.yml for APT, Winget, Scoop, and Homebrew Cask."
fi
