//! Decide, per stream, whether the device can take it as-is (copy) or it
//! must be transcoded. Rules follow Google's published Cast media support.

use crate::discovery::DeviceCaps;
use crate::media::{AudioCodec, MediaInfo, VideoCodec};
use crate::subtitles::{self, SubtitleChoice};

#[derive(Debug, Clone, PartialEq)]
pub enum VideoAction {
    /// Remux only.
    Copy(VideoCodec),
    /// Decode and encode to H.264 (8-bit, High profile).
    TranscodeH264 {
        width: u32,
        height: u32,
        kbps: u32,
        deinterlace: bool,
    },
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
    /// Why anything is converted (empty when everything is copied).
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Prefs {
    pub force_transcode: bool,
    pub no_hevc: bool,
    pub audio_index: Option<usize>,
    pub subtitle: crate::subtitles::SubtitleChoice,
}

pub fn plan(media: &MediaInfo, caps: DeviceCaps, prefs: &Prefs) -> StreamPlan {
    let mut reasons = Vec::new();
    // The Default Media Receiver only renders text tracks: an image track
    // reaches the TV only drawn into the picture.
    let burn = match prefs.subtitle {
        SubtitleChoice::Embedded(i)
            if media.video.is_some() && media.subtitles.get(i).is_some_and(subtitles::can_burn) =>
        {
            Some(i)
        }
        _ => None,
    };

    let video = media.video.as_ref().map(|v| {
        let mut why = Vec::new();
        if prefs.force_transcode {
            why.push("transcoding forced".to_string());
        }
        if let Some(i) = burn {
            why.push(format!(
                "{} subtitles are drawn into the picture",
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
            let kbps = transcode_kbps(w, h, v.fps, media.avg_kbps());
            VideoAction::TranscodeH264 {
                width: w,
                height: h,
                kbps,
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
            (AudioCodec::Aac, false) => AudioAction::Copy,
            (codec, _) => {
                if let AudioCodec::Other(c) = codec {
                    reasons.push(format!("audio codec {c} is not supported"));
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
            Some(VideoAction::TranscodeH264 {
                width,
                height,
                kbps,
                ..
            }) => {
                format!("H.264 {width}x{height} @ {kbps} kbit/s")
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
                codec: audio,
                channels: 6,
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
        }
    }

    #[test]
    fn image_subtitles_force_a_transcode() {
        let m = media(VideoCodec::Hevc, 10, 2160, AudioCodec::Aac);
        let prefs = |subtitle| Prefs {
            subtitle,
            ..Default::default()
        };
        let p = plan(&m, GTV, &prefs(SubtitleChoice::Embedded(0)));
        assert_eq!(p.burn, Some(0));
        assert!(matches!(
            p.video,
            Some(VideoAction::TranscodeH264 { height: 2160, .. })
        ));
        // Text tracks, no subtitles and image formats with no overlay keep the copy.
        for choice in [
            SubtitleChoice::Embedded(1),
            SubtitleChoice::Embedded(2),
            SubtitleChoice::Off,
        ] {
            let p = plan(&m, GTV, &prefs(choice));
            assert_eq!(p.burn, None);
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
            Some(VideoAction::TranscodeH264 {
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
    fn hevc_is_transcoded_on_old_chromecast() {
        let p = plan(
            &media(VideoCodec::Hevc, 8, 2160, AudioCodec::Aac),
            OLD,
            &Prefs::default(),
        );
        assert!(matches!(
            p.video,
            Some(VideoAction::TranscodeH264 {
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
        assert!(matches!(p.video, Some(VideoAction::TranscodeH264 { .. })));
    }
}
