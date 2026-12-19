//! Build from source support
//!
//! This module provides functionality to build formulas from source
//! when pre-built bottles are not available for the current platform.

use crate::error::{BuildError, Error, Result};
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::{
    path::{Path, PathBuf},
    process::Command,
};
use tracing::{debug, info, warn};

/// Maximum total decompressed size of a source archive.
const MAX_SOURCE_EXTRACTED_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Build configuration
#[derive(Debug, Clone)]
pub struct BuildConfig {
    /// Source archive URL
    pub source_url: String,
    /// Expected SHA256 hash
    pub sha256: String,
    /// Formula name
    pub name: String,
    /// Version (bare, without a `_N` revision suffix)
    pub version: String,
    /// Formula revision (folded into the Cellar directory name)
    pub revision: u32,
    /// Homebrew prefix (e.g., /opt/homebrew)
    pub prefix: PathBuf,
    /// Cellar path (e.g., /opt/homebrew/Cellar)
    pub cellar: PathBuf,
    /// Build dependencies to ensure are installed
    pub build_deps: Vec<String>,
    /// Dependencies whose tool directories are added to the sanitized PATH
    /// (build + runtime + recommended).
    pub tool_deps: Vec<String>,
    /// Number of parallel build jobs (default: auto-detect)
    pub jobs: Option<usize>,
    /// C compiler to use
    pub cc: Option<String>,
    /// C++ compiler to use
    pub cxx: Option<String>,
}

impl BuildConfig {
    /// Get the number of parallel jobs to use
    pub fn get_jobs(&self) -> usize {
        self.jobs.unwrap_or_else(num_cpus::get)
    }
}

/// Build result
#[derive(Debug)]
pub struct BuildResult {
    /// Path to the installed package
    pub install_path: PathBuf,
}

/// Source builder for formulas
pub struct SourceBuilder {
    config: BuildConfig,
    work_dir: PathBuf,
}

impl SourceBuilder {
    /// Create a new source builder
    pub fn new(config: BuildConfig, work_dir: impl AsRef<Path>) -> Self {
        Self {
            config,
            work_dir: work_dir.as_ref().to_path_buf(),
        }
    }

    /// Validate the formula-controlled name/version before they are used as
    /// path components (or in `remove_dir_all`).
    fn validate_config(&self) -> Result<()> {
        if !crate::extract::is_safe_component(&self.config.name) {
            return Err(Error::InvalidName(self.config.name.clone()));
        }
        if !crate::extract::is_safe_component(&self.config.version) {
            return Err(Error::InvalidName(self.config.version.clone()));
        }
        if self.config.source_url.starts_with('-') {
            return Err(Error::InvalidName(self.config.source_url.clone()));
        }
        Ok(())
    }

    /// Build the formula from source.
    pub async fn build(&self) -> Result<BuildResult> {
        let archive_path = self.prepare().await?;
        self.build_from_archive(&archive_path)
    }

