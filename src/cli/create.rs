//! Create command - create formula or cask from URL

use anyhow::{bail, Context, Result};
use clap::Args as ClapArgs;
use console::style;
use std::path::{Path, PathBuf};

#[derive(ClapArgs)]
pub struct Args {
    /// URL to the source archive or application
    pub url: String,

    /// Create a cask instead of a formula
    #[arg(long)]
    pub cask: bool,

    /// Output directory (default: current directory)
    #[arg(long, short)]
    pub output: Option<PathBuf>,

    /// Formula/cask name (auto-detected from URL if not provided)
    #[arg(long)]
    pub name: Option<String>,

    /// Version string (auto-detected from URL if not provided)
    #[arg(long)]
    pub version: Option<String>,

    /// Homepage URL
    #[arg(long)]
    pub homepage: Option<String>,

    /// Description
    #[arg(long)]
    pub desc: Option<String>,

    /// License (e.g., MIT, Apache-2.0)
    #[arg(long)]
    pub license: Option<String>,

    /// Skip downloading and calculating checksum
    #[arg(long)]
    pub skip_download: bool,

    /// Overwrite an existing formula or cask file
    #[arg(long)]
    pub force: bool,
}

pub async fn run(args: Args) -> Result<()> {
    if args.cask {
        create_cask(args).await
    } else {
        create_formula(args).await
    }
}

async fn create_formula(args: Args) -> Result<()> {
    crate::outln!(
        "\n{} formula from {}...\n",
        style("Creating").cyan().bold(),
        args.url
    );

    // Extract name from URL if not provided
    let name = match &args.name {
        Some(n) => n.clone(),
        None => extract_name_from_url(&args.url)?,
    };
    validate_output_name(&name)?;

    // Extract version from URL if not provided
    let version = match &args.version {
        Some(v) => v.clone(),
        None => extract_version_from_url(&args.url).unwrap_or_else(|| "1.0.0".to_string()),
    };

    crate::outln!("  Name: {}", style(&name).green());
    crate::outln!("  Version: {}", style(&version).green());

    // Calculate SHA256 if needed
    let sha256 = if args.skip_download {
        "REPLACE_WITH_SHA256".to_string()
    } else {
        crate::outln!("  {}...", style("Calculating SHA256").dim());
        calculate_sha256(&args.url).await?
    };
    crate::outln!("  SHA256: {}", style(&sha256).dim());

    // Generate formula content
    let formula = generate_formula(
        &name,
        &version,
        &args.url,
        &sha256,
        args.desc.as_deref(),
        args.homepage.as_deref(),
        args.license.as_deref(),
    );

    // Determine output path
    let output_dir = args.output.unwrap_or_else(|| PathBuf::from("."));
    let output_path = output_dir.join(format!("{}.rb", name));
    ensure_output_writable(&output_path, args.force)?;

    // Write formula
    std::fs::write(&output_path, &formula)?;

    crate::outln!(
        "\n{} Formula created: {}\n",
        style("✓").green().bold(),
        output_path.display()
    );

    crate::outln!("{}", style("Next steps:").bold());
    crate::outln!("  1. Edit the formula to add build instructions");
    crate::outln!("  2. Test with: stout test {}", name);
    crate::outln!(
        "  3. Audit with: stout audit --formula {}",
        output_path.display()
    );

    Ok(())
}

