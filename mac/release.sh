#!/bin/sh
# Publie une version : app signée et notarisée, flux de mise à jour signé, puis
# « release » GitHub dans le dépôt public des versions.
#
#   VERSION=0.0.2 BUILD=2 NOTARY_PROFILE=betterdrive-notary ./release.sh
#
# BUILD doit augmenter à chaque version : c'est lui que Sparkle compare.
# Prérequis, une seule fois : `dist/tools/generate_keys` (crée la clé de
# signature des mises à jour dans le trousseau et affiche la clé publique, à
# passer ici par UPDATE_PUBLIC_KEY ou à inscrire dans Config.xcconfig).
set -eu
cd "$(dirname "$0")"
: "${VERSION:?indiquer VERSION, par exemple 0.0.2}"
: "${BUILD:?indiquer BUILD, un entier qui augmente à chaque version}"
: "${NOTARY_PROFILE:?indiquer NOTARY_PROFILE : une mise à jour doit être notarisée}"
REPO="${UPDATE_REPO:-$(sed -n 's/^BD_UPDATE_REPO *= *//p' Config.xcconfig)}"
KEY="${UPDATE_PUBLIC_KEY:-$(sed -n 's/^BD_UPDATE_PUBLIC_KEY *= *//p' Config.xcconfig)}"
if [ -z "$KEY" ]; then
    echo "error: clé publique des mises à jour absente (UPDATE_PUBLIC_KEY ou Config.xcconfig)." >&2
    exit 1
fi

VERSION="$VERSION" BUILD="$BUILD" UPDATE_PUBLIC_KEY="$KEY" NOTARY_PROFILE="$NOTARY_PROFILE" ./package.sh

ZIP="BetterDrive-$VERSION.zip"
FEED=dist/feed
rm -rf "$FEED"
mkdir -p "$FEED"
cp "dist/$ZIP" "$FEED/"
# Signe l'archive avec la clé du trousseau et écrit appcast.xml.
dist/tools/generate_appcast \
    --download-url-prefix "https://github.com/$REPO/releases/download/v$VERSION/" \
    "$FEED"

echo "--- Prêt : $FEED/$ZIP et $FEED/appcast.xml"
if [ "${PUBLISH:-0}" = "1" ]; then
    gh release create "v$VERSION" "$FEED/$ZIP" "$FEED/appcast.xml" \
        --repo "$REPO" --target "$(git rev-parse HEAD)" --title "BetterDrive $VERSION" --notes "${NOTES:-Version $VERSION}"
    echo "Publié : https://github.com/$REPO/releases/tag/v$VERSION"
else
    echo "Non publié (PUBLISH=1 pour créer la release GitHub dans $REPO)."
fi