    /// Prepare a clean work directory and download the source archive.
    ///
    /// Separate from [`Self::build_from_archive`] so callers can download on
    /// the async runtime and run the (long, synchronous) extraction/build on a
    /// blocking thread.
    pub async fn prepare(&self) -> Result<PathBuf> {
        self.validate_config()?;
        info!(
            "Building {} {} from source",
            self.config.name, self.config.version
        );

        // Start from a clean work directory. It is reused across builds, and
        // a previous version's tree would otherwise be picked up by the
        // "any directory" fallback in `extract_source`.
        match std::fs::symlink_metadata(&self.work_dir) {
            Ok(meta) if meta.file_type().is_symlink() => {
                std::fs::remove_file(&self.work_dir)?;
            }
            Ok(_) => std::fs::remove_dir_all(&self.work_dir)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        std::fs::create_dir_all(&self.work_dir)?;

        self.download_source().await
    }

    /// Extract and build from an archive previously returned by [`Self::prepare`].
    ///
    /// This is entirely synchronous (tar extraction plus configure/make/cmake)
    /// and must not be called directly on a tokio worker.
    pub fn build_from_archive(&self, archive_path: &Path) -> Result<BuildResult> {
        let source_dir = self.extract_source(archive_path)?;
        let install_path = self.run_build(&source_dir)?;
        Ok(BuildResult { install_path })
    }

    /// Download the source archive
    async fn download_source(&self) -> Result<PathBuf> {
        use sha2::{Digest, Sha256};
        use tokio::io::AsyncWriteExt;

        // The URL is formula-controlled: never let its last segment escape the
        // work directory or contain a query string.
        let raw_name = self
            .config
            .source_url
            .split(['?', '#'])
            .next()
            .and_then(|u| u.rsplit('/').next())
            .unwrap_or("source.tar.gz");
        let archive_name = if crate::extract::is_safe_component(raw_name) {
            raw_name
        } else {
            "source.tar.gz"
        };
        let archive_path = self.work_dir.join(archive_name);

        info!("Downloading source from {}", self.config.source_url);

        stout_util::install_crypto_provider();
        let client = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(30))
            .timeout(std::time::Duration::from_secs(600))
            .build()
            .map_err(|e| {
                Error::Build(BuildError::DownloadFailed {
                    package: self.config.name.clone(),
                    reason: format!("Failed to build HTTP client: {}", e),
                })
            })?;
        let mut response = client
            .get(&self.config.source_url)
            .send()
            .await
            .map_err(|e| {
                Error::Build(BuildError::DownloadFailed {
                    package: self.config.name.clone(),
                    reason: format!("Failed to download: {}", e),
                })
            })?;

        if !response.status().is_success() {
            return Err(Error::Build(BuildError::DownloadFailed {
                package: self.config.name.clone(),
                reason: format!("HTTP {}", response.status()),
            }));
        }

        if response.content_length().unwrap_or(0) > MAX_SOURCE_EXTRACTED_BYTES {
            return Err(Error::Build(BuildError::DownloadFailed {
                package: self.config.name.clone(),
                reason: "source archive is too large".to_string(),
            }));
        }

        let mut file = tokio::fs::File::create(&archive_path).await?;
        let mut hasher = Sha256::new();
        let mut downloaded = 0u64;

        loop {
            let chunk = tokio::time::timeout(std::time::Duration::from_secs(120), response.chunk())
                .await
                .map_err(|_| {
                    Error::Build(BuildError::DownloadFailed {
                        package: self.config.name.clone(),
                        reason: "download timed out (no data for 120s)".to_string(),
                    })
                })?
                .map_err(|e| {
                    Error::Build(BuildError::DownloadFailed {
                        package: self.config.name.clone(),
                        reason: format!("Failed to read: {}", e),
                    })
                })?;
            let Some(chunk) = chunk else { break };
            downloaded += chunk.len() as u64;
            if downloaded > MAX_SOURCE_EXTRACTED_BYTES {
                let _ = tokio::fs::remove_file(&archive_path).await;
                return Err(Error::Build(BuildError::DownloadFailed {
                    package: self.config.name.clone(),
                    reason: "source archive is too large".to_string(),
                }));
            }
            hasher.update(&chunk);
            file.write_all(&chunk).await?;
        }
        file.flush().await?;

        // The source archive is about to be unpacked and built. Never accept
        // it unchecked: an empty hash means the metadata was malformed.
        if self.config.sha256.is_empty() {
            let _ = tokio::fs::remove_file(&archive_path).await;
            return Err(Error::Build(BuildError::DownloadFailed {
                package: self.config.name.clone(),
                reason: "refusing to build an unverified source archive (no sha256)".to_string(),
            }));
        }
        let hash = hex::encode(hasher.finalize());
        if hash != self.config.sha256 {
            let _ = tokio::fs::remove_file(&archive_path).await;
            return Err(Error::Build(BuildError::DownloadFailed {
                package: self.config.name.clone(),
                reason: format!(
                    "Checksum mismatch: expected {}, got {}",
                    self.config.sha256, hash
                ),
            }));
        }

        debug!("Downloaded and verified source archive");

        Ok(archive_path)
    }

    /// Extract the source archive
    fn extract_source(&self, archive_path: &Path) -> Result<PathBuf> {
        use flate2::read::GzDecoder;
        use tar::Archive;

        info!("Extracting source archive");

        let file = std::fs::File::open(archive_path)?;
        let decoder = GzDecoder::new(file);
        let mut archive = Archive::new(decoder.take(MAX_SOURCE_EXTRACTED_BYTES + 1));

        // Extract to the work directory. Only regular files/directories/links
        // are allowed, with a cap on the entry count; `unpack_in` rejects
        // absolute/`..` paths and the symlink check below catches escapes.
        const MAX_SOURCE_ENTRIES: usize = 100_000;
        let mut count = 0usize;
        for entry in archive.entries()? {
            count += 1;
            if count > MAX_SOURCE_ENTRIES {
                return Err(Error::Build(BuildError::ExtractionFailed {
                    package: self.config.name.clone(),
                    reason: format!(
                        "source archive exceeds the maximum of {} entries",
                        MAX_SOURCE_ENTRIES
                    ),
                }));
            }
            let mut entry = entry?;
            let ty = entry.header().entry_type();
            if !(ty.is_file() || ty.is_dir() || ty.is_symlink() || ty.is_hard_link()) {
                return Err(Error::Build(BuildError::ExtractionFailed {
                    package: self.config.name.clone(),
                    reason: format!("unsupported entry type: {:?}", ty),
                }));
            }
            if !entry.unpack_in(&self.work_dir)? {
                return Err(Error::Build(BuildError::ExtractionFailed {
                    package: self.config.name.clone(),
                    reason: "archive entry escapes the work directory".to_string(),
                }));
            }
        }

        // Detect a truncated (over-cap) stream: the `Take` reader is exhausted.
        if archive.into_inner().limit() == 0 {
            return Err(Error::Build(BuildError::ExtractionFailed {
                package: self.config.name.clone(),
                reason: format!(
                    "source archive exceeds maximum decompressed size of {} bytes",
                    MAX_SOURCE_EXTRACTED_BYTES
                ),
            }));
        }

        // Never trust archive symlinks: refuse any that escape the work dir.
        crate::extract::verify_extracted_tree(&self.work_dir)?;

        // Find the extracted directory (usually name-version)
        let expected_dir = format!("{}-{}", self.config.name, self.config.version);
        let source_dir = self.work_dir.join(&expected_dir);

        if source_dir.exists() {
            return Ok(source_dir);
        }

        // Try to find any directory that was created
        for entry in std::fs::read_dir(&self.work_dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                let name = entry.file_name();
                if name.to_string_lossy() != "." && name.to_string_lossy() != ".." {
                    return Ok(entry.path());
                }
            }
        }

