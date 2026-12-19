# Casks (Applications)

Casks allow you to install macOS applications and Linux desktop apps.

---

## What are Casks?

Casks extend Stout to install:

- **macOS:** DMG, PKG, and ZIP application bundles
- **Linux:** AppImage, Flatpak, and other desktop applications

Unlike formulas (command-line tools), casks install GUI applications.

---

## Basic Usage

### Search for Applications

```bash
stout search --cask firefox
```

### Install an Application

```bash
stout install --cask firefox
```

### List Installed Applications

```bash
stout list --cask
```

### Get Application Info

```bash
stout info --cask visual-studio-code
```

---

## Managing Applications

### Uninstall

Remove an application:

```bash
stout uninstall --cask firefox
```

### Uninstall with Zap

```bash
stout uninstall --cask --zap firefox
```

!!! warning
    `--zap` is accepted but not fully implemented yet. It removes the
    application only; preferences, caches and support files are left in place,
    and stout prints a warning saying so.

If stout has no install metadata for a cask (for example one installed by
Homebrew), uninstall derives artifact paths from the cask definition.

Uninstall also honors the cask's `uninstall` stanza, which is how PKG-based
casks such as `microsoft-teams` are removed:

- `delete` / `trash` / `rmdir` paths are removed (paths inside `/Library` or
  otherwise root-owned are removed through `sudo rm` when needed),
- `pkgutil` receipts are forgotten with `sudo pkgutil --forget` (the receipts
  created by a PKG install are also recorded at install time),
- `launchctl` services are unloaded and `quit` applications are asked to quit
  first.

`script` and `signal` directives are never executed; they are reported instead.
Paths using globs (`*`, `?`, `[`) or Ruby interpolation stout cannot resolve are
reported and left in place.

Any path that is deliberately left alone is printed as a warning, and stout
exits non-zero when an uninstall could not remove anything at all.

### Check for Updates

```bash
stout outdated --cask
```

### Upgrade Applications

Upgrade a specific application:

```bash
stout upgrade --cask firefox
```

Upgrade all applications:

```bash
stout upgrade --cask
```

---

## macOS Version Requirements

Casks that declare a `depends_on macos:` minimum, exact version set, or
comparison are refused when the running macOS version does not satisfy it. The
check runs before the artifact is downloaded, so nothing is cached for an
incompatible system.

---

## Installation Locations

### macOS

- **Applications:** `/Applications` or `~/Applications`
- **Binaries:** Symlinked to `/opt/homebrew/bin`

### Linux

- **AppImages:** `~/.local/share/appimages`
- **Binaries:** Symlinked to `~/.local/bin`

---

## Common Casks

### Browsers

```bash
stout install --cask firefox
stout install --cask google-chrome
stout install --cask brave-browser
```

### Development Tools

```bash
stout install --cask visual-studio-code
stout install --cask iterm2
stout install --cask docker
stout install --cask postman
```

### Productivity

```bash
stout install --cask slack
stout install --cask notion
stout install --cask 1password
```

### Media

```bash
stout install --cask vlc
stout install --cask spotify
stout install --cask obs
```

---

## Cask Options

### Force Reinstall

```bash
stout install --cask --force firefox
```

---

## Casks in Brewfiles

Include casks in your Brewfile:

```ruby
# Brewfile

# Formulas (CLI tools)
brew "git"
brew "node"

# Casks (Applications)
cask "firefox"
cask "visual-studio-code"
cask "docker"
```

Install everything:

```bash
stout bundle install
```

---

## Troubleshooting

### Application won't open (macOS)

If macOS blocks the application:

1. Open System Preferences > Security & Privacy
2. Click "Open Anyway" for the blocked application

Or remove quarantine attribute:

```bash
xattr -d com.apple.quarantine /Applications/SomeApp.app
```

### Application not found after install

Check if the cask includes a binary:

```bash
stout info --cask some-app
```

If it doesn't add to PATH, launch from Applications folder.

### Cask conflicts with existing installation

Uninstall the existing version first, or use `--force`:

```bash
stout install --cask --force some-app
```

---

## Linux Cask Handling

On Linux the cask abstraction wraps three different distribution formats:

| Format | Install target | Detection |
|--------|----------------|-----------|
| AppImage | `~/.local/share/appimages/<app>.AppImage` (chmod +x, symlinked into `~/.local/bin`) | `.AppImage` artefact in the cask manifest |
| Flatpak | Delegated to the host `flatpak` CLI under the user installation | `flatpak` provider declared in the manifest |
| Tarball/zip | Extracted into `~/.local/share/<app>/`, binaries symlinked into `~/.local/bin` | Default fallback |

The same `--cask` flag is used regardless of which underlying format the
package uses — stout picks the right backend based on the manifest.

---

## Quarantine and Code Signing (macOS)

When stout installs a cask on macOS it preserves whatever code signature the
upstream artefact carries and applies an `xattr` quarantine flag identical
to what a browser download would attach. This means Gatekeeper still runs
the first time you launch the app.

`stout doctor` includes a Mach-O signature check that walks every binary
under the Cellar and Caskroom and surfaces anything missing or invalid.
Pair it with `stout doctor --fix` to re-sign or reinstall affected packages
in one pass.
