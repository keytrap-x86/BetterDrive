#!/bin/sh
# Compile le moteur en bibliothèque statique pour l'app et son extension.
set -eu
export PATH="$HOME/.cargo/bin:$PATH"
cd "$(dirname "$0")/.."
cargo build --release -p bd-ffi --target "${BD_RUST_TARGET:-aarch64-apple-darwin}"
