//! HTTP server the Cast receiver pulls playlists, segments and subtitles from.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use anyhow::Result;
use axum::Router;
use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use tower_http::cors::CorsLayer;

/// Session id → directory holding that session's files.
pub type SessionDirs = Arc<RwLock<HashMap<String, PathBuf>>>;

static FILES: AtomicU64 = AtomicU64::new(0);
static BYTES: AtomicU64 = AtomicU64::new(0);
static MISSING: AtomicU64 = AtomicU64::new(0);

/// What the TV fetched since the last call.
#[derive(Debug, Default, Clone, Copy)]
pub struct Served {
    pub files: u64,
    pub bytes: u64,
    /// Requests for a file of a live session that does not exist.
    pub missing: u64,
}

/// Counts since the last call, reset to zero.
pub fn take_served() -> Served {
    Served {
        files: FILES.swap(0, Ordering::Relaxed),
        bytes: BYTES.swap(0, Ordering::Relaxed),
        missing: MISSING.swap(0, Ordering::Relaxed),
    }
}

/// Bind `0.0.0.0:port` (0 = any free port) and serve in the background.
pub async fn start(port: u16, dirs: SessionDirs) -> Result<u16> {
    let app = Router::new()
        .route("/", get(|| async { "film-cast" }))
        .route("/s/{session}/{file}", get(serve_file))
        .layer(CorsLayer::permissive())
        .with_state(dirs);
    let listener = tokio::net::TcpListener::bind(SocketAddr::from(([0, 0, 0, 0], port))).await?;
    let port = listener.local_addr()?.port();
    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            tracing::error!("HTTP server stopped: {e}");
        }
    });
    Ok(port)
}

async fn serve_file(
    State(dirs): State<SessionDirs>,
    Path((session, file)): Path<(String, String)>,
) -> Response {
    let valid = |s: &str| {
        !s.is_empty()
            && s.len() < 128
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
    };
    if !valid(&session) || !valid(&file) || file.starts_with('.') {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Some(dir) = dirs.read().unwrap().get(&session).cloned() else {
        // Usually a session that was just replaced (seek, track switch).
        tracing::debug!("GET {session}/{file}: no such session");
        return StatusCode::NOT_FOUND.into_response();
    };
    let content_type = match file.rsplit('.').next() {
        Some("m3u8") => "application/vnd.apple.mpegurl",
        Some("m4s") => "video/iso.segment",
        Some("mp4") => "video/mp4",
        Some("vtt") => "text/vtt; charset=utf-8",
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    match tokio::fs::read(dir.join(&file)).await {
        Ok(bytes) => {
            tracing::trace!("GET {session}/{file} ({} bytes)", bytes.len());
            FILES.fetch_add(1, Ordering::Relaxed);
            BYTES.fetch_add(bytes.len() as u64, Ordering::Relaxed);
            let cache = if file.ends_with(".m3u8") {
                "no-cache"
            } else {
                "max-age=3600"
            };
            (
                [
                    (header::CONTENT_TYPE, content_type),
                    (header::CACHE_CONTROL, cache),
                ],
                bytes,
            )
                .into_response()
        }
        Err(e) => {
            MISSING.fetch_add(1, Ordering::Relaxed);
            tracing::warn!("GET {session}/{file}: {e}");
            StatusCode::NOT_FOUND.into_response()
        }
    }
}
