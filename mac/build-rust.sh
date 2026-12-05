#!/bin/sh
# Compile le moteur en bibliothèque statique pour l'app et son extension.
set -eu
# Xcode lance ce script avec un PATH réduit : on ajoute les emplacements
# habituels de Rust (rustup classique, Homebrew Apple silicon et Intel).
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"
# Les objets C du moteur (SQLite, ring) doivent viser la même version de macOS
# que l'app, sinon l'éditeur de liens avertit pour chacun.
export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-13.0}"
cd "$(dirname "$0")/.."

if command -v cargo >/dev/null 2>&1; then
    CARGO=cargo
elif command -v rustup >/dev/null 2>&1; then
    # Rust installé par le rustup de Homebrew : ni cargo ni rustc dans le PATH.
    # cargo lance rustc par son nom, donc on ajoute le dossier de la chaîne d'outils.
    CARGO="$(rustup which cargo)"
    export PATH="$(dirname "$CARGO"):$PATH"
else
    echo "error: cargo introuvable. Installer Rust (https://rustup.rs) puis relancer." >&2
    exit 1
fi
"$CARGO" build --release -p bd-ffi --target "${BD_RUST_TARGET:-aarch64-apple-darwin}"
