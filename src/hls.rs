//! One playback session: a GStreamer pipeline that turns a file into CMAF
//! HLS (separate video and audio renditions) in a temporary directory.
//!
//! ```text
//! filesrc ─ parsebin ─┬─ video: copy  → h264parse|h265parse → queue ──────────────┐
//!                     │         xcode → queue → decodebin → [deinterlace] →       │→ hlscmafsink (v.m3u8)
//!                     │                 videoconvert → videoscale → x264enc → ... ┘
//!                     ├─ audio #n: copy  → aacparse → queue ─────────────────────┐
//!                     │            xcode → queue → decodebin → audioconvert →     │→ hlscmafsink (a.m3u8)
//!                     │                    audioresample → AAC encoder → ...     ┘
//!                     ├─ subtitle #n → (cues collected for s{k}.m3u8) → fakesink
//!                     ├─ image subtitle (if burned in) → queue → dvdspu|dvbsuboverlay,
//!                     │      which sits between the video scaler and the encoder
//!                     └─ everything else → fakesink
//! ```

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_pbutils as pbutils;

use crate::media::{MediaInfo, VideoCodec, is_subtitle_caps};
use crate::plan::{AudioAction, Encode, StreamPlan, VideoAction};
use crate::subimage::{PgsDecoder, VobSubDecoder};
use crate::subtitles::TextKind;
use crate::textstream::{self, TextStreams, TextTrack};
use crate::vod::MemTrack;

pub const TARGET_SEGMENT_SECS: u32 = 4;
/// Segment length for copied video, cut between the source's keyframes.
const COPY_CHUNK_SECS: f64 = 2.0;
/// Chunk length in [`Mode::Vod`], for video and audio alike. Must stay well
/// under [`crate::vod::SEGMENT_SECS`] so every playlist segment gets a chunk.
const VOD_CHUNK_SECS: f64 = 1.0;
pub const MASTER: &str = "master.m3u8";
pub(crate) const VIDEO_PL: &str = "v.m3u8";
pub(crate) const AUDIO_PL: &str = "a.m3u8";

/// How a session's output is used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Served as is: growing `EVENT` playlists, subtitle chunks written to disk.
    Event,
    /// Raw material for [`crate::vod::VodSession`]: video and audio cut into
    /// 1 s chunks whose decode times are positions in the source file, and
    /// subtitle samples only collected.
    Vod,
    /// As `Vod`, but cut at every keyframe instead of every second: for
    /// copied video whose segments start at the file's keyframes.
    VodKeyed,
}

impl Mode {
    pub fn is_vod(self) -> bool {
        matches!(self, Mode::Vod | Mode::VodKeyed)
    }
}

/// A session that has produced no audio or video by now is stuck, not slow:
/// remuxing writes its first files within a second, and even a 4K CPU
/// transcode within a few seconds.
pub const STARTUP_STALL: Duration = Duration::from_secs(30);

/// How far conversion may run ahead of the TV's playback position, in seconds
/// of source time. The demuxer is held at this point, so the file is read and
/// converted on the fly, never all at once.
pub const AHEAD_SECS: f64 = 90.0;

/// Holds the demuxer's output at `limit_ns` (source time) until playback moves on.
struct Pacer {
    limit_ns: AtomicU64,
    stop: Arc<AtomicBool>,
}

impl Pacer {
    fn set_limit(&self, secs: f64) {
        self.limit_ns
            .store((secs.max(0.0) * 1e9) as u64, Ordering::Relaxed);
    }

    /// Block the streaming thread while `pts_ns` is past the limit. Returns
    /// early when the session stops or the pad starts flushing (a seek).
    fn wait(&self, pad: &gst::Pad, pts_ns: u64) {
        while pts_ns > self.limit_ns.load(Ordering::Relaxed)
            && !self.stop.load(Ordering::Relaxed)
            && !pad.pad_flags().contains(gst::PadFlags::FLUSHING)
        {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// Pace `pad`: each buffer waits until it is within [`AHEAD_SECS`] of playback.
fn pace(pad: &gst::Pad, pacer: Arc<Pacer>) {
    pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
        if let Some(gst::PadProbeData::Buffer(buf)) = &info.data
            && let Some(pts) = buf.pts()
        {
            pacer.wait(pad, pts.nseconds());
        }
        gst::PadProbeReturn::Ok
    });
}

/// The pipeline started but never produced any output (see [`STARTUP_STALL`]).
#[derive(Debug)]
pub struct StreamStalled;

impl std::fmt::Display for StreamStalled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the stream did not start (no data after {}s)", STARTUP_STALL.as_secs())
    }
}

impl std::error::Error for StreamStalled {}

#[derive(Debug, Default, Clone)]
pub struct SessionState {
    pub error: Option<String>,
    pub eos: bool,
}

pub struct Session {
    pub id: String,
    pub dir: PathBuf,
    /// Requested start position in the source file, in seconds.
    pub offset: f64,
    /// Where the demuxer actually landed (keyframe at or before `offset`).
    actual_start: Arc<Mutex<Option<f64>>>,
    pub plan: StreamPlan,
    pipeline: gst::Pipeline,
    vsink: Option<gst::Element>,
    /// In [`Mode::Vod`], where the muxers' output goes instead of files.
    mem_video: Option<Arc<MemTrack>>,
    mem_audio: Option<Arc<MemTrack>>,
    asink: Option<gst::Element>,
    /// Subtitle renditions, chunked while converting.
    pub text: Arc<TextStreams>,
    state: Arc<Mutex<SessionState>>,
    stop: Arc<AtomicBool>,
    pacer: Arc<Pacer>,
    est_kbps: u32,
    mode: Mode,
    language: Option<String>,
}

#[derive(Default)]
struct LinkState {
    video_done: bool,
    audio_seen: usize,
    subs_seen: usize,
}

/// The element that draws an image subtitle track into the picture, between
/// the scaler and the encoder: `dvdspu` for PGS and VobSub, `dvbsuboverlay`
/// for DVB.
#[derive(Clone)]
struct Burn {
    /// Index into `MediaInfo::subtitles`.
    index: usize,
    overlay: gst::Element,
    video_pad: &'static str,
    subtitle_pad: &'static str,
}