        Err(Error::Build(BuildError::SourceDirectoryNotFound {
            package: self.config.name.clone(),
        }))
    }

    /// Run the build process
    fn run_build(&self, source_dir: &Path) -> Result<PathBuf> {
        let install_version =
            stout_state::version_string(&self.config.version, self.config.revision);
        let install_path = self
            .config
            .cellar
            .join(&self.config.name)
            .join(install_version);

        info!("Building in {:?}", source_dir);
        info!("Install path: {:?}", install_path);

        // Create install directory, remembering whether *we* created it so that
        // a failed build only removes a keg this call is responsible for.
        let created_install_dir = !install_path.exists();
        std::fs::create_dir_all(&install_path)?;

        let params = BuildParams {
            name: &self.config.name,
            prefix: &self.config.prefix,
            jobs: self.config.get_jobs(),
            cc: self.config.cc.as_deref(),
            cxx: self.config.cxx.as_deref(),
            path: sanitized_build_path(&self.config.prefix, &self.config.tool_deps),
            pkg_config_path: sanitized_pkg_config_path(&self.config.prefix, &self.config.tool_deps),
        };

        if let Err(e) = detect_and_build(&params, source_dir, &install_path) {
            if created_install_dir {
                remove_incomplete_install_dir(&install_path);
            }
            return Err(e);
        }

        Ok(install_path)
    }
}

/// Remove an install directory created by this build after a failure.
///
/// A half-populated keg must not look like an installed package, but a keg the
/// caller did not create is left alone. Removal errors are only logged: the
/// build error is the one that matters to the caller.
fn remove_incomplete_install_dir(install_path: &Path) {
    match std::fs::remove_dir_all(install_path) {
        Ok(()) => warn!(
            "Removed incomplete install directory {:?} after build failure",
            install_path
        ),
        Err(e) => warn!(
            "Failed to remove incomplete install directory {:?}: {}",
            install_path, e
        ),
    }
}

/// Validate a compiler path for security
///
/// Ensures the path doesn't contain shell metacharacters or injection vectors.
/// While `Command::new()` doesn't invoke a shell, these paths may appear in
/// CMake `-D` flags or env vars that downstream tools interpolate.
fn validate_compiler_path(path: &str) -> Result<()> {
    // Check for empty path
    if path.trim().is_empty() {
        return Err(Error::Build(BuildError::CompilerValidationFailed {
            reason: "Compiler path cannot be empty".to_string(),
        }));
    }

    // Reject shell metacharacters and injection vectors
    let forbidden = [
        '!', '$', '`', '|', ';', '&', '(', ')', '{', '}', '\n', '\r', '\0',
    ];
    for ch in forbidden {
        if path.contains(ch) {
            return Err(Error::Build(BuildError::CompilerValidationFailed {
                reason: format!(
                    "Invalid compiler path '{}': contains forbidden character '{}'",
                    path, ch
                ),
            }));
        }
    }

    // Check for path traversal
    if path.contains("..") {
        return Err(Error::Build(BuildError::CompilerValidationFailed {
            reason: format!("Invalid compiler path '{}': contains path traversal", path),
        }));
    }

    Ok(())
}

/// Check if build from source is available for a formula
pub fn can_build_from_source(source_url: &Option<String>) -> bool {
    source_url.is_some()
}

/// Check if a file is executable
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(metadata) = path.metadata() {
        let permissions = metadata.permissions();
        permissions.mode() & 0o111 != 0
    } else {
        false
    }
}

// ============================================================================
// Shared build system implementations
// ============================================================================

/// Common parameters needed by all build system implementations.
struct BuildParams<'a> {
    name: &'a str,
    prefix: &'a Path,
    jobs: usize,
    cc: Option<&'a str>,
    cxx: Option<&'a str>,
    /// Sanitised PATH (system dirs + declared build-dep tool dirs).
    path: OsString,
    /// Sanitised PKG_CONFIG_PATH (declared build deps only).
    pkg_config_path: Option<OsString>,
}

/// Build a PATH for build subprocesses that cannot be shadowed by packages
/// installed into the stout prefix.
///
/// System directories come first, then tool directories for declared build
/// dependencies (`<prefix>/opt/<dep>/{bin,sbin,libexec/bin}`), then inherited
/// PATH entries that are outside the prefix. `STOUT_BUILD_PATH` prepends extra
/// tool directories for unusual toolchains; entries inside the prefix are
/// still rejected.
fn sanitized_build_path(prefix: &Path, build_deps: &[String]) -> OsString {
    let inherited = std::env::var_os("PATH");
    let extra = std::env::var_os("STOUT_BUILD_PATH");
    if extra.is_some() {
        warn!(
            "Prepending STOUT_BUILD_PATH to the build PATH              (entries inside the prefix are still excluded)"
        );
    }
    sanitized_build_path_with(prefix, build_deps, inherited.as_deref(), extra.as_deref())
}

