//! Decide, per stream, whether the device can take it as-is (copy) or it
//! must be transcoded. Rules follow Google's published Cast media support.

use crate::discovery::DeviceCaps;
use crate::media::{AudioCodec, MediaInfo, VideoCodec, VideoStream};
use crate::subtitles::{self, SubtitleChoice};

#[derive(Debug, Clone, PartialEq)]
pub enum VideoAction {
    /// Remux only.
    Copy(VideoCodec),
    /// Decode and encode again.
    Transcode {
        codec: Encode,
        width: u32,
        height: u32,
        kbps: u32,
        deinterlace: bool,
    },
}

/// What a transcode encodes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encode {
    /// 8-bit H.264, High profile: every Cast device plays it.
    H264,
    /// 10-bit HEVC (Main 10), keeping the source's colour (HDR10 stays
    /// HDR10). Used to burn subtitles into video the device could have
    /// played untouched, so the picture keeps its depth and HDR.
    Hevc10,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AudioAction {
    Copy,
    TranscodeAac { channels: u32, kbps: u32 },
}

#[derive(Debug, Clone, PartialEq)]
pub struct StreamPlan {
    pub video: Option<VideoAction>,
    pub audio: Option<AudioAction>,
    /// Index into `MediaInfo::audio`.
    pub audio_index: usize,
    /// Image subtitle track (index into `MediaInfo::subtitles`) drawn into
    /// the picture. Forces a video transcode.
    pub burn: Option<usize>,
    /// Image subtitle track shown as text read by OCR (the video is not
    /// touched for it).
    pub ocr: Option<usize>,
    /// Why anything is converted (empty when everything is copied).
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Prefs {
    pub force_transcode: bool,
    pub no_hevc: bool,
    pub audio_index: Option<usize>,
    pub subtitle: crate::subtitles::SubtitleChoice,
    /// Show an image subtitle track by drawing it into the picture (exact
    /// look, converts the video) instead of reading it as text.
    pub burn_subtitles: bool,
    /// Subtitle files the user added (see `MediaInfo::subtitle_files`).
    pub subtitle_files: Vec<std::path::PathBuf>,
}

/// Does `v` carry HDR (PQ or HLG transfer)?
pub fn is_hdr(v: &VideoStream) -> bool {
    ["bt2100-pq", "bt2100-hlg", "smpte2084", "arib-std-b67", "mastering-display-info"]
        .iter()
        .any(|k| v.caps.contains(k))
}

pub fn plan(media: &MediaInfo, caps: DeviceCaps, prefs: &Prefs) -> StreamPlan {
    plan_with(media, caps, prefs, crate::ocr::available())
}

/// [`plan`], given whether OCR (Tesseract) is available.
pub fn plan_with(media: &MediaInfo, caps: DeviceCaps, prefs: &Prefs, ocr: bool) -> StreamPlan {
    let mut reasons = Vec::new();
    // The Default Media Receiver only renders text tracks: an image track
    // reaches the TV read as text (OCR), or drawn into the picture when
    // asked for or when it cannot be read.
    let image = match prefs.subtitle {
        SubtitleChoice::Embedded(i) if media.subtitles.get(i).is_some_and(|s| !s.text) => Some(i),
        _ => None,
    };
    let readable = image.is_some_and(|i| ocr && subtitles::can_read(&media.subtitles[i]));
    let burn = image.filter(|&i| {
        media.video.is_some()
            && subtitles::can_burn(&media.subtitles[i])
            && (prefs.burn_subtitles || !readable)
    });
    let ocr_track = image.filter(|_| burn.is_none() && readable);
    let hevc10 = caps.hevc && caps.hevc_10bit && !prefs.no_hevc;

    let video = media.video.as_ref().map(|v| {
        let mut why = Vec::new();
        if prefs.force_transcode {
            why.push("transcoding forced".to_string());
        }
        if let Some(i) = burn {
            let how = match (hevc10, is_hdr(v)) {
                (true, true) => "HEVC 10-bit HDR",
                (true, false) => "HEVC 10-bit",
                (false, _) => "H.264",
            };
            why.push(format!(
                "{} subtitles drawn into the picture ({how})",
                media.subtitles[i].format
            ));
        }
        match &v.codec {
            VideoCodec::H264 if v.bit_depth > 8 => {
                why.push(format!("{}-bit H.264 is not supported", v.bit_depth))
            }
            VideoCodec::H264 => {}
            VideoCodec::Hevc if !caps.hevc || prefs.no_hevc => {
                why.push("device does not support HEVC".into())
            }
            VideoCodec::Hevc if v.bit_depth > 10 => {
                why.push(format!("{}-bit HEVC is not supported", v.bit_depth))
            }
            VideoCodec::Hevc if v.bit_depth > 8 && !caps.hevc_10bit => {
                why.push("device does not support 10-bit HEVC".into())
            }
            VideoCodec::Hevc => {}
            VideoCodec::Other(c) => why.push(format!("codec {c} is not supported")),
        }
        if v.height > caps.max_height {
            why.push(format!(
                "{}p exceeds the device's {}p",
                v.height, caps.max_height
            ));
        }
        if v.interlaced {
            why.push("interlaced video".into());
        }
        if v.fps > 61.0 {
            why.push(format!("{:.0} fps exceeds 60", v.fps));
        }

        if why.is_empty() {
            VideoAction::Copy(v.codec.clone())
        } else {
            reasons.extend(why);
            // Keep the source resolution; scale down only past what the
            // device can display.
            let (w, h) = fit(v.width, v.height, caps.max_height);
            let codec = if burn.is_some() && hevc10 {
                Encode::Hevc10
            } else {
                Encode::H264
            };
            let kbps = transcode_kbps(w, h, v.fps, media.avg_kbps());
            VideoAction::Transcode {
                codec,
                width: w,
                height: h,
                // HEVC needs about 2/3 of H.264's bitrate for the same picture.
                kbps: if codec == Encode::Hevc10 { (kbps * 2 / 3).max(2_000) } else { kbps },
                deinterlace: v.interlaced,
            }
        }
    });

    let audio_index = prefs
        .audio_index
        .filter(|i| *i < media.audio.len())
        .unwrap_or_else(|| media.default_audio());
    let audio = media
        .audio
        .get(audio_index)
        .map(|a| match (&a.codec, prefs.force_transcode) {
            // Cast receivers decode AAC as stereo only: a 5.1 AAC track makes
            // the TV fail the stream (error 100) whatever the video is.
            (AudioCodec::Aac, false) if a.channels <= 2 => AudioAction::Copy,
            (codec, _) => {
                match codec {
                    AudioCodec::Other(c) => reasons.push(format!("audio codec {c} is not supported")),
                    AudioCodec::Aac if !prefs.force_transcode => reasons.push(format!(
                        "{}-channel AAC is mixed down to stereo",
                        a.channels
                    )),
                    _ => {}
                }
                AudioAction::TranscodeAac {
                    channels: 2,
                    kbps: 192,
                }
            }
        });

    StreamPlan {
        video,
        audio,
        audio_index,
        burn,
        ocr: ocr_track,
        reasons,
    }
}

/// H.264 bitrate for a full-quality transcode: ~0.15 bit per pixel per frame
/// (1080p24 ≈ 7.5 Mbit/s, 2160p24 ≈ 30 Mbit/s), never far above the
/// source's own bitrate, within 2–40 Mbit/s.
fn transcode_kbps(w: u32, h: u32, fps: f64, source_kbps: Option<u32>) -> u32 {
    let fps = if fps > 1.0 { fps.min(60.0) } else { 24.0 };
    let by_pixels = (w as f64 * h as f64 * fps * 0.15 / 1000.0) as u32;
    let capped = match source_kbps {
        Some(s) if s > 0 => by_pixels.min(s.saturating_mul(3) / 2),
        _ => by_pixels,
    };
    capped.clamp(2_000, 40_000)
}

/// Scale to at most `max_h` lines keeping aspect ratio; even dimensions.
fn fit(w: u32, h: u32, max_h: u32) -> (u32, u32) {
    if h <= max_h || h == 0 {
        return (w & !1, h & !1);
    }
    let nw = (w as u64 * max_h as u64 / h as u64) as u32;
    (nw & !1, max_h & !1)
}

impl std::fmt::Display for StreamPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let v = match &self.video {
            None => "none".to_string(),
            Some(VideoAction::Copy(c)) => format!("copy {c:?}"),
            Some(VideoAction::Transcode {
                codec,
                width,
                height,
                kbps,
                ..
            }) => {
                let c = match codec {
                    Encode::H264 => "H.264",
                    Encode::Hevc10 => "HEVC 10-bit",
                };
                format!("{c} {width}x{height} @ {kbps} kbit/s")
            }
        };
        let a = match &self.audio {
            None => "none".to_string(),
            Some(AudioAction::Copy) => format!("copy #{}", self.audio_index),
            Some(AudioAction::TranscodeAac { channels, kbps }) => {
                format!(
                    "AAC {channels} ch @ {kbps} kbit/s (from #{})",
                    self.audio_index
                )
            }
        };
        write!(f, "video: {v}, audio: {a}")?;
        if let Some(i) = self.burn {
            write!(f, ", subtitle #{i} burned in")?;
        }
        if let Some(i) = self.ocr {
            write!(f, ", subtitle #{i} read as text (OCR)")?;
        }
        if !self.reasons.is_empty() {
            write!(f, " — {}", self.reasons.join("; "))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::{AudioStream, VideoStream};

    fn media(codec: VideoCodec, depth: u32, h: u32, audio: AudioCodec) -> MediaInfo {
        MediaInfo {
            path: "x.mkv".into(),
            title: "x".into(),
            size_bytes: 1,
            duration: Some(60.0),
            video: Some(VideoStream {
                codec,
                profile: None,
                width: h * 16 / 9,
                height: h,
                fps: 23.976,
                bit_depth: depth,
                interlaced: false,
                caps: String::new(),
            }),
            audio: vec![AudioStream {
                channels: if audio == AudioCodec::Aac { 2 } else { 6 },
                codec: audio,
                language: None,
                caps: String::new(),
            }],
            subtitles: ["PGS", "SRT", "XSUB"]
                .into_iter()
                .map(|f| crate::media::SubtitleStream {
                    stream_id: None,
                    format: f.into(),
                    language: Some("eng".into()),
                    title: None,
                    text: f == "SRT",
                })
                .collect(),
            subtitle_files: Vec::new(),
        }
    }

    #[test]
    fn image_subtitles_are_read_as_text_or_burned_in() {
        let m = media(VideoCodec::Hevc, 10, 2160, AudioCodec::Aac);
        let prefs = |subtitle, burn_subtitles| Prefs {
            subtitle,
            burn_subtitles,
            ..Default::default()
        };
        let pgs = SubtitleChoice::Embedded(0);

        // Default: read as text, the video stays a copy.
        let p = plan_with(&m, GTV, &prefs(pgs, false), true);
        assert_eq!((p.burn, p.ocr), (None, Some(0)));
        assert_eq!(p.video, Some(VideoAction::Copy(VideoCodec::Hevc)));

        // Burn-in asked for: 10-bit HEVC on a device that plays it.
        let p = plan_with(&m, GTV, &prefs(pgs, true), true);
        assert_eq!((p.burn, p.ocr), (Some(0), None));
        assert!(matches!(
            p.video,
            Some(VideoAction::Transcode { codec: Encode::Hevc10, height: 2160, .. })
        ));
        // ...and H.264 on one that does not.
        let p = plan_with(&m, OLD, &prefs(pgs, true), true);
        assert!(matches!(p.video, Some(VideoAction::Transcode { codec: Encode::H264, .. })));

        // Without OCR the track is burned in anyway.
        let p = plan_with(&m, GTV, &prefs(pgs, false), false);
        assert_eq!((p.burn, p.ocr), (Some(0), None));

        // Text tracks, no subtitles and image formats with no overlay keep the copy.
        for choice in [
            SubtitleChoice::Embedded(1),
            SubtitleChoice::Embedded(2),
            SubtitleChoice::Off,
        ] {
            let p = plan_with(&m, GTV, &prefs(choice, true), true);
            assert_eq!((p.burn, p.ocr), (None, None));
            assert_eq!(p.video, Some(VideoAction::Copy(VideoCodec::Hevc)));
        }
    }

    #[test]
    fn transcode_keeps_source_resolution() {
        // VP9 4K on a 4K device: converted, but still 2160p.
        let p = plan(
            &media(VideoCodec::Other("x-vp9".into()), 8, 2160, AudioCodec::Aac),
            GTV,
            &Prefs::default(),
        );
        assert!(matches!(
            p.video,
            Some(VideoAction::Transcode {
                width: 3840,
                height: 2160,
                ..
            })
        ));
    }
    const GTV: DeviceCaps = DeviceCaps {
        hevc: true,
        hevc_10bit: true,
        max_height: 2160,
    };
    const OLD: DeviceCaps = DeviceCaps {
        hevc: false,
        hevc_10bit: false,
        max_height: 1080,
    };

    #[test]
    fn hevc_4k_hdr_is_copied_on_google_tv() {
        let p = plan(
            &media(
                VideoCodec::Hevc,
                10,
                2160,
                AudioCodec::Other("x-eac3".into()),
            ),
            GTV,
            &Prefs::default(),
        );
        assert_eq!(p.video, Some(VideoAction::Copy(VideoCodec::Hevc)));
        assert_eq!(
            p.audio,
            Some(AudioAction::TranscodeAac {
                channels: 2,
                kbps: 192
            })
        );
    }

    #[test]
    fn surround_aac_is_mixed_down() {
        let mut m = media(VideoCodec::Hevc, 10, 1080, AudioCodec::Aac);
        m.audio[0].channels = 6;
        let p = plan(&m, GTV, &Prefs::default());
        assert_eq!(
            p.audio,
            Some(AudioAction::TranscodeAac {
                channels: 2,
                kbps: 192
            })
        );
        assert!(p.reasons.iter().any(|r| r.contains("6-channel AAC")));
        m.audio[0].channels = 2;
        assert_eq!(plan(&m, GTV, &Prefs::default()).audio, Some(AudioAction::Copy));
    }

    #[test]
    fn hevc_is_transcoded_on_old_chromecast() {
        let p = plan(
            &media(VideoCodec::Hevc, 8, 2160, AudioCodec::Aac),
            OLD,
            &Prefs::default(),
        );
        assert!(matches!(
            p.video,
            Some(VideoAction::Transcode {
                height: 1080,
                width: 1920,
                ..
            })
        ));
        assert_eq!(p.audio, Some(AudioAction::Copy));
    }

    #[test]
    fn h264_10bit_is_transcoded() {
        let p = plan(
            &media(VideoCodec::H264, 10, 1080, AudioCodec::Aac),
            GTV,
            &Prefs::default(),
        );
        assert!(matches!(p.video, Some(VideoAction::Transcode { .. })));
    }
}
