//! Sidecar subtitles (.srt / .vtt next to the video) → WebVTT.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct Cue {
    pub start: f64,
    pub end: f64,
    pub text: String,
}

/// `movie.srt`, `movie.en.srt`, `movie.vtt`… next to `video`.
pub fn find_sidecar(video: &Path) -> Option<PathBuf> {
    let dir = video.parent()?;
    let stem = video.file_stem()?.to_string_lossy().to_lowercase();
    let mut candidates: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            let ext = p.extension().map(|e| e.to_string_lossy().to_lowercase());
            let name = p
                .file_name()
                .map(|n| n.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            matches!(ext.as_deref(), Some("srt" | "vtt")) && name.starts_with(&stem)
        })
        .collect();
    // Prefer the exact stem, then shorter names.
    candidates.sort_by_key(|p| p.as_os_str().len());
    candidates.into_iter().next()
}

/// Parse SRT or WebVTT text.
pub fn parse(text: &str) -> Vec<Cue> {
    let text = text
        .trim_start_matches('\u{feff}')
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let mut cues = Vec::new();
    for block in text.split("\n\n") {
        let mut lines = block.lines().skip_while(|l| !l.contains("-->"));
        let Some(timing) = lines.next() else { continue };
        let mut parts = timing.split("-->");
        let (Some(a), Some(b)) = (parts.next(), parts.next()) else {
            continue;
        };
        let b = b.split_whitespace().next().unwrap_or("");
        let (Some(start), Some(end)) = (parse_ts(a.trim()), parse_ts(b)) else {
            continue;
        };
        let body: Vec<&str> = lines.collect();
        if !body.is_empty() {
            cues.push(Cue {
                start,
                end,
                text: body.join("\n"),
            });
        }
    }
    cues
}

fn parse_ts(s: &str) -> Option<f64> {
    let s = s.replace(',', ".");
    let parts: Vec<&str> = s.split(':').collect();
    let (h, m, sec) = match parts.as_slice() {
        [h, m, s] => (
            h.parse::<f64>().ok()?,
            m.parse::<f64>().ok()?,
            s.parse::<f64>().ok()?,
        ),
        [m, s] => (0.0, m.parse::<f64>().ok()?, s.parse::<f64>().ok()?),
        _ => return None,
    };
    Some(h * 3600.0 + m * 60.0 + sec)
}

/// Render cues as WebVTT, shifted by `-offset` seconds (cues entirely before
/// the offset are dropped).
pub fn to_webvtt(cues: &[Cue], offset: f64) -> String {
    let mut out = String::from("WEBVTT\n\n");
    for c in cues {
        let (s, e) = (c.start - offset, c.end - offset);
        if e <= 0.0 {
            continue;
        }
        out.push_str(&format!(
            "{} --> {}\n{}\n\n",
            vtt_ts(s.max(0.0)),
            vtt_ts(e),
            c.text
        ));
    }
    out
}

fn vtt_ts(t: f64) -> String {
    let ms = (t * 1000.0).round() as u64;
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        ms / 3_600_000,
        (ms / 60_000) % 60,
        (ms / 1000) % 60,
        ms % 1000
    )
}

/// Read a sidecar file (UTF-8, falling back to Latin-1).
pub fn load(path: &Path) -> std::io::Result<Vec<Cue>> {
    let bytes = std::fs::read(path)?;
    let text = match String::from_utf8(bytes) {
        Ok(t) => t,
        Err(e) => e.into_bytes().iter().map(|&b| b as char).collect(),
    };
    Ok(parse(&text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn srt_roundtrip_with_offset() {
        let srt = "1\r\n00:00:01,500 --> 00:00:03,000\r\nHello\r\nthere\r\n\r\n2\r\n00:01:00,000 --> 00:01:02,250\r\nLater\r\n";
        let cues = parse(srt);
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].text, "Hello\nthere");
        let vtt = to_webvtt(&cues, 30.0);
        assert!(!vtt.contains("Hello"));
        assert!(vtt.contains("00:00:30.000 --> 00:00:32.250\nLater"));
    }
}
