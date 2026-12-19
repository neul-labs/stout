#!/bin/sh
# Download and install a stout release binary.
#
# Usage: fetch-binary.sh DEST [VERSION]
#
# VERSION may be "latest" (default), "1.2.3", or "v1.2.3". The release
# archive's published .sha256 is verified when available.
set -eu

dest="${1:?usage: fetch-binary.sh DEST [VERSION]}"
version="${2:-latest}"
repo="${STOUT_REPO:-neul-labs/stout}"

os="$(uname -s)"
case "$os" in
    Linux*) os=linux ;;
    Darwin*) os=darwin ;;
    *) echo "unsupported operating system: $os" >&2; exit 1 ;;
esac

arch="$(uname -m)"
case "$arch" in
    x86_64|amd64) arch=x86_64 ;;
    arm64|aarch64) arch=aarch64 ;;
    *) echo "unsupported architecture: $arch" >&2; exit 1 ;;
esac

# Keep this table in sync with install.sh; scripts/check-packaging.sh enforces it.
case "$os-$arch" in
    linux-x86_64) target=x86_64-unknown-linux-gnu ;;
    linux-aarch64) target=aarch64-unknown-linux-gnu ;;
    darwin-x86_64) target=x86_64-apple-darwin ;;
    darwin-aarch64) target=aarch64-apple-darwin ;;
esac

if [ "$version" = latest ]; then
    base="https://github.com/$repo/releases/latest/download"
else
    case "$version" in
        v*) tag="$version" ;;
        *) tag="v$version" ;;
    esac
    base="https://github.com/$repo/releases/download/$tag"
fi

url="$base/stout-$target.tar.gz"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT INT TERM

echo "Downloading $url"
curl -fsSL "$url" -o "$tmp/stout.tar.gz"

# Fail closed: a missing checksum sidecar must not silently downgrade to an
# unverified install.
if ! curl -fsSL "$url.sha256" -o "$tmp/stout.tar.gz.sha256"; then
    echo "refusing to install: could not download checksum $url.sha256" >&2
    exit 1
fi

expected="$(cut -d' ' -f1 "$tmp/stout.tar.gz.sha256")"
if command -v sha256sum >/dev/null 2>&1; then
    actual="$(sha256sum "$tmp/stout.tar.gz" | cut -d' ' -f1)"
elif command -v shasum >/dev/null 2>&1; then
    actual="$(shasum -a 256 "$tmp/stout.tar.gz" | cut -d' ' -f1)"
else
    echo "refusing to install: sha256sum/shasum not found" >&2
    exit 1
fi
if [ "$actual" != "$expected" ]; then
    echo "checksum mismatch for stout-$target.tar.gz" >&2
    exit 1
fi

tar -xzf "$tmp/stout.tar.gz" -C "$tmp"
mkdir -p "$(dirname "$dest")"
install -m 755 "$tmp/stout" "$dest"
