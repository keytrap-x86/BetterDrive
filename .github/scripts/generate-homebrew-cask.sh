#!/bin/sh
# Generates a Homebrew Cask (Casks/betterdrive.rb) for the notarized universal DMG.
# Marks `auto_updates true` so Homebrew does not conflict with Sparkle in-app updates.
#
# Usage:
#   .github/scripts/generate-homebrew-cask.sh \
#     --version <x.y.z> \
#     --dmg-sha256 <sha256> \
#     --output <path-to-betterdrive.rb> \
#     [--repo <owner/repo>]
set -eu

VERSION=""
DMG_SHA256=""
OUTPUT=""
REPO="${GITHUB_REPOSITORY:-keytrap-x86/BetterDrive}"

while [ "$#" -gt 0 ]; do
    case "$1" in
        --version)
            VERSION="$2"
            shift 2
            ;;
        --dmg-sha256)
            DMG_SHA256="$2"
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

if [ -z "$VERSION" ] || [ -z "$DMG_SHA256" ] || [ -z "$OUTPUT" ]; then
    echo "error: --version, --dmg-sha256, and --output are required" >&2
    exit 1
fi

DMG_SHA256=$(printf '%s' "$DMG_SHA256" | tr '[:upper:]' '[:lower:]')

mkdir -p "$(dirname "$OUTPUT")"

cat > "$OUTPUT" <<EOF
cask "betterdrive" do
  version "$VERSION"
  sha256 "$DMG_SHA256"

  url "https://github.com/$REPO/releases/download/v#{version}/BetterDrive-#{version}-macos-universal.dmg"
  name "BetterDrive"
  desc "Fast, ultra-lightweight OneDrive and SharePoint client written in Rust"
  homepage "https://github.com/$REPO"

  livecheck do
    url :url
    strategy :github_latest
  end

  auto_updates true
  depends_on macos: ">= :ventura"

  app "BetterDrive.app"
end
EOF
