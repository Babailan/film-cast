//! Subtitles → WebVTT: sidecar files (.srt / .vtt next to the video) and
//! text tracks embedded in the container (SRT, ASS/SSA, WebVTT, tx3g).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow, bail};
use gstreamer as gst;
use gstreamer::prelude::*;

use crate::media::{MediaInfo, SubtitleStream, is_subtitle_caps};

#[derive(Debug, Clone)]
pub struct Cue {
    pub start: f64,
    pub end: f64,
    pub text: String,
}

/// Which subtitles to show.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SubtitleChoice {
    /// The first subtitle file if there is one, otherwise none.
    #[default]
    Auto,
    Off,
    /// A subtitle file: index into [`files`] (the one next to the video
    /// first, then those the user added).
    External(usize),
    /// Embedded track, index into `MediaInfo::subtitles`.
    Embedded(usize),
}

/// English name for an ISO 639-1/-2 code ("en", "eng" → "English").
pub fn language_name(code: &str) -> String {
    let c = code.to_ascii_lowercase();
    let name = match c.as_str() {
        "en" | "eng" => "English",
        "es" | "spa" => "Spanish",
        "fr" | "fre" | "fra" => "French",
        "de" | "ger" | "deu" => "German",
        "it" | "ita" => "Italian",
        "pt" | "por" => "Portuguese",
        "nl" | "dut" | "nld" => "Dutch",
        "sv" | "swe" => "Swedish",
        "no" | "nor" | "nb" | "nob" => "Norwegian",
        "da" | "dan" => "Danish",
        "fi" | "fin" => "Finnish",
        "pl" | "pol" => "Polish",
        "cs" | "cze" | "ces" => "Czech",
        "hu" | "hun" => "Hungarian",
        "ro" | "rum" | "ron" => "Romanian",
        "el" | "gre" | "ell" => "Greek",
        "tr" | "tur" => "Turkish",
        "ru" | "rus" => "Russian",
        "uk" | "ukr" => "Ukrainian",
        "ar" | "ara" => "Arabic",
        "he" | "heb" => "Hebrew",
        "hi" | "hin" => "Hindi",
        "th" | "tha" => "Thai",
        "vi" | "vie" => "Vietnamese",
        "id" | "ind" => "Indonesian",
        "ms" | "may" | "msa" => "Malay",
        "tl" | "tgl" | "fil" => "Filipino",
        "zh" | "chi" | "zho" => "Chinese",
        "ja" | "jpn" => "Japanese",
        "ko" | "kor" => "Korean",
        "und" => "Unknown",
        _ => return code.to_string(),
    };
    name.to_string()
}

