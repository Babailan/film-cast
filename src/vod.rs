//! A full-length VOD stream, converted just in time, kept in memory only.
//!
//! The TV gets playlists that list the whole file from the start: 2 s video
//! and audio segments (`v_NNNNN.m4s`, `a_NNNNN.m4s`) and 6 s subtitle chunks,
//! with `#EXT-X-PLAYLIST-TYPE:VOD` and `#EXT-X-ENDLIST`. To the TV this is an
//! ordinary film: it can seek anywhere, as often as it likes, with its own
//! remote, and no live edge holds it back.
//!
//! Behind the playlists runs one conversion at a time (an [`Session`] in
//! [`Mode::Vod`], a "run"), which cuts video and audio into ~1 s CMAF chunks
//! whose decode times are positions in the file. The chunks stay in memory
//! ([`MemTrack`]); nothing is written to disk. A segment is the chunks that
//! start inside its 2 s. The run converts only a few seconds past the
//! furthest segment the TV has asked for, and drops chunks once they are sent,
//! so memory holds a few seconds of video, whatever the length of the film.
//! The TV keeps its own buffer.
//!
//! Copied video can only be decoded from a keyframe, and those can be 10 s
//! apart, so most segments start between keyframes. That is fine while the
//! TV plays them in order. When it jumps (a seek past what it has buffered),
//! the run is restarted at the keyframe before the requested segment, and
//! that segment then carries everything from the keyframe on: the TV decodes
//! from there and starts at exactly the time it asked for.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};

use crate::hls::{AUDIO_PL, MASTER, Mode, STARTUP_STALL, Session, SessionState, VIDEO_PL};
use crate::media::MediaInfo;
use crate::plan::{StreamPlan, VideoAction};
use crate::subtitles::{RawCue, finish_cues, samples_near};
use crate::textstream::{self, TextSource, TextTrack};

/// Length of a video or audio segment in the playlists, seconds.
pub const SEGMENT_SECS: f64 = 2.0;
/// Length of a subtitle segment, seconds.
const TEXT_SECS: f64 = textstream::CHUNK_SECS;
/// How far past the furthest requested segment a run converts, so the next
/// one is ready when the TV asks: remuxing is near instant, encoding is not.
const LOOKAHEAD_COPY_SECS: f64 = 5.0;
const LOOKAHEAD_TRANSCODE_SECS: f64 = 10.0;
/// A segment this far past what the current run has produced is a jump, not
/// the next one to wait for: the run restarts there.
const FAR_SECS: f64 = 8.0;
/// How long a request waits for its segment to be converted.
const SEGMENT_WAIT: Duration = Duration::from_secs(25);
/// How long a subtitle request waits for the demuxer to pass its chunk.
const TEXT_WAIT: Duration = Duration::from_secs(8);
/// The demuxer may deliver a subtitle a little after video of the same time.
const TEXT_SETTLE_SECS: f64 = 2.0;

const VIDEO_INIT: &str = "v_init.mp4";
const AUDIO_INIT: &str = "a_init.mp4";

/// A CMAF chunk (`moof` + `mdat`) in memory.
struct Chunk {
    /// Decode time of its first sample, file time.
    t: f64,
    /// Where it sits on a keyframe grid: the presentation time of the
    /// keyframe that starts it or came last before it (video), its decode
    /// time (audio).
    g: f64,
    /// Whether a decoder can start with it (always true for audio).
    key: bool,
    /// Whether it starts a muxer fragment.
    fragment: bool,
    data: Arc<Vec<u8>>,
}

#[derive(Default)]
struct MemInner {
    /// Bytes of a box not complete yet.
    pending: Vec<u8>,
    init_buf: Vec<u8>,
    init: Option<Arc<Vec<u8>>>,
    timescale: u64,
    /// Boxes of the chunk being assembled.
    current: Vec<u8>,
    chunks: VecDeque<Chunk>,
    held_bytes: usize,
    /// Some chunks were sent and dropped: the oldest held is no longer
    /// where the run started.
    dropped: bool,
    /// `g` of the last keyframe chunk.
    last_key: f64,
}

/// The muxer output of one rendition of a run, kept in memory: the init
/// segment and the chunks not sent yet.
pub(crate) struct MemTrack {
    video: bool,
    inner: Mutex<MemInner>,
    finished: AtomicBool,
}

impl MemTrack {
    pub(crate) fn new(video: bool) -> Arc<MemTrack> {
        Arc::new(MemTrack {
            video,
            inner: Mutex::default(),
            finished: AtomicBool::new(false),
        })
    }

    /// Muxer output, in whatever pieces it comes: split into boxes, the init
    /// segment (`ftyp` + `moov`) and chunks (`styp`? `moof` `mdat`).
    pub(crate) fn push(&self, data: &[u8]) {
        let mut m = self.inner.lock().unwrap();
        let mut pending = std::mem::take(&mut m.pending);
        pending.extend_from_slice(data);
        // Walk the complete boxes, then drop them from the front in one go
        // (removing each one by itself moved the megabytes after it again).
        let mut off = 0;
        loop {
            let p = &pending[off..];
            if p.len() < 8 {
                break;
            }
            let (header, size) = match u32::from_be_bytes(p[0..4].try_into().unwrap()) {
                1 if p.len() >= 16 => (16, u64::from_be_bytes(p[8..16].try_into().unwrap()) as usize),
                1 => break,
                0 => break, // "to the end": only known at the end
                s => (8, s as usize),
            };
            if size < header {
                tracing::warn!("muxer output is not ISO BMFF; dropping {} bytes", p.len());
                off = pending.len();
                break;
            }
            if p.len() < size {
                break;
            }
            let bx = p[..size].to_vec();
            off += size;
            self.take_box(&mut m, bx);
        }
        pending.drain(..off);
        m.pending = pending;
    }

