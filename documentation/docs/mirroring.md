# Offline & Mirroring

Deploy Stout in air-gapped and offline environments.

---

## Overview

Stout's mirroring feature allows you to:

- Create offline copies of packages
- Serve packages on local networks
- Deploy in air-gapped environments
- Reduce external bandwidth usage

---

## Creating a Mirror

### Basic Mirror

Create a mirror with specific packages:

```bash
stout mirror create ./my-mirror jq curl wget
```

This downloads:
- The package index
- Specified packages
- All dependencies
- Checksums and signatures

### Include Dependencies

Dependencies are automatically included:

```bash
stout mirror create ./mirror python@3.11
# Includes: python@3.11, openssl, readline, sqlite, xz, etc.
```

### From a Brewfile

Create a mirror from the `brew` entries in a Brewfile (the file `brew bundle` uses):

```bash
stout mirror create ./mirror --from-brewfile ./Brewfile
```

`PACKAGES` is optional when `--from-brewfile` is given, and the Brewfile's formulas join any you list on the command line. `cask` entries are read but not mirrored — mirrors do not carry casks yet — and stout warns when a Brewfile contains casks.

### Large Mirror

Create a comprehensive development mirror:

```bash
stout mirror create ./dev-mirror \
    git \
    python@3.11 \
    node@20 \
    rust \
    go \
    jq \
    curl \
    wget \
    vim \
    neovim
```

---

## Mirror Contents

