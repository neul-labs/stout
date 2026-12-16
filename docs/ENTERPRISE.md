# Enterprise Deployment Guide

stout is designed for enterprise environments with features for private hosting, CI/CD integration, air-gapped installations, and compliance requirements.

## Table of Contents

- [Use Cases](#use-cases)
- [Private Index Hosting](#private-index-hosting)
- [Custom Signing Keys](#custom-signing-keys)
- [CI/CD Integration](#cicd-integration)
- [Air-Gapped Installations](#air-gapped-installations)
- [Multi-Prefix Environments](#multi-prefix-environments)
- [Audit Logging](#audit-logging)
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

- **Audit trails**: Track every package installation
- **Approved packages**: Curate allowed packages via private index
- **Vulnerability management**: Automated scanning with `stout audit`

### Air-Gapped Environments

- **Offline operation**: Prepare and verify package artifacts before transfer
- **Controlled updates**: Rebuild and verify replacement mirrors
- **Deployment controls**: Validate artifact availability for the target environment

## Private Index Hosting

Host your own stout index for complete control over available packages.

### Option 1: GitHub-hosted Index

Public GitHub-hosted indexes can use a raw content base URL. For private index hosting, use an internal endpoint reachable by the stout client; do not assume a GitHub token environment variable is supported.

### Option 2: Static File Server

Host the index on any web server (nginx, Apache, S3, etc.):

Publish the generated index, manifest, and referenced artifacts with their original layout. Serve the directory over HTTPS.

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
    --cache-control "max-age=300"

# Configure CloudFront for HTTPS
```

**~/.stout/config.toml:**
```toml
[index]
base_url = "https://packages.example.com/stout-index"
```

### Curating Packages

Build a compatible index containing the packages you intend to distribute.
Regenerate the index database and signed manifest when the package set changes;
copying individual formula files is not sufficient. This controls what the
hosted index offers, not what clients may install from other sources.

## Custom Signing Keys

Generate and use your own signing keys for complete trust chain control.

### Generate a Keypair

Generate an Ed25519 key pair using the signing tooling for your index. Give clients only the raw public key encoded as hex.

### Configure stout to Trust Your Key

**~/.stout/config.toml:**
```toml
[security]
additional_trusted_keys = [
    "YOUR_PUBLIC_KEY_HEX"
]
```

### Sign Your Index

Sign the index using the signing workflow for the index format you publish. Keep the private key out of client configuration and source control.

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
            ~/.stout/cache
          key: stout-${{ runner.os }}-${{ hashFiles('Brewfile') }}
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

build:
  stage: build
  needs: [install-deps]
  script:
    - make build
```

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
# Generate lock file from installed packages
stout lock generate

# Install exact versions from lock file
stout lock install

# Show lock file contents
stout lock show
```

**Brewfile.lock format:**
```json
{
  "generated_at": "2024-11-27T12:00:00Z",
  "stout_version": "0.1.0",
  "packages": {
    "jq": {
      "version": "1.7.1",
      "bottle_sha256": "abc123...",
      "dependencies": ["oniguruma"]
    }
  }
}
```

## Air-Gapped Installations

For environments without internet access.

### Create an Offline Mirror

```bash
# Create mirror with specific packages
stout mirror create /path/to/mirror jq curl git python@3.11

# Dependencies are included by default. Use --no-deps to skip them.
# Add a cask to a mirror that includes an explicit package:
stout mirror create /path/to/mirror jq --cask firefox
```

### Transfer to Air-Gapped System

```bash
# Create archive
tar -czvf stout-mirror.tar.gz /path/to/mirror

# Transfer via approved method (USB, secure file transfer, etc.)
# On air-gapped system:
tar -xzvf stout-mirror.tar.gz -C /opt/
```

### Configure for Offline Use

Validate the platform, package set, and network access in your deployment before relying on a mirror offline. The mirror HTTP server is useful for inspecting or serving the mirror; its loopback HTTP URL is not a supported remote index configuration under the standard HTTPS requirement.

### Serve Mirror on Internal Network

```bash
# Start HTTP server
stout mirror serve /opt/stout-mirror --port 8080 --bind 127.0.0.1

# Or use nginx/Apache for production
```

### Update Mirror

Recreate a fresh mirror on a connected host, verify it with `stout mirror verify`, and transfer the verified replacement. Do not rely on `stout mirror update` to refresh the downloaded artifacts and manifest.

### Mirror Security Options

Keep signature verification enabled and verify the mirror before transferring it. Trust an additional index signing key only if your organization distributes that public key through a trusted channel.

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

## Audit Logging

Stout does not emit a centralized package-operation audit log. Structured operation logs are tracked in [issue #55](https://github.com/neul-labs/stout/issues/55).

`stout audit` checks for known package vulnerabilities; it is not an operation log.

## Compliance

Private index hosting, additional trusted signing keys, offline mirrors, lock files,
and `stout audit` can support internal controls. These capabilities do not certify
SOC 2, HIPAA, FedRAMP, or FIPS compliance.

## Performance at Scale

### Caching Strategies

Stout stores its formula and download caches under its state directory. Cache
size and expiration can be configured with `cache.max_size`, `cache.formula_ttl`,
and `cache.download_ttl`. A Redis cache backend is not available.

### Parallel Operations

Set `install.parallel_downloads` to control download concurrency.

### Monitoring

Stout does not expose a Prometheus metrics endpoint.

## Quick Reference

### Environment Variables

| Variable | Description | Default |
|----------|-------------|---------|
| `STOUT_PREFIX` | Installation prefix | Platform-dependent |

### CLI Flags for Enterprise

```bash
# Use specific prefix
stout --prefix=/custom/path install pkg

# Verbose output for debugging
stout -v install pkg

# Dry run (show what would happen)
stout install --dry-run pkg

# Force operations
stout install --force pkg
```

---

For additional enterprise support, contact the maintainers or open a discussion on GitHub.
