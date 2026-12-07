//! Ties discovery, conversion, the HTTP server and the Cast client together.
//! Both the CLI and the GUI drive playback through a `Controller`.

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::sync::{Mutex, watch};
use tokio::task::JoinHandle;

use crate::cast::{CastClient, PlayerStatus};
use crate::discovery::Device;
use crate::hls::{self, Session};
use crate::media::{MediaInfo, VideoCodec};
use crate::plan::{self, Prefs, StreamPlan, VideoAction};
use crate::server::{self, Streams};
use crate::subtitles::{self, SubtitleChoice};
use crate::textstream::{self, TextSource, TextTrack};
use crate::vod::{Stream, VodSession};

/// Seconds that must be segmented before the TV is told to play.
const READY_SECS: f64 = 12.0;
/// How long to wait for the device to list the subtitle renditions after LOAD.
const TRACKS_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Debug, Clone, Default)]
pub struct AppStatus {
    /// Idle, Preparing, Playing, Finished, Error…
    pub phase: String,
    pub device: Option<String>,
    /// File being played.
    pub file: Option<PathBuf>,
    pub title: String,
    pub plan: String,
    /// Position in the source file, seconds.
    pub position: f64,
    pub duration: Option<f64>,
    /// How far into the file has been converted.
    pub buffered_until: f64,
    pub player_state: String,
    pub volume: Option<f64>,
    /// Subtitles currently shown.
    pub subtitle: SubtitleChoice,
    /// The shown image subtitle track is drawn into the picture (not read
    /// as text).
    pub subtitle_burned: bool,
    /// Audio track (index into the file's audio streams).
    pub audio_index: usize,
    pub message: String,
    pub busy: bool,
}

/// Every text track of `media` that can be streamed (subtitle files first).
pub fn text_tracks(media: &MediaInfo) -> Vec<TextTrack> {
    prepare_subs(media, SubtitleChoice::Off, false)
        .map(|s| s.tracks)
        .unwrap_or_default()
}

/// Text tracks streamed as HLS subtitle renditions (`s{k}.m3u8`): the
/// subtitle files (next to the video, then added by the user), then every
/// embedded text track.
#[derive(Clone, Default)]
struct Subs {
    tracks: Vec<TextTrack>,
    /// The subtitle files these tracks were made from (`subtitles::files`).
    files: Vec<PathBuf>,
    sources: Vec<SubtitleChoice>,
    active: Option<usize>,
    /// Image track drawn into the picture instead (index into
    /// `MediaInfo::subtitles`); `active` is then `None`.
    burned: Option<usize>,
    /// Track id the device gave each rendition (new ids on every LOAD).
    device_ids: Vec<Option<i64>>,
}

impl Subs {
    /// Show `choice`: a text rendition (an image track read by OCR counts),
    /// or an image track burned into the picture when `burn` asks for it or
    /// the track cannot be read as text.
    fn select(&mut self, media: &MediaInfo, choice: SubtitleChoice, burn: bool) -> Result<()> {
        if let SubtitleChoice::Embedded(i) = choice {
            subtitles::ensure_showable(media, i)?;
            let readable = self.sources.contains(&choice);
            if subtitles::is_image(media, i) && (burn || !readable) {
                self.active = None;
                self.burned = Some(i);
                return Ok(());
            }
        }
        self.active = self.resolve(choice)?;
        self.burned = None;
        Ok(())
    }

    fn active_ids(&self) -> Vec<i64> {
        self.active
            .and_then(|k| self.device_ids.get(k).copied().flatten())
            .map(|id| vec![id])
            .unwrap_or_default()
    }

    fn choice(&self) -> SubtitleChoice {
        if let Some(i) = self.burned {
            return SubtitleChoice::Embedded(i);
        }
        self.active
            .map(|k| self.sources[k])
            .unwrap_or(SubtitleChoice::Off)
    }

    /// Track index for `choice`: `Ok(None)` = subtitles off.
    fn resolve(&self, choice: SubtitleChoice) -> Result<Option<usize>> {
        Ok(match choice {
            SubtitleChoice::Off => None,
            SubtitleChoice::Auto => self
                .sources
                .iter()
                .position(|s| matches!(s, SubtitleChoice::External(_))),
            wanted => Some(
                self.sources
                    .iter()
                    .position(|s| *s == wanted)
                    .with_context(|| match wanted {
                        SubtitleChoice::External(_) => {
                            "that subtitle file is missing or has no subtitles in it".to_string()
                        }
                        _ => "that subtitle track cannot be shown".to_string(),
                    })?,
            ),
        })
    }
}

