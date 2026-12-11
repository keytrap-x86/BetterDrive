#!/bin/sh
# The Mac part of a version: signed and notarised app in a disk image, and
# the signed update feed. With PUBLISH=1 they are added to the draft release
# the CI made for the tag, which is then published.
#
# Local workflow:
#   VERSION=0.0.2 BUILD=2 NOTARY_PROFILE=betterdrive-notary ./release.sh
#
# CI workflow (VERSION and BUILD derived automatically from tag / project.yml):
#   MACOS_CERT_P12_BASE64=... MACOS_CERT_PASSWORD=... \
#   NOTARY_KEY_BASE64=... NOTARY_KEY_ID=... NOTARY_ISSUER_ID=... \
#   SPARKLE_PRIVATE_KEY=... ./release.sh
#
# BUILD must increase with every version: it is what Sparkle compares.
# Prerequisite, once: `dist/tools/generate_keys` (creates the update signing
# key in the keychain and prints the public key, to pass here as
# UPDATE_PUBLIC_KEY or to write in Config.xcconfig).
set -eu
cd "$(dirname "$0")"
# shellcheck source=mac/ci-helpers.sh
. ./ci-helpers.sh
trap bd_cleanup_signing_env EXIT INT TERM

VERSION="$(bd_derive_version || true)"
BUILD="$(bd_derive_build || true)"
: "${VERSION:?set VERSION (or push a v* tag / set MARKETING_VERSION in mac/project.yml)}"
: "${BUILD:?set BUILD (or set CURRENT_PROJECT_VERSION in mac/project.yml)}"
if ! bd_has_notary_credentials; then
    echo "error: set NOTARY_PROFILE or NOTARY_KEY_ID/NOTARY_ISSUER_ID/(NOTARY_KEY_PATH|NOTARY_KEY_BASE64): an update must be notarised." >&2
    exit 1
fi

REPO="${UPDATE_REPO:-$(sed -n 's/^BD_UPDATE_REPO *= *//p' Config.xcconfig)}"
KEY="${UPDATE_PUBLIC_KEY:-$(sed -n 's/^BD_UPDATE_PUBLIC_KEY *= *//p' Config.xcconfig)}"
if [ -z "$KEY" ]; then
    echo "error: update public key missing (UPDATE_PUBLIC_KEY or Config.xcconfig)." >&2
    exit 1
fi

# Initialise CI ephemeral keychain and notarisation key once so package.sh and
# dmg.sh share them and cleanup happens when release.sh exits.
bd_setup_ephemeral_keychain
bd_prepare_notary_key

VERSION="$VERSION" BUILD="$BUILD" UPDATE_PUBLIC_KEY="$KEY" ./package.sh

# The release carries a notarised disk image (also used by Sparkle auto-updates),
# plus an optional per-machine .pkg installer for MDM fleet deployment.
VERSION="$VERSION" ./dmg.sh
DMG="BetterDrive-$VERSION-macos-universal.dmg"
PKG=""
if [ "${BUILD_PKG:-0}" = "1" ] || [ -n "${INSTALLER_SIGN_IDENTITY:-}" ]; then
    VERSION="$VERSION" NOTARY_PROFILE="${NOTARY_PROFILE:-}" ./pkg.sh
    PKG="BetterDrive-$VERSION-macos-universal.pkg"
fi
FEED=dist/feed
rm -rf "$FEED"
mkdir -p "$FEED"
cp "dist/BetterDrive-$VERSION.dmg" "$FEED/$DMG"
# Signs the image with the Sparkle EdDSA key (stdin in CI, keychain locally)
# and writes appcast.xml.
if [ -n "${SPARKLE_PRIVATE_KEY:-}" ]; then
    printf '%s' "$SPARKLE_PRIVATE_KEY" | dist/tools/generate_appcast \
        --ed-key-file - \
        --download-url-prefix "https://github.com/$REPO/releases/download/v$VERSION/" \
        "$FEED"
else
    dist/tools/generate_appcast \
        --download-url-prefix "https://github.com/$REPO/releases/download/v$VERSION/" \
        "$FEED"
fi

if [ -n "$PKG" ]; then
    cp "dist/$PKG" "$FEED/$PKG"
    echo "--- Ready: $FEED/$DMG, $FEED/$PKG and $FEED/appcast.xml"
else
    echo "--- Ready: $FEED/$DMG and $FEED/appcast.xml"
fi
# Pushing the tag v$VERSION makes the CI prepare a release with all platform
# files. PUBLISH=1 is kept for manual local publishing.
if [ "${PUBLISH:-0}" = "1" ]; then
    if [ -n "$PKG" ]; then
        gh release upload "v$VERSION" "$FEED/$DMG" "$FEED/$PKG" "$FEED/appcast.xml" --repo "$REPO" --clobber
    else
        gh release upload "v$VERSION" "$FEED/$DMG" "$FEED/appcast.xml" --repo "$REPO" --clobber
    fi
    gh release edit "v$VERSION" --repo "$REPO" --draft=false --latest
    echo "Published: https://github.com/$REPO/releases/tag/v$VERSION"
else
    echo "Not published. Once the draft release v$VERSION exists (CI, on the tag):"
    if [ -n "$PKG" ]; then
        echo "  gh release upload v$VERSION $FEED/$DMG $FEED/$PKG $FEED/appcast.xml --repo $REPO --clobber"
    else
        echo "  gh release upload v$VERSION $FEED/$DMG $FEED/appcast.xml --repo $REPO --clobber"
    fi
    echo "  gh release edit v$VERSION --repo $REPO --draft=false --latest"
fi
