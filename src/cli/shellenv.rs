//! Shellenv command - print shell initialization code

use anyhow::Result;
use clap::Args as ClapArgs;
use std::path::Path;
use stout_state::Paths;

#[derive(ClapArgs)]
pub struct Args {
    /// Shell to generate code for
    pub shell: Option<String>,
}

fn render_shellenv(shell: &str, prefix: &Path) -> String {
    let prefix = prefix.display();
    match shell {
        "fish" => format!(
            "set -gx STOUT_PREFIX '{prefix}'\nset -gx STOUT_CELLAR '{prefix}/Cellar'\nif not contains -- '{prefix}/bin' $PATH\n    set -gx PATH '{prefix}/bin' '{prefix}/sbin' $PATH\nend\n"
        ),
        _ => format!(
            "export STOUT_PREFIX='{prefix}'\nexport STOUT_CELLAR='{prefix}/Cellar'\ncase \":$PATH:\" in *\":{prefix}/bin:\"*) ;; *) export PATH=\"{prefix}/bin:{prefix}/sbin:$PATH\" ;; esac\n"
        ),
    }
}

pub async fn run(args: Args) -> Result<()> {
    let shell = args
        .shell
        .or_else(|| {
            std::env::var("SHELL")
                .ok()
                .and_then(|s| s.rsplit('/').next().map(|s| s.to_string()))
        })
        .unwrap_or_else(|| "bash".to_string());
    print!("{}", render_shellenv(&shell, &Paths::default().prefix));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::render_shellenv;
    use std::path::Path;

    #[test]
    fn renders_posix_and_fish_shellenv() {
        let posix = render_shellenv("bash", Path::new("/opt/stout"));
        assert!(posix.contains("export STOUT_PREFIX='/opt/stout'"));
        assert!(posix.contains("/opt/stout/bin"));
        let fish = render_shellenv("fish", Path::new("/opt/stout"));
        assert!(fish.contains("set -gx STOUT_PREFIX '/opt/stout'"));
        assert!(fish.contains("set -gx PATH '/opt/stout/bin'"));
    }
}
