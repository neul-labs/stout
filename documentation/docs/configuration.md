# Configuration

Stout uses a TOML configuration file for customization.

---

## Configuration File

The configuration file is located at:

- **macOS/Linux:** `~/.stout/config.toml`

Stout creates a default configuration on first run.

---

## Full Configuration Reference

```toml
[index]
# Base URL for the package index
base_url = "https://raw.githubusercontent.com/neul-labs/stout-index/main"

# Accepted but not yet used (see "Index Settings" below);
# the index is refreshed by `stout update`
auto_update = true
update_interval = 1800

[install]
# Accepted but not yet used (see "Installation Settings" below);
# the prefix comes from --prefix / STOUT_PREFIX / platform defaults
cellar = "/opt/homebrew/Cellar"
prefix = "/opt/homebrew"

# Number of parallel downloads (1-8)
parallel_downloads = 4

[cache]
# Enforced at the start of install (see "Cache Settings" below)
max_size = "2GB"
formula_ttl = 86400
download_ttl = 604800

[security]
# Require Ed25519 signatures on index updates
require_signature = true

# Allow unsigned packages (not recommended)
allow_unsigned = false

# Maximum age for signatures in seconds (default: 7 days)
max_signature_age = 604800

# Additional trusted Ed25519 public keys, hex-encoded
# (the default stout-index key is always trusted)
# additional_trusted_keys = ["<hex-encoded-public-key>"]

[analytics]
# Enable anonymous usage analytics
enabled = false
```

---

## Configuration Sections

### Index Settings

Control how Stout fetches package information.

```toml
[index]
base_url = "https://raw.githubusercontent.com/neul-labs/stout-index/main"
auto_update = true
update_interval = 1800
```

| Setting | Description | Default |
|---------|-------------|---------|
| `base_url` | Index repository URL | GitHub stout-index |
| `auto_update` | Check for updates automatically | `true` |
| `update_interval` | Seconds between auto-updates | `1800` (30 min) |

!!! note "Accepted but not yet used"
    `auto_update` and `update_interval` are parsed and validated, but
    nothing reads them yet. The index is refreshed by `stout update`,
    which skips the download when its own freshness check passes.

**Private Index:**

For enterprise use, point to your private index:

```toml
[index]
base_url = "https://internal.example.com/stout-index"
```

---

### Installation Settings

Configure package installation behavior.

```toml
[install]
parallel_downloads = 4
```

| Setting | Description | Default |
|---------|-------------|---------|
| `parallel_downloads` | Concurrent download count | `4` |

!!! note "`cellar` and `prefix` are accepted but not yet used"
    stout resolves the prefix and Cellar from the built-in platform
    defaults, the global `--prefix` flag or `STOUT_PREFIX` — never from
    `config.toml`. The `[install] cellar` and `[install] prefix` keys are
    parsed but nothing reads them.

**Linux Paths:**

On Linux, the built-in default prefix is `/home/linuxbrew/.linuxbrew`
(override it with `--prefix` or `STOUT_PREFIX`).

---

### Cache Settings

Manage disk usage for cached data.

```toml
[cache]
max_size = "2GB"
formula_ttl = 86400
download_ttl = 604800
```

| Setting | Description | Default |
|---------|-------------|---------|
| `max_size` | Maximum cache size | `2GB` |
| `formula_ttl` | Formula cache lifetime (seconds) | `86400` (1 day) |
| `download_ttl` | Download cache lifetime (seconds) | `604800` (7 days) |

!!! note "Enforced on install"
    `stout install` removes formula cache entries in `~/.stout/formulas` and
    downloads in `~/.stout/downloads` past their TTL, then trims downloads to
    `max_size` (oldest first). `--dry-run` skips cleanup. Use
    `stout cleanup --prune=<days>` for a manual sweep.

**Size Format:**

Use human-readable sizes: `500MB`, `2GB`, `10GB`. Units are binary (1 KB = 1024 B) and case-insensitive.

---

### Security Settings

Configure security policies.

```toml
[security]
require_signature = true
allow_unsigned = false
max_signature_age = 604800
```

