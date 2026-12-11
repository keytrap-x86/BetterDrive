#!/bin/sh
# Shared helpers for macOS packaging, notarisation and release scripts.
# Sourced by package.sh, dmg.sh and release.sh; supports both local keychain
# workflows (NOTARY_PROFILE / login keychain) and CI environment credentials
# (base64 .p12 certificate, App Store Connect API key, automatic version/build).

BD_CREATED_KEYCHAIN=0
BD_CREATED_NOTARY_KEY=0
BD_EPHEMERAL_P12=""

bd_decode_base64() {
    # macOS 13+ and GNU coreutils support --decode; older BSD base64 uses -D.
    if printf '' | base64 --decode >/dev/null 2>&1; then
        base64 --decode
    else
        base64 -D
    fi
}

bd_derive_version() {
    if [ -n "${VERSION:-}" ]; then
        printf '%s\n' "$VERSION"
        return 0
    fi
    case "${GITHUB_REF_NAME:-}" in
        v*)
            printf '%s\n' "${GITHUB_REF_NAME#v}"
            return 0
            ;;
    esac
    tag="$(git describe --tags --exact-match 2>/dev/null || true)"
    case "$tag" in
        v*)
            printf '%s\n' "${tag#v}"
            return 0
            ;;
    esac
    if [ -f project.yml ]; then
        v="$(sed -n 's/^[[:space:]]*MARKETING_VERSION:[[:space:]]*"\{0,1\}\([^"[:space:]]*\)"\{0,1\}.*/\1/p' project.yml | head -n 1)"
        if [ -n "$v" ]; then
            printf '%s\n' "$v"
            return 0
        fi
    fi
    if [ -f ../Cargo.toml ]; then
        v="$(awk '/^\[workspace\.package\]/{in_pkg=1;next} /^\[/{in_pkg=0} in_pkg && /^version[[:space:]]*=/{gsub(/.*=[[:space:]]*"|".*/,""); print; exit}' ../Cargo.toml)"
        if [ -n "$v" ]; then
            printf '%s\n' "$v"
            return 0
        fi
    fi
    return 1
}

bd_derive_build() {
    if [ -n "${BUILD:-}" ]; then
        printf '%s\n' "$BUILD"
        return 0
    fi
    if [ -f project.yml ]; then
        b="$(sed -n 's/^[[:space:]]*CURRENT_PROJECT_VERSION:[[:space:]]*"\{0,1\}\([0-9][0-9]*\)"\{0,1\}.*/\1/p' project.yml | head -n 1)"
        if [ -n "$b" ]; then
            printf '%s\n' "$b"
            return 0
        fi
    fi
    return 1
}

bd_setup_ephemeral_keychain() {
    # Already initialised by caller (e.g. release.sh invoking package.sh/dmg.sh).
    if [ -n "${KEYCHAIN_PATH:-}" ] && [ -f "$KEYCHAIN_PATH" ]; then
        return 0
    fi
    if [ -z "${MACOS_CERT_P12_BASE64:-}" ]; then
        return 0
    fi
    if [ -z "${MACOS_CERT_PASSWORD:-}" ]; then
        echo "error: set MACOS_CERT_PASSWORD when MACOS_CERT_P12_BASE64 is provided." >&2
        return 1
    fi

    tmp_dir="${RUNNER_TEMP:-/tmp}"
    KEYCHAIN_PATH="${KEYCHAIN_PATH:-$tmp_dir/betterdrive-signing.keychain-db}"
    KEYCHAIN_PASSWORD="${KEYCHAIN_PASSWORD:-$(openssl rand -hex 24)}"
    BD_EPHEMERAL_P12="$tmp_dir/betterdrive-cert-$$.p12"

    umask 077
    printf '%s' "$MACOS_CERT_P12_BASE64" | bd_decode_base64 > "$BD_EPHEMERAL_P12"

    security delete-keychain "$KEYCHAIN_PATH" >/dev/null 2>&1 || true
    security create-keychain -p "$KEYCHAIN_PASSWORD" "$KEYCHAIN_PATH"
    security set-keychain-settings -lut 21600 "$KEYCHAIN_PATH"
    security unlock-keychain -p "$KEYCHAIN_PASSWORD" "$KEYCHAIN_PATH"
    security import "$BD_EPHEMERAL_P12" \
        -P "$MACOS_CERT_PASSWORD" \
        -A -t cert -f pkcs12 \
        -k "$KEYCHAIN_PATH"
    security set-key-partition-list \
        -S apple-tool:,apple:,codesign: \
        -s -k "$KEYCHAIN_PASSWORD" \
        "$KEYCHAIN_PATH" >/dev/null
    security list-keychains -d user -s "$KEYCHAIN_PATH" login.keychain-db

    rm -f "$BD_EPHEMERAL_P12"
    BD_EPHEMERAL_P12=""
    BD_CREATED_KEYCHAIN=1
    export KEYCHAIN_PATH
}

bd_prepare_notary_key() {
    if [ -n "${NOTARY_KEY_PATH:-}" ] && [ -f "$NOTARY_KEY_PATH" ]; then
        return 0
    fi
    if [ -z "${NOTARY_KEY_BASE64:-}" ]; then
        return 0
    fi
    tmp_dir="${RUNNER_TEMP:-/tmp}"
    NOTARY_KEY_PATH="${NOTARY_KEY_PATH:-$tmp_dir/notary-api-key.p8}"
    umask 077
    printf '%s' "$NOTARY_KEY_BASE64" | bd_decode_base64 > "$NOTARY_KEY_PATH"
    chmod 600 "$NOTARY_KEY_PATH"
    BD_CREATED_NOTARY_KEY=1
    export NOTARY_KEY_PATH
}

bd_has_notary_credentials() {
    if [ -n "${NOTARY_PROFILE:-}" ]; then
        return 0
    fi
    if [ -n "${NOTARY_KEY_ID:-}" ] && [ -n "${NOTARY_ISSUER_ID:-}" ] && \
       { [ -n "${NOTARY_KEY_PATH:-}" ] || [ -n "${NOTARY_KEY_BASE64:-}" ]; }; then
        return 0
    fi
    return 1
}

bd_notarize_file() {
    artifact="$1"
    if [ -n "${NOTARY_PROFILE:-}" ]; then
        xcrun notarytool submit "$artifact" --keychain-profile "$NOTARY_PROFILE" --wait
    elif [ -n "${NOTARY_KEY_ID:-}" ] && [ -n "${NOTARY_ISSUER_ID:-}" ]; then
        bd_prepare_notary_key
        if [ -z "${NOTARY_KEY_PATH:-}" ] || [ ! -f "$NOTARY_KEY_PATH" ]; then
            echo "error: NOTARY_KEY_PATH or NOTARY_KEY_BASE64 is required for API key notarisation." >&2
            return 1
        fi
        xcrun notarytool submit "$artifact" \
            --key "$NOTARY_KEY_PATH" \
            --key-id "$NOTARY_KEY_ID" \
            --issuer "$NOTARY_ISSUER_ID" \
            --wait
    else
        echo "error: notarisation credentials missing (NOTARY_PROFILE or NOTARY_KEY_ID/NOTARY_ISSUER_ID/NOTARY_KEY_PATH)." >&2
        return 1
    fi
}

bd_cleanup_signing_env() {
    if [ -n "${BD_EPHEMERAL_P12:-}" ] && [ -f "$BD_EPHEMERAL_P12" ]; then
        rm -f "$BD_EPHEMERAL_P12"
    fi
    if [ "${BD_CREATED_KEYCHAIN:-0}" = "1" ] && [ -n "${KEYCHAIN_PATH:-}" ]; then
        security delete-keychain "$KEYCHAIN_PATH" >/dev/null 2>&1 || true
        rm -f "$KEYCHAIN_PATH"
    fi
    if [ "${BD_CREATED_NOTARY_KEY:-0}" = "1" ] && [ -n "${NOTARY_KEY_PATH:-}" ]; then
        rm -f "$NOTARY_KEY_PATH"
    fi
}
