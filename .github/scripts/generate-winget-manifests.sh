#!/bin/sh
# Generates multi-file Winget (1.6.0) manifests for BetterDrive (x64 & arm64).
#
# Usage:
#   .github/scripts/generate-winget-manifests.sh \
#     --version <x.y.z> \
#     --x64-sha256 <sha256> \
#     --arm64-sha256 <sha256> \
#     --output-dir <dir> \
#     [--repo <owner/repo>]
set -eu

VERSION=""
X64_SHA256=""
ARM64_SHA256=""
OUTPUT_DIR=""
REPO="${GITHUB_REPOSITORY:-keytrap-x86/BetterDrive}"
PACKAGE_ID="BetterDrive.BetterDrive"
PRODUCT_CODE="{6F0B3C55-6A0E-4E0B-9B5B-6D2B7C1D8A41}_is1"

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
        --output-dir)
            OUTPUT_DIR="$2"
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

if [ -z "$VERSION" ] || [ -z "$X64_SHA256" ] || [ -z "$ARM64_SHA256" ] || [ -z "$OUTPUT_DIR" ]; then
    echo "error: --version, --x64-sha256, --arm64-sha256, and --output-dir are required" >&2
    exit 1
fi

X64_SHA256=$(printf '%s' "$X64_SHA256" | tr '[:lower:]' '[:upper:]')
ARM64_SHA256=$(printf '%s' "$ARM64_SHA256" | tr '[:lower:]' '[:upper:]')
BASE_URL="https://github.com/$REPO/releases/download/v$VERSION"
MANIFEST_DIR="$OUTPUT_DIR/manifests/b/BetterDrive/BetterDrive/$VERSION"

mkdir -p "$MANIFEST_DIR"

cat > "$MANIFEST_DIR/$PACKAGE_ID.yaml" <<EOF
# yaml-language-server: \$schema=https://aka.ms/winget-manifest.version.1.6.0.schema.json

PackageIdentifier: $PACKAGE_ID
PackageVersion: $VERSION
DefaultLocale: en-US
ManifestType: version
ManifestVersion: 1.6.0
EOF

cat > "$MANIFEST_DIR/$PACKAGE_ID.installer.yaml" <<EOF
# yaml-language-server: \$schema=https://aka.ms/winget-manifest.installer.1.6.0.schema.json

PackageIdentifier: $PACKAGE_ID
PackageVersion: $VERSION
Platform:
  - Windows.Desktop
MinimumOSVersion: 10.0.17763.0
InstallerType: inno
Scope: user
InstallerSwitches:
  Silent: /VERYSILENT /SUPPRESSMSGBOXES /NORESTART
  SilentWithProgress: /SILENT /SUPPRESSMSGBOXES /NORESTART
UpgradeBehavior: install
ProductCode: "$PRODUCT_CODE"
Installers:
  - Architecture: x64
    InstallerUrl: $BASE_URL/BetterDrive-$VERSION-windows-x64-setup.exe
    InstallerSha256: $X64_SHA256
  - Architecture: arm64
    InstallerUrl: $BASE_URL/BetterDrive-$VERSION-windows-arm64-setup.exe
    InstallerSha256: $ARM64_SHA256
ManifestType: installer
ManifestVersion: 1.6.0
EOF

cat > "$MANIFEST_DIR/$PACKAGE_ID.locale.en-US.yaml" <<EOF
# yaml-language-server: \$schema=https://aka.ms/winget-manifest.defaultLocale.1.6.0.schema.json

PackageIdentifier: $PACKAGE_ID
PackageVersion: $VERSION
PackageLocale: en-US
Publisher: BetterDrive contributors
PublisherUrl: https://github.com/$REPO
PublisherSupportUrl: https://github.com/$REPO/issues
PackageName: BetterDrive
PackageUrl: https://github.com/$REPO
License: MIT OR Apache-2.0
LicenseUrl: https://github.com/$REPO/blob/main/LICENSE-MIT
ShortDescription: Fast, ultra-lightweight OneDrive and SharePoint client written in Rust.
Description: BetterDrive mounts OneDrive and SharePoint libraries natively in File Explorer using the Windows Cloud Files API, downloading files on demand with a ~25-37 MB memory footprint and zero telemetry.
ReleaseNotesUrl: https://github.com/$REPO/releases/tag/v$VERSION
Tags:
  - onedrive
  - sharepoint
  - cloud-storage
  - file-sync
  - rust
ManifestType: defaultLocale
ManifestVersion: 1.6.0
EOF
