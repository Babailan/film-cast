//! A full-length VOD stream, converted on demand.
//!
//! The TV gets playlists that list the whole file from the start: 2 s video
//! and audio segments (`v_NNNNN.m4s`, `a_NNNNN.m4s`) and 6 s subtitle chunks,
//! with `#EXT-X-PLAYLIST-TYPE:VOD` and `#EXT-X-ENDLIST`. To the TV this is an
//! ordinary film: it can seek anywhere, as often as it likes, with its own
//! remote, and no live edge holds it back.
//!
//! Behind the playlists runs one conversion at a time (an [`hls::Session`] in
//! [`Mode::Vod`], a "run"), which cuts video and audio into ~1 s chunks whose
//! decode times are positions in the file. A segment is the chunks that start
//! inside its 2 s, read off the run's output when the TV asks for it.
//!
//! Copied video can only be decoded from a keyframe, and those can be 10 s
//! apart, so most segments start between keyframes. That is fine while the
//! TV plays them in order. When it jumps (a seek past what it has buffered),
//! the run is restarted at the keyframe before the requested segment, and
//! that segment then carries everything from the keyframe on: the TV decodes
//! from there and starts at exactly the time it asked for.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};

use crate::hls::{AUDIO_PL, AHEAD_SECS, MASTER, Mode, Session, SessionState, VIDEO_PL};
use crate::media::MediaInfo;
use crate::plan::StreamPlan;
use crate::subtitles::{RawCue, finish_cues};
use crate::textstream::{self, TextSource, TextTrack};

/// Length of a video or audio segment in the playlists, seconds.
pub const SEGMENT_SECS: f64 = 2.0;
/// Length of a subtitle segment, seconds.
const TEXT_SECS: f64 = textstream::CHUNK_SECS;
/// A segment this far past what the current run has produced is a jump, not
/// the next one to wait for: the run restarts there.
const FAR_SECS: f64 = 20.0;
/// How long a request waits for its segment to be converted.
const SEGMENT_WAIT: Duration = Duration::from_secs(25);
/// How long a subtitle request waits for the demuxer to pass its chunk.
const TEXT_WAIT: Duration = Duration::from_secs(8);
/// The demuxer may deliver a subtitle a little after video of the same time.
const TEXT_SETTLE_SECS: f64 = 2.0;

const VIDEO_INIT: &str = "v_init.mp4";
const AUDIO_INIT: &str = "a_init.mp4";

/// A chunk a run has written.
struct Chunk {
    /// Decode time of its first sample, file time.
    t: f64,
    /// Whether a decoder can start with it (always true for audio).
    key: bool,
    name: String,
}

/// Chunks a run has written for one rendition.
#[derive(Default)]
struct ChunkIndex {
    timescale: u64,
    listed: usize,
    chunks: Vec<Chunk>,
}

impl ChunkIndex {
    /// Pick up the chunks the sink has finished since the last call (it lists
    /// a chunk in its playlist once the file is complete).
    fn refresh(&mut self, dir: &Path, prefix: &str) {
        if self.timescale == 0 {
            let init = std::fs::read(dir.join(format!("{prefix}_init00000.mp4")));
            match init.ok().and_then(|b| textstream::timescale(&b)) {
                Some(t) => self.timescale = t,
                None => return,
            }
        }
        let Ok(playlist) = std::fs::read_to_string(dir.join(format!("{prefix}.m3u8"))) else {
            return;
        };
        let names: Vec<&str> = playlist
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .collect();
        for name in names.iter().skip(self.listed) {
            let Ok(bytes) = std::fs::read(dir.join(name)) else { break };
            let Some(t) = textstream::decode_time(&bytes) else { break };
            self.chunks.push(Chunk {
                t: t as f64 / self.timescale as f64,
                key: prefix != "v" || textstream::starts_with_sync(&bytes).unwrap_or(false),
                name: name.to_string(),
            });
            self.listed += 1;
        }
    }
}