/// All text tracks of `media` (sidecar file first) and the one to show.
/// Nothing is read from the video file here: embedded tracks are filled in
/// while the stream is converted. Image tracks (PGS, VobSub) are streamed as
/// text too, read by OCR as the film plays, when Tesseract is installed.
fn prepare_subs(media: &MediaInfo, choice: SubtitleChoice, burn: bool) -> Result<Subs> {
    let mut subs = Subs {
        files: subtitles::files(media),
        ..Subs::default()
    };
    for (k, p) in subs.files.iter().enumerate() {
        match subtitles::load(p) {
            Ok(cues) if !cues.is_empty() => {
                tracing::info!("subtitle file: {}", p.display());
                subs.tracks.push(TextTrack {
                    name: p
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "Subtitles (file)".into()),
                    language: None,
                    source: TextSource::File(Arc::new(cues)),
                });
                subs.sources.push(SubtitleChoice::External(k));
            }
            Ok(_) => tracing::warn!("no subtitles found in {}", p.display()),
            Err(e) => tracing::warn!("could not read {}: {e}", p.display()),
        }
    }
    let ocr = crate::ocr::available();
    for (i, s) in media.subtitles.iter().enumerate() {
        let source = if s.text {
            TextSource::Embedded(i)
        } else if ocr && subtitles::can_read(s) {
            TextSource::Ocr(i)
        } else {
            continue;
        };
        subs.tracks.push(TextTrack {
            name: s
                .title
                .clone()
                .filter(|t| !t.trim().is_empty())
                .unwrap_or_else(|| {
                    s.language
                        .as_deref()
                        .map(subtitles::language_name)
                        .unwrap_or_else(|| format!("Track {}", i + 1))
                }),
            language: s.language.clone(),
            source,
        });
        subs.sources.push(SubtitleChoice::Embedded(i));
    }
    subs.select(media, choice, burn)?;
    Ok(subs)
}

struct Playback {
    device: Device,
    client: Arc<CastClient>,
    session: Stream,
    media: MediaInfo,
    plan: StreamPlan,
    prefs: Prefs,
    subs: Subs,
    /// 0 = unknown, 1 = player time restarts at 0 per session, 2 = player time is file time.
    timebase: Arc<AtomicU8>,
    monitor: JoinHandle<()>,
}

pub struct Controller {
    port: u16,
    root: PathBuf,
    streams: Streams,
    status: watch::Sender<AppStatus>,
    current: Mutex<Option<Playback>>,
}

impl Controller {
    /// Start the HTTP server. `port` 0 picks a free port.
    pub async fn start(port: u16) -> Result<Arc<Controller>> {
        crate::init()?;
        // Per process, so a second instance never deletes a running one's segments.
        let root = std::env::temp_dir()
            .join("film-cast")
            .join(std::process::id().to_string());
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root)?;
        let streams = Streams::default();
        let port = server::start(port, streams.clone())
            .await
            .with_context(|| format!("could not open HTTP port {port}"))?;
        tracing::info!("HTTP server listening on port {port}");
        let (status, _) = watch::channel(AppStatus {
            phase: "Idle".into(),
            ..Default::default()
        });
        Ok(Arc::new(Controller {
            port,
            root,
            streams,
            status,
            current: Mutex::new(None),
        }))
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn status(&self) -> watch::Receiver<AppStatus> {
        self.status.subscribe()
    }

    fn set(&self, f: impl FnOnce(&mut AppStatus)) {
        self.status.send_modify(f);
    }

    /// Cast `file` to `device`, starting `start` seconds in.
    pub async fn cast(
        self: &Arc<Self>,
        device: Device,
        file: PathBuf,
        start: f64,
        prefs: Prefs,
    ) -> Result<()> {
        tracing::info!(
            "cast {} to {} ({}) from {}; prefs {prefs:?}",
            file.display(),
            device.name,
            device.addr,
            crate::fmt_time(start)
        );
        let result = self.cast_inner(device, file, start, prefs).await;
        if let Err(e) = &result {
            tracing::error!("cast failed: {e:#}");
            self.set(|s| {
                s.phase = "Error".into();
                s.message = format!("{e:#}");
                s.busy = false;
            });
        }
        result
    }

