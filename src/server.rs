//! HTTP server the Cast receiver pulls playlists, segments and subtitles from.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use anyhow::Result;
use axum::Router;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use tower_http::cors::CorsLayer;

use crate::vod::Stream;

/// Session id → the stream it serves.
pub type Streams = Arc<RwLock<HashMap<String, Stream>>>;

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
pub async fn start(port: u16, streams: Streams) -> Result<u16> {
    let app = Router::new()
        .route("/", get(|| async { "film-cast" }))
        .route("/s/{session}/{file}", get(serve_file))
        .layer(CorsLayer::permissive())
        .with_state(streams);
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
    State(streams): State<Streams>,
    Path((session, file)): Path<(String, String)>,
    headers: HeaderMap,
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
    let Some(stream) = streams.read().unwrap().get(&session).cloned() else {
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
    let range = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_range);
    // Players read the first bytes of a segment to learn its timestamps.
    let probe = matches!(range, Some((0, Some(end))) if end < 65_536);
    let read = match &stream {
        Stream::Event(s) => tokio::fs::read(s.dir.join(&file))
            .await
            .map(Some)
            .map_err(anyhow::Error::from),
        Stream::Vod(v) => v.file(&file, probe).await,
    };
    match read {
        Ok(Some(bytes)) => {
            tracing::trace!("GET {session}/{file} ({} bytes)", bytes.len());
            FILES.fetch_add(1, Ordering::Relaxed);
            BYTES.fetch_add(bytes.len() as u64, Ordering::Relaxed);
            let cache = if file.ends_with(".m3u8") {
                "no-cache"
            } else {
                "max-age=3600"
            };
            if let Some((start, end)) = range {
                let len = bytes.len() as u64;
                if start >= len {
                    return (
                        StatusCode::RANGE_NOT_SATISFIABLE,
                        [(header::CONTENT_RANGE, format!("bytes */{len}"))],
                    )
                        .into_response();
                }
                let end = end.unwrap_or(len - 1).min(len - 1);
                let part = bytes[start as usize..=end as usize].to_vec();
                return (
                    StatusCode::PARTIAL_CONTENT,
                    [
                        (header::CONTENT_TYPE, content_type.to_string()),
                        (header::CACHE_CONTROL, "no-cache".to_string()),
                        (header::CONTENT_RANGE, format!("bytes {start}-{end}/{len}")),
                    ],
                    part,
                )
                    .into_response();
            }
            (
                [
                    (header::CONTENT_TYPE, content_type),
                    (header::CACHE_CONTROL, cache),
                ],
                bytes,
            )
                .into_response()
        }
        Ok(None) => {
            tracing::debug!("GET {session}/{file}: no such file");
            StatusCode::NOT_FOUND.into_response()
        }
        Err(e) => {
            MISSING.fetch_add(1, Ordering::Relaxed);
            tracing::warn!("GET {session}/{file}: {e:#}");
            match stream {
                Stream::Event(_) => StatusCode::NOT_FOUND,
                Stream::Vod(_) => StatusCode::SERVICE_UNAVAILABLE,
            }
            .into_response()
        }
    }
}

/// `bytes=a-b` or `bytes=a-` → (a, b).
fn parse_range(v: &str) -> Option<(u64, Option<u64>)> {
    let (a, b) = v.trim().strip_prefix("bytes=")?.split_once('-')?;
    let a = a.trim().parse().ok()?;
    let b = match b.trim() {
        "" => None,
        b => Some(b.parse().ok()?),
    };
    Some((a, b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-2047"), Some((0, Some(2047))));
        assert_eq!(parse_range("bytes=100-"), Some((100, None)));
        assert_eq!(parse_range("bytes=-500"), None);
        assert_eq!(parse_range("items=0-1"), None);
    }
}
