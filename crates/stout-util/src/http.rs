//! Size-capped HTTP body helpers.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Maximum size of a single downloaded artifact (2 GiB).
pub const MAX_DOWNLOAD_SIZE: u64 = 2 * 1024 * 1024 * 1024;

/// Abort a body read when no chunk arrives for this long. This bounds a
/// stalled server without imposing a total deadline that would kill a slow
/// but progressing transfer.
const STALL_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("payload of {len} bytes exceeds the {max}-byte limit")]
    TooLarge { len: u64, max: u64 },
    #[error("no data received for {0:?}")]
    Stalled(Duration),
    #[error("HTTP configuration error: {0}")]
    Config(String),
    #[error(transparent)]
    Http(#[from] reqwest::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Stream a response body into memory, aborting as soon as `max` bytes have
/// been exceeded rather than buffering the whole body first.
pub async fn read_capped(mut response: reqwest::Response, max: u64) -> Result<Vec<u8>, Error> {
    if let Some(len) = response.content_length() {
        if len > max {
            return Err(Error::TooLarge { len, max });
        }
    }
    let mut out = Vec::new();
    loop {
        let Some(chunk) = tokio::time::timeout(STALL_TIMEOUT, response.chunk())
            .await
            .map_err(|_| Error::Stalled(STALL_TIMEOUT))??
        else {
            break;
        };
        if out.len() as u64 + chunk.len() as u64 > max {
            return Err(Error::TooLarge {
                len: out.len() as u64 + chunk.len() as u64,
                max,
            });
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// Read a reader fully into memory, failing if it produces more than `max`
/// bytes.
///
/// Unlike `Read::take(max)`, which silently reports EOF at the cap, this reads
/// one byte past the limit so an oversized payload is detected and rejected
/// instead of being truncated.
pub fn read_all_capped<R: Read>(reader: R, max: u64) -> Result<Vec<u8>, Error> {
    let mut out = Vec::new();
    reader.take(max + 1).read_to_end(&mut out)?;
    if out.len() as u64 > max {
        return Err(Error::TooLarge {
            len: out.len() as u64,
            max,
        });
    }
    Ok(out)
}

/// Environment variable pointing at a custom PEM CA bundle.
pub const CA_BUNDLE_ENV: &str = "STOUT_CA_BUNDLE";

/// Compatible names checked when `STOUT_CA_BUNDLE` is unset.
///
/// `SSL_CERT_FILE` is what curl and OpenSSL-based tooling already honour, so
/// enterprises that ship a CA bundle for those tools get it for free.
const COMPAT_CA_BUNDLE_ENVS: &[&str] = &["SSL_CERT_FILE"];

/// Proxy variables reqwest consumes automatically (upper- and lower-case).
///
/// reqwest enables its system-proxy matcher by default, so stout does not add
/// proxies itself. It does validate configured values, however: silently
/// ignoring a malformed proxy would send traffic around a corporate proxy the
/// operator believes is in use, so an invalid value fails closed.
const PROXY_ENVS: &[&str] = &[
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "ALL_PROXY",
    "all_proxy",
];

/// Build an HTTP client honoring the environment's proxy and CA settings.
///
/// - Proxies: `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY` and `NO_PROXY` are
///   honoured by reqwest. A malformed value is an error.
/// - CA bundle: `STOUT_CA_BUNDLE` (or `SSL_CERT_FILE`) is added to the trusted
///   roots. The file must exist and contain at least one PEM certificate;
///   otherwise construction fails rather than silently falling back to the
///   public roots.
///
/// Precedence for the CA bundle: `STOUT_CA_BUNDLE` wins over `SSL_CERT_FILE`.
pub fn client_builder() -> Result<reqwest::ClientBuilder, Error> {
    crate::install_crypto_provider();
    let builder = reqwest::Client::builder();
    let builder = with_ca_bundle(builder, configured_ca_bundle().as_deref())?;
    validate_proxy_env()?;
    Ok(builder)
}

fn configured_ca_bundle() -> Option<PathBuf> {
    std::iter::once(CA_BUNDLE_ENV)
        .chain(COMPAT_CA_BUNDLE_ENVS.iter().copied())
        .filter_map(std::env::var_os)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .next()
}

fn with_ca_bundle(
    mut builder: reqwest::ClientBuilder,
    path: Option<&Path>,
) -> Result<reqwest::ClientBuilder, Error> {
    let Some(path) = path else {
        return Ok(builder);
    };
    let pem = std::fs::read(path)
        .map_err(|e| Error::Config(format!("cannot read CA bundle {}: {e}", path.display())))?;
    let certificates = reqwest::Certificate::from_pem_bundle(&pem)
        .map_err(|e| Error::Config(format!("invalid CA bundle {}: {e}", path.display())))?;
    if certificates.is_empty() {
        return Err(Error::Config(format!(
            "CA bundle {} contains no PEM certificates",
            path.display()
        )));
    }
    for certificate in certificates {
        builder = builder.add_root_certificate(certificate);
    }
    Ok(builder)
}

fn validate_proxy_env() -> Result<(), Error> {
    for name in PROXY_ENVS {
        let Ok(value) = std::env::var(name) else {
            continue;
        };
        validate_proxy(name, &value)?;
    }
    Ok(())
}

fn validate_proxy(name: &str, value: &str) -> Result<(), Error> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(());
    }
    reqwest::Proxy::all(value)
        .map(|_| ())
        .map_err(|e| Error::Config(format!("invalid {name} value: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_CA_PEM: &str = concat!(
        "-----BEGIN CERTIFICATE-----\n",
        "MIICvjCCAaagAwIBAgIUBW58wAwwX0j3kYFn/hoV0B32gKAwDQYJKoZIhvcNAQEL\n",
        "BQAwGDEWMBQGA1UEAwwNc3RvdXQtdGVzdC1jYTAgFw0yNjEyMTExOTM3MzhaGA8y\n",
        "MTI2MTExNzE5MzczOFowGDEWMBQGA1UEAwwNc3RvdXQtdGVzdC1jYTCCASIwDQYJ\n",
        "KoZIhvcNAQEBBQADggEPADCCAQoCggEBAMZuaEy1JPCCqLHKd8tsDb3zP3DOem70\n",
        "Qft+P0pWq4bTQcPCroQPtUmAjFoPleMHlFOxsGa1CE3+23HZHe1aibBRpaC48/7Y\n",
        "39OdnNjNtuJzryG/5V36U/uiYc7jJ5bpkuIaMoZDEUBomWyK36FnOtKFWq4xysFL\n",
        "W4epb9GW8upZdYAB1v7pOlpZywjLZXN0o0tjB3C2Yp9svkRDtbywBIl58CJhaXMe\n",
        "L0NlA7LENTxlz4kZCjvEfy7KFlw7Fta5ZSNoKimrJmnVhrArbIGv4D5LozimQ6qz\n",
        "kM8qKKTuC/8uoMTTlnftP5+R74dZTQfVgy8jJtiY/TQiQc4nWLT+jm0CAwEAATAN\n",
        "BgkqhkiG9w0BAQsFAAOCAQEASCncKsl3tP/bUsbCrXA8PmxH9iju76YPn1ifGV/I\n",
        "aYgLUkM71MtscRf97V0NAFpY458sb0n4JCX2grRoxvYZX4+UsHugYCtBQpBmGsUi\n",
        "9nqGhNv+NyI1kWshEnx5BxKGRQ4O+JDEw7sByuxJQGqg/q7t6VOuV5RtMgoDde/E\n",
        "DAtOtC3hHJQ+paolSzIUe+DmpueMxxoa5EYHZacpOU9/qZusPIYhOkTG1+Q77C4N\n",
        "Hv4A9f04IrHko12NyP+T8jKRTQH0nFiW5XL4cnvUguCrPalzuEgbM7ZWvfPTMXV3\n",
        "itRDOtQpj+lqhSPRPGFPB/cX25THHZXet1o3/SR9hDOTWw==\n",
        "-----END CERTIFICATE-----\n",
    );

    #[test]
    fn test_missing_ca_bundle_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("missing.pem");
        let err = with_ca_bundle(reqwest::Client::builder(), Some(&missing)).unwrap_err();
        assert!(err.to_string().contains("cannot read CA bundle"), "{err}");
    }

    #[test]
    fn test_invalid_ca_bundle_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("bad.pem");
        std::fs::write(&path, b"not a certificate").unwrap();
        let err = with_ca_bundle(reqwest::Client::builder(), Some(&path)).unwrap_err();
        assert!(err.to_string().contains("CA bundle"), "{err}");
    }

    #[test]
    fn test_no_ca_bundle_leaves_builder_untouched() {
        assert!(with_ca_bundle(reqwest::Client::builder(), None).is_ok());
    }

    #[test]
    fn test_empty_proxy_values_are_ignored() {
        assert!(validate_proxy("HTTPS_PROXY", "").is_ok());
        assert!(validate_proxy("HTTPS_PROXY", "   ").is_ok());
    }

    #[test]
    fn test_invalid_proxy_is_an_error() {
        let err = validate_proxy("HTTPS_PROXY", "http://[not-a-host").unwrap_err();
        assert!(err.to_string().contains("invalid HTTPS_PROXY"), "{err}");
    }

    #[test]
    fn test_valid_proxy_is_accepted() {
        assert!(validate_proxy("HTTPS_PROXY", "http://proxy.example:3128").is_ok());
        assert!(validate_proxy("ALL_PROXY", "proxy.example:3128").is_ok());
    }

    #[test]
    fn test_valid_ca_bundle_is_accepted() {
        crate::install_crypto_provider();
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("ca.pem");
        std::fs::write(&path, TEST_CA_PEM).unwrap();
        with_ca_bundle(reqwest::Client::builder(), Some(&path))
            .map(drop)
            .unwrap();
    }

    #[test]
    fn test_empty_ca_bundle_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("empty.pem");
        std::fs::write(&path, b"").unwrap();
        assert!(with_ca_bundle(reqwest::Client::builder(), Some(&path)).is_err());
    }
}