impl Burn {
    fn new(pipeline: &gst::Pipeline, media: &MediaInfo, index: usize) -> Result<Burn> {
        let format = media
            .subtitles
            .get(index)
            .map(|s| s.format.as_str())
            .unwrap_or_default();
        let (factory, video_pad, subtitle_pad) = match format {
            "DVB" => ("dvbsuboverlay", "video_sink", "text_sink"),
            _ => ("dvdspu", "video", "subpicture"),
        };
        let overlay = make(factory)?;
        pipeline.add(&overlay)?;
        Ok(Burn {
            index,
            overlay,
            video_pad,
            subtitle_pad,
        })
    }

    fn pad(&self, name: &str) -> Result<gst::Pad> {
        self.overlay
            .static_pad(name)
            .with_context(|| format!("{} has no {name} pad", self.overlay.name()))
    }
}

impl Session {
    pub fn start(
        media: &MediaInfo,
        plan: &StreamPlan,
        root: &Path,
        offset: f64,
        texts: Vec<TextTrack>,
    ) -> Result<Arc<Session>> {
        Self::start_with(media, plan, root, offset, texts, Mode::Event)
    }

    pub fn start_with(
        media: &MediaInfo,
        plan: &StreamPlan,
        root: &Path,
        offset: f64,
        texts: Vec<TextTrack>,
        mode: Mode,
    ) -> Result<Arc<Session>> {
        let vod = mode.is_vod();
        let id = format!(
            "{:x}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        );
        let dir = root.join(&id);
        if !vod {
            std::fs::create_dir_all(&dir)?;
        }

        let pipeline = gst::Pipeline::new();
        let src = make("filesrc")?;
        src.set_property("location", media.path.to_string_lossy().to_string());
        let parse = make("parsebin")?;
        keep_whole_eac3_frames(&parse);
        pipeline.add_many([&src, &parse])?;
        src.link(&parse)?;

        let vsink = plan
            .video
            .as_ref()
            .map(|v| {
                // A copy can only start a segment at the source's keyframes,
                // which may be 10 s apart: 30-50 MB segments of 4K video that
                // stall the TV's receiver (its subtitles freeze while it
                // takes one in). Split them into ~2 s CMAF chunks instead.
                if vod {
                    memory_sink(&pipeline, MemTrack::new(true), mode == Mode::VodKeyed)
                } else {
                    let chunk = matches!(v, VideoAction::Copy(_)).then_some(COPY_CHUNK_SECS);
                    cmaf_sink(&pipeline, &dir, "v", chunk).map(|s| (s, None))
                }
            })
            .transpose()?;
        let asink = plan
            .audio
            .as_ref()
            .map(|_| {
                if vod {
                    memory_sink(&pipeline, MemTrack::new(false), mode == Mode::VodKeyed)
                } else {
                    cmaf_sink(&pipeline, &dir, "a", None).map(|s| (s, None))
                }
            })
            .transpose()?;
        let (vsink, mem_video) = vsink.unzip();
        let (asink, mem_audio) = asink.unzip();
        let (mem_video, mem_audio) = (mem_video.flatten(), mem_audio.flatten());

        let fps = media
            .video
            .as_ref()
            .map(|v| v.fps)
            .filter(|f| *f > 1.0)
            .unwrap_or(24.0);
        let video_height = media.video.as_ref().map(|v| v.height as usize).unwrap_or(576);
        let burn = match (plan.burn, &plan.video) {
            (Some(i), Some(VideoAction::Transcode { .. })) => {
                Some(Burn::new(&pipeline, media, i)?)
            }
            _ => None,
        };
        let links = Arc::new(Mutex::new(LinkState::default()));
        let seeking = offset > 0.5;
        let actual_start = Arc::new(Mutex::new(if seeking { None } else { Some(0.0) }));
        // Demuxers stamp the segment that answers a seek with the seek's seqnum.
        let seek_seqnum = gst::Seqnum::next();
        let text = TextStreams::new(texts);
        let stop = Arc::new(AtomicBool::new(false));
        let pacer = Arc::new(Pacer {
            limit_ns: AtomicU64::new(0),
            stop: stop.clone(),
        });
        pacer.set_limit(offset + if vod { 12.0 } else { AHEAD_SECS });
        {
            let weak = pipeline.downgrade();
            let plan = plan.clone();
            let (vsink, asink) = (vsink.clone(), asink.clone());
            let actual_start = actual_start.clone();
            let text = text.clone();
            let pacer = pacer.clone();
            let ids: Vec<Option<String>> =
                media.subtitles.iter().map(|s| s.stream_id.clone()).collect();
            parse.connect_pad_added(move |_, pad| {
                let Some(pipeline) = weak.upgrade() else {
                    return;
                };
                if seeking {
                    gate_until_seeked(pad, actual_start.clone(), seek_seqnum);
                }
                if vod {
                    running_time_is_file_time(pad);
                }
                let mut links = links.lock().unwrap();
                // Probes run after the seek gate, so they only see kept data.
                pace(pad, pacer.clone());
                track_progress(pad, &text);
                let sub_index = subtitle_index(pad, &ids, &mut links);
                if let Some(i) = sub_index {
                    collect_subtitles(pad, &text, i, video_height);
                }
                if let Err(e) = on_pad(
                    &pipeline,
                    pad,
                    &plan,
                    fps,
                    vsink.as_ref(),
                    asink.as_ref(),
                    burn.as_ref(),
                    sub_index,
                    &mut links,
                ) {
                    tracing::error!("linking {} failed: {e:#}", pad.name());
                    let _ = pipeline.post_message(
                        gst::message::Error::builder(
                            gst::CoreError::Negotiation,
                            &format!("{e:#}"),
                        )
                        .build(),
                    );
                }
            });
        }
        if seeking {
            // Muxers refuse pipeline-level seeks, so seek the demuxer directly
            // through the first stream pad; the gates drop everything until
            // the post-seek segment arrives on each pad.
            let sent = Arc::new(AtomicBool::new(false));
            // Copied video has to start at a keyframe. A transcode can start
            // at the exact time: decoding from the keyframe before it is
            // quick, encoding frames nobody watches is not.
            let flags = if vod && matches!(plan.video, Some(VideoAction::Transcode { .. })) {
                gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE
            } else {
                gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT | gst::SeekFlags::SNAP_BEFORE
            };
            parse.connect_pad_added(move |_, pad| {
                if sent.swap(true, Ordering::SeqCst) {
                    return;
                }
                let pad = pad.clone();
                std::thread::spawn(move || {
                    let seek = gst::event::Seek::builder(
                        1.0,
                        flags,
                        gst::SeekType::Set,
                        gst::ClockTime::from_seconds_f64(offset),
                        gst::SeekType::None,
                        gst::ClockTime::NONE,
                    )
                    .seqnum(seek_seqnum)
                    .build();
                    if !pad.send_event(seek) {
                        tracing::error!("demuxer refused to seek to {offset}s");
                    }
                });
            });
        }

        let state = Arc::new(Mutex::new(SessionState::default()));
        spawn_bus_watch(&pipeline, state.clone(), stop.clone())?;

        if !vod {
            text.init(&dir)?;
            let (start, state, pl_dir) = (actual_start.clone(), state.clone(), dir.clone());
            let main_pl = if vsink.is_some() { VIDEO_PL } else { AUDIO_PL };
            text.spawn_writer(
                dir.clone(),
                move || *start.lock().unwrap(),
                move || {
                    let st = state.lock().unwrap();
                    (st.eos || st.error.is_some()).then(|| playlist_secs(&pl_dir.join(main_pl)))
                },
                stop.clone(),
            )?;
        }

        let est_kbps = estimate_kbps(media, plan);
        let session = Arc::new(Session {
            id,
            dir,
            offset,
            actual_start,
            plan: plan.clone(),
            pipeline,
            vsink,
            mem_video,
            mem_audio,
            asink,
            text,
            state,
            stop,
            pacer,
            est_kbps,
            mode,
            language: media
                .audio
                .get(plan.audio_index)
                .and_then(|a| a.language.clone()),
        });

        tracing::info!(id = %session.id, offset, "starting session: {plan}");
        session
            .pipeline
            .set_state(gst::State::Playing)
            .context("pipeline would not start")?;
        Ok(session)
    }

    /// Source-file time of the first frame in this session (known once data flows).
    pub fn start_time(&self) -> f64 {
        self.actual_start.lock().unwrap().unwrap_or(self.offset)
    }

    pub fn state(&self) -> SessionState {
        self.state.lock().unwrap().clone()
    }

    /// Seconds of media available in every rendition's playlist.
    pub fn produced_secs(&self) -> f64 {
        if self.mode.is_vod() {
            let until = [&self.mem_video, &self.mem_audio]
                .into_iter()
                .flatten()
                .map(|m| m.last_time().unwrap_or(self.offset))
                .fold(f64::INFINITY, f64::min);
            return if until.is_finite() { (until - self.start_time()).max(0.0) } else { 0.0 };
        }
        let mut secs = f64::INFINITY;
        if self.vsink.is_some() {
            secs = secs.min(playlist_secs(&self.dir.join(VIDEO_PL)));
        }
        if self.asink.is_some() {
            secs = secs.min(playlist_secs(&self.dir.join(AUDIO_PL)));
        }
        if secs.is_finite() { secs } else { 0.0 }
    }

    /// The in-memory output of the video (or audio) rendition, in [`Mode::Vod`].
    pub(crate) fn mem(&self, video: bool) -> Option<Arc<MemTrack>> {
        if video {
            self.mem_video.clone()
        } else {
            self.mem_audio.clone()
        }
    }

    /// Tell the session where playback is (`rel` seconds into this session's
    /// stream); conversion continues up to [`AHEAD_SECS`] past it.
    pub fn set_player_position(&self, rel: f64) {
        self.pacer
            .set_limit(self.start_time() + rel.max(0.0) + AHEAD_SECS);
    }

    /// Whether any audio or video has been written (an init segment exists).
    fn has_output(&self) -> bool {
        std::fs::read_dir(&self.dir)
            .map(|entries| {
                entries.flatten().any(|e| {
                    let name = e.file_name();
                    let name = name.to_string_lossy();
                    name.starts_with("v_") || name.starts_with("a_")
                })
            })
            .unwrap_or(false)
    }

    /// Wait until at least `min_secs` are segmented (or the file ended), then
    /// write the master playlist. Fails with [`StreamStalled`] when nothing at
    /// all comes out within [`STARTUP_STALL`].
    pub async fn wait_ready(&self, min_secs: f64, timeout: Duration) -> Result<()> {
        let started = Instant::now();
        let deadline = started + timeout;
        loop {
            let st = self.state();
            if let Some(e) = st.error {
                bail!("conversion failed: {e}");
            }
            if started.elapsed() > STARTUP_STALL && !self.has_output() {
                return Err(StreamStalled.into());
            }
            let media_ready =
                self.produced_secs() >= min_secs || (st.eos && self.produced_secs() > 0.0);
            if media_ready && (self.mode.is_vod() || self.text.ready()) {
                return self.write_master();
            }
            if Instant::now() > deadline {
                bail!(
                    "conversion is too slow: no playable segments after {}s",
                    timeout.as_secs()
                );
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    }

    fn write_master(&self) -> Result<()> {
        std::fs::write(self.dir.join(MASTER), self.master_playlist()?)?;
        Ok(())
    }

    /// Conversion has reached the end of the file.
    pub(crate) fn eos(&self) -> bool {
        self.state.lock().unwrap().eos
    }

    /// Let the demuxer run up to `secs` (source-file time).
    pub(crate) fn set_pace_limit(&self, secs: f64) {
        self.pacer.set_limit(secs);
    }

    /// The master playlist, once the sinks have negotiated caps.
    pub(crate) fn master_playlist(&self) -> Result<String> {
        let sink_caps = |e: &Option<gst::Element>| {
            e.as_ref()
                .and_then(|e| e.static_pad("sink"))
                .and_then(|p| p.current_caps())
        };
        let vcaps = sink_caps(&self.vsink);
        let acaps = sink_caps(&self.asink);
        let codec = |caps: &Option<gst::Caps>, fallback: &str| {
            caps.as_ref()
                .and_then(|c| pbutils::functions::codec_utils_caps_get_mime_codec(c).ok())
                .map(|s| s.to_string())
                .unwrap_or_else(|| fallback.to_string())
        };

        let mut m = String::from("#EXTM3U\n#EXT-X-VERSION:7\n");
        // Copied video is chunked between keyframes (see `cmaf_sink`), and
        // so is all video in VOD mode.
        if self.mode == Mode::Event && !matches!(self.plan.video, Some(VideoAction::Copy(_))) {
            m.push_str("#EXT-X-INDEPENDENT-SEGMENTS\n");
        }
        let mut codecs = Vec::new();
        let mut extra = String::new();

        if self.vsink.is_some() {
            let fallback = match &self.plan.video {
                Some(VideoAction::Copy(VideoCodec::Hevc))
                | Some(VideoAction::Transcode { codec: Encode::Hevc10, .. }) => "hvc1.2.4.L153.B0",
                _ => "avc1.640028",
            };
            codecs.push(codec(&vcaps, fallback));
            if let Some(s) = vcaps.as_ref().and_then(|c| c.structure(0))
                && let (Ok(w), Ok(h)) = (s.get::<i32>("width"), s.get::<i32>("height"))
            {
                extra.push_str(&format!(",RESOLUTION={w}x{h}"));
            }
        }
        if self.asink.is_some() {
            codecs.push(codec(&acaps, "mp4a.40.2"));
        }
        // Subtitle renditions; shown only when the sender selects one.
        let mut names = std::collections::HashSet::new();
        for (k, t) in self.text.tracks.iter().enumerate() {
            let mut name = t.name.replace('"', "'");
            if !names.insert(name.clone()) {
                name = format!("{name} ({})", k + 1);
                names.insert(name.clone());
            }
            let lang = t
                .language
                .as_deref()
                .map(|l| format!(",LANGUAGE=\"{l}\""))
                .unwrap_or_default();
            m.push_str(&format!(
                "#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"{name}\"{lang},DEFAULT=NO,AUTOSELECT=NO,FORCED=NO,URI=\"{}\"\n",
                textstream::playlist_name(k)
            ));
        }
        if !self.text.tracks.is_empty() {
            extra.push_str(",SUBTITLES=\"subs\"");
        }

        match (self.vsink.is_some(), self.asink.is_some()) {
            (true, true) => {
                let lang = self
                    .language
                    .as_deref()
                    .map(|l| format!(",LANGUAGE=\"{l}\""))
                    .unwrap_or_default();
                m.push_str(&format!(
                    "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"Audio\"{lang},DEFAULT=YES,AUTOSELECT=YES,URI=\"{AUDIO_PL}\"\n"
                ));
                m.push_str(&format!(
                    "#EXT-X-STREAM-INF:BANDWIDTH={},CODECS=\"{}\"{extra},AUDIO=\"aud\"\n{VIDEO_PL}\n",
                    self.est_kbps * 1000,
                    codecs.join(",")
                ));
            }
            (true, false) => m.push_str(&format!(
                "#EXT-X-STREAM-INF:BANDWIDTH={},CODECS=\"{}\"{extra}\n{VIDEO_PL}\n",
                self.est_kbps * 1000,
                codecs.join(",")
            )),
            (false, true) => m.push_str(&format!(
                "#EXT-X-STREAM-INF:BANDWIDTH={},CODECS=\"{}\"\n{AUDIO_PL}\n",
                self.est_kbps * 1000,
                codecs.join(",")
            )),
            (false, false) => bail!("nothing to stream"),
        }
        Ok(m)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let produced = self.produced_secs();
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.pipeline.set_state(gst::State::Null);
        if let Err(e) = std::fs::remove_dir_all(&self.dir)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!("could not delete {}: {e}", self.dir.display());
        }
        tracing::info!(id = %self.id, "session closed after converting {produced:.0}s");
    }
}

fn make(factory: &str) -> Result<gst::Element> {
    gst::ElementFactory::make(factory).build().with_context(|| {
        format!("GStreamer element '{factory}' is missing; install the complete GStreamer runtime")
    })
}

/// `cmafmux` cutting ~1 s chunks, its output handed to `track` in memory.
/// A bin with a `sink` pad, like `hlscmafsink`. `keyed`: a chunk per
/// keyframe interval instead (video; audio every 0.1 s), so a segment that
/// starts at a keyframe starts with its own chunk.
fn memory_sink(
    pipeline: &gst::Pipeline,
    track: Arc<MemTrack>,
    keyed: bool,
) -> Result<(gst::Element, Option<Arc<MemTrack>>)> {
    let bin = gst::Bin::new();
    let mux = make("cmafmux")?;
    if keyed {
        // One chunk per keyframe interval, starting at the keyframe (open-GOP
        // keyframes included, which duration-based fragments miss); audio
        // in 0.1 s fragments.
        mux.set_property("fragment-duration", gst::ClockTime::from_mseconds(100));
        mux.set_property_from_str("chunk-mode", "keyframe");
    } else {
        mux.set_property(
            "fragment-duration",
            gst::ClockTime::from_seconds(TARGET_SEGMENT_SECS as u64),
        );
        mux.set_property(
            "chunk-duration",
            gst::ClockTime::from_nseconds((VOD_CHUNK_SECS * 1e9) as u64),
        );
    }
    let out = make("fakesink")?;
    out.set_property("sync", false);
    out.set_property("async", false);
    bin.add_many([&mux, &out])?;
    mux.link(&out)?;
    let pad = out.static_pad("sink").context("fakesink has no sink pad")?;
    let t = track.clone();
    pad.add_probe(
        gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST | gst::PadProbeType::EVENT_DOWNSTREAM,
        move |_, info| {
            match &info.data {
                Some(gst::PadProbeData::Buffer(b)) => {
                    if let Ok(map) = b.map_readable() {
                        t.push(map.as_slice());
                    }
                }
                Some(gst::PadProbeData::BufferList(list)) => {
                    for b in list.iter() {
                        if let Ok(map) = b.map_readable() {
                            t.push(map.as_slice());
                        }
                    }
                }
                Some(gst::PadProbeData::Event(e)) if e.type_() == gst::EventType::Eos => t.finish(),
                _ => {}
            }
            gst::PadProbeReturn::Ok
        },
    );
    let sink = mux.static_pad("sink").context("cmafmux has no sink pad")?;
    bin.add_pad(&gst::GhostPad::with_target(&sink)?)?;
    pipeline.add(&bin)?;
    Ok((bin.upcast(), Some(track)))
}

/// `chunk`: also cut segments every this many seconds between keyframes.
/// Such segments may start with a non-key frame, which players accept when
/// playing in order (the playlist then must not claim independent segments).
fn cmaf_sink(
    pipeline: &gst::Pipeline,
    dir: &Path,
    prefix: &str,
    chunk: Option<f64>,
) -> Result<gst::Element> {
    let sink = make("hlscmafsink")?;
    let p = |name: String| dir.join(name).to_string_lossy().to_string();
    sink.set_property("init-location", p(format!("{prefix}_init%05d.mp4")));
    sink.set_property("location", p(format!("{prefix}_%05d.m4s")));
    sink.set_property("playlist-location", p(format!("{prefix}.m3u8")));
    sink.set_property("target-duration", TARGET_SEGMENT_SECS);
    sink.set_property("playlist-length", 0u32);
    sink.set_property("max-files", 0u32);
    sink.set_property("sync", false);
    sink.set_property_from_str("playlist-type", "event");
    if let Some(secs) = chunk {
        // hlscmafsink writes every chunk its muxer emits as a segment.
        let mux = sink
            .downcast_ref::<gst::Bin>()
            .and_then(|b| b.by_name("muxer"))
            .context("hlscmafsink has no muxer to set chunk-duration on")?;
        mux.set_property("chunk-duration", gst::ClockTime::from_nseconds((secs * 1e9) as u64));
    }
    pipeline.add(&sink)?;
    Ok(sink)
}

#[allow(clippy::too_many_arguments)]
fn on_pad(
    pipeline: &gst::Pipeline,
    pad: &gst::Pad,
    plan: &StreamPlan,
    fps: f64,
    vsink: Option<&gst::Element>,
    asink: Option<&gst::Element>,
    burn: Option<&Burn>,
    sub_index: Option<usize>,
    links: &mut LinkState,
) -> Result<()> {
    let caps = stream_caps(pad);
    let kind = caps
        .structure(0)
        .map(|s| s.name().to_string())
        .unwrap_or_default();
    tracing::debug!("parsebin pad {}: {kind}", pad.name());

    if kind.starts_with("video/")
        && !links.video_done
        && let (Some(action), Some(sink)) = (&plan.video, vsink)
    {
        links.video_done = true;
        let sinkpad = sink
            .static_pad("sink")
            .ok_or_else(|| anyhow!("video sink has no pad"))?;
        return match action {
            // Containers like MKV carry only PTS; fMP4 needs DTS, which the
            // timestampers rebuild from the SPS reorder depth.
            VideoAction::Copy(VideoCodec::Hevc) => link_chain(
                pipeline,
                pad,
                &[make("h265parse")?, make("h265timestamper")?, queue()?],
                &sinkpad,
            ),
            VideoAction::Copy(_) => link_chain(
                pipeline,
                pad,
                &[make("h264parse")?, make("h264timestamper")?, queue()?],
                &sinkpad,
            ),
            VideoAction::Transcode {
                codec,
                width,
                height,
                kbps,
                deinterlace,
            } => {
                // The encoder decides the raw format: 8-bit NV12 for H.264,
                // 10-bit (P010, or I420_10LE for x265) for HEVC Main 10. The
                // source's colorimetry (PQ / BT.2020) and HDR10 metadata in
                // the caps pass through to the encoder, which writes them
                // into the stream.
                let (encoder, format) = video_encoder(*codec, *kbps, fps, *height)?;
                let mut tail = Vec::new();
                if *deinterlace {
                    tail.push(make("deinterlace")?);
                }
                tail.push(make("videoconvert")?);
                tail.push(make("videoscale")?);
                tail.push(capsfilter(&format!(
                    "video/x-raw,format={format},width={width},height={height},pixel-aspect-ratio=1/1"
                ))?);
                let encode = match codec {
                    Encode::H264 => vec![
                        encoder,
                        capsfilter("video/x-h264,profile=high")?,
                        make("h264parse")?,
                        queue()?,
                    ],
                    Encode::Hevc10 => vec![
                        encoder,
                        capsfilter("video/x-h265,profile=main-10")?,
                        make("h265parse")?,
                        queue()?,
                    ],
                };
                match burn {
                    None => {
                        tail.extend(encode);
                        link_decoded(pipeline, pad, tail, &sinkpad)
                    }
                    // Subtitles are drawn at the output size: the overlay
                    // scales them from their own canvas (1080p for Blu-ray
                    // PGS) to the frame.
                    Some(b) => {
                        pipeline.add_many(&encode)?;
                        gst::Element::link_many(&encode)?;
                        encode.last().unwrap().static_pad("src").unwrap().link(&sinkpad)?;
                        b.overlay.link(&encode[0])?;
                        for e in &encode {
                            e.sync_state_with_parent()?;
                        }
                        link_decoded(pipeline, pad, tail, &b.pad(b.video_pad)?)
                    }
                }
            }
        };
    }

    // The image subtitle track being burned in goes to the overlay.
    if let (Some(b), Some(i)) = (burn, sub_index)
        && i == b.index
    {
        tracing::info!("burning in subtitle track #{i} ({kind})");
        let q = queue()?;
        return link_chain(pipeline, pad, &[q], &b.pad(b.subtitle_pad)?);
    }

    if kind.starts_with("audio/") {
        let index = links.audio_seen;
        links.audio_seen += 1;
        if index == plan.audio_index
            && let (Some(action), Some(sink)) = (&plan.audio, asink)
        {
            let sinkpad = sink
                .static_pad("sink")
                .ok_or_else(|| anyhow!("audio sink has no pad"))?;
            return match action {
                AudioAction::Copy => {
                    link_chain(pipeline, pad, &[make("aacparse")?, queue()?], &sinkpad)
                }
                AudioAction::TranscodeAac { channels, kbps } => {
                    // Stereo from surround at the original loudness (see
                    // `downmix`); other layouts as audioconvert makes them.
                    let mut tail = if *channels == 2 {
                        crate::downmix::stereo_chain(make)?
                    } else {
                        vec![make("audioconvert")?, make("audioresample")?]
                    };
                    tail.extend([
                        capsfilter(&format!("audio/x-raw,channels={channels},rate=48000"))?,
                        aac_encoder(*kbps)?,
                        make("aacparse")?,
                        queue()?,
                    ]);
                    link_decoded(pipeline, pad, tail, &sinkpad)
                }
            };
        }
    }

    // Unused stream: discard it so the demuxer never sees NOT_LINKED.
    let sink = make("fakesink")?;
    sink.set_property("sync", false);
    sink.set_property("async", false);
    let sinkpad = sink.static_pad("sink").unwrap();
    pipeline.add(&sink)?;
    sink.sync_state_with_parent()?;
    pad.link(&sinkpad)?;
    Ok(())
}

/// Record how far into the file the demuxer has delivered data, so subtitle
/// chunks are written once nothing more can arrive for them.
fn track_progress(pad: &gst::Pad, text: &Arc<TextStreams>) {
    if text.tracks.is_empty() {
        return;
    }
    let text = text.clone();
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        if let Some(gst::PadProbeData::Buffer(buf)) = &info.data
            && let Some(pts) = buf.pts()
        {
            text.advance(pts.nseconds());
        }
        gst::PadProbeReturn::Ok
    });
}

