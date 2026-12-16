# Enterprise Features

Stout includes features designed for enterprise environments.

---

## Private Index Hosting

Host your own package index for internal packages or to control available software.

### Setup

Publish a compatible stout index on an HTTPS endpoint your clients can reach, then configure its base URL in `~/.stout/config.toml`:

```toml
[index]
base_url = "https://packages.internal.company.com/stout-index"
```

### Self-Signed Index

For an internally signed index, distribute the raw Ed25519 public key encoded
as hex and add it to the client configuration:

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
- **Package inventory:** Record versions from an installed environment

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
stout mirror serve /mnt/usb/stout-mirror --port 9000 --bind 127.0.0.1
```

### Configure Clients

The mirror's local HTTP server is not a drop-in remote index URL under the client's standard HTTPS policy. Verify the client deployment path, platform, and package set before relying on offline installations.

### Verify Mirror Integrity

```bash
stout mirror verify /mnt/usb/stout-mirror
```

---

## CI/CD Integration

### Lock Files

Record and inspect installed package versions and revisions:

```bash
stout lock generate
stout lock show
```

The generator does not populate artifact URLs, checksums, or a dependency tree. `stout lock install` lists packages without installing them.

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
    path: ~/.stout/cache
    key: stout-${{ hashFiles('Brewfile') }}
```

### Quiet Mode for CI

```bash
stout --quiet bundle install
```

---

## Audit Logging

Stout does not emit a centralized package-operation audit log. Structured operation logs are tracked in [issue #55](https://github.com/neul-labs/stout/issues/55).

`stout audit` checks for known package vulnerabilities; it is not an operation log.

---

## Approved Package Lists

Stout does not enforce package allowlists or denylists through a `[policy]` config table. Curate the index exposed to users and use separate deployment controls where enforcement is required.

---

## Deployment Strategies

### Centralized Management

1. Host private index
2. Distribute configuration via configuration management (Ansible, Puppet, Chef)
3. Curate packages in the hosted index
4. Run vulnerability checks with `stout audit`

### Decentralized with Standards

1. Provide base configuration template
2. Allow project-specific prefixes
3. Record installed versions for production audits
4. Audit via CI/CD pipelines

---

## Support

For enterprise support inquiries:

- Email: enterprise@neullabs.com
- Documentation: <https://docs.neullabs.com/stout/enterprise/>

---

## Lockfiles and Reproducible Rollouts

`stout lock generate` writes installed package versions and revisions to `stout.lock`.
It does not populate artifact URLs or checksums. `stout lock install` only lists packages; it does not install them or enforce those versions.

A typical CI shape for fleet-wide rollouts:

```bash
# On a maintainer's machine: commit the Brewfile and version snapshot
stout bundle dump --stdout > Brewfile
stout lock generate
git add Brewfile stout.lock && git commit -m "Record dev environment"
```

```bash
# In CI / on every workstation
stout update                  # refresh the index
stout bundle install          # install packages listed in the Brewfile
stout bundle check            # check that the listed packages are installed
```

Use the committed lockfile to compare installed versions. If a rollout requires exact versions, verify them separately on the target platform; the Brewfile workflow above does not enforce the lockfile.

---

## Policy Enforcement Surface

See [Approved Package Lists](#approved-package-lists) for the boundary between index curation and enforcement.

---

## Centralised Audit Logging

See [Audit Logging](#audit-logging) for the difference between vulnerability checks and operation logging.

---

## Rolling Out via Configuration Management

For Ansible-style fleets, ship the binary and a templated `config.toml`:

```yaml
- name: Install stout
  ansible.builtin.shell: |
    curl -fsSL https://raw.githubusercontent.com/neul-labs/stout/main/install.sh | bash
  environment:
    STOUT_INSTALL_DIR: "/usr/local/bin"
    STOUT_NO_MODIFY_PATH: "1"

- name: Drop org config
  ansible.builtin.template:
    src: stout-config.toml.j2
    dest: "{{ stout_user_home }}/.stout/config.toml"
    mode: "0644"

```

Distribute the config template to the user’s stout configuration path (`~/.stout/config.toml`), or manage it through your normal fleet tooling.
