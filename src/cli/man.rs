use anyhow::{Context, Result};
use clap::{Args as ClapArgs, CommandFactory};
use clap_mangen::Man;
use std::path::PathBuf;

#[derive(ClapArgs)]
pub struct Args {
    /// Directory to write the generated man pages to
    #[arg(long, default_value = "man")]
    pub out: PathBuf,
}

/// Generate roff man pages from the live CLI definition.
///
/// The CLI is the single source of truth: this renders `stout.1` plus one
/// `stout-<command>.1` page per subcommand.
pub async fn run(args: Args) -> Result<()> {
    std::fs::create_dir_all(&args.out)
        .with_context(|| format!("failed to create {}", args.out.display()))?;

    let cmd = super::Cli::command();

    let man = Man::new(cmd.clone());
    let mut buffer = Vec::new();
    man.render(&mut buffer)?;
    std::fs::write(args.out.join("stout.1"), buffer)?;

    for subcommand in cmd.get_subcommands() {
        let name = subcommand.get_name();
        let man = Man::new(subcommand.clone());
        let mut buffer = Vec::new();
        man.render(&mut buffer)
            .with_context(|| format!("failed to render man page for {}", name))?;
        std::fs::write(args.out.join(format!("stout-{}.1", name)), buffer)?;
    }

    Ok(())
}