#[cfg(test)]
fn sanitized_build_path_from(
    prefix: &Path,
    build_deps: &[String],
    inherited: Option<&OsStr>,
) -> OsString {
    sanitized_build_path_with(prefix, build_deps, inherited, None)
}

fn sanitized_build_path_with(
    prefix: &Path,
    build_deps: &[String],
    inherited: Option<&OsStr>,
    extra: Option<&OsStr>,
) -> OsString {
    let canon_prefix = std::fs::canonicalize(prefix).unwrap_or_else(|_| prefix.to_path_buf());
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut push = |path: PathBuf| {
        if seen.insert(path.clone()) {
            dirs.push(path);
        }
    };

    // Explicit user-supplied tool directories come first, but still may not
    // shadow tools with binaries installed into the prefix.
    if let Some(extra) = extra {
        for entry in std::env::split_paths(extra) {
            if entry.as_os_str().is_empty() || !entry.is_absolute() {
                continue;
            }
            let canon = std::fs::canonicalize(&entry).unwrap_or_else(|_| entry.clone());
            if canon.starts_with(&canon_prefix) {
                warn!(
                    "Ignoring STOUT_BUILD_PATH entry inside the prefix: {}",
                    entry.display()
                );
                continue;
            }
            push(entry);
        }
    }

    for dir in ["/usr/bin", "/bin", "/usr/sbin", "/sbin"] {
        push(PathBuf::from(dir));
    }

    for dep in build_deps {
        let name = dep.rsplit('/').next().unwrap_or(dep);
        if !crate::extract::is_safe_component(name) {
            continue;
        }
        for sub in ["bin", "sbin", "libexec/bin", "libexec/gnubin"] {
            let path = prefix.join("opt").join(name).join(sub);
            if path.is_dir() {
                push(path);
            }
        }
    }

    if let Some(inherited) = inherited {
        for entry in std::env::split_paths(inherited) {
            if entry.as_os_str().is_empty() || !entry.is_absolute() {
                continue;
            }
            let canon = std::fs::canonicalize(&entry).unwrap_or_else(|_| entry.clone());
            if canon.starts_with(&canon_prefix) {
                debug!(
                    "Excluding prefix entry from build PATH: {}",
                    entry.display()
                );
                continue;
            }
            push(entry);
        }
    }

    std::env::join_paths(&dirs).unwrap_or_else(|_| OsString::from("/usr/bin:/bin:/usr/sbin:/sbin"))
}

/// PKG_CONFIG_PATH limited to declared build dependencies plus inherited
/// entries outside the prefix.
fn sanitized_pkg_config_path(prefix: &Path, build_deps: &[String]) -> Option<OsString> {
    let inherited = std::env::var_os("PKG_CONFIG_PATH");
    sanitized_pkg_config_path_from(prefix, build_deps, inherited.as_deref())
}

fn sanitized_pkg_config_path_from(
    prefix: &Path,
    build_deps: &[String],
    inherited: Option<&OsStr>,
) -> Option<OsString> {
    let canon_prefix = std::fs::canonicalize(prefix).unwrap_or_else(|_| prefix.to_path_buf());
    let mut dirs: Vec<PathBuf> = Vec::new();
    for dep in build_deps {
        let name = dep.rsplit('/').next().unwrap_or(dep);
        if !crate::extract::is_safe_component(name) {
            continue;
        }
        for sub in ["lib/pkgconfig", "share/pkgconfig", "lib64/pkgconfig"] {
            let path = prefix.join("opt").join(name).join(sub);
            if path.is_dir() {
                dirs.push(path);
            }
        }
    }
    if let Some(inherited) = inherited {
        for entry in std::env::split_paths(inherited) {
            if entry.as_os_str().is_empty() || !entry.is_absolute() {
                continue;
            }
            let canon = std::fs::canonicalize(&entry).unwrap_or_else(|_| entry.clone());
            if !canon.starts_with(&canon_prefix) {
                dirs.push(entry);
            }
        }
    }
    if dirs.is_empty() {
        None
    } else {
        std::env::join_paths(&dirs).ok()
    }
}

/// Apply the sanitised build environment to a command.
fn apply_build_env(cmd: &mut Command, path: &OsStr, pkg_config_path: Option<&OsStr>) {
    cmd.env("PATH", path);
    // Never inherit code-loading or build-flag injection from the caller.
    for var in [
        "LD_PRELOAD",
        "LD_LIBRARY_PATH",
        "DYLD_INSERT_LIBRARIES",
        "DYLD_LIBRARY_PATH",
        "MAKEFLAGS",
        "MAKELEVEL",
    ] {
        cmd.env_remove(var);
    }
    match pkg_config_path {
        Some(value) => {
            cmd.env("PKG_CONFIG_PATH", value);
        }
        None => {
            cmd.env_remove("PKG_CONFIG_PATH");
        }
    }
}

impl BuildParams<'_> {
    /// Create a command with the sanitised build environment applied.
    fn command(&self, program: impl AsRef<OsStr>) -> Command {
        let mut cmd = Command::new(program);
        apply_build_env(&mut cmd, &self.path, self.pkg_config_path.as_deref());
        cmd
    }
}

