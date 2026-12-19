//! Bottle command - create bottles from installed packages

use super::CliContext;
use anyhow::{bail, Context, Result};
use clap::{Args as ClapArgs, Subcommand};
use console::style;
use flate2::read::GzDecoder;
use humansize::{format_size, BINARY};
use std::path::PathBuf;
use stout_install::create_bottle;
use stout_state::InstalledPackages;
use tar::Archive;

#[derive(ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    pub command: BottleCommand,
}

#[derive(Subcommand)]
pub enum BottleCommand {
    /// Create a bottle from an installed package
    Create {
        /// Package name to create bottle from
        package: String,

        /// Output directory (default: current directory)
        #[arg(long, short)]
        output: Option<PathBuf>,

        /// Skip rebuild check
        #[arg(long)]
        no_rebuild: bool,

        /// Force overwrite existing bottle
        #[arg(long, short)]
        force: bool,

        /// Create bottle for all installed versions
        #[arg(long)]
        all_versions: bool,
    },

    /// Show information about an existing bottle
    Info {
        /// Path to the bottle file
        bottle: PathBuf,
    },

    /// Verify a bottle's integrity
    Verify {
        /// Path to the bottle file
        bottle: PathBuf,
    },
}

pub async fn run(args: Args) -> Result<()> {
    match args.command {
        BottleCommand::Create {
            package,
            output,
            no_rebuild,
            force,
            all_versions,
        } => run_create(package, output, no_rebuild, force, all_versions).await,
        BottleCommand::Info { bottle } => run_info(bottle).await,
        BottleCommand::Verify { bottle } => run_verify(bottle).await,
    }
}

async fn run_create(
    package: String,
    output: Option<PathBuf>,
    _no_rebuild: bool,
    force: bool,
    _all_versions: bool,
) -> Result<()> {
    let CliContext { paths, .. } = CliContext::load()?;
    let installed = InstalledPackages::load(&paths)?;

    // Check if package is installed
    let pkg_info = installed
        .get(&package)
        .ok_or_else(|| anyhow::anyhow!("Package '{}' is not installed", package))?;

    crate::outln!(
        "\n{} bottle for {} {}...\n",
        style("Creating").cyan().bold(),
        package,
        pkg_info.version
    );

    // The keg directory (and therefore the bottle archive base and filename)
    // must carry the revision suffix; `pkg_info.version` is the bare version.
    let version = stout_state::version_string(&pkg_info.version, pkg_info.revision);

    // Determine output path
    let output_dir = output.unwrap_or_else(|| PathBuf::from("."));
    let platform = detect_platform();
    let bottle_name = format!("{}-{}.{}.bottle.tar.gz", package, version, platform);
    let bottle_path = output_dir.join(&bottle_name);

    if bottle_path.exists() && !force {
        bail!(
            "Bottle already exists at {}. Use --force to overwrite.",
            bottle_path.display()
        );
    }

    // Get the installed package path
    let pkg_path = paths.cellar.join(&package).join(&version);
    if !pkg_path.exists() {
        bail!("Package installation not found at {}", pkg_path.display());
    }

    // Create the bottle
    let result = create_bottle(&pkg_path, &bottle_path, &package, &version)
        .context("Failed to create bottle")?;

    crate::outln!("{}", style("Bottle created successfully!").green().bold());
    crate::outln!("  Path: {}", bottle_path.display());
    crate::outln!("  Size: {}", format_size(result.size, BINARY));
    crate::outln!("  SHA256: {}", result.sha256);
    crate::outln!();

    // Print usage hint
    crate::outln!("{}", style("To install this bottle:").dim());
    crate::outln!("  stout install --bottle {}", bottle_path.display());

    Ok(())
}

async fn run_info(bottle: PathBuf) -> Result<()> {
    if !bottle.exists() {
        bail!("Bottle not found: {}", bottle.display());
    }

    let file = std::fs::File::open(&bottle)?;
    let decoder = GzDecoder::new(file);
    let mut archive = Archive::new(decoder);

    crate::outln!(
        "\n{} {}\n",
        style("Bottle:").cyan().bold(),
        bottle.display()
    );

    // Get file size
    let metadata = std::fs::metadata(&bottle)?;
    crate::outln!("  Size: {}", format_size(metadata.len(), BINARY));

    // List contents
    crate::outln!("\n{}:", style("Contents").bold());
    let mut file_count = 0;
    let mut total_size = 0u64;

    for entry in archive.entries()? {
        let entry = entry?;
        let path = entry.path()?;
        let size = entry.size();
        total_size += size;
        file_count += 1;

        // Only show first 20 entries
        if file_count <= 20 {
            crate::outln!("  {} ({})", path.display(), format_size(size, BINARY));
        }
    }

    if file_count > 20 {
        crate::outln!("  ... and {} more files", file_count - 20);
    }

    crate::outln!("\n  Total files: {}", file_count);
    crate::outln!("  Uncompressed size: {}", format_size(total_size, BINARY));
    crate::outln!();

    Ok(())
}

async fn run_verify(bottle: PathBuf) -> Result<()> {
    if !bottle.exists() {
        bail!("Bottle not found: {}", bottle.display());
    }

    crate::outln!(
        "\n{} {}...\n",
        style("Verifying").cyan().bold(),
        bottle.display()
    );

    // Hash the file while the archive is read so a (potentially large)
    // bottle is never read twice just to compute its checksum.
    let file = std::fs::File::open(&bottle)?;
    let mut reader = HashingReader {
        inner: file,
        hasher: sha2::Sha256::new(),
    };
    let decoder = GzDecoder::new(&mut reader);
    let mut archive = Archive::new(decoder);

    let mut errors = 0;
    for entry in archive.entries()? {
        match entry {
            // Drain the payload so the gzip CRC and every byte are consumed
            // (and hashed) rather than only the tar headers.
            Ok(mut entry) => {
                if std::io::copy(&mut entry, &mut std::io::sink()).is_err() {
                    errors += 1;
                }
            }
            Err(_) => errors += 1,
        }
    }
    drop(archive);
    // Include any bytes after the gzip member in the digest.
    let _ = std::io::copy(&mut reader, &mut std::io::sink());
    use sha2::Digest;
    let hash = hex::encode(reader.hasher.finalize());

    crate::outln!("  SHA256: {}", hash);

    // Verify archive integrity
    crate::outprint!("  Archive integrity: ");

    if errors == 0 {
        crate::outln!("{}", style("OK").green());
    } else {
        crate::outln!("{} ({} errors)", style("FAILED").red(), errors);
    }

    crate::outln!();

    if errors > 0 {
        bail!("Bottle verification failed");
    }

    Ok(())
}

fn detect_platform() -> String {
    super::detect_platform()
}

/// A reader that feeds every byte it returns into a SHA-256 hasher, so a file
/// can be hashed and parsed in a single pass.
struct HashingReader<R> {
    inner: R,
    hasher: sha2::Sha256,
}

impl<R: std::io::Read> std::io::Read for HashingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        use sha2::Digest;
        let n = self.inner.read(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }
}