/// One conversion, started at the keyframe before segment `first`.
struct Run {
    /// Tells runs apart (counts up).
    n: u64,
    session: Arc<Session>,
    first: u64,
    video: Mutex<ChunkIndex>,
    audio: Mutex<ChunkIndex>,
}

impl Run {
    /// Files making up segment `seg` (of `count`) of one rendition, once
    /// they are all written: the chunks that start in its 2 s. With
    /// `lead_in`, and always for the run's first segment, it also takes the
    /// chunks back to the last keyframe at or before its start, so a decoder
    /// that has nothing before it can start there.
    fn segment_files(
        &self,
        video: bool,
        seg: u64,
        count: u64,
        lead_in: bool,
    ) -> Option<Vec<PathBuf>> {
        let (index, prefix) = if video {
            (&self.video, "v")
        } else {
            (&self.audio, "a")
        };
        let mut index = index.lock().unwrap();
        index.refresh(&self.session.dir, prefix);
        let start = seg as f64 * SEGMENT_SECS;
        let lo = if seg == self.first {
            f64::NEG_INFINITY
        } else if lead_in {
            index
                .chunks
                .iter()
                .filter(|c| c.key && c.t <= start + 0.001)
                .map(|c| c.t)
                .next_back()
                .unwrap_or(f64::NEG_INFINITY)
        } else {
            start
        };
        let hi = if seg + 1 >= count {
            f64::INFINITY
        } else {
            (seg + 1) as f64 * SEGMENT_SECS
        };
        let complete = self.session.eos() || index.chunks.last().is_some_and(|c| c.t >= hi);
        complete.then(|| {
            index
                .chunks
                .iter()
                .filter(|c| c.t >= lo && c.t < hi)
                .map(|c| self.session.dir.join(&c.name))
                .collect()
        })
    }

    /// File time up to which this run has converted.
    fn produced_until(&self) -> f64 {
        self.session.start_time() + self.session.produced_secs()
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
    pub dir: PathBuf,
    pub plan: StreamPlan,
    media: MediaInfo,
    texts: Vec<TextTrack>,
    duration: f64,
    run: Mutex<Arc<Run>>,
    /// Held while a run is being replaced.
    switching: tokio::sync::Mutex<()>,
    last: Mutex<Requests>,
    /// Whether any media segment has been served yet.
    played: std::sync::atomic::AtomicBool,
    master: Mutex<Option<String>>,
    /// TV position (file time), as `f64` bits.
    player: AtomicU64,
    /// End of the furthest segment requested from the current run, `f64` bits.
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
        let dir = root.join(&id);
        std::fs::create_dir_all(&dir)?;
        let first = segment_at(offset.clamp(0.0, duration));
        let run = start_run(media, plan, &dir, &texts, first)?;
        tracing::info!(
            id = %id,
            "VOD stream: {} segments of {SEGMENT_SECS}s, starting with segment {first}",
            segment_count(duration)
        );
        Ok(Arc::new(VodSession {
            id,
            dir,
            plan: plan.clone(),
            media: media.clone(),
            old_cues: Mutex::new(vec![Vec::new(); texts.len()]),
            texts,
            duration,
            run: Mutex::new(run),
            switching: tokio::sync::Mutex::new(()),
            last: Mutex::default(),
            played: Default::default(),
            master: Mutex::new(None),
            player: AtomicU64::new(offset.to_bits()),
            wanted: AtomicU64::new(0f64.to_bits()),
            covered: Mutex::default(),
        }))
    }

    fn current(&self) -> Arc<Run> {
        self.run.lock().unwrap().clone()
    }

    fn segments(&self) -> u64 {
        segment_count(self.duration)
    }

    /// Wait until the first segments are converted, then build the master
    /// playlist from the negotiated formats.
    pub async fn wait_ready(&self, min_secs: f64, timeout: Duration) -> Result<()> {
        let run = self.current();
        run.session.wait_ready(min_secs, timeout).await?;
        *self.master.lock().unwrap() = Some(run.session.master_playlist()?);
        Ok(())
    }

    /// Player time and file time are the same in this stream.
    pub fn start_time(&self) -> f64 {
        0.0
    }