/// Which embedded subtitle track (index into `MediaInfo::subtitles`) `pad`
/// carries, or `None` when it is not a subtitle stream. Matched by stream id,
/// else by order.
fn subtitle_index(pad: &gst::Pad, ids: &[Option<String>], links: &mut LinkState) -> Option<usize> {
    let caps = stream_caps(pad);
    let name = caps.structure(0).map(|s| s.name().to_string()).unwrap_or_default();
    if !is_subtitle_caps(&name) {
        return None;
    }
    let id = pad.stream().and_then(|s| s.stream_id()).map(|s| s.to_string());
    let index = id
        .and_then(|id| ids.iter().position(|i| i.as_deref() == Some(&id)))
        .unwrap_or(links.subs_seen);
    links.subs_seen += 1;
    Some(index)
}

/// If embedded subtitle track `index` is being streamed as text, copy the
/// samples of `pad` (as WebVTT text) into the matching text track. The pad
/// itself is still linked to a fakesink by `on_pad`.
fn collect_subtitles(pad: &gst::Pad, text: &Arc<TextStreams>, index: usize, video_height: usize) {
    let Some(track) = text.track_for_embedded(index) else {
        return;
    };
    let caps = stream_caps(pad);
    let st = caps.structure(0);
    let name = st.map(|s| s.name().to_string()).unwrap_or_default();
    if name.starts_with("subpicture/") {
        read_images(pad, text, track, &name, video_height);
        return;
    }
    let kind = TextKind::from_caps(&name, st);
    let text = text.clone();
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        if let Some(gst::PadProbeData::Buffer(buf)) = &info.data
            && let Ok(map) = buf.map_readable()
        {
            let raw = String::from_utf8_lossy(map.as_slice());
            let vtt = kind.to_vtt(raw.trim_end_matches('\0'));
            if !vtt.trim().is_empty() {
                text.push(
                    track,
                    (
                        buf.pts().map(|t| t.seconds_f64()),
                        buf.duration().map(|t| t.seconds_f64()),
                        vtt,
                    ),
                );
            }
        }
        gst::PadProbeReturn::Ok
    });
}

