//! Tests for stout-fetch

use crate::cache::DownloadCache;
use crate::client::BottleSpec;
use crate::error::Error;
use crate::progress::ProgressReporter;
use crate::verify::{sha256_bytes, verify_sha256};
use tempfile::tempdir;

// ============================================================================
// DownloadCache tests
// ============================================================================

#[test]
fn test_cache_new() {
    let tmp = tempdir().unwrap();
    let cache = DownloadCache::new(tmp.path());
    assert_eq!(cache.cache_dir(), tmp.path());
}

#[test]
fn test_cache_bottle_path() {
    let tmp = tempdir().unwrap();
    let cache = DownloadCache::new(tmp.path());

    let path = cache
        .bottle_path("wget", "1.24.5", "x86_64_linux", 0, "src")
        .unwrap();
    assert!(path
        .to_string_lossy()
        .contains("wget-1.24.5-x86_64_linux.r0."));
    assert!(path.to_string_lossy().ends_with(".tar.gz"));
    assert!(path.to_string_lossy().contains("downloads"));
}

#[test]
fn test_cache_has_bottle_empty() {
    let tmp = tempdir().unwrap();
    let cache = DownloadCache::new(tmp.path());

    assert!(!cache.has_bottle("wget", "1.0.0", "x86_64_linux", 0, "src"));
}

#[test]
fn test_cache_get_bottle() {
    let tmp = tempdir().unwrap();
    let cache = DownloadCache::new(tmp.path());

    let data = b"test bottle content";
    let path = cache
        .bottle_path("wget", "1.0.0", "x86_64_linux", 0, "src")
        .unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, data).unwrap();

    assert!(cache.has_bottle("wget", "1.0.0", "x86_64_linux", 0, "src"));

    let got = cache
        .get_bottle("wget", "1.0.0", "x86_64_linux", 0, "src")
        .unwrap();
    assert_eq!(got.as_deref(), Some(path.as_path()));
    assert_eq!(std::fs::read(&path).unwrap(), data);
}

#[test]
fn test_cache_get_missing() {
    let tmp = tempdir().unwrap();
    let cache = DownloadCache::new(tmp.path());

    let got = cache
        .get_bottle("nonexistent", "1.0.0", "x86_64_linux", 0, "src")
        .unwrap();
    assert!(got.is_none());
}

#[test]
fn test_cache_remove_bottle() {
    let tmp = tempdir().unwrap();
    let cache = DownloadCache::new(tmp.path());

    let path = cache
        .bottle_path("wget", "1.0.0", "x86_64_linux", 0, "src")
        .unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, b"test").unwrap();
    assert!(cache.has_bottle("wget", "1.0.0", "x86_64_linux", 0, "src"));

    cache
        .remove_bottle("wget", "1.0.0", "x86_64_linux", 0, "src")
        .unwrap();
    assert!(!cache.has_bottle("wget", "1.0.0", "x86_64_linux", 0, "src"));
}

#[test]
fn test_cache_remove_nonexistent() {
    let tmp = tempdir().unwrap();
    let cache = DownloadCache::new(tmp.path());

    // Should not fail when removing non-existent bottle
    let result = cache.remove_bottle("nonexistent", "1.0.0", "x86_64_linux", 0, "src");
    assert!(result.is_ok());
}

#[test]
fn test_cache_revision_separates_entries() {
    let tmp = tempdir().unwrap();
    let cache = DownloadCache::new(tmp.path());

    let r0 = cache
        .bottle_path("wget", "1.0.0", "linux", 0, "src")
        .unwrap();
    let r1 = cache
        .bottle_path("wget", "1.0.0", "linux", 1, "src")
        .unwrap();

    // Same version but different revisions must not collide.
    assert_ne!(r0, r1);
    std::fs::create_dir_all(r0.parent().unwrap()).unwrap();
    std::fs::write(&r0, b"rev0").unwrap();
    std::fs::write(&r1, b"rev1").unwrap();
    assert!(r0.exists() && r1.exists());
    assert_eq!(std::fs::read(&r0).unwrap(), b"rev0");
    assert_eq!(std::fs::read(&r1).unwrap(), b"rev1");

    // Removing one revision leaves the other intact.
    cache
        .remove_bottle("wget", "1.0.0", "linux", 0, "src")
        .unwrap();
    assert!(!r0.exists());
    assert!(r1.exists());
}

