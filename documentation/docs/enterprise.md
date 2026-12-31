# Enterprise Features

Stout includes features designed for enterprise environments.

---

## Private Index Hosting

Host your own package index for internal packages or to control available software.

### Setup

1. **Fork the stout-index repository**

   ```bash
   git clone https://github.com/neul-labs/stout-index.git
   cd stout-index
   ```

2. **Add your formulas**

   Add formula JSON files to the index.

3. **Sign the index**

   Generate a signing key and sign the index:

   ```bash
   # Generate key pair
   openssl genpkey -algorithm ED25519 -out signing-key.pem

   # Sign the index
   ./scripts/sign-index.py --key signing-key.pem
   ```

4. **Host the index**

   Options:
   - GitHub (public or private repository)
   - S3 bucket
   - Any static file server (nginx, Apache)
   - Internal package registry

5. **Configure clients**

   ```toml
   [index]
   base_url = "https://packages.internal.company.com/stout-index"

   [security]
   additional_trusted_keys = ["your-hex-encoded-ed25519-public-key"]
   ```

### Self-Signed Index

For internal use, you can generate and trust your own signing keys:

```bash
# Generate key pair
openssl genpkey -algorithm ED25519 -out private.pem
openssl pkey -in private.pem -pubout -out public.pem

# Get hex-encoded public key for config
openssl pkey -in private.pem -pubout -outform DER | tail -c 32 | xxd -p -c 32
```

Add to client configuration:

```toml
[security]
additional_trusted_keys = ["hex-encoded-public-key-here"]
```

---

## Multi-Prefix Environments

Isolate package installations per project or team.

### Create a Prefix

```bash
stout prefix create ~/projects/webapp/.stout
```

### Install to Prefix

```bash
stout --prefix=~/projects/webapp/.stout install node@20 python@3.11
```

### Set Default Prefix

```bash
stout prefix default ~/projects/webapp/.stout
```

### List Prefixes

```bash
stout prefix list
```

### Environment Variable

You can also set the default prefix via environment variable:

```bash
export STOUT_PREFIX=~/projects/myapp/.stout
stout install node@20  # Installs to custom prefix
```

### Use Cases

- **Project isolation:** Each project has its own dependencies
- **Team environments:** Shared dependencies for a team
- **Version testing:** Test different versions side-by-side
- **Reproducible builds:** Lock down exact package versions

---

## Air-Gapped Deployments

Run Stout in environments without internet access.

### Create a Mirror

On a connected machine:

```bash
stout mirror create ./mirror jq curl wget git python@3.11 node@20
```

This downloads:
- Package index
- All specified packages and their dependencies
- Checksums and signatures

### Transfer to Air-Gapped Environment

Copy the mirror directory to the isolated environment:

```bash
# USB drive, sneakernet, etc.
cp -r ./mirror /mnt/usb/stout-mirror
```

### Serve Locally

On the air-gapped machine:

```bash
stout mirror serve /mnt/usb/stout-mirror --port 9000
```

### Configure Clients

```toml
[index]
base_url = "http://localhost:9000"
```

`file://` URLs are not supported yet (index fetches go through `reqwest`,
which only accepts HTTP and HTTPS), so an offline machine must serve the
mirror over localhost HTTP as above. With `require_signature = true` and
`allow_unsigned = false`, a non-HTTPS `base_url` is rejected, so a localhost
HTTP mirror currently needs `allow_unsigned = true` (or HTTPS).

### Verify Mirror Integrity

```bash
stout mirror verify /mnt/usb/stout-mirror
```

---

## CI/CD Integration

### Lock Files

Create reproducible builds with lock files:

```bash
# Generate lock file
stout lock generate

# Install from lock file
stout lock install
```

Lock files include:
- Exact package versions
- SHA256 checksums
- Dependency tree

### Brewfile Support

Use existing Brewfiles:

```bash
stout bundle install
stout bundle check
```

### CI Configuration Examples

**GitHub Actions:**

```yaml
- name: Install dependencies
  run: |
    curl -fsSL https://raw.githubusercontent.com/neul-labs/stout/main/install.sh | bash
    stout bundle install
```

**GitLab CI:**

```yaml
before_script:
  - curl -fsSL https://raw.githubusercontent.com/neul-labs/stout/main/install.sh | bash
  - stout bundle install
```

### Caching

Cache the stout directory for faster CI:

```yaml
# GitHub Actions
- uses: actions/cache@v3
  with:
    path: |
      ~/.stout/downloads
      ~/.stout/formulas
    key: stout-${{ hashFiles('Brewfile.lock') }}
```

### Quiet Mode for CI

```bash
stout --quiet bundle install
```

Output is controlled per invocation with `--quiet` / `--verbose`; there is
no configuration file equivalent.

---

## Planned: Audit Logging

stout does not yet write an audit log. An opt-in JSON-lines audit log of
install, upgrade, uninstall and rollback operations is planned — see
[issue #55](https://github.com/neul-labs/stout/issues/55). Today,
`stout history` records installed package versions over time.

---

## Deployment Strategies

### Centralized Management

1. Host a private index
2. Distribute configuration via configuration management (Ansible, Puppet, Chef)
3. Pin versions with lock files (`stout lock`)
4. Verify installs in CI with `stout doctor` and `stout audit`

### Decentralized with Standards

1. Provide a base configuration template
2. Allow project-specific prefixes
3. Require lock files for production

---

## Support

For enterprise support inquiries:

- Email: enterprise@neullabs.com
- Documentation: <https://docs.neullabs.com/stout/enterprise/>

---

## Lockfiles and Reproducible Rollouts

`stout lock` produces a `stout.lock` file that pins every package — including
transitive dependencies — to an exact version and SHA256 checksum. The
`stout-bundle` crate parses this file and `stout lock install` replays it
deterministically.

A typical CI shape for fleet-wide rollouts:

```bash
# Once, on a maintainer's machine — commit Brewfile + stout.lock together
stout bundle dump          # writes ./Brewfile
stout lock generate        # writes ./stout.lock
git add Brewfile stout.lock && git commit -m "Pin dev environment"
```

```bash
# In CI / on every workstation
stout update                  # refresh the index (no version drift; lock pins versions)
stout lock install            # install the exact pinned set
stout doctor                  # validate the install before declaring success
```

Lock files are forward-compatible: an old `stout.lock` will still install on
a newer stout binary as long as the pinned bottles remain available in the
index (or a mirror). For long-lived rollouts, mirror the bottles alongside
the lockfile so availability never depends on upstream Homebrew.

---

## Rolling Out via Configuration Management

For Ansible-style fleets, ship the binary and a templated `config.toml`:

```yaml
- name: Install stout
  ansible.builtin.shell: |
    curl -fsSL https://raw.githubusercontent.com/neul-labs/stout/main/install.sh | bash
  environment:
    STOUT_VERSION: "v0.3.0"
    STOUT_INSTALL_DIR: "/usr/local/bin"
    STOUT_NO_MODIFY_PATH: "1"

- name: Drop per-user config
  ansible.builtin.template:
    src: stout-config.toml.j2
    dest: "{{ ansible_env.HOME }}/.stout/config.toml"
    mode: "0644"
```

There is no system-wide config path: stout always reads
`~/.stout/config.toml`, so a fleet policy is deployed into each user's home
directory (or provisioned by a login script) rather than pointed at with an
environment variable.
