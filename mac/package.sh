#!/bin/sh
# Builds BetterDrive.app for distribution: optimised, universal (Apple silicon
# + Intel), signed with “Developer ID”, then notarised if a notarytool profile
# is given. Result: mac/dist/BetterDrive-<version>.zip
#
#   ./package.sh                       signs only
#   NOTARY_PROFILE=name ./package.sh   signs, notarises and staples the ticket
#
# The profile is created once, by the person who holds the Apple account:
#   xcrun notarytool store-credentials name --apple-id <e-mail> --team-id <team>
# (an app-specific password is asked; it stays in the keychain, never here).
set -eu
cd "$(dirname "$0")"
export DEVELOPER_DIR="${DEVELOPER_DIR:-/Applications/Xcode.app/Contents/Developer}"
IDENTITY="${SIGN_IDENTITY:-Developer ID Application}"
WORK=dist/work
rm -rf "$WORK"
mkdir -p dist

xcodegen generate
# Separate build folder: Xcode's default one holds the development build
# the Finder folder is bound to; leave it alone.
set -- -project BetterDrive.xcodeproj -scheme BetterDrive -configuration Release \
    -derivedDataPath "$WORK" \
    ARCHS="arm64 x86_64" ONLY_ACTIVE_ARCH=NO \
    CODE_SIGN_STYLE=Manual CODE_SIGN_IDENTITY="$IDENTITY" PROVISIONING_PROFILE_SPECIFIER= \
    OTHER_CODE_SIGN_FLAGS="--timestamp" \
    CODE_SIGN_INJECT_BASE_ENTITLEMENTS=NO
[ -n "${VERSION:-}" ] && set -- "$@" "MARKETING_VERSION=$VERSION"
[ -n "${BUILD:-}" ] && set -- "$@" "CURRENT_PROJECT_VERSION=$BUILD"
[ -n "${UPDATE_PUBLIC_KEY:-}" ] && set -- "$@" "BD_UPDATE_PUBLIC_KEY=$UPDATE_PUBLIC_KEY"
xcodebuild "$@" build

APP="$WORK/Build/Products/Release/BetterDrive.app"
VERSION="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' "$APP/Contents/Info.plist")"

# Sparkle: its internal services must carry our signature, the hardened
# runtime and a timestamp, or Apple refuses to notarise. Never --deep (a
# known source of sandbox errors): each piece, from the inside out.
SPARKLE="$APP/Contents/Frameworks/Sparkle.framework"
if [ -d "$SPARKLE" ]; then
    sign() { codesign -f -s "$IDENTITY" -o runtime --timestamp "$@"; }
    sign "$SPARKLE/Versions/B/XPCServices/Installer.xpc"
    sign --preserve-metadata=entitlements "$SPARKLE/Versions/B/XPCServices/Downloader.xpc"
    sign "$SPARKLE/Versions/B/Autoupdate"
    sign "$SPARKLE/Versions/B/Updater.app"
    sign "$SPARKLE"
    # The app's content changed: sign it again with its own entitlements.
    codesign -d --entitlements "$WORK/app.entitlements" --xml "$APP"
    sign --entitlements "$WORK/app.entitlements" "$APP"
    # Sparkle's tools (keys, feed) are used to publish: keep them.
    TOOLS="$WORK/SourcePackages/artifacts/sparkle/Sparkle/bin"
    if [ -d "$TOOLS" ]; then
        rm -rf dist/tools
        cp -R "$TOOLS" dist/tools
    fi
fi
ZIP="dist/BetterDrive-$VERSION.zip"

echo "--- Checks"
lipo -archs "$APP/Contents/MacOS/BetterDrive"
lipo -archs "$APP/Contents/PlugIns/BetterDriveFileProvider.appex/Contents/MacOS/BetterDriveFileProvider"
codesign --verify --deep --strict --verbose=2 "$APP"
codesign -dv "$APP" 2>&1 | grep -E "Authority|TeamIdentifier|flags" || true
# Xcode adds this debugging entitlement by default; Apple refuses to notarise with it.
for target in "$APP" "$APP/Contents/PlugIns/BetterDriveFileProvider.appex"; do
    if codesign -d --entitlements - "$target" 2>/dev/null | grep -q get-task-allow; then
        echo "error: the get-task-allow entitlement is still in $target." >&2
        exit 1
    fi
done

rm -f "$ZIP"
ditto -c -k --keepParent "$APP" "$ZIP"

if [ -n "${NOTARY_PROFILE:-}" ]; then
    echo "--- Notarisation (a few minutes)"
    xcrun notarytool submit "$ZIP" --keychain-profile "$NOTARY_PROFILE" --wait
    xcrun stapler staple "$APP"
    rm -f "$ZIP"
    ditto -c -k --keepParent "$APP" "$ZIP"
    spctl --assess --type execute --verbose=2 "$APP"
else
    echo "--- Not notarised (NOTARY_PROFILE missing): macOS will refuse to open it on another Mac."
fi

# The working app is not kept: a second copy with the same identifier can
# confuse macOS on the development machine.
rm -rf "$WORK"
echo "Ready: mac/$ZIP"
