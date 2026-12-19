#!/bin/sh
# Verify that the release target table is identical in install.sh and
# packaging/common/fetch-binary.sh.
#
# install.sh must stay a standalone, pipe-to-shell script, so it cannot source
# fetch-binary.sh at runtime. This check keeps the two copies from drifting.
set -eu

root="$(cd "$(dirname -- "$0")/.." && pwd)"
install="$root/install.sh"
fetch="$root/packaging/common/fetch-binary.sh"

table() {
    grep -E '^[[:space:]]*(linux|darwin)-(x86_64|aarch64)\)' "$1" |
        grep -oE '(linux|darwin)-(x86_64|aarch64)|(x86_64|aarch64)-(unknown-linux-gnu|apple-darwin)' |
        paste -d' ' - - |
        sort
}

expected="$(table "$fetch")"
actual="$(table "$install")"

if [ -z "$expected" ]; then
    echo "error: no platform table found in $fetch" >&2
    exit 1
fi

if [ "$expected" != "$actual" ]; then
    echo "error: platform/target tables differ" >&2
    diff -u "$fetch" "$install" >/dev/null 2>&1 || true
    echo "--- fetch-binary.sh ---" >&2
    echo "$expected" >&2
    echo "--- install.sh ---" >&2
    echo "$actual" >&2
    exit 1
fi

echo "platform table matches in install.sh and fetch-binary.sh"
