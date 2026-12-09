//! film-cast desktop app: a Tauri window around the film-cast library.
//!
//! The web front end (app/src, Svelte + shadcn-svelte) only sends commands and
//! receives status; discovery, conversion, the HTTP server and the Cast
//! session all run here, in the same library the CLI uses.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod thumbnail;
mod update;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use film_cast::controller::{AppStatus, Controller, is_video_file};
use film_cast::discovery::{self, Device};
use film_cast::media::{AudioCodec, MediaInfo, VideoCodec};
use film_cast::plan::{self, AudioAction, Encode, Prefs, VideoAction};
use film_cast::subtitles::{self, SubtitleChoice};
use serde::Serialize;
use tauri::{Emitter, Manager, State};

/// Shared state behind every command.
struct AppState {
    /// None when GStreamer was not found (see `startup_error`).
    ctl: Option<Arc<Controller>>,
    startup_error: Option<String>,
    /// TVs found, with how many scans in a row each has been missing from.
    devices: Mutex<Vec<(Device, u32)>>,
    probes: Mutex<HashMap<PathBuf, MediaInfo>>,
    thumbs: Mutex<HashMap<PathBuf, Option<String>>>,
    /// One thumbnail decode at a time: 4K HEVC frames are expensive.
    thumb_lock: tokio::sync::Mutex<()>,
}

impl AppState {
    fn ctl(&self) -> Result<Arc<Controller>, String> {
        self.ctl
            .clone()
            .ok_or_else(|| self.startup_error.clone().unwrap_or_default())
    }
}

type CmdResult<T> = Result<T, String>;

fn err(e: anyhow::Error) -> String {
    tracing::warn!("command failed: {e:#}");
    format!("{e:#}")
}

// ---------------------------------------------------------------- types sent to the UI

#[derive(Serialize, Clone)]
struct DeviceDto {
    id: String,
    name: String,
    model: String,
    address: String,
    hevc: bool,
    max_height: u32,
}

impl From<&Device> for DeviceDto {
    fn from(d: &Device) -> Self {
        let caps = d.caps();
        DeviceDto {
            id: d.id.clone(),
            name: d.name.clone(),
            model: d.model.clone(),
            address: d.socket_addr().to_string(),
            hevc: caps.hevc,
            max_height: caps.max_height,
        }
    }
}

#[derive(Serialize)]
struct VideoDto {
    codec: String,
    width: u32,
    height: u32,
    fps: f64,
    bit_depth: u32,
    interlaced: bool,
}

#[derive(Serialize)]
struct TrackDto {
    index: usize,
    label: String,
}

#[derive(Serialize)]
struct SubtitleDto {
    /// "off", "file:N" or "emb:N" (see `parse_subtitle`).
    key: String,
    /// For a subtitle file: its path.
    file: Option<String>,
    /// The user added this file (it can be removed again).
    added: bool,
    label: String,
    available: bool,
    /// A picture track (PGS, VobSub, DVB): read as text by OCR, or drawn
    /// into the picture when burn-in is on.
    image: bool,
    /// The picture track can only be burned in (no OCR for it here).
    burn_only: bool,
}

#[derive(Serialize)]
struct MediaDto {
    path: String,
    title: String,
    size_bytes: u64,
    duration: Option<f64>,
    video: Option<VideoDto>,
    audio: Vec<TrackDto>,
    subtitles: Vec<SubtitleDto>,
    /// The subtitle shown when the user picks nothing ("file" or "off").
    default_subtitle: String,
    /// The audio track played when the user picks none (English if any).
    default_audio: usize,
}

#[derive(Serialize)]
struct PlanDto {
    /// Video and audio both go to the TV untouched.
    direct: bool,
    /// The picture goes untouched (audio may still be converted).
    video_direct: bool,
    video: String,
    audio: String,
    /// How a picture subtitle track reaches the TV, when one is picked.
    subtitles: Option<String>,
    reasons: Vec<String>,
}

#[derive(Serialize, Clone)]
struct StatusDto {
    phase: String,
    device: Option<String>,
    file: Option<String>,
    title: String,
    plan: String,
    position: f64,
    duration: Option<f64>,
    buffered_until: f64,
    player_state: String,
    volume: Option<f64>,
    subtitle: String,
    /// The picture subtitle track shown is drawn into the picture.
    subtitle_burned: bool,
    audio_index: usize,
    message: String,
    busy: bool,
}

