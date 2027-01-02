#!/bin/sh
set -eu

REPO="ravi-upadhyay-pi/weld"
VERSION="${WELD_VERSION:-}"

die() {
    printf 'weld install: %s\n' "$1" >&2
    exit 1
}

need() {
    command -v "$1" >/dev/null 2>&1 || die "missing required command: $1"
}

if [ -n "${WELD_INSTALL_DIR:-}" ]; then
    INSTALL_DIR="$WELD_INSTALL_DIR"
else
    [ -n "${HOME:-}" ] || die "HOME is not set; set WELD_INSTALL_DIR"
    INSTALL_DIR="$HOME/.local/bin"
fi
while [ "$INSTALL_DIR" != "/" ] && [ "${INSTALL_DIR%/}" != "$INSTALL_DIR" ]; do
    INSTALL_DIR="${INSTALL_DIR%/}"
done
[ ! -d "$INSTALL_DIR/weld" ] || die "destination is a directory: $INSTALL_DIR/weld"

need curl
need uname
need mktemp
need awk

os=$(uname -s)
arch=$(uname -m)
case "$os:$arch" in
    Linux:x86_64 | Linux:amd64) asset="weld-linux-x86_64" ;;
    Linux:aarch64 | Linux:arm64) asset="weld-linux-aarch64" ;;
    Darwin:arm64 | Darwin:aarch64) asset="weld-macos-aarch64" ;;
    MINGW*:* | MSYS*:* | CYGWIN*:*)
        die "Windows shell detected; download weld-windows-x86_64.exe from https://github.com/$REPO/releases"
        ;;
    *)
        die "unsupported platform: $os/$arch (see https://github.com/$REPO/releases)"
        ;;
esac

fetch() {
    case "$1" in
        https://*) curl --proto '=https' --tlsv1.2 -fsSL -o "$2" -- "$1" ;;
        *) curl --proto '=http' -fsSL -o "$2" -- "$1" ;;
    esac
}

if [ -n "${WELD_RELEASE_BASE:-}" ]; then
    base="${WELD_RELEASE_BASE%/}"
    case "$base" in
        *@*) die "WELD_RELEASE_BASE must not contain userinfo" ;;
        https://* | http://127.0.0.1:* | http://localhost:* | http://127.0.0.1/* | http://localhost/*) ;;
        *) die "WELD_RELEASE_BASE must use https:// (or localhost http://)" ;;
    esac
else
    if [ -z "$VERSION" ]; then
        latest_url=$(curl --proto '=https' --tlsv1.2 -fsSI -o /dev/null -w '%{url_effective}' -L "https://github.com/$REPO/releases/latest") \
            || die "failed to resolve latest release"
        case "$latest_url" in
            */releases/tag/*) VERSION="${latest_url##*/releases/tag/}" ;;
            *) die "unexpected release redirect: $latest_url" ;;
        esac
    else
        case "$VERSION" in
            v*) ;;
            *) VERSION="v$VERSION" ;;
        esac
    fi
    case "$VERSION" in
        "" | *[!A-Za-z0-9._+-]*) die "invalid version: $VERSION" ;;
    esac
    base="https://github.com/$REPO/releases/download/$VERSION"
fi

tmp_root="${TMPDIR:-/tmp}"
tmp_root="${tmp_root%/}"
tmp=$(mktemp -d "${tmp_root:-/tmp}/weld-install.XXXXXX")
staged=""
cleanup() {
    rm -rf -- "$tmp"
    [ -z "$staged" ] || rm -f -- "$staged"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

printf 'Downloading %s...\n' "$base/$asset" >&2
fetch "$base/$asset" "$tmp/$asset" || die "failed to download $asset"
fetch "$base/SHA256SUMS.txt" "$tmp/SHA256SUMS.txt" || die "failed to download SHA256SUMS.txt"

expected=$(awk -v f="$asset" '{ sub(/\r$/, ""); sub(/^\*/, "", $2); if ($2 == f) { print $1; exit } }' "$tmp/SHA256SUMS.txt")
[ -n "$expected" ] || die "checksum for $asset not found in SHA256SUMS.txt"

if command -v sha256sum >/dev/null 2>&1; then
    actual=$(sha256sum -- "$tmp/$asset" | awk '{ print $1 }')
elif command -v shasum >/dev/null 2>&1; then
    actual=$(shasum -a 256 -- "$tmp/$asset" | awk '{ print $1 }')
else
    die "missing required checksum tool: sha256sum or shasum"
fi

[ "$actual" = "$expected" ] || die "SHA-256 mismatch for $asset (expected $expected, got $actual)"

mkdir -p -- "$INSTALL_DIR"
staged=$(mktemp "$INSTALL_DIR/.weld.tmp.XXXXXX")
chmod 755 -- "$tmp/$asset"
mv -f -- "$tmp/$asset" "$staged"
mv -f -- "$staged" "$INSTALL_DIR/weld"
staged=""

printf 'Installed weld to %s/weld\n' "$INSTALL_DIR"
case ":${PATH:-}:" in
    *":$INSTALL_DIR:"*) ;;
    *) printf 'Add it to your PATH:\n  export PATH="%s:$PATH"\n' "$INSTALL_DIR" ;;
esac