async fn create_cask(args: Args) -> Result<()> {
    crate::outln!(
        "\n{} cask from {}...\n",
        style("Creating").cyan().bold(),
        args.url
    );

    // Extract name from URL if not provided
    let name = match &args.name {
        Some(n) => n.clone(),
        None => extract_name_from_url(&args.url)?,
    };
    validate_output_name(&name)?;

    // Extract version from URL if not provided
    let version = match &args.version {
        Some(v) => v.clone(),
        None => extract_version_from_url(&args.url).unwrap_or_else(|| "1.0.0".to_string()),
    };

    crate::outln!("  Token: {}", style(&name).green());
    crate::outln!("  Version: {}", style(&version).green());

    // Calculate SHA256 if needed
    let sha256 = if args.skip_download {
        "REPLACE_WITH_SHA256".to_string()
    } else {
        crate::outln!("  {}...", style("Calculating SHA256").dim());
        calculate_sha256(&args.url).await?
    };
    crate::outln!("  SHA256: {}", style(&sha256).dim());

    // Determine app name
    let app_name = args.desc.as_deref().unwrap_or(&name);

    // Generate cask content
    let cask = generate_cask(
        &name,
        &version,
        &args.url,
        &sha256,
        app_name,
        args.homepage.as_deref(),
    );

    // Determine output path
    let output_dir = args.output.unwrap_or_else(|| PathBuf::from("."));
    let output_path = output_dir.join(format!("{}.rb", name));
    ensure_output_writable(&output_path, args.force)?;

    // Write cask
    std::fs::write(&output_path, &cask)?;

    crate::outln!(
        "\n{} Cask created: {}\n",
        style("✓").green().bold(),
        output_path.display()
    );

    crate::outln!("{}", style("Next steps:").bold());
    crate::outln!("  1. Edit the cask to specify artifacts (app, pkg, binary, etc.)");
    crate::outln!(
        "  2. Audit with: stout audit --cask {}",
        output_path.display()
    );

    Ok(())
}

fn extract_name_from_url(url: &str) -> Result<String> {
    // Try to extract name from URL
    // Patterns:
    // - github.com/owner/repo/archive/v1.0.0.tar.gz -> repo
    // - example.com/app-1.0.0.tar.gz -> app
    // - example.com/app.dmg -> app

    if url.contains("github.com") {
        // GitHub pattern: /owner/repo/...
        let parts: Vec<&str> = url.split('/').collect();
        for (i, part) in parts.iter().enumerate() {
            if *part == "github.com" && i + 2 < parts.len() {
                return Ok(parts[i + 2].to_lowercase());
            }
        }
    }

    // Try to get filename
    let filename = url.rsplit('/').next().unwrap_or("unknown");

    // Remove common extensions and version patterns
    let name = filename
        .trim_end_matches(".tar.gz")
        .trim_end_matches(".tgz")
        .trim_end_matches(".tar.xz")
        .trim_end_matches(".tar.bz2")
        .trim_end_matches(".zip")
        .trim_end_matches(".dmg")
        .trim_end_matches(".pkg");

    // Remove version suffix (e.g., -1.0.0 or _1.0.0)
    let name = if let Some(idx) = name.rfind(['-', '_']) {
        let suffix = &name[idx + 1..];
        if suffix
            .chars()
            .next()
            .map(|c| c.is_ascii_digit())
            .unwrap_or(false)
        {
            &name[..idx]
        } else {
            name
        }
    } else {
        name
    };

    if name.is_empty() || name == "unknown" {
        bail!("Could not determine name from URL. Please provide --name");
    }

    Ok(name.to_lowercase().replace(' ', "-"))
}

fn extract_version_from_url(url: &str) -> Option<String> {
    // Try common version patterns
    // - v1.0.0, v1.0, v1
    // - 1.0.0, 1.0, 1

    // Check for GitHub release pattern
    if url.contains("/releases/") || url.contains("/archive/") {
        for part in url.split('/') {
            // Strip common archive extensions first
            let stripped = part
                .trim_end_matches(".tar.gz")
                .trim_end_matches(".tgz")
                .trim_end_matches(".zip")
                .trim_end_matches(".tar.xz")
                .trim_end_matches(".tar.bz2");
            let cleaned = stripped.trim_start_matches('v');
            if cleaned
                .chars()
                .next()
                .map(|c| c.is_ascii_digit())
                .unwrap_or(false)
            {
                // Check if it looks like a version
                let has_dots = cleaned.contains('.');
                let all_valid = cleaned.chars().all(|c| c.is_ascii_digit() || c == '.');
                if has_dots && all_valid {
                    return Some(cleaned.to_string());
                }
            }
        }
    }

    // Try filename pattern
    let filename = url.rsplit('/').next()?;
    for pattern in ["-", "_"] {
        if let Some(idx) = filename.rfind(pattern) {
            let suffix = &filename[idx + 1..];
            let version = suffix
                .trim_start_matches('v')
                .trim_end_matches(".tar.gz")
                .trim_end_matches(".tgz")
                .trim_end_matches(".zip")
                .trim_end_matches(".dmg");

            if version
                .chars()
                .next()
                .map(|c| c.is_ascii_digit())
                .unwrap_or(false)
            {
                return Some(version.to_string());
            }
        }
    }

    None
}

