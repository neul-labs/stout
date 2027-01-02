# Homebrew compatibility

This page shows which `brew` commands work in stout, and where they behave differently.

- **Supported**: the common use works the same way. Not every option exists.
- **Differs**: the command exists, but something important is different.
- **Missing**: stout has no such command yet.

It describes the current `main` branch. For all options, see [Commands](commands.md) or run `stout <command> --help`. For Homebrew, see the [brew manual](https://docs.brew.sh/Manpage).

| Homebrew | stout | Status | Notes |
|---|---|---|---|
| `brew install` | `stout install` | Differs | Formula aliases such as `python` are not resolved ([#67](https://github.com/neul-labs/stout/issues/67)). Keg-only formulae are linked ([#77](https://github.com/neul-labs/stout/issues/77)). Local bottle files are not accepted ([#115](https://github.com/neul-labs/stout/issues/115)). |
| `brew uninstall` | `stout uninstall` | Differs | `--zap` removes only the app ([#47](https://github.com/neul-labs/stout/issues/47)). No `rm` or `remove` alias ([#99](https://github.com/neul-labs/stout/issues/99)). |
| `brew upgrade` | `stout upgrade` | Supported | Skips pinned formulae unless you name them. |
| `brew update` | `stout update` | Supported | Updates the stout index, not a Git clone of Homebrew. |
| `brew list` | `stout list` | Differs | `list <formula>` does not list the files of a keg ([#91](https://github.com/neul-labs/stout/issues/91)). No `ls` alias ([#99](https://github.com/neul-labs/stout/issues/99)). |
| `brew info` | `stout info` | Differs | Takes one name ([#83](https://github.com/neul-labs/stout/issues/83)) and has no `--json` ([#49](https://github.com/neul-labs/stout/issues/49)). |
| `brew search` | `stout search` | Differs | No `/regex/` queries ([#85](https://github.com/neul-labs/stout/issues/85)) and no `--desc` ([#84](https://github.com/neul-labs/stout/issues/84)). Shows 20 results per type unless you set `--limit` ([#86](https://github.com/neul-labs/stout/issues/86)). |
| `brew deps` | `stout deps` | Differs | Lists direct dependencies, while `brew deps` is recursive ([#114](https://github.com/neul-labs/stout/issues/114)). `--tree` shows the full tree. |
| `brew uses` | `stout uses` | Supported | `--installed` and `--recursive` work. |
| `brew leaves` | `stout leaves` | Supported | `--installed-on-request` and `--installed-as-dependency` work. |
| `brew outdated` | `stout outdated` | Differs | `--cask` orders some versions wrongly ([#46](https://github.com/neul-labs/stout/issues/46)). |
| `brew pin`, `brew unpin` | `stout pin`, `stout unpin` | Differs | Names that are not installed give a warning, not a non-zero exit code ([#74](https://github.com/neul-labs/stout/issues/74)). |
| `brew link`, `brew unlink` | `stout link`, `stout unlink` | Differs | Take one formula. `link --dry-run` does not list the files ([#90](https://github.com/neul-labs/stout/issues/90)). Keg-only formulae are not treated specially ([#77](https://github.com/neul-labs/stout/issues/77)). |
| `brew cleanup` | `stout cleanup` | Supported | `--prune`, `-s` and `-n` work. The default age is 120 days, as in Homebrew. |
| `brew autoremove` | `stout autoremove` | Supported | `-n` shows what would be removed. |
| `brew doctor` | `stout doctor` | Differs | Checks the stout installation and can repair it with `--fix`. It does not warn about a stale index ([#80](https://github.com/neul-labs/stout/issues/80)). |
| `brew tap` | `stout tap add`, `stout tap list` | Differs | `stout tap <name>` is not accepted ([#89](https://github.com/neul-labs/stout/issues/89)). |
| `brew untap` | `stout tap remove` | Differs | There is no `untap` command ([#89](https://github.com/neul-labs/stout/issues/89)). |
| `brew services` | `stout services` | Differs | Starts and stops services on macOS only ([#111](https://github.com/neul-labs/stout/issues/111)). No `--all` ([#92](https://github.com/neul-labs/stout/issues/92)) or `list --json` ([#93](https://github.com/neul-labs/stout/issues/93)). |
| `brew bundle` | `stout bundle` | Differs | Does not install `mas` ([#97](https://github.com/neul-labs/stout/issues/97)) or `vscode` ([#96](https://github.com/neul-labs/stout/issues/96)) entries. No `--global` ([#98](https://github.com/neul-labs/stout/issues/98)). |
| `brew --prefix` | — | Missing | [#132](https://github.com/neul-labs/stout/issues/132). In stout, `--prefix <path>` chooses the installation prefix, and `stout prefix` manages several prefixes. |
| `brew shellenv` | — | Missing | [#103](https://github.com/neul-labs/stout/issues/103) |
| `brew fetch` | — | Missing | [#113](https://github.com/neul-labs/stout/issues/113) |
| `brew desc` | — | Missing | [#101](https://github.com/neul-labs/stout/issues/101) |
| `brew home` | `stout home` | Differs | Opens one formula or cask at a time ([#106](https://github.com/neul-labs/stout/issues/106)). No `homepage` alias ([#99](https://github.com/neul-labs/stout/issues/99)). |

stout does not have the short command aliases of Homebrew, such as `ls`, `rm`, `up` and `dr` ([#99](https://github.com/neul-labs/stout/issues/99)).

Is a command you use missing here? [Search the open issues](https://github.com/neul-labs/stout/issues) or open a new one.