    async fn cast_inner(
        self: &Arc<Self>,
        device: Device,
        file: PathBuf,
        start: f64,
        prefs: Prefs,
    ) -> Result<()> {
        self.set(|s| {
            s.phase = "Preparing".into();
            s.busy = true;
            s.device = Some(device.name.clone());
            s.message = "Reading file…".into();
        });
        let mut media = tokio::task::spawn_blocking(move || crate::media::probe(&file)).await??;
        media.subtitle_files = prefs.subtitle_files.clone();
        let plan = plan::plan(&media, device.caps(), &prefs);
        tracing::info!("{media}plan: {plan}");

        let mut current = self.current.lock().await;
        let mut subs = prepare_subs(&media, prefs.subtitle, prefs.burn_subtitles)?;

        let client = match current.take() {
            Some(pb) if pb.device.id == device.id && pb.client.is_connected() => {
                self.end_playback(&pb);
                if pb.client.status().borrow().media_session_id.is_none() {
                    // The TV may have closed the media receiver: start it again
                    // (if it still runs, the TV just answers with it).
                    pb.client.launch_media_receiver().await?;
                }
                pb.client.clone()
            }
            old => {
                if let Some(pb) = old {
                    self.end_playback(&pb);
                    let _ = pb.client.stop().await;
                }
                self.set(|s| s.message = format!("Connecting to {}…", device.name));
                let client = CastClient::connect(device.socket_addr()).await?;
                client.launch_media_receiver().await?;
                client
            }
        };

        let local_ip = crate::net::local_ip_towards(device.addr)?;
        let (session, plan, ids) = self
            .start_and_load(&client, local_ip, &media, plan, start, &subs, &prefs)
            .await?;
        subs.device_ids = ids;

        let timebase = Arc::new(AtomicU8::new(0));
        let monitor = self.spawn_monitor(
            client.clone(),
            session.clone(),
            media.duration,
            timebase.clone(),
        );
        self.set(|s| {
            s.phase = "Playing".into();
            s.file = Some(media.path.clone());
            s.title = media.title.clone();
            s.plan = plan.to_string();
            s.duration = media.duration;
            s.position = start;
            s.subtitle = subs.choice();
            s.subtitle_burned = subs.burned.is_some();
            s.audio_index = plan.audio_index;
            s.busy = false;
            s.message.clear();
        });
        *current = Some(Playback {
            device,
            client,
            session,
            media,
            plan,
            prefs,
            subs,
            timebase,
            monitor,
        });
        Ok(())
    }

    /// Start conversion at `offset`, wait for the first segments and LOAD.
    /// If the device rejects copied HEVC, fall back to an H.264 transcode.
    /// Returns the device's track id for each subtitle rendition.
    #[allow(clippy::too_many_arguments)]
    async fn start_and_load(
        &self,
        client: &CastClient,
        local_ip: IpAddr,
        media: &MediaInfo,
        plan: StreamPlan,
        offset: f64,
        subs: &Subs,
        prefs: &Prefs,
    ) -> Result<(Stream, StreamPlan, Vec<Option<i64>>)> {
        match self
            .try_load(client, local_ip, media, &plan, offset, subs)
            .await
        {
            Ok((s, ids)) => Ok((s, plan, ids)),
            Err(e) if matches!(plan.video, Some(VideoAction::Copy(VideoCodec::Hevc))) => {
                tracing::warn!("device rejected HEVC ({e:#}); retrying with H.264");
                let caps = crate::discovery::DeviceCaps {
                    hevc: false,
                    hevc_10bit: false,
                    max_height: 2160,
                };
                let plan = plan::plan(media, caps, prefs);
                let (s, ids) = self
                    .try_load(client, local_ip, media, &plan, offset, subs)
                    .await?;
                Ok((s, plan, ids))
            }
            Err(e) => Err(e),
        }
    }

    async fn try_load(
        &self,
        client: &CastClient,
        local_ip: IpAddr,
        media: &MediaInfo,
        plan: &StreamPlan,
        offset: f64,
        subs: &Subs,
    ) -> Result<(Stream, Vec<Option<i64>>)> {
        self.set(|s| {
            s.message = if plan.reasons.is_empty() {
                "Preparing stream…".into()
            } else {
                format!("Converting ({})…", plan.reasons.join("; "))
            }
        });
        // A pipeline very rarely gets stuck before producing anything (seen
        // once when restarting at a position); start it again once.
        match self
            .load_once(client, local_ip, media, plan, offset, subs)
            .await
        {
            Err(e) if e.downcast_ref::<hls::StreamStalled>().is_some() => {
                tracing::warn!("{e:#}; starting the stream again");
                self.load_once(client, local_ip, media, plan, offset, subs)
                    .await
            }
            result => result,
        }
    }

