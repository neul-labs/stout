# Enterprise Deployment Guide

stout is designed for enterprise environments with features for private hosting, CI/CD integration, air-gapped installations, and compliance requirements.

## Table of Contents

- [Use Cases](#use-cases)
- [Private Index Hosting](#private-index-hosting)
- [Custom Signing Keys](#custom-signing-keys)
- [CI/CD Integration](#cicd-integration)
- [Air-Gapped Installations](#air-gapped-installations)
- [Multi-Prefix Environments](#multi-prefix-environments)
- [Planned: Audit Logging](#planned-audit-logging)
- [Compliance](#compliance)
- [Performance at Scale](#performance-at-scale)

## Use Cases

### Internal Development Teams

- **Standardized tooling**: Ensure all developers have the same package versions
- **Reproducible builds**: Lock files guarantee consistent environments
- **Fast onboarding**: New developers get productive in minutes

### CI/CD Pipelines

- **Cached dependencies**: Offline mirrors eliminate network latency
- **Deterministic builds**: Pinned versions prevent "works on my machine"
- **Parallel execution**: Multiple jobs share the same package cache

### Regulated Industries

- **Operation history**: `stout history` records installed package versions over time
- **Approved packages**: Curate allowed packages via private index
- **Vulnerability management**: Automated scanning with `stout audit`

### Air-Gapped Environments

- **Offline operation**: Full functionality without internet access
- **Controlled updates**: Manual mirror synchronization
- **Security compliance**: No external network dependencies

## Private Index Hosting

Host your own stout index for complete control over available packages.

### Option 1: GitHub (Private Repository)

The simplest approach for teams already using GitHub:

```bash
# Fork the stout-index repository to your organization
# Make it private
# Update stout configuration
```

**~/.stout/config.toml:**
```toml
[index]
base_url = "https://raw.githubusercontent.com/YOUR_ORG/stout-index/main"
```

stout does not send authentication headers when fetching an index, so the
index must be reachable without a token. For a genuinely private index, host
it on an internal network (Option 2) or distribute a signed mirror
(Air-Gapped Installations below).

### Option 2: Static File Server

Host the index on any web server (nginx, Apache, S3, etc.):

```bash
# Sync the index locally
cd /path/to/index
./scripts/sync_all.sh

# Structure:
# /path/to/index/
# ├── manifest.json
# ├── index.db.zst
# ├── formulas/
# │   ├── manifest.json
# │   ├── index.db.zst
# │   └── data/
# │       ├── a/
# │       │   └── ack.json.zst
# │       └── ...
# └── casks/
#     └── ...
```

**nginx configuration:**
```nginx
server {
    listen 443 ssl;
    server_name stout.internal.company.com;

    ssl_certificate /etc/ssl/stout.crt;
    ssl_certificate_key /etc/ssl/stout.key;

    root /var/www/stout-index;

    location / {
        autoindex off;
        add_header Cache-Control "public, max-age=300";
    }

    # Enable gzip for JSON files
    gzip on;
    gzip_types application/json;
}
```

### Option 3: S3 / Cloud Storage

For AWS S3:
```bash
# Sync index to S3
aws s3 sync /path/to/index s3://company-stout-index/ \
    --content-encoding zstd \
    --cache-control "max-age=300"

# Configure CloudFront for HTTPS
```

**~/.stout/config.toml:**
```toml
[index]
base_url = "https://stout.company.cloudfront.net"
```

### Curating Packages

Create a custom index with only approved packages:

```python
#!/usr/bin/env python3
"""Sync only approved formulas to private index."""

import json
import shutil
from pathlib import Path

APPROVED_FORMULAS = [
    "git", "curl", "jq", "yq", "python@3.11", "node@20",
    "go", "rust", "cmake", "make", "gcc",
    # Add your approved packages
]

def filter_index(source_dir: Path, dest_dir: Path):
    """Copy only approved formulas to destination."""
    for formula in APPROVED_FORMULAS:
        first_char = formula[0]
        src = source_dir / "formulas" / "data" / first_char / f"{formula}.json.zst"
        if src.exists():
            dst = dest_dir / "formulas" / "data" / first_char / f"{formula}.json.zst"
            dst.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy(src, dst)

    # Rebuild the SQLite index with only approved formulas
    # (Use the sync scripts with a filter)
```

## Custom Signing Keys

Generate and use your own signing keys for complete trust chain control.

### Generate a Keypair

```bash
cd /path/to/stout-index/scripts

# Install dependencies
uv sync

# Generate new keypair
uv run python sign_index.py generate --output ../keys

# Output:
# Generated keypair:
#   Private key: ../keys/stout-index.key
#   Public key:  ../keys/stout-index.pub
#
# Public key (hex): abc123...
```

### Configure stout to Trust Your Key

**Option 1: Replace the default key** (requires building from source)

Edit `crates/stout-index/src/signature.rs`:
```rust
pub const DEFAULT_PUBLIC_KEY_HEX: &str = "YOUR_PUBLIC_KEY_HEX";
```

**Option 2: Add as additional trusted key** (runtime configuration)

**~/.stout/config.toml:**
```toml
[security]
additional_trusted_keys = [
    "YOUR_PUBLIC_KEY_HEX"
]
```

### Sign Your Index

```bash
# Using key file
uv run python sign_index.py sign \
    --key ./keys/stout-index.key \
    --index-dir /path/to/index

# Using an environment variable (for CI)
export STOUT_SIGNING_KEY="private_key_hex"
uv run python sign_index.py sign \
    --key "$STOUT_SIGNING_KEY" \
    --index-dir /path/to/index
```

### Key Management Best Practices

1. **Store private keys securely**: Use HashiCorp Vault, AWS Secrets Manager, or similar
2. **Rotate keys periodically**: Add new keys to `additional_trusted_keys` before rotating
3. **Backup keys**: Losing the private key requires re-signing all indexes
4. **Audit key usage**: Log all signing operations

## CI/CD Integration

### GitHub Actions

```yaml
name: Build with stout

on: [push, pull_request]

jobs:
  build:
    runs-on: macos-latest  # or ubuntu-latest

    steps:
      - uses: actions/checkout@v4

      - name: Install stout
        run: |
          curl -fsSL https://raw.githubusercontent.com/neul-labs/stout/main/install.sh | bash
          echo "$HOME/.local/bin" >> $GITHUB_PATH

      - name: Cache stout packages
        uses: actions/cache@v4
        with:
          path: |
            ~/.stout/downloads
            ~/.stout/formulas
          key: stout-${{ runner.os }}-${{ hashFiles('Brewfile.lock') }}
          restore-keys: |
            stout-${{ runner.os }}-

      - name: Install dependencies
        run: |
          stout update
          stout bundle install

      - name: Build
        run: make build
```

### GitLab CI

```yaml
stages:
  - setup
  - build

install-deps:
  stage: setup
  image: ubuntu:22.04
  script:
    - curl -fsSL https://raw.githubusercontent.com/neul-labs/stout/main/install.sh | bash
    - export PATH="$HOME/.local/bin:$PATH"
    - stout update
    - stout bundle install
  artifacts:
    paths:
      - /opt/homebrew/Cellar/

build:
  stage: build
  needs: [install-deps]
  script:
    - make build
```

Note: stout caches downloads under `~/.stout/downloads` and formulas under
`~/.stout/formulas`, which GitLab's project-relative `cache:paths` cannot
reach (unless `HOME` is redirected into the project directory), so downloads
are not persisted between jobs.

### Jenkins

```groovy
pipeline {
    agent any

    stages {
        stage('Setup') {
            steps {
                sh '''
                    curl -fsSL https://raw.githubusercontent.com/neul-labs/stout/main/install.sh | bash
                    export PATH="$HOME/.local/bin:$PATH"
                    stout update
                    stout bundle install
                '''
            }
        }

        stage('Build') {
            steps {
                sh 'make build'
            }
        }
    }

    post {
        always {
            // Cache cleanup
            sh 'stout cleanup --prune=7'
        }
    }
}
```

### Brewfile for CI

Create a `Brewfile` for reproducible dependencies:

```ruby
# Brewfile
# Build tools
brew "cmake"
brew "make"
brew "ninja"

# Languages
brew "python@3.11"
brew "node@20"
brew "go"
brew "rust"

# Utilities
brew "jq"
brew "yq"
brew "curl"
brew "git"

# Testing
brew "shellcheck"
brew "hadolint"
```

### Lock Files

Generate and commit lock files for reproducibility:

```bash
# Generate a lock file from currently installed packages (default: stout.lock)
stout lock generate

# Install exact versions from a lock file
stout lock install

# Show lock file contents
stout lock show
```

**stout.lock format** (TOML):
```toml
version = 1
created_at = "2024-11-27T12:00:00Z"
platform = "macos-aarch64"

[packages.jq]
version = "1.7.1"
revision = 1
bottle_sha256 = "abc123..."
```

## Air-Gapped Installations

For environments without internet access.

### Create an Offline Mirror

```bash
# Create mirror with specific packages
stout mirror create /path/to/mirror jq curl git python@3.11

# Include all dependencies (on by default; skip with --no-deps)
stout mirror create /path/to/mirror jq curl

# Mirror everything currently installed
stout mirror create /path/to/mirror --all-installed

# Mirror the formulas listed in a Brewfile
stout mirror create /path/to/mirror --from-brewfile ./Brewfile

# Combine a Brewfile with extra packages on the command line
stout mirror create /path/to/mirror jq --from-brewfile ./Brewfile

# Include casks (--cask takes one value; repeat it for each cask)
stout mirror create /path/to/mirror jq --cask firefox --cask visual-studio-code
```

Notes: at least one package, `--all-installed`, or `--from-brewfile` is
required even when listing only casks. With `--from-brewfile`, `PACKAGES` is
optional and the Brewfile's `brew` entries join any packages listed on the
command line; `cask` entries are read but not mirrored yet. `mirror update`
does not use `--from-brewfile` yet.

### Transfer to Air-Gapped System

```bash
# Create archive
tar -czvf stout-mirror.tar.gz /path/to/mirror

# Transfer via approved method (USB, secure file transfer, etc.)
# On air-gapped system:
tar -xzvf stout-mirror.tar.gz -C /opt/
```

### Configure for Offline Use

**~/.stout/config.toml:**
```toml
[index]
# Point to a mirror served over localhost HTTP (file:// is not supported yet)
base_url = "http://localhost:8080"

[security]
# May need to adjust for offline use
allow_unsigned = true  # Or use your own signing key
```

### Serve Mirror on Internal Network

```bash
# Start HTTP server
stout mirror serve /opt/stout-mirror --port 8080 --bind 0.0.0.0

# On an isolated machine, bind to localhost and point base_url there
stout mirror serve /opt/stout-mirror --port 8080 --bind 127.0.0.1

# Or use nginx/Apache for production
```

### Refresh Mirror

`stout mirror update` only reports stale packages against the index — it
does not download bottles or rewrite the manifest yet — so rebuild the
mirror into a fresh directory:

```bash
# On internet-connected system
stout mirror create /path/to/mirror-new [packages...]

# Verify integrity
stout mirror verify /path/to/mirror-new

# Transfer the verified directory into place
rsync -av /path/to/mirror-new/ user@airgapped:/opt/stout-mirror/
```

### Mirror Security Options

Mirrors support two security models:

**Option 1: Preserve Upstream Signatures (Recommended)**

The mirror preserves the original official signature:

```bash
# Create mirror - upstream signature is automatically preserved
stout mirror create /path/to/mirror jq curl git

# The manifest.json will include:
# {
#   "upstream_signature": {
#     "signature": "original_ed25519_sig...",
#     "index_sha256": "original_hash...",
#     "signed_at": 1732723200
#   }
# }
```

Clients verify against the official stout public key.

**Option 2: Enterprise Re-signing**

Sign the mirror with your own key for full control:

```bash
# Generate enterprise keypair (one-time)
cd /path/to/signing-tools
uv run python sign_index.py generate --output ./keys
# Save keys/stout-index.key securely (e.g., HashiCorp Vault)
# Distribute keys/stout-index.pub to clients

# Sign the mirror
uv run python sign_index.py sign \
    --key ./keys/stout-index.key \
    --index-dir /path/to/mirror

# Configure clients
# ~/.stout/config.toml
[security]
additional_trusted_keys = ["YOUR_ENTERPRISE_PUBLIC_KEY"]
```

**Comparison:**

| Aspect | Preserve Upstream | Enterprise Re-sign |
|--------|-------------------|-------------------|
| Setup complexity | None | Requires key management |
| Trust chain | Official → Mirror → Client | Enterprise → Client |
| Key rotation | Handled by stout team | Self-managed |
| Custom packages | Not supported | Fully supported |
| Audit trail | Traceable to official | Internal only |

## Multi-Prefix Environments

Isolate dependencies for different projects or teams.

### Project-Specific Prefixes

```bash
# Create isolated environment for project
stout prefix create ~/projects/api-service/.stout

# Install project dependencies
stout --prefix=~/projects/api-service/.stout bundle install

# Activate in shell
export PATH="$HOME/projects/api-service/.stout/bin:$PATH"
export STOUT_PREFIX="$HOME/projects/api-service/.stout"
```

### Team-Shared Prefixes

```bash
# Create shared prefix
sudo stout prefix create /opt/team-data-science

# Set permissions
sudo chown -R :data-science /opt/team-data-science
sudo chmod -R g+w /opt/team-data-science

# Team members use
stout --prefix=/opt/team-data-science install pandas numpy scipy
```

### Container Integration

**Dockerfile:**
```dockerfile
FROM ubuntu:22.04

# Install stout
RUN curl -fsSL https://raw.githubusercontent.com/neul-labs/stout/main/install.sh | bash

# Create app-specific prefix
RUN stout prefix create /app/.stout

# Install dependencies
COPY Brewfile /app/
RUN stout --prefix=/app/.stout bundle install

# Add to PATH
ENV PATH="/app/.stout/bin:$PATH"
ENV STOUT_PREFIX="/app/.stout"

COPY . /app
WORKDIR /app
CMD ["./start.sh"]
```

## Planned: Audit Logging

stout does not yet write an audit log. An opt-in JSON-lines audit log of
install, upgrade, uninstall and rollback operations is planned — see
[issue #55](https://github.com/neul-labs/stout/issues/55).

Available today:

- `stout history` shows installed package versions over time (`--json` for
  machine-readable output)
- `stout audit` reports known vulnerabilities for installed packages
- `stout mirror serve --log-access` logs HTTP access to a mirror

## Compliance

stout holds no compliance certifications, and nothing here should be read as a
claim of SOC 2, HIPAA, FedRAMP or FIPS compliance. What stout provides are
capabilities that can support your own compliance programme:

1. **Private hosting**: run the index and mirrors on infrastructure you control
2. **Custom signing keys**: verify index integrity against keys you manage
3. **Offline mirrors**: air-gapped operation with no external network access
4. **Lock files**: pin exact package versions for reproducible environments
5. **Vulnerability scanning**: `stout audit` checks installed packages against
   the index's advisory data
6. **Operation history**: `stout history` records package version changes

Whether these satisfy a given control is your organisation's assessment to
make.

## Performance at Scale

### Caching Strategies

stout caches downloads under `~/.stout/downloads` and formula metadata under
`~/.stout/formulas`.

The `[cache]` table (`max_size`, `formula_ttl`, `download_ttl`) in
`~/.stout/config.toml` is enforced at the start of every `stout install`:
formula and download cache entries past their TTL are removed, then downloads
are trimmed to `max_size` (oldest first). `--dry-run` skips the cleanup.
Use `stout cleanup --prune=<days>` for a manual sweep.

For shared build agents, point the cache directories at shared storage, e.g.
symlink `~/.stout/downloads` and `~/.stout/formulas` to an NFS mount.

### Parallel Operations

```toml
# ~/.stout/config.toml — number of parallel downloads
[install]
parallel_downloads = 8
```

```bash
# Parallel builds (source installation)
stout install -s --jobs=16 large-package
```

### Monitoring

stout does not export Prometheus metrics. What exists today:

- `stout doctor` — system health check
- `stout history` — package version history (`--json` for machine-readable
  output)
- `stout audit` — known-vulnerability check for installed packages
- `stout mirror serve --log-access` — HTTP access logs for a mirror

## Quick Reference

### Environment Variables

| Variable | Description | Default |
|----------|-------------|---------|
| `STOUT_PREFIX` | Installation prefix (same as global `--prefix`) | (none) |
| `STOUT_VERBOSE` | Enable verbose output for `stout mirror` | (unset) |
| `RUST_LOG` | Log filter for tracing, e.g. `stout=debug` | `stout=info` |

### CLI Flags for Enterprise

```bash
# Use specific prefix
stout --prefix=/custom/path install pkg

# Verbose output for debugging
stout -v install pkg

# Skip signature verification (development only)
stout update --insecure

# Dry run (show what would happen)
stout install --dry-run pkg

# Force operations
stout install --force pkg
```

---

For additional enterprise support, contact the maintainers or open a discussion on GitHub.
