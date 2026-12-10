#!/bin/sh
# Generates a Scoop bucket manifest (bucket/betterdrive.json) for x64 and arm64.
#
# Usage:
#   .github/scripts/generate-scoop-manifest.sh \
#     --version <x.y.z> \
#     --x64-sha256 <sha256> \
#     --arm64-sha256 <sha256> \
#     --output <path-to-betterdrive.json> \
#     [--repo <owner/repo>]
set -eu

VERSION=""
X64_SHA256=""
ARM64_SHA256=""
OUTPUT=""
REPO="${GITHUB_REPOSITORY:-keytrap-x86/BetterDrive}"

while [ "$#" -gt 0 ]; do
    case "$1" in
        --version)
            VERSION="$2"
            shift 2
            ;;
        --x64-sha256)
            X64_SHA256="$2"
            shift 2
            ;;
        --arm64-sha256)
            ARM64_SHA256="$2"
            shift 2
            ;;
        --output)
            OUTPUT="$2"
            shift 2
            ;;
        --repo)
            REPO="$2"
            shift 2
            ;;
        *)
            echo "error: unknown argument: $1" >&2
            exit 1
            ;;
    esac
done

if [ -z "$VERSION" ] || [ -z "$X64_SHA256" ] || [ -z "$ARM64_SHA256" ] || [ -z "$OUTPUT" ]; then
    echo "error: --version, --x64-sha256, --arm64-sha256, and --output are required" >&2
    exit 1
fi

X64_SHA256=$(printf '%s' "$X64_SHA256" | tr '[:upper:]' '[:lower:]')
ARM64_SHA256=$(printf '%s' "$ARM64_SHA256" | tr '[:upper:]' '[:lower:]')
BASE_URL="https://github.com/$REPO/releases/download/v$VERSION"

mkdir -p "$(dirname "$OUTPUT")"

cat > "$OUTPUT" <<EOF
{
    "version": "$VERSION",
    "description": "A fast, ultra-lightweight OneDrive and SharePoint client written in Rust",
    "homepage": "https://github.com/$REPO",
    "license": "MIT OR Apache-2.0",
    "architecture": {
        "64bit": {
            "url": "$BASE_URL/BetterDrive-$VERSION-windows-x64-setup.exe",
            "hash": "$X64_SHA256"
        },
        "arm64": {
            "url": "$BASE_URL/BetterDrive-$VERSION-windows-arm64-setup.exe",
            "hash": "$ARM64_SHA256"
        }
    },
    "innosetup": true,
    "bin": [
        [
            "betterdrive-cli.exe",
            "betterdrive"
        ]
    ],
    "shortcuts": [
        [
            "BetterDrive.exe",
            "BetterDrive"
        ]
    ],
    "checkver": "github",
    "autoupdate": {
        "architecture": {
            "64bit": {
                "url": "https://github.com/$REPO/releases/download/v\$version/BetterDrive-\$version-windows-x64-setup.exe"
            },
            "arm64": {
                "url": "https://github.com/$REPO/releases/download/v\$version/BetterDrive-\$version-windows-arm64-setup.exe"
            }
        }
    }
}
EOF
