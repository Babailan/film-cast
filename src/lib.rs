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

/// Find the GStreamer install and put its `bin` folder on this process's
/// PATH. The binaries delay-load GStreamer (see `build.rs`), so this must run
/// first in `main`, before any thread starts and before any GStreamer call.
///
/// Looks in, in order: the folder next to the executable (a bundled copy),
/// `GSTREAMER_1_0_ROOT_MSVC_X86_64`, the per-user and machine-wide default
/// install folders, then PATH itself.
#[cfg(windows)]
pub fn locate_gstreamer() -> anyhow::Result<std::path::PathBuf> {
    use std::path::PathBuf;
    const DLL: &str = "gstreamer-1.0-0.dll";

    let mut bins: Vec<PathBuf> = Vec::new();
    if let Some(dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(PathBuf::from)) {
        bins.push(dir.join("gstreamer").join("bin"));
        bins.push(dir);
    }
    if let Some(root) = std::env::var_os("GSTREAMER_1_0_ROOT_MSVC_X86_64") {
        bins.push(PathBuf::from(root).join("bin"));
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        bins.push(PathBuf::from(local).join(r"Programs\gstreamer\1.0\msvc_x86_64\bin"));
    }
    for var in ["ProgramFiles", "ProgramW6432", "SystemDrive"] {
        if let Some(pf) = std::env::var_os(var) {
            let mut p = PathBuf::from(pf);
            if var == "SystemDrive" {
                p.push(r"\");
            }
            bins.push(p.join(r"gstreamer\1.0\msvc_x86_64\bin"));
        }
    }

    let path = std::env::var_os("PATH").unwrap_or_default();
    if let Some(bin) = bins.into_iter().find(|b| b.join(DLL).is_file()) {
        let mut dirs = vec![bin.clone()];
        dirs.extend(std::env::split_paths(&path));
        // SAFETY: called at the very start of main, before other threads exist.
        unsafe { std::env::set_var("PATH", std::env::join_paths(dirs)?) };
        return Ok(bin);
    }
    std::env::split_paths(&path)
        .find(|d| d.join(DLL).is_file())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "GStreamer was not found.\n\nInstall it (MSVC x86_64, complete) with:\n  \
                 winget install gstreamerproject.gstreamer\n\nor set \
                 GSTREAMER_1_0_ROOT_MSVC_X86_64 to the install folder."
            )
        })
}

/// Not needed outside Windows: GStreamer comes from the system libraries.
#[cfg(not(windows))]
pub fn locate_gstreamer() -> anyhow::Result<std::path::PathBuf> {
    Ok(std::path::PathBuf::new())
}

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