    fn take_box(&self, m: &mut MemInner, bx: Vec<u8>) {
        match &bx[4..8] {
            b"ftyp" => m.init_buf = bx,
            b"moov" => {
                m.init_buf.extend_from_slice(&bx);
                m.timescale = textstream::timescale(&m.init_buf).unwrap_or(0);
                m.init = Some(Arc::new(std::mem::take(&mut m.init_buf)));
            }
            b"mdat" => {
                m.current.extend_from_slice(&bx);
                let data = std::mem::take(&mut m.current);
                let Some(t) = textstream::decode_time(&data).filter(|_| m.timescale > 0) else {
                    tracing::warn!("muxer chunk without a decode time; dropped");
                    return;
                };
                let key = !self.video || textstream::starts_with_sync(&data).unwrap_or(false);
                let scale = m.timescale as f64;
                let t = t as f64 / scale;
                let fragment = textstream::starts_fragment(&data);
                // Keyed runs cut video at every keyframe: each chunk starts
                // one, at the presentation time of its first sample.
                let g = if !self.video {
                    t
                } else if key || fragment {
                    t + textstream::first_composition_offset(&data).unwrap_or(0) as f64 / scale
                } else {
                    m.last_key
                };
                if self.video && (key || fragment) {
                    m.last_key = g;
                }
                m.held_bytes += data.len();
                m.chunks.push_back(Chunk {
                    t,
                    g,
                    key,
                    fragment,
                    data: Arc::new(data),
                });
            }
            _ => m.current.extend_from_slice(&bx), // styp, moof, prft, …
        }
    }

    /// The muxer is done (end of the file).
    pub(crate) fn finish(&self) {
        self.finished.store(true, Ordering::Relaxed);
    }

    pub(crate) fn init(&self) -> Option<Arc<Vec<u8>>> {
        self.inner.lock().unwrap().init.clone()
    }

    /// Decode time of the newest chunk.
    pub(crate) fn last_time(&self) -> Option<f64> {
        self.inner.lock().unwrap().chunks.back().map(|c| c.t)
    }

    /// Bytes held in memory.
    pub(crate) fn held_bytes(&self) -> usize {
        self.inner.lock().unwrap().held_bytes
    }

    /// Segment `[start, hi)` once all its chunks are there: the chunks that
    /// start in it, and with `lead_in` also those back to the last keyframe
    /// at or before `start` (`None` for `start`: from the oldest chunk held).
    /// `Ok(None)` while incomplete; `Err(())` if the chunks it needs are gone.
    fn segment(&self, start: Option<f64>, hi: f64, lead_in: bool) -> Result<Option<Vec<u8>>, ()> {
        let m = self.inner.lock().unwrap();
        let done = self.finished.load(Ordering::Relaxed);
        if !done && !m.chunks.back().is_some_and(|c| c.t >= hi) {
            return Ok(None);
        }
        let lo = match start {
            // From the run's start, which is gone once anything was dropped.
            None if m.dropped => return Err(()),
            None => f64::NEG_INFINITY,
            Some(s) if lead_in => match m.chunks.iter().rev().find(|c| c.key && c.t <= s + 0.001) {
                Some(c) => c.t,
                None => return Err(()),
            },
            Some(s) => s,
        };
        let mut out = Vec::new();
        for c in m.chunks.iter().filter(|c| c.t >= lo && c.t < hi) {
            out.extend_from_slice(&c.data);
        }
        Ok(Some(out))
    }

    /// Segment `[start, hi)` of a keyframe grid once its chunks are there:
    /// from the chunk that starts nearest `start` to the one nearest `hi`
    /// (video chunks start at keyframes, audio ones every 0.1 s). `Ok(None)`
    /// while incomplete; `Err(())` if its first chunk was sent and dropped.
    /// `last_key`: for video, the last keyframe before `hi`: its chunk
    /// (a whole keyframe interval) comes out once complete, so the segment
    /// is complete with it, without waiting for the next interval.
    fn segment_keyed(&self, start: f64, hi: f64, last_key: Option<f64>) -> Result<Option<Vec<u8>>, ()> {
        let m = self.inner.lock().unwrap();
        let done = self.finished.load(Ordering::Relaxed);
        let n = m.chunks.len();
        if let Some(k) = last_key
            && !done
            && !m.chunks.back().is_some_and(|c| c.g >= k - KEYED_SLACK)
        {
            return Ok(None);
        }
        let complete_before = |x: f64| m.chunks.partition_point(|c| c.g < x - KEYED_SLACK);
        let nearest = |x: f64| -> Option<usize> {
            if x.is_infinite() {
                return done.then_some(n);
            }
            let j = m.chunks.partition_point(|c| c.g < x);
            if j == n {
                return done.then_some(n);
            }
            Some(if j > 0 && x - m.chunks[j - 1].g < m.chunks[j].g - x { j - 1 } else { j })
        };
        let Some(lo) = nearest(start) else {
            return Ok(None);
        };
        if m.dropped && lo == 0 && m.chunks.front().is_none_or(|c| (c.g - start).abs() > KEYED_SLACK) {
            return Err(());
        }
        let hi = match last_key {
            Some(_) if hi.is_infinite() => done.then_some(n),
            Some(_) => Some(complete_before(hi)),
            None => nearest(hi),
        };
        let Some(hi) = hi else {
            return Ok(None);
        };
        let mut out = Vec::new();
        for c in m.chunks.range(lo..hi.max(lo)) {
            out.extend_from_slice(&c.data);
        }
        Ok(Some(out))
    }

    /// Drop chunks of a keyframe grid that come before `start` (sent),
    /// keeping the one that starts at it.
    fn drop_keyed_before(&self, start: f64) {
        let mut m = self.inner.lock().unwrap();
        while m.chunks.front().is_some_and(|c| c.g < start - KEYED_SLACK) {
            let c = m.chunks.pop_front().unwrap();
            m.held_bytes -= c.data.len();
            m.dropped = true;
        }
    }

    /// The chunks held, for the log: count, then (decode time, grid time,
    /// keyframe) of the first few and the last.
    fn describe(&self) -> String {
        let m = self.inner.lock().unwrap();
        let show = |c: &Chunk| format!("{:.3}/{:.3}{}{}", c.t, c.g, if c.key { "K" } else { "" }, if c.fragment { "F" } else { "" });
        let first: Vec<String> = m.chunks.iter().take(if self.video { 40 } else { 6 }).map(show).collect();
        format!(
            "{} chunks: {} … {}",
            m.chunks.len(),
            first.join(" "),
            m.chunks.back().map(show).unwrap_or_default()
        )
    }

    /// Whether a keyframe chunk at or before `t` is still held.
    fn has_key_before(&self, t: f64) -> bool {
        let m = self.inner.lock().unwrap();
        m.chunks.iter().any(|c| c.key && c.t <= t + 0.001)
    }

    /// Drop chunks that start before `t` (sent).
    fn drop_before(&self, t: f64) {
        let mut m = self.inner.lock().unwrap();
        while m.chunks.front().is_some_and(|c| c.t < t - 0.001) {
            let c = m.chunks.pop_front().unwrap();
            m.held_bytes -= c.data.len();
            m.dropped = true;
        }
    }
}

