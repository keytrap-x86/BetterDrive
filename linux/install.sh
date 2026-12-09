#!/bin/sh
# Installs BetterDrive for the current user, without administrator rights.
# Run it from the unpacked archive: ./install.sh   (./install.sh --remove undoes it)
set -eu

here=$(cd "$(dirname "$0")" && pwd)
bin="$HOME/.local/bin"
data_home="${XDG_DATA_HOME:-$HOME/.local/share}"
apps="$data_home/applications"
icons="$data_home/icons/hicolor/256x256/apps"
dolphin_menus="$data_home/kio/servicemenus"
nemo_actions="$data_home/nemo/actions"
nemo_ext="$data_home/nemo-python/extensions"
nautilus_ext="$data_home/nautilus-python/extensions"

rewrite_exec() {
    awk -v exec_path="$bin/betterdrive-app" '
        /^Exec=betterdrive-app/ {
            sub(/^Exec=betterdrive-app/, "")
            printf "Exec=\"%s\"%s\n", exec_path, $0
            next
        }
        { print }
    ' "$1" > "$2"
}

if [ "${1:-}" = "--remove" ]; then
    if [ -x "$bin/betterdrive" ]; then
        "$bin/betterdrive" unmount --all >/dev/null 2>&1 || true
    fi
    rm -f "$bin/betterdrive-app" "$bin/betterdrive" "$apps/betterdrive.desktop" "$icons/betterdrive.png"
    rm -f "${XDG_CONFIG_HOME:-$HOME/.config}/autostart/betterdrive.desktop"
    rm -f "$dolphin_menus/betterdrive.desktop"
    rm -f \
        "$nemo_actions/betterdrive-share.nemo_action" \
        "$nemo_actions/betterdrive-copy-link.nemo_action" \
        "$nemo_actions/betterdrive-manage-access.nemo_action" \
        "$nemo_actions/betterdrive-view-online.nemo_action" \
        "$nemo_actions/betterdrive-version-history.nemo_action" \
        "$nemo_actions/betterdrive-free-file.nemo_action"
    rm -f "$nautilus_ext/betterdrive_nautilus.py" "$nautilus_ext/__pycache__"/betterdrive_nautilus*.pyc
    rm -f "$nemo_ext/betterdrive_nemo.py" "$nemo_ext/__pycache__"/betterdrive_nemo*.pyc
    command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database "$apps" >/dev/null 2>&1 || true
    echo "BetterDrive is removed. Your OneDrive is untouched; the data folder stays in"
    echo "$data_home/BetterDrive (delete it to forget the sign-in)."
    exit 0
fi

mkdir -p "$bin" "$apps" "$icons"
install -m 755 "$here/betterdrive-app" "$here/betterdrive" "$bin/"
install -m 644 "$here/betterdrive.png" "$icons/betterdrive.png"
rewrite_exec "$here/betterdrive.desktop" "$apps/betterdrive.desktop"

if [ -d "$here/file-managers" ]; then
    if [ -f "$here/file-managers/dolphin/betterdrive.desktop" ]; then
        mkdir -p "$dolphin_menus"
        rewrite_exec "$here/file-managers/dolphin/betterdrive.desktop" "$dolphin_menus/betterdrive.desktop"
        chmod 755 "$dolphin_menus/betterdrive.desktop"
    fi
    if [ -d "$here/file-managers/nemo" ]; then
        mkdir -p "$nemo_actions"
        for action in "$here/file-managers/nemo"/betterdrive-*.nemo_action; do
            [ -f "$action" ] || continue
            dest="$nemo_actions/$(basename "$action")"
            rewrite_exec "$action" "$dest"
            chmod 644 "$dest"
        done
        if [ -f "$here/file-managers/nemo/betterdrive_nemo.py" ]; then
            mkdir -p "$nemo_ext"
            install -m 644 "$here/file-managers/nemo/betterdrive_nemo.py" "$nemo_ext/betterdrive_nemo.py"
        fi
    fi
    if [ -f "$here/file-managers/nautilus/betterdrive_nautilus.py" ]; then
        mkdir -p "$nautilus_ext"
        install -m 644 "$here/file-managers/nautilus/betterdrive_nautilus.py" "$nautilus_ext/betterdrive_nautilus.py"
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