A mirror is a self-describing directory. See [How the Mirror is Laid
Out](#how-the-mirror-is-laid-out) for the exact layout written by
`stout mirror create`.

---

## Serving a Mirror

### Built-in HTTP Server

Serve the mirror over HTTP:

```bash
stout mirror serve ./my-mirror --port 9000
```

Access at `http://localhost:9000`

### Custom Host Binding

```bash
stout mirror serve ./my-mirror --bind 0.0.0.0 --port 9000
```

### Behind a Reverse Proxy

For production, use nginx or similar:

```nginx
server {
    listen 443 ssl;
    server_name packages.internal.company.com;

    location / {
        root /var/www/stout-mirror;
        autoindex on;
    }
}
```

---

## Using a Mirror

Point the index at the mirror in `~/.stout/config.toml` (there is no
`--mirror` command-line flag):

```toml
[index]
base_url = "http://localhost:9000"
```

### Fully Offline Clients

`file://` URLs are not supported yet: index fetches go through `reqwest`,
which only accepts HTTP and HTTPS. For an offline machine, copy a mirror to
disk and serve it on localhost with `stout mirror serve` (or any static HTTP
server):

```bash
stout mirror serve /mnt/usb/stout-mirror --port 9000 --bind 127.0.0.1
```

```toml
[index]
base_url = "http://localhost:9000"
```

With the recommended `require_signature = true` and `allow_unsigned = false`,
a non-HTTPS `base_url` is rejected, so a localhost HTTP mirror currently needs
`allow_unsigned = true` (unless you serve the mirror over HTTPS):

```toml
[security]
allow_unsigned = true
```

---

## Mirror Management

### View Mirror Info

```bash
stout mirror info ./my-mirror
```

Output:
```
Mirror Information

  Version: 1.0
  Created: 2024-01-15T10:30:00Z
  stout version: 0.3.0

  Formulas: 45
  Casks: 0
  Linux apps: 0

  Platforms: ["arm64_sonoma", "x86_64_sonoma"]
  Total size: 1.2 GiB
```

Pass `--json` to print the full `manifest.json` instead of the summary;
package names are the keys of `formulas.packages`.

### Verify Mirror Integrity

```bash
stout mirror verify ./my-mirror
```

Checks:
- `manifest.json` is present and parses
- Every bottle listed in the manifest is present
- Each bottle's SHA256 matches the manifest

### Update Mirror

`stout mirror update` only reports stale versions — it cannot add a
package that is not already in the mirror (it fails with
`Package … not found in mirror`). To add a package, rebuild the mirror
with `mirror create`, listing the new package together with the
existing ones. See [Refreshing a Mirror](#refreshing-a-mirror).

---

## Air-Gapped Workflow

### 1. Create Mirror (Connected Machine)

```bash
stout mirror create ./transfer-mirror python@3.11 node@20
```

### 2. Transfer to Air-Gapped Environment

```bash
# Copy to USB drive
cp -r ./transfer-mirror /mnt/usb/

# Or create archive
tar -czf stout-mirror.tar.gz ./transfer-mirror
```

### 3. Deploy on Air-Gapped Machine

```bash
# Extract if archived
tar -xzf stout-mirror.tar.gz

# Serve locally
stout mirror serve ./transfer-mirror --port 9000 &

# Configure stout
cat > ~/.stout/config.toml << EOF
[index]
base_url = "http://localhost:9000"
EOF
```

### 4. Install Packages

```bash
stout install python@3.11 node@20
```

---

## CI/CD with Mirrors

### Self-Hosted Mirror for Build Servers

1. **Create mirror on a scheduled job:**

   ```bash
   # Weekly job to update mirror
   stout mirror create /var/www/stout-mirror \
       $(cat /etc/stout/approved-packages.txt)
   ```

2. **Configure build agents:**

   ```toml
   [index]
   base_url = "http://build-mirror.internal:9000"
   ```

3. **Faster, reproducible builds:**

   - No external network calls
   - Consistent package versions
   - Reduced bandwidth

---

## Bandwidth Optimization

### Mirror Specific Architectures

Only mirror what you need:

```bash
stout mirror create ./mirror --platforms arm64_sonoma --platforms x86_64_sonoma \
    python@3.11
```

### Exclude Development Dependencies

Skip dependency resolution:

```bash
stout mirror create ./mirror --no-deps production-package
```

---

## Troubleshooting

### Mirror Verification Failed

```bash
$ stout mirror verify ./my-mirror
Verifying mirror at ./my-mirror

  Checking manifest.json... ✓

! 2 files verified, 1 errors

Error: Mirror verification failed with 1 errors
```

Pass `-v` to see which bottle failed:

```bash
$ stout mirror verify ./my-mirror -v
...
  Checking jq/arm64_sonoma bottle... ✗ expected 3f1..., got 9a2...
```

Re-download the affected package. `stout mirror update` only reports
stale versions — it does not re-download bottles or rewrite the
manifest — so rebuild the mirror into a fresh directory and verify it
before switching over. Rebuild with the mirror's full package list
(`stout mirror info ./my-mirror --json` lists them under the keys of
`formulas.packages`), not just the affected one, otherwise the swap
replaces the whole mirror with a single-package mirror:

```bash
stout mirror create ./my-mirror-fixed [packages...]
stout mirror verify ./my-mirror-fixed

# Switch over only after verify passes
mv ./my-mirror ./my-mirror.old && mv ./my-mirror-fixed ./my-mirror
```

### Package Not Found in Mirror

```bash
$ stout install missing-package
Error: Package 'missing-package' not found in mirror
```

Add the package to the mirror on a connected machine and re-transfer.

### Signature Expired

Signatures cover the index files, so a stale mirror needs new index
files: rebuild the mirror on a connected machine, verify it, and swap it
into place:

```bash
stout mirror create ./my-mirror-new [packages...]
stout mirror verify ./my-mirror-new
mv ./my-mirror ./my-mirror.old && mv ./my-mirror-new ./my-mirror
```

---

## How the Mirror is Laid Out

The `stout-mirror` crate produces a self-describing directory. Every
`stout mirror create` writes the same shape regardless of size:

```
my-mirror/
├── manifest.json                    # mirror metadata and SHA256 checksums
├── formulas/
│   ├── index.db.zst                 # filtered formula index the client syncs
│   ├── data/<a-z>/<package>.json.zst  # recorded in manifest, not written yet
│   └── bottles/
│       └── <name>-<ver>.<platform>.bottle.tar.gz
├── casks/
│   ├── data/
│   └── artifacts/
└── linux-apps/
    ├── data/
    └── artifacts/
```

`formulas/index.db.zst` is the file the client fetches when syncing the
index from `[index] base_url`. Only the index and bottles are written today;
the manifest records a `json_path` for each package, but `mirror create`
does not write the `.json.zst` files yet. `mirror create` also creates empty `casks/{data,artifacts}` and
`linux-apps/{data,artifacts}` directories; cask and Linux-app artifacts
are not downloaded yet (only formula bottles are).

`stout mirror serve` simply exposes this tree over HTTP without any
rewriting, which is why nginx, S3 website hosting, or any plain static
file server works as a drop-in replacement once the directory is staged.

---

## Refreshing a Mirror

`stout mirror update` checks an existing mirror against the local index
and reports which packages have a newer version or revision. It does
**not** yet download new bottles or rewrite `manifest.json` (tracked in
[#32](https://github.com/neul-labs/stout/issues/32)), so the way to
bring a mirror up to date is to re-create it and verify before
switching over:

```bash
stout mirror create ./mirror-2026-07 [packages...]
stout mirror verify ./mirror-2026-07
```

Use `--dry-run` to preview which packages are stale without changing
anything:

```bash
stout mirror update ./mirror-2026-06 --dry-run
```

By default every package in the manifest is checked; pass package names
to check a subset. `--from-brewfile` is accepted by `mirror update` but not
wired up yet.
Remove superseded versions from a rebuilt mirror with
`stout mirror prune` (`--keep` controls how many versions to retain).

Pair this with a cron job (or scheduled GitHub Action) to rebuild,
verify and swap in the mirror on a schedule.

---

## Verification Walkthrough

`stout mirror verify` checks that the mirror is internally consistent
with its manifest:

1. Confirm `manifest.json` is present and parses.
2. For every package in the manifest, confirm each listed bottle:
    - is present at the expected path,
    - has a SHA256 matching the value recorded in `manifest.json`.

It does **not** check signatures (signatures cover the upstream index
files, not the bottles) or file sizes. Pass package names to verify a
subset instead of everything.

Any failure exits non-zero; pass `-v` to see each affected file.
This is the right place to gate a deployment: if `stout mirror verify`
fails, do not flip the load balancer.

---

## Mirroring via Static Hosting (S3, GCS, B2)

Because the mirror directory is purely static, you can publish it to object
storage and front it with a CDN:

```bash
# Build locally
stout mirror create ./mirror $(cat approved-packages.txt)
stout mirror verify ./mirror

# Sync to S3 with content-type hints
aws s3 sync ./mirror s3://my-stout-mirror/ \
    --delete \
    --content-type-by-extension \
    --metadata-directive REPLACE
```

Then point clients at the CDN edge:

```toml
[index]
base_url = "https://stout-mirror.cdn.example.com"
```

Because every file in the mirror is signed or checksummed, hosting it on
untrusted infrastructure is safe — tampering will surface as a verification
failure on the client.
