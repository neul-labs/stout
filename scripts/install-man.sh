#!/bin/bash
# Install stout man pages
# Usage: ./install-man.sh [--prefix /usr/local]

set -euo pipefail

PREFIX="${1:-/usr/local}"
MAN_DIR="${PREFIX}/share/man/man1"

# Check if we're in the stout repo
if [ ! -f "Cargo.toml" ]; then
    echo "Error: Run this script from the stout repository root"
    exit 1
fi

echo "Building stout..."
cargo build --release --features man

MAN_SRC="man"
rm -rf "$MAN_SRC"
./target/release/stout man --out "$MAN_SRC"

echo "Installing man pages to ${MAN_DIR}..."
mkdir -p "$MAN_DIR"

for man_file in "$MAN_SRC"/*.1; do
    if [ -f "$man_file" ]; then
        name=$(basename "$man_file")
        echo "  Installing $name"
        install -m 644 "$man_file" "${MAN_DIR}/${name}"
    fi
done

echo ""
echo "Man pages installed successfully!"
echo "Try: man stout"
echo "     man stout-install"
echo "     man stout-search"