/// One conversion, started at the keyframe before segment `first`.
struct Run {
    /// Tells runs apart (counts up).
    n: u64,
    session: Arc<Session>,
    first: u64,
    /// Start and end of segment `first`, file time.
    start: f64,
    first_end: f64,
}

impl Run {
    fn track(&self, video: bool) -> Option<Arc<MemTrack>> {
        self.session.mem(video)
    }

    /// File time up to which this run has converted (every rendition).
    fn produced_until(&self) -> f64 {
        [true, false]
            .into_iter()
            .filter_map(|v| self.track(v))
            .map(|t| t.last_time().unwrap_or(self.start))
            .fold(f64::INFINITY, f64::min)
            .min(f64::MAX)
    }

    fn held_mb(&self) -> f64 {
        [true, false]
            .into_iter()
            .filter_map(|v| self.track(v))
            .map(|t| t.held_bytes())
            .sum::<usize>() as f64
            / 1_048_576.0
    }
}

/// What the TV fetched last from each rendition, to tell playing in order
/// from jumping: (run number, segment).
#[derive(Default)]
struct Requests {
    video: Option<(u64, u64)>,
    audio: Option<(u64, u64)>,
}

pub struct VodSession {
    pub id: String,
    pub plan: StreamPlan,
    media: MediaInfo,
    root: PathBuf,
    texts: Vec<TextTrack>,
    duration: f64,
    grid: Grid,
    lookahead: f64,
    run: Mutex<Arc<Run>>,
    /// Held while a run is being replaced.
    switching: tokio::sync::Mutex<()>,
    last: Mutex<Requests>,
    /// Whether any media segment has been served yet.
    played: AtomicBool,
    master: Mutex<Option<String>>,
    /// End of the furthest segment asked for from the current run, `f64` bits.
    wanted: AtomicU64,
    /// Subtitle samples collected by earlier runs, per track.
    old_cues: Mutex<Vec<Vec<RawCue>>>,
    /// File-time ranges earlier runs' demuxers went through.
    covered: Mutex<Vec<(f64, f64)>>,
}

fn load_f64(a: &AtomicU64) -> f64 {
    f64::from_bits(a.load(Ordering::Relaxed))
}

fn store_f64(a: &AtomicU64, v: f64) {
    a.store(v.to_bits(), Ordering::Relaxed);
}