/// Decode the image subtitles on `pad` (PGS or VobSub) and hand each one to
/// the track's OCR worker, as the demuxer delivers them.
fn read_images(pad: &gst::Pad, text: &Arc<TextStreams>, track: usize, caps: &str, video_height: usize) {
    enum Decoder {
        Pgs(PgsDecoder),
        VobSub(VobSubDecoder),
    }
    let decoder = match caps {
        "subpicture/x-pgs" => Decoder::Pgs(PgsDecoder::default()),
        "subpicture/x-dvd" => Decoder::VobSub(VobSubDecoder::new(video_height)),
        other => {
            tracing::warn!("cannot read {other} subtitles as text");
            return;
        }
    };
    tracing::info!("reading subtitle track {track} ({caps}) as text");
    let decoder = Mutex::new(decoder);
    let text = text.clone();
    pad.add_probe(
        gst::PadProbeType::BUFFER | gst::PadProbeType::EVENT_DOWNSTREAM,
        move |_, info| {
            match &info.data {
                Some(gst::PadProbeData::Buffer(buf)) => {
                    let (Some(pts), Ok(map)) = (buf.pts(), buf.map_readable()) else {
                        return gst::PadProbeReturn::Ok;
                    };
                    let pts = pts.seconds_f64();
                    tracing::debug!(
                        "subtitle image track {track} at {pts:.3}s: {} bytes, starts {:02x?}",
                        map.len(),
                        &map[..map.len().min(8)]
                    );
                    let events = match &mut *decoder.lock().unwrap() {
                        Decoder::Pgs(d) => d.decode(map.as_slice(), pts).into_iter().collect(),
                        Decoder::VobSub(d) => d.decode(map.as_slice(), pts),
                    };
                    for e in events {
                        text.push_image_event(track, e);
                    }
                }
                Some(gst::PadProbeData::Event(ev)) => match ev.view() {
                    gst::EventView::Eos(_) => text.finish_image_track(track),
                    // The DVD palette (Matroska's .idx palette).
                    gst::EventView::CustomDownstream(c) => {
                        if let Some(s) = c.structure()
                            && s.get::<&str>("event").ok() == Some("dvd-spu-clut-change")
                            && let Decoder::VobSub(d) = &mut *decoder.lock().unwrap()
                        {
                            let clut: Vec<u32> = (0..16)
                                .filter_map(|i| s.get::<i32>(format!("clut{i:02}").as_str()).ok())
                                .map(|v| v as u32)
                                .collect();
                            if clut.len() == 16 {
                                d.set_clut(&clut);
                            }
                        }
                    }
                    _ => {}
                },
                _ => {}
            }
            gst::PadProbeReturn::Ok
        },
    );
}

