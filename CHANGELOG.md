# Changelog

All notable changes to stout are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- `stout leaves`.
- `stout uninstall --ignore-dependencies`.
- `stout deps` accepts several formulae and `--union`.
- Tap formula support in `install`, `info` and `tap add`, with a Ruby formula parser in `stout-index`.
- `--overwrite` for linking, and detection of broken same-package symlinks.
- `--zap` warns that it does not yet remove preferences, caches or support files ([#42](https://github.com/neul-labs/stout/pull/42)).

### Changed
- `stout outdated <names>` exits 1 when a named formula is outdated, as in Homebrew.
- Better "did you mean" suggestions for misspelled names.
- `doctor` scanning and auto-fix are consolidated and also run during `upgrade`.
- `update` skips downloading the index when it is already up to date.
- Package history keeps the latest 100 entries per package and prunes older ones when a new event is recorded.
- `installed.toml` is a cache over the Cellar: it is reconciled against the kegs on disk on load, so kegs added or removed outside stout appear without `sync`, while pins and bottle hashes are preserved.
- Cask installs say which app needs administrator privileges and cache `sudo` for the session.
- Timestamps use `jiff` for UTC instead of 30-day-month arithmetic ([#43](https://github.com/neul-labs/stout/pull/43)).

### Fixed
- `stout bundle dump` and other commands no longer panic in debug builds on short flags that clash with global ones: `bundle dump`, `bundle install` and `bundle cleanup` drop `-f` for `--force` (`-f` stays `--file`), and `list --versions`, `cask list --versions` and `rollback --version` drop `-v` (`-v` stays `--verbose`). A test runs clap's `debug_assert` on the whole CLI ([#147](https://github.com/neul-labs/stout/issues/147)).
- Problems caused by running stout with `sudo`.
- `[cache]` `max_size`, `formula_ttl` and `download_ttl` are enforced: a trim at the start of `stout install` removes expired formula and download cache entries and trims the download cache to `max_size`, oldest files first (#151).
- `stout mirror create --from-brewfile <path>` reads the Brewfile's formula entries, and `PACKAGES` is optional when it is given.
- `upgrade` syncs state first to prevent drift, and no longer detects cask upgrades twice.
- `upgrade` and `reinstall` overwrite links and report conflicts.
- Service status is read correctly from `launchctl`.
- `cleanup` handles package and cask names with hyphens.
- Version ordering keeps pre-release numbers and no longer treats words as alpha/beta ([#48](https://github.com/neul-labs/stout/pull/48)).
- Cask DMGs with a software license agreement are detected from the image metadata instead of a mount timer: they fail fast when there is no terminal and prompt interactively when there is one.

## [0.2.2] - 2026-05-09

### Added
- Cask support across `install`, `uninstall` (`--cask`, `--formula`, `--zap`), `upgrade`, `outdated`, `list`, `info` and `sync`; the cask index is downloaded and merged during `update`. `stout cask` is deprecated in favour of the top-level commands.
- Homebrew integration: Cellar scanning, `import`, `sync` with a first-run import prompt, and Caskroom registration.
- `--HEAD` / `--fetch-HEAD` for `install`, `upgrade` and `reinstall`.
- `doctor` checks code signatures and dynamic library dependencies, and `--fix` reinstalls corrupted packages.
- Reverse dependencies in `info`, `uses` and `why`.
- `info` falls back to the Homebrew API for casks not in the stout index.
- `@@HOMEBREW_JAVA@@` placeholder support when relocating bottles.
- The index is updated automatically on a version mismatch.
- Releases publish to the Homebrew tap, npm and PyPI.

### Changed
- `reinstall` skips re-extraction when the bottle is unchanged.
- Minimum supported Rust version is 1.85.

### Fixed
- Pinned packages during `upgrade` and `sync`, and Homebrew revision suffixes in version comparison.
- Symlink handling in Cellar scans, extraction and cask scans; stale same-package symlinks on upgrade.
- `install` reinstalls packages with stale state but missing Cellar entries, and records runtime dependencies.
- `uninstall` stops launchd services first and checks dependents from the database and Cellar.
- `reinstall` relocates bottles after extraction.
- Versioned packages in the ghcr.io scope.
- Cask artifact download cache is cleaned; `hdiutil` licence prompts are shown.

## [0.2.0] - 2026-02-12

### Added
- First tagged release: a fast, Rust-based drop-in replacement for the Homebrew CLI with a pre-computed, signed (Ed25519) package index, offline mirrors, multi-prefix environments and `stout audit` vulnerability scanning.

[Unreleased]: https://github.com/neul-labs/stout/compare/v0.2.2...HEAD
[0.2.2]: https://github.com/neul-labs/stout/compare/v0.2.0...v0.2.2
[0.2.0]: https://github.com/neul-labs/stout/releases/tag/v0.2.0
