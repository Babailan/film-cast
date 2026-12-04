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
use crate::server::{self, SessionDirs};
use crate::subtitles::{self, Cue};

/// Keep conversion between these many seconds ahead of the player.
const AHEAD_PAUSE: f64 = 90.0;
const AHEAD_RESUME: f64 = 45.0;
/// Seconds that must be segmented before the TV is told to play.
const READY_SECS: f64 = 12.0;
const SUBTITLE_TRACK: i64 = 1;

#[derive(Debug, Clone, Default)]
pub struct AppStatus {
    /// Idle, Preparing, Playing, Finished, Error…
    pub phase: String,
    pub device: Option<String>,
    pub title: String,
    pub plan: String,
    /// Position in the source file, seconds.
    pub position: f64,
    pub duration: Option<f64>,
    /// How far into the file has been converted.
    pub buffered_until: f64,
    pub player_state: String,
    pub volume: Option<f64>,
    pub message: String,
    pub busy: bool,
}

struct Playback {
    device: Device,
    client: Arc<CastClient>,
    session: Arc<Session>,
    media: MediaInfo,
    plan: StreamPlan,
    cues: Option<Vec<Cue>>,
    /// 0 = unknown, 1 = player time restarts at 0 per session, 2 = player time is file time.
    timebase: Arc<AtomicU8>,
    monitor: JoinHandle<()>,
}

pub struct Controller {
    port: u16,
    root: PathBuf,
    dirs: SessionDirs,
    status: watch::Sender<AppStatus>,
    current: Mutex<Option<Playback>>,
}