/// Read every text subtitle track embedded in `media` in one pass over the
/// file. Returns cues per entry of `media.subtitles` (`None` for image
/// formats). `progress` receives the furthest file position read, in ns.
/// Blocking: the whole file is demuxed (no decoding), so this runs at
/// roughly disk speed.
pub fn extract_embedded(
    media: &MediaInfo,
    cancel: &AtomicBool,
    progress: &AtomicU64,
) -> Result<Vec<Option<Vec<Cue>>>> {
    let n = media.subtitles.len();
    let wanted: Vec<bool> = media.subtitles.iter().map(|s| s.text).collect();
    if !wanted.iter().any(|w| *w) {
        return Ok(vec![None; n]);
    }

    let pipeline = gst::Pipeline::new();
    let src = gst::ElementFactory::make("filesrc")
        .property("location", media.path.to_string_lossy().to_string())
        .build()?;
    let parse = gst::ElementFactory::make("parsebin").build()?;
    pipeline.add_many([&src, &parse])?;
    src.link(&parse)?;

    let collected: Arc<Mutex<Vec<Vec<RawCue>>>> = Arc::new(Mutex::new(vec![Vec::new(); n]));
    let seen_subs = Arc::new(Mutex::new(0usize));
    let progress_ns = Arc::new(AtomicU64::new(0));
    {
        let ids: Vec<Option<String>> = media
            .subtitles
            .iter()
            .map(|s| s.stream_id.clone())
            .collect();
        let (collected, progress_ns, weak) =
            (collected.clone(), progress_ns.clone(), pipeline.downgrade());
        parse.connect_pad_added(move |_, pad| {
            let Some(pipeline) = weak.upgrade() else {
                return;
            };
            let caps = pad
                .current_caps()
                .or_else(|| pad.stream().and_then(|s| s.caps()))
                .unwrap_or_else(|| pad.query_caps(None));
            let st = caps.structure(0);
            let name = st.map(|s| s.name().to_string()).unwrap_or_default();

            // Which embedded subtitle is this? Match by stream id, else by order.
            let index = if is_subtitle_caps(&name) {
                let id = pad
                    .stream()
                    .and_then(|s| s.stream_id())
                    .map(|s| s.to_string());
                let by_id = id.and_then(|id| ids.iter().position(|i| i.as_deref() == Some(&id)));
                let mut seen = seen_subs.lock().unwrap();
                let i = by_id.unwrap_or(*seen);
                *seen += 1;
                (i < wanted.len() && wanted[i]).then_some(i)
            } else {
                None
            };
            let kind = TextKind::from_caps(&name, st);

            let collected = collected.clone();
            let progress_ns = progress_ns.clone();
            pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                if let Some(gst::PadProbeData::Buffer(buf)) = &info.data {
                    if let Some(pts) = buf.pts() {
                        progress_ns.fetch_max(pts.nseconds(), Ordering::Relaxed);
                    }
                    if let Some(i) = index
                        && let Ok(map) = buf.map_readable()
                    {
                        let raw = String::from_utf8_lossy(map.as_slice());
                        let text = kind.to_vtt(raw.trim_end_matches('\0'));
                        if !text.trim().is_empty() {
                            collected.lock().unwrap()[i].push((
                                buf.pts().map(|t| t.seconds_f64()),
                                buf.duration().map(|t| t.seconds_f64()),
                                text,
                            ));
                        }
                    }
                }
                gst::PadProbeReturn::Ok
            });

            if let Ok(sink) = gst::ElementFactory::make("fakesink")
                .property("sync", false)
                .property("async", false)
                .build()
                && pipeline.add(&sink).is_ok()
            {
                let _ = sink.sync_state_with_parent();
                let _ = pad.link(&sink.static_pad("sink").unwrap());
            }
        });
    }

    let bus = pipeline
        .bus()
        .ok_or_else(|| anyhow!("pipeline has no bus"))?;
    pipeline
        .set_state(gst::State::Playing)
        .context("could not read the file's subtitles")?;
    let result = loop {
        if cancel.load(Ordering::Relaxed) {
            break Err(anyhow!("cancelled"));
        }
        progress.store(progress_ns.load(Ordering::Relaxed), Ordering::Relaxed);
        let Some(msg) = bus.timed_pop(gst::ClockTime::from_mseconds(200)) else {
            continue;
        };
        match msg.view() {
            gst::MessageView::Eos(_) => break Ok(()),
            gst::MessageView::Error(e) => break Err(anyhow!("{}", e.error())),
            _ => {}
        }
    };
    let _ = pipeline.set_state(gst::State::Null);
    result?;

    let collected = std::mem::take(&mut *collected.lock().unwrap());
    Ok(collected
        .into_iter()
        .enumerate()
        .map(|(i, raw)| media.subtitles[i].text.then(|| finish_cues(raw)))
        .collect())
}

/// A subtitle sample from the demuxer: (pts, duration, WebVTT text), seconds.
pub(crate) type RawCue = (Option<f64>, Option<f64>, String);

/// Longest a cue without a duration is shown.
const MAX_CUE_SECS: f64 = 8.0;

/// The samples of `raw` that a chunk starting at `lo` and ending before
/// `hi` needs: those starting in `[lo, hi + 8 s]` and the first one after,
/// which give the cues in the chunk their end times in [`finish_cues`]
/// (a cue without a duration ends at the next one, after at most 8 s).
/// Copies only these, not every sample collected so far. Appends to `out`.
pub(crate) fn samples_near(raw: &[RawCue], lo: f64, hi: f64, out: &mut Vec<RawCue>) {
    let until = hi + MAX_CUE_SECS;
    let mut next: Option<&RawCue> = None;
    for r in raw {
        let Some(t) = r.0 else { continue };
        if t >= lo && t <= until {
            out.push(r.clone());
        } else if t > until && next.is_none_or(|n| n.0.is_some_and(|nt| t < nt)) {
            next = Some(r);
        }
    }
    out.extend(next.cloned());
}

/// Turn (pts, duration, text) samples into ordered cues with an end time.
pub(crate) fn finish_cues(mut raw: Vec<RawCue>) -> Vec<Cue> {
    raw.retain(|r| r.0.is_some());
    raw.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
    let starts: Vec<f64> = raw.iter().map(|r| r.0.unwrap()).collect();
    raw.into_iter()
        .enumerate()
        .map(|(i, (pts, dur, text))| {
            let start = pts.unwrap();
            let end = match dur.filter(|d| *d > 0.0) {
                Some(d) => start + d,
                None => starts
                    .get(i + 1)
                    .copied()
                    .filter(|n| *n > start)
                    .unwrap_or(start + 4.0)
                    .min(start + MAX_CUE_SECS),
            };
            Cue { start, end, text }
        })
        .collect()
}

#[derive(Clone, Copy)]
pub(crate) enum TextKind {
    Plain,
    Pango,
    Ass,
    Vtt,
}

