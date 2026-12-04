//! film-cast: cast local video files to Google Cast devices.
//!
//! See `ARCHITECTURE.md` for how the pieces fit together.

pub mod cast;
pub mod controller;
pub mod discovery;
pub mod hls;
pub mod media;
pub mod net;
pub mod plan;
pub mod server;
pub mod subtitles;

/// Default port of the built-in HTTP server the TV pulls the stream from.
pub const DEFAULT_HTTP_PORT: u16 = 42080;

/// Initialise GStreamer once per process.
pub fn init() -> anyhow::Result<()> {
    gstreamer::init()?;
    Ok(())
}

/// Format seconds as `h:mm:ss` or `m:ss`.
pub fn fmt_time(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    let (h, m, s) = (s / 3600, (s / 60) % 60, s % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}
