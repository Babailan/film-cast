//! film-cast command line.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use film_cast::controller::Controller;
use film_cast::discovery::{self, Device};
use film_cast::plan::{self, Prefs};
use film_cast::subtitles::SubtitleChoice;
use film_cast::{DEFAULT_HTTP_PORT, fmt_time};
use tokio::io::{AsyncBufReadExt, BufReader};

#[derive(Parser)]
#[command(
    name = "film-cast",
    version,
    about = "Cast local video files to Chromecast / Google TV"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List Cast devices on the network.
    Devices {
        /// Seconds to listen for devices.
        #[arg(long, default_value_t = 4)]
        timeout: u64,
    },
    /// Show what is in a file and how it would be streamed.
    Probe {
        file: PathBuf,
        /// Assume a device without HEVC support.
        #[arg(long)]
        no_hevc: bool,
    },
    /// List subtitle tracks, or print one as WebVTT.
    Subs {
        file: PathBuf,
        /// Embedded track number to print (see the list).
        track: Option<usize>,
    },
    /// Convert a file to HLS without a TV, to check the pipeline. Prints the
    /// playlists and conversion speed, then cleans up.
    TestStream {
        file: PathBuf,
        /// Start position, seconds or h:mm:ss.
        #[arg(short, long, default_value = "0")]
        start: String,
        /// Seconds to run the conversion.
        #[arg(long, default_value_t = 20)]
        seconds: u64,
        #[arg(long)]
        force_transcode: bool,
        #[arg(long)]
        no_hevc: bool,
        /// Audio track (index from `probe`).
        #[arg(short, long)]
        audio: Option<usize>,
        /// Keep the output directory instead of deleting it.
        #[arg(long)]
        keep: Option<PathBuf>,
        /// Produce the raw chunks the VOD stream is cut from.
        #[arg(long)]
        vod: bool,
        /// Subtitles, as for `cast` (image tracks: see `--burn-subs`).
        #[arg(long, default_value = "off")]
        subs: String,
        /// Draw an image subtitle track (PGS, VobSub, DVB) into the picture
        /// instead of reading it as text: exact look, but converts the video.
        #[arg(long)]
        burn_subs: bool,
    },
    /// Serve a file as the VOD stream the TV would get, without a TV (for
    /// testing with a browser player). Prints the master playlist URL; Enter stops.
    Serve {
        file: PathBuf,
        /// Start position, seconds or h:mm:ss.
        #[arg(short, long, default_value = "0")]
        start: String,
        #[arg(long)]
        force_transcode: bool,
        /// Subtitles, as for `cast` (image tracks: see `--burn-subs`).
        #[arg(long, default_value = "off")]
        subs: String,
        /// Draw an image subtitle track (PGS, VobSub, DVB) into the picture
        /// instead of reading it as text: exact look, but converts the video.
        #[arg(long)]
        burn_subs: bool,
        #[arg(long, default_value_t = DEFAULT_HTTP_PORT)]
        port: u16,
    },
    /// Cast a file and control playback from the keyboard.
    Cast {
        file: PathBuf,
        /// Device name (or part of it). Defaults to the first device found.
        #[arg(short, long)]
        device: Option<String>,
        /// Start position, seconds or h:mm:ss.
        #[arg(short, long, default_value = "0")]
        start: String,
        /// Audio track number (see `probe`).
        #[arg(short, long)]
        audio: Option<usize>,
        /// Subtitles: `auto` (a .srt/.vtt next to the video), `off`, `file`,
        /// or an embedded track number (see `probe`). An image track (PGS,
        /// VobSub) is read as text by OCR; DVB, or `--burn-subs`, draws it
        /// into the picture instead, which converts the video.
        #[arg(long, default_value = "auto")]
        subs: String,
        /// Draw an image subtitle track (PGS, VobSub, DVB) into the picture
        /// instead of reading it as text: exact look, but converts the video.
        #[arg(long)]
        burn_subs: bool,
        /// Always transcode video to H.264 and audio to AAC.
        #[arg(long)]
        force_transcode: bool,
        /// Never send HEVC to the device.
        #[arg(long)]
        no_hevc: bool,
        /// HTTP port the TV pulls the stream from.
        #[arg(long, default_value_t = DEFAULT_HTTP_PORT)]
        port: u16,
    },
}

