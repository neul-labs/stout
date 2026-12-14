# AGENTS.md

Notes for coding agents (and humans) working on stout, a Homebrew-compatible package manager CLI written in Rust.

## Commands

These match `.github/workflows/ci.yml`, which sets `RUSTFLAGS=-Dwarnings`, so warnings fail CI.

```sh
cargo fmt --all -- --check                 # format check
cargo clippy --all-targets --all-features  # lint (run with RUSTFLAGS=-Dwarnings to match CI)
cargo build --release                      # build
cargo test --all                           # all tests
cargo test -p stout-state                  # one crate
```

Minimum Rust version: 1.85 (`rust-version` in `Cargo.toml`). Edition 2021.

## Layout

- `src/main.rs`: entry point; dispatches to one module per subcommand.
- `src/cli/`: one file per subcommand (`install.rs`, `search.rs`, `mirror.rs`, ...). `src/cli/mod.rs` defines the clap `Cli` and `Command` enum.
- `src/output.rs`: shared terminal styling helpers.
- `crates/`: workspace libraries
  - `stout-index`: reads and syncs the pre-built SQLite package index (from the `stout-index` repo)
  - `stout-resolve`: dependency graph and install plans
  - `stout-fetch`: downloads, cache and checksum verification
  - `stout-install`: bottle extraction, Cellar layout, linking, building from source
  - `stout-state`: config, paths, installed-package state, history, lockfiles, taps
  - `stout-cask`: cask (application) install and uninstall; `macos.rs` and `linux.rs` are platform-gated
  - `stout-bundle`: Brewfile parsing and snapshots
  - `stout-audit`: vulnerability audit against the index
  - `stout-mirror`: offline mirror create, serve and verify
- Tests live in each crate's `src/tests.rs` or in `#[cfg(test)]` modules next to the code.
- `docs/`: Markdown docs (`USAGE.md`, `ARCHITECTURE.md`, ...). `documentation/`: the mkdocs site.
- `packaging/`: npm, PyPI, gem, deb, rpm, AUR, Nix and Homebrew packaging. `completions/`: shell completions.

## Conventions

- Errors: library crates define an `Error` type in `error.rs` (via `thiserror`); the binary uses `anyhow::Result`.
- User-facing errors and warnings go to stderr; normal output goes to stdout.
- Logging uses `tracing`; set `RUST_LOG=stout=debug` to see debug logs.
- Timestamps: use `jiff` (see `timestamp_to_iso` in `crates/stout-install/src/cellar.rs`), not hand-written date math.
- Keep GitHub Actions pinned by commit SHA, as in the existing workflows.
- Add tests for behaviour changes. New tests should not need network access or a real Homebrew install.

## Do not touch

- `README.md` benchmark and performance claims. Do not add or change speed figures without a reproducible benchmark.
- `.github/workflows/release.yml` and `scripts/publish.sh` / `scripts/release.sh` unless the issue is about releases; they publish to registries with maintainer secrets.
- `Cargo.lock` beyond what your change needs.

## Picking work

- Look for issues labelled [`agent-ready`](https://github.com/neul-labs/stout/issues?q=is%3Aissue+is%3Aopen+label%3Aagent-ready): they name the files involved and list "Done when" criteria.
- All open work is on the roadmap board: https://github.com/orgs/neul-labs/projects/1
- Comment on the issue to claim it, keep the PR to one issue, and link it with `Fixes #N`.
- See `CONTRIBUTING.md` for the PR flow.
