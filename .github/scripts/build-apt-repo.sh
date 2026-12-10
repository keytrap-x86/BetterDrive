#!/bin/sh
# Builds a GPG-signed static Debian/Ubuntu APT repository for amd64 and arm64.
#
# Usage:
#   .github/scripts/build-apt-repo.sh \
#     --deb-dir <dir-with-deb-files> \
#     --output-dir <apt-repo-root> \
#     [--existing-pool <dir-with-existing-debs>] \
#     [--gpg-key-id <key-fingerprint-or-id>]
#
# Optional environment variable:
#   GPG_PASSPHRASE  Passphrase for the GPG signing key (uses loopback pinentry).
set -eu

DEB_DIR=""
OUTPUT_DIR=""
EXISTING_POOL=""
GPG_KEY_ID=""

while [ "$#" -gt 0 ]; do
    case "$1" in
        --deb-dir)
            DEB_DIR="$2"
            shift 2
            ;;
        --output-dir)
            OUTPUT_DIR="$2"
            shift 2
            ;;
        --existing-pool)
            EXISTING_POOL="$2"
            shift 2
            ;;
        --gpg-key-id)
            GPG_KEY_ID="$2"
            shift 2
            ;;
        *)
            echo "error: unknown argument: $1" >&2
            exit 1
            ;;
    esac
done

if [ -z "$DEB_DIR" ] || [ -z "$OUTPUT_DIR" ]; then
    echo "error: --deb-dir and --output-dir are required" >&2
    exit 1
fi

if [ ! -d "$DEB_DIR" ]; then
    echo "error: deb directory does not exist: $DEB_DIR" >&2
    exit 1
fi

POOL_DIR="$OUTPUT_DIR/pool/main/b/betterdrive"
mkdir -p "$POOL_DIR"
mkdir -p "$OUTPUT_DIR/dists/stable/main/binary-amd64"
mkdir -p "$OUTPUT_DIR/dists/stable/main/binary-arm64"

copy_deb_to_pool() {
    src="$1"
    pkg=$(dpkg-deb -f "$src" Package)
    ver=$(dpkg-deb -f "$src" Version)
    arch=$(dpkg-deb -f "$src" Architecture)
    if [ -z "$pkg" ] || [ -z "$ver" ] || [ -z "$arch" ]; then
        echo "error: failed to read Package/Version/Architecture metadata from $src" >&2
        exit 1
    fi
    cp -f "$src" "$POOL_DIR/${pkg}_${ver}_${arch}.deb"
}

if [ -n "$EXISTING_POOL" ] && [ -d "$EXISTING_POOL" ]; then
    for deb in "$EXISTING_POOL"/*.deb; do
        [ -f "$deb" ] || continue
        copy_deb_to_pool "$deb"
    done
fi

DEB_COUNT=0
for deb in "$DEB_DIR"/*.deb; do
    [ -f "$deb" ] || continue
    copy_deb_to_pool "$deb"
    DEB_COUNT=$((DEB_COUNT + 1))
done

if [ "$DEB_COUNT" -eq 0 ]; then
    echo "error: no .deb files found in $DEB_DIR" >&2
    exit 1
fi

# Generate Packages and Packages.gz for each architecture relative to OUTPUT_DIR.
(
    cd "$OUTPUT_DIR"
    for arch in amd64 arm64; do
        pkg_file="dists/stable/main/binary-$arch/Packages"
        dpkg-scanpackages --multiversion --arch "$arch" pool/ > "$pkg_file"
        gzip -9 -k -f "$pkg_file"
    done

    rm -f dists/stable/Release dists/stable/Release.gpg dists/stable/InRelease

    apt-ftparchive \
        -o APT::FTPArchive::Release::Origin="BetterDrive" \
        -o APT::FTPArchive::Release::Label="BetterDrive" \
        -o APT::FTPArchive::Release::Suite="stable" \
        -o APT::FTPArchive::Release::Codename="stable" \
        -o APT::FTPArchive::Release::Architectures="amd64 arm64" \
        -o APT::FTPArchive::Release::Components="main" \
        -o APT::FTPArchive::Release::Description="BetterDrive official Debian/Ubuntu APT repository" \
        release dists/stable > dists/stable/Release.tmp
    mv dists/stable/Release.tmp dists/stable/Release

    if [ -n "$GPG_KEY_ID" ]; then
        if [ -n "${GPG_PASSPHRASE:-}" ]; then
            printf '%s\n' "$GPG_PASSPHRASE" | gpg --batch --yes --pinentry-mode loopback --passphrase-fd 0 \
                --local-user "$GPG_KEY_ID" --armor --detach-sign \
                -o dists/stable/Release.gpg dists/stable/Release
            printf '%s\n' "$GPG_PASSPHRASE" | gpg --batch --yes --pinentry-mode loopback --passphrase-fd 0 \
                --local-user "$GPG_KEY_ID" --clearsign \
                -o dists/stable/InRelease dists/stable/Release
        else
            gpg --batch --yes --local-user "$GPG_KEY_ID" --armor --detach-sign \
                -o dists/stable/Release.gpg dists/stable/Release
            gpg --batch --yes --local-user "$GPG_KEY_ID" --clearsign \
                -o dists/stable/InRelease dists/stable/Release
        fi
        gpg --batch --yes --export "$GPG_KEY_ID" > betterdrive.gpg
        gpg --batch --yes --armor --export "$GPG_KEY_ID" > pubkey.gpg
    fi
)