/// Drop buffers on `pad` until the seek's flush passes, and record the start
/// time of the first segment that follows.
fn gate_until_seeked(pad: &gst::Pad, actual_start: Arc<Mutex<Option<f64>>>, seek: gst::Seqnum) {
    let open = Arc::new(AtomicBool::new(false));
    pad.add_probe(
        gst::PadProbeType::BUFFER
            | gst::PadProbeType::BUFFER_LIST
            | gst::PadProbeType::EVENT_DOWNSTREAM
            | gst::PadProbeType::EVENT_FLUSH,
        move |_, info| {
            match &info.data {
                Some(gst::PadProbeData::Buffer(_)) | Some(gst::PadProbeData::BufferList(_)) => {
                    if !open.load(Ordering::SeqCst) {
                        return gst::PadProbeReturn::Drop;
                    }
                    return gst::PadProbeReturn::Remove;
                }
                Some(gst::PadProbeData::Event(ev)) => {
                    if let gst::EventView::Segment(s) = ev.view() {
                        // The seek's answer carries its seqnum. It can start at
                        // 0 too (a key-unit seek snapping back to the first
                        // keyframe), so a start past 0 is only a fallback for
                        // demuxers that don't pass the seqnum on.
                        let start = s
                            .segment()
                            .downcast_ref::<gst::ClockTime>()
                            .and_then(|seg| seg.start())
                            .filter(|t| ev.seqnum() == seek || !t.is_zero());
                        if let Some(start) = start {
                            open.store(true, Ordering::SeqCst);
                            actual_start
                                .lock()
                                .unwrap()
                                .get_or_insert(start.seconds_f64());
                        }
                    }
                }
                _ => {}
            }
            gst::PadProbeReturn::Ok
        },
    );
}

