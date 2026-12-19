//! Mirror server functionality

use crate::error::{Error, Result};
use crate::manifest::MirrorManifest;
use axum::{
    extract::{Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use tower_http::services::ServeDir;
use tracing::{info, warn};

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
    manifest: MirrorManifest,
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

    let state = Arc::new(ServerState {
        manifest,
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

    axum::serve(listener, app)
        .await
        .map_err(|e| Error::Server(format!("Server error: {}", e)))?;

    Ok(())
}

/// Health check endpoint
async fn health_check() -> impl IntoResponse {
    "OK"
}

/// Get manifest endpoint
async fn get_manifest(State(state): State<Arc<ServerState>>) -> Response {
    match serde_json::to_string_pretty(&state.manifest) {
        Ok(json) => (StatusCode::OK, [("content-type", "application/json")], json).into_response(),
        Err(e) => {
            warn!("Failed to serialize manifest: {}", e);
            (StatusCode::INTERNAL_SERVER_ERROR, "Internal error").into_response()
        }
    }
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
    if path.starts_with("/api/") {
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

    match std::fs::canonicalize(&target) {
        Ok(real) if real.starts_with(&state.root) => next.run(req).await,
        Ok(_) => not_found(),
        Err(_) => {
            // Missing path: let ServeDir answer 404, but only when the
            // deepest existing ancestor is still inside the mirror root.
            if existing_ancestor(&target).starts_with(&state.root) {
                next.run(req).await
            } else {
                not_found()
            }
        }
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
