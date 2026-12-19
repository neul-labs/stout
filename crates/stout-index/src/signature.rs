//! Ed25519 signature verification for index integrity
//!
//! This module provides cryptographic verification of index data using Ed25519 signatures.
//! The signing flow is:
//! 1. Index server signs the index manifest with its private key
//! 2. Client downloads manifest + signature
//! 3. Client verifies signature using trusted public key
//! 4. If valid, index data is trusted

use crate::error::{Error, Result};
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::{debug, info, warn};

/// Default public key for stout-index (neul-labs/stout-index)
/// This key is used to verify the integrity and authenticity of index updates.
/// The corresponding private key is kept secure in GitHub Secrets.
pub const DEFAULT_PUBLIC_KEY_HEX: &str =
    "e58d628836f72ecc7f6964ba2b70523d7c1c46512441ef8eccf2fa55ad0258f2";

/// Build the canonical signed string for an index manifest.
///
/// This is the single source of truth for the signed payload and MUST match
/// the server-side signing implementation (see `docs/SECURITY.md`):
///
/// ```text
/// stout-index:v{version}:{index_sha256}:{signed_at}:{index_version}:{formula_count}:{cask_count}
/// ```
pub fn canonical_signed_string(
    version: u32,
    index_sha256: &str,
    signed_at: u64,
    index_version: &str,
    formula_count: usize,
    cask_count: usize,
) -> String {
    format!(
        "stout-index:v{}:{}:{}:{}:{}:{}",
        version, index_sha256, signed_at, index_version, formula_count, cask_count
    )
}

/// Signed manifest containing index metadata and signature
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignedManifest {
    /// Version of the manifest format
    pub version: u32,
    /// SHA-256 hash of the index database
    pub index_sha256: String,
    /// Timestamp when signed (Unix epoch seconds)
    pub signed_at: u64,
    /// Index version/commit
    pub index_version: String,
    /// Formula count
    pub formula_count: usize,
    /// Cask count (optional)
    pub cask_count: Option<usize>,
    /// Ed25519 signature of the manifest data (hex-encoded)
    pub signature: String,
}

/// Verifier for Ed25519 signatures
pub struct SignatureVerifier {
    /// Trusted public keys (can have multiple for key rotation)
    public_keys: Vec<VerifyingKey>,
    /// When set, reject manifests whose `signed_at` is older than this many
    /// seconds (replay protection). `None` means no freshness enforcement.
    max_age_seconds: Option<u64>,
}

impl SignatureVerifier {
    /// Create a new verifier with the default Homebrew public key
    pub fn new() -> Result<Self> {
        Self::with_public_key(DEFAULT_PUBLIC_KEY_HEX)
    }

    /// Create a verifier with a specific public key (hex-encoded)
    pub fn with_public_key(public_key_hex: &str) -> Result<Self> {
        let key = parse_public_key(public_key_hex)?;
        Ok(Self {
            public_keys: vec![key],
            max_age_seconds: None,
        })
    }

    /// Create a verifier with multiple trusted public keys
    pub fn with_public_keys(public_keys_hex: &[&str]) -> Result<Self> {
        let mut keys = Vec::with_capacity(public_keys_hex.len());
        for key_hex in public_keys_hex {
            keys.push(parse_public_key(key_hex)?);
        }
        Ok(Self {
            public_keys: keys,
            max_age_seconds: None,
        })
    }

    /// Enforce that a signed manifest is no older than `max_age_seconds`.
    pub fn with_max_age(mut self, max_age_seconds: u64) -> Self {
        self.max_age_seconds = Some(max_age_seconds);
        self
    }

