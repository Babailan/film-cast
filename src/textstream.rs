//! Subtitles as HLS renditions, written while the file is converted.
//!
//! Every text track becomes a growing WebVTT media playlist (`s{k}.m3u8`)
//! made of fixed-length chunks (`s{k}_00000.vtt`, …). Embedded tracks are
//! filled from the same demuxer pass that produces the video and audio, so
//! nothing has to be read in advance: a chunk is written as soon as the
//! demuxer has moved past its end. Subtitle files next to the video are
//! known up front and chunked the same way.
//!
//! Cue times inside a chunk are relative to the session's first frame, and
//! each chunk carries `X-TIMESTAMP-MAP` pointing at the first media
//! segment's decode time, which is how HLS players line WebVTT up with
//! fMP4 video.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use anyhow::Result;

use crate::subimage::Event;
use crate::subtitles::{Cue, RawCue, finish_cues, vtt_ts};

/// Plain text → WebVTT cue text.
fn escape_vtt(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// Length of one subtitle chunk, seconds.
pub const CHUNK_SECS: f64 = 6.0;
/// The demuxer may deliver a subtitle a little after video of the same time;
/// wait this long past a chunk's end before writing it.
const SETTLE_SECS: f64 = 2.0;

/// A text track to stream.
#[derive(Debug, Clone)]
pub struct TextTrack {
    pub name: String,
    pub language: Option<String>,
    pub source: TextSource,
}

#[derive(Debug, Clone)]
pub enum TextSource {
    /// Cues known up front (a subtitle file), in source-file time.
    File(Arc<Vec<Cue>>),
    /// Embedded track: index into `MediaInfo::subtitles`.
    Embedded(usize),
    /// Embedded image track (PGS, VobSub) read as text by OCR: index into
    /// `MediaInfo::subtitles`.
    Ocr(usize),
}

impl TextSource {
    /// Seconds past a chunk's end the demuxer may have to go before the
    /// chunk's cues are all known: an OCR cue is complete only once the
    /// subtitle that clears it has been read.
    pub fn lag_secs(&self) -> f64 {
        match self {
            TextSource::Ocr(_) => OCR_OPEN_MAX_SECS,
            _ => 0.0,
        }
    }
}

/// Media playlist of text track `k` inside a session directory.
pub fn playlist_name(k: usize) -> String {
    format!("s{k}.m3u8")
}

fn chunk_name(k: usize, n: usize) -> String {
    format!("s{k}_{n:05}.vtt")
}

/// Shared between the pipeline's pad probes and the writer thread.
pub struct TextStreams {
    pub tracks: Vec<TextTrack>,
    /// Samples collected from the demuxer, per track (unused for `File`).
    raw: Vec<Mutex<Vec<RawCue>>>,
    /// Furthest source-file time the demuxer has reached, in ns.
    demux_pos: AtomicU64,
    /// Chunks written so far, per track.
    written: Vec<AtomicU64>,
    finished: AtomicBool,
    /// Image tracks read as text: OCR work in flight, per track.
    ocr: Vec<Mutex<OcrState>>,
}

/// An image subtitle track being read as text. Display events go to a
/// worker thread in order; a cue is pushed once its end (the next clear or
/// show) is known.
#[derive(Default)]
struct OcrState {
    /// Times of events sent to the worker and not yet processed.
    pending: VecDeque<f64>,
    /// Start of the cue on screen, read but not yet ended.
    open: Option<f64>,
    worker: Option<mpsc::Sender<OcrJob>>,
}

enum OcrJob {
    Event(Event),
    /// End of the stream: push whatever is still on screen.
    Flush,
}

/// A cue still on screen this long after it started no longer holds
/// back the chunks it starts in (its end is then estimated).
const OCR_OPEN_MAX_SECS: f64 = 15.0;

impl TextStreams {
    pub fn new(tracks: Vec<TextTrack>) -> Arc<Self> {
        let n = tracks.len();
        Arc::new(TextStreams {
            tracks,
            raw: (0..n).map(|_| Mutex::default()).collect(),
            demux_pos: AtomicU64::new(0),
            written: (0..n).map(|_| AtomicU64::new(0)).collect(),
            finished: AtomicBool::new(false),
            ocr: (0..n).map(|_| Mutex::default()).collect(),
        })
    }

    /// A display event of image track `track`, to be read as text.
    pub(crate) fn push_image_event(self: &Arc<Self>, track: usize, event: Event) {
        let time = match &event {
            Event::Show { time, .. } | Event::Clear { time } => *time,
        };
        let mut st = self.ocr[track].lock().unwrap();
        if st.worker.is_none() {
            st.worker = self.spawn_ocr_worker(track);
        }
        if let Some(w) = &st.worker
            && w.send(OcrJob::Event(event)).is_ok()
        {
            st.pending.push_back(time);
        }
    }

    /// The image track's stream ended: its last cue ends here.
    pub(crate) fn finish_image_track(&self, track: usize) {
        if let Some(w) = &self.ocr[track].lock().unwrap().worker {
            let _ = w.send(OcrJob::Flush);
        }
    }

    fn spawn_ocr_worker(self: &Arc<Self>, track: usize) -> Option<mpsc::Sender<OcrJob>> {
        let (tx, rx) = mpsc::channel::<OcrJob>();
        // Weak: the worker ends when the session (and its sender) goes away.
        let weak = Arc::downgrade(self);
        let spawned = std::thread::Builder::new()
            .name(format!("ocr-{track}"))
            .spawn(move || {
                // The cue on screen: start and text.
                let mut open: Option<(f64, String)> = None;
                while let Ok(job) = rx.recv() {
                    let Some(this) = weak.upgrade() else { break };
                    let (end, next) = match job {
                        OcrJob::Event(Event::Show { time, bitmap, height }) => {
                            let t0 = std::time::Instant::now();
                            // Debugging aid: FILM_CAST_OCR_DUMP=<folder> keeps every image read.
                            if let (Ok(dir), Some(b)) =
                                (std::env::var("FILM_CAST_OCR_DUMP"), bitmap.for_ocr(height))
                            {
                                let name = format!("t{track}_{:09.3}.pgm", time);
                                let _ = std::fs::write(Path::new(&dir).join(name), b.to_pgm());
                            }
                            let text = match bitmap.for_ocr(height).map(|b| crate::ocr::recognize(&b)) {
                                Some(Ok(t)) => t,
                                Some(Err(e)) => {
                                    tracing::warn!("OCR failed at {time:.2}s: {e:#}");
                                    String::new()
                                }
                                None => String::new(),
                            };
                            tracing::debug!(
                                "OCR track {track} at {time:.2}s in {:.0} ms: {text:?}",
                                t0.elapsed().as_secs_f64() * 1000.0
                            );
                            (Some(time), (!text.is_empty()).then_some((time, text)))
                        }
                        OcrJob::Event(Event::Clear { time }) => (Some(time), None),
                        OcrJob::Flush => (None, None),
                    };
                    if let Some((start, text)) = open.take() {
                        let dur = end.map(|e| e - start).filter(|d| *d > 0.0);
                        this.push(track, (Some(start), dur, escape_vtt(&text)));
                    }
                    open = next;
                    let mut st = this.ocr[track].lock().unwrap();
                    if end.is_some() {
                        st.pending.pop_front();
                    }
                    st.open = open.as_ref().map(|o| o.0);
                }
            });
        match spawned {
            Ok(_) => Some(tx),
            Err(e) => {
                tracing::error!("could not start OCR: {e}");
                None
            }
        }
    }

    /// Source-file time up to which every track's cues are known: where the
    /// demuxer is, held back by image tracks whose OCR has not caught up or
    /// whose cue on screen has not ended yet.
    pub(crate) fn covered_secs(&self) -> f64 {
        let demux = self.demux_secs();
        let mut until = demux;
        for st in &self.ocr {
            let st = st.lock().unwrap();
            if let Some(&t) = st.pending.front() {
                until = until.min(t);
            }
            if let Some(s) = st.open
                && demux - s < OCR_OPEN_MAX_SECS
            {
                until = until.min(s);
            }
        }
        until
    }

    /// Track that takes embedded subtitle stream `index`, if any.
    pub fn track_for_embedded(&self, index: usize) -> Option<usize> {
        self.tracks
            .iter()
            .position(|t| matches!(t.source, TextSource::Embedded(i) | TextSource::Ocr(i) if i == index))
    }

    /// A subtitle sample from the demuxer (source-file time).
    pub fn push(&self, track: usize, cue: RawCue) {
        self.raw[track].lock().unwrap().push(cue);
    }

    /// The demuxer delivered data up to `ns` (source-file time).
    pub fn advance(&self, ns: u64) {
        self.demux_pos.fetch_max(ns, Ordering::Relaxed);
    }

    /// Samples collected so far for track `k`.
    pub(crate) fn raw(&self, k: usize) -> Vec<RawCue> {
        self.raw[k].lock().unwrap().clone()
    }

    /// The samples of track `k` a chunk `[lo, hi)` needs (see
    /// [`crate::subtitles::samples_near`]), appended to `out`.
    pub(crate) fn raw_near(&self, k: usize, lo: f64, hi: f64, out: &mut Vec<RawCue>) {
        crate::subtitles::samples_near(&self.raw[k].lock().unwrap(), lo, hi, out);
    }

    /// Furthest source-file time the demuxer has delivered, in seconds.
    pub(crate) fn demux_secs(&self) -> f64 {
        self.demux_pos.load(Ordering::Relaxed) as f64 / 1e9
    }

    /// Every track has at least one chunk, or the stream is complete.
    pub fn ready(&self) -> bool {
        self.finished.load(Ordering::Relaxed)
            || self.written.iter().all(|w| w.load(Ordering::Relaxed) > 0)
    }

    /// Write the first (empty) playlists so the master playlist never points
    /// at a missing file.
    pub fn init(&self, dir: &Path) -> Result<()> {
        for k in 0..self.tracks.len() {
            write_atomic(&dir.join(playlist_name(k)), &playlist(k, 0, None))?;
        }
        Ok(())
    }

    /// Write every chunk that is complete. `start` is the source-file time of
    /// the session's first frame; `timestamp_map` the first media segment's
    /// decode time in 90 kHz units; `end` the session length in seconds once
    /// conversion has finished (`None` while it runs).
    fn write_ready(
        &self,
        dir: &Path,
        start: f64,
        timestamp_map: u64,
        end: Option<f64>,
    ) -> Result<()> {
        let pos = self.covered_secs() - start;
        let complete = match end {
            Some(end) => (end / CHUNK_SECS).ceil().max(1.0) as usize,
            None => ((pos - SETTLE_SECS) / CHUNK_SECS).floor().max(0.0) as usize,
        };
        for (k, track) in self.tracks.iter().enumerate() {
            let done = self.written[k].load(Ordering::Relaxed) as usize;
            if done >= complete && end.is_none() {
                continue;
            }
            let cues = match &track.source {
                TextSource::File(c) => c.clone(),
                TextSource::Embedded(_) | TextSource::Ocr(_) => {
                    Arc::new(finish_cues(self.raw[k].lock().unwrap().clone()))
                }
            };
            for n in done..complete {
                let (a, b) = (n as f64 * CHUNK_SECS, (n + 1) as f64 * CHUNK_SECS);
                write_atomic(
                    &dir.join(chunk_name(k, n)),
                    &chunk(&cues, start, a, b, timestamp_map),
                )?;
            }
            self.written[k].store(complete as u64, Ordering::Relaxed);
            write_atomic(&dir.join(playlist_name(k)), &playlist(k, complete, end))?;
        }
        if end.is_some() {
            self.finished.store(true, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Keep writing chunks until `stop`. `start` returns the session's first
    /// frame once known; `finished` returns the session length once
    /// conversion has ended.
    pub fn spawn_writer(
        self: &Arc<Self>,
        dir: PathBuf,
        start: impl Fn() -> Option<f64> + Send + 'static,
        finished: impl Fn() -> Option<f64> + Send + 'static,
        stop: Arc<AtomicBool>,
    ) -> Result<()> {
        if self.tracks.is_empty() {
            return Ok(());
        }
        let this = self.clone();
        std::thread::Builder::new()
            .name("subtitle-chunks".into())
            .spawn(move || {
                let mut map = None;
                while !stop.load(Ordering::SeqCst) {
                    let end = finished();
                    if map.is_none() {
                        map = first_decode_time_90k(&dir);
                    }
                    // Without any media segment there is nothing to align to; 0 then.
                    let map = map.or(end.map(|_| 0));
                    if let (Some(start), Some(map)) = (start(), map) {
                        if let Err(e) = this.write_ready(&dir, start, map, end) {
                            tracing::warn!("writing subtitle chunks failed: {e:#}");
                        }
                        if end.is_some() {
                            break;
                        }
                    }
                    std::thread::sleep(Duration::from_millis(400));
                }
            })?;
        Ok(())
    }
}

fn playlist(k: usize, chunks: usize, end: Option<f64>) -> String {
    let mut p = format!(
        "#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-TARGETDURATION:{}\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:EVENT\n",
        CHUNK_SECS as u32
    );
    for n in 0..chunks {
        let len = match end {
            Some(end) if n + 1 == chunks => (end - n as f64 * CHUNK_SECS).clamp(0.001, CHUNK_SECS),
            _ => CHUNK_SECS,
        };
        p.push_str(&format!("#EXTINF:{len:.3},\n{}\n", chunk_name(k, n)));
    }
    if end.is_some() {
        p.push_str("#EXT-X-ENDLIST\n");
    }
    p
}

/// WebVTT chunk with the cues that start in `[a, b)` (session time).
///
/// Each cue is written once, in the chunk where it starts, even when it runs
/// past the chunk's end; that is how ffmpeg segments WebVTT. Repeating a cue in
/// every chunk it overlaps leaves merging the copies to the player, and Cast
/// receivers then cut it short or show it twice. A cue already showing when
/// the session starts goes into the first chunk.
///
/// `cues` are in start order, so the ones starting in the chunk are found by
/// binary search instead of a pass over the whole film.
pub(crate) fn chunk(cues: &[Cue], start: f64, a: f64, b: f64, timestamp_map: u64) -> String {
    let mut out = format!("WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:{timestamp_map},LOCAL:00:00:00.000\n\n");
    let at = |c: &Cue| (c.start - start).max(0.0);
    let first = cues.partition_point(|c| at(c) < a);
    let last = first + cues[first..].partition_point(|c| at(c) < b);
    for c in &cues[first..last] {
        let (s, e) = ((c.start - start).max(0.0), c.end - start);
        if e <= 0.0 || s < a || s >= b {
            continue;
        }
        out.push_str(&format!(
            "{} --> {}\n{}\n\n",
            vtt_ts(s),
            vtt_ts(e),
            c.text
        ));
    }
    out
}

/// Replace `path` in one step so the HTTP server never serves half a file.
fn write_atomic(path: &Path, text: &str) -> Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Decode time of the first video (else audio) segment, in 90 kHz units:
/// `tfdt` of `*_00000.m4s` scaled by the `mdhd` timescale of `*_init00000.mp4`.
fn first_decode_time_90k(dir: &Path) -> Option<u64> {
    ["v", "a"].iter().find_map(|p| {
        let init = std::fs::read(dir.join(format!("{p}_init00000.mp4"))).ok()?;
        let seg = std::fs::read(dir.join(format!("{p}_00000.m4s"))).ok()?;
        let (timescale, t) = (timescale(&init)?, decode_time(&seg)?);
        Some((t as u128 * 90_000 / timescale as u128) as u64)
    })
}

/// Media timescale (`mdhd`) of an fMP4 init segment.
pub(crate) fn timescale(init: &[u8]) -> Option<u64> {
    let mdhd = find_box(init, &[b"moov", b"trak", b"mdia", b"mdhd"])?;
    let t = match mdhd.first()? {
        1 => be_u32(mdhd.get(20..24)?),
        _ => be_u32(mdhd.get(12..16)?),
    } as u64;
    (t > 0).then_some(t)
}

/// Track id (`tkhd`) of an fMP4 init segment's first track.
pub(crate) fn track_id(init: &[u8]) -> Option<u32> {
    let tkhd = find_box(init, &[b"moov", b"trak", b"tkhd"])?;
    Some(match tkhd.first()? {
        1 => be_u32(tkhd.get(20..24)?),
        _ => be_u32(tkhd.get(12..16)?),
    })
}

/// Whether the first sample of an fMP4 media segment is a sync sample
/// (keyframe), from `trun` first-sample or per-sample flags, else `tfhd`
/// default flags. `None` if the segment says nothing.
pub(crate) fn starts_with_sync(seg: &[u8]) -> Option<bool> {
    let trun = find_box(seg, &[b"moof", b"traf", b"trun"])?;
    let tr_flags = be_u32(trun.get(0..4)?) & 0x00ff_ffff;
    let mut o = 8;
    if tr_flags & 0x1 != 0 {
        o += 4; // data offset
    }
    let flags = if tr_flags & 0x4 != 0 {
        Some(be_u32(trun.get(o..o + 4)?))
    } else if tr_flags & 0x400 != 0 {
        let mut p = o;
        if tr_flags & 0x100 != 0 {
            p += 4;
        }
        if tr_flags & 0x200 != 0 {
            p += 4;
        }
        Some(be_u32(trun.get(p..p + 4)?))
    } else {
        let tfhd = find_box(seg, &[b"moof", b"traf", b"tfhd"])?;
        let f = be_u32(tfhd.get(0..4)?) & 0x00ff_ffff;
        let mut p = 8;
        for (bit, len) in [(0x1, 8), (0x2, 4), (0x8, 4), (0x10, 4)] {
            if f & bit != 0 {
                p += len;
            }
        }
        if f & 0x20 != 0 {
            Some(be_u32(tfhd.get(p..p + 4)?))
        } else {
            None
        }
    };
    // sample_is_non_sync_sample
    flags.map(|f| f & 0x0001_0000 == 0)
}

/// Whether an fMP4 media segment starts a fragment: `cmafmux` gives the
/// first chunk of each fragment its own first-sample flags, and a video
/// fragment starts at a keyframe (open-GOP ones are not flagged as sync).
pub(crate) fn starts_fragment(seg: &[u8]) -> bool {
    find_box(seg, &[b"moof", b"traf", b"trun"])
        .and_then(|trun| trun.get(0..4))
        .is_some_and(|f| be_u32(f) & 0x4 != 0)
}

/// Composition offset of the first sample of an fMP4 media segment, in
/// timescale units (its presentation time minus its decode time); 0 when
/// the fragment has none.
pub(crate) fn first_composition_offset(seg: &[u8]) -> Option<i64> {
    let trun = find_box(seg, &[b"moof", b"traf", b"trun"])?;
    let version = *trun.first()?;
    let tr_flags = be_u32(trun.get(0..4)?) & 0x00ff_ffff;
    if tr_flags & 0x800 == 0 {
        return Some(0);
    }
    let mut p = 8;
    for bit in [0x1, 0x4, 0x100, 0x200, 0x400] {
        if tr_flags & bit != 0 {
            p += 4;
        }
    }
    let raw = be_u32(trun.get(p..p + 4)?);
    Some(if version == 1 { raw as i32 as i64 } else { raw as i64 })
}

/// Decode time (`tfdt`) of the first fragment in an fMP4 media segment, in
/// timescale units.
pub(crate) fn decode_time(seg: &[u8]) -> Option<u64> {
    let tfdt = find_box(seg, &[b"moof", b"traf", b"tfdt"])?;
    Some(match tfdt.first()? {
        1 => u64::from_be_bytes(tfdt.get(4..12)?.try_into().ok()?),
        _ => be_u32(tfdt.get(4..8)?) as u64,
    })
}

fn be_u32(b: &[u8]) -> u32 {
    u32::from_be_bytes(b.try_into().unwrap_or([0; 4]))
}

/// Payload of the box at `path` (each step a child of the previous).
fn find_box<'a>(mut data: &'a [u8], path: &[&[u8; 4]]) -> Option<&'a [u8]> {
    for want in path {
        let mut found = None;
        let mut rest = data;
        while rest.len() >= 8 {
            let size = be_u32(&rest[0..4]) as usize;
            let (header, size) = match size {
                1 => (16, u64::from_be_bytes(rest.get(8..16)?.try_into().ok()?) as usize),
                0 => (8, rest.len()),
                s => (8, s),
            };
            if size < header || size > rest.len() {
                return None;
            }
            if &rest[4..8] == *want {
                found = Some(&rest[header..size]);
                break;
            }
            rest = &rest[size..];
        }
        data = found?;
    }
    Some(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        v.extend_from_slice(kind);
        v.extend_from_slice(body);
        v
    }

    /// Chunks made from only the samples near them are the same as chunks
    /// made from every sample: cues with and without durations, duplicates,
    /// gaps longer than 8 s, out of order, missing timestamps.
    #[test]
    fn chunk_from_nearby_samples_matches_all_samples() {
        let mut seed = 12345u64;
        let mut rnd = |n: u64| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        let mut raw: Vec<RawCue> = Vec::new();
        let mut t = 0.0;
        while t < 3600.0 {
            t += match rnd(10) {
                0 => 0.0,                     // same time as the last one
                1 => 9.0 + rnd(30) as f64,    // long gap
                _ => 0.5 + rnd(40) as f64 / 10.0,
            };
            let dur = (rnd(3) == 0).then(|| 0.5 + rnd(50) as f64 / 10.0);
            let pts = (rnd(50) != 0).then_some(t);
            raw.push((pts, dur, format!("line {}", rnd(5))));
            if rnd(20) == 0 {
                raw.push(raw.last().unwrap().clone()); // seen by two runs
            }
        }
        // Delivered a little out of order.
        for i in (1..raw.len()).step_by(7) {
            raw.swap(i - 1, i);
        }
        let all = finish_cues(crate::vod::dedup_for_test(raw.clone()));
        for n in 0..(3700.0 / CHUNK_SECS) as usize {
            let (a, b) = (n as f64 * CHUNK_SECS, (n + 1) as f64 * CHUNK_SECS);
            let mut near = Vec::new();
            crate::subtitles::samples_near(&raw, a, b, &mut near);
            let near = finish_cues(crate::vod::dedup_for_test(near));
            assert_eq!(chunk(&all, 0.0, a, b, 0), chunk(&near, 0.0, a, b, 0), "chunk {n}");
        }
    }

    #[test]
    fn chunk_has_each_cue_once_where_it_starts() {
        let cues = vec![
            Cue { start: 98.0, end: 101.0, text: "x".into() },
            Cue { start: 100.0, end: 102.0, text: "a".into() },
            Cue { start: 105.0, end: 107.0, text: "b".into() },
            Cue { start: 107.0, end: 113.5, text: "c".into() },
            Cue { start: 112.0, end: 113.0, text: "d".into() },
        ];
        let first = chunk(&cues, 100.0, 0.0, 6.0, 900);
        assert!(first.starts_with("WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:900,LOCAL:00:00:00.000\n"));
        // Already showing when the session starts: kept, clamped to 0.
        assert!(first.contains("00:00:00.000 --> 00:00:01.000\nx"));
        // Runs past the chunk's end: whole, and only here.
        assert!(first.contains("00:00:05.000 --> 00:00:07.000\nb"));
        let second = chunk(&cues, 100.0, 6.0, 12.0, 900);
        assert!(!second.contains("\nb\n") && !second.contains("\nx\n"));
        assert!(second.contains("00:00:07.000 --> 00:00:13.500\nc"));
        assert!(!second.contains("\nd\n"));
    }

    #[test]
    fn playlist_ends_with_short_last_chunk() {
        let p = playlist(2, 3, Some(14.5));
        assert!(p.contains("#EXTINF:6.000,\ns2_00000.vtt"));
        assert!(p.contains("#EXTINF:2.500,\ns2_00002.vtt"));
        assert!(p.ends_with("#EXT-X-ENDLIST\n"));
        assert!(!playlist(0, 1, None).contains("ENDLIST"));
    }

    #[test]
    fn reads_decode_time() {
        let mut mdhd = vec![0u8; 4 + 8];
        mdhd.extend_from_slice(&24_000u32.to_be_bytes());
        mdhd.extend_from_slice(&[0; 8]);
        let init = bx(b"moov", &bx(b"trak", &bx(b"mdia", &bx(b"mdhd", &mdhd))));
        let mut tfdt = vec![1u8, 0, 0, 0];
        tfdt.extend_from_slice(&48_000u64.to_be_bytes());
        let seg = bx(b"moof", &bx(b"traf", &bx(b"tfdt", &tfdt)));
        let dir = std::env::temp_dir().join("film-cast-test-tfdt");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("v_init00000.mp4"), init).unwrap();
        std::fs::write(dir.join("v_00000.m4s"), seg).unwrap();
        assert_eq!(first_decode_time_90k(&dir), Some(180_000));
    }
}
