# stout

**stout is a much faster drop-in replacement for the Homebrew CLI.** A fast, Rust-based package manager that eliminates Ruby entirely for instant search, info, and parallel installs — fully compatible with your existing `brew` setup.

[![Build](https://github.com/neul-labs/stout/actions/workflows/ci.yml/badge.svg)](https://github.com/neul-labs/stout/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Documentation](https://img.shields.io/badge/docs-docs.neullabs.com-blue)](https://docs.neullabs.com/stout)
[![npm](https://img.shields.io/npm/v/stout-pkg)](https://www.npmjs.com/package/stout-pkg)
[![PyPI](https://img.shields.io/pypi/v/stout-pkg)](https://pypi.org/project/stout-pkg/)
[![crates.io](https://img.shields.io/crates/v/stout)](https://crates.io/crates/stout)

**[Website](https://stout.neullabs.com) · [Documentation](https://docs.neullabs.com/stout) · [GitHub](https://github.com/neul-labs/stout)**

## Why stout?

stout is a drop-in replacement for the Homebrew CLI that's **much faster** for common operations. Indicative timings; a reproducible benchmark with hardware and versions recorded is in progress ([#31](https://github.com/neul-labs/stout/issues/31)).

| Operation | brew | stout | Speedup |
|-----------|------|-------|---------|
| `--version` | 500ms | 5ms | **100x** |
| `search json` | 2-5s | <50ms | **40-100x** |
| `info wget` | 1-2s | <100ms | **10-20x** |
| `update` | 10-60s | 1-3s | **10-20x** |

The secret? stout eliminates Ruby entirely. It uses a pre-computed SQLite index with FTS5 full-text search, fetches only what it needs, and downloads bottles in parallel.

### Key Features

Beyond speed, stout is designed for real-world workflows:

- **Offline & Air-Gapped Support** - Create local mirrors for environments without internet access
- **Private Index Hosting** - Host your own package index at [neul-labs/stout-index](https://github.com/neul-labs/stout-index) or fork it for internal use
- **Multi-Prefix Environments** - Isolated package installations per project, no conflicts
- **Signed Index Updates (in progress)** - Ed25519 signing of index data is being rolled out
- **Vulnerability Scanning** - Built-in `stout audit` checks packages against known CVEs
- **Full Homebrew Compatibility** - Drop-in replacement, works alongside existing brew installations

## Installation

### Quick Install (Recommended)

Install stout with a single command:

```bash
curl -fsSL https://raw.githubusercontent.com/neul-labs/stout/main/install.sh | bash
```

This will:
- Detect your OS and architecture
- Download the appropriate binary
- Verify the checksum
- Install to `~/.local/bin` (or `/usr/local/bin` if writable)
- Add to your PATH if needed

On Linux, the gnu builds need glibc 2.39+. On x86_64 systems with older glibc (such as Ubuntu 22.04 or Debian 12) or musl, the installer automatically picks the static musl build. On aarch64 with older glibc, build from source with `cargo install stout`.

#### Installation Options

```bash
# Install to a custom directory
STOUT_INSTALL_DIR=/opt/bin curl -fsSL https://raw.githubusercontent.com/neul-labs/stout/main/install.sh | bash

# Install a specific version
STOUT_VERSION=v0.1.0 curl -fsSL https://raw.githubusercontent.com/neul-labs/stout/main/install.sh | bash

# Skip PATH modification
STOUT_NO_MODIFY_PATH=1 curl -fsSL https://raw.githubusercontent.com/neul-labs/stout/main/install.sh | bash
```

### Package Managers

You can also install stout via your preferred package manager:

**npm:**
```bash
npm install -g stout-pkg
```

**pip:**
```bash
pip install stout-pkg
```

**cargo:**
```bash
cargo install stout
```

### Manual Download

Download pre-built binaries from the [releases page](https://github.com/neul-labs/stout/releases):

| Platform | Architecture | Download |
|----------|-------------|----------|
| macOS | Apple Silicon (M1/M2/M3) | `stout-aarch64-apple-darwin.tar.gz` |
| macOS | Intel | `stout-x86_64-apple-darwin.tar.gz` |
| Linux | x86_64 (glibc 2.39+) | `stout-x86_64-unknown-linux-gnu.tar.gz` |
| Linux | x86_64 (musl, static) | `stout-x86_64-unknown-linux-musl.tar.gz` |
| Linux | ARM64 (glibc 2.39+) | `stout-aarch64-unknown-linux-gnu.tar.gz` |

The static musl build works on older distributions such as Ubuntu 22.04 and Debian 12, and the installer selects it automatically. For ARM64 on glibc older than 2.39, use `cargo install stout`.

```bash
# Example for macOS ARM
curl -LO https://github.com/neul-labs/stout/releases/latest/download/stout-aarch64-apple-darwin.tar.gz
tar -xzf stout-aarch64-apple-darwin.tar.gz
sudo mv stout /usr/local/bin/
```

### From Source

```bash
# Clone the repository
git clone https://github.com/neul-labs/stout.git
cd stout

# Build release binary
cargo build --release

# Install to PATH
cp target/release/stout ~/.local/bin/
# or
sudo cp target/release/stout /usr/local/bin/
```

### Shell Completions

```bash
# Bash (add to ~/.bashrc)
eval "$(stout completions bash)"

# Zsh (add to ~/.zshrc)
eval "$(stout completions zsh)"

# Fish
stout completions fish > ~/.config/fish/completions/stout.fish
```

## Quick Start

```bash
# Update the formula index
stout update

# Search for packages
stout search json

# Get package info
stout info jq

# Install a package
stout install jq

# List installed packages
stout list

# Check system health
stout doctor
```

### Cask Support (Applications)

stout can also install macOS applications (casks) and Linux apps (AppImage, Flatpak). Use `--cask` to specify cask operations:

```bash
# Install an application (auto-detected)
stout install firefox

# Explicitly install as cask
stout install --cask firefox

# Search for applications
stout search --cask firefox

# Get application info
stout info --cask visual-studio-code

# List installed applications
stout list --cask

# Uninstall an application
stout uninstall --cask firefox

# Check for outdated applications
stout outdated --cask

# Upgrade applications only
stout upgrade --cask
```

## Commands

stout implements 35+ commands with full Homebrew CLI compatibility:

### Package Management

| Command | brew Equivalent | Description |
|---------|-----------------|-------------|
| `stout install <pkg>` | `brew install` | Install packages |
| `stout uninstall <pkg>` | `brew uninstall` | Uninstall packages |
| `stout reinstall <pkg>` | `brew reinstall` | Reinstall packages |
| `stout upgrade [pkg]` | `brew upgrade` | Upgrade installed packages |
| `stout update` | `brew update` | Update the formula index |
| `stout outdated` | `brew outdated` | Show packages with available updates |
| `stout autoremove` | `brew autoremove` | Remove unused dependencies |

### Discovery & Information

| Command | brew Equivalent | Description |
|---------|-----------------|-------------|
| `stout search <query>` | `brew search` | Search for packages |
| `stout info <pkg>` | `brew info` | Show package information |
| `stout list` | `brew list` | List installed packages |
| `stout deps <pkg>` | `brew deps` | Show package dependencies |
| `stout uses <pkg>` | `brew uses` | Show packages that depend on a package |
| `stout why <pkg>` | `brew why` | Show why a package is installed |
| `stout home <pkg>` | `brew home` | Open package homepage in browser |

### Package Control

| Command | brew Equivalent | Description |
|---------|-----------------|-------------|
| `stout pin <pkg>` | `brew pin` | Pin packages to prevent upgrades |
| `stout unpin <pkg>` | `brew unpin` | Unpin packages to allow upgrades |
| `stout link <pkg>` | `brew link` | Create symlinks for a package |
| `stout unlink <pkg>` | `brew unlink` | Remove symlinks (keep package) |
| `stout switch <pkg> <ver>` | `brew switch` | Switch between installed versions |
| `stout rollback <pkg>` | - | Rollback to previous version |

### System & Maintenance

| Command | brew Equivalent | Description |
|---------|-----------------|-------------|
| `stout cleanup` | `brew cleanup` | Remove old downloads and cache files |
| `stout doctor` | `brew doctor` | Check system health |
| `stout doctor --fix` | - | Check and auto-fix issues |
| `stout sync` | - | Sync state with Homebrew Cellar/Caskroom |
| `stout import [pkg]` | - | Import Homebrew packages into stout |
| `stout config` | `brew config` | Show stout configuration |
| `stout services` | `brew services` | Manage background services |
| `stout tap` | `brew tap` | Manage custom formula repositories |
| `stout lock` | - | Manage lockfiles for reproducible environments |
| `stout history [pkg]` | - | Show package version history |
| `stout completions <shell>` | - | Generate shell completions |

### Cask (Application) Management

| Command | brew Equivalent | Description |
|---------|-----------------|-------------|
| `stout install --cask <app>` | `brew install --cask` | Install applications |
| `stout uninstall --cask <app>` | `brew uninstall --cask` | Uninstall applications |
| `stout search --cask <query>` | `brew search --cask` | Search for applications |
| `stout info --cask <app>` | `brew info --cask` | Show application information |
| `stout list --cask` | `brew list --cask` | List installed applications |
| `stout outdated --cask` | `brew outdated --cask` | Show outdated applications |
| `stout upgrade --cask` | `brew upgrade --cask` | Upgrade applications |

### Bundle & Snapshot

| Command | brew Equivalent | Description |
|---------|-----------------|-------------|
| `stout bundle` | `brew bundle` | Install from Brewfile |
| `stout bundle dump` | `brew bundle dump` | Generate Brewfile from installed |
| `stout bundle check` | `brew bundle check` | Check if Brewfile satisfied |
| `stout bundle list` | `brew bundle list` | List Brewfile entries |
| `stout bundle cleanup` | `brew bundle cleanup` | Remove packages not in Brewfile |
| `stout snapshot create <name>` | - | Create named snapshot |
| `stout snapshot list` | - | List all snapshots |
| `stout snapshot restore <name>` | - | Restore snapshot |

### Security & Audit

| Command | brew Equivalent | Description |
|---------|-----------------|-------------|
| `stout audit` | `brew audit` | Scan packages for known vulnerabilities |
| `stout audit <pkg>` | - | Audit specific package |
| `stout audit --update` | - | Update vulnerability database |

### Offline & Mirroring

| Command | brew Equivalent | Description |
|---------|-----------------|-------------|
| `stout mirror create <dir> <pkgs>` | - | Create offline mirror |
| `stout mirror serve <dir>` | - | Serve mirror via HTTP |
| `stout mirror info <dir>` | - | Show mirror information |
| `stout mirror verify <dir>` | - | Verify mirror integrity |

### Developer Tools

| Command | brew Equivalent | Description |
|---------|-----------------|-------------|
| `stout install -s --jobs=8` | `brew install -s` | Build from source with parallel jobs |
| `stout install -s --cc=clang` | `brew install --cc` | Build with custom compiler |
| `stout bottle create <pkg>` | `brew bottle` | Create bottle from installed package |
| `stout create <url>` | `brew create` | Create formula from URL |
| `stout create --cask <url>` | `brew create --cask` | Create cask from URL |
| `stout test <pkg>` | `brew test` | Test installed packages |
| `stout analytics on\|off\|status` | `brew analytics` | Manage opt-in analytics |

### Multi-prefix Support

stout supports multiple installation prefixes for isolated environments:

| Command | Description |
|---------|-------------|
| `stout prefix create <path>` | Create a new prefix directory structure |
| `stout prefix list` | List all known prefixes |
| `stout prefix info [path]` | Show prefix information and disk usage |
| `stout prefix default <path>` | Set the default prefix |
| `stout prefix remove <path>` | Remove a prefix |
| `stout --prefix=<path> install <pkg>` | Install to a specific prefix |
| `stout --prefix=<path> list` | List packages in a specific prefix |

#### Example: Project-specific Dependencies

```bash
# Create an isolated prefix for a project
stout prefix create ~/projects/myapp/.stout

# Install packages to that prefix
stout --prefix=~/projects/myapp/.stout install python@3.11 node@20

# Add to project-specific PATH
export PATH="$HOME/projects/myapp/.stout/bin:$PATH"

# List packages in the prefix
stout --prefix=~/projects/myapp/.stout list
```

#### Environment Variable

You can also set the default prefix via environment variable:

```bash
export STOUT_PREFIX=~/projects/myapp/.stout
stout install jq  # Installs to custom prefix
```

## How It Works

stout uses a hybrid architecture:

1. **SQLite Index** (~3MB): Contains formula metadata for fast queries
2. **Compressed JSON**: Individual formula details fetched on-demand
3. **Homebrew Bottles**: Uses existing Homebrew bottle infrastructure

```
┌─────────────────────────────────────────────────────────────────┐
│                         stout Architecture                       │
├─────────────────────────────────────────────────────────────────┤
│                                                                  │
│   User ──▶ stout CLI ──▶ SQLite Index ──▶ Homebrew Bottles      │
│                │              │                   │              │
│                │         FTS5 Search         ghcr.io CDN        │
│                │              │                   │              │
│                └──────────────┴───────────────────┘              │
│                                                                  │
│   Index sync: GitHub raw (stout-index repo)                      │
│   Bottle download: Homebrew's existing infrastructure            │
│                                                                  │
└─────────────────────────────────────────────────────────────────┘
```

## Compatibility

stout is designed to work alongside existing Homebrew installations:

- Uses the same Cellar structure (`/opt/homebrew/Cellar`)
- Creates compatible `INSTALL_RECEIPT.json` files
- Symlinks to the same prefix (`/opt/homebrew/bin`, etc.)
- Packages installed by either tool are visible to both

## Configuration

Configuration is stored in `~/.stout/config.toml`:

```toml
[index]
base_url = "https://raw.githubusercontent.com/neul-labs/stout-index/main"
auto_update = true
update_interval = 1800  # 30 minutes

[install]
cellar = "/opt/homebrew/Cellar"
prefix = "/opt/homebrew"
parallel_downloads = 4

[cache]
max_size = "2GB"
formula_ttl = 86400      # 1 day
download_ttl = 604800    # 7 days
```

## Project Structure

```
stout/
├── src/                    # CLI application
│   ├── main.rs
│   └── cli/               # Command implementations
├── crates/
│   ├── stout-index/       # SQLite index management
│   ├── stout-resolve/     # Dependency resolution
│   ├── stout-fetch/       # Download management
│   ├── stout-install/     # Package installation
│   ├── stout-state/       # Local state management
│   ├── stout-cask/        # Cask (application) management
│   ├── stout-bundle/      # Brewfile parsing and snapshots
│   ├── stout-audit/       # Vulnerability auditing
│   └── stout-mirror/      # Offline mirror support
├── scripts/
│   ├── sync.py            # Formula index sync script
│   ├── sync_casks.py      # Cask index sync script
│   ├── sync_linux_apps.py # Linux apps sync script
│   └── sync_vulns.py      # Vulnerability index sync script
├── packaging/             # Package manager distribution
│   ├── homebrew/          # Homebrew formula
│   ├── aur/               # Arch Linux PKGBUILD
│   └── nix/               # Nix flake
├── completions/           # Shell completions
└── docs/                  # Documentation
```

## Security

stout implements a defense-in-depth security model:

- **Ed25519 Signatures (in progress)**: Signing of index updates is being rolled out
- **HTTPS Required**: TLS 1.2+ enforced for all connections
- **SHA256 Verification**: Every download is checksum-verified
- **Vulnerability Scanning**: Built-in `stout audit` command

```bash
# Check security configuration
stout config

# Scan for vulnerabilities
stout audit

# Update vulnerability database
stout audit --update
```

See [Security Model](docs/SECURITY.md) for full details.

## Enterprise Features

stout is designed for enterprise environments:

- **Private Index Hosting**: Host your own curated package index
- **Custom Signing Keys (planned)**: Use your own Ed25519 keys for trust chain control
- **Air-Gapped Support**: Full offline operation with mirror support
- **CI/CD Integration**: GitHub Actions, GitLab CI, Jenkins examples
- **Multi-Prefix**: Isolated environments per project or team
- **Audit Logging**: Track all package operations for compliance

```bash
# Create offline mirror
stout mirror create /path/to/mirror jq curl python@3.11

# Project-specific prefix
stout prefix create ~/project/.stout
stout --prefix=~/project/.stout install node@20

# Reproducible builds with lock files
stout lock generate
stout lock install
```

See [Enterprise Guide](docs/ENTERPRISE.md) for deployment options.

## Documentation

- [Installation Guide](docs/INSTALL.md)
- [Usage Guide](docs/USAGE.md)
- [Security Model](docs/SECURITY.md)
- [Enterprise Guide](docs/ENTERPRISE.md)
- [Architecture](docs/ARCHITECTURE.md)
- [Technical Specification](docs/SPEC.md)
- [Contributing](docs/CONTRIBUTING.md)
- [Packaging Guide](docs/PACKAGING.md)
- [Roadmap](docs/ROADMAP.md)

## Development

```bash
# Run tests
cargo test --workspace

# Run with verbose logging
RUST_LOG=debug cargo run -- search json

# Build release binary
cargo build --release

# Sync index from Homebrew API (requires Python + uv)
cd scripts && uv run python sync.py --output ../dist
```

## Performance

stout achieves its speed through several optimizations:

1. **Native binary**: No interpreter startup overhead
2. **SQLite + FTS5**: Instant full-text search
3. **Compressed index**: ~3MB download vs 700MB+ git repo
4. **Parallel downloads**: Concurrent bottle fetching with Tokio
5. **On-demand fetching**: Only download what you need

## Part of the Neul Labs toolchain

stout is part of the Neul Labs command-line & filesystem toolchain:

| Project | What it does |
|---------|--------------|
| [recurl](https://github.com/neul-labs/recurl) | curl that just works — drop-in replacement with automatic anti-bot bypass. |
| [rewget](https://github.com/neul-labs/rewget) | wget, but it works everywhere. |
| [stratafs](https://github.com/neul-labs/stratafs) | A semantic filesystem for AI-era search. |

Explore the full toolchain at [neullabs.com](https://www.neullabs.com).

## Contributing

New contributors are welcome. Pick a [good first issue](https://github.com/neul-labs/stout/issues?q=is%3Aissue+is%3Aopen+label%3A%22good+first+issue%22), comment "I'd like to take this", and see [CONTRIBUTING.md](CONTRIBUTING.md) for how to build, test and open a PR.

## License

MIT License - see [LICENSE](LICENSE) for details.

## Acknowledgments

- [Homebrew](https://brew.sh) - The package manager stout is compatible with
- [uv](https://github.com/astral-sh/uv) - Inspiration for CLI UX design
