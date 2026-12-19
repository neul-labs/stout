"""
stout - A fast, Rust-based Homebrew-compatible package manager.

This package provides a Python wrapper that downloads and runs the native
stout binary. Platform detection, download, checksum verification, and
extraction are handled by the shared fetch-binary.sh script.
"""

__version__ = "0.3.0"

import os
import subprocess
import sys
from pathlib import Path

BINARY_NAME = "stout"


def get_binary_dir() -> Path:
    """Directory where the downloaded binary is cached."""
    if sys.platform == "darwin":
        cache_dir = Path.home() / "Library" / "Caches" / "stout-pkg"
    else:
        cache_dir = Path(os.environ.get("XDG_CACHE_HOME", Path.home() / ".cache")) / "stout-pkg"
    cache_dir.mkdir(parents=True, exist_ok=True)
    return cache_dir


def get_binary_path() -> Path:
    return get_binary_dir() / BINARY_NAME


def download_binary(version: str = None) -> Path:
    """Download the stout binary for this platform."""
    version = version or f"v{__version__}"
    binary_path = get_binary_path()
    version_file = get_binary_dir() / "version"

    if binary_path.exists() and version_file.exists():
        if version_file.read_text().strip() == version:
            return binary_path

    script = Path(__file__).with_name("fetch-binary.sh")
    print(f"Downloading stout {version}...")
    subprocess.run(["sh", str(script), str(binary_path), version], check=True)
    version_file.write_text(version)
    print(f"stout installed to {binary_path}")
    return binary_path


def ensure_binary() -> Path:
    binary_path = get_binary_path()
    if not binary_path.exists():
        return download_binary()
    return binary_path


def main():
    """Run stout with all provided arguments."""
    try:
        binary_path = ensure_binary()
        result = subprocess.run([str(binary_path)] + sys.argv[1:])
        sys.exit(result.returncode)
    except KeyboardInterrupt:
        sys.exit(130)
    except Exception as e:
        print(f"Error: {e}", file=sys.stderr)
        print(
            "You can install stout manually from: "
            "https://github.com/neul-labs/stout/releases",
            file=sys.stderr,
        )
        sys.exit(1)


if __name__ == "__main__":
    main()
