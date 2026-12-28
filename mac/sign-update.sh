#!/bin/sh
# Use the independently installed signer, never a binary supplied by the release.
set -eu
[ "$#" -eq 1 ] || { echo "Usage: $0 /path/to/latest.json" >&2; exit 1; }
root=$(CDPATH= cd -- "$(dirname "$0")/.." && pwd)
signer="$HOME/Library/Application Support/BetterDrive Release/update-signer"
[ -x "$signer" ] || { echo "Install the local Secure Enclave signer first (mac/README.md)." >&2; exit 1; }
exec "$signer" sign "$root/crates/bd-update-signature/update-v1.pub" "$1"