async fn calculate_sha256(url: &str) -> Result<String> {
    stout_util::install_crypto_provider();
    let client = stout_util::client_builder()?
        .user_agent(concat!("stout/", env!("CARGO_PKG_VERSION")))
        .build()?;

    let response = client
        .get(url)
        .send()
        .await
        .context("Failed to download file")?;

    if !response.status().is_success() {
        bail!("Failed to download: HTTP {}", response.status());
    }

    // Hash the body as it streams: a large tarball must not be buffered
    // entirely in memory just to compute its checksum.
    use futures_util::StreamExt;
    use sha2::{Digest, Sha256};

    let mut stream = response.bytes_stream();
    let mut hasher = Sha256::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("Failed while reading download body")?;
        hasher.update(&chunk);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Reject names that would escape `--output`, produce an invalid filename, or
/// cannot be turned into a valid Ruby class name.
fn validate_output_name(name: &str) -> Result<()> {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        bail!("Invalid package name for output file: empty");
    };

    let valid = first.is_ascii_lowercase()
        && chars.all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.' | '@' | '+')
        });

    if !valid {
        bail!(
            "Invalid package name {:?}: expected [a-z][a-z0-9@+._-]*",
            name
        );
    }

    // Defensive: the generated formula uses this as a Ruby constant.
    let class_name = to_class_name(name);
    if class_name.is_empty() || !class_name.starts_with(|c: char| c.is_ascii_uppercase()) {
        bail!("Cannot derive a valid Ruby class name from {:?}", name);
    }
    Ok(())
}

/// Refuse to clobber an existing output file unless `--force` was given.
fn ensure_output_writable(path: &Path, force: bool) -> Result<()> {
    if path.exists() && !force {
        bail!(
            "{} already exists; pass --force to overwrite",
            path.display()
        );
    }
    Ok(())
}

/// Escape a value for interpolation into a double-quoted Ruby string.
fn escape_ruby(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\r', "\\r")
        .replace('\n', "\\n")
}

fn generate_formula(
    name: &str,
    _version: &str,
    url: &str,
    sha256: &str,
    desc: Option<&str>,
    homepage: Option<&str>,
    license: Option<&str>,
) -> String {
    let class_name = to_class_name(name);
    // Use provided values or clear placeholders that must be filled in.
    // Escape them: these strings are interpolated into Ruby source.
    let desc = escape_ruby(desc.unwrap_or("REPLACE: Add a one-line description of this software"));
    let homepage = escape_ruby(homepage.unwrap_or("REPLACE: https://example.com"));
    let license = escape_ruby(license.unwrap_or("REPLACE: e.g., MIT, Apache-2.0"));
    let url = escape_ruby(url);

    format!(
        r#"class {class_name} < Formula
  desc "{desc}"
  homepage "{homepage}"
  url "{url}"
  sha256 "{sha256}"
  license "{license}"

  # Uncomment dependencies as needed:
  # depends_on "cmake" => :build
  # depends_on "pkg-config" => :build
  # depends_on "openssl"

  def install
    # TODO: Add build instructions
    # Common patterns:
    #
    # For autotools:
    # system "./configure", "--prefix={{{{prefix}}}}"
    # system "make", "install"
    #
    # For CMake:
    # system "cmake", "-S", ".", "-B", "build", *std_cmake_args
    # system "cmake", "--build", "build"
    # system "cmake", "--install", "build"
    #
    # For Cargo (Rust):
    # system "cargo", "install", *std_cargo_args
    #
    # For simple binaries:
    # bin.install "binary_name"
  end

  test do
    # TODO: Add test
    # Example:
    # system "{{{{bin}}}}/formula_name", "--version"
  end
end
"#,
        class_name = class_name,
        desc = desc,
        homepage = homepage,
        url = url,
        sha256 = sha256,
        license = license,
    )
}

