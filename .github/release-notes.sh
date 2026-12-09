#!/bin/sh
# Prints the notes of a release: what changed in that version, taken from
# CHANGELOG.md, then which file is for which computer.
#
#   .github/release-notes.sh 0.1.6
set -eu
version="$1"
repo="${GITHUB_REPOSITORY:-keytrap-x86/BetterDrive}"
base="https://github.com/$repo/releases/download/v$version"

notes=$(awk -v version="$version" '
    /^## / { printing = ($2 == "[" version "]" || $2 == version) ; next }
    printing {
        if ($0 ~ /^[[:space:]]*$/) {
            blank = blank $0 "\n"
        } else {
            if (started) printf "%s", blank
            blank = ""
            started = 1
            print
        }
    }
' "$(dirname "$0")/../CHANGELOG.md")

if [ -z "$notes" ]; then
    echo "error: no CHANGELOG.md section found for version $version" >&2
    exit 1
fi

printf '%s\n' "$notes"

cat <<NOTES

## Downloads

| Your computer | File |
| --- | --- |
| Mac (Apple silicon or Intel) | [BetterDrive-$version-macos-universal.dmg]($base/BetterDrive-$version-macos-universal.dmg) |
| Windows 10 or 11 (Intel or AMD) | [BetterDrive-$version-windows-x64-setup.exe]($base/BetterDrive-$version-windows-x64-setup.exe) |
| Windows on ARM | [BetterDrive-$version-windows-arm64-setup.exe]($base/BetterDrive-$version-windows-arm64-setup.exe) |
| Linux, any distribution (x86_64) | [BetterDrive-$version-linux-x86_64.tar.gz]($base/BetterDrive-$version-linux-x86_64.tar.gz) |
| Linux, any distribution (ARM64) | [BetterDrive-$version-linux-aarch64.tar.gz]($base/BetterDrive-$version-linux-aarch64.tar.gz) |
| Debian or Ubuntu (amd64) | [BetterDrive-$version-linux-amd64.deb]($base/BetterDrive-$version-linux-amd64.deb) |
| Debian or Ubuntu (arm64) | [BetterDrive-$version-linux-arm64.deb]($base/BetterDrive-$version-linux-arm64.deb) |

### Package managers

- **Windows (Winget):** \`winget install BetterDrive.BetterDrive\`
- **Windows (Scoop):** \`scoop bucket add betterdrive https://github.com/keytrap-x86/scoop-betterdrive && scoop install betterdrive\`
- **macOS (Homebrew Cask):** \`brew install --cask keytrap-x86/tap/betterdrive\`
- **Debian / Ubuntu (APT, amd64 & arm64):** \`sudo apt update && sudo apt upgrade\` (see [linux/README.md](https://github.com/$repo/blob/main/linux/README.md) for one-time signed repository setup)

BetterDrive updates itself automatically on macOS (Sparkle), Windows, and Linux \`.tar.gz\` installs (\`x86_64\` and \`aarch64\`). Debian/Ubuntu \`.deb\` installations update through \`apt upgrade\` when using the signed BetterDrive APT repository.
The Windows installers are not code-signed yet: Windows may ask for a confirmation.
\`appcast.xml\` is the update feed read by the Mac app.
NOTES