/// Rebase every segment on `pad` so running time equals stream time (the
/// position in the file). The muxers derive decode times from running time,
/// so each session's `tfdt`s then match the full-length VOD playlist, whatever
/// position the session started at.
fn running_time_is_file_time(pad: &gst::Pad) {
    pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, |_, info| {
        let rebased = match &info.data {
            Some(gst::PadProbeData::Event(ev)) => match ev.view() {
                gst::EventView::Segment(s) => {
                    s.segment().downcast_ref::<gst::ClockTime>().and_then(|seg| {
                        let time = seg.time().unwrap_or(gst::ClockTime::ZERO);
                        (seg.base() != Some(time)).then(|| {
                            let mut seg = seg.clone();
                            seg.set_base(time);
                            gst::event::Segment::builder(&seg)
                                .seqnum(ev.seqnum())
                                .build()
                        })
                    })
                }
                _ => None,
            },
            _ => None,
        };
        if let Some(ev) = rebased {
            info.data = Some(gst::PadProbeData::Event(ev));
        }
        gst::PadProbeReturn::Ok
    });
}

/// Fixed caps of the stream behind `pad`: negotiated caps if any, else the
/// caps the demuxer announced in the stream collection, else the pad query
/// (which may be a parser's template and too broad to pick a decoder).
/// E-AC-3 7.1 carries the extra two channels in a dependent substream inside
/// each frame. `ac3parse` cuts every frame into its two substreams with the
/// same timestamp, and the decoder turns each into 32 ms of audio: twice the
/// audio, timestamps that go backwards, and a muxer that never completes a
/// segment (the stream never starts). A demuxer that already delivers whole
/// frames (`framed=true`, e.g. Matroska and MP4) needs no parser: hand those
/// frames to the decoder as they are, which decodes them as 7.1.
fn keep_whole_eac3_frames(parsebin: &gst::Element) {
    parsebin.connect("autoplug-continue", false, |args| {
        let whole_eac3 = args
            .get(2)
            .and_then(|v| v.get::<gst::Caps>().ok())
            .and_then(|caps| {
                let s = caps.structure(0)?;
                Some(s.name() == "audio/x-eac3" && s.get::<bool>("framed").unwrap_or(false))
            })
            .unwrap_or(false);
        Some((!whole_eac3).to_value())
    });
}

