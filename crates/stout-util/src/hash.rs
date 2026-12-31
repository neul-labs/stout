//! SHA-256 helpers.

use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::Path;

/// Hex-encoded SHA-256 of a byte slice.
pub fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Hex-encoded SHA-256 of a file, streamed in fixed-size chunks so
/// multi-gigabyte bottles never have to be resident in memory.
pub fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Whether `compressed` matches the expected hex digest, case-insensitively.
///
/// Index `json_hash` values cover the compressed `.json.zst` bytes, so callers
/// must pass the bytes as received rather than the decompressed document.
pub fn json_hash_matches(compressed: &[u8], expected: &str) -> bool {
    sha256_bytes(compressed).eq_ignore_ascii_case(expected)
}