impl TextKind {
    pub(crate) fn from_caps(name: &str, s: Option<&gst::StructureRef>) -> Self {
        match name {
            "application/x-ass" | "application/x-ssa" => TextKind::Ass,
            "application/x-subtitle-vtt" | "text/vtt" => TextKind::Vtt,
            "text/x-raw"
                if s.and_then(|s| s.get::<String>("format").ok()).as_deref()
                    == Some("pango-markup") =>
            {
                TextKind::Pango
            }
            _ => TextKind::Plain,
        }
    }

    pub(crate) fn to_vtt(self, raw: &str) -> String {
        match self {
            TextKind::Plain => escape(raw),
            TextKind::Vtt => raw.trim().to_string(),
            TextKind::Pango => keep_basic_tags(raw),
            TextKind::Ass => ass_to_vtt(raw),
        }
    }
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Keep `<i>`, `<b>`, `<u>` (and their closing tags); drop every other tag.
fn keep_basic_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(open) = rest.find('<') {
        out.push_str(&rest[..open]);
        let Some(close) = rest[open..].find('>') else {
            out.push_str("&lt;");
            rest = &rest[open + 1..];
            continue;
        };
        let tag = &rest[open + 1..open + close];
        let bare = tag.trim_start_matches('/').trim().to_ascii_lowercase();
        if matches!(bare.as_str(), "i" | "b" | "u") {
            out.push('<');
            out.push_str(&tag.to_ascii_lowercase());
            out.push('>');
        }
        rest = &rest[open + close + 1..];
    }
    out.push_str(rest);
    // Pango escapes quotes; WebVTT only needs &amp; &lt; &gt;, and some TV
    // players show other entities literally.
    let out = out
        .replace("&apos;", "'")
        .replace("&#39;", "'")
        .replace("&quot;", "\"");
    escape_bare_amps(out.trim())
}

/// `&` that does not start an entity (`&amp;`, `&#39;`…) becomes `&amp;`.
fn escape_bare_amps(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for (i, c) in s.char_indices() {
        if c == '&' {
            let tail = &s[i + 1..];
            let entity = tail
                .find(';')
                .filter(|&n| n > 0 && n <= 8)
                .is_some_and(|n| {
                    tail[..n]
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '#')
                });
            out.push_str(if entity { "&" } else { "&amp;" });
        } else {
            out.push(c);
        }
    }
    out
}

/// Matroska ASS block: `ReadOrder,Layer,Style,Name,MarginL,MarginR,MarginV,Effect,Text`.
/// Also accepts a bare `Dialogue:` line or plain text.
fn ass_to_vtt(raw: &str) -> String {
    let line = raw.trim();
    let text = if let Some(d) = line.strip_prefix("Dialogue:") {
        d.splitn(10, ',').nth(9).unwrap_or("")
    } else {
        let parts: Vec<&str> = line.splitn(9, ',').collect();
        if parts.len() == 9 && parts[0].trim().parse::<i64>().is_ok() {
            parts[8]
        } else {
            line
        }
    };
    // Italic/bold overrides survive as tags; everything else in {…} is dropped.
    let mut out = String::new();
    let mut italic = false;
    let mut bold = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' => {
                let mut block = String::new();
                for c in chars.by_ref() {
                    if c == '}' {
                        break;
                    }
                    block.push(c);
                }
                for tag in block.split('\\') {
                    match tag {
                        "i1" if !italic => {
                            out.push_str("<i>");
                            italic = true;
                        }
                        "i0" if italic => {
                            out.push_str("</i>");
                            italic = false;
                        }
                        "b1" if !bold => {
                            out.push_str("<b>");
                            bold = true;
                        }
                        "b0" if bold => {
                            out.push_str("</b>");
                            bold = false;
                        }
                        _ => {}
                    }
                }
            }
            '\\' => match chars.peek() {
                Some('N') | Some('n') => {
                    chars.next();
                    out.push('\n');
                }
                Some('h') => {
                    chars.next();
                    out.push(' ');
                }
                _ => out.push('\\'),
            },
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            c => out.push(c),
        }
    }
    if bold {
        out.push_str("</b>");
    }
    if italic {
        out.push_str("</i>");
    }
    out.trim().to_string()
}

/// One entry of a subtitle menu.
#[derive(Debug, Clone)]
pub struct SubtitleOption {
    pub choice: SubtitleChoice,
    pub label: String,
    /// False for image formats that can be neither read nor drawn in.
    pub available: bool,
    /// A picture track (PGS, VobSub, DVB).
    pub image: bool,
    /// Can be shown as text: a text track, or a picture track OCR can read
    /// on this PC. A picture track that cannot is burned in.
    pub readable: bool,
}

