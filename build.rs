//! On Windows, load the GStreamer DLLs lazily so the program can find the
//! GStreamer install itself (see `film_cast::locate_gstreamer`) instead of
//! failing at startup when GStreamer's `bin` folder is not on PATH.

fn main() {
    let target = std::env::var("TARGET").unwrap_or_default();
    if target.contains("windows-msvc") {
        for dll in [
            "gstreamer-1.0-0.dll",
            "gstpbutils-1.0-0.dll",
            "gobject-2.0-0.dll",
            "glib-2.0-0.dll",
            "gio-2.0-0.dll",
        ] {
            println!("cargo:rustc-link-arg-bins=/DELAYLOAD:{dll}");
        }
        println!("cargo:rustc-link-arg-bins=delayimp.lib");
    }
    println!("cargo:rerun-if-changed=build.rs");
}