    async fn load_once(
        &self,
        client: &CastClient,
        local_ip: IpAddr,
        media: &MediaInfo,
        plan: &StreamPlan,
        offset: f64,
        subs: &Subs,
    ) -> Result<(Stream, Vec<Option<i64>>)> {
        let session = {
            let (media, plan, root) = (media.clone(), plan.clone(), self.root.clone());
            let tracks = subs.tracks.clone();
            let start = tokio::task::spawn_blocking(move || -> Result<Stream> {
                if vod_wanted(&media) {
                    match VodSession::start(&media, &plan, &root, offset, tracks.clone()) {
                        Ok(v) => return Ok(Stream::Vod(v)),
                        Err(e) => tracing::warn!("VOD stream failed ({e:#}); using a growing playlist"),
                    }
                }
                Ok(Stream::Event(Session::start(&media, &plan, &root, offset, tracks)?))
            });
            match tokio::time::timeout(hls::STARTUP_STALL, start).await {
                Ok(joined) => joined??,
                Err(_) => return Err(hls::StreamStalled.into()),
            }
        };
        self.streams
            .write()
            .unwrap()
            .insert(session.id().to_string(), session.clone());

        let result: Result<Vec<Option<i64>>> = async {
            session
                .wait_ready(READY_SECS, Duration::from_secs(180))
                .await?;
            let base = format!("http://{}/s/{}", fmt_host(local_ip, self.port), session.id());
            // A VOD stream is the whole file: the TV starts at `offset` in it.
            let (skipped, start_at) = if session.is_vod() { (0.0, offset) } else { (offset, 0.0) };
            let media_json = media_payload(&base, media, skipped, !subs.tracks.is_empty());
            tracing::info!("LOAD {base}/{}", hls::MASTER);
            self.set(|s| s.message = "Starting playback on the TV…".into());
            let media_session = client.load(media_json, start_at, &[]).await?;
            tracing::info!("TV accepted the stream (media session {media_session})");
            let ids = device_track_ids(client, subs.tracks.len()).await;
            let mut wanted = subs.clone();
            wanted.device_ids = ids.clone();
            let active = wanted.active_ids();
            if !active.is_empty() {
                client.set_active_tracks(&active).await?;
            } else if subs.active.is_some() {
                tracing::warn!("the TV did not list the subtitle tracks; subtitles stay off");
            }
            Ok(ids)
        }
        .await;

        match result {
            Ok(ids) => Ok((session, ids)),
            Err(e) => {
                self.streams.write().unwrap().remove(session.id());
                // Stopping a stuck pipeline can block: do it off the async threads.
                tokio::task::spawn_blocking(move || drop(session));
                Err(e)
            }
        }
    }

    fn end_playback(&self, pb: &Playback) {
        pb.monitor.abort();
        self.streams.write().unwrap().remove(pb.session.id());
    }