impl VodSession {
    /// Start converting at `offset` (seconds into the file). The media must
    /// have a known duration.
    pub fn start(
        media: &MediaInfo,
        plan: &StreamPlan,
        root: &Path,
        offset: f64,
        texts: Vec<TextTrack>,
    ) -> Result<Arc<VodSession>> {
        let Some(duration) = media.duration.filter(|d| *d > 0.0) else {
            bail!("the file's duration is unknown");
        };
        let id = format!(
            "v{:x}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        );
        let lookahead = match plan.video {
            Some(VideoAction::Transcode { .. }) => LOOKAHEAD_TRANSCODE_SECS,
            _ => LOOKAHEAD_COPY_SECS,
        };
        let keys = match plan.video {
            Some(VideoAction::Copy(_)) => crate::keyframes::video_keyframes(&media.path),
            _ => None,
        };
        let (grid, gap) = Grid::for_file(keys.as_deref(), duration);
        if let Some(gap) = gap {
            tracing::warn!(
                id = %id,
                "the file's keyframe index leaves a {gap:.1}s gap; using 2s segments instead"
            );
        }
        let first = grid.at(offset.clamp(0.0, duration));
        let run = start_run(media, plan, root, &texts, &grid, first, lookahead)?;
        if grid.keyed {
            tracing::info!(
                id = %id,
                "VOD stream: {} segments starting at the file's keyframes (up to {:.1}s), \
                 starting with segment {first} at {}; converted {lookahead}s ahead of requests, in memory",
                grid.len(),
                grid.longest(),
                crate::fmt_time(grid.start(first))
            );
        } else {
            tracing::info!(
                id = %id,
                "VOD stream: {} segments of {SEGMENT_SECS}s{}, starting with segment {first}; \
                 converted {lookahead}s ahead of requests, in memory",
                grid.len(),
                match (&plan.video, gap) {
                    (Some(VideoAction::Copy(_)), Some(_)) => " (keyframe index has gaps)",
                    (Some(VideoAction::Copy(_)), None) => " (no keyframe index in the file)",
                    _ => "",
                }
            );
        }
        Ok(Arc::new(VodSession {
            id,
            plan: plan.clone(),
            media: media.clone(),
            root: root.to_path_buf(),
            old_cues: Mutex::new(vec![Vec::new(); texts.len()]),
            texts,
            duration,
            wanted: AtomicU64::new(grid.end_in_file(first).to_bits()),
            grid,
            lookahead,
            run: Mutex::new(run),
            switching: tokio::sync::Mutex::new(()),
            last: Mutex::default(),
            played: AtomicBool::new(false),
            master: Mutex::new(None),
            covered: Mutex::default(),
        }))
    }

    fn current(&self) -> Arc<Run> {
        self.run.lock().unwrap().clone()
    }

    fn segments(&self) -> u64 {
        self.grid.len()
    }

    /// Wait until the first segment of every rendition is converted, then
    /// build the master playlist from the negotiated formats.
    pub async fn wait_ready(&self, _min_secs: f64, timeout: Duration) -> Result<()> {
        let started = Instant::now();
        let run = self.current();
        let (start, hi) = (self.grid.start(run.first), self.grid.end(run.first));
        loop {
            if let Some(e) = run.session.state().error {
                bail!("conversion failed: {e}");
            }
            let ready = [true, false].into_iter().all(|v| match run.track(v) {
                None => true,
                Some(t) => {
                    t.init().is_some()
                        && matches!(
                            if self.grid.keyed {
                                t.segment_keyed(start, hi, v.then(|| self.grid.last_key_in(run.first)).flatten())
                            } else {
                                t.segment(None, hi, false)
                            },
                            Ok(Some(_))
                        )
                }
            });
            if ready {
                *self.master.lock().unwrap() = Some(run.session.master_playlist()?);
                return Ok(());
            }
            let nothing = [true, false]
                .into_iter()
                .filter_map(|v| run.track(v))
                .all(|t| t.init().is_none());
            if started.elapsed() > STARTUP_STALL && nothing {
                return Err(crate::hls::StreamStalled.into());
            }
            if started.elapsed() > timeout {
                for (v, t) in [true, false].into_iter().filter_map(|v| Some((v, run.track(v)?))) {
                    tracing::warn!(
                        "{} not ready for [{start:.3}, {hi:.3}): {}",
                        if v { "video" } else { "audio" },
                        t.describe()
                    );
                }
                bail!("conversion is too slow: no playable segment after {}s", timeout.as_secs());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Player time and file time are the same in this stream.
    pub fn start_time(&self) -> f64 {
        0.0
    }

    /// File time up to which conversion has gone.
    pub fn produced_secs(&self) -> f64 {
        self.current().produced_until()
    }

    /// Converted video and audio held in memory, MB.
    pub fn held_mb(&self) -> f64 {
        self.current().held_mb()
    }

    pub fn state(&self) -> SessionState {
        self.current().session.state()
    }

    /// Conversion follows the TV's requests, not its position.
    pub fn set_player_position(&self, _secs: f64) {}

    /// Ask for conversion up to at least `secs` (file time).
    fn want(&self, run: &Run, secs: f64) {
        if secs > load_f64(&self.wanted) {
            store_f64(&self.wanted, secs);
        }
        let floor = run.first_end;
        run.session
            .set_pace_limit(load_f64(&self.wanted).max(floor) + self.lookahead);
    }

    /// Contents of `name`, or `None` if there is no such file. `probe`: the
    /// player only reads the first bytes, for the segment's timestamps.
    pub async fn file(&self, name: &str, probe: bool) -> Result<Option<Vec<u8>>> {
        let numbered = |prefix: &str, ext: &str| {
            name.strip_prefix(prefix)?
                .strip_suffix(ext)?
                .parse::<u64>()
                .ok()
        };
        Ok(match name {
            MASTER => self.master.lock().unwrap().clone().map(String::into_bytes),
            VIDEO_PL => Some(self.media_playlist("v", VIDEO_INIT).into_bytes()),
            AUDIO_PL => Some(self.media_playlist("a", AUDIO_INIT).into_bytes()),
            VIDEO_INIT => self.init(true).await?.map(|b| b.to_vec()),
            AUDIO_INIT => self.init(false).await?.map(|b| b.to_vec()),
            _ => {
                if let Some(n) = numbered("v_", ".m4s") {
                    self.segment(true, n, probe).await?
                } else if let Some(n) = numbered("a_", ".m4s") {
                    self.segment(false, n, probe).await?
                } else if let Some((k, n)) = text_chunk_name(name) {
                    self.text_chunk(k, n).await?
                } else if let Some(k) = name
                    .strip_prefix('s')
                    .and_then(|s| s.strip_suffix(".m3u8"))
                    .and_then(|s| s.parse::<usize>().ok())
                    .filter(|k| *k < self.texts.len())
                {
                    Some(self.text_playlist(k).into_bytes())
                } else {
                    None
                }
            }
        })
    }

    fn media_playlist(&self, prefix: &str, init: &str) -> String {
        let count = self.segments();
        let mut p = format!(
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:{}\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-MAP:URI=\"{init}\"\n",
            (self.grid.longest().round() as u32).max(1)
        );
        for n in 0..count {
            let len = self.grid.len_of(n);
            p.push_str(&format!("#EXTINF:{len:.3},\n{prefix}_{n:05}.m4s\n"));
        }
        p.push_str("#EXT-X-ENDLIST\n");
        p
    }

    async fn init(&self, video: bool) -> Result<Option<Arc<Vec<u8>>>> {
        let deadline = Instant::now() + SEGMENT_WAIT;
        loop {
            let run = self.current();
            let Some(track) = run.track(video) else {
                return Ok(None);
            };
            if let Some(init) = track.init() {
                return Ok(Some(init));
            }
            if let Some(e) = run.session.state().error {
                bail!("conversion failed: {e}");
            }
            if Instant::now() > deadline {
                bail!("no init segment after {}s", SEGMENT_WAIT.as_secs());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Whether the TV asking for `seg` means it went somewhere the current run
    /// cannot serve: before its start, or past what it has converted and not
    /// just the next segment, or back to chunks already sent and dropped.
    /// (After a seek the TV may ask for audio and video at different places,
    /// keeping what it still has of one; restarting for each would make the
    /// two chase each other, hence "continues".)
    fn is_jump(&self, run: &Run, video: bool, seg: u64) -> bool {
        if seg < run.first {
            return true;
        }
        if seg == run.first || self.continues(video, seg) {
            return false;
        }
        let start = self.grid.start(seg);
        if start > run.produced_until() + FAR_SECS {
            return true;
        }
        if self.grid.keyed {
            // Every segment starts with its own keyframe chunk: anything
            // still held can be sent as it is.
            return false;
        }
        // Out of order within reach: needs the keyframe before it.
        let produced = run.track(video).and_then(|t| t.last_time()).unwrap_or(0.0);
        start <= produced && !run.track(video).is_some_and(|t| t.has_key_before(start))
    }

    /// Whether the TV asks for the segment after (or again) the one it last
    /// got from this rendition, from whichever run: it is filling its buffer
    /// on, not jumping.
    fn continues(&self, video: bool, seg: u64) -> bool {
        let last = self.last.lock().unwrap();
        let prev = if video { last.video } else { last.audio };
        matches!(prev, Some((_, p)) if p == seg || p + 1 == seg)
    }

    /// Whether the TV asks for `seg` right after (or again) the segment it
    /// last got from this rendition of this same run. Only then does the
    /// segment continue exactly where the TV's buffer ends.
    fn in_order(&self, run: &Run, video: bool, seg: u64) -> bool {
        let last = self.last.lock().unwrap();
        let prev = if video { last.video } else { last.audio };
        matches!(prev, Some((n, p)) if n == run.n && (p == seg || p + 1 == seg))
    }

    async fn segment(&self, video: bool, seg: u64, probe: bool) -> Result<Option<Vec<u8>>> {
        let count = self.segments();
        if seg >= count {
            return Ok(None);
        }
        let kind = if video { "video" } else { "audio" };
        let asked = Instant::now();
        let deadline = asked + SEGMENT_WAIT;
        let mut restarted = false;
        loop {
            let run = self.current();
            // Shaka fetches segment 0 when it loads a stream, only to read its
            // start time, then plays from where it was told to.
            let probe = probe
                || (seg == 0 && run.first != 0 && !self.played.load(Ordering::Relaxed));
            if let Some(e) = run.session.state().error {
                bail!("conversion failed: {e}");
            }
            let Some(track) = run.track(video) else {
                return Ok(None);
            };
            if self.is_jump(&run, video, seg) {
                if probe {
                    // Not worth a restart: the player only wants the time.
                    return self.timestamp_only(video, seg).await.map(Some);
                }
                if restarted {
                    // A later jump replaced the run this request started.
                    bail!("segment {seg} was superseded by another seek");
                }
                self.jump_to(seg, video).await?;
                restarted = true;
                continue;
            }
            let hi = self.grid.end(seg);
            let seg_start = self.grid.start(seg);
            self.want(&run, self.grid.end_in_file(seg));
            let in_order = self.in_order(&run, video, seg);
            let start = (seg != run.first).then_some(seg_start);
            let found = if self.grid.keyed {
                let last_key = video.then(|| self.grid.last_key_in(seg)).flatten();
                track.segment_keyed(seg_start, hi, last_key)
            } else {
                track.segment(start, hi, !in_order)
            };
            match found {
                Ok(Some(bytes)) if bytes.is_empty() => {
                    // Conversion finished before this segment of the playlist
                    // (the file's last frames come earlier, or its end is
                    // damaged). Not found would stop the TV short of the end
                    // with an error: give it an empty fragment and let it end.
                    tracing::debug!("{kind} segment {seg}: past the file's last frame, sent empty");
                    return self.timestamp_only(video, seg).await.map(Some);
                }
                Ok(Some(bytes)) => {
                    if !probe {
                        self.played.store(true, Ordering::Relaxed);
                        self.note_served(&run, video, seg, in_order, bytes.len());
                        // Sent: memory keeps only what comes after it.
                        if self.grid.keyed {
                            track.drop_keyed_before(seg_start);
                        } else {
                            track.drop_before(seg_start);
                        }
                    }
                    let waited = asked.elapsed();
                    if waited > Duration::from_secs(2) {
                        tracing::debug!(
                            "{kind} segment {seg} took {:.1}s to convert",
                            waited.as_secs_f64()
                        );
                    }
                    return Ok(Some(bytes));
                }
                Ok(None) => {}
                Err(()) => {
                    // Its chunks were already sent and dropped.
                    if restarted {
                        bail!("segment {seg} was superseded by another seek");
                    }
                    self.jump_to_anyway(&run, seg, kind).await?;
                    restarted = true;
                    continue;
                }
            }
            if Instant::now() > deadline {
                bail!(
                    "{kind} segment {seg} not converted after {}s (converted up to {:.1}s)",
                    SEGMENT_WAIT.as_secs(),
                    run.produced_until()
                );
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn note_served(&self, run: &Run, video: bool, seg: u64, in_order: bool, bytes: usize) {
        let kind = if video { "video" } else { "audio" };
        let mut last = self.last.lock().unwrap();
        let prev = if video { &mut last.video } else { &mut last.audio };
        match *prev {
            Some((n, p)) if n == run.n && p == seg => {
                tracing::debug!("TV asked for {kind} segment {seg} again")
            }
            Some((n, p)) if !in_order && seg != run.first => tracing::debug!(
                "TV asked for {kind} segment {seg} after {p} (run {n}), now run {}; \
                 sent from the keyframe before it ({:.1} MB)",
                run.n,
                bytes as f64 / 1_048_576.0
            ),
            _ => {}
        }
        *prev = Some((run.n, seg));
    }

    /// A media segment header that only gives segment `seg`'s start time
    /// (players read it to line the stream up with the playlist; Shaka reads
    /// segment 0 when it loads a stream).
    async fn timestamp_only(&self, video: bool, seg: u64) -> Result<Vec<u8>> {
        let init = self.init(video).await?.unwrap_or_default();
        let timescale = textstream::timescale(&init).unwrap_or(90_000);
        let track = textstream::track_id(&init).unwrap_or(1);
        tracing::debug!(
            "{} segment {seg}: timestamps only",
            if video { "video" } else { "audio" }
        );
        let t = (self.grid.start(seg) * timescale as f64).round() as u64;
        Ok(moof_with_decode_time(track, t))
    }

    /// Restart conversion at segment `seg`, unless another request already did.
    async fn jump_to(&self, seg: u64, video: bool) -> Result<()> {
        let _guard = self.switching.lock().await;
        if !self.is_jump(&self.current(), video, seg) {
            return Ok(());
        }
        self.restart_at(seg, if video { "video" } else { "audio" }).await
    }

    /// Restart conversion at segment `seg` (its chunks are gone from `run`),
    /// unless another request already replaced that run.
    async fn jump_to_anyway(&self, run: &Run, seg: u64, kind: &str) -> Result<()> {
        let _guard = self.switching.lock().await;
        if self.current().n != run.n {
            return Ok(());
        }
        self.restart_at(seg, kind).await
    }

    async fn restart_at(&self, seg: u64, kind: &str) -> Result<()> {
        tracing::info!(
            "TV jumped to {} ({kind} segment {seg}); converting from there",
            crate::fmt_time(self.grid.start(seg))
        );
        let started = Instant::now();
        let (media, plan, root, texts, grid, lookahead) = (
            self.media.clone(),
            self.plan.clone(),
            self.root.clone(),
            self.texts.clone(),
            self.grid.clone(),
            self.lookahead,
        );
        let run = tokio::task::spawn_blocking(move || {
            start_run(&media, &plan, &root, &texts, &grid, seg, lookahead)
        })
        .await??;
        store_f64(&self.wanted, self.grid.end_in_file(seg));
        self.want(&run, 0.0);
        let old = std::mem::replace(&mut *self.run.lock().unwrap(), run);
        self.keep_subtitles_of(&old);
        tracing::debug!(
            "conversion restarted in {:.0} ms",
            started.elapsed().as_secs_f64() * 1000.0
        );
        // Stopping a pipeline can block: not on the async threads.
        tokio::task::spawn_blocking(move || drop(old));
        Ok(())
    }

    /// Keep what a finished run collected of the embedded subtitles.
    fn keep_subtitles_of(&self, run: &Run) {
        if self.texts.is_empty() {
            return;
        }
        let text = &run.session.text;
        let mut old = self.old_cues.lock().unwrap();
        for (k, cues) in old.iter_mut().enumerate() {
            cues.extend(text.raw(k));
        }
        self.covered
            .lock()
            .unwrap()
            .push((run.session.start_time(), text.covered_secs()));
    }

    fn text_playlist(&self, k: usize) -> String {
        let count = (self.duration / TEXT_SECS).ceil().max(1.0) as usize;
        let mut p = format!(
            "#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-TARGETDURATION:{}\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:VOD\n",
            TEXT_SECS as u32
        );
        for n in 0..count {
            let len = (self.duration - n as f64 * TEXT_SECS).clamp(0.001, TEXT_SECS);
            p.push_str(&format!("#EXTINF:{len:.3},\ns{k}_{n:05}.vtt\n"));
        }
        p.push_str("#EXT-X-ENDLIST\n");
        p
    }

    /// Whether the demuxer of this or an earlier run went through `[a, b]`.
    fn text_covered(&self, run: &Run, a: f64, b: f64) -> bool {
        let mut ranges = self.covered.lock().unwrap().clone();
        let start = run.session.start_time();
        ranges.push((start, run.session.text.covered_secs()));
        // The chunk the TV jumped into starts before this run does; what
        // came before the jump is not coming, so wait only for the rest.
        let a = if start > a && start < b { start } else { a };
        covers(ranges, a, b)
    }

    async fn text_chunk(&self, k: usize, n: u64) -> Result<Option<Vec<u8>>> {
        let Some(track) = self.texts.get(k) else {
            return Ok(None);
        };
        let a = n as f64 * TEXT_SECS;
        if a >= self.duration {
            return Ok(None);
        }
        let b = (a + TEXT_SECS).min(self.duration);
        let cues = match &track.source {
            TextSource::File(cues) => cues.clone(),
            source @ (TextSource::Embedded(_) | TextSource::Ocr(_)) => {
                // OCR takes a moment per image, and its cues end only when
                // the next subtitle is read: give image tracks longer.
                let lag = source.lag_secs();
                let wait = if lag > 0.0 { TEXT_WAIT * 2 } else { TEXT_WAIT };
                let deadline = Instant::now() + wait;
                let settled = (b + TEXT_SETTLE_SECS).min(self.duration);
                // The demuxer has to get past the chunk for its cues.
                self.want(&self.current(), settled + lag + 0.5);
                let run = loop {
                    let run = self.current();
                    if self.text_covered(&run, a, settled)
                        || run.session.eos()
                        || Instant::now() > deadline
                    {
                        break run;
                    }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                };
                // Only the samples around this chunk, not the whole film so far.
                let mut raw = Vec::new();
                samples_near(&self.old_cues.lock().unwrap()[k], a, b, &mut raw);
                run.session.text.raw_near(k, a, b, &mut raw);
                Arc::new(finish_cues(dedup(raw)))
            }
        };
        // Cue times are file times, and so are the media decode times.
        Ok(Some(textstream::chunk(&cues, 0.0, a, b, 0).into_bytes()))
    }
}

fn start_run(
    media: &MediaInfo,
    plan: &StreamPlan,
    root: &Path,
    texts: &[TextTrack],
    grid: &Grid,
    first: u64,
    lookahead: f64,
) -> Result<Arc<Run>> {
    let (start, first_end) = (grid.start(first), grid.end_in_file(first));
    let mode = if grid.keyed { Mode::VodKeyed } else { Mode::Vod };
    let session = Session::start_with(media, plan, root, start, texts.to_vec(), mode)?;
    session.set_pace_limit(first_end + lookahead);
    static RUNS: AtomicU64 = AtomicU64::new(0);
    Ok(Arc::new(Run {
        n: RUNS.fetch_add(1, Ordering::Relaxed),
        session,
        first,
        start,
        first_end,
    }))
}

/// A tail shorter than this joins the segment before it: no frame may start
/// in a sliver that short, and the TV fails on an empty last segment.
const MIN_TAIL_SECS: f64 = 0.5;

fn segment_count(duration: f64) -> u64 {
    let full = (duration / SEGMENT_SECS).floor() as u64;
    let tail = duration - full as f64 * SEGMENT_SECS;
    if tail >= MIN_TAIL_SECS || full == 0 {
        full + 1
    } else {
        full
    }
}

/// How far a chunk of a keyframe grid may start from its segment's listed
/// start: the muxer's times and the file's index differ by a frame or two,
/// and audio chunks are 0.1 s long.
const KEYED_SLACK: f64 = 0.2;

/// Where the playlists' segments start (video and audio alike).
///
/// Players such as Shaka (the Cast receiver's HLS player) put each segment
/// where the playlist says it starts, not where its own timestamps say: the
/// first one after a seek lands at its listed start, the rest follow on. A
/// segment that really starts elsewhere shifts picture and sound against
/// the subtitles by the difference. Copied video can only start at a
/// keyframe, so with the file's keyframe index the segments start exactly
/// at keyframes (`keyed`); without one, or when the video is converted
/// (which starts anywhere), every `SEGMENT_SECS`.
#[derive(Debug, Clone)]
pub(crate) struct Grid {
    starts: Vec<f64>,
    /// The file's keyframes (keyed grids only).
    keys: Vec<f64>,
    duration: f64,
    pub(crate) keyed: bool,
}

/// Longest keyed segment allowed. A longer one means the file's keyframe
/// index skips a stretch: that segment would be held whole in memory (hundreds
/// of MB for a 4K film) and take long to convert, so such a file gets the
/// uniform grid instead.
pub(crate) const MAX_KEYED_SEGMENT_SECS: f64 = 20.0;

impl Grid {
    /// The keyed grid when the file's keyframes are known and no segment
    /// would be longer than `MAX_KEYED_SEGMENT_SECS`; otherwise the uniform
    /// grid, with the too-long segment's length when that was the reason.
    pub(crate) fn for_file(keys: Option<&[f64]>, duration: f64) -> (Grid, Option<f64>) {
        match keys.map(|k| Grid::keyed(k, duration)) {
            Some(g) if g.longest() <= MAX_KEYED_SEGMENT_SECS => (g, None),
            Some(g) => (Grid::uniform(duration), Some(g.longest())),
            None => (Grid::uniform(duration), None),
        }
    }

    pub(crate) fn uniform(duration: f64) -> Grid {
        let count = segment_count(duration);
        Grid {
            starts: (0..count).map(|n| n as f64 * SEGMENT_SECS).collect(),
            keys: Vec::new(),
            duration,
            keyed: false,
        }
    }

    /// Segments that start at keyframes `keys` (ascending), each at least
    /// `SEGMENT_SECS` long, the first at 0.
    pub(crate) fn keyed(keys: &[f64], duration: f64) -> Grid {
        let mut starts = vec![0.0];
        for &k in keys {
            if k - starts.last().unwrap() >= SEGMENT_SECS && duration - k >= MIN_TAIL_SECS {
                starts.push(k);
            }
        }
        Grid {
            starts,
            keys: keys.to_vec(),
            duration,
            keyed: true,
        }
    }

    /// The last keyframe before the end of segment `n` (keyed grids).
    pub(crate) fn last_key_in(&self, n: u64) -> Option<f64> {
        if !self.keyed {
            return None;
        }
        let end = self.end(n);
        let i = self.keys.partition_point(|k| *k < end - 1e-6);
        Some(self.keys.get(i.checked_sub(1)?).copied().unwrap_or(self.start(n)).max(self.start(n)))
    }

    pub(crate) fn len(&self) -> u64 {
        self.starts.len() as u64
    }

    pub(crate) fn start(&self, n: u64) -> f64 {
        self.starts[(n as usize).min(self.starts.len() - 1)]
    }

    /// End of segment `n` (the last one runs to the end: infinity).
    pub(crate) fn end(&self, n: u64) -> f64 {
        self.starts.get(n as usize + 1).copied().unwrap_or(f64::INFINITY)
    }

    /// End of segment `n`, the last one ending at the file's end.
    fn end_in_file(&self, n: u64) -> f64 {
        self.end(n).min(self.duration)
    }

    /// Length of segment `n` as the playlist lists it.
    pub(crate) fn len_of(&self, n: u64) -> f64 {
        (self.end_in_file(n) - self.start(n)).max(0.001)
    }

    /// The segment that `secs` falls in.
    pub(crate) fn at(&self, secs: f64) -> u64 {
        (self.starts.partition_point(|s| *s <= secs).max(1) - 1) as u64
    }

    fn longest(&self) -> f64 {
        (0..self.len()).map(|n| self.len_of(n)).fold(0.0, f64::max)
    }
}

/// A `moof` with one track fragment that has no samples, decoding at `t`.
fn moof_with_decode_time(track: u32, t: u64) -> Vec<u8> {
    fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut b = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        b.extend_from_slice(kind);
        b.extend_from_slice(body);
        b
    }
    let mfhd = bx(b"mfhd", &[0, 0, 0, 0, 0, 0, 0, 1]);
    let mut tfhd = vec![0, 0x02, 0, 0]; // default-base-is-moof
    tfhd.extend_from_slice(&track.to_be_bytes());
    let mut tfdt = vec![1, 0, 0, 0];
    tfdt.extend_from_slice(&t.to_be_bytes());
    let traf = [bx(b"tfhd", &tfhd), bx(b"tfdt", &tfdt)].concat();
    bx(b"moof", &[mfhd, bx(b"traf", &traf)].concat())
}

/// `s{k}_{n}.vtt` → (k, n).
fn text_chunk_name(name: &str) -> Option<(usize, u64)> {
    let (k, n) = name.strip_prefix('s')?.strip_suffix(".vtt")?.split_once('_')?;
    Some((k.parse().ok()?, n.parse().ok()?))
}

/// Whether the union of `ranges` contains `[a, b]`.
fn covers(mut ranges: Vec<(f64, f64)>, a: f64, b: f64) -> bool {
    ranges.sort_by(|x, y| x.0.total_cmp(&y.0));
    let mut reach = a;
    for (s, e) in ranges {
        if s > reach + 0.5 {
            break;
        }
        reach = reach.max(e);
        if reach >= b {
            return true;
        }
    }
    reach >= b
}

/// The same sample collected by two runs counts once.
#[cfg(test)]
pub(crate) fn dedup_for_test(raw: Vec<RawCue>) -> Vec<RawCue> {
    dedup(raw)
}

fn dedup(mut raw: Vec<RawCue>) -> Vec<RawCue> {
    raw.sort_by(|x, y| {
        x.0.unwrap_or(-1.0)
            .total_cmp(&y.0.unwrap_or(-1.0))
            .then_with(|| x.2.cmp(&y.2))
    });
    raw.dedup_by(|x, y| x.0 == y.0 && x.2 == y.2);
    raw
}

/// A stream the HTTP server can serve and the controller can drive.
#[derive(Clone)]
pub enum Stream {
    /// Growing `EVENT` playlists, files served from a directory.
    Event(Arc<Session>),
    /// Full-length VOD playlists, segments made on request.
    Vod(Arc<VodSession>),
}

impl Stream {
    pub fn id(&self) -> &str {
        match self {
            Stream::Event(s) => &s.id,
            Stream::Vod(s) => &s.id,
        }
    }

    pub fn is_vod(&self) -> bool {
        matches!(self, Stream::Vod(_))
    }

    /// File time of the player's time 0.
    pub fn start_time(&self) -> f64 {
        match self {
            Stream::Event(s) => s.start_time(),
            Stream::Vod(s) => s.start_time(),
        }
    }

    /// Seconds converted, counted from [`Self::start_time`].
    pub fn produced_secs(&self) -> f64 {
        match self {
            Stream::Event(s) => s.produced_secs(),
            Stream::Vod(s) => s.produced_secs(),
        }
    }

    /// The TV is `rel` seconds past [`Self::start_time`].
    pub fn set_player_position(&self, rel: f64) {
        match self {
            Stream::Event(s) => s.set_player_position(rel),
            Stream::Vod(s) => s.set_player_position(rel),
        }
    }

    pub fn state(&self) -> SessionState {
        match self {
            Stream::Event(s) => s.state(),
            Stream::Vod(s) => s.state(),
        }
    }

    pub async fn wait_ready(&self, min_secs: f64, timeout: Duration) -> Result<()> {
        match self {
            Stream::Event(s) => s.wait_ready(min_secs, timeout).await,
            Stream::Vod(s) => s.wait_ready(min_secs, timeout).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coverage() {
        assert!(covers(vec![(0.0, 10.0)], 2.0, 8.0));
        assert!(covers(vec![(5.0, 12.0), (0.0, 6.0)], 1.0, 11.0));
        assert!(!covers(vec![(0.0, 6.0), (8.0, 12.0)], 1.0, 11.0));
        assert!(!covers(vec![(3.0, 12.0)], 1.0, 11.0));
        assert!(!covers(vec![], 1.0, 2.0));
    }

    #[test]
    fn names() {
        assert_eq!(text_chunk_name("s2_00017.vtt"), Some((2, 17)));
        assert_eq!(text_chunk_name("s2.m3u8"), None);
        assert_eq!(segment_count(10.0), 5);
        assert_eq!(segment_count(10.5), 6);
        // A sliver at the end joins the last segment.
        assert_eq!(segment_count(7370.2), 3685);
        assert_eq!(segment_count(0.2), 1);
        let g = Grid::uniform(7370.2);
        assert_eq!(g.len(), 3685);
        assert!((g.len_of(3684) - 2.2).abs() < 1e-9);
        assert!((g.len_of(3683) - 2.0).abs() < 1e-9);
        assert_eq!(g.at(7.9), 3);
        assert_eq!(g.end(3684), f64::INFINITY);
    }

    #[test]
    fn keyframe_grid() {
        // Keyframes every 0.8 s, then a long gap, and one too close to the end.
        let keys = [0.0, 0.8, 1.6, 2.4, 3.2, 10.0, 10.8, 29.8];
        let g = Grid::keyed(&keys, 30.0);
        assert_eq!(g.starts, vec![0.0, 2.4, 10.0]);
        assert_eq!(g.at(2.39), 0);
        assert_eq!(g.at(2.4), 1);
        assert_eq!(g.at(29.0), 2);
        assert!((g.len_of(2) - 20.0).abs() < 1e-9);
        assert!((g.longest() - 20.0).abs() < 1e-9);

        // Up to 20 s per segment keeps the keyframe grid...
        let (g, gap) = Grid::for_file(Some(&keys), 30.0);
        assert!(g.keyed && gap.is_none());
        // ...but an index that skips 154 s falls back to 2 s segments.
        let sparse = [0.0, 10.0, 164.2, 174.2];
        let (g, gap) = Grid::for_file(Some(&sparse), 200.0);
        assert!(!g.keyed);
        assert_eq!(g.len(), 100);
        assert!((gap.unwrap() - 154.2).abs() < 1e-9);
        // So does a long stretch from the last keyframe to the end.
        let (g, gap) = Grid::for_file(Some(&[0.0, 10.0]), 60.0);
        assert!(!g.keyed && (gap.unwrap() - 50.0).abs() < 1e-9);
        let (g, gap) = Grid::for_file(None, 60.0);
        assert!(!g.keyed && gap.is_none());
    }

    /// A muxer chunk: `moof` with a tfdt of `t` seconds (timescale 1000)
    /// and, for video, a first sample that is a keyframe shown `cto` ms later.
    fn chunk(t: f64, key: bool, cto: u32) -> Vec<u8> {
        fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
            let mut b = ((body.len() + 8) as u32).to_be_bytes().to_vec();
            b.extend_from_slice(kind);
            b.extend_from_slice(body);
            b
        }
        let mut tfdt = vec![1, 0, 0, 0];
        tfdt.extend_from_slice(&((t * 1000.0).round() as u64).to_be_bytes());
        // trun with per-sample composition offsets (0x800); a fragment's
        // first chunk (a keyframe) also has first-sample flags (0x4).
        let mut trun = vec![0, 0, 0x08, if key { 0x04 } else { 0 }];
        trun.extend_from_slice(&1u32.to_be_bytes()); // one sample
        if key {
            trun.extend_from_slice(&0u32.to_be_bytes());
        }
        trun.extend_from_slice(&cto.to_be_bytes());
        let traf = [bx(b"tfdt", &tfdt), bx(b"trun", &trun)].concat();
        [bx(b"moof", &bx(b"traf", &traf)), bx(b"mdat", &[0u8; 4])].concat()
    }

    fn init_1000() -> Vec<u8> {
        fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
            let mut b = ((body.len() + 8) as u32).to_be_bytes().to_vec();
            b.extend_from_slice(kind);
            b.extend_from_slice(body);
            b
        }
        let mut mdhd = vec![0u8; 12];
        mdhd.extend_from_slice(&1000u32.to_be_bytes());
        mdhd.extend_from_slice(&[0u8; 8]);
        let moov = bx(b"moov", &bx(b"trak", &bx(b"mdia", &bx(b"mdhd", &mdhd))));
        [bx(b"ftyp", b"iso6"), moov].concat()
    }

    #[test]
    fn keyed_segments_start_at_their_keyframe_chunk() {
        let v = MemTrack::new(true);
        v.push(&init_1000());
        assert_eq!(v.inner.lock().unwrap().timescale, 1000);
        // Decode times run ~83 ms ahead of the keyframes' presentation times.
        for (t, key) in [(9.917, true), (12.0, false), (19.917, true), (22.0, false), (29.917, true)] {
            v.push(&chunk(t, key, 83));
        }
        let len = |r: Result<Option<Vec<u8>>, ()>| r.map(|o| o.map(|b| b.len()));
        let (one, rest) = (chunk(0.0, true, 0).len(), chunk(0.0, false, 0).len());
        // [10, 20): the keyframe chunk at 10 and the one after it.
        assert_eq!(len(v.segment_keyed(10.0, 20.0, None)), Ok(Some(one + rest)));
        // Video: complete once the chunk of its last keyframe is there.
        assert_eq!(len(v.segment_keyed(10.0, 20.0, Some(10.0))), Ok(Some(one + rest)));
        assert_eq!(len(v.segment_keyed(30.0, 40.0, Some(35.0))), Ok(None));
        // The last segment needs the end of the stream.
        assert_eq!(len(v.segment_keyed(30.0, f64::INFINITY, None)), Ok(None));
        v.finish();
        assert_eq!(len(v.segment_keyed(30.0, f64::INFINITY, None)), Ok(Some(one)));
        // Sent and dropped: gone.
        v.drop_keyed_before(30.0);
        assert_eq!(len(v.segment_keyed(10.0, 20.0, None)), Err(()));
    }

    #[test]
    fn timestamp_only_segment() {
        let m = moof_with_decode_time(1, 123_456);
        assert_eq!(textstream::decode_time(&m), Some(123_456));
        assert_eq!(&m[4..8], b"moof");
    }

    #[test]
    fn duplicate_samples_count_once() {
        let raw = vec![
            (Some(5.0), None, "b".to_string()),
            (Some(1.0), Some(2.0), "a".to_string()),
            (Some(5.0), None, "b".to_string()),
        ];
        let d = dedup(raw);
        assert_eq!(d.len(), 2);
        assert_eq!(d[0].2, "a");
    }
}