    /// File time up to which conversion has gone.
    pub fn produced_secs(&self) -> f64 {
        self.current().produced_until()
    }

    pub fn state(&self) -> SessionState {
        self.current().session.state()
    }

    /// The TV is at `secs` (file time).
    pub fn set_player_position(&self, secs: f64) {
        store_f64(&self.player, secs);
        self.pace(&self.current());
    }

    /// Let the run convert up to [`AHEAD_SECS`] past what the TV plays or has
    /// asked for, whichever is further.
    fn pace(&self, run: &Run) {
        let start = run.first as f64 * SEGMENT_SECS;
        let player = load_f64(&self.player);
        let wanted = load_f64(&self.wanted);
        let base = if player >= start { player.max(wanted) } else { wanted };
        run.session.set_pace_limit(base.max(start) + AHEAD_SECS);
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
            VIDEO_INIT => self.init("v").await?,
            AUDIO_INIT => self.init("a").await?,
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
            SEGMENT_SECS.ceil() as u32
        );
        for n in 0..count {
            let len = (self.duration - n as f64 * SEGMENT_SECS).clamp(0.001, SEGMENT_SECS);
            p.push_str(&format!("#EXTINF:{len:.3},\n{prefix}_{n:05}.m4s\n"));
        }
        p.push_str("#EXT-X-ENDLIST\n");
        p
    }

    async fn init(&self, prefix: &str) -> Result<Option<Vec<u8>>> {
        let deadline = Instant::now() + SEGMENT_WAIT;
        loop {
            let run = self.current();
            if let Ok(bytes) =
                tokio::fs::read(run.session.dir.join(format!("{prefix}_init00000.mp4"))).await
            {
                return Ok(Some(bytes));
            }
            if let Some(e) = run.session.state().error {
                bail!("conversion failed: {e}");
            }
            if Instant::now() > deadline {
                bail!("no {prefix} init segment after {}s", SEGMENT_WAIT.as_secs());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Whether the TV asking for `seg` means it jumped somewhere the current
    /// run cannot serve from a keyframe.
    ///
    /// Only what the run cannot produce counts: a segment before its start,
    /// or far past what it has converted. Anything else is served from the
    /// run, with a lead-in when out of order. (After a seek the TV may ask for
    /// audio and video at different places, keeping what it still has of one;
    /// restarting for each would make the two chase each other.)
    fn is_jump(&self, run: &Run, video: bool, seg: u64) -> bool {
        if seg < run.first {
            return true;
        }
        seg != run.first
            && !self.continues(video, seg)
            && seg as f64 * SEGMENT_SECS > run.produced_until() + FAR_SECS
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
            let end = (seg + 1) as f64 * SEGMENT_SECS;
            if end > load_f64(&self.wanted) {
                store_f64(&self.wanted, end);
                self.pace(&run);
            }
            let in_order = self.in_order(&run, video, seg);
            if let Some(files) = run.segment_files(video, seg, count, !in_order) {
                let mut bytes = Vec::new();
                for f in &files {
                    bytes.extend(tokio::fs::read(f).await?);
                }
                if bytes.is_empty() {
                    return Ok(None); // past the end of the converted file
                }
                if !probe {
                    self.played.store(true, Ordering::Relaxed);
                    let mut last = self.last.lock().unwrap();
                    let prev = if video { &mut last.video } else { &mut last.audio };
                    match *prev {
                        Some((n, p)) if n == run.n && p == seg => tracing::debug!(
                            "TV asked for {} segment {seg} again",
                            if video { "video" } else { "audio" }
                        ),
                        Some((n, p)) if !in_order && seg != run.first => tracing::debug!(
                            "TV asked for {} segment {seg} after {p} (run {n}), now run {}; \
                             sent from the keyframe before it ({} files)",
                            if video { "video" } else { "audio" },
                            run.n,
                            files.len()
                        ),
                        _ => {}
                    }
                    *prev = Some((run.n, seg));
                }
                let waited = asked.elapsed();
                if waited > Duration::from_secs(2) {
                    tracing::debug!(
                        "{} segment {seg} took {:.1}s to convert",
                        if video { "video" } else { "audio" },
                        waited.as_secs_f64()
                    );
                }
                return Ok(Some(bytes));
            }
            if Instant::now() > deadline {
                bail!(
                    "segment {seg} not converted after {}s (converted up to {:.1}s)",
                    SEGMENT_WAIT.as_secs(),
                    run.produced_until()
                );
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// A media segment header that only gives segment `seg`'s start time
    /// (players read it to line the stream up with the playlist; Shaka reads
    /// segment 0 when it loads a stream).
    async fn timestamp_only(&self, video: bool, seg: u64) -> Result<Vec<u8>> {
        let prefix = if video { "v" } else { "a" };
        let init = self.init(prefix).await?.unwrap_or_default();
        let timescale = textstream::timescale(&init).unwrap_or(90_000);
        let track = textstream::track_id(&init).unwrap_or(1);
        tracing::debug!("{prefix} segment {seg}: timestamps only");
        let t = (seg as f64 * SEGMENT_SECS * timescale as f64).round() as u64;
        Ok(moof_with_decode_time(track, t))
    }

    /// Restart conversion at segment `seg`, unless another request already did.
    async fn jump_to(&self, seg: u64, video: bool) -> Result<()> {
        let _guard = self.switching.lock().await;
        if !self.is_jump(&self.current(), video, seg) {
            return Ok(());
        }
        tracing::info!(
            "TV jumped to {} ({} segment {seg}); converting from there",
            crate::fmt_time(seg as f64 * SEGMENT_SECS),
            if video { "video" } else { "audio" }
        );
        let started = Instant::now();
        let (media, plan, dir, texts) = (
            self.media.clone(),
            self.plan.clone(),
            self.dir.clone(),
            self.texts.clone(),
        );
        let run =
            tokio::task::spawn_blocking(move || start_run(&media, &plan, &dir, &texts, seg))
                .await??;
        store_f64(&self.wanted, (seg + 1) as f64 * SEGMENT_SECS);
        self.pace(&run);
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
            .push((run.session.start_time(), text.demux_secs()));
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
        ranges.push((run.session.start_time(), run.session.text.demux_secs()));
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
            TextSource::File(cues) => cues.to_vec(),
            TextSource::Embedded(_) => {
                let deadline = Instant::now() + TEXT_WAIT;
                let run = loop {
                    let run = self.current();
                    let settled = (b + TEXT_SETTLE_SECS).min(self.duration);
                    if self.text_covered(&run, a, settled)
                        || run.session.eos()
                        || Instant::now() > deadline
                    {
                        break run;
                    }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                };
                let mut raw = self.old_cues.lock().unwrap()[k].clone();
                raw.extend(run.session.text.raw(k));
                finish_cues(dedup(raw))
            }
        };
        // Cue times are file times, and so are the media decode times.
        Ok(Some(textstream::chunk(&cues, 0.0, a, b, 0).into_bytes()))
    }
}

impl Drop for VodSession {
    fn drop(&mut self) {
        // The runs delete their own directories when they stop.
        let _ = std::fs::remove_dir(&self.dir);
    }
}

fn start_run(
    media: &MediaInfo,
    plan: &StreamPlan,
    dir: &Path,
    texts: &[TextTrack],
    first: u64,
) -> Result<Arc<Run>> {
    let session = Session::start_with(
        media,
        plan,
        dir,
        first as f64 * SEGMENT_SECS,
        texts.to_vec(),
        Mode::Vod,
    )?;
    static RUNS: AtomicU64 = AtomicU64::new(0);
    Ok(Arc::new(Run {
        n: RUNS.fetch_add(1, Ordering::Relaxed),
        session,
        first,
        video: Mutex::default(),
        audio: Mutex::default(),
    }))
}

fn segment_at(secs: f64) -> u64 {
    (secs / SEGMENT_SECS).floor().max(0.0) as u64
}

fn segment_count(duration: f64) -> u64 {
    ((duration / SEGMENT_SECS).ceil() as u64).max(1)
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
        assert_eq!(segment_at(7.9), 3);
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
