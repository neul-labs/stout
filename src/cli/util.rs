//! Small helpers shared between CLI commands.

use anyhow::{Context, Result};

/// Get the remote HEAD SHA without cloning (uses `git ls-remote`).
pub(crate) fn get_remote_head_sha(url: &str, branch: &Option<String>) -> Result<String> {
    let branch = branch.as_deref().unwrap_or("HEAD");
    if url.starts_with('-') || branch.starts_with('-') {
        anyhow::bail!("refusing unsafe git URL/branch");
    }

    // `git` supports transports that execute arbitrary commands (`ext::`), and
    // this helper runs on read-only commands such as `outdated`/`upgrade`.
    // Restrict URLs to normal network transports and disable the ext protocol.
    if url.starts_with("ext::") {
        anyhow::bail!("refusing unsafe git transport in URL");
    }
    if let Some((scheme, _)) = url.split_once("://") {
        if !matches!(scheme, "http" | "https" | "ssh" | "git") {
            anyhow::bail!("refusing unsupported git URL scheme '{}'", scheme);
        }
    }

    let output = std::process::Command::new("git")
        .args([
            "-c",
            "protocol.ext.allow=never",
            "-c",
            "protocol.file.allow=user",
            "ls-remote",
            "--",
            url,
            branch,
        ])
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_ext_transport() {
        let err = get_remote_head_sha("ext::sh -c 'touch /tmp/pwned'", &None).unwrap_err();
        assert!(err.to_string().contains("transport"));
    }

    #[test]
    fn rejects_unsupported_scheme() {
        let err = get_remote_head_sha("ftp://example.com/repo", &None).unwrap_err();
        assert!(err.to_string().contains("scheme"));
    }

    #[test]
    fn rejects_option_like_values() {
        assert!(get_remote_head_sha("--upload-pack=evil", &None).is_err());
        assert!(get_remote_head_sha("https://example.com/r.git", &Some("-x".into())).is_err());
    }
}