impl From<&AppStatus> for StatusDto {
    fn from(s: &AppStatus) -> Self {
        StatusDto {
            phase: s.phase.clone(),
            device: s.device.clone(),
            file: s.file.as_ref().map(|p| p.display().to_string()),
            title: s.title.clone(),
            plan: s.plan.clone(),
            position: s.position,
            duration: s.duration,
            buffered_until: s.buffered_until,
            player_state: s.player_state.clone(),
            volume: s.volume,
            subtitle: subtitle_key(s.subtitle),
            subtitle_burned: s.subtitle_burned,
            audio_index: s.audio_index,
            message: s.message.clone(),
            busy: s.busy,
        }
    }
}

fn subtitle_key(c: SubtitleChoice) -> String {
    match c {
        SubtitleChoice::Auto => "auto".into(),
        SubtitleChoice::Off => "off".into(),
        SubtitleChoice::External(k) => format!("file:{k}"),
        SubtitleChoice::Embedded(i) => format!("emb:{i}"),
    }
}

fn parse_subtitle(key: &str) -> SubtitleChoice {
    match key {
        "off" => SubtitleChoice::Off,
        "file" => SubtitleChoice::External(0),
        k => {
            let num = |p| k.strip_prefix(p).and_then(|i| i.parse().ok());
            num("emb:")
                .map(SubtitleChoice::Embedded)
                .or_else(|| num("file:").map(SubtitleChoice::External))
                .unwrap_or(SubtitleChoice::Auto)
        }
    }
}

fn codec_name(v: &VideoCodec) -> String {
    match v {
        VideoCodec::H264 => "H.264".into(),
        VideoCodec::Hevc => "HEVC".into(),
        VideoCodec::Other(c) => c.trim_start_matches("x-").to_uppercase(),
    }
}

fn audio_codec_name(a: &AudioCodec) -> String {
    match a {
        AudioCodec::Aac => "AAC".into(),
        AudioCodec::Other(c) => match c.trim_start_matches("x-") {
            "eac3" => "E-AC-3".into(),
            "ac3" => "AC-3".into(),
            "true-hd" => "TrueHD".into(),
            "dts" => "DTS".into(),
            other => other.to_uppercase(),
        },
    }
}

fn media_dto(m: &MediaInfo) -> MediaDto {
    let options = subtitles::options(m);
    let files = subtitles::files(m);
    let default_subtitle = options
        .iter()
        .find(|o| matches!(o.choice, SubtitleChoice::External(_)))
        .map(|o| subtitle_key(o.choice))
        .unwrap_or_else(|| "off".into());
    MediaDto {
        path: m.path.display().to_string(),
        title: m.title.clone(),
        size_bytes: m.size_bytes,
        duration: m.duration,
        video: m.video.as_ref().map(|v| VideoDto {
            codec: codec_name(&v.codec),
            width: v.width,
            height: v.height,
            fps: v.fps,
            bit_depth: v.bit_depth,
            interlaced: v.interlaced,
        }),
        audio: m
            .audio
            .iter()
            .enumerate()
            .map(|(i, a)| {
                let lang = a
                    .language
                    .as_deref()
                    .map(subtitles::language_name)
                    .unwrap_or_else(|| "Unknown".into());
                TrackDto {
                    index: i,
                    label: format!("{lang} · {} {} ch", audio_codec_name(&a.codec), a.channels),
                }
            })
            .collect(),
        subtitles: options
            .into_iter()
            .map(|o| {
                let file = match o.choice {
                    SubtitleChoice::External(k) => files.get(k),
                    _ => None,
                };
                SubtitleDto {
                    file: file.map(|f| f.display().to_string()),
                    added: file.is_some_and(|f| m.subtitle_files.contains(f)),
                    key: subtitle_key(o.choice),
                    label: o.label,
                    available: o.available,
                    image: o.image,
                    burn_only: o.image && !o.readable,
                }
            })
            .collect(),
        default_subtitle: default_subtitle.into(),
        default_audio: m.default_audio(),
    }
}

// ---------------------------------------------------------------- commands

#[tauri::command]
fn startup_error(state: State<'_, AppState>) -> Option<String> {
    state.startup_error.clone()
}