    fn spawn_monitor(
        self: &Arc<Self>,
        client: Arc<CastClient>,
        session: Stream,
        duration: Option<f64>,
        timebase: Arc<AtomicU8>,
    ) -> JoinHandle<()> {
        let this = Arc::downgrade(self);
        let mut rx = client.status();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(2));
            let mut watch = PlaybackWatch::new(session.id());
            loop {
                tokio::select! {
                    _ = tick.tick() => { let _ = client.get_media_status().await; }
                    changed = rx.changed() => if changed.is_err() { break },
                }
                let Some(this) = this.upgrade() else { break };
                let st: PlayerStatus = rx.borrow().clone();
                let offset = session.start_time();

                if timebase.load(Ordering::Relaxed) == 0
                    && st.player_state == "PLAYING"
                    && st.current_time > 0.0
                {
                    let absolute = offset > 5.0 && st.current_time > offset * 0.5;
                    timebase.store(if absolute { 2 } else { 1 }, Ordering::Relaxed);
                }
                let rel = if timebase.load(Ordering::Relaxed) == 2 {
                    st.current_time - offset
                } else {
                    st.current_time
                };
                let produced = session.produced_secs();
                session.set_player_position(rel);

                let sess = session.state();
                watch.observe(&st, offset + rel.max(0.0), produced - rel, duration, &sess);
                this.set(|s| {
                    // Stopped, the TV reports 0: keep where it was, to resume there.
                    if st.player_state != "IDLE" {
                        s.position = offset + rel.max(0.0);
                    }
                    s.buffered_until = (offset + produced).min(duration.unwrap_or(f64::MAX));
                    s.player_state = st.player_state.clone();
                    s.volume = st.volume;
                    if !st.connected {
                        s.phase = "Disconnected".into();
                        s.message = "Lost connection to the device".into();
                    } else if let Some(e) = &sess.error {
                        s.phase = "Error".into();
                        s.message = format!("Conversion failed: {e}");
                    } else if st.player_state == "IDLE" {
                        match st.idle_reason.as_deref() {
                            Some("FINISHED") => s.phase = "Finished".into(),
                            Some("ERROR") => {
                                s.phase = "Error".into();
                                s.message = "The TV could not play the stream".into();
                            }
                            Some("CANCELLED") | Some("INTERRUPTED") => s.phase = "Stopped".into(),
                            _ => {}
                        }
                    }
                });
                if !st.connected {
                    break;
                }
            }
        })
    }

    pub async fn toggle_pause(self: &Arc<Self>) -> Result<()> {
        let cur = self.current.lock().await;
        let Some(pb) = cur.as_ref() else {
            bail!("nothing is playing")
        };
        let st = pb.client.status().borrow().clone();
        let (device, file, prefs) = (pb.device.clone(), pb.media.path.clone(), pb.prefs.clone());
        let finished = st.idle_reason.as_deref() == Some("FINISHED")
            || self.status.borrow().phase == "Finished";
        if !st.connected || st.media_session_id.is_none() || st.player_state == "IDLE" {
            // Nothing playing on the TV any more: the video ended (start it
            // over), or the TV closed it or failed (cast again from there).
            drop(cur);
            let at = if finished { 0.0 } else { self.status.borrow().position };
            tracing::info!(
                "play with nothing on the TV ({}); casting again from {}",
                if finished { "the video ended" } else { "the TV closed it" },
                crate::fmt_time(at)
            );
            return self.cast(device, file, at, prefs).await;
        }
        let paused = st.player_state == "PAUSED";
        tracing::info!("{} requested", if paused { "resume" } else { "pause" });
        let result = if paused {
            pb.client.play().await
        } else {
            pb.client.pause().await
        };
        drop(cur);
        match result {
            // The TV dropped the session without saying so.
            Err(e) if format!("{e:#}").contains("INVALID_MEDIA_SESSION_ID") => {
                let at = if finished { 0.0 } else { self.status.borrow().position };
                tracing::info!("the TV no longer has the video; casting again from {}", crate::fmt_time(at));
                self.cast(device, file, at, prefs).await
            }
            other => other,
        }
    }

    pub async fn set_volume(&self, level: f64) -> Result<()> {
        let cur = self.current.lock().await;
        let Some(pb) = cur.as_ref() else {
            bail!("nothing is playing")
        };
        tracing::debug!("volume {:.0}%", level * 100.0);
        pb.client.set_volume(level).await
    }

    /// The user added or removed subtitle files for `video`. If it is
    /// playing, the change reaches the TV with the next [`Self::set_subtitle`]
    /// that involves a file (the stream then restarts with the new tracks).
    pub async fn set_subtitle_files(&self, video: &Path, files: Vec<PathBuf>) {
        let mut cur = self.current.lock().await;
        if let Some(pb) = cur.as_mut()
            && pb.media.path == video
        {
            pb.media.subtitle_files = files.clone();
            pb.prefs.subtitle_files = files;
        }
    }

    /// Switch subtitles during playback. Every text track (image tracks read
    /// by OCR included) is already part of the stream, so switching between
    /// them only tells the TV which one to show. Turning burn-in on or off
    /// (`burn`: draw an image track into the picture) restarts the stream at
    /// the current position.
    pub async fn set_subtitle(self: &Arc<Self>, choice: SubtitleChoice, burn: bool) -> Result<()> {
        let mut cur = self.current.lock().await;
        let Some(pb) = cur.as_mut() else {
            bail!("nothing is playing")
        };
        tracing::info!("subtitles: {choice:?}{}", if burn { " (burn in)" } else { "" });
        // A subtitle file added or removed since the stream started is only
        // part of a new stream: rebuild the tracks when a file is involved.
        let files_changed = subtitles::files(&pb.media) != pb.subs.files;
        let is_file = |c: SubtitleChoice| matches!(c, SubtitleChoice::External(_));
        let rebuild = files_changed && (is_file(choice) || is_file(pb.subs.choice()));
        let wanted = if rebuild {
            prepare_subs(&pb.media, choice, burn)?
        } else {
            let mut w = pb.subs.clone();
            w.select(&pb.media, choice, burn)?;
            w
        };
        let mut prefs = pb.prefs.clone();
        prefs.subtitle = choice;
        prefs.burn_subtitles = burn;
        if rebuild || wanted.burned != pb.subs.burned {
            let plan = plan::plan(&pb.media, pb.device.caps(), &prefs);
            let position = self.status.borrow().position;
            tracing::info!("subtitles {choice:?} at {}: {plan}", crate::fmt_time(position));
            // The restart (and its HEVC fallback) plays the new choice.
            let old_subs = std::mem::replace(&mut pb.subs, wanted);
            let old_prefs = std::mem::replace(&mut pb.prefs, prefs);
            if let Err(e) = self.restart(pb, position, plan).await {
                pb.subs = old_subs;
                pb.prefs = old_prefs;
                return Err(e);
            }
            return Ok(());
        }
        let active = wanted.active;
        let ids = match active {
            None => Vec::new(),
            Some(k) => {
                if pb.subs.device_ids.get(k).copied().flatten().is_none() {
                    // The TV may list renditions only once it has parsed them.
                    pb.subs.device_ids = device_track_ids(&pb.client, pb.subs.tracks.len()).await;
                }
                let id = pb.subs.device_ids.get(k).copied().flatten();
                vec![id.context("the TV did not list that subtitle track")?]
            }
        };
        pb.client.set_active_tracks(&ids).await?;
        pb.subs.active = active;
        // Only which text track is read by OCR can change here.
        pb.plan.ocr = plan::plan(&pb.media, pb.device.caps(), &prefs).ocr;
        pb.prefs = prefs;
        let (shown, plan_text) = (pb.subs.choice(), pb.plan.to_string());
        self.set(|s| {
            s.subtitle = shown;
            s.subtitle_burned = false;
            s.plan = plan_text;
        });
        Ok(())
    }

    /// Switch to audio track `index` (restarts conversion at the current position).
    pub async fn set_audio(self: &Arc<Self>, index: usize) -> Result<()> {
        let mut cur = self.current.lock().await;
        let Some(pb) = cur.as_mut() else {
            bail!("nothing is playing")
        };
        if index == pb.plan.audio_index {
            return Ok(());
        }
        if index >= pb.media.audio.len() {
            bail!("the file has no audio track #{index}");
        }
        pb.prefs.audio_index = Some(index);
        let plan = plan::plan(&pb.media, pb.device.caps(), &pb.prefs);
        let position = self.status.borrow().position;
        tracing::info!("audio track #{index} at {}: {plan}", crate::fmt_time(position));
        self.restart(pb, position, plan).await
    }

    /// Seek to `target` seconds in the source file.
    pub async fn seek(self: &Arc<Self>, target: f64) -> Result<()> {
        let mut cur = self.current.lock().await;
        let Some(pb) = cur.as_mut() else {
            bail!("nothing is playing")
        };
        let target = target
            .clamp(0.0, pb.media.duration.unwrap_or(f64::MAX) - 1.0)
            .max(0.0);
        if pb.session.is_vod() {
            // The TV has the whole file: it seeks by itself.
            tracing::info!("seek to {}", crate::fmt_time(target));
            return pb.client.seek(target).await;
        }
        let rel = target - pb.session.start_time();
        let absolute = pb.timebase.load(Ordering::Relaxed) == 2;
        let player_t = if absolute { target } else { rel };
        // The TV treats the growing playlist as live and only seeks up to its
        // live edge, which advances in real time, not with conversion.
        let seekable = pb.client.status().borrow().seekable_end;
        let limit = (pb.session.produced_secs() - 2.0).min(seekable.unwrap_or(f64::MAX));
        tracing::info!(
            "seek to {} (TV time {player_t:.1}s, seekable up to {limit:.1}s)",
            crate::fmt_time(target)
        );
        if rel >= 0.0 && player_t <= limit {
            pb.client.seek(player_t).await?;
            // Some receivers clamp without reporting a range; check where it landed.
            tokio::time::sleep(Duration::from_millis(2500)).await;
            let _ = pb.client.get_media_status().await;
            let now = pb.client.status().borrow().current_time;
            if (now - player_t).abs() < 8.0 {
                return Ok(());
            }
            tracing::info!(
                "device clamped seek to {now:.1}s (wanted {player_t:.1}s); restarting at target"
            );
        }
        // Outside what the TV can seek to: restart conversion at the target.
        let plan = pb.plan.clone();
        self.restart(pb, target, plan).await
    }

    /// Start a new session at `target` with `plan` and the playback's
    /// current subtitles, LOAD it, and replace the old session.
    async fn restart(
        self: &Arc<Self>,
        pb: &mut Playback,
        target: f64,
        plan: StreamPlan,
    ) -> Result<()> {
        tracing::info!("restarting the stream at {}", crate::fmt_time(target));
        self.set(|s| {
            s.busy = true;
            s.message = format!("Loading at {}…", crate::fmt_time(target));
        });
        let local_ip = crate::net::local_ip_towards(pb.device.addr)?;
        let result = self
            .start_and_load(
                &pb.client, local_ip, &pb.media, plan, target, &pb.subs, &pb.prefs,
            )
            .await;
        self.set(|s| s.busy = false);
        let (session, plan, ids) = result.inspect_err(|e| tracing::error!("restart failed: {e:#}"))?;
        self.end_playback(pb);
        let timebase = Arc::new(AtomicU8::new(0));
        let monitor = self.spawn_monitor(
            pb.client.clone(),
            session.clone(),
            pb.media.duration,
            timebase.clone(),
        );
        pb.session = session;
        pb.plan = plan;
        pb.subs.device_ids = ids;
        pb.timebase = timebase;
        pb.monitor = monitor;
        let (subtitle, audio_index, plan_text) =
            (pb.subs.choice(), pb.plan.audio_index, pb.plan.to_string());
        let burned = pb.subs.burned.is_some();
        self.set(|s| {
            s.position = target;
            s.subtitle = subtitle;
            s.subtitle_burned = burned;
            s.audio_index = audio_index;
            s.plan = plan_text;
            s.message.clear();
        });
        Ok(())
    }

    pub async fn stop(&self) -> Result<()> {
        let pb = self.current.lock().await.take();
        if let Some(pb) = pb {
            tracing::info!(
                "stop at {} ({})",
                crate::fmt_time(self.status.borrow().position),
                pb.media.path.display()
            );
            self.end_playback(&pb);
            let _ = pb.client.stop().await;
        }
        self.set(|s| {
            *s = AppStatus {
                phase: "Stopped".into(),
                volume: s.volume,
                ..Default::default()
            };
        });
        Ok(())
    }
}