fn stream_caps(pad: &gst::Pad) -> gst::Caps {
    pad.current_caps()
        .or_else(|| pad.stream().and_then(|s| s.caps()))
        .unwrap_or_else(|| pad.query_caps(None))
}

fn queue() -> Result<gst::Element> {
    let q = make("queue")?;
    // Hold up to 10 s; size/buffer limits off so interleaving can't stall.
    q.set_property("max-size-time", 10 * gst::ClockTime::SECOND.nseconds());
    q.set_property("max-size-bytes", 0u32);
    q.set_property("max-size-buffers", 0u32);
    Ok(q)
}

fn capsfilter(caps: &str) -> Result<gst::Element> {
    let f = make("capsfilter")?;
    f.set_property("caps", gst::Caps::from_str(caps)?);
    Ok(f)
}

/// Video encoder for `codec` and the raw format it takes: GPU first
/// (NVIDIA, AMD, Intel), then x264/x265. Keyframes every 2 s so segments can
/// be cut on time. `FILM_CAST_ENCODER=x264enc` (or any factory name)
/// overrides the choice.
fn video_encoder(codec: Encode, kbps: u32, fps: f64, height: u32) -> Result<(gst::Element, &'static str)> {
    let gop = ((fps * 2.0).round() as u32).max(1).to_string();
    let kbps = kbps.to_string();
    let forced = std::env::var("FILM_CAST_ENCODER").ok();
    let order: Vec<&str> = match (forced.as_deref(), codec) {
        (Some(f), _) => vec![f],
        (None, Encode::H264) => vec!["nvh264enc", "amfh264enc", "qsvh264enc", "x264enc"],
        (None, Encode::Hevc10) => vec!["nvh265enc", "amfh265enc", "qsvh265enc", "x265enc"],
    };
    for factory in order {
        let Ok(enc) = gst::ElementFactory::make(factory).build() else {
            continue;
        };
        try_set(&enc, "bitrate", &kbps);
        // Full-resolution 4K on the CPU needs a faster preset to keep up.
        let preset = if height > 1440 { "superfast" } else { "veryfast" };
        let format = match (factory, codec) {
            ("x264enc", _) => {
                try_set(&enc, "key-int-max", &gop);
                try_set(&enc, "speed-preset", preset);
                "NV12"
            }
            ("x265enc", _) => {
                try_set(&enc, "key-int-max", &gop);
                try_set(&enc, "speed-preset", preset);
                // HDR10 metadata in every keyframe's headers.
                try_set(&enc, "option-string", "repeat-headers=1:hdr10=1");
                "I420_10LE"
            }
            (_, Encode::H264) => {
                gpu_settings(&enc, &gop);
                "NV12"
            }
            (_, Encode::Hevc10) => {
                gpu_settings(&enc, &gop);
                "P010_10LE"
            }
        };
        tracing::info!("video encoder: {factory}");
        return Ok((enc, format));
    }
    match codec {
        Encode::H264 => bail!("no H.264 encoder found (need x264enc from gst-plugins-ugly)"),
        Encode::Hevc10 => bail!("no HEVC encoder found (need an NVIDIA, AMD or Intel GPU, or x265enc)"),
    }
}

