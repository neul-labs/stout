//! Mirror server functionality

use crate::error::{Error, Result};
use crate::manifest::MirrorManifest;
use axum::{
    body::Bytes,
    extract::{Request, State},
    http::{header, HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::services::ServeDir;
use tower_http::timeout::TimeoutLayer;
use tracing::{debug, info, warn};

/// Upper bound for generating a response. Bodies are streamed afterwards, so
/// this does not cut off large bottle transfers; it stops a slow or stalled
/// request from pinning a handler task indefinitely.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Deadline for a client to finish sending its HTTP/1 request headers.
///
/// Without this a slowloris client holds a connection and file descriptor
/// forever by trickling header bytes. `axum::serve` does not expose hyper's
/// header-read timeout, so `serve_mirror` drives connections directly.
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(15);

/// Static serving is read-only, so no request should carry a meaningful body.
const MAX_REQUEST_BODY_BYTES: usize = 64 * 1024;

/// Configuration for serving a mirror
#[derive(Debug, Clone)]
pub struct ServeConfig {
    /// Path to the mirror directory
    pub mirror_path: PathBuf,

    /// Port to listen on
    pub port: u16,

    /// Address to bind to
    pub bind: String,

    /// Enable access logging
    pub log_access: bool,
}

impl Default for ServeConfig {
    fn default() -> Self {
        Self {
            mirror_path: PathBuf::from("./mirror"),
            port: 8080,
            // Loopback by default: the server has no authentication.
            // Opt in to a wider interface explicitly (e.g. --bind 0.0.0.0).
            bind: "127.0.0.1".to_string(),
            log_access: false,
        }
    }
}

/// Shared state for the server
struct ServerState {
    /// Manifest serialized once at startup; serving it must not re-serialize
    /// the (potentially multi-megabyte) document on every request.
    manifest_json: Bytes,
    /// Strong-ish validator derived from the serialized manifest.
    manifest_etag: String,
    /// Canonical mirror root, used to reject symlink escapes.
    root: PathBuf,
    /// Log one line per request (opt-in via `--log-access`).
    log_access: bool,
}

/// Log method, path, status and latency for every request when enabled.
async fn log_access(
    State(state): State<Arc<ServerState>>,
    req: Request,
    next: Next,
) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let started = std::time::Instant::now();
    let response = next.run(req).await;
    if state.log_access {
        info!(
            "{} {} -> {} ({} ms)",
            method,
            path,
            response.status().as_u16(),
            started.elapsed().as_millis()
        );
    }
    response
}

/// Serve a mirror via HTTP
pub async fn serve_mirror(config: ServeConfig) -> Result<()> {
    // Validate mirror
    let manifest_path = config.mirror_path.join("manifest.json");
    if !manifest_path.exists() {
        return Err(Error::InvalidMirror);
    }

    let manifest = MirrorManifest::load(&manifest_path)?;

    let root = std::fs::canonicalize(&config.mirror_path).map_err(|e| {
        Error::Server(format!(
            "failed to resolve mirror path {}: {}",
            config.mirror_path.display(),
            e
        ))
    })?;

    info!(
        "Serving mirror with {} formulas, {} casks",
        manifest.formulas.count, manifest.casks.count
    );

    let manifest_json = serde_json::to_vec_pretty(&manifest)
        .map_err(|e| Error::Server(format!("failed to serialize manifest: {e}")))?;
    let manifest_etag = manifest_etag(&manifest_json);

    let state = Arc::new(ServerState {
        manifest_json: Bytes::from(manifest_json),
        manifest_etag,
        root,
        log_access: config.log_access,
    });

    // Build router
    let app = Router::new()
        // API endpoints
        .route("/api/v1/manifest", get(get_manifest))
        .route("/api/v1/health", get(health_check))
        // Static file serving for the mirror content
        .nest_service("/", ServeDir::new(&config.mirror_path))
        // `ServeDir` follows symlinks and serves dotfiles. Guard every static
        // request by resolving it for real and requiring it to stay inside
        // the mirror root.
        .layer(middleware::from_fn_with_state(
            state.clone(),
            guard_static_files,
        ))
        .layer(middleware::from_fn_with_state(state.clone(), log_access))
        .layer(RequestBodyLimitLayer::new(MAX_REQUEST_BODY_BYTES))
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            REQUEST_TIMEOUT,
        ))
        .with_state(state);

    // Parse bind address
    let addr: SocketAddr = format!("{}:{}", config.bind, config.port)
        .parse()
        .map_err(|e| Error::Server(format!("Invalid bind address: {}", e)))?;

    info!("Starting mirror server at http://{}", addr);
    info!("  Mirror path: {:?}", config.mirror_path);
    if !addr.ip().is_loopback() {
        warn!(
            "Mirror server has no authentication and is listening on a non-loopback address ({})",
            addr.ip()
        );
    }
    info!("  Press Ctrl+C to stop");

    // Start server
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| Error::Server(format!("Failed to bind: {}", e)))?;

    // Drive hyper directly rather than via `axum::serve` so a client that never
    // finishes its request headers is disconnected. Each connection gets its
    // own builder; the config is cheap and this avoids sharing/moving it.
    let mut connections = tokio::task::JoinSet::new();
    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);

    loop {
        tokio::select! {
            _ = &mut shutdown => {
                info!("Shutdown requested; draining in-flight requests");
                break;
            }
            accepted = listener.accept() => {
                let (stream, _peer) = accepted
                    .map_err(|e| Error::Server(format!("Accept failed: {}", e)))?;
                let service = TowerToHyperService::new(app.clone());
                connections.spawn(async move {
                    let mut builder = hyper_util::server::conn::auto::Builder::new(
                        TokioExecutor::new(),
                    )
                    .http1_only();
                    builder
                        .http1()
                        .header_read_timeout(HEADER_READ_TIMEOUT)
                        .timer(TokioTimer::new());
                    if let Err(e) = builder
                        .serve_connection(TokioIo::new(stream), service)
                        .await
                    {
                        debug!("Connection closed: {}", e);
                    }
                });
            }
        }
    }

    // Give in-flight responses a bounded drain window, then abort stragglers so
    // a slow client cannot keep the process alive after Ctrl+C.
    let drain = tokio::time::sleep(Duration::from_secs(10));
    tokio::pin!(drain);
    loop {
        tokio::select! {
            _ = &mut drain => {
                connections.abort_all();
                break;
            }
            joined = connections.join_next() => {
                if joined.is_none() {
                    break;
                }
            }
        }
    }

    Ok(())
}

