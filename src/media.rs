//! Probe a file with GStreamer's Discoverer.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use gstreamer as gst;
use gstreamer_pbutils as pbutils;
use gstreamer_pbutils::prelude::*;

#[derive(Debug, Clone, PartialEq)]
pub enum VideoCodec {
    H264,
    Hevc,
    Other(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum AudioCodec {
    Aac,
    Other(String),
}

#[derive(Debug, Clone)]
pub struct VideoStream {
    pub codec: VideoCodec,
    pub profile: Option<String>,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub bit_depth: u32,
    pub interlaced: bool,
    pub caps: String,
}

#[derive(Debug, Clone)]
pub struct AudioStream {
    pub codec: AudioCodec,
    pub channels: u32,
    pub language: Option<String>,
    pub caps: String,
}

#[derive(Debug, Clone)]
pub struct SubtitleStream {
    /// GStreamer stream id, used to find the same stream in a pipeline.
    pub stream_id: Option<String>,
    /// Short format name: SRT, ASS, WebVTT, tx3g, PGS, VobSub, DVB…
    pub format: String,
    pub language: Option<String>,
    pub title: Option<String>,
    /// Text-based (can be sent as WebVTT). Image formats need burn-in.
    pub text: bool,
}

impl SubtitleStream {
    /// "English — SDH (SRT)"
    pub fn label(&self) -> String {
        let lang = self
            .language
            .as_deref()
            .map(crate::subtitles::language_name)
            .unwrap_or_else(|| "Unknown".into());
        match self.title.as_deref().filter(|t| !t.trim().is_empty()) {
            Some(t) => format!("{lang} — {t} ({})", self.format),
            None => format!("{lang} ({})", self.format),
        }
    }
}

#[derive(Debug, Clone)]
pub struct MediaInfo {
    pub path: PathBuf,
    pub title: String,
    pub size_bytes: u64,
    pub duration: Option<f64>,
    pub video: Option<VideoStream>,
    pub audio: Vec<AudioStream>,
    /// Embedded subtitle tracks, in container order.
    pub subtitles: Vec<SubtitleStream>,
    /// Subtitle files (.srt / .vtt) the user added for this video, besides
    /// the one found next to it.
    pub subtitle_files: Vec<PathBuf>,
}

impl MediaInfo {
    /// Rough average bitrate of the whole file, in kbit/s.
    pub fn avg_kbps(&self) -> Option<u32> {
        let d = self.duration.filter(|d| *d > 1.0)?;
        Some((self.size_bytes as f64 * 8.0 / d / 1000.0) as u32)
    }

    /// The audio track played when the user picks none: the first English
    /// one, else the first track.
    pub fn default_audio(&self) -> usize {
        self.audio
            .iter()
            .position(|a| a.language.as_deref().is_some_and(is_english))
            .unwrap_or(0)
    }
}

/// `en`, `eng`, `en-US`, `English`...
fn is_english(lang: &str) -> bool {
    let l = lang.trim().to_ascii_lowercase();
    let primary = l.split(['-', '_']).next().unwrap_or("");
    matches!(primary, "en" | "eng" | "english")
}

pub fn probe(path: &Path) -> Result<MediaInfo> {
    let path =
        std::path::absolute(path).with_context(|| format!("cannot open {}", path.display()))?;
    if !path.is_file() {
        bail!("{} is not a file", path.display());
    }
    let uri = gst::glib::filename_to_uri(&path, None)?;
    let discoverer = pbutils::Discoverer::new(gst::ClockTime::from_seconds(30))?;
    let info = discoverer
        .discover_uri(&uri)
        .with_context(|| format!("could not read media info from {}", path.display()))?;

    let video = info.video_streams().into_iter().next().map(|v| {
        let caps = v.caps().ok_or(()).ok();
        let s = caps.as_ref().and_then(|c| c.structure(0));
        let name = s.map(|s| s.name().as_str()).unwrap_or("");
        let profile = s.and_then(|s| s.get::<String>("profile").ok());
        let codec = match name {
            "video/x-h264" => VideoCodec::H264,
            "video/x-h265" => VideoCodec::Hevc,
            other => VideoCodec::Other(other.trim_start_matches("video/").to_string()),
        };
        let bit_depth = s
            .and_then(|s| s.get::<u32>("bit-depth-luma").ok())
            .unwrap_or_else(|| depth_from_profile(profile.as_deref()));
        let fr = v.framerate();
        let fps = if fr.denom() > 0 {
            fr.numer() as f64 / fr.denom() as f64
        } else {
            0.0
        };
        VideoStream {
            codec,
            profile,
            width: v.width(),
            height: v.height(),
            fps,
            bit_depth,
            interlaced: v.is_interlaced(),
            caps: caps.map(|c| c.to_string()).unwrap_or_default(),
        }
    });

    let audio = info
        .audio_streams()
        .into_iter()
        .map(|a| {
            let caps = a.caps();
            let s = caps.as_ref().and_then(|c| c.structure(0));
            let name = s.map(|s| s.name().as_str()).unwrap_or("");
            let codec = match (name, s.and_then(|s| s.get::<i32>("mpegversion").ok())) {
                ("audio/mpeg", Some(2 | 4)) => AudioCodec::Aac,
                (other, _) => AudioCodec::Other(other.trim_start_matches("audio/").to_string()),
            };
            AudioStream {
                codec,
                channels: a.channels(),
                language: a.language().map(|l| l.to_string()),
                caps: caps.map(|c| c.to_string()).unwrap_or_default(),
            }
        })
        .collect();

    let subtitles = info
        .subtitle_streams()
        .into_iter()
        .map(|s| {
            let caps = s.caps();
            let st = caps.as_ref().and_then(|c| c.structure(0));
            let (format, text) = subtitle_format(st);
            let title = s
                .tags()
                .and_then(|t| t.get::<gst::tags::Title>().map(|v| v.get().to_string()));
            SubtitleStream {
                stream_id: s.stream_id().map(|id| id.to_string()),
                format,
                language: s.language().map(|l| l.to_string()),
                title,
                text,
            }
        })
        .collect();

    let title = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    Ok(MediaInfo {
        size_bytes: std::fs::metadata(&path)?.len(),
        duration: info.duration().map(|d| d.seconds_f64()),
        path,
        title,
        video,
        audio,
        subtitles,
        subtitle_files: Vec::new(),
    })
    .and_then(|m: MediaInfo| {
        if m.video.is_none() && m.audio.is_empty() {
            Err(anyhow!("no playable audio or video streams found"))
        } else {
            Ok(m)
        }
    })
}

/// Short name and "is text" for subtitle caps.
pub fn subtitle_format(s: Option<&gst::StructureRef>) -> (String, bool) {
    let name = s.map(|s| s.name().as_str()).unwrap_or("");
    let format = s.and_then(|s| s.get::<String>("format").ok());
    let (f, text) = match name {
        "text/x-raw" => match format.as_deref() {
            Some("pango-markup") => ("SRT", true),
            _ => ("Text", true),
        },
        "application/x-ass" => ("ASS", true),
        "application/x-ssa" => ("SSA", true),
        "application/x-subtitle-vtt" | "text/vtt" => ("WebVTT", true),
        "application/x-subtitle" | "application/x-subtitle-srt" => ("SRT", true),
        "subpicture/x-pgs" => ("PGS", false),
        "subpicture/x-dvd" => ("VobSub", false),
        "subpicture/x-dvb" => ("DVB", false),
        "" => ("unknown", false),
        other => return (other.to_string(), false),
    };
    (f.to_string(), text)
}

/// Is this pad/stream caps name a subtitle stream?
pub fn is_subtitle_caps(name: &str) -> bool {
    name.starts_with("text/")
        || name.starts_with("subpicture/")
        || name.starts_with("application/x-ass")
        || name.starts_with("application/x-ssa")
        || name.starts_with("application/x-subtitle")
        || name == "subtitle/x-kate"
}

fn depth_from_profile(profile: Option<&str>) -> u32 {
    match profile {
        Some(p) if p.contains("12") => 12,
        Some(p) if p.contains("10") => 10,
        _ => 8,
    }
}

impl std::fmt::Display for MediaInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "{}", self.path.display())?;
        writeln!(
            f,
            "  duration {}  size {:.1} GB  ~{} kbit/s",
            self.duration.map(crate::fmt_time).unwrap_or("?".into()),
            self.size_bytes as f64 / 1e9,
            self.avg_kbps().unwrap_or(0)
        )?;
        if let Some(v) = &self.video {
            writeln!(
                f,
                "  video {:?} {} {}x{} {:.3} fps {}-bit{}",
                v.codec,
                v.profile.as_deref().unwrap_or(""),
                v.width,
                v.height,
                v.fps,
                v.bit_depth,
                if v.interlaced { " interlaced" } else { "" }
            )?;
        }
        for (i, a) in self.audio.iter().enumerate() {
            writeln!(
                f,
                "  audio #{i} {:?} {} ch {}",
                a.codec,
                a.channels,
                a.language.as_deref().unwrap_or("")
            )?;
        }
        for (i, s) in self.subtitles.iter().enumerate() {
            writeln!(
                f,
                "  subtitle #{i} {}{}",
                s.label(),
                if s.text {
                    ""
                } else if crate::subtitles::can_burn(s) {
                    if crate::subtitles::can_read(s) {
                        "  [image: read as text (OCR), or burned in with --burn-subs]"
                    } else {
                        "  [image: burned in, converts the video]"
                    }
                } else {
                    "  [image: not supported]"
                }
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::is_english;

    #[test]
    fn english_codes() {
        for l in ["en", "eng", "EN", "en-US", "en_GB", "English"] {
            assert!(is_english(l), "{l}");
        }
        for l in ["hin", "hi", "", "fre", "und", "ben"] {
            assert!(!is_english(l), "{l}");
        }
    }
}