#[test]
fn test_cache_source_separates_entries() {
    let tmp = tempdir().unwrap();
    let cache = DownloadCache::new(tmp.path());

    let from_a = cache
        .bottle_path("wget", "1.0.0", "linux", 0, "sha256:aaaa")
        .unwrap();
    let from_b = cache
        .bottle_path("wget", "1.0.0", "linux", 0, "sha256:bbbb")
        .unwrap();

    // Same name/version/revision but different content must not collide.
    assert_ne!(from_a, from_b);

    std::fs::create_dir_all(from_a.parent().unwrap()).unwrap();
    std::fs::write(&from_a, b"a").unwrap();
    assert!(cache.has_bottle("wget", "1.0.0", "linux", 0, "sha256:aaaa"));
    assert!(!cache.has_bottle("wget", "1.0.0", "linux", 0, "sha256:bbbb"));
}

#[test]
fn test_cache_records_verified_hash() {
    let tmp = tempdir().unwrap();
    let cache = DownloadCache::new(tmp.path());
    let digest = sha256_bytes(b"bottle bytes");

    let path = cache
        .bottle_path("wget", "1.0.0", "x86_64_linux", 0, "sha256:src")
        .unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, b"bottle bytes").unwrap();

    assert_eq!(cache.recorded_hash(&path), None);
    cache.record_verified_hash(&path, &digest).unwrap();
    assert_eq!(cache.recorded_hash(&path).as_deref(), Some(digest.as_str()));

    // Removing the entry also drops the sidecar.
    cache
        .remove_bottle("wget", "1.0.0", "x86_64_linux", 0, "sha256:src")
        .unwrap();
    assert_eq!(cache.recorded_hash(&path), None);
}

#[test]
fn test_cache_rejects_malformed_hash() {
    let tmp = tempdir().unwrap();
    let cache = DownloadCache::new(tmp.path());
    let path = cache
        .bottle_path("wget", "1.0.0", "linux", 0, "src")
        .unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, b"x").unwrap();

    assert!(cache.record_verified_hash(&path, "not-a-hash").is_err());
    assert_eq!(cache.recorded_hash(&path), None);
}

// ============================================================================
// Verify tests
// ============================================================================

#[test]
fn test_sha256_bytes_known_value() {
    // Known SHA256 hash
    let hash = sha256_bytes(b"hello world");
    assert_eq!(
        hash,
        "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9"
    );
}