/// Writes what playback is doing to the log: TV state changes, a heartbeat
/// every [`HEARTBEAT`], and warnings when the TV's position stops moving
/// while it says it plays, or it buffers for long. Meant for problems that
/// appear only after a long time.
struct PlaybackWatch {
    session: String,
    state: String,
    idle_reason: Option<String>,
    last_heartbeat: std::time::Instant,
    /// TV position and since when it has not changed (while PLAYING).
    position: f64,
    unchanged_since: std::time::Instant,
    stuck_warned: bool,
    buffering_since: Option<std::time::Instant>,
    buffering_warned: bool,
    error_logged: bool,
    connected: bool,
}

const HEARTBEAT: Duration = Duration::from_secs(60);
/// TV position frozen this long while PLAYING is logged as a stall.
const STUCK_AFTER: Duration = Duration::from_secs(6);
/// BUFFERING this long is logged.
const LONG_BUFFERING: Duration = Duration::from_secs(5);

impl PlaybackWatch {
    fn new(session: &str) -> Self {
        let now = std::time::Instant::now();
        // Counts so far belong to the previous session.
        server::take_served();
        PlaybackWatch {
            session: session.to_string(),
            state: String::new(),
            idle_reason: None,
            last_heartbeat: now,
            position: -1.0,
            unchanged_since: now,
            stuck_warned: false,
            buffering_since: None,
            buffering_warned: false,
            error_logged: false,
            connected: true,
        }
    }

