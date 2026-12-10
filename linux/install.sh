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

if [ "$system" = "1" ]; then
    bin="/usr/local/bin"
    data_home="/usr/share"
    policy_dir="/etc/betterdrive"
else
    bin="$HOME/.local/bin"
    data_home="${XDG_DATA_HOME:-$HOME/.local/share}"
    policy_dir=""
fi
apps="$data_home/applications"
icons="$data_home/icons/hicolor/256x256/apps"
dolphin_menus="$data_home/kio/servicemenus"
nemo_actions="$data_home/nemo/actions"
nemo_ext="$data_home/nemo-python/extensions"
nautilus_ext="$data_home/nautilus-python/extensions"

if [ "$remove" = "1" ]; then
    if [ "$system" = "0" ]; then
        if [ -x "$bin/betterdrive-app" ]; then
            if ! "$bin/betterdrive-app" --restore-on-uninstall; then
                echo "BetterDrive could not restore your OneDrive folder (a mount directory may still be busy)." >&2
                echo "Close any terminals or apps using your BetterDrive folder, then rerun: $0 --remove" >&2
                exit 1
            fi
        fi
        if [ -x "$bin/betterdrive" ]; then
            "$bin/betterdrive" unmount --all >/dev/null 2>&1 || true
        fi
    fi
    rm -f "$bin/betterdrive-app" "$bin/betterdrive" "$apps/betterdrive.desktop" "$icons/betterdrive.png"
    if [ "$system" = "0" ]; then
        rm -f "${XDG_CONFIG_HOME:-$HOME/.config}/autostart/betterdrive.desktop"
    fi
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
    echo "BetterDrive is removed. Your OneDrive is untouched."
    if [ "$system" = "1" ]; then
        echo "Enterprise policy in /etc/betterdrive/ (if present) was preserved."
        echo "Note: --system --remove does not unmount per-user folders or restore per-user OneDrive takeovers."
        echo "Each user should restore OneDrive from BetterDrive Settings before removing the system package."
    else
        echo "The data folder stays in $data_home/BetterDrive (delete it to forget the sign-in)."
    fi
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