#[test]
fn test_sha256_bytes_empty() {
    let hash = sha256_bytes(b"");
    assert_eq!(
        hash,
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
}

#[test]
fn test_sha256_bytes_large() {
    // Test with larger data
    let data = vec![0u8; 1024 * 1024]; // 1MB of zeros
    let hash = sha256_bytes(&data);
    assert_eq!(hash.len(), 64); // SHA256 produces 64 hex chars
}

#[test]
fn test_verify_sha256_success() {
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("test.txt");

    let data = b"test file content";
    std::fs::write(&path, data).unwrap();

    let expected_hash = sha256_bytes(data);
    let result = verify_sha256(&path, &expected_hash);
    assert!(result.is_ok());
}

#[test]
fn test_verify_sha256_mismatch() {
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("test.txt");

    std::fs::write(&path, b"actual content").unwrap();

    let result = verify_sha256(&path, "wrong_hash");
    assert!(matches!(result, Err(Error::ChecksumMismatch { .. })));
}

#[test]
fn test_verify_sha256_file_not_found() {
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("nonexistent.txt");

    let result = verify_sha256(&path, "any_hash");
    assert!(matches!(result, Err(Error::Io(_))));
}

// ============================================================================
// BottleSpec tests
// ============================================================================

#[test]
fn test_bottle_spec_creation() {
    let spec = BottleSpec {
        name: "wget".to_string(),
        version: "1.24.5".to_string(),
        revision: 0,
        platform: "arm64_sonoma".to_string(),
        url: "https://ghcr.io/v2/homebrew/core/wget/blobs/sha256:abc123".to_string(),
        sha256: "abc123def456".to_string(),
    };

    assert_eq!(spec.name, "wget");
    assert_eq!(spec.version, "1.24.5");
    assert_eq!(spec.platform, "arm64_sonoma");
    assert!(spec.url.contains("ghcr.io"));
    assert_eq!(spec.sha256, "abc123def456");
}

#[test]
fn test_bottle_spec_clone() {
    let spec = BottleSpec {
        name: "curl".to_string(),
        version: "8.0.0".to_string(),
        revision: 0,
        platform: "x86_64_linux".to_string(),
        url: "https://example.com/bottle.tar.gz".to_string(),
        sha256: "deadbeef".to_string(),
    };

    let cloned = spec.clone();
    assert_eq!(cloned.name, spec.name);
    assert_eq!(cloned.version, spec.version);
}

// ============================================================================
// ProgressReporter tests
// ============================================================================

#[test]
fn test_progress_reporter_new() {
    let reporter = ProgressReporter::new();
    // Just verify it doesn't panic
    let _ = reporter;
}

#[test]
fn test_progress_reporter_default() {
    let reporter = ProgressReporter::default();
    let _ = reporter;
}

#[test]
fn test_progress_download_bar() {
    let reporter = ProgressReporter::new();
    let progress = reporter.new_download("wget", 1024 * 1024);

    // Test operations don't panic
    progress.set_position(512 * 1024);
    progress.inc(1024);
    progress.set_message("Downloading...");
    progress.finish();
}

#[test]
fn test_progress_spinner() {
    let reporter = ProgressReporter::new();
    let progress = reporter.new_spinner("Resolving dependencies...");

    progress.set_message("Almost done...");
    progress.finish_with_message("Done!");
}

// ============================================================================
// Error tests
// ============================================================================

#[test]
fn test_error_display_checksum() {
    let err = Error::ChecksumMismatch {
        path: "/path/to/file".to_string(),
        expected: "expected_hash".to_string(),
        actual: "actual_hash".to_string(),
    };

    let msg = err.to_string();
    assert!(msg.contains("Checksum mismatch"));
    assert!(msg.contains("/path/to/file"));
    assert!(msg.contains("expected_hash"));
    assert!(msg.contains("actual_hash"));
}

#[test]
fn test_error_display_download_failed() {
    let err = Error::DownloadFailed("Connection timeout".to_string());
    assert_eq!(err.to_string(), "Download failed: Connection timeout");
}

#[test]
fn test_error_display_not_in_cache() {
    let err = Error::NotInCache("wget-1.0.0".to_string());
    assert_eq!(err.to_string(), "File not found in cache: wget-1.0.0");
}

#[test]
fn test_error_from_io() {
    let io_err = std::io::Error::new(std::io::ErrorKind::NotFound, "file not found");
    let err: Error = io_err.into();
    assert!(matches!(err, Error::Io(_)));
}

// ============================================================================
// FileDownloader tests (local HTTP server)
// ============================================================================

mod file_downloader {
    use super::*;
    use crate::client::{DownloadClient, FileDownload, FileDownloader};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Serve a fixed sequence of responses, one connection each.
    /// `(status, body, declared_content_length)`.
    async fn spawn_server(
        responses: Vec<(u16, Vec<u8>, Option<usize>)>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            for (status, body, declared) in responses {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 2048];
                let _ = socket.read(&mut buf).await;
                let len = declared.unwrap_or(body.len());
                let header = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"
                );
                socket.write_all(header.as_bytes()).await.unwrap();
                socket.write_all(&body).await.unwrap();
                let _ = socket.shutdown().await;
            }
        });
        (format!("http://{addr}/artifact"), handle)
    }

    struct ScriptedResponse {
        status: u16,
        body: Vec<u8>,
        declared: Option<usize>,
        headers: Vec<(String, String)>,
    }

    /// Serve scripted responses while recording each request's `Range` header.
    async fn spawn_scripted_server(
        responses: Vec<ScriptedResponse>,
    ) -> (
        String,
        tokio::task::JoinHandle<()>,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        use std::sync::{Arc, Mutex};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ranges = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&ranges);
        let handle = tokio::spawn(async move {
            for response in responses {
                let (mut socket, _) = listener.accept().await.unwrap();

                let mut request = Vec::new();
                let mut buf = [0u8; 1024];
                loop {
                    let read = socket.read(&mut buf).await.unwrap();
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&buf[..read]);
                    if request.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let request = String::from_utf8_lossy(&request);
                let range = request
                    .lines()
                    .find(|line| line.to_ascii_lowercase().starts_with("range:"))
                    .map(|line| line["range:".len()..].trim().to_string())
                    .unwrap_or_default();
                recorded.lock().unwrap().push(range);

                let len = response.declared.unwrap_or(response.body.len());
                let mut header = format!(
                    "HTTP/1.1 {} OK\r\nContent-Length: {len}\r\n",
                    response.status
                );
                for (name, value) in &response.headers {
                    header.push_str(&format!("{name}: {value}\r\n"));
                }
                header.push_str("Connection: close\r\n\r\n");
                socket.write_all(header.as_bytes()).await.unwrap();
                socket.write_all(&response.body).await.unwrap();
                let _ = socket.shutdown().await;
            }
        });
        (
            format!("http://{addr}/artifact"),
            handle,
            Arc::clone(&ranges),
        )
    }

    fn resp(status: u16, body: &[u8], declared: Option<usize>) -> ScriptedResponse {
        ScriptedResponse {
            status,
            body: body.to_vec(),
            declared,
            headers: Vec::new(),
        }
    }

    #[tokio::test]
    async fn truncated_download_resumes_with_range() {
        let data = b"0123456789abcdefghij".to_vec();
        let half = 8;
        let sha = sha256_bytes(&data);

        let mut first = resp(200, &data[..half], Some(data.len()));
        first.headers.push(("ETag".into(), "\"v1\"".into()));
        let mut second = resp(206, &data[half..], Some(data.len() - half));
        second.headers.push(("ETag".into(), "\"v1\"".into()));
        second.headers.push((
            "Content-Range".into(),
            format!("bytes {half}-{}/{}", data.len() - 1, data.len()),
        ));

        let (url, server, ranges) = spawn_scripted_server(vec![first, second]).await;
        let tmp = tempdir().unwrap();
        let dest = tmp.path().join("artifact.bin");

        FileDownloader::new()
            .unwrap()
            .download(FileDownload {
                label: "test",
                url: &url,
                dest: &dest,
                expected_sha256: Some(&sha),
                max_bytes: 1024,
                progress: None,
                bearer_token: None,
                sync_to_disk: true,
            })
            .await
            .unwrap();

        assert_eq!(std::fs::read(&dest).unwrap(), data);
        let ranges = ranges.lock().unwrap().clone();
        assert_eq!(ranges[0], "", "first attempt must not send Range");
        assert_eq!(ranges[1], format!("bytes={half}-"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn range_request_that_gets_full_body_restarts_cleanly() {
        let data = b"0123456789abcdefghij".to_vec();
        let half = 8;
        let sha = sha256_bytes(&data);

        let first = resp(200, &data[..half], Some(data.len()));
        // The server ignores the range and returns the whole artifact.
        let second = resp(200, &data, None);

        let (url, server, ranges) = spawn_scripted_server(vec![first, second]).await;
        let tmp = tempdir().unwrap();
        let dest = tmp.path().join("artifact.bin");

        FileDownloader::new()
            .unwrap()
            .download(FileDownload {
                label: "test",
                url: &url,
                dest: &dest,
                expected_sha256: Some(&sha),
                max_bytes: 1024,
                progress: None,
                bearer_token: None,
                sync_to_disk: true,
            })
            .await
            .unwrap();

        assert_eq!(std::fs::read(&dest).unwrap(), data);
        assert_eq!(ranges.lock().unwrap()[1], format!("bytes={half}-"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn changed_validator_restarts_from_zero() {
        let data = b"0123456789abcdefghij".to_vec();
        let half = 8;
        let sha = sha256_bytes(&data);

        let mut first = resp(200, &data[..half], Some(data.len()));
        first.headers.push(("ETag".into(), "\"v1\"".into()));
        // The resumed response says the artifact changed, then the retry gets
        // the complete new body from byte zero.
        let mut second = resp(206, &data[half..], Some(data.len() - half));
        second.headers.push(("ETag".into(), "\"v2\"".into()));
        second.headers.push((
            "Content-Range".into(),
            format!("bytes {half}-{}/{}", data.len() - 1, data.len()),
        ));
        let mut third = resp(200, &data, None);
        third.headers.push(("ETag".into(), "\"v2\"".into()));

        let (url, server, ranges) = spawn_scripted_server(vec![first, second, third]).await;
        let tmp = tempdir().unwrap();
        let dest = tmp.path().join("artifact.bin");

        FileDownloader::new()
            .unwrap()
            .download(FileDownload {
                label: "test",
                url: &url,
                dest: &dest,
                expected_sha256: Some(&sha),
                max_bytes: 1024,
                progress: None,
                bearer_token: None,
                sync_to_disk: true,
            })
            .await
            .unwrap();

        assert_eq!(std::fs::read(&dest).unwrap(), data);
        let ranges = ranges.lock().unwrap().clone();
        assert_eq!(
            ranges,
            vec!["".to_string(), format!("bytes={half}-"), "".to_string()]
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn checksum_mismatch_clears_partial_state() {
        let data = b"0123456789abcdefghij".to_vec();
        let half = 8;

        let first = resp(200, &data[..half], Some(data.len()));
        let mut second = resp(206, &data[half..], Some(data.len() - half));
        second.headers.push((
            "Content-Range".into(),
            format!("bytes {half}-{}/{}", data.len() - 1, data.len()),
        ));

        let (url, server, _ranges) = spawn_scripted_server(vec![first, second]).await;
        let tmp = tempdir().unwrap();
        let dest = tmp.path().join("artifact.bin");

        let err = FileDownloader::new()
            .unwrap()
            .download(FileDownload {
                label: "test",
                url: &url,
                dest: &dest,
                expected_sha256: Some(&"0".repeat(64)),
                max_bytes: 1024,
                progress: None,
                bearer_token: None,
                sync_to_disk: true,
            })
            .await
            .unwrap_err();

        assert!(matches!(err, Error::ChecksumMismatch { .. }));
        assert!(!dest.exists());
        // No resume state may survive a checksum failure.
        let leftovers: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(leftovers.is_empty(), "leftover files: {leftovers:?}");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn downloads_and_verifies_a_file() {
        let data = b"cask artifact bytes";
        let sha = sha256_bytes(data);
        let (url, server) = spawn_server(vec![(200, data.to_vec(), None)]).await;

        let tmp = tempdir().unwrap();
        let dest = tmp.path().join("artifact.bin");
        let downloader = FileDownloader::new().unwrap();
        let path = downloader
            .download(FileDownload {
                label: "test",
                url: &url,
                dest: &dest,
                expected_sha256: Some(&sha),
                max_bytes: 1024,
                progress: None,
                bearer_token: None,
                sync_to_disk: true,
            })
            .await
            .unwrap();

        assert_eq!(path, dest);
        assert_eq!(std::fs::read(&dest).unwrap(), data);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn retries_a_truncated_download() {
        // First response advertises 10 bytes but sends 5, then closes.
        let (url, server) = spawn_server(vec![
            (200, b"short".to_vec(), Some(10)),
            (200, b"complete".to_vec(), None),
        ])
        .await;

        let tmp = tempdir().unwrap();
        let dest = tmp.path().join("artifact.bin");
        let downloader = FileDownloader::new().unwrap();
        downloader
            .download(FileDownload {
                label: "test",
                url: &url,
                dest: &dest,
                expected_sha256: None,
                max_bytes: 1024,
                progress: None,
                bearer_token: None,
                sync_to_disk: true,
            })
            .await
            .unwrap();

        assert_eq!(std::fs::read(&dest).unwrap(), b"complete");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn bottle_download_uses_shared_stack_and_cache() {
        let data = b"bottle bytes";
        let sha = sha256_bytes(data);
        let (url, server) = spawn_server(vec![(200, data.to_vec(), None)]).await;

        let tmp = tempdir().unwrap();
        let cache = DownloadCache::new(tmp.path());
        let client = DownloadClient::new(cache, 1).unwrap();

        let path = client
            .download_bottle("pkg", "1.0.0", 0, "linux", &url, &sha, None)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), data);
        assert!(path.starts_with(tmp.path().join("downloads")));

        // Second call must hit the cache and not open another connection.
        let cached = client
            .download_bottle("pkg", "1.0.0", 0, "linux", &url, &sha, None)
            .await
            .unwrap();
        assert_eq!(cached, path);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn bottle_download_keys_cache_by_revision() {
        let data = b"revisioned bottle";
        let sha = sha256_bytes(data);
        let (url, server) =
            spawn_server(vec![(200, data.to_vec(), None), (200, data.to_vec(), None)]).await;

        let tmp = tempdir().unwrap();
        let cache = DownloadCache::new(tmp.path());
        let client = DownloadClient::new(cache, 1).unwrap();

        let first = client
            .download_bottle("pkg", "1.0.0", 0, "linux", &url, &sha, None)
            .await
            .unwrap();
        let rebuilt = client
            .download_bottle("pkg", "1.0.0", 1, "linux", &url, &sha, None)
            .await
            .unwrap();

        // Same name/version/sha but different revision must not share a cache
        // entry, so the rebuild is downloaded instead of reusing revision 0.
        assert_ne!(first, rebuilt);
        assert!(first
            .file_name()
            .unwrap()
            .to_string_lossy()
            .contains(".r0."));
        assert!(rebuilt
            .file_name()
            .unwrap()
            .to_string_lossy()
            .contains(".r1."));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn checksum_mismatch_is_not_retried() {
        let (url, server) = spawn_server(vec![(200, b"wrong".to_vec(), None)]).await;

        let tmp = tempdir().unwrap();
        let dest = tmp.path().join("artifact.bin");
        let downloader = FileDownloader::new().unwrap();
        let err = downloader
            .download(FileDownload {
                label: "test",
                url: &url,
                dest: &dest,
                expected_sha256: Some(&"0".repeat(64)),
                max_bytes: 1024,
                progress: None,
                bearer_token: None,
                sync_to_disk: true,
            })
            .await
            .unwrap_err();

        assert!(matches!(err, Error::ChecksumMismatch { .. }));
        assert!(!dest.exists());
        server.await.unwrap();
    }
}

/// A bottle with no checksum must be rejected before any network access.
///
/// `--no-verify` is the only opt-out; it is not exercised here because it
/// would need a live server.
#[tokio::test]
async fn bottle_download_rejects_missing_checksum() {
    let tmp = tempdir().unwrap();
    let cache = DownloadCache::new(tmp.path());
    let client = crate::client::DownloadClient::new(cache, 1).unwrap();

    let err = client
        .download_bottle(
            "wget",
            "1.0.0",
            0,
            "x86_64_linux",
            "http://127.0.0.1:9/does-not-exist",
            "",
            None,
        )
        .await
        .unwrap_err();

    assert!(matches!(err, Error::MissingChecksum { .. }));
}

// ============================================================================
// file:// downloads (offline mirror bundles)
// ============================================================================

#[tokio::test]
async fn zero_concurrency_client_still_downloads() {
    let tmp = tempdir().unwrap();
    crate::allow_local_source_root(tmp.path());
    let source = tmp.path().join("bottle.tar.gz");
    std::fs::write(&source, b"offline bottle").unwrap();
    let digest = sha256_bytes(b"offline bottle");

    let cache = crate::cache::DownloadCache::new(tmp.path().join("cache"));
    let client = crate::client::DownloadClient::new(cache, 0).unwrap();
    let spec = crate::client::BottleSpec {
        name: "jq".to_string(),
        version: "1.7".to_string(),
        revision: 0,
        platform: "x86_64_linux".to_string(),
        url: format!("file://{}", source.display()),
        sha256: digest,
    };

    // A zero-permit semaphore would wait here forever.
    let results = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        client.download_bottles_parallel(
            vec![spec],
            std::sync::Arc::new(crate::progress::ProgressReporter::new()),
        ),
    )
    .await
    .expect("download deadlocked");

    assert_eq!(results.len(), 1);
    assert_eq!(
        std::fs::read(results[0].as_ref().unwrap()).unwrap(),
        b"offline bottle"
    );
}

#[tokio::test]
async fn file_url_copies_and_verifies() {
    let tmp = tempdir().unwrap();
    crate::allow_local_source_root(tmp.path());
    let source = tmp.path().join("bottle.tar.gz");
    std::fs::write(&source, b"offline bottle").unwrap();
    let digest = sha256_bytes(b"offline bottle");
    let dest = tmp.path().join("out").join("bottle.tar.gz");

    let downloader = crate::client::FileDownloader::new().unwrap();
    let path = downloader
        .download(crate::client::FileDownload {
            label: "jq-1.7",
            url: &format!("file://{}", source.display()),
            dest: &dest,
            expected_sha256: Some(&digest),
            max_bytes: 1024,
            progress: None,
            bearer_token: None,
            sync_to_disk: true,
        })
        .await
        .unwrap();

    assert_eq!(path, dest);
    assert_eq!(std::fs::read(&dest).unwrap(), b"offline bottle");
}

#[tokio::test]
async fn file_url_rejects_checksum_mismatch() {
    let tmp = tempdir().unwrap();
    crate::allow_local_source_root(tmp.path());
    let source = tmp.path().join("bottle.tar.gz");
    std::fs::write(&source, b"tampered").unwrap();
    let dest = tmp.path().join("out").join("bottle.tar.gz");

    let downloader = crate::client::FileDownloader::new().unwrap();
    let err = downloader
        .download(crate::client::FileDownload {
            label: "jq-1.7",
            url: &format!("file://{}", source.display()),
            dest: &dest,
            expected_sha256: Some(&sha256_bytes(b"expected")),
            max_bytes: 1024,
            progress: None,
            bearer_token: None,
            sync_to_disk: true,
        })
        .await
        .unwrap_err();

    assert!(matches!(err, Error::ChecksumMismatch { .. }));
    assert!(!dest.exists(), "a rejected file must not be published");
}

#[tokio::test]
async fn file_url_reports_missing_source() {
    let tmp = tempdir().unwrap();
    crate::allow_local_source_root(tmp.path());
    let dest = tmp.path().join("out").join("bottle.tar.gz");

    let downloader = crate::client::FileDownloader::new().unwrap();
    let err = downloader
        .download(crate::client::FileDownload {
            label: "jq-1.7",
            url: &format!("file://{}", tmp.path().join("absent").display()),
            dest: &dest,
            expected_sha256: Some("no_check"),
            max_bytes: 1024,
            progress: None,
            bearer_token: None,
            sync_to_disk: false,
        })
        .await
        .unwrap_err();

    assert!(matches!(err, Error::Io(_)));
}

#[tokio::test]
async fn file_url_accepts_percent_encoded_paths() {
    let tmp = tempdir().unwrap();
    crate::allow_local_source_root(tmp.path());
    let dir = tmp.path().join("with space");
    std::fs::create_dir_all(&dir).unwrap();
    let source = dir.join("bottle.tar.gz");
    std::fs::write(&source, b"spaced").unwrap();
    let dest = tmp.path().join("out").join("bottle.tar.gz");

    let encoded = source.display().to_string().replace(' ', "%20");
    let downloader = crate::client::FileDownloader::new().unwrap();
    downloader
        .download(crate::client::FileDownload {
            label: "jq-1.7",
            url: &format!("file://{encoded}"),
            dest: &dest,
            expected_sha256: Some(&sha256_bytes(b"spaced")),
            max_bytes: 1024,
            progress: None,
            bearer_token: None,
            sync_to_disk: false,
        })
        .await
        .unwrap();

    assert_eq!(std::fs::read(&dest).unwrap(), b"spaced");
}

#[tokio::test]
async fn file_url_enforces_max_bytes() {
    let tmp = tempdir().unwrap();
    crate::allow_local_source_root(tmp.path());
    let source = tmp.path().join("big.bin");
    std::fs::write(&source, vec![0u8; 32]).unwrap();
    let dest = tmp.path().join("out").join("big.bin");

    let downloader = crate::client::FileDownloader::new().unwrap();
    let err = downloader
        .download(crate::client::FileDownload {
            label: "big",
            url: &format!("file://{}", source.display()),
            dest: &dest,
            expected_sha256: Some("no_check"),
            max_bytes: 16,
            progress: None,
            bearer_token: None,
            sync_to_disk: false,
        })
        .await
        .unwrap_err();

    assert!(matches!(err, Error::DownloadFailed(_)));
}

#[tokio::test]
async fn file_url_outside_allowed_root_is_refused() {
    let allowed = tempdir().unwrap();
    let other = tempdir().unwrap();
    crate::allow_local_source_root(allowed.path());

    let source = other.path().join("secret");
    std::fs::write(&source, b"do not copy").unwrap();
    let dest = allowed.path().join("out").join("secret");

    let downloader = crate::client::FileDownloader::new().unwrap();
    let err = downloader
        .download(crate::client::FileDownload {
            label: "secret",
            url: &format!("file://{}", source.display()),
            dest: &dest,
            expected_sha256: Some("no_check"),
            max_bytes: 1024,
            progress: None,
            bearer_token: None,
            sync_to_disk: false,
        })
        .await
        .unwrap_err();

    assert!(matches!(err, Error::DownloadFailed(ref m) if m.contains("outside")));
    assert!(!dest.exists(), "an unconfined file must not be copied");
}

#[tokio::test]
async fn file_url_relative_path_is_refused() {
    let tmp = tempdir().unwrap();
    crate::allow_local_source_root(tmp.path());
    let dest = tmp.path().join("out").join("secret");

    let downloader = crate::client::FileDownloader::new().unwrap();
    let err = downloader
        .download(crate::client::FileDownload {
            label: "secret",
            url: "file://relative/secret",
            dest: &dest,
            expected_sha256: Some("no_check"),
            max_bytes: 1024,
            progress: None,
            bearer_token: None,
            sync_to_disk: false,
        })
        .await
        .unwrap_err();

    assert!(matches!(err, Error::DownloadFailed(ref m) if m.contains("relative")));
}

#[tokio::test]
async fn unverified_cache_entry_is_not_trusted() {
    let tmp = tempdir().unwrap();
    crate::allow_local_source_root(tmp.path());

    let cache = DownloadCache::new(tmp.path().join("cache"));
    let source = tmp.path().join("bottle.tar.gz");
    std::fs::write(&source, b"fresh").unwrap();
    let url = format!("file://{}", source.display());

    // Plant a stale entry at the URL-keyed cache path.
    let stale = cache
        .bottle_path("jq", "1.7", "x86_64_linux", 0, &url)
        .unwrap();
    std::fs::create_dir_all(stale.parent().unwrap()).unwrap();
    std::fs::write(&stale, b"stale").unwrap();

    let client = crate::client::DownloadClient::new(cache, 1)
        .unwrap()
        .allow_unverified(true);
    let path = client
        .download_bottle("jq", "1.7", 0, "x86_64_linux", &url, "", None)
        .await
        .unwrap();

    // Without a checksum the cached bytes cannot be authenticated, so the
    // fresh source must win.
    assert_eq!(std::fs::read(path).unwrap(), b"fresh");
}

// ============================================================================
// Bottle manifest cache and prefetch
// ============================================================================

#[test]
fn manifest_cache_roundtrip_validates_digest() {
    let tmp = tempdir().unwrap();
    let cache = DownloadCache::new(tmp.path());
    let body = br#"{"annotations":{"sh.brew.tab":"{\"changed_files\":[\"bin/x\"]}"}}"#;
    let key = "https://ghcr.io/v2/homebrew/core/wget/manifests/1.0\0tag";

    let digest = cache.record_manifest(key, body).unwrap();
    assert_eq!(digest.len(), 64);
    assert_eq!(cache.get_manifest(key).unwrap().as_deref(), Some(&body[..]));

    // Corrupting the body invalidates the entry instead of returning bytes.
    let path = cache.manifest_path(key).unwrap();
    std::fs::write(&path, b"{}").unwrap();
    assert!(cache.get_manifest(key).unwrap().is_none());
}

#[tokio::test]
async fn cached_manifest_is_reused_without_network() {
    let tmp = tempdir().unwrap();
    let cache = DownloadCache::new(tmp.path());
    let spec = crate::client::BottleSpec {
        name: "wget".to_string(),
        version: "1.0.0".to_string(),
        revision: 0,
        platform: "arm64_sonoma".to_string(),
        url: "https://ghcr.io/v2/homebrew/core/wget/blobs/sha256:abc".to_string(),
        sha256: "a".repeat(64),
    };
    let key = crate::manifest::manifest_cache_key(
        &spec.url,
        &crate::manifest::bottle_tag(&spec.version, spec.revision, &spec.platform),
    );
    cache
        .record_manifest(
            &key,
            br#"{"schemaVersion":2,"annotations":{"sh.brew.tab":"{\"changed_files\":[\"bin/wget\"]}"}}"#,
        )
        .unwrap();

    let client = crate::client::DownloadClient::new(cache, 1).unwrap();
    let manifest = client.fetch_bottle_manifest(&spec).await.unwrap().unwrap();
    assert_eq!(
        manifest.changed_files,
        vec![std::path::PathBuf::from("bin/wget")]
    );
}

// ============================================================================
// Streaming download channel
// ============================================================================

#[tokio::test]
async fn streaming_downloads_deduplicate_identical_specs() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let data = b"deduplicated bottle".to_vec();
    let sha = sha256_bytes(&data);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&requests);
    let served = data.clone();
    let server = tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            counted.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 2048];
            let _ = socket.read(&mut buf).await;
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                served.len()
            );
            let _ = socket.write_all(header.as_bytes()).await;
            let _ = socket.write_all(&served).await;
        }
    });

    let tmp = tempdir().unwrap();
    let client = crate::client::DownloadClient::new(DownloadCache::new(tmp.path()), 2).unwrap();
    let spec = crate::client::BottleSpec {
        name: "jq".to_string(),
        version: "1.7".to_string(),
        revision: 0,
        platform: "arm64_sonoma".to_string(),
        url: format!("http://{addr}/jq.tar.gz"),
        sha256: sha,
    };
    let mut receiver = client.download_bottles_channel(
        vec![spec.clone(), spec],
        Arc::new(ProgressReporter::new()),
        Arc::new(AtomicBool::new(false)),
        4,
    );

    let mut events = Vec::new();
    while let Some(event) = receiver.recv().await {
        events.push(event);
    }
    server.abort();

    assert_eq!(requests.load(Ordering::SeqCst), 1, "one transfer expected");
    assert_eq!(events.len(), 2);
    let first = events[0].result.as_ref().unwrap();
    let second = events[1].result.as_ref().unwrap();
    assert_eq!(first, second);
    assert_eq!(std::fs::read(first).unwrap(), data);
}
