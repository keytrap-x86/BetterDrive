#!/bin/sh
# Fabrique BetterDrive.app pour la distribution : version optimisée, universelle
# (Apple silicon + Intel), signée « Developer ID », puis notarisée si un profil
# notarytool est fourni. Résultat : mac/dist/BetterDrive-<version>.zip
#
#   ./package.sh                      signe seulement
#   NOTARY_PROFILE=nom ./package.sh   signe, notarise et agrafe le ticket
#
# Le profil se crée une fois, par la personne titulaire du compte Apple :
#   xcrun notarytool store-credentials nom --apple-id <e-mail> --team-id <équipe>
# (un mot de passe d'app est demandé ; il reste dans le trousseau, jamais ici).
set -eu
cd "$(dirname "$0")"
export DEVELOPER_DIR="${DEVELOPER_DIR:-/Applications/Xcode.app/Contents/Developer}"
IDENTITY="${SIGN_IDENTITY:-Developer ID Application}"
WORK=dist/work
rm -rf "$WORK"
mkdir -p dist

xcodegen generate
# Dossier de build à part : celui par défaut de Xcode porte la version de
# développement à laquelle le dossier du Finder est lié, on n'y touche pas.
xcodebuild -project BetterDrive.xcodeproj -scheme BetterDrive -configuration Release \
    -derivedDataPath "$WORK" \
    ARCHS="arm64 x86_64" ONLY_ACTIVE_ARCH=NO \
    CODE_SIGN_STYLE=Manual CODE_SIGN_IDENTITY="$IDENTITY" PROVISIONING_PROFILE_SPECIFIER= \
    OTHER_CODE_SIGN_FLAGS="--timestamp" \
    CODE_SIGN_INJECT_BASE_ENTITLEMENTS=NO \
    build

APP="$WORK/Build/Products/Release/BetterDrive.app"
VERSION="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' "$APP/Contents/Info.plist")"
ZIP="dist/BetterDrive-$VERSION.zip"

echo "--- Vérifications"
lipo -archs "$APP/Contents/MacOS/BetterDrive"
lipo -archs "$APP/Contents/PlugIns/BetterDriveFileProvider.appex/Contents/MacOS/BetterDriveFileProvider"
codesign --verify --deep --strict --verbose=2 "$APP"
codesign -dv "$APP" 2>&1 | grep -E "Authority|TeamIdentifier|flags" || true
# Xcode ajoute ce droit de débogage par défaut ; Apple refuse de notariser avec.
if codesign -d --entitlements - "$APP" 2>/dev/null | grep -q get-task-allow; then
    echo "error: le droit get-task-allow est encore présent dans la signature." >&2
    exit 1
fi

rm -f "$ZIP"
ditto -c -k --keepParent "$APP" "$ZIP"

if [ -n "${NOTARY_PROFILE:-}" ]; then
    echo "--- Notarisation (quelques minutes)"
    xcrun notarytool submit "$ZIP" --keychain-profile "$NOTARY_PROFILE" --wait
    xcrun stapler staple "$APP"
    rm -f "$ZIP"
    ditto -c -k --keepParent "$APP" "$ZIP"
    spctl --assess --type execute --verbose=2 "$APP" || true
else
    echo "--- Non notarisé (NOTARY_PROFILE absent) : macOS refusera de l'ouvrir sur un autre Mac."
fi

# On ne garde pas l'app de travail : une seconde copie avec le même identifiant
# peut troubler macOS sur le poste de développement.
rm -rf "$WORK"
echo "Prêt : mac/$ZIP"