/// Apply validated CC/CXX environment variables to a command.
fn apply_compiler_env(cmd: &mut Command, params: &BuildParams) -> Result<()> {
    apply_build_env(cmd, &params.path, params.pkg_config_path.as_deref());
    if let Some(cc) = params.cc {
        validate_compiler_path(cc)?;
        cmd.env("CC", cc);
    }
    if let Some(cxx) = params.cxx {
        validate_compiler_path(cxx)?;
        cmd.env("CXX", cxx);
    }
    Ok(())
}

/// Detect the build system and run the appropriate build steps.
fn detect_and_build(params: &BuildParams, source_dir: &Path, install_path: &Path) -> Result<()> {
    if source_dir.join("CMakeLists.txt").exists() {
        build_cmake(params, source_dir, install_path)
    } else if source_dir.join("configure").exists() {
        build_autotools(params, source_dir, install_path)
    } else if source_dir.join("Makefile").exists() {
        build_make(params, source_dir, install_path)
    } else if source_dir.join("meson.build").exists() {
        build_meson(params, source_dir, install_path)
    } else if source_dir.join("Cargo.toml").exists() {
        build_cargo(params, source_dir, install_path)
    } else {
        Err(Error::Build(BuildError::unknown_build_system(params.name)))
    }
}

/// Run autogen.sh to generate a configure script.
fn run_autogen(params: &BuildParams, source_dir: &Path) -> Result<()> {
    info!("Running autogen.sh");

    let status = params
        .command("./autogen.sh")
        .current_dir(source_dir)
        .status()?;

    if !status.success() {
        return Err(Error::Build(BuildError::ConfigureFailed {
            package: params.name.to_string(),
        }));
    }

    Ok(())
}

/// Build using autotools (configure/make/make install).
fn build_autotools(params: &BuildParams, source_dir: &Path, install_path: &Path) -> Result<()> {
    info!("Using autotools build system");

    let mut configure_cmd = params.command("./configure");
    configure_cmd
        .arg(format!("--prefix={}", install_path.display()))
        .current_dir(source_dir)
        .env("HOMEBREW_PREFIX", params.prefix);
    apply_compiler_env(&mut configure_cmd, params)?;

    if !configure_cmd.status()?.success() {
        return Err(Error::Build(BuildError::configure_failed(params.name)));
    }

    let mut make_cmd = params.command("make");
    make_cmd
        .arg("-j")
        .arg(params.jobs.to_string())
        .current_dir(source_dir);
    apply_compiler_env(&mut make_cmd, params)?;

    if !make_cmd.status()?.success() {
        return Err(Error::Build(BuildError::make_failed(params.name)));
    }

    let install_status = params
        .command("make")
        .arg("install")
        .arg("--")
        .current_dir(source_dir)
        .status()?;

    if !install_status.success() {
        return Err(Error::Build(BuildError::make_install_failed(params.name)));
    }

    Ok(())
}

/// Build using CMake.
fn build_cmake(params: &BuildParams, source_dir: &Path, install_path: &Path) -> Result<()> {
    info!("Using CMake build system");

    let build_dir = source_dir.join("build");
    std::fs::create_dir_all(&build_dir)?;

    let mut cmake_cmd = params.command("cmake");
    cmake_cmd
        .arg("..")
        .arg(format!("-DCMAKE_INSTALL_PREFIX={}", install_path.display()))
        .arg("-DCMAKE_BUILD_TYPE=Release")
        .current_dir(&build_dir);

    if let Some(cc) = params.cc {
        validate_compiler_path(cc)?;
        cmake_cmd.arg(format!("-DCMAKE_C_COMPILER={}", cc));
    }
    if let Some(cxx) = params.cxx {
        validate_compiler_path(cxx)?;
        cmake_cmd.arg(format!("-DCMAKE_CXX_COMPILER={}", cxx));
    }

    if !cmake_cmd.status()?.success() {
        return Err(Error::Build(BuildError::CmakeConfigureFailed {
            package: params.name.to_string(),
        }));
    }

    let build_status = params
        .command("cmake")
        .arg("--build")
        .arg(".")
        .arg("-j")
        .arg(params.jobs.to_string())
        .current_dir(&build_dir)
        .status()?;

    if !build_status.success() {
        return Err(Error::Build(BuildError::CmakeBuildFailed {
            package: params.name.to_string(),
        }));
    }

    let install_status = params
        .command("cmake")
        .arg("--install")
        .arg(".")
        .current_dir(&build_dir)
        .status()?;

    if !install_status.success() {
        return Err(Error::Build(BuildError::CmakeInstallFailed {
            package: params.name.to_string(),
        }));
    }

    Ok(())
}

/// Build using plain Makefile.
fn build_make(params: &BuildParams, source_dir: &Path, install_path: &Path) -> Result<()> {
    info!("Using Makefile build system");

    // Pass PREFIX as a make argument so it overrides Makefile `:=`
    // assignments. Use the Cellar install path as PREFIX (matching Homebrew's
    // convention). This ensures files are installed directly into the Cellar
    // and the runtime prefix resolves through Homebrew/stout symlinks.
    let prefix_arg = format!("PREFIX={}", install_path.display());

    let mut make_cmd = params.command("make");
    make_cmd
        .arg("-j")
        .arg(params.jobs.to_string())
        .arg(&prefix_arg)
        .current_dir(source_dir);
    apply_compiler_env(&mut make_cmd, params)?;

    if !make_cmd.status()?.success() {
        return Err(Error::Build(BuildError::make_failed(params.name)));
    }

    let install_status = params
        .command("make")
        .arg("install")
        .arg(&prefix_arg)
        .current_dir(source_dir)
        .status()?;

    if !install_status.success() {
        return Err(Error::Build(BuildError::make_install_failed(params.name)));
    }

    Ok(())
}

