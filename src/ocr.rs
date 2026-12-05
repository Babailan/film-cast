//! Read subtitle images as text with Tesseract.
//!
//! Tesseract runs as a separate program (`tesseract.exe`), one call per
//! subtitle image, reading a PGM from stdin. It is looked for in
//! `FILM_CAST_TESSERACT` (the exe or its folder), in a `tesseract` folder
//! next to film-cast (the packaged app bundles it there, with English
//! data), then in the usual install folders and on `PATH`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use anyhow::{Context, Result, bail};

use crate::subimage::Bitmap;

/// The Tesseract executable, if one is installed.
pub fn tesseract() -> Option<&'static Path> {
    static FOUND: OnceLock<Option<PathBuf>> = OnceLock::new();
    FOUND
        .get_or_init(|| {
            let found = find();
            match &found {
                Some(p) => tracing::info!("OCR: {}", p.display()),
                None => tracing::info!("OCR: Tesseract not found; image subtitles are burned in"),
            }
            found
        })
        .as_deref()
}

/// Whether image subtitles can be read as text on this PC.
pub fn available() -> bool {
    tesseract().is_some()
}

fn find() -> Option<PathBuf> {
    let exe = if cfg!(windows) { "tesseract.exe" } else { "tesseract" };
    let mut candidates = Vec::new();
    if let Ok(p) = std::env::var("FILM_CAST_TESSERACT") {
        let p = PathBuf::from(p);
        candidates.push(if p.is_dir() { p.join(exe) } else { p });
    }
    if let Some(dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf)) {
        candidates.push(dir.join("tesseract").join(exe));
    }
    for base in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
        if let Ok(b) = std::env::var(base) {
            candidates.push(PathBuf::from(&b).join("Tesseract-OCR").join(exe));
            candidates.push(PathBuf::from(&b).join("Programs").join("Tesseract-OCR").join(exe));
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        candidates.extend(std::env::split_paths(&path).map(|d| d.join(exe)));
    }
    candidates.into_iter().find(|p| p.is_file())
}

/// `tessdata` next to the executable, when it has English data there.
fn tessdata(exe: &Path) -> Option<PathBuf> {
    let d = exe.parent()?.join("tessdata");
    d.join("eng.traineddata").is_file().then_some(d)
}

/// Read the text in `image` (dark text on white). Lines are kept; the
/// result is plain text (not escaped).
pub fn recognize(image: &Bitmap) -> Result<String> {
    let Some(exe) = tesseract() else {
        bail!("Tesseract is not installed")
    };
    let mut cmd = Command::new(exe);
    cmd.args(["stdin", "stdout", "-l", "eng", "--psm", "6"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(d) = tessdata(exe) {
        cmd.env("TESSDATA_PREFIX", d);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn().context("could not start Tesseract")?;
    let pgm = image.to_pgm();
    let mut stdin = child.stdin.take().context("no stdin")?;
    // Write from another thread: a large image could fill both pipes.
    let writer = std::thread::spawn(move || stdin.write_all(&pgm));
    let out = child.wait_with_output()?;
    let _ = writer.join();
    if !out.status.success() {
        bail!("Tesseract failed ({})", out.status);
    }
    Ok(clean(&String::from_utf8_lossy(&out.stdout)))
}

/// Tidy Tesseract's output: drop empty lines and stray symbols, fix the
/// usual subtitle-font confusions.
pub fn clean(raw: &str) -> String {
    raw.lines()
        .map(|l| {
            let l = l.trim().replace('|', "I").replace(['“', '”'], "\"").replace(['‘', '’'], "'");
            // "l" alone or before an apostrophe is almost always "I".
            let words: Vec<String> = l
                .split(' ')
                .map(|w| {
                    if w == "l" || w.starts_with("l'") {
                        format!("I{}", &w[1..])
                    } else {
                        w.to_string()
                    }
                })
                .collect();
            words.join(" ")
        })
        .filter(|l| l.chars().any(|c| c.is_alphanumeric()))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::clean;

    #[test]
    fn cleans_ocr_output() {
        assert_eq!(clean("  l'm here.\n\n|t's me\n ~ \n"), "I'm here.\nIt's me");
        assert_eq!(clean("“Hi,” l said.\n\u{c}"), "\"Hi,\" I said.");
    }
}
