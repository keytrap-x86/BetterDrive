#!/bin/sh
# Prints the notes of a release: what changed in that version, taken from
# CHANGELOG.md, then which file is for which computer.
#
#   .github/release-notes.sh 0.1.6
set -eu
version="$1"
repo="${GITHUB_REPOSITORY:-keytrap-x86/BetterDrive}"
base="https://github.com/$repo/releases/download/v$version"

awk -v version="$version" '
    /^## / { printing = ($2 == "[" version "]" || $2 == version) ; next }
    printing { print }
' "$(dirname "$0")/../CHANGELOG.md" | sed -e :a -e '/^\n*$/{$d;N;ba' -e '}'

cat <<NOTES

## Downloads

| Your computer | File |
| --- | --- |
| Mac (Apple silicon or Intel) | [BetterDrive-$version-macos-universal.dmg]($base/BetterDrive-$version-macos-universal.dmg) |
| Windows 10 or 11 (Intel or AMD) | [BetterDrive-$version-windows-x64-setup.exe]($base/BetterDrive-$version-windows-x64-setup.exe) |
| Windows on ARM | [BetterDrive-$version-windows-arm64-setup.exe]($base/BetterDrive-$version-windows-arm64-setup.exe) |
| Linux, any distribution | [BetterDrive-$version-linux-x86_64.tar.gz]($base/BetterDrive-$version-linux-x86_64.tar.gz) |
| Debian or Ubuntu | [BetterDrive-$version-linux-amd64.deb]($base/BetterDrive-$version-linux-amd64.deb) |

BetterDrive updates itself after that, except when installed from the \`.deb\`.
The Windows installers are not code-signed yet: Windows may ask for a confirmation.
\`appcast.xml\` is the update feed read by the Mac app.
NOTES
