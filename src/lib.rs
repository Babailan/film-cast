//! film-cast: cast local video files to Google Cast devices.
//!
//! See `ARCHITECTURE.md` for how the pieces fit together.

pub mod cast;
pub mod controller;
pub mod discovery;
mod downmix;
pub mod keyframes;
pub mod hls;
pub mod logging;
pub mod media;
pub mod net;
pub mod ocr;
pub mod plan;
pub mod server;
pub mod subimage;
pub mod subtitles;
pub mod textstream;
pub mod vod;

/// Default port of the built-in HTTP server the TV pulls the stream from.
pub const DEFAULT_HTTP_PORT: u16 = 42080;

/// Find the GStreamer install and put its `bin` folder on this process's
/// PATH. The binaries delay-load GStreamer (see `build.rs`), so this must run
/// first in `main`, before any thread starts and before any GStreamer call.
///
/// Looks in, in order: `gstreamer\bin` next to the executable (a bundled copy),
/// `GSTREAMER_1_0_ROOT_MSVC_X86_64`, the per-user and machine-wide default
/// install folders, then PATH itself.
#[cfg(windows)]
pub fn locate_gstreamer() -> anyhow::Result<std::path::PathBuf> {
    use std::path::PathBuf;
    const DLL: &str = "gstreamer-1.0-0.dll";

    let mut bins: Vec<PathBuf> = Vec::new();
    if let Some(dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(PathBuf::from)) {
        bins.push(dir.join("gstreamer").join("bin"));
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
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(PathBuf::from));
    if let Some(bin) = bins.into_iter().find(|b| b.join(DLL).is_file()) {
        let mut dirs = vec![bin.clone()];
        dirs.extend(std::env::split_paths(&path));
        // SAFETY: called at the very start of main, before other threads exist.
        unsafe { std::env::set_var("PATH", std::env::join_paths(dirs)?) };
        prefer_dll_dir(&bin);
        if exe_dir.is_some_and(|d| bin.starts_with(&d)) {
            // SAFETY: as above.
            unsafe { use_bundled_plugins(&bin) };
        }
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

/// Search `dir` for DLLs right after the program's own folder, and stop
/// searching the current directory. Otherwise a folder holding another
/// GStreamer (some apps ship one, e.g. Airflow) wins when it is the working
/// directory, and plugins fail with "the specified procedure could not be
/// found".
#[cfg(windows)]
fn prefer_dll_dir(dir: &std::path::Path) {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetDllDirectoryW(path: *const u16) -> i32;
    }
    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: `wide` is a NUL-terminated UTF-16 path that outlives the call.
    if unsafe { SetDllDirectoryW(wide.as_ptr()) } == 0 {
        tracing::debug!("SetDllDirectoryW failed for {}", dir.display());
    }
}

/// A bundled copy (see `package.ps1`) uses only its own plugins, its own
/// plugin scanner and its own registry cache, so an installed GStreamer of a
/// different version cannot mix in.
///
/// # Safety
/// Changes the process environment: call before any other thread exists.
#[cfg(windows)]
unsafe fn use_bundled_plugins(bin: &std::path::Path) {
    let root = bin.parent().unwrap_or(bin);
    let plugins = root.join(r"lib\gstreamer-1.0");
    // Kept in `bin` so its own folder (searched first) holds matching DLLs.
    let scanner = bin.join("gst-plugin-scanner.exe");
    let registry = std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(r"film-cast\gst-registry.bin");
    unsafe {
        std::env::set_var("GST_PLUGIN_SYSTEM_PATH_1_0", &plugins);
        std::env::set_var("GST_PLUGIN_SYSTEM_PATH", &plugins);
        std::env::remove_var("GST_PLUGIN_PATH_1_0");
        std::env::remove_var("GST_PLUGIN_PATH");
        std::env::set_var("GST_REGISTRY_1_0", &registry);
        if scanner.is_file() {
            std::env::set_var("GST_PLUGIN_SCANNER_1_0", &scanner);
        }
    }
}

/// Not needed outside Windows: GStreamer comes from the system libraries.
#[cfg(not(windows))]
pub fn locate_gstreamer() -> anyhow::Result<std::path::PathBuf> {
    Ok(std::path::PathBuf::new())
}

/// Initialise GStreamer once per process.
pub fn init() -> anyhow::Result<()> {
    static LOGS: std::sync::Once = std::sync::Once::new();
    gstreamer::init()?;
    LOGS.call_once(|| {
        logging::route_gstreamer_logs();
        tracing::info!("GStreamer {}", gstreamer::version_string());
    });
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
