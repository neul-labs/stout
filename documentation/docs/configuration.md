# Configuration

Stout reads a single TOML file and never writes it. Everything else — install
paths, index location, signature policy — comes from compiled-in defaults,
environment variables, or command-line flags.

---

## Configuration File

The configuration file is located at:

- **macOS/Linux:** `~/.stout/config.toml`

The file is optional: with no file present, stout runs on its built-in defaults.
Stout does not create the file and never rewrites it — create it yourself (or
generate it with a configuration management tool) and edit it by hand.

`stout config` prints the path stout looked at (`CONFIG_FILE`) along with the
settings in effect.

---

## Full Configuration Reference

These are all the keys stout understands. A key that is absent keeps its default.

```toml
[index]
# Where the package index is fetched from
base_url = "https://raw.githubusercontent.com/neul-labs/stout-index/main"

[install]
# Concurrent bottle/cask downloads (auto-tuned by default; override to pin)
parallel_downloads = 16

# Concurrent cask installations
parallel_installs = 4

[security]
# Require a valid Ed25519 signature on index updates
require_signature = true

# Accept unsigned indexes (development escape hatch; also permits non-HTTPS)
allow_unsigned = false

# Reject signatures older than this, in seconds
max_signature_age = 604800

# Additional trusted Ed25519 public keys (hex-encoded)
additional_trusted_keys = []

[sync]
# Reconcile installed state with the Homebrew Cellar after `stout update`
sync_on_update = true
```

!!! warning "Unknown keys are ignored"
    Stout only reads the keys above. A typo, or a setting from an older
    release, has no effect and produces no error at load time. Run
    `stout doctor` to list keys the current build does not recognize.

Install paths are **not** configurable here. `HOMEBREW_PREFIX`/`HOMEBREW_CELLAR`
are detected from the OS, and `STOUT_PREFIX` overrides the prefix for one
invocation.

---

## Configuration Sections

### Index Settings

```toml
[index]
base_url = "https://raw.githubusercontent.com/neul-labs/stout-index/main"
```

| Setting | Description | Default |
|---------|-------------|---------|
| `base_url` | Index location (HTTPS URL, or a `file://` bundle path) | GitHub stout-index |

An HTTP(S) index must serve the index layout: `manifest.json`,
`formulas/index.db.zst`, and `casks/index.db.zst`.

**Private Index:**

```toml
[index]
base_url = "https://internal.example.com/stout-index"
```

**Offline Bundle:**

```toml
[index]
base_url = "file:///mnt/usb/my-mirror"
```

The path must be a bundle written by `stout mirror create`; an index copy on
disk has to be served over HTTP. `--mirror` / `STOUT_MIRROR` take precedence
over `base_url`. See [Mirroring](mirroring.md).

---

### Installation Settings

```toml
[install]
parallel_downloads = 16
parallel_installs = 4
```

| Setting | Description | Default |
|---------|-------------|---------|
| `parallel_downloads` | Concurrent downloads (also bounds cask resolution) | `min(2 × CPUs, 16)`, at least `4` |
| `parallel_installs` | Concurrent cask installations | `4` |

---

### Security Settings

```toml
[security]
require_signature = true
allow_unsigned = false
max_signature_age = 604800
additional_trusted_keys = []
```

| Setting | Description | Default |
|---------|-------------|---------|
| `require_signature` | Require an Ed25519 signature on the index | `true` |
| `allow_unsigned` | Accept indexes with no signature | `false` |
| `max_signature_age` | Reject signatures older than this (seconds) | `604800` (7 days) |
| `additional_trusted_keys` | Extra trusted public keys (hex) | none |

!!! warning "Signatures are required by default"
    The shipped defaults are `require_signature = true` and
    `allow_unsigned = false`, in every build profile. If your index does not
    publish signed manifests, opt in explicitly with `allow_unsigned = true` or
    `STOUT_ALLOW_UNSIGNED=1`; Stout warns on every run while unsigned mode is
    active. `require_signature` always wins: it is never bypassed by
    `allow_unsigned`.

