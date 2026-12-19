//! Small helpers shared between CLI commands.

use anyhow::{Context, Result};

/// Get the remote HEAD SHA without cloning (uses `git ls-remote`).
pub(crate) fn get_remote_head_sha(url: &str, branch: &Option<String>) -> Result<String> {
    let branch = branch.as_deref().unwrap_or("HEAD");
    // The URL and branch come from formula metadata. Reject option-like values
    // and terminate option parsing so they cannot be interpreted as git flags.
    if url.starts_with('-') || branch.starts_with('-') {
        anyhow::bail!("refusing unsafe git URL/branch");
    }

    let output = std::process::Command::new("git")
        .args(["ls-remote", "--", url, branch])
        .output()
        .context("git ls-remote failed")?;

    if !output.status.success() {
        anyhow::bail!("git ls-remote returned non-zero exit code");
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let sha = stdout
        .split_whitespace()
        .next()
        .ok_or_else(|| anyhow::anyhow!("No SHA in git ls-remote output"))?;

    Ok(sha.to_string())
}

/// Format bytes as a human-readable string.
pub(crate) fn format_bytes(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;

    if bytes >= GB {
        format!("{:.2} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.2} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.2} KB", bytes as f64 / KB as f64)
    } else {
        format!("{} bytes", bytes)
    }
}