/// Build using Meson.
fn build_meson(params: &BuildParams, source_dir: &Path, install_path: &Path) -> Result<()> {
    info!("Using Meson build system");

    let build_dir = source_dir.join("build");

    let mut setup_cmd = params.command("meson");
    setup_cmd
        .arg("setup")
        .arg(&build_dir)
        .arg(format!("--prefix={}", install_path.display()))
        .current_dir(source_dir);
    apply_compiler_env(&mut setup_cmd, params)?;

    if !setup_cmd.status()?.success() {
        return Err(Error::Build(BuildError::MesonConfigureFailed {
            package: params.name.to_string(),
        }));
    }

    let compile_status = params
        .command("meson")
        .arg("compile")
        .arg("-C")
        .arg(&build_dir)
        .arg("-j")
        .arg(params.jobs.to_string())
        .status()?;

    if !compile_status.success() {
        return Err(Error::Build(BuildError::MesonCompileFailed {
            package: params.name.to_string(),
        }));
    }

    let install_status = params
        .command("meson")
        .arg("install")
        .arg("-C")
        .arg(&build_dir)
        .status()?;

    if !install_status.success() {
        return Err(Error::Build(BuildError::MesonInstallFailed {
            package: params.name.to_string(),
        }));
    }

    Ok(())
}

/// Build using Cargo (Rust).
fn build_cargo(params: &BuildParams, source_dir: &Path, install_path: &Path) -> Result<()> {
    info!("Using Cargo build system");

    let build_status = params
        .command("cargo")
        .arg("build")
        .arg("--release")
        .arg("-j")
        .arg(params.jobs.to_string())
        .current_dir(source_dir)
        .status()?;

    if !build_status.success() {
        return Err(Error::Build(BuildError::CargoBuildFailed {
            package: params.name.to_string(),
        }));
    }

    let bin_dir = install_path.join("bin");
    std::fs::create_dir_all(&bin_dir)?;

    let release_dir = source_dir.join("target/release");
    if release_dir.exists() {
        for entry in std::fs::read_dir(&release_dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_file() && is_executable(&path) {
                let Some(file_name) = path.file_name() else {
                    continue;
                };
                let name = file_name.to_string_lossy();
                if !name.contains('.') && !name.starts_with("lib") {
                    let dest = bin_dir.join(file_name);
                    std::fs::copy(&path, &dest)?;
                    debug!("Installed binary: {:?}", dest);
                }
            }
        }
    }

    Ok(())
}

// ============================================================================
// HEAD Build Support
// ============================================================================

/// Configuration for building from HEAD (git)
#[derive(Debug, Clone)]
pub struct HeadBuildConfig {
    /// Git repository URL
    pub git_url: String,
    /// Branch to clone (default: "master")
    pub branch: String,
    /// Formula name
    pub name: String,
    /// Homebrew prefix
    pub prefix: PathBuf,
    /// Cellar path
    pub cellar: PathBuf,
    /// Number of parallel build jobs
    pub jobs: Option<usize>,
    /// C compiler
    pub cc: Option<String>,
    /// C++ compiler
    pub cxx: Option<String>,
    /// Build dependencies whose tool directories are added to PATH
    pub build_deps: Vec<String>,
    /// Dependencies whose tool directories are added to the sanitized PATH
    /// (build + runtime + recommended).
    pub tool_deps: Vec<String>,
}

impl HeadBuildConfig {
    /// Get the number of parallel jobs to use
    pub fn get_jobs(&self) -> usize {
        self.jobs.unwrap_or_else(num_cpus::get)
    }
}

/// Result of a HEAD build
#[derive(Debug)]
pub struct HeadBuildResult {
    /// Path to installed package
    pub install_path: PathBuf,
    /// Full commit SHA
    pub commit_sha: String,
    /// Short SHA (7 chars)
    pub short_sha: String,
}

/// Builder for HEAD (git) installations
pub struct HeadBuilder {
    config: HeadBuildConfig,
    work_dir: PathBuf,
}

impl HeadBuilder {
    /// Create a command with the sanitised build environment applied.
    fn command(&self, program: impl AsRef<OsStr>) -> Command {
        let path = sanitized_build_path(&self.config.prefix, &self.config.tool_deps);
        let pkg_config_path =
            sanitized_pkg_config_path(&self.config.prefix, &self.config.build_deps);
        let mut cmd = Command::new(program);
        apply_build_env(&mut cmd, &path, pkg_config_path.as_deref());
        cmd
    }

    /// Create a new HEAD builder
    pub fn new(config: HeadBuildConfig, work_dir: impl AsRef<Path>) -> Self {
        Self {
            config,
            work_dir: work_dir.as_ref().to_path_buf(),
        }
    }