    /// `position`: source-file seconds; `ahead`: converted seconds past it.
    fn observe(
        &mut self,
        st: &PlayerStatus,
        position: f64,
        ahead: f64,
        duration: Option<f64>,
        sess: &hls::SessionState,
    ) {
        let now = std::time::Instant::now();
        let at = crate::fmt_time(position);

        if st.player_state != self.state || st.idle_reason != self.idle_reason {
            let reason = st.idle_reason.as_deref().map(|r| format!(" ({r})")).unwrap_or_default();
            let line = format!(
                "TV {} -> {}{reason} at {at}, converted {ahead:.0}s ahead",
                if self.state.is_empty() { "?" } else { &self.state },
                st.player_state,
            );
            if st.idle_reason.as_deref() == Some("ERROR") {
                tracing::error!("{line}");
            } else {
                tracing::info!("{line}");
            }
            self.state = st.player_state.clone();
            self.idle_reason = st.idle_reason.clone();
        }

        // Stalls: position not moving while the TV reports PLAYING.
        if st.player_state == "PLAYING" && (st.current_time - self.position).abs() < 0.01 {
            let frozen = now - self.unchanged_since;
            if frozen >= STUCK_AFTER && !self.stuck_warned {
                tracing::warn!(
                    "TV position stuck at {at} for {:.0}s while PLAYING; converted {ahead:.0}s ahead",
                    frozen.as_secs_f64()
                );
                self.stuck_warned = true;
            }
        } else {
            if self.stuck_warned {
                tracing::info!(
                    "TV position moving again after {:.0}s, at {at}",
                    (now - self.unchanged_since).as_secs_f64()
                );
            }
            self.stuck_warned = false;
            self.position = st.current_time;
            self.unchanged_since = now;
        }

        if st.player_state == "BUFFERING" {
            let since = *self.buffering_since.get_or_insert(now);
            if now - since >= LONG_BUFFERING && !self.buffering_warned {
                tracing::warn!("TV buffering for {:.0}s at {at}; converted {ahead:.0}s ahead", (now - since).as_secs_f64());
                self.buffering_warned = true;
            }
        } else if let Some(since) = self.buffering_since.take() {
            if self.buffering_warned {
                tracing::info!("TV buffered for {:.0}s", (now - since).as_secs_f64());
            }
            self.buffering_warned = false;
        }

        if let Some(e) = &sess.error
            && !self.error_logged
        {
            tracing::error!("conversion failed at {at}: {e}");
            self.error_logged = true;
        }
        if !st.connected && self.connected {
            tracing::error!("lost the connection to the TV at {at}");
        }
        self.connected = st.connected;

        if now - self.last_heartbeat >= HEARTBEAT {
            let secs = (now - self.last_heartbeat).as_secs_f64();
            self.last_heartbeat = now;
            let served = server::take_served();
            let memory = crate::logging::memory_mb()
                .map(|(private, ws)| format!(", memory {private:.0} MB (working set {ws:.0} MB)"))
                .unwrap_or_default();
            let total = duration.map(crate::fmt_time).unwrap_or_else(|| "?".into());
            tracing::info!(
                "heartbeat {}: TV {} at {at} / {total}, converted {ahead:.0}s ahead{}; \
                 served {} files, {:.1} Mbit/s{}{memory}",
                self.session,
                st.player_state,
                if sess.eos { " (conversion finished)" } else { "" },
                served.files,
                served.bytes as f64 * 8.0 / secs / 1e6,
                if served.missing > 0 { format!(", {} missing", served.missing) } else { String::new() },
            );
        }
    }
}

