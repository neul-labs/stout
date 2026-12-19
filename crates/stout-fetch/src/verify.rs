//! Checksum verification

use crate::error::{Error, Result};
use std::path::Path;

/// Verify a file's SHA256 checksum
pub fn verify_sha256(path: impl AsRef<Path>, expected: &str) -> Result<()> {
    let path = path.as_ref();
    let actual = stout_util::sha256_file(path)?;
    if actual != expected {
        return Err(Error::ChecksumMismatch {
            path: path.display().to_string(),
            expected: expected.to_string(),
            actual,
        });
    }
    Ok(())
}

/// Calculate SHA256 of bytes
#[allow(dead_code)] // used by tests and external callers
pub fn sha256_bytes(data: &[u8]) -> String {
    stout_util::sha256_bytes(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sha256_bytes() {
        let hash = sha256_bytes(b"hello world");
        assert_eq!(
            hash,
            "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9"
        );
    }
}