    /// Build from HEAD git repository
    pub async fn build(&self) -> Result<HeadBuildResult> {
        self.build_blocking()
    }

    /// Synchronous clone-and-build. Callers must run this on a blocking thread.
    pub fn build_blocking(&self) -> Result<HeadBuildResult> {
        if !crate::extract::is_safe_component(&self.config.name) {
            return Err(Error::InvalidName(self.config.name.clone()));
        }
        if self.config.git_url.starts_with('-') || self.config.branch.starts_with('-') {
            return Err(Error::InvalidName(format!(
                "unsafe git URL/branch: {} {}",
                self.config.git_url, self.config.branch
            )));
        }
        info!(
            "Building {} from HEAD ({})",
            self.config.name, self.config.git_url
        );

        // Create work directory
        std::fs::create_dir_all(&self.work_dir)?;

        // Clone repository
        let repo_dir = self.clone_repository()?;

        // Get commit SHA
        let (full_sha, short_sha) = self.get_commit_sha(&repo_dir)?;
        info!("HEAD commit: {} ({})", short_sha, full_sha);

        // Build using detected build system
        let install_path = self.run_build(&repo_dir, &short_sha)?;

        Ok(HeadBuildResult {
            install_path,
            commit_sha: full_sha,
            short_sha,
        })
    }

    /// Clone the git repository
    fn clone_repository(&self) -> Result<PathBuf> {
        if !crate::extract::is_safe_component(&self.config.name) {
            return Err(Error::InvalidName(self.config.name.clone()));
        }
        let repo_dir = self.work_dir.join(&self.config.name);

        // Remove existing directory if present
        if repo_dir.exists() {
            debug!("Removing existing repository directory");
            std::fs::remove_dir_all(&repo_dir)?;
        }

        // Reject transports that execute arbitrary commands. `ext::` runs a
        // shell command, and `file://`/local paths are not meaningful for a
        // formula HEAD URL.
        if self.config.git_url.starts_with("ext::") {
            return Err(Error::InvalidName(format!(
                "unsafe git transport: {}",
                self.config.git_url
            )));
        }
        if let Some((scheme, _)) = self.config.git_url.split_once("://") {
            if !matches!(scheme, "http" | "https" | "ssh" | "git") {
                return Err(Error::InvalidName(format!(
                    "unsupported git URL scheme: {}",
                    scheme
                )));
            }
        }

        info!("Cloning {}...", self.config.git_url);

        // Clone with depth 1 for efficiency (we just need the latest).
        // Disable the ext transport as defence in depth.
        let mut args = vec!["-c", "protocol.ext.allow=never", "clone", "--depth", "1"];

        // Add branch if not default
        if !self.config.branch.is_empty()
            && self.config.branch != "master"
            && self.config.branch != "main"
        {
            args.extend_from_slice(&["--branch", &self.config.branch]);
        }

        let repo_dir_str = repo_dir.to_str().ok_or_else(|| {
            Error::Build(BuildError::GitCloneFailed {
                package: self.config.name.clone(),
                reason: format!("repository path is not valid UTF-8: {}", repo_dir.display()),
            })
        })?;
        // `--` terminates option parsing so a formula-supplied URL such as
        // `--upload-pack=...` cannot be interpreted as a git option.
        args.push("--");
        args.extend_from_slice(&[&self.config.git_url, repo_dir_str]);

        let status = self.command("git").args(&args).status().map_err(|e| {
            Error::Build(BuildError::GitCloneFailed {
                package: self.config.name.clone(),
                reason: e.to_string(),
            })
        })?;

        if !status.success() {
            return Err(Error::Build(BuildError::GitCloneFailed {
                package: self.config.name.clone(),
                reason: "git clone returned non-zero exit code".to_string(),
            }));
        }

        debug!("Repository cloned to {:?}", repo_dir);
        Ok(repo_dir)
    }

