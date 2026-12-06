#!/bin/sh
# Installs BetterDrive for the current user, without administrator rights.
# Run it from the unpacked archive: ./install.sh   (./install.sh --remove undoes it)
set -eu

here=$(cd "$(dirname "$0")" && pwd)
bin="$HOME/.local/bin"
apps="${XDG_DATA_HOME:-$HOME/.local/share}/applications"
icons="${XDG_DATA_HOME:-$HOME/.local/share}/icons/hicolor/256x256/apps"

if [ "${1:-}" = "--remove" ]; then
    if [ -x "$bin/betterdrive" ]; then
        "$bin/betterdrive" unmount --all >/dev/null 2>&1 || true
    fi
    rm -f "$bin/betterdrive-app" "$bin/betterdrive" "$apps/betterdrive.desktop" "$icons/betterdrive.png"
    rm -f "${XDG_CONFIG_HOME:-$HOME/.config}/autostart/betterdrive.desktop"
    command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database "$apps" >/dev/null 2>&1 || true
    echo "BetterDrive is removed. Your OneDrive is untouched; the data folder stays in"
    echo "${XDG_DATA_HOME:-$HOME/.local/share}/BetterDrive (delete it to forget the sign-in)."
    exit 0
fi

mkdir -p "$bin" "$apps" "$icons"
install -m 755 "$here/betterdrive-app" "$here/betterdrive" "$bin/"
install -m 644 "$here/betterdrive.png" "$icons/betterdrive.png"
awk -v exec_path="$bin/betterdrive-app" '
    /^Exec=betterdrive-app/ {
        sub(/^Exec=betterdrive-app/, "")
        printf "Exec=\"%s\"%s\n", exec_path, $0
        next
    }
    { print }
' "$here/betterdrive.desktop" > "$apps/betterdrive.desktop"
command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database "$apps" >/dev/null 2>&1 || true

echo "BetterDrive is installed: open it from the applications menu, or run $bin/betterdrive-app"
if ! command -v fusermount3 >/dev/null 2>&1; then
    echo
    echo "The folder needs FUSE 3, which is missing on this computer. Install it with one of:"
    echo "  sudo apt install fuse3      (Debian, Ubuntu)"
    echo "  sudo dnf install fuse3      (Fedora)"
    echo "  sudo pacman -S fuse3        (Arch)"
fi
