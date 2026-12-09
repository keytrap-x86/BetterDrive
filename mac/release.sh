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

# The release carries one Mac file: a notarised disk image, which is also
# what the app downloads to update itself.
VERSION="$VERSION" NOTARY_PROFILE="$NOTARY_PROFILE" ./dmg.sh
DMG="BetterDrive-$VERSION-macos-universal.dmg"
FEED=dist/feed
rm -rf "$FEED"
mkdir -p "$FEED"
cp "dist/BetterDrive-$VERSION.dmg" "$FEED/$DMG"
# Signs the image with the keychain key and writes appcast.xml.
dist/tools/generate_appcast \
    --download-url-prefix "https://github.com/$REPO/releases/download/v$VERSION/" \
    "$FEED"

echo "--- Ready: $FEED/$DMG and $FEED/appcast.xml"
# Pushing the tag v$VERSION makes the CI prepare a draft release with the
# Windows and Linux files and the notes. This signs those Linux (.tar.gz) and
# Windows (.exe) artifacts offline with the maintainer's Keychain Ed25519 key
# (matching `UPDATE_PUBLIC_KEYS` in `crates/bd-ffi/src/lib.rs`), uploads the
# detached `.sig` files alongside the Mac files, and publishes the release.
if [ "${PUBLISH:-0}" = "1" ]; then
    if [ ! -x dist/tools/sign_update ]; then
        echo "error: dist/tools/sign_update missing (run ./package.sh first)." >&2
        exit 1
    fi
    SIG_WORK="$FEED/sign"
    rm -rf "$SIG_WORK"
    mkdir -p "$SIG_WORK"
    gh release download "v$VERSION" --repo "$REPO" --dir "$SIG_WORK" --pattern '*.tar.gz' --pattern '*.exe'
    set -- "$FEED/$DMG" "$FEED/appcast.xml"
    signed=0
    for artifact in "$SIG_WORK"/*.tar.gz "$SIG_WORK"/*.exe; do
        [ -f "$artifact" ] || continue
        sig="$FEED/$(basename "$artifact").sig"
        dist/tools/sign_update -p "$artifact" > "$sig"
        set -- "$@" "$sig"
        signed=$((signed + 1))
    done
    if [ "$signed" -eq 0 ]; then
        echo "error: no Linux .tar.gz or Windows .exe artifacts found in draft release v$VERSION." >&2
        exit 1
    fi
    rm -rf "$SIG_WORK"
    gh release upload "v$VERSION" "$@" --repo "$REPO" --clobber
    gh release edit "v$VERSION" --repo "$REPO" --draft=false --latest
    echo "Published: https://github.com/$REPO/releases/tag/v$VERSION"
else
    echo "Not published. Once the draft release v$VERSION exists (CI, on the tag), sign the"
    echo "Linux (.tar.gz) and Windows (.exe) assets with the Keychain Ed25519 key and publish:"
    echo "  PUBLISH=1 VERSION=$VERSION BUILD=$BUILD NOTARY_PROFILE=$NOTARY_PROFILE ./release.sh"
    echo "Or manually:"
    echo "  mkdir -p $FEED/sign"
    echo "  gh release download v$VERSION --repo $REPO --dir $FEED/sign --pattern '*.tar.gz' --pattern '*.exe'"
    echo "  for f in $FEED/sign/*.tar.gz $FEED/sign/*.exe; do dist/tools/sign_update -p \"\$f\" > \"$FEED/\$(basename \"\$f\").sig\"; done"
    echo "  gh release upload v$VERSION $FEED/$DMG $FEED/appcast.xml $FEED/*.sig --repo $REPO --clobber"
    echo "  gh release edit v$VERSION --repo $REPO --draft=false --latest"
fi