| Setting | Description | Default |
|---------|-------------|---------|
| `require_signature` | Require Ed25519 signatures | `false` |
| `allow_unsigned` | Allow unsigned packages | `true` |
| `max_signature_age` | Max signature age (seconds) | `604800` (7 days) |

!!! note "Defaults Will Tighten"
    Signature verification defaults are currently permissive because the index
    is not signed yet. `require_signature` will default to `true` and
    `allow_unsigned` to `false` once signing lands.

!!! warning "Security Recommendation"
    Set `require_signature = true` and `allow_unsigned = false` explicitly for production use.

**Custom Trusted Keys:**

Add additional trusted public keys:

```toml
[security]
additional_trusted_keys = [
    "your-hex-encoded-ed25519-public-key"
]
```

---

### Output Settings

There is no `[output]` table. Verbosity is controlled per command (e.g.
`--verbose` on commands that support it, `STOUT_VERBOSE` for `stout mirror`)
and via `RUST_LOG`; color follows the terminal and the `NO_COLOR`
environment variable.

---

## Environment Variables

Stout respects these environment variables:

| Variable | Description |
|----------|-------------|
| `STOUT_PREFIX` | Override default prefix |
| `STOUT_VERBOSE` | Enable verbose output for `stout mirror` |
| `RUST_LOG` | Log filter for tracing, e.g. `stout=debug` |

Only `STOUT_PREFIX` is read for every command (it is the `env` behind the
global `--prefix` flag); `STOUT_VERBOSE` is specific to `stout mirror`.
Command-line flags and the config file cover the rest — stout does not read
`STOUT_CONFIG`, `STOUT_INDEX_URL`, `STOUT_MIRROR` or similar overrides.

---

## Viewing Current Configuration

Show the active configuration:

```bash
stout config
```

Show configuration file location:

```bash
stout config
```

The `CONFIG_FILE` line of the output is the path of the loaded config
file (plain `stout config` takes no flags).

---

## Example Configurations

### Minimal (Defaults)

```toml
# Empty file uses all defaults
```

### Development Setup

```toml
[install]
parallel_downloads = 8
```

### CI/CD Environment

```toml
[analytics]
enabled = false
```

### Air-Gapped Environment

```toml
[security]
require_signature = true
```

### Enterprise with Private Index

```toml
[index]
base_url = "https://packages.internal.company.com/stout-index"

[security]
require_signature = true
additional_trusted_keys = [
    "your-company-public-key-hex"
]
```

---

## Configuration Precedence

When the same setting is defined in multiple places, stout resolves it in
the following order, with later sources overriding earlier ones:

1. Compiled-in defaults
2. `~/.stout/config.toml`
3. Environment variables (`STOUT_PREFIX`)
4. Command-line flags (`--prefix`, `--verbose`, ...)

This mirrors the precedence rules used by `clap` with the `env` feature
enabled in `Cargo.toml`, so flag parity is automatic for any setting the
binary exposes both as a flag and an env var.

Note that `config.toml` never contributes a prefix or Cellar: those
resolve only from the compiled-in defaults, `STOUT_PREFIX` and `--prefix`.

---

## Inspecting Current Settings

`stout config` prints the paths stout is using (prefix, Cellar, cache,
index database, config file), the configured index URL, and system
information — useful when diagnosing enterprise rollouts that depend on
a private index:

```bash
stout config            # human-readable summary; CONFIG_FILE shows the
                        # location of the loaded config file
```

Note that this is a report of paths and config values, not a merged
view of every setting: `[security]` policy and trusted keys are not
printed.

---

## Storage Layout

By default, stout keeps everything under `~/.stout/`:

```
~/.stout/
├── config.toml         # user configuration (this file)
├── index.db            # SQLite package index
├── manifest.json       # index manifest
├── casks.json          # installed cask state
├── downloads/          # cached bottle tarballs
├── formulas/           # individual formula JSON
└── state/
    ├── installed.toml  # installed formulas and pins
    └── history.json    # command history
```

The cache location is fixed under `~/.stout/`. The `[cache]` keys
(`max_size`, `formula_ttl`, `download_ttl`) are enforced at the start of
every `stout install`; use `stout cleanup --prune=<days>` to remove old
downloads manually.
