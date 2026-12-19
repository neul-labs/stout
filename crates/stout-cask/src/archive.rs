//! Shared archive extraction and artifact discovery.
//!
//! Every platform installer extracts an archive into a temporary directory and
//! then looks for a known artifact inside it. Keeping both steps here ensures
//! the validation applied before extraction (member names, symlink targets)
//! and the traversal rules used afterwards cannot drift between platforms.

use crate::download::ArtifactType;
use crate::error::{Error, Result};
use crate::{
    extract_tar_gz_safely, is_within, remove_temp_dir, validate_archive_members, validate_token,
    verify_extracted_tree,
};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// Build a unique per-token temp directory, validating the token first.
///
/// The directory name is random rather than `stout-<token>` so another local
/// user cannot pre-create it (as a symlink or with planted contents) and
/// influence what gets installed. Callers wrap the returned path in
/// [`crate::TempDirGuard`] for cleanup.
pub(crate) fn token_temp_dir(token: &str) -> Result<PathBuf> {
    validate_token(token)?;
    let base = std::env::temp_dir();
    let path = tempfile::Builder::new()
        .prefix(&format!("stout-{}-", token))
        .tempdir_in(&base)?
        .keep();
    if !is_within(&path, &base) || path == base {
        let _ = remove_temp_dir(&path);
        return Err(Error::InvalidInput(format!(
            "unsafe temp directory for token '{}'",
            token
        )));
    }
    Ok(path)
}

/// Validate and extract `archive` of `kind` into `dest`.
///
/// Member names are rejected before extraction when a system tool is used, the
/// gzipped tarball path goes through the in-process hardened extractor, and the
/// extracted tree is verified for symlink escapes in every case.
pub(crate) fn extract_archive(archive: &Path, kind: ArtifactType, dest: &Path) -> Result<()> {
    match kind {
        ArtifactType::TarGz => {
            // In-process, symlink-aware extraction. `tar::Archive::unpack`
            // would create symlinks with their raw target, letting a later
            // member write through them and escape the temp directory.
            extract_tar_gz_safely(archive, dest)?;
        }
        ArtifactType::Zip => {
            // Reject hostile member names before extracting anything.
            validate_archive_members("unzip", &["-Z1"], archive, dest)?;
            run_extract_tool("unzip", &["-q", "-o"], archive, "-d", dest, "Unzip failed")?;
        }
        ArtifactType::TarBz2 | ArtifactType::TarXz => {
            validate_archive_members("tar", &["-tf"], archive, dest)?;
            let flag = if kind == ArtifactType::TarBz2 {
                "-xjf"
            } else {
                "-xJf"
            };
            run_extract_tool("tar", &[flag], archive, "-C", dest, "Extract failed")?;
        }
        _ => {
            return Err(Error::UnsupportedPlatform(
                "Unknown archive type".to_string(),
            ))
        }
    }

    // Refuse symlinks that point outside the extraction directory.
    verify_extracted_tree(dest)
}

fn run_extract_tool(
    cmd: &str,
    args: &[&str],
    archive: &Path,
    dest_flag: &str,
    dest: &Path,
    failure: &str,
) -> Result<()> {
    let output = stout_util::tool_command(cmd)
        .args(args)
        .arg(archive)
        .arg(dest_flag)
        .arg(dest)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| Error::CommandFailed {
            cmd: cmd.to_string(),
            message: e.to_string(),
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(Error::InstallFailed(format!("{}: {}", failure, stderr)));
    }
    Ok(())
}

/// Recursively find the first file whose extension matches `ext`.
///
/// Symlinks are never followed or returned: an archive can contain a link back
/// to an ancestor (`sub/up -> ..`) that would recurse forever, and following
/// links could escape the extraction directory.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn find_file_by_extension(dir: &Path, ext: &str) -> Result<Option<PathBuf>> {
    let suffix = format!(".{}", ext);
    for entry in walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if path.extension().is_some_and(|file_ext| file_ext == ext)
            || path.to_string_lossy().ends_with(&suffix)
        {
            return Ok(Some(path.to_path_buf()));
        }
    }
    Ok(None)
}

/// Recursively find the first regular file named exactly `name`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn find_file_recursive(dir: &Path, name: &str) -> Result<Option<PathBuf>> {
    for entry in walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        if entry.file_type().is_file() && entry.file_name().to_string_lossy() == name {
            return Ok(Some(entry.path().to_path_buf()));
        }
    }
    Ok(None)
}

/// Find an executable in `dir`, preferring `preferred_name`.
///
/// The preferred name wins even when it appears later in the tree; only when it
/// is absent does the first executable found get returned. Symlinks are skipped.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn find_executable(dir: &Path, preferred_name: &str) -> Result<Option<PathBuf>> {
    let mut fallback = None;
    for entry in walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        if !entry.file_type().is_file() || !is_executable(entry.path()) {
            continue;
        }
        if entry
            .file_name()
            .to_string_lossy()
            .eq_ignore_ascii_case(preferred_name)
        {
            return Ok(Some(entry.path().to_path_buf()));
        }
        fallback.get_or_insert_with(|| entry.path().to_path_buf());
    }
    Ok(fallback)
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|metadata| metadata.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}
