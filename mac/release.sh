#!/bin/sh
# Publishes a version: signed and notarised app, signed update feed, then a
# GitHub release in the public repository.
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

ZIP="BetterDrive-$VERSION.zip"
FEED=dist/feed
rm -rf "$FEED"
mkdir -p "$FEED"
cp "dist/$ZIP" "$FEED/"
# Signs the archive with the keychain key and writes appcast.xml.
dist/tools/generate_appcast \
    --download-url-prefix "https://github.com/$REPO/releases/download/v$VERSION/" \
    "$FEED"

echo "--- Ready: $FEED/$ZIP and $FEED/appcast.xml"
if [ "${PUBLISH:-0}" = "1" ]; then
    gh release create "v$VERSION" "$FEED/$ZIP" "$FEED/appcast.xml" \
        --repo "$REPO" --target "$(git rev-parse HEAD)" --title "BetterDrive $VERSION" --notes "${NOTES:-Version $VERSION}"
    echo "Published: https://github.com/$REPO/releases/tag/v$VERSION"
else
    echo "Not published (PUBLISH=1 to create the GitHub release in $REPO)."
fi