/// Everything a user can pick for `media`: Off, the subtitle files (next
/// to the video, then added by the user), then every embedded track.
pub fn options(media: &MediaInfo) -> Vec<SubtitleOption> {
    let plain = |choice, label: String| SubtitleOption {
        choice,
        label,
        available: true,
        image: false,
        readable: true,
    };
    let mut out = vec![plain(SubtitleChoice::Off, "Off".into())];
    for (k, p) in files(media).iter().enumerate() {
        out.push(plain(
            SubtitleChoice::External(k),
            format!("File: {}", p.file_name().unwrap_or_default().to_string_lossy()),
        ));
    }
    let ocr = crate::ocr::available();
    for (i, s) in media.subtitles.iter().enumerate() {
        let readable = s.text || (ocr && can_read(s));
        out.push(SubtitleOption {
            choice: SubtitleChoice::Embedded(i),
            label: if readable {
                s.label()
            } else if can_burn(s) {
                // Drawn into the picture, which means converting the video.
                format!("{} — burned in", s.label())
            } else {
                format!("{} — image, not supported", s.label())
            },
            available: readable || can_burn(s),
            image: !s.text,
            readable,
        });
    }
    out
}

/// Image formats that can be drawn into the picture: `dvdspu` takes PGS and
/// VobSub, `dvbsuboverlay` DVB.
pub fn can_burn(s: &SubtitleStream) -> bool {
    !s.text && matches!(s.format.as_str(), "PGS" | "VobSub" | "DVB")
}

/// Image formats that can be read as text (OCR): PGS and VobSub.
pub fn can_read(s: &SubtitleStream) -> bool {
    !s.text && matches!(s.format.as_str(), "PGS" | "VobSub")
}

/// Is embedded track `index` an image track (read by OCR or burned in)?
pub fn is_image(media: &MediaInfo, index: usize) -> bool {
    media.subtitles.get(index).is_some_and(|s| !s.text)
}

/// Fail early for a track that is missing or cannot be shown at all.
pub fn ensure_showable(media: &MediaInfo, index: usize) -> Result<()> {
    match media.subtitles.get(index) {
        None => bail!("the file has no subtitle track #{index}"),
        Some(s) if !s.text && !can_burn(s) => bail!(
            "subtitle track #{index} ({}) is an image format that cannot be shown",
            s.label()
        ),
        Some(_) => Ok(()),
    }
}

/// Fail early with a clear message for image-based tracks, which cannot be
/// exported as WebVTT.
pub fn ensure_text(media: &MediaInfo, index: usize) -> Result<()> {
    match media.subtitles.get(index) {
        None => bail!("the file has no subtitle track #{index}"),
        Some(s) if !s.text => bail!(
            "subtitle track #{index} ({}) is an image format; only text subtitles can be exported",
            s.label()
        ),
        Some(_) => Ok(()),
    }
}

/// `movie.srt`, `movie.en.srt`, `movie.vtt`… next to `video`.
/// Subtitle files for `media`: the one next to the video (if any), then
/// those the user added, without repeats.
pub fn files(media: &MediaInfo) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = find_sidecar(&media.path).into_iter().collect();
    for p in &media.subtitle_files {
        if !out.iter().any(|o| same_file(o, p)) {
            out.push(p.clone());
        }
    }
    out
}

fn same_file(a: &Path, b: &Path) -> bool {
    a == b
        || a.to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy())
}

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
    // In time order (files are not always), which chunking relies on.
    cues.sort_by(|a, b| a.start.total_cmp(&b.start));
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

pub(crate) fn vtt_ts(t: f64) -> String {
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

    #[test]
    fn ass_block_to_vtt() {
        assert_eq!(
            ass_to_vtt("12,0,Default,,0,0,0,,{\\an8}Hello\\N{\\i1}world{\\i0} & you"),
            "Hello\n<i>world</i> &amp; you"
        );
        assert_eq!(
            ass_to_vtt("Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Hi, there"),
            "Hi, there"
        );
    }

    #[test]
    fn pango_keeps_basic_tags() {
        assert_eq!(
            keep_basic_tags("<span foreground=\"red\"><i>Hey</i></span> &amp; <B>yo</B>"),
            "<i>Hey</i> &amp; <b>yo</b>"
        );
        assert_eq!(
            keep_basic_tags("Tom & Jerry &lt;3"),
            "Tom &amp; Jerry &lt;3"
        );
        assert_eq!(keep_basic_tags("I&apos;ll say &quot;hi&quot;"), "I'll say \"hi\"");
    }

    #[test]
    fn cues_get_end_times() {
        let c = finish_cues(vec![
            (Some(5.0), None, "b".into()),
            (Some(1.0), Some(2.0), "a".into()),
            (Some(30.0), None, "c".into()),
        ]);
        assert_eq!((c[0].start, c[0].end), (1.0, 3.0));
        assert_eq!((c[1].start, c[1].end), (5.0, 13.0));
        assert_eq!((c[2].start, c[2].end), (30.0, 34.0));
    }
}
