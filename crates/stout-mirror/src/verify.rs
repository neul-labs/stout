//! Signature verification helpers for mirrors.
//!
//! Reuses `stout-index`'s canonical Ed25519 signing scheme so that a mirror
//! preserves and re-verifies the upstream signature, and can optionally verify
//! an enterprise mirror signature.

use crate::error::{Error, Result};
use crate::manifest::UpstreamSignature;

/// Reconstruct the canonical signed manifest from a stored upstream signature.
fn signed_manifest_from(sig: &UpstreamSignature) -> stout_index::SignedManifest {
    stout_index::SignedManifest {
        version: 1,
        index_sha256: sig.index_sha256.clone(),
        signed_at: sig.signed_at,
        index_version: sig.index_version.clone(),
        formula_count: sig.formula_count as usize,
        cask_count: Some(sig.cask_count as usize),
        signature: sig.signature.clone(),
    }
}

/// Verify a preserved upstream signature against the default trusted key.
///
/// Freshness is intentionally not enforced here: the signature covers a
/// snapshot of the upstream index that a mirror may serve long after it was
/// produced (including air-gapped mirrors). Applying the 7-day upstream
/// freshness window would make every mirror built from an older index
/// unusable. Replay protection applies to the mirror's own signature
/// ([`verify_mirror_signature`]), which is produced when the mirror is built.
pub fn verify_upstream_signature(sig: &UpstreamSignature) -> Result<()> {
    let manifest = signed_manifest_from(sig);
    let keys = stout_index::TrustedKeys {
        max_age_seconds: None,
        ..stout_index::TrustedKeys::default()
    };
    let verifier = keys.verifier()?;
    if verifier.verify_manifest(&manifest)? {
        Ok(())
    } else {
        Err(Error::SignatureInvalid(
            "upstream_signature signature did not verify against any trusted key".to_string(),
        ))
    }
}

/// Parse and verify an enterprise `mirror_signature` (a JSON-encoded
/// `SignedManifest`). Fails loudly if the value is present but unverifiable.
pub fn verify_mirror_signature(raw: &str) -> Result<()> {
    let manifest: stout_index::SignedManifest = serde_json::from_str(raw).map_err(|e| {
        Error::SignatureInvalid(format!(
            "mirror_signature is not a valid signed manifest: {e}"
        ))
    })?;
    verify_signed_manifest(&manifest, "mirror_signature")
}

fn verify_signed_manifest(manifest: &stout_index::SignedManifest, source: &str) -> Result<()> {
    // Use the default trusted key set, which enforces the 7-day freshness
    // window so an old signature cannot be replayed indefinitely.
    let verifier = stout_index::TrustedKeys::default().verifier()?;
    if verifier.verify_manifest(manifest)? {
        Ok(())
    } else {
        Err(Error::SignatureInvalid(format!(
            "{source} signature did not verify against any trusted key"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bogus() -> UpstreamSignature {
        UpstreamSignature {
            index_sha256: "00".repeat(32),
            signature: "00".repeat(64),
            signed_at: 1,
            index_version: "test".to_string(),
            formula_count: 1,
            cask_count: 0,
        }
    }

    #[test]
    fn rejects_invalid_upstream_signature() {
        assert!(matches!(
            verify_upstream_signature(&bogus()),
            Err(Error::SignatureInvalid(_)) | Err(Error::Index(_))
        ));
    }

    #[test]
    fn rejects_malformed_mirror_signature() {
        assert!(matches!(
            verify_mirror_signature("not json"),
            Err(Error::SignatureInvalid(_))
        ));
    }
}
