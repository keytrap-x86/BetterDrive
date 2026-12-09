#!/bin/sh
# Builds the engine as a static library for the app and its extension.
set -eu
# Xcode runs this script with a reduced PATH: add the usual Rust locations
# (classic rustup, Homebrew on Apple silicon and Intel).
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"
# The engine's C objects (SQLite, ring) must target the same macOS version
# as the app, otherwise the linker warns for each of them.
export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-13.0}"
cd "$(dirname "$0")/.."

if command -v cargo >/dev/null 2>&1; then
    CARGO=cargo
elif command -v rustup >/dev/null 2>&1; then
    # Rust installed by Homebrew's rustup: neither cargo nor rustc in the PATH.
    # cargo runs rustc by name, so add the toolchain's folder.
    CARGO="$(rustup which cargo)"
    export PATH="$(dirname "$CARGO"):$PATH"
else
    echo "error: cargo not found. Install Rust (https://rustup.rs) and try again." >&2
    exit 1
fi
# Which library: bd-ffi (the engine, for the extension) or bd-app (the GPUI
# window and the engine, for the app).
CRATE="${1:-bd-ffi}"
case "$CRATE" in
    bd-ffi) LIB=libbd_ffi.a; FEATURES="" ;;
    bd-app) LIB=libbd_app.a; FEATURES="--features mac-host" ;;
    *) echo "error: unknown library: $CRATE" >&2; exit 1 ;;
esac
# The library is put in target/xcode, where the linker looks for it.
# Debug: the machine's architecture only. Release: Apple silicon and Intel,
# merged into one universal library.
OUT=target/xcode
mkdir -p "$OUT"
LOG="$OUT/$CRATE.log"

# Builds for one target. rustc also reports the system libraries to link
# with the static library: keep them for Xcode.
build() {
    # Disable ANSI color codes (e.g. CARGO_TERM_COLOR=always in GitHub Actions)
    # and strip any remaining CSI sequences before parsing native-static-libs.
    # shellcheck disable=SC2086
    if ! CARGO_TERM_COLOR=never "$CARGO" rustc --color=never --release -p "$CRATE" --lib --crate-type staticlib $FEATURES --target "$1" \
        -- --print native-static-libs 2>"$LOG"; then
        cat "$LOG" >&2
        echo "error: cannot build $CRATE for $1. If the target is missing: rustup target add $1" >&2
        exit 1
    fi
    cat "$LOG" >&2
    esc="$(printf '\033')"
    libs="$(sed -n -e "s/${esc}\\[[0-9;]*[A-Za-z]//g" -e 's/^note: native-static-libs: //p' "$LOG" | tail -1)"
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
# rustc only reports the list when it recompiles: if it is missing, force it.
if [ ! -s "$OUT/${LIB%.a}.ldflags" ]; then
    touch "crates/$CRATE/src/lib.rs"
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
        build "${target}"
        cp "target/$target/release/$LIB" "$OUT/$LIB.tmp"
        mv "$OUT/$LIB.tmp" "$OUT/$LIB"
    fi
    if [ ! -s "$OUT/${LIB%.a}.ldflags" ]; then
        echo "error: list of system libraries not found for $CRATE (see $LOG)." >&2
        exit 1
    fi
fi