/// Video files given on the command line ("Open with", or files dropped on
/// the exe), to add to the library at startup.
#[tauri::command]
fn startup_files() -> Vec<String> {
    std::env::args_os()
        .skip(1)
        .map(PathBuf::from)
        .filter(|p| p.is_file() && is_video_file(p))
        .filter_map(|p| std::fs::canonicalize(&p).ok().or(Some(p)))
        .map(|p| {
            let s = p.display().to_string();
            s.strip_prefix(r"\\?\").map(str::to_string).unwrap_or(s)
        })
        .collect()
}

/// Show the log folder in Explorer.
#[tauri::command]
fn open_logs() -> CmdResult<()> {
    let dir = film_cast::logging::log_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let opener = if cfg!(windows) {
        "explorer"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    std::process::Command::new(opener)
        .arg(&dir)
        .spawn()
        .map_err(|e| format!("could not open {}: {e}", dir.display()))?;
    Ok(())
}

/// A problem the window ran into (failed command, script error), for the log.
#[tauri::command]
fn log_ui(level: String, message: String) {
    let message: String = message.chars().take(2000).collect();
    if level == "error" {
        tracing::error!(target: "film_cast_gui::ui", "{message}");
    } else {
        tracing::warn!(target: "film_cast_gui::ui", "{message}");
    }
}

#[tauri::command]
fn server_port(state: State<'_, AppState>) -> Option<u16> {
    state.ctl.as_ref().map(|c| c.port())
}

/// Scans in a row a TV may be missing from before it leaves the list.
const MISSED_SCANS: u32 = 2;

#[tauri::command]
async fn discover(state: State<'_, AppState>) -> CmdResult<Vec<DeviceDto>> {
    let found = tauri::async_runtime::spawn_blocking(|| {
        discovery::discover(Duration::from_secs(4)).unwrap_or_default()
    })
    .await
    .map_err(|e| e.to_string())?;
    // The app scans every so often; a TV that misses one scan (mDNS replies
    // get lost) stays listed, so a cast to it still works.
    let mut devices = state.devices.lock().unwrap();
    let mut next: Vec<(Device, u32)> = found.into_iter().map(|d| (d, 0)).collect();
    for (d, missed) in devices.iter() {
        if missed + 1 < MISSED_SCANS && !next.iter().any(|(n, _)| n.id == d.id) {
            next.push((d.clone(), missed + 1));
        }
    }
    *devices = next;
    Ok(devices.iter().map(|(d, _)| DeviceDto::from(d)).collect())
}

/// The dropped or picked paths that are video files.
#[tauri::command]
fn filter_videos(paths: Vec<String>) -> Vec<String> {
    paths
        .into_iter()
        .filter(|p| is_video_file(std::path::Path::new(p)))
        .collect()
}

async fn probe_cached(state: &AppState, path: &str) -> CmdResult<MediaInfo> {
    let path = PathBuf::from(path);
    if let Some(m) = state.probes.lock().unwrap().get(&path) {
        return Ok(m.clone());
    }
    let p = path.clone();
    let media = tauri::async_runtime::spawn_blocking(move || film_cast::media::probe(&p))
        .await
        .map_err(|e| e.to_string())?
        .map_err(err)?;
    state.probes.lock().unwrap().insert(path, media.clone());
    Ok(media)
}

/// Subtitle files the user added for a video, as sent by the window.
fn sub_files(files: Option<Vec<String>>) -> Vec<PathBuf> {
    files.unwrap_or_default().into_iter().map(PathBuf::from).collect()
}

#[tauri::command]
async fn probe(
    state: State<'_, AppState>,
    path: String,
    subtitle_files: Option<Vec<String>>,
) -> CmdResult<MediaDto> {
    state.ctl()?;
    let mut media = probe_cached(&state, &path).await?;
    media.subtitle_files = sub_files(subtitle_files);
    Ok(media_dto(&media))
}

/// The user added or removed subtitle files for `path`.
#[tauri::command]
async fn set_subtitle_files(
    state: State<'_, AppState>,
    path: String,
    subtitle_files: Vec<String>,
) -> CmdResult<()> {
    let files = sub_files(Some(subtitle_files));
    state.ctl()?.set_subtitle_files(&PathBuf::from(path), files).await;
    Ok(())
}

/// What casting `path` to the device would do: copy or convert.
#[tauri::command]
async fn plan_for(
    state: State<'_, AppState>,
    path: String,
    device_id: Option<String>,
    audio: Option<usize>,
    subtitle: Option<String>,
    burn_subtitles: Option<bool>,
    force_transcode: bool,
    no_hevc: bool,
    subtitle_files: Option<Vec<String>>,
) -> CmdResult<PlanDto> {
    let mut media = probe_cached(&state, &path).await?;
    media.subtitle_files = sub_files(subtitle_files);
    let caps = device_id
        .and_then(|id| {
            let devices = state.devices.lock().unwrap();
            devices.iter().map(|(d, _)| d).find(|d| d.id == id).map(|d| d.caps())
        })
        .unwrap_or(discovery::DeviceCaps {
            hevc: true,
            hevc_10bit: true,
            max_height: 2160,
        });
    let prefs = Prefs {
        force_transcode,
        no_hevc,
        audio_index: audio,
        // A picture track is read as text, or burned in (converting the video).
        subtitle: subtitle
            .as_deref()
            .map(parse_subtitle)
            .unwrap_or(SubtitleChoice::Off),
        burn_subtitles: burn_subtitles.unwrap_or(false),
        subtitle_files: media.subtitle_files.clone(),
    };
    let p = plan::plan(&media, caps, &prefs);
    let video = match &p.video {
        Some(VideoAction::Copy(c)) => format!("{} · original", codec_name(c)),
        Some(VideoAction::Transcode { codec, width, height, .. }) => {
            let c = match codec {
                Encode::H264 => "H.264",
                Encode::Hevc10 => "HEVC 10-bit",
            };
            format!("Convert to {c} {width}×{height}")
        }
        None => "No video".into(),
    };
    let audio = match &p.audio {
        Some(AudioAction::Copy) => "AAC · original".into(),
        Some(AudioAction::TranscodeAac { channels, .. }) => format!("Convert to AAC {channels} ch"),
        None => "No audio".into(),
    };
    let video_direct = !matches!(p.video, Some(VideoAction::Transcode { .. }));
    let subtitles = match (p.ocr, p.burn) {
        (Some(_), _) => Some("Subtitles read as text (OCR)".to_string()),
        (_, Some(i)) => p
            .reasons
            .iter()
            .find(|r| r.contains("drawn into the picture"))
            .cloned()
            .or_else(|| Some(format!("{} subtitles drawn into the picture", media.subtitles[i].format))),
        _ => None,
    };
    let reasons = p
        .reasons
        .iter()
        .map(|r| {
            r.replace("x-eac3", "E-AC-3")
                .replace("x-true-hd", "TrueHD")
                .replace("x-ac3", "AC-3")
                .replace("x-dts", "DTS")
        })
        .collect();
    Ok(PlanDto {
        direct: video_direct && !matches!(p.audio, Some(AudioAction::TranscodeAac { .. })),
        video_direct,
        video,
        audio,
        subtitles,
        reasons,
    })
}

/// A frame from the video as a data: URL (BMP), or null if it can't be read.
#[tauri::command]
async fn thumbnail(state: State<'_, AppState>, path: String) -> CmdResult<Option<String>> {
    state.ctl()?;
    let key = PathBuf::from(&path);
    if let Some(t) = state.thumbs.lock().unwrap().get(&key) {
        return Ok(t.clone());
    }
    let _one = state.thumb_lock.lock().await;
    if let Some(t) = state.thumbs.lock().unwrap().get(&key) {
        return Ok(t.clone());
    }
    let duration = probe_cached(&state, &path).await.ok().and_then(|m| m.duration);
    let p = key.clone();
    let url = tauri::async_runtime::spawn_blocking(move || thumbnail::grab(&p, duration, 480))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| tracing::debug!("thumbnail {path}: {e:#}"))
        .ok();
    state.thumbs.lock().unwrap().insert(key, url.clone());
    Ok(url)
}

#[tauri::command]
async fn cast(
    state: State<'_, AppState>,
    device_id: String,
    path: String,
    start: Option<f64>,
    audio: Option<usize>,
    subtitle: String,
    burn_subtitles: Option<bool>,
    force_transcode: bool,
    no_hevc: bool,
    subtitle_files: Option<Vec<String>>,
) -> CmdResult<()> {
    let ctl = state.ctl()?;
    let device = state
        .devices
        .lock()
        .unwrap()
        .iter()
        .map(|(d, _)| d)
        .find(|d| d.id == device_id)
        .cloned()
        .ok_or("That TV is no longer on the network. Check that it is on, then pick it again.")?;
    let prefs = Prefs {
        force_transcode,
        no_hevc,
        audio_index: audio,
        subtitle: parse_subtitle(&subtitle),
        burn_subtitles: burn_subtitles.unwrap_or(false),
        subtitle_files: sub_files(subtitle_files),
    };
    ctl.cast(device, PathBuf::from(path), start.unwrap_or(0.0).max(0.0), prefs)
        .await
        .map_err(err)
}

#[tauri::command]
async fn toggle_pause(state: State<'_, AppState>) -> CmdResult<()> {
    state.ctl()?.toggle_pause().await.map_err(err)
}

#[tauri::command]
async fn stop(state: State<'_, AppState>) -> CmdResult<()> {
    state.ctl()?.stop().await.map_err(err)
}

#[tauri::command]
async fn seek(state: State<'_, AppState>, position: f64) -> CmdResult<()> {
    state.ctl()?.seek(position).await.map_err(err)
}

#[tauri::command]
async fn set_volume(state: State<'_, AppState>, level: f64) -> CmdResult<()> {
    state.ctl()?.set_volume(level).await.map_err(err)
}

#[tauri::command]
async fn set_audio(state: State<'_, AppState>, index: usize) -> CmdResult<()> {
    state.ctl()?.set_audio(index).await.map_err(err)
}

#[tauri::command]
async fn set_subtitle(
    state: State<'_, AppState>,
    key: String,
    burn: Option<bool>,
) -> CmdResult<()> {
    state
        .ctl()?
        .set_subtitle(parse_subtitle(&key), burn.unwrap_or(false))
        .await
        .map_err(err)
}

#[tauri::command]
fn current_status(state: State<'_, AppState>) -> Option<StatusDto> {
    state
        .ctl
        .as_ref()
        .map(|c| StatusDto::from(&*c.status().borrow()))
}

// ---------------------------------------------------------------- startup

fn main() {
    film_cast::logging::init("app");

    // Our own Tokio runtime, shared with Tauri, so the controller's tasks and
    // the async commands run on the same executor.
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    tauri::async_runtime::set(rt.handle().clone());

    let (ctl, fatal) = match film_cast::locate_gstreamer() {
        Ok(_) => {
            let ctl = rt
                .block_on(Controller::start(film_cast::DEFAULT_HTTP_PORT))
                .or_else(|_| rt.block_on(Controller::start(0)));
            match ctl {
                Ok(c) => (Some(c), None),
                Err(e) => (None, Some(format!("Could not start the stream server: {e:#}"))),
            }
        }
        Err(e) => (None, Some(e.to_string())),
    };

    let state = AppState {
        ctl: ctl.clone(),
        startup_error: fatal,
        devices: Mutex::default(),
        probes: Mutex::default(),
        thumbs: Mutex::default(),
        thumb_lock: tokio::sync::Mutex::new(()),
    };

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .manage(state)
        .manage(update::Updater::default())
        .setup(move |app| {
            // Push status to the UI whenever it changes (position ticks included).
            if let Some(ctl) = ctl.clone() {
                let handle = app.handle().clone();
                let mut rx = ctl.status();
                tauri::async_runtime::spawn(async move {
                    loop {
                        let dto = StatusDto::from(&*rx.borrow_and_update());
                        let _ = handle.emit("status", dto);
                        if rx.changed().await.is_err() {
                            break;
                        }
                    }
                });
            }
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.set_focus();
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            startup_error,
            startup_files,
            server_port,
            discover,
            filter_videos,
            probe,
            set_subtitle_files,
            plan_for,
            thumbnail,
            cast,
            toggle_pause,
            stop,
            seek,
            set_volume,
            set_audio,
            set_subtitle,
            current_status,
            open_logs,
            log_ui,
            update::update_supported,
            update::download_update,
            update::install_update,
        ])
        .build(tauri::generate_context!())
        .expect("error while building the film-cast window");

    app.run(move |handle, event| {
        if let tauri::RunEvent::ExitRequested { .. } = event {
            tracing::info!("window closed, exiting");
            // Stop the TV session and conversion before the process ends.
            if let Some(ctl) = handle.state::<AppState>().ctl.clone() {
                let _ = tauri::async_runtime::block_on(async move {
                    tokio::time::timeout(Duration::from_secs(3), ctl.stop()).await
                });
            }
        }
    });
    drop(rt);
}
