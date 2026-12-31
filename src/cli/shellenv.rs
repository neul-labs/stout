//! Shellenv command - print the shell code that puts stout's prefix on PATH
//!
//! Like `brew shellenv`: meant to be evaluated by the shell,
//! `eval "$(stout shellenv)"` for bash and zsh, `stout shellenv fish | source`
//! for fish. Only shell code goes to stdout.

use anyhow::{bail, Result};
use clap::Args as ClapArgs;
use std::path::Path;
use stout_state::Paths;

#[derive(ClapArgs)]
pub struct Args {
    /// Shell to print the setup for: bash, zsh or fish (default: from $SHELL)
    pub shell: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shell {
    Bash,
    Zsh,
    Fish,
}

/// The shell named by `arg`, or the one in `$SHELL` when no argument is given.
fn detect_shell(arg: Option<&str>) -> Result<Shell> {
    let named = match arg {
        Some(name) if !name.trim().is_empty() => name.trim().to_string(),
        _ => std::env::var("SHELL").unwrap_or_default(),
    };
    // $SHELL is a path such as /bin/zsh, the argument may be either.
    let name = Path::new(&named)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match name.as_str() {
        "bash" => Ok(Shell::Bash),
        "zsh" => Ok(Shell::Zsh),
        "fish" => Ok(Shell::Fish),
        _ => bail!("unsupported shell '{named}': pass bash, zsh or fish"),
    }
}

/// The shell code for `shell` with stout installed under `prefix`.
fn shellenv(shell: Shell, prefix: &Path) -> String {
    let prefix = prefix.display();
    match shell {
        Shell::Bash | Shell::Zsh => format!(
            "export HOMEBREW_PREFIX=\"{prefix}\"\n\
             export HOMEBREW_CELLAR=\"{prefix}/Cellar\"\n\
             export HOMEBREW_REPOSITORY=\"{prefix}\"\n\
             case \":$PATH:\" in\n\
             \x20 *\":{prefix}/bin:\"*) ;;\n\
             \x20 *) export PATH=\"{prefix}/bin:{prefix}/sbin${{PATH+:$PATH}}\" ;;\n\
             esac\n\
             export MANPATH=\"{prefix}/share/man${{MANPATH+:$MANPATH}}:\"\n\
             export INFOPATH=\"{prefix}/share/info:${{INFOPATH:-}}\"\n"
        ),
        Shell::Fish => format!(
            "set -gx HOMEBREW_PREFIX \"{prefix}\"\n\
             set -gx HOMEBREW_CELLAR \"{prefix}/Cellar\"\n\
             set -gx HOMEBREW_REPOSITORY \"{prefix}\"\n\
             if not contains -- \"{prefix}/bin\" $PATH\n\
             \x20 set -gx PATH \"{prefix}/bin\" \"{prefix}/sbin\" $PATH\n\
             end\n\
             set -gx MANPATH \"{prefix}/share/man\" $MANPATH\n\
             set -gx INFOPATH \"{prefix}/share/info\" $INFOPATH\n"
        ),
    }
}

pub async fn run(args: Args) -> Result<()> {
    let shell = detect_shell(args.shell.as_deref())?;
    let paths = Paths::default();
    // --prefix sets STOUT_PREFIX before dispatch; honour it the way `stout prefix` does.
    let prefix = std::env::var("STOUT_PREFIX")
        .map(std::path::PathBuf::from)
        .unwrap_or(paths.prefix);
    print!("{}", shellenv(shell, &prefix));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn bash_output_exports_the_prefix_and_guards_path() {
        let out = shellenv(Shell::Bash, &PathBuf::from("/opt/homebrew"));
        assert_eq!(
            out,
            "export HOMEBREW_PREFIX=\"/opt/homebrew\"\n\
             export HOMEBREW_CELLAR=\"/opt/homebrew/Cellar\"\n\
             export HOMEBREW_REPOSITORY=\"/opt/homebrew\"\n\
             case \":$PATH:\" in\n\
             \x20 *\":/opt/homebrew/bin:\"*) ;;\n\
             \x20 *) export PATH=\"/opt/homebrew/bin:/opt/homebrew/sbin${PATH+:$PATH}\" ;;\n\
             esac\n\
             export MANPATH=\"/opt/homebrew/share/man${MANPATH+:$MANPATH}:\"\n\
             export INFOPATH=\"/opt/homebrew/share/info:${INFOPATH:-}\"\n"
        );
    }

    #[test]
    fn zsh_gets_the_same_sh_syntax_as_bash() {
        let bash = shellenv(Shell::Bash, &PathBuf::from("/home/linuxbrew/.linuxbrew"));
        let zsh = shellenv(Shell::Zsh, &PathBuf::from("/home/linuxbrew/.linuxbrew"));
        assert_eq!(bash, zsh);
        assert!(zsh.contains("export HOMEBREW_PREFIX=\"/home/linuxbrew/.linuxbrew\""));
    }

    #[test]
    fn fish_output_uses_set_gx_and_contains_guard() {
        let out = shellenv(Shell::Fish, &PathBuf::from("/opt/homebrew"));
        assert_eq!(
            out,
            "set -gx HOMEBREW_PREFIX \"/opt/homebrew\"\n\
             set -gx HOMEBREW_CELLAR \"/opt/homebrew/Cellar\"\n\
             set -gx HOMEBREW_REPOSITORY \"/opt/homebrew\"\n\
             if not contains -- \"/opt/homebrew/bin\" $PATH\n\
             \x20 set -gx PATH \"/opt/homebrew/bin\" \"/opt/homebrew/sbin\" $PATH\n\
             end\n\
             set -gx MANPATH \"/opt/homebrew/share/man\" $MANPATH\n\
             set -gx INFOPATH \"/opt/homebrew/share/info\" $INFOPATH\n"
        );
    }

    #[test]
    fn the_cli_accepts_shellenv_with_and_without_a_shell() {
        use clap::Parser;

        let cli = crate::cli::Cli::try_parse_from(["stout", "shellenv"]).unwrap();
        match cli.command {
            crate::cli::Command::Shellenv(args) => assert!(args.shell.is_none()),
            _ => panic!("unexpected command"),
        }

        let cli = crate::cli::Cli::try_parse_from(["stout", "shellenv", "fish"]).unwrap();
        match cli.command {
            crate::cli::Command::Shellenv(args) => assert_eq!(args.shell.as_deref(), Some("fish")),
            _ => panic!("unexpected command"),
        }
    }

    #[test]
    fn detect_shell_reads_a_name_or_a_path() {
        assert_eq!(detect_shell(Some("bash")).unwrap(), Shell::Bash);
        assert_eq!(detect_shell(Some("Zsh")).unwrap(), Shell::Zsh);
        assert_eq!(
            detect_shell(Some("/usr/local/bin/fish")).unwrap(),
            Shell::Fish
        );
        assert!(detect_shell(Some("ksh")).is_err());
    }
}