/// Device track id of each of our `count` subtitle renditions, waiting
/// briefly for the device to list them. Matched by rendition playlist URL,
/// else by the order of the device's text tracks.
async fn device_track_ids(client: &CastClient, count: usize) -> Vec<Option<i64>> {
    if count == 0 {
        return Vec::new();
    }
    let deadline = tokio::time::Instant::now() + TRACKS_TIMEOUT;
    loop {
        let text: Vec<_> = client
            .status()
            .borrow()
            .tracks
            .iter()
            .filter(|t| t.kind == "TEXT")
            .cloned()
            .collect();
        if text.len() >= count || tokio::time::Instant::now() > deadline {
            tracing::debug!("device text tracks: {text:?}");
            return (0..count)
                .map(|k| {
                    let pl = textstream::playlist_name(k);
                    text.iter()
                        .find(|t| t.content_id.as_deref().is_some_and(|c| c.ends_with(&pl)))
                        .or_else(|| text.get(k))
                        .map(|t| t.id)
                })
                .collect();
        }
        let _ = client.get_media_status().await;
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
}

/// Stream the full-length VOD playlist unless `FILM_CAST_STREAM=event` asks
/// for the older growing playlist (or the duration is unknown).
fn vod_wanted(media: &MediaInfo) -> bool {
    let event = std::env::var("FILM_CAST_STREAM").is_ok_and(|v| v.eq_ignore_ascii_case("event"));
    !event && media.duration.is_some_and(|d| d > 0.0)
}

fn fmt_host(ip: IpAddr, port: u16) -> String {
    match ip {
        IpAddr::V4(v4) => format!("{v4}:{port}"),
        IpAddr::V6(v6) => format!("[{v6}]:{port}"),
    }
}

fn media_payload(base: &str, media: &MediaInfo, offset: f64, has_text: bool) -> Value {
    let url = format!("{base}/{}", hls::MASTER);
    let mut m = json!({
        "contentId": url,
        "contentUrl": url,
        "streamType": "BUFFERED",
        "contentType": "application/x-mpegURL",
        "hlsSegmentFormat": "fmp4",
        "hlsVideoSegmentFormat": "fmp4",
        "metadata": { "metadataType": 0, "title": media.title },
    });
    if let Some(d) = media.duration {
        m["duration"] = json!((d - offset).max(0.0));
    }
    if has_text {
        m["textTrackStyle"] = json!({
            "backgroundColor": "#00000000",
            "edgeType": "OUTLINE",
            "edgeColor": "#000000FF",
            "foregroundColor": "#FFFFFFFF",
            "fontScale": 1.0,
        });
    }
    m
}

/// Convenience for front ends: does `path` look like a video file?
pub fn is_video_file(path: &Path) -> bool {
    matches!(
        path.extension()
            .map(|e| e.to_string_lossy().to_lowercase())
            .as_deref(),
        Some(
            "mkv"
                | "mp4"
                | "m4v"
                | "mov"
                | "avi"
                | "wmv"
                | "ts"
                | "m2ts"
                | "mts"
                | "webm"
                | "flv"
                | "mpg"
                | "mpeg"
                | "vob"
                | "ogv"
                | "3gp"
        )
    )
}
