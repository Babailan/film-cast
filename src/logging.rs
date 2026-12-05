//! Log files, so problems that show up only after a long playback can be
//! looked at afterwards.
//!
//! Every run writes to `%LOCALAPPDATA%\film-cast\logs\{name}.YYYY-MM-DD.log`
//! (one file per day, the last [`KEEP_DAYS`] kept). The file gets film-cast's
//! own events at debug level, other crates' warnings, GStreamer warnings and
//! errors, and panics with a backtrace. Lines are written straight to the
//! file, so nothing is lost when the app exits or crashes. `FILM_CAST_LOG`
//! (same syntax as `RUST_LOG`) changes what goes to the file; `RUST_LOG`
//! still controls the console.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

use tracing_appender::rolling::{Builder, Rotation};
use tracing_subscriber::fmt::time::OffsetTime;
use tracing_subscriber::prelude::*;
use tracing_subscriber::{EnvFilter, fmt};

/// Daily log files kept.
pub const KEEP_DAYS: usize = 14;

const FILE_FILTER: &str = "warn,film_cast=debug,film_cast_gui=debug,gstreamer=warn";

/// Where the log files go.
pub fn log_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("film-cast")
        .join("logs")
}

/// Log to the console and to a daily file named after `name` ("app", "cli").
/// Call once, early in `main`. Returns the log directory, or `None` when it
/// cannot be written (then only the console is logged to).
pub fn init(name: &str) -> Option<PathBuf> {
    // Read the UTC offset before other threads exist (required on Unix).
    let offset = time::UtcOffset::current_local_offset().unwrap_or(time::UtcOffset::UTC);
    let timer = OffsetTime::new(offset, time::format_description::well_known::Rfc3339);

    let console = fmt::layer()
        .with_writer(std::io::stderr)
        .with_target(false)
        .with_timer(timer.clone())
        .with_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "film_cast=info".into()));

    let dir = log_dir();
    let writer = std::fs::create_dir_all(&dir).ok().and_then(|_| {
        Builder::new()
            .rotation(Rotation::DAILY)
            .filename_prefix(name)
            .filename_suffix("log")
            .max_log_files(KEEP_DAYS)
            .build(&dir)
            .ok()
    });
    let file = writer.map(|w| {
        fmt::layer()
            .with_writer(w)
            .with_ansi(false)
            .with_timer(timer)
            .with_thread_names(true)
            .with_filter(
                EnvFilter::try_from_env("FILM_CAST_LOG").unwrap_or_else(|_| FILE_FILTER.into()),
            )
    });
    let to_file = file.is_some();
    tracing_subscriber::registry().with(console).with(file).init();
    install_panic_hook();

    tracing::info!(
        "film-cast {} ({name}) started: pid {}, {} {}, {}",
        env!("CARGO_PKG_VERSION"),
        std::process::id(),
        std::env::consts::OS,
        std::env::consts::ARCH,
        std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
    );
    if to_file {
        tracing::info!("log files in {}", dir.display());
        Some(dir)
    } else {
        tracing::warn!("cannot write log files to {}", dir.display());
        None
    }
}

/// Panics go to the log with a backtrace, then to the default handler.
fn install_panic_hook() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let backtrace = std::backtrace::Backtrace::force_capture();
        tracing::error!(
            target: "film_cast::panic",
            "panic in thread '{}': {info}\n{backtrace}",
            thread.name().unwrap_or("unnamed")
        );
        default(info);
    }));
}

/// GStreamer's own warnings and errors, into the log instead of stderr.
/// Left alone when `GST_DEBUG` is set (GStreamer's own output wanted then).
/// Messages that repeat are logged 5 times, then at 8, 16, 32, … repeats.
pub(crate) fn route_gstreamer_logs() {
    use gstreamer as gst;
    if std::env::var_os("GST_DEBUG").is_some() {
        return;
    }
    // Harmless noise: D3D11 debug-layer leak reports, unknown MKV elements,
    // and fmp4mux pointing out that a segment starts between keyframes,
    // which copied video does on purpose (see `hls::cmaf_sink`).
    const NOISY: &[&str] = &["d3d11debuglayer"];
    const NOISY_TEXT: &[&str] = &[
        "Unknown TrackEntry subelement",
        "First buffer of a new fragment is not a keyframe",
    ];
    gst::log::remove_default_log_function();
    gst::log::set_default_threshold(gst::DebugLevel::Warning);
    let seen: Mutex<HashMap<String, u64>> = Mutex::default();
    gst::log::add_log_function(move |cat, level, file, _func, line, obj, msg| {
        let category = cat.name();
        if NOISY.contains(&category) {
            return;
        }
        let Some(text) = msg.get() else { return };
        if NOISY_TEXT.iter().any(|t| text.starts_with(t)) {
            return;
        }
        let n = {
            let mut seen = seen.lock().unwrap();
            let count = seen.entry(format!("{category}:{file}:{line}")).or_insert(0);
            *count += 1;
            *count
        };
        if n > 5 && !n.is_power_of_two() {
            return;
        }
        let repeats = if n > 5 { format!(" (seen {n} times)") } else { String::new() };
        let object = obj.map(|o| format!(" <{o}>")).unwrap_or_default();
        if level == gst::DebugLevel::Error {
            tracing::error!(target: "gstreamer", "{category}{object}: {text}{repeats}");
        } else {
            tracing::warn!(target: "gstreamer", "{category}{object}: {text}{repeats}");
        }
    });
}

/// This process's memory use in MB: (private, working set).
#[cfg(windows)]
pub fn memory_mb() -> Option<(f64, f64)> {
    #[repr(C)]
    #[derive(Default)]
    struct ProcessMemoryCounters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> isize;
        fn K32GetProcessMemoryInfo(
            process: isize,
            counters: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
    }
    let mut c = ProcessMemoryCounters {
        cb: std::mem::size_of::<ProcessMemoryCounters>() as u32,
        ..Default::default()
    };
    // SAFETY: a pseudo-handle for this process and a correctly sized struct.
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) } != 0;
    let mb = |b: usize| b as f64 / 1_048_576.0;
    ok.then(|| (mb(c.pagefile_usage), mb(c.working_set_size)))
}

#[cfg(not(windows))]
pub fn memory_mb() -> Option<(f64, f64)> {
    None
}