/// Resolve when Ctrl+C is pressed so in-flight requests can drain instead of
/// being dropped with the process.
async fn shutdown_signal() {
    match tokio::signal::ctrl_c().await {
        Ok(()) => info!("Shutdown signal received, draining connections"),
        Err(error) => warn!("Failed to listen for shutdown signal: {}", error),
    }
}

/// Health check endpoint
async fn health_check() -> impl IntoResponse {
    "OK"
}

/// Get manifest endpoint
async fn get_manifest(State(state): State<Arc<ServerState>>, headers: HeaderMap) -> Response {
    if headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        == Some(state.manifest_etag.as_str())
    {
        return StatusCode::NOT_MODIFIED.into_response();
    }

    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::ETAG, state.manifest_etag.as_str()),
            (header::CACHE_CONTROL, "public, max-age=60"),
        ],
        state.manifest_json.clone(),
    )
        .into_response()
}

/// Derive an ETag from the serialized manifest bytes.
fn manifest_etag(bytes: &[u8]) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    format!("\"{:016x}\"", hasher.finish())
}

/// Reject static requests that resolve outside the mirror root or touch
/// dotfiles. `ServeDir` only performs lexical path validation and follows
/// symlinks, so a symlink inside the mirror could otherwise publish
/// `~/.ssh/id_ed25519` or `/etc/passwd`.
async fn guard_static_files(
    State(state): State<Arc<ServerState>>,
    req: Request,
    next: Next,
) -> Response {
    let path = req.uri().path();
    // Only the routes the router actually defines may skip the guard. Any
    // other `/api/...` path falls through to the static service, so it must be
    // validated like any other file request (otherwise `/api/.git/config` or
    // `/api/<planted symlink>` bypasses the dotfile and symlink-escape checks).
    if matches!(path, "/api/v1/manifest" | "/api/v1/health") {
        return next.run(req).await;
    }

    let decoded = percent_decode(path);
    if decoded.contains('\0') {
        return not_found();
    }

    let mut target = state.root.clone();
    for component in Path::new(decoded.trim_start_matches('/')).components() {
        match component {
            Component::Normal(name) => {
                let name = name.to_string_lossy();
                if name.starts_with('.') {
                    return not_found();
                }
                target.push(name.as_ref());
            }
            Component::CurDir => {}
            // ParentDir / RootDir / Prefix are never legitimate here.
            _ => return not_found(),
        }
    }

    // `canonicalize` is a blocking syscall, and a miss walks every path
    // component. Run it on the blocking pool so a burst of requests for deep
    // non-existent paths cannot stall the async workers (and starve
    // /api/v1/health) of an unlimited-connection server.
    let root = state.root.clone();
    let contained = tokio::task::spawn_blocking(move || match std::fs::canonicalize(&target) {
        Ok(real) => real.starts_with(&root),
        // Missing path: let ServeDir answer 404, but only when the deepest
        // existing ancestor is still inside the mirror root.
        Err(_) => existing_ancestor(&target).starts_with(&root),
    })
    .await
    .unwrap_or(false);

    if contained {
        next.run(req).await
    } else {
        not_found()
    }
}

fn not_found() -> Response {
    StatusCode::NOT_FOUND.into_response()
}

fn existing_ancestor(path: &Path) -> PathBuf {
    let mut current = path.to_path_buf();
    loop {
        if let Ok(real) = std::fs::canonicalize(&current) {
            return real;
        }
        if !current.pop() {
            return PathBuf::from("/");
        }
    }
}

fn percent_decode(input: &str) -> String {
    fn hex(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    }

    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(hi * 16 + lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}