impl Controller {
    /// Start the HTTP server. `port` 0 picks a free port.
    pub async fn start(port: u16) -> Result<Arc<Controller>> {
        crate::init()?;
        let root = std::env::temp_dir().join("film-cast");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root)?;
        let dirs = SessionDirs::default();
        let port = server::start(port, dirs.clone())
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
            dirs,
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
        let result = self.cast_inner(device, file, start, prefs).await;
        if let Err(e) = &result {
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
        let media = tokio::task::spawn_blocking(move || crate::media::probe(&file)).await??;
        let plan = plan::plan(&media, device.caps(), &prefs);
        tracing::info!("{media}plan: {plan}");
        let cues = subtitles::find_sidecar(&media.path).and_then(|p| match subtitles::load(&p) {
            Ok(c) if !c.is_empty() => {
                tracing::info!("subtitles: {}", p.display());
                Some(c)
            }
            _ => None,
        });

        let mut current = self.current.lock().await;
        let client = match current.take() {
            Some(pb) if pb.device.id == device.id && pb.client.is_connected() => {
                self.end_playback(&pb);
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
        let (session, plan) = self
            .start_and_load(
                &client,
                local_ip,
                &media,
                plan,
                start,
                cues.as_deref(),
                &prefs,
            )
            .await?;

        let timebase = Arc::new(AtomicU8::new(0));
        let monitor = self.spawn_monitor(
            client.clone(),
            session.clone(),
            media.duration,
            timebase.clone(),
        );
        self.set(|s| {
            s.phase = "Playing".into();
            s.title = media.title.clone();
            s.plan = plan.to_string();
            s.duration = media.duration;
            s.position = start;
            s.busy = false;
            s.message.clear();
        });
        *current = Some(Playback {
            device,
            client,
            session,
            media,
            plan,
            cues,
            timebase,
            monitor,
        });
        Ok(())
    }

    /// Start conversion at `offset`, wait for the first segments and LOAD.
    /// If the device rejects copied HEVC, fall back to an H.264 transcode.
    #[allow(clippy::too_many_arguments)]
    async fn start_and_load(
        &self,
        client: &CastClient,
        local_ip: IpAddr,
        media: &MediaInfo,
        plan: StreamPlan,
        offset: f64,
        cues: Option<&[Cue]>,
        prefs: &Prefs,
    ) -> Result<(Arc<Session>, StreamPlan)> {
        match self
            .try_load(client, local_ip, media, &plan, offset, cues)
            .await
        {
            Ok(s) => Ok((s, plan)),
            Err(e) if matches!(plan.video, Some(VideoAction::Copy(VideoCodec::Hevc))) => {
                tracing::warn!("device rejected HEVC ({e:#}); retrying with H.264");
                let caps = crate::discovery::DeviceCaps {
                    hevc: false,
                    hevc_10bit: false,
                    max_height: 2160,
                };
                let plan = plan::plan(media, caps, prefs);
                let s = self
                    .try_load(client, local_ip, media, &plan, offset, cues)
                    .await?;
                Ok((s, plan))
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
        cues: Option<&[Cue]>,
    ) -> Result<Arc<Session>> {
        self.set(|s| {
            s.message = if plan.reasons.is_empty() {
                "Preparing stream…".into()
            } else {
                format!("Converting ({})…", plan.reasons.join("; "))
            }
        });
        let session = {
            let (media, plan, root) = (media.clone(), plan.clone(), self.root.clone());
            tokio::task::spawn_blocking(move || Session::start(&media, &plan, &root, offset))
                .await??
        };
        self.dirs
            .write()
            .unwrap()
            .insert(session.id.clone(), session.dir.clone());

        let result: Result<()> = async {
            session
                .wait_ready(READY_SECS, Duration::from_secs(180))
                .await?;
            if let Some(cues) = cues {
                let shifted = subtitles::to_webvtt(cues, session.start_time());
                std::fs::write(session.dir.join(hls::SUBTITLES), shifted)?;
            }
            let base = format!("http://{}/s/{}", fmt_host(local_ip, self.port), session.id);
            let media_json = media_payload(&base, media, offset, cues.is_some());
            tracing::info!("LOAD {base}/{}", hls::MASTER);
            self.set(|s| s.message = "Starting playback on the TV…".into());
            let tracks: Vec<i64> = if cues.is_some() {
                vec![SUBTITLE_TRACK]
            } else {
                vec![]
            };
            client.load(media_json, 0.0, &tracks).await?;
            Ok(())
        }
        .await;

        match result {
            Ok(()) => Ok(session),
            Err(e) => {
                self.dirs.write().unwrap().remove(&session.id);
                Err(e)
            }
        }
    }

    fn end_playback(&self, pb: &Playback) {
        pb.monitor.abort();
        self.dirs.write().unwrap().remove(&pb.session.id);
    }

    fn spawn_monitor(
        self: &Arc<Self>,
        client: Arc<CastClient>,
        session: Arc<Session>,
        duration: Option<f64>,
        timebase: Arc<AtomicU8>,
    ) -> JoinHandle<()> {
        let this = Arc::downgrade(self);
        let mut rx = client.status();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(2));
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
                let ahead = produced - rel;
                if ahead > AHEAD_PAUSE {
                    session.set_throttled(true);
                } else if ahead < AHEAD_RESUME {
                    session.set_throttled(false);
                }

                let sess = session.state();
                this.set(|s| {
                    s.position = offset + rel.max(0.0);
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

    pub async fn toggle_pause(&self) -> Result<()> {
        let cur = self.current.lock().await;
        let Some(pb) = cur.as_ref() else {
            bail!("nothing is playing")
        };
        if pb.client.status().borrow().player_state == "PAUSED" {
            pb.client.play().await
        } else {
            pb.client.pause().await
        }
    }

    pub async fn set_volume(&self, level: f64) -> Result<()> {
        let cur = self.current.lock().await;
        let Some(pb) = cur.as_ref() else {
            bail!("nothing is playing")
        };
        pb.client.set_volume(level).await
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
        let rel = target - pb.session.start_time();
        let absolute = pb.timebase.load(Ordering::Relaxed) == 2;
        let player_t = if absolute { target } else { rel };
        // The TV treats the growing playlist as live and only seeks up to its
        // live edge, which advances in real time, not with conversion.
        let seekable = pb.client.status().borrow().seekable_end;
        let limit = (pb.session.produced_secs() - 2.0).min(seekable.unwrap_or(f64::MAX));
        if rel >= 0.0 && player_t <= limit {
            pb.client.seek(player_t).await?;
            // Some receivers clamp without reporting a range; check where it landed.
            tokio::time::sleep(Duration::from_millis(2500)).await;
            let _ = pb.client.get_media_status().await;
            let now = pb.client.status().borrow().current_time;
            if (now - player_t).abs() < 8.0 {
                return Ok(());
            }
            tracing::info!("device clamped seek to {now:.1}s (wanted {player_t:.1}s); restarting at target");
        }

        // Outside what the TV can seek to: restart conversion at the target.
        self.set(|s| {
            s.busy = true;
            s.message = format!("Seeking to {}…", crate::fmt_time(target));
        });
        let local_ip = crate::net::local_ip_towards(pb.device.addr)?;
        let prefs = Prefs::default();
        let result = self
            .start_and_load(
                &pb.client,
                local_ip,
                &pb.media,
                pb.plan.clone(),
                target,
                pb.cues.as_deref(),
                &prefs,
            )
            .await;
        self.set(|s| s.busy = false);
        let (session, plan) = result?;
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
        pb.timebase = timebase;
        pb.monitor = monitor;
        self.set(|s| {
            s.position = target;
            s.message.clear();
        });
        Ok(())
    }

    pub async fn stop(&self) -> Result<()> {
        let pb = self.current.lock().await.take();
        if let Some(pb) = pb {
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

fn fmt_host(ip: IpAddr, port: u16) -> String {
    match ip {
        IpAddr::V4(v4) => format!("{v4}:{port}"),
        IpAddr::V6(v6) => format!("[{v6}]:{port}"),
    }
}

fn media_payload(base: &str, media: &MediaInfo, offset: f64, subtitles: bool) -> Value {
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
    if subtitles {
        m["tracks"] = json!([{
            "trackId": SUBTITLE_TRACK,
            "type": "TEXT",
            "subtype": "SUBTITLES",
            "trackContentId": format!("{base}/{}", hls::SUBTITLES),
            "trackContentType": "text/vtt",
            "name": "Subtitles",
        }]);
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