    /// Get the current commit SHA from the cloned repository
    fn get_commit_sha(&self, repo_dir: &Path) -> Result<(String, String)> {
        let output = self
            .command("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(repo_dir)
            .output()
            .map_err(|e| {
                Error::Build(BuildError::GitFailed {
                    package: self.config.name.clone(),
                    reason: e.to_string(),
                })
            })?;

        if !output.status.success() {
            return Err(Error::Build(BuildError::GitFailed {
                package: self.config.name.clone(),
                reason: "Failed to get commit SHA".to_string(),
            }));
        }

        let full_sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let short_sha: String = full_sha.chars().take(7).collect();

        Ok((full_sha, short_sha))
    }

    /// Build using detected build system
    fn run_build(&self, source_dir: &Path, short_sha: &str) -> Result<PathBuf> {
        let install_path = self
            .config
            .cellar
            .join(&self.config.name)
            .join(format!("HEAD-{}", short_sha));

        info!("Building in {:?}", source_dir);
        info!("Install path: {:?}", install_path);

        // Create install directory, remembering whether *we* created it so that
        // a failed build only removes a keg this call is responsible for.
        let created_install_dir = !install_path.exists();
        std::fs::create_dir_all(&install_path)?;

        let params = BuildParams {
            name: &self.config.name,
            prefix: &self.config.prefix,
            jobs: self.config.get_jobs(),
            cc: self.config.cc.as_deref(),
            cxx: self.config.cxx.as_deref(),
            path: sanitized_build_path(&self.config.prefix, &self.config.tool_deps),
            pkg_config_path: sanitized_pkg_config_path(&self.config.prefix, &self.config.tool_deps),
        };

        // HEAD builds also check for autogen.sh before configure
        if source_dir.join("autogen.sh").exists() && !source_dir.join("configure").exists() {
            if let Err(e) = run_autogen(&params, source_dir) {
                if created_install_dir {
                    remove_incomplete_install_dir(&install_path);
                }
                return Err(e);
            }
        }

        if let Err(e) = detect_and_build(&params, source_dir, &install_path) {
            if created_install_dir {
                remove_incomplete_install_dir(&install_path);
            }
            return Err(e);
        }

        Ok(install_path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn build_path_excludes_prefix_and_keeps_system_dirs_first() {
        let tmp = tempdir().unwrap();
        let prefix = tmp.path().join("prefix");
        std::fs::create_dir_all(prefix.join("bin")).unwrap();
        std::fs::create_dir_all(prefix.join("opt/cmake/bin")).unwrap();

        let inherited = std::env::join_paths([
            prefix.join("bin"),
            PathBuf::from("/usr/local/bin"),
            PathBuf::from("relative/bin"),
        ])
        .unwrap();

        let path =
            sanitized_build_path_from(&prefix, &["cmake".to_string()], Some(inherited.as_os_str()));
        let entries: Vec<PathBuf> = std::env::split_paths(&path).collect();

        assert_eq!(entries.first(), Some(&PathBuf::from("/usr/bin")));
        assert!(!entries.contains(&prefix.join("bin")));
        assert!(entries.contains(&prefix.join("opt/cmake/bin")));
        assert!(entries.contains(&PathBuf::from("/usr/local/bin")));
        assert!(!entries.iter().any(|p| p == Path::new("relative/bin")));
    }

    #[test]
    fn build_path_prepends_extra_but_still_excludes_prefix() {
        let tmp = tempdir().unwrap();
        let prefix = tmp.path().join("prefix");
        std::fs::create_dir_all(prefix.join("bin")).unwrap();
        let custom = tmp.path().join("custom/bin");
        std::fs::create_dir_all(&custom).unwrap();

        let extra = std::env::join_paths([custom.clone(), prefix.join("bin")]).unwrap();
        let path = sanitized_build_path_with(&prefix, &[], None, Some(extra.as_os_str()));
        let entries: Vec<PathBuf> = std::env::split_paths(&path).collect();

        assert_eq!(entries.first(), Some(&custom));
        assert!(!entries.contains(&prefix.join("bin")));
    }

    #[test]
    fn pkg_config_path_uses_only_declared_deps() {
        let tmp = tempdir().unwrap();
        let prefix = tmp.path().join("prefix");
        std::fs::create_dir_all(prefix.join("opt/openssl/lib/pkgconfig")).unwrap();
        std::fs::create_dir_all(prefix.join("opt/unused/lib/pkgconfig")).unwrap();

        let value =
            sanitized_pkg_config_path_from(&prefix, &["openssl".to_string()], None).unwrap();
        let entries: Vec<PathBuf> = std::env::split_paths(&value).collect();

        assert!(entries.contains(&prefix.join("opt/openssl/lib/pkgconfig")));
        assert!(!entries
            .iter()
            .any(|p| p.ends_with("opt/unused/lib/pkgconfig")));
    }

    #[test]
    fn pkg_config_path_excludes_inherited_prefix_entries() {
        let tmp = tempdir().unwrap();
        let prefix = tmp.path().join("prefix");
        let malicious = prefix.join("opt/evil/lib/pkgconfig");
        std::fs::create_dir_all(&malicious).unwrap();
        std::fs::create_dir_all(tmp.path().join("safe/pkgconfig")).unwrap();

        let inherited =
            std::env::join_paths([malicious.clone(), tmp.path().join("safe/pkgconfig")]).unwrap();
        let value =
            sanitized_pkg_config_path_from(&prefix, &[], Some(inherited.as_os_str())).unwrap();
        let entries: Vec<PathBuf> = std::env::split_paths(&value).collect();

        assert!(!entries.contains(&malicious));
        assert!(entries.contains(&tmp.path().join("safe/pkgconfig")));
    }

    #[test]
    fn pkg_config_path_is_none_without_deps() {
        let tmp = tempdir().unwrap();
        assert!(sanitized_pkg_config_path_from(tmp.path(), &[], None).is_none());
    }

    #[test]
    fn remove_incomplete_install_dir_deletes_only_the_keg() {
        let tmp = tempdir().unwrap();
        let keg = tmp.path().join("Cellar/pkg/1.0");
        std::fs::create_dir_all(keg.join("bin")).unwrap();
        std::fs::write(keg.join("bin/tool"), "partial").unwrap();

        remove_incomplete_install_dir(&keg);

        assert!(!keg.exists(), "failed build must not leave a keg behind");
        assert!(
            tmp.path().join("Cellar/pkg").exists(),
            "the package directory itself must be left alone"
        );
    }
}