fn generate_cask(
    token: &str,
    version: &str,
    url: &str,
    sha256: &str,
    app_name: &str,
    homepage: Option<&str>,
) -> String {
    // Use provided homepage or clear placeholder. Escape every interpolated
    // value: a newline or quote would otherwise inject arbitrary Ruby code.
    let homepage = escape_ruby(homepage.unwrap_or("REPLACE: https://example.com"));
    let token = escape_ruby(token);
    let version = escape_ruby(version);
    let url = escape_ruby(url);
    let app_name = escape_ruby(app_name);

    // Determine likely artifact type from URL
    let artifact_type = if url.ends_with(".dmg") {
        "app"
    } else if url.ends_with(".pkg") {
        "pkg"
    } else {
        "app"
    };

    format!(
        r#"cask "{token}" do
  version "{version}"
  sha256 "{sha256}"

  url "{url}"
  name "{app_name}"
  desc "REPLACE: Add a one-line description of this application"
  homepage "{homepage}"

  # TODO: Specify the correct artifact
  # For .app bundles:
  # app "AppName.app"
  #
  # For .pkg installers:
  # pkg "AppName.pkg"
  #
  # For binaries:
  # binary "{{{{staged_path}}}}/binary_name"
  {artifact_type} "{app_name}.app"

  # Optional: Add uninstall stanza
  # uninstall quit: "com.example.app",
  #           delete: "/Applications/AppName.app"

  # Optional: Add zap stanza for complete removal
  # zap trash: [
  #   "~/Library/Application Support/AppName",
  #   "~/Library/Preferences/com.example.plist",
  # ]
end
"#,
        token = token,
        version = version,
        sha256 = sha256,
        url = url,
        app_name = app_name,
        homepage = homepage,
        artifact_type = artifact_type,
    )
}

fn to_class_name(name: &str) -> String {
    // Convert kebab-case or snake_case to PascalCase
    name.split(['-', '_'])
        .filter_map(|word| {
            // Keep only identifier characters so the generated Ruby class name
            // is always syntactically valid.
            let word: String = word.chars().filter(|c| c.is_alphanumeric()).collect();
            let mut chars = word.chars();
            chars
                .next()
                .map(|first| first.to_uppercase().chain(chars).collect::<String>())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_name_from_github_url() {
        let url = "https://github.com/jqlang/jq/archive/refs/tags/jq-1.7.1.tar.gz";
        assert_eq!(extract_name_from_url(url).unwrap(), "jq");
    }

    #[test]
    fn test_extract_version_from_url() {
        let url = "https://github.com/jqlang/jq/archive/refs/tags/v1.7.1.tar.gz";
        assert_eq!(extract_version_from_url(url), Some("1.7.1".to_string()));
    }

    #[test]
    fn test_to_class_name() {
        assert_eq!(to_class_name("hello-world"), "HelloWorld");
        assert_eq!(to_class_name("my_package"), "MyPackage");
        assert_eq!(to_class_name("simple"), "Simple");
    }

    #[test]
    fn test_validate_output_name() {
        assert!(validate_output_name("jq").is_ok());
        assert!(validate_output_name("python@3.12").is_ok());
        assert!(validate_output_name("libc++").is_ok());
        assert!(validate_output_name("openssl@1.1").is_ok());
        assert!(validate_output_name("foo.bar").is_ok());

        for invalid in ["", ".", "..", "123", "Foo", "-x", "../x", "foo/bar"] {
            assert!(
                validate_output_name(invalid).is_err(),
                "{invalid:?} should be rejected"
            );
        }
    }

    #[test]
    fn test_ensure_output_writable() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("jq.rb");
        assert!(ensure_output_writable(&path, false).is_ok());

        std::fs::write(&path, "x").unwrap();
        assert!(ensure_output_writable(&path, false).is_err());
        assert!(ensure_output_writable(&path, true).is_ok());
    }
}