    /// Reject a `signed_at` that is older than the configured max age (or, as a
    /// sanity check, implausibly far in the future).
    fn check_freshness(&self, signed_at: u64) -> Result<()> {
        let Some(max_age) = self.max_age_seconds else {
            return Ok(());
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        if signed_at > now.saturating_add(300) {
            return Err(Error::SignatureInvalid(format!(
                "manifest signed_at {signed_at} is in the future (now {now})"
            )));
        }
        let age = now.saturating_sub(signed_at);
        if age > max_age {
            return Err(Error::SignatureExpired(age, max_age));
        }
        Ok(())
    }

    /// Add a trusted public key
    pub fn add_public_key(&mut self, public_key_hex: &str) -> Result<()> {
        let key = parse_public_key(public_key_hex)?;
        self.public_keys.push(key);
        Ok(())
    }

    /// Get reference to the public keys for direct verification
    pub fn public_keys(&self) -> &[VerifyingKey] {
        &self.public_keys
    }

    /// Verify a signed manifest
    ///
    /// Returns true if the manifest signature is valid for any of the trusted keys
    pub fn verify_manifest(&self, manifest: &SignedManifest) -> Result<bool> {
        // Reconstruct the signed data (everything except the signature) using
        // the shared canonical formatter.
        let signed_data = canonical_signed_string(
            manifest.version,
            &manifest.index_sha256,
            manifest.signed_at,
            &manifest.index_version,
            manifest.formula_count,
            manifest.cask_count.unwrap_or(0),
        );

        debug!("Verifying signature for manifest");

        // Parse the signature
        let signature_bytes = hex::decode(&manifest.signature)
            .map_err(|e| Error::SignatureInvalid(format!("Invalid signature hex: {}", e)))?;

        let signature = Signature::from_slice(&signature_bytes)
            .map_err(|e| Error::SignatureInvalid(format!("Invalid signature format: {}", e)))?;

        // Try each public key
        for key in &self.public_keys {
            if key.verify(signed_data.as_bytes(), &signature).is_ok() {
                self.check_freshness(manifest.signed_at)?;
                info!("Manifest signature verified successfully");
                return Ok(true);
            }
        }

        warn!("Manifest signature verification failed");
        Ok(false)
    }

    /// Verify an index file against a manifest
    ///
    /// Checks that the file's SHA-256 matches the manifest's recorded hash
    pub fn verify_index_file(&self, manifest: &SignedManifest, index_path: &Path) -> Result<bool> {
        let file_hash = compute_file_sha256(index_path)?;

        if file_hash == manifest.index_sha256 {
            debug!("Index file hash matches manifest");
            Ok(true)
        } else {
            warn!(
                "Index file hash mismatch: expected {}, got {}",
                manifest.index_sha256, file_hash
            );
            Ok(false)
        }
    }

    /// Full verification: check both signature and file hash
    pub fn verify_full(
        &self,
        manifest: &SignedManifest,
        index_path: &Path,
    ) -> Result<VerificationResult> {
        let signature_valid = self.verify_manifest(manifest)?;
        let hash_valid = self.verify_index_file(manifest, index_path)?;

        Ok(VerificationResult {
            signature_valid,
            hash_valid,
            index_version: manifest.index_version.clone(),
            formula_count: manifest.formula_count,
            signed_at: manifest.signed_at,
        })
    }
}

impl Default for SignatureVerifier {
    fn default() -> Self {
        Self::new().expect("Default verifier should be valid")
    }
}

/// Result of full verification
#[derive(Debug, Clone)]
pub struct VerificationResult {
    /// Whether the Ed25519 signature is valid
    pub signature_valid: bool,
    /// Whether the index file hash matches
    pub hash_valid: bool,
    /// Index version from manifest
    pub index_version: String,
    /// Number of formulas in index
    pub formula_count: usize,
    /// When the manifest was signed
    pub signed_at: u64,
}

impl VerificationResult {
    /// Check if verification fully passed
    pub fn is_valid(&self) -> bool {
        self.signature_valid && self.hash_valid
    }
}

/// Parse a hex-encoded public key
fn parse_public_key(hex_key: &str) -> Result<VerifyingKey> {
    let key_bytes = hex::decode(hex_key)
        .map_err(|e| Error::SignatureInvalid(format!("Invalid public key hex: {}", e)))?;

    if key_bytes.len() != 32 {
        return Err(Error::SignatureInvalid(format!(
            "Public key must be 32 bytes, got {}",
            key_bytes.len()
        )));
    }

    let mut key_array = [0u8; 32];
    key_array.copy_from_slice(&key_bytes);

    VerifyingKey::from_bytes(&key_array)
        .map_err(|e| Error::SignatureInvalid(format!("Invalid public key: {}", e)))
}

/// Compute SHA-256 hash of a file, streaming it in fixed-size chunks.
pub fn compute_file_sha256(path: &Path) -> Result<String> {
    use std::io::Read;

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

/// Compute SHA-256 hash of data
pub fn compute_sha256(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    let hash = hasher.finalize();
    hex::encode(hash)
}

/// Trusted key configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrustedKeys {
    /// Primary public key (hex-encoded)
    pub primary: String,
    /// Additional trusted keys for rotation
    #[serde(default)]
    pub additional: Vec<String>,
    /// Minimum required signature age (to prevent replay attacks)
    #[serde(default)]
    pub max_age_seconds: Option<u64>,
}

impl TrustedKeys {
    /// Build a [`SignatureVerifier`] that trusts every key in this set
    /// (primary + additional rotation keys).
    pub fn verifier(&self) -> Result<SignatureVerifier> {
        let keys: Vec<&str> = std::iter::once(self.primary.as_str())
            .chain(self.additional.iter().map(|k| k.as_str()))
            .collect();
        let mut verifier = SignatureVerifier::with_public_keys(&keys)?;
        if let Some(max_age) = self.max_age_seconds {
            verifier = verifier.with_max_age(max_age);
        }
        Ok(verifier)
    }
}

impl Default for TrustedKeys {
    fn default() -> Self {
        Self {
            primary: DEFAULT_PUBLIC_KEY_HEX.to_string(),
            additional: vec![],
            max_age_seconds: Some(86400 * 7), // 7 days
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;

    #[test]
    fn test_compute_sha256() {
        let hash = compute_sha256(b"hello world");
        assert_eq!(
            hash,
            "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9"
        );
    }

    #[test]
    fn test_verification_result() {
        let result = VerificationResult {
            signature_valid: true,
            hash_valid: true,
            index_version: "test".to_string(),
            formula_count: 100,
            signed_at: 0,
        };
        assert!(result.is_valid());

        let invalid = VerificationResult {
            signature_valid: false,
            hash_valid: true,
            index_version: "test".to_string(),
            formula_count: 100,
            signed_at: 0,
        };
        assert!(!invalid.is_valid());
    }

    /// Build a signed manifest with a generated keypair.
    fn sign_manifest(signing_key: &SigningKey, manifest: &mut SignedManifest) {
        let data = canonical_signed_string(
            manifest.version,
            &manifest.index_sha256,
            manifest.signed_at,
            &manifest.index_version,
            manifest.formula_count,
            manifest.cask_count.unwrap_or(0),
        );
        use ed25519_dalek::Signer;
        manifest.signature = hex::encode(signing_key.sign(data.as_bytes()).to_bytes());
    }

    fn sample_manifest() -> SignedManifest {
        SignedManifest {
            version: 1,
            index_sha256: "ab".repeat(32),
            signed_at: 1_700_000_000,
            index_version: "2024.01.01".to_string(),
            formula_count: 7500,
            cask_count: Some(5000),
            signature: String::new(),
        }
    }

    #[test]
    fn test_canonical_string_matches_documented_format() {
        assert_eq!(
            canonical_signed_string(1, "abc", 42, "v1", 7, 3),
            "stout-index:v1:abc:42:v1:7:3"
        );
    }

    #[test]
    fn test_valid_signature_accepted() {
        // Deterministic keypair from a fixed seed (no RNG dependency needed).
        let signing_key = SigningKey::from_bytes(&[7u8; 32]);
        let public_hex = hex::encode(signing_key.verifying_key().to_bytes());
        let verifier = SignatureVerifier::with_public_key(&public_hex).unwrap();

        let mut manifest = sample_manifest();
        sign_manifest(&signing_key, &mut manifest);

        assert!(verifier.verify_manifest(&manifest).unwrap());
    }

    #[test]
    fn test_tampered_manifest_rejected() {
        let signing_key = SigningKey::from_bytes(&[9u8; 32]);
        let public_hex = hex::encode(signing_key.verifying_key().to_bytes());
        let verifier = SignatureVerifier::with_public_key(&public_hex).unwrap();

        let mut manifest = sample_manifest();
        sign_manifest(&signing_key, &mut manifest);
        assert!(verifier.verify_manifest(&manifest).unwrap());

        // Change the signed payload without re-signing.
        manifest.index_sha256 = "cd".repeat(32);
        assert!(!verifier.verify_manifest(&manifest).unwrap());

        // Changing the formula count must also invalidate the signature.
        let mut manifest2 = sample_manifest();
        sign_manifest(&signing_key, &mut manifest2);
        manifest2.formula_count += 1;
        assert!(!verifier.verify_manifest(&manifest2).unwrap());
    }

    #[test]
    fn test_max_age_rejects_stale_signature() {
        let signing_key = SigningKey::from_bytes(&[11u8; 32]);
        let public_hex = hex::encode(signing_key.verifying_key().to_bytes());

        // sample_manifest() uses a long-past signed_at (1_700_000_000).
        let mut manifest = sample_manifest();
        sign_manifest(&signing_key, &mut manifest);

        let permissive = SignatureVerifier::with_public_key(&public_hex).unwrap();
        assert!(permissive.verify_manifest(&manifest).unwrap());

        let strict = SignatureVerifier::with_public_key(&public_hex)
            .unwrap()
            .with_max_age(60);
        assert!(matches!(
            strict.verify_manifest(&manifest),
            Err(Error::SignatureExpired(_, 60))
        ));
    }

    #[test]
    fn test_max_age_accepts_fresh_signature() {
        let signing_key = SigningKey::from_bytes(&[12u8; 32]);
        let public_hex = hex::encode(signing_key.verifying_key().to_bytes());

        let mut manifest = sample_manifest();
        manifest.signed_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        sign_manifest(&signing_key, &mut manifest);

        let strict = SignatureVerifier::with_public_key(&public_hex)
            .unwrap()
            .with_max_age(3600);
        assert!(strict.verify_manifest(&manifest).unwrap());
    }

    #[test]
    fn test_wrong_key_rejected() {
        let signing_key = SigningKey::from_bytes(&[3u8; 32]);
        let other_key = SigningKey::from_bytes(&[4u8; 32]);
        let verifier =
            SignatureVerifier::with_public_key(&hex::encode(other_key.verifying_key().to_bytes()))
                .unwrap();

        let mut manifest = sample_manifest();
        sign_manifest(&signing_key, &mut manifest);
        assert!(!verifier.verify_manifest(&manifest).unwrap());
    }

    #[test]
    fn test_trusted_keys_verifier() {
        let signing_key = SigningKey::from_bytes(&[11u8; 32]);
        let keys = TrustedKeys {
            primary: hex::encode(signing_key.verifying_key().to_bytes()),
            additional: vec![],
            max_age_seconds: Some(100),
        };
        let verifier = keys.verifier().unwrap();

        // A freshly signed manifest verifies under the configured max age.
        let mut fresh = sample_manifest();
        fresh.signed_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        sign_manifest(&signing_key, &mut fresh);
        assert!(verifier.verify_manifest(&fresh).unwrap());

        // The same key set rejects a stale (replayable) manifest.
        let mut stale = sample_manifest();
        sign_manifest(&signing_key, &mut stale);
        assert!(matches!(
            verifier.verify_manifest(&stale),
            Err(Error::SignatureExpired(_, 100))
        ));
    }
}