fn main() -> Result<()> {
    film_cast::logging::init("cli");
    if let Err(e) = film_cast::locate_gstreamer() {
        eprintln!("{e}");
        std::process::exit(1);
    }
    tokio::runtime::Runtime::new()?.block_on(run())
}

async fn run() -> Result<()> {
    match Cli::parse().command {
        Command::Devices { timeout } => {
            let devices = find_devices(timeout).await?;
            if devices.is_empty() {
                println!("No Cast devices found.");
            }
            for d in devices {
                let c = d.caps();
                println!(
                    "{:<28} {:<24} {}:{}  HEVC: {}",
                    d.name,
                    d.model,
                    d.addr,
                    d.port,
                    if c.hevc { "yes" } else { "no" }
                );
            }
        }
        Command::Probe { file, no_hevc } => {
            film_cast::init()?;
            let media = film_cast::media::probe(&file)?;
            print!("{media}");
            let caps = discovery::DeviceCaps {
                hevc: !no_hevc,
                hevc_10bit: !no_hevc,
                max_height: 2160,
            };
            println!(
                "  plan: {}",
                plan::plan(
                    &media,
                    caps,
                    &Prefs {
                        no_hevc,
                        ..Default::default()
                    }
                )
            );
        }
        Command::Subs { file, track } => {
            film_cast::init()?;
            let media = film_cast::media::probe(&file)?;
            let Some(track) = track else {
                for o in film_cast::subtitles::options(&media) {
                    let n = match o.choice {
                        SubtitleChoice::Embedded(i) => format!("{i:>3}"),
                        _ => "   ".into(),
                    };
                    println!("{n}  {}", o.label);
                }
                return Ok(());
            };
            film_cast::subtitles::ensure_text(&media, track)?;
            let t0 = std::time::Instant::now();
            let cancel = std::sync::atomic::AtomicBool::new(false);
            let progress = std::sync::atomic::AtomicU64::new(0);
            let all = film_cast::subtitles::extract_embedded(&media, &cancel, &progress)?;
            let cues = all[track].clone().unwrap_or_default();
            eprintln!(
                "{} cues, read in {:.1}s",
                cues.len(),
                t0.elapsed().as_secs_f64()
            );
            print!("{}", film_cast::subtitles::to_webvtt(&cues, 0.0));
        }
        Command::TestStream {
            file,
            start,
            seconds,
            force_transcode,
            no_hevc,
            audio,
            keep,
            vod,
            subs,
            burn_subs,
        } => {
            film_cast::init()?;
            let start = parse_time(&start)?;
            let subtitle = parse_subs(&subs)?;
            let media = film_cast::media::probe(&file)?;
            check_subs(&media, subtitle)?;
            print!("{media}");
            let caps = discovery::DeviceCaps {
                hevc: !no_hevc,
                hevc_10bit: !no_hevc,
                max_height: 2160,
            };
            let plan = plan::plan(
                &media,
                caps,
                &Prefs {
                    force_transcode,
                    no_hevc,
                    audio_index: audio,
                    subtitle,
                    burn_subtitles: burn_subs,
                    ..Default::default()
                },
            );
            println!("  plan: {plan}");
            let keep_files = keep.is_some();
            let root = keep.unwrap_or_else(|| std::env::temp_dir().join("film-cast-test"));
            let tracks = film_cast::controller::text_tracks(&media);
            let session = film_cast::hls::Session::start_with(
                &media,
                &plan,
                &root,
                start,
                tracks,
                if vod { film_cast::hls::Mode::Vod } else { film_cast::hls::Mode::Event },
            )?;
            let t0 = std::time::Instant::now();
            session.wait_ready(8.0, Duration::from_secs(120)).await?;
            println!(
                "first 8 s ready after {:.1} s, starts at {:.3} s",
                t0.elapsed().as_secs_f64(),
                session.start_time()
            );
            // Act as a TV that starts playing now, in real time, so the
            // pacing (conversion stays AHEAD_SECS ahead) can be watched.
            let played = std::time::Instant::now();
            let mut last_print = 0;
            while played.elapsed().as_secs() < seconds {
                let pos = played.elapsed().as_secs_f64();
                session.set_player_position(pos);
                let secs = played.elapsed().as_secs();
                if secs >= last_print + 5 {
                    last_print = secs;
                    let produced = session.produced_secs();
                    println!(
                        "  playing {pos:5.1} s  converted {produced:6.1} s  ahead {:5.1} s",
                        produced - pos
                    );
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            let produced = session.produced_secs();
            println!(
                "converted {produced:.1} s in {:.1} s ({:.0}% of realtime)",
                t0.elapsed().as_secs_f64(),
                produced / t0.elapsed().as_secs_f64() * 100.0
            );
            let mut names = vec!["master.m3u8".to_string(), "v.m3u8".into(), "a.m3u8".into()];
            for k in 0..session.text.tracks.len() {
                names.push(film_cast::textstream::playlist_name(k));
            }
            for name in &names {
                if let Ok(text) = std::fs::read_to_string(session.dir.join(name.as_str())) {
                    println!(
                        "--- {name}\n{}",
                        text.lines().take(14).collect::<Vec<_>>().join("\n")
                    );
                }
            }
            println!("output: {}", session.dir.display());
            if let Some(e) = session.state().error {
                bail!("pipeline error: {e}");
            }
            if keep_files {
                std::mem::forget(session); // keep files for inspection
            }
        }
        Command::Serve {
            file,
            start,
            force_transcode,
            subs,
            burn_subs,
            port,
        } => {
            film_cast::init()?;
            let start = parse_time(&start)?;
            let subtitle = parse_subs(&subs)?;
            let media = film_cast::media::probe(&file)?;
            check_subs(&media, subtitle)?;
            let caps = discovery::DeviceCaps {
                hevc: true,
                hevc_10bit: true,
                max_height: 2160,
            };
            let plan = plan::plan(
                &media,
                caps,
                &Prefs {
                    force_transcode,
                    subtitle,
                    burn_subtitles: burn_subs,
                    ..Default::default()
                },
            );
            println!("plan: {plan}");
            let streams = film_cast::server::Streams::default();
            let port = film_cast::server::start(port, streams.clone()).await?;
            let root = std::env::temp_dir().join("film-cast-serve");
            let tracks = film_cast::controller::text_tracks(&media);
            let vod = film_cast::vod::VodSession::start(&media, &plan, &root, start, tracks)?;
            vod.wait_ready(8.0, Duration::from_secs(120)).await?;
            streams
                .write()
                .unwrap()
                .insert(vod.id.clone(), film_cast::vod::Stream::Vod(vod.clone()));
            println!("http://localhost:{port}/s/{}/{}", vod.id, film_cast::hls::MASTER);
            let mut line = String::new();
            let _ = BufReader::new(tokio::io::stdin()).read_line(&mut line).await;
            streams.write().unwrap().clear();
            drop(vod);
        }
        Command::Cast {
            file,
            device,
            start,
            audio,
            subs,
            burn_subs,
            force_transcode,
            no_hevc,
            port,
        } => {
            let start = parse_time(&start)?;
            let subtitle = parse_subs(&subs)?;
            let devices = find_devices(4).await?;
            let Some(dev) = discovery::select(&devices, device.as_deref()).cloned() else {
                bail!("no matching Cast device found (try `film-cast devices`)");
            };
            let ctl = Controller::start(port).await?;
            println!("Casting to {} â€” HTTP port {}", dev.name, ctl.port());
            let prefs = Prefs {
                force_transcode,
                no_hevc,
                audio_index: audio,
                subtitle,
                burn_subtitles: burn_subs,
                ..Default::default()
            };
            ctl.cast(dev, file, start, prefs).await?;
            run_console(ctl).await?;
        }
    }
    Ok(())
}

async fn find_devices(timeout: u64) -> Result<Vec<Device>> {
    eprintln!("Looking for Cast devicesâ€¦");
    tokio::task::spawn_blocking(move || discovery::discover(Duration::from_secs(timeout))).await?
}

fn parse_time(s: &str) -> Result<f64> {
    let mut secs = 0.0;
    for part in s.split(':') {
        secs = secs * 60.0 + part.trim().parse::<f64>()?;
    }
    Ok(secs)
}

async fn run_console(ctl: std::sync::Arc<Controller>) -> Result<()> {
    println!(
        "Keys: [p] pause/resume  [s <time>] seek  [+N/-N] skip seconds  [v <0-100>] volume  [t <n|off|file> [burn]] subtitles  [a <n>] audio  [q] stop"
    );
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut status = ctl.status();
    let mut last = String::new();
    loop {
        tokio::select! {
            line = lines.next_line() => {
                let Some(line) = line? else { break };
                let line = line.trim();
                let pos = status.borrow().position;
                let r = match line.split_whitespace().collect::<Vec<_>>().as_slice() {
                    ["q"] | ["quit"] => { ctl.stop().await?; break; }
                    ["p"] => ctl.toggle_pause().await,
                    ["s", t] => match parse_time(t) { Ok(t) => ctl.seek(t).await, Err(e) => Err(e) },
                    ["v", v] => match v.parse::<f64>() { Ok(v) => ctl.set_volume(v / 100.0).await, Err(e) => Err(e.into()) },
                    ["t", t] => match parse_subs(t) { Ok(c) => ctl.set_subtitle(c, false).await, Err(e) => Err(e) },
                    ["t", t, "burn"] => match parse_subs(t) { Ok(c) => ctl.set_subtitle(c, true).await, Err(e) => Err(e) },
                    ["a", a] => match a.parse::<usize>() { Ok(i) => ctl.set_audio(i).await, Err(e) => Err(e.into()) },
                    [skip] if skip.starts_with('+') || skip.starts_with('-') => match skip.parse::<f64>() {
                        Ok(d) => ctl.seek(pos + d).await,
                        Err(e) => Err(e.into()),
                    },
                    [] => Ok(()),
                    _ => { println!("?"); Ok(()) }
                };
                if let Err(e) = r { println!("error: {e:#}"); }
            }
            changed = status.changed() => {
                if changed.is_err() { break; }
                let s = status.borrow().clone();
                let line = format!(
                    "[{}] {} / {}  converted to {}  {}{}",
                    if s.player_state.is_empty() { &s.phase } else { &s.player_state },
                    fmt_time(s.position),
                    s.duration.map(fmt_time).unwrap_or("?".into()),
                    fmt_time(s.buffered_until),
                    s.plan,
                    if s.message.is_empty() { String::new() } else { format!("  â€” {}", s.message) },
                );
                if line != last {
                    println!("{line}");
                    last = line;
                }
                if matches!(s.phase.as_str(), "Finished" | "Disconnected") { break; }
            }
        }
    }
    Ok(())
}

fn parse_subs(s: &str) -> Result<SubtitleChoice> {
    Ok(match s.to_ascii_lowercase().as_str() {
        "auto" => SubtitleChoice::Auto,
        "off" | "none" => SubtitleChoice::Off,
        "file" | "external" => SubtitleChoice::External(0),
        n => {
            SubtitleChoice::Embedded(n.parse().map_err(|_| {
                anyhow::anyhow!("--subs: expected auto, off, file or a track number")
            })?)
        }
    })
}

/// Fail early for a subtitle track that does not exist or cannot be shown.
fn check_subs(media: &film_cast::media::MediaInfo, choice: SubtitleChoice) -> Result<()> {
    if let SubtitleChoice::Embedded(i) = choice {
        film_cast::subtitles::ensure_showable(media, i)?;
    }
    Ok(())
}
