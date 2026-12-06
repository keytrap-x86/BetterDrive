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
# Quelle bibliothèque : bd-ffi (le moteur, pour l'extension) ou bd-app (la
# fenêtre GPUI et le moteur, pour l'app).
CRATE="${1:-bd-ffi}"
case "$CRATE" in
    bd-ffi) LIB=libbd_ffi.a; FEATURES="" ;;
    bd-app) LIB=libbd_app.a; FEATURES="--features mac-host" ;;
    *) echo "error: bibliothèque inconnue : $CRATE" >&2; exit 1 ;;
esac
# La bibliothèque est déposée dans target/xcode, où l'éditeur de liens la cherche.
# Debug : seulement l'architecture de la machine. Release : Apple silicon et Intel,
# réunies en une bibliothèque universelle.
OUT=target/xcode
mkdir -p "$OUT"
LOG="$OUT/$CRATE.log"

# Compile pour une cible. rustc indique au passage les bibliothèques du système
# à lier avec la bibliothèque statique : on les garde pour Xcode.
build() {
    # shellcheck disable=SC2086
    if ! "$CARGO" rustc --release -p "$CRATE" --lib --crate-type staticlib $FEATURES --target "$1" \
        -- --print native-static-libs 2>"$LOG"; then
        cat "$LOG" >&2
        echo "error: compilation de $CRATE pour $1 impossible. S'il manque la cible : rustup target add $1" >&2
        exit 1
    fi
    cat "$LOG" >&2
    libs="$(sed -n 's/^note: native-static-libs: //p' "$LOG" | tail -1)"
    if [ -n "$libs" ]; then
        printf '%s\n' "$libs" > "$OUT/${LIB%.a}.ldflags"
    fi
}

if [ "${CONFIGURATION:-Debug}" = "Release" ]; then
    for target in aarch64-apple-darwin x86_64-apple-darwin; do
        build "$target"
    done
    lipo -create \
        "target/aarch64-apple-darwin/release/$LIB" \
        "target/x86_64-apple-darwin/release/$LIB" \
        -output "$OUT/$LIB.tmp"
    mv "$OUT/$LIB.tmp" "$OUT/$LIB"
else
    case "$(uname -m)" in
        arm64) target=aarch64-apple-darwin ;;
        *) target=x86_64-apple-darwin ;;
    esac
    build "$target"
    cp "target/$target/release/$LIB" "$OUT/$LIB.tmp"
    mv "$OUT/$LIB.tmp" "$OUT/$LIB"
fi
# rustc ne redonne la liste que lorsqu'il recompile : si elle manque, on force.
if [ ! -s "$OUT/${LIB%.a}.ldflags" ]; then
    touch "crates/$CRATE/src/lib.rs"
    build "${target}"
    if [ ! -s "$OUT/${LIB%.a}.ldflags" ]; then
        echo "error: liste des bibliothèques du système introuvable pour $CRATE (voir $LOG)." >&2
        exit 1
    fi
fi
