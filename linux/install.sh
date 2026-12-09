#!/bin/sh
# Installs BetterDrive for the current user (default, no administrator rights)
# or machine-wide with --system (requires root; preserves /etc/betterdrive/policy.toml).
#
# Usage (from the unpacked archive):
#   ./install.sh                    per-user install
#   ./install.sh --remove           per-user uninstall
#   sudo ./install.sh --system      machine-wide install to /usr/local
#   sudo ./install.sh --system --remove
set -eu

here=$(cd "$(dirname "$0")" && pwd)
system=0
remove=0
for arg in "$@"; do
    case "$arg" in
        --system) system=1 ;;
        --remove) remove=1 ;;
        *)
            echo "usage: $0 [--system] [--remove]" >&2
            exit 2
            ;;
    esac
done

if [ "$system" = "1" ]; then
    bin="/usr/local/bin"
    apps="/usr/share/applications"
    icons="/usr/share/icons/hicolor/256x256/apps"
    policy_dir="/etc/betterdrive"
else
    bin="$HOME/.local/bin"
    apps="${XDG_DATA_HOME:-$HOME/.local/share}/applications"
    icons="${XDG_DATA_HOME:-$HOME/.local/share}/icons/hicolor/256x256/apps"
    policy_dir=""
fi

if [ "$remove" = "1" ]; then
    if [ "$system" = "0" ] && [ -x "$bin/betterdrive" ]; then
        "$bin/betterdrive" unmount --all >/dev/null 2>&1 || true
    fi
    rm -f "$bin/betterdrive-app" "$bin/betterdrive" "$apps/betterdrive.desktop" "$icons/betterdrive.png"
    if [ "$system" = "0" ]; then
        rm -f "${XDG_CONFIG_HOME:-$HOME/.config}/autostart/betterdrive.desktop"
    fi
    command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database "$apps" >/dev/null 2>&1 || true
    echo "BetterDrive is removed. Your OneDrive is untouched."
    if [ "$system" = "1" ]; then
        echo "Enterprise policy in /etc/betterdrive/ (if present) was preserved."
    else
        echo "The data folder stays in ${XDG_DATA_HOME:-$HOME/.local/share}/BetterDrive (delete it to forget the sign-in)."
    fi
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
if [ "$system" = "1" ]; then
    mkdir -p "$policy_dir"
    # Never overwrite an administrator-managed /etc/betterdrive/policy.toml.
    if [ ! -f "$policy_dir/policy.toml" ] && [ -f "$here/policy.toml" ]; then
        install -m 644 "$here/policy.toml" "$policy_dir/policy.toml"
    fi
fi
command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database "$apps" >/dev/null 2>&1 || true

echo "BetterDrive is installed: open it from the applications menu, or run $bin/betterdrive-app"
if ! command -v fusermount3 >/dev/null 2>&1; then
    echo
    echo "The folder needs FUSE 3, which is missing on this computer. Install it with one of:"
    echo "  sudo apt install fuse3      (Debian, Ubuntu)"
    echo "  sudo dnf install fuse3      (Fedora)"
    echo "  sudo pacman -S fuse3        (Arch)"
fi