**Additional Trusted Keys:**

```toml
[security]
additional_trusted_keys = [
    "hex-encoded-ed25519-public-key"
]
```

The default stout-index key is always trusted; these keys are added to it.

---

### Sync Settings

```toml
[sync]
sync_on_update = false
```

| Setting | Description | Default |
|---------|-------------|---------|
| `sync_on_update` | Run the Cellar reconciliation after `stout update` | `true` |

---

## Environment Variables

| Variable | Description |
|----------|-------------|
| `STOUT_PREFIX` | Override the Homebrew prefix (and therefore the Cellar) |
| `STOUT_MIRROR` | Use a mirror or offline bundle for this invocation |
| `STOUT_ALLOW_ROOT` | Permit state-changing commands as root |
| `STOUT_ALLOW_INSECURE_INDEX` | Second confirmation required by `stout update --insecure` |
| `STOUT_BUILD_PATH` | Extra `PATH` entries for source builds |
| `STOUT_CA_BUNDLE` | PEM CA bundle added to the trusted roots |
| `SSL_CERT_FILE` | Fallback CA bundle when `STOUT_CA_BUNDLE` is unset |
| `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY` | Proxy for index, bottle, and cask downloads |
| `NO_PROXY` | Comma-separated hosts that bypass the proxy |

`STOUT_PREFIX` must be an absolute path other than `/`. These variables apply to
a single invocation; persistent settings belong in `config.toml`.

### Corporate proxies and custom CAs

All HTTP clients used by stout share one configuration:

- Proxy environment variables are honoured for every request. A malformed
  proxy URL is a hard error rather than being ignored, so traffic never leaks
  around a proxy the operator believes is in use.
- `STOUT_CA_BUNDLE` points at a PEM bundle that is *added* to the normal trust
  roots; it does not disable certificate verification. `SSL_CERT_FILE` is used
  when `STOUT_CA_BUNDLE` is unset, matching curl/OpenSSL tooling.
- An unreadable bundle, a bundle with no PEM certificates, or an otherwise
  invalid value fails the command with an actionable error. Stout never falls
  back silently to the public roots.

```bash
export HTTPS_PROXY=http://proxy.example:3128
export NO_PROXY=localhost,127.0.0.1,.internal.example
export STOUT_CA_BUNDLE=/etc/pki/ca-trust/source/anchors/corp-ca.pem
stout install wget
```

---

## Precedence

For a setting available in more than one place, the later source wins:

1. Compiled-in defaults
2. `~/.stout/config.toml`
3. Environment variables
4. Command-line flags

---

## Viewing Current Configuration

```bash
stout config
```

Prints the resolved prefix, Cellar, stout directory, download cache, index URL,
config/state/index paths, platform details, and the active signature policy.

---

## Example Configurations

### Minimal

```toml
# An empty file (or no file at all) uses every default
```

### Private Index with Signatures Required

```toml
[index]
base_url = "https://packages.internal.company.com/stout-index"

[security]
require_signature = true
allow_unsigned = false
additional_trusted_keys = [
    "your-company-hex-public-key"
]
```

### Offline / Air-Gapped

```toml
[index]
base_url = "file:///mnt/usb/my-mirror"   # a `stout mirror create` bundle

[security]
require_signature = true
```

### Lower Concurrency on a Slow Link

```toml
[install]
parallel_downloads = 1
parallel_installs = 1
```

---

## Storage Layout

Stout keeps everything under `~/.stout/`:

```
~/.stout/
├── config.toml         # user configuration (optional, hand-edited)
├── index.db            # SQLite formula/cask index
├── manifest.json       # metadata for the last synced index
├── formulas/           # cached formula JSON documents
├── casks/              # cached cask JSON documents
├── downloads/          # cached bottles and cask artifacts
└── state/
    ├── installed.toml  # installed package tracking
    └── history.json    # operation history
```

Cache lifetime is controlled by `stout cleanup --prune <days>` (default: 120
days, matching Homebrew) or `stout cleanup --scrub` to remove everything.