fn gpu_settings(enc: &gst::Element, gop: &str) {
    try_set(enc, "gop-size", gop);
    try_set(enc, "rc-mode", "vbr");
    try_set(enc, "preset", "p5");
    try_set(enc, "usage", "transcoding");
}

/// Set a property from its string form if the element has it and the value
/// parses; encoders differ in what they expose.
fn try_set(e: &gst::Element, name: &str, value: &str) {
    if let Some(p) = e.find_property(name) {
        match gst::glib::Value::deserialize(value, p.value_type()) {
            Ok(v) => e.set_property_from_value(name, &v),
            Err(_) => tracing::debug!("{}: ignoring {name}={value}", e.name()),
        }
    }
}

fn aac_encoder(kbps: u32) -> Result<gst::Element> {
    for factory in ["avenc_aac", "fdkaacenc", "voaacenc", "faac"] {
        if let Ok(enc) = gst::ElementFactory::make(factory).build() {
            enc.set_property_from_str("bitrate", &(kbps * 1000).to_string());
            return Ok(enc);
        }
    }
    bail!("no AAC encoder found (need avenc_aac from gst-libav)")
}

/// Add `elements`, link them in order, and connect `src` → first, last → `sink`.
fn link_chain(
    pipeline: &gst::Pipeline,
    src: &gst::Pad,
    elements: &[gst::Element],
    sink: &gst::Pad,
) -> Result<()> {
    pipeline.add_many(elements)?;
    gst::Element::link_many(elements)?;
    let last = elements.last().unwrap();
    last.static_pad("src").unwrap().link(sink)?;
    for e in elements {
        e.sync_state_with_parent()?;
    }
    src.link(&elements[0].static_pad("sink").unwrap())?;
    Ok(())
}

/// `src` → queue → decoder → `tail…` → `sink`, with the decoder chosen for
/// `src`'s caps. A static chain (unlike decodebin) survives the flushing seek
/// that happens before any data has reached it.
fn link_decoded(
    pipeline: &gst::Pipeline,
    src: &gst::Pad,
    tail: Vec<gst::Element>,
    sink: &gst::Pad,
) -> Result<()> {
    let caps = stream_caps(src);
    let mut chain = vec![queue()?, decoder_for(&caps)?];
    chain.extend(tail);
    link_chain(pipeline, src, &chain, sink)
}

/// Highest-ranked installed decoder that accepts `caps`. Hardware decoders
/// (D3D11/D3D12/NVDEC/QSV) usually rank highest and fall back to system
/// memory when downstream needs it.
fn decoder_for(caps: &gst::Caps) -> Result<gst::Element> {
    let media = if caps
        .structure(0)
        .is_some_and(|s| s.name().starts_with("audio/"))
    {
        "Audio"
    } else {
        "Video"
    };
    let mut factories: Vec<gst::ElementFactory> = gst::ElementFactory::factories_with_type(
        gst::ElementFactoryType::DECODER,
        gst::Rank::MARGINAL,
    )
    .into_iter()
    .filter(|f| f.klass().contains(media) && f.can_sink_any_caps(caps))
    .collect();
    factories.sort_by_key(|f| std::cmp::Reverse(f.rank()));
    for f in factories {
        if let Ok(e) = f.create().build() {
            tracing::debug!("decoder for {caps}: {}", f.name());
            return Ok(e);
        }
    }
    bail!("no decoder installed for {caps}")
}

fn spawn_bus_watch(
    pipeline: &gst::Pipeline,
    state: Arc<Mutex<SessionState>>,
    stop: Arc<AtomicBool>,
) -> Result<()> {
    let bus = pipeline
        .bus()
        .ok_or_else(|| anyhow!("pipeline has no bus"))?;
    let weak = pipeline.downgrade();
    std::thread::Builder::new()
        .name("gst-bus".into())
        .spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                let Some(msg) = bus.timed_pop(gst::ClockTime::from_mseconds(250)) else {
                    continue;
                };
                match msg.view() {
                    gst::MessageView::Error(e) => {
                        let text = format!(
                            "{} ({})",
                            e.error(),
                            e.debug().map(|d| d.to_string()).unwrap_or_default()
                        );
                        tracing::error!("pipeline error: {text}");
                        state.lock().unwrap().error = Some(e.error().to_string());
                        break;
                    }
                    gst::MessageView::Warning(w) => {
                        tracing::warn!("pipeline warning: {}", w.error())
                    }
                    gst::MessageView::Eos(_) => {
                        tracing::info!("conversion finished");
                        // Shutting the sinks down finalises the playlists
                        // (#EXT-X-ENDLIST), so the TV sees a complete stream.
                        if let Some(p) = weak.upgrade() {
                            let _ = p.set_state(gst::State::Null);
                        }
                        state.lock().unwrap().eos = true;
                        break;
                    }
                    _ => {}
                }
            }
        })?;
    Ok(())
}

/// Sum of `#EXTINF` durations in a media playlist.
pub(crate) fn playlist_secs(path: &Path) -> f64 {
    std::fs::read_to_string(path)
        .map(|text| {
            text.lines()
                .filter_map(|l| l.strip_prefix("#EXTINF:"))
                .filter_map(|v| v.split(',').next()?.trim().parse::<f64>().ok())
                .sum()
        })
        .unwrap_or(0.0)
}

fn estimate_kbps(media: &MediaInfo, plan: &StreamPlan) -> u32 {
    let video = match &plan.video {
        Some(VideoAction::Copy(_)) => media.avg_kbps().unwrap_or(20_000),
        Some(VideoAction::Transcode { kbps, .. }) => *kbps,
        None => 0,
    };
    let audio = match &plan.audio {
        Some(AudioAction::TranscodeAac { kbps, .. }) => *kbps,
        Some(AudioAction::Copy) => 256,
        None => 0,
    };
    (video + audio).max(64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sums_extinf() {
        let dir = std::env::temp_dir().join("film-cast-test-pl");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("x.m3u8");
        std::fs::write(&p, "#EXTM3U\n#EXTINF:4.004,\na.m4s\n#EXTINF:3.5,\nb.m4s\n").unwrap();
        assert!((playlist_secs(&p) - 7.504).abs() < 1e-9);
    }
}
