//! Surround to stereo at the loudness of the original.
//!
//! GStreamer's `audioconvert` scales its default downmix so that every
//! channel at full scale at once still fits: for 7.1 that is a sum of about
//! 3.5, so a film comes out ~11 dB quieter than its own surround track (and
//! than any player's or receiver's downmix). Here the usual coefficients are
//! used instead (centre and surrounds at -3 dB, LFE left out, as ffmpeg and
//! AV receivers do), and a limiter catches the rare peaks that then go over
//! full scale.

use std::sync::Mutex;

use anyhow::Result;
use gstreamer as gst;
use gstreamer::prelude::*;

/// -3 dB.
const HALF_POWER: f32 = std::f32::consts::FRAC_1_SQRT_2;

/// (left, right) share of a channel at `position` (a `GstAudioChannelPosition`
/// value, which is also its bit in `channel-mask`).
fn share(position: u32) -> (f32, f32) {
    match position {
        0 | 6 | 24 => (1.0, 0.0),                        // front left, left of centre, wide left
        1 | 7 | 25 => (0.0, 1.0),                        // front right, right of centre, wide right
        2 => (HALF_POWER, HALF_POWER),                   // centre: the dialogue
        3 | 9 => (0.0, 0.0),                             // LFE: left out, as ffmpeg does
        4 | 10 | 12 | 16 | 18 | 22 | 26 => (HALF_POWER, 0.0), // rear, side, top, bottom, surround left
        5 | 11 | 13 | 17 | 19 | 23 | 27 => (0.0, HALF_POWER), // and right
        _ => (0.5, 0.5),                                 // rear, top and bottom centre
    }
}

/// The 2 × n mix matrix for input channels in `channel-mask` order, or
/// `None` when the layout is not a known surround one (leave it to
/// `audioconvert`).
pub(crate) fn stereo_matrix(channels: u32, mask: u64) -> Option<[Vec<f32>; 2]> {
    if channels <= 2 || mask.count_ones() != channels {
        return None;
    }
    let (mut left, mut right) = (Vec::new(), Vec::new());
    for position in (0..64).filter(|b| mask & (1 << b) != 0) {
        let (l, r) = share(position);
        left.push(l);
        right.push(r);
    }
    Some([left, right])
}

/// Elements that turn decoded audio of any layout into 48 kHz stereo F32 at
/// the original loudness: `audioconvert` with the matrix above (set from the
/// caps that arrive), a limiter, then `audioresample`.
pub(crate) fn stereo_chain(make: impl Fn(&str) -> Result<gst::Element>) -> Result<Vec<gst::Element>> {
    let convert = make("audioconvert")?;
    let sinkpad = convert.static_pad("sink").expect("audioconvert has a sink pad");
    let weak = convert.downgrade();
    let last = Mutex::new(None::<(u32, u64)>);
    sinkpad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
        let Some(gst::PadProbeData::Event(ev)) = &info.data else {
            return gst::PadProbeReturn::Ok;
        };
        let gst::EventView::Caps(c) = ev.view() else {
            return gst::PadProbeReturn::Ok;
        };
        let Some(s) = c.caps().structure(0) else {
            return gst::PadProbeReturn::Ok;
        };
        let channels = s.get::<i32>("channels").unwrap_or(0).max(0) as u32;
        let mask = s.get::<gst::Bitmask>("channel-mask").map(|m| m.0).unwrap_or(0);
        let mut last = last.lock().unwrap();
        if *last == Some((channels, mask)) {
            return gst::PadProbeReturn::Ok;
        }
        *last = Some((channels, mask));
        if let (Some(convert), Some(m)) = (weak.upgrade(), stereo_matrix(channels, mask)) {
            tracing::info!("mixing {channels} channels down to stereo at full loudness");
            let rows: Vec<gst::glib::SendValue> = m
                .iter()
                .map(|row| gst::Array::new(row.iter().copied()).to_send_value())
                .collect();
            convert.set_property("mix-matrix", gst::Array::from_values(rows));
        }
        gst::PadProbeReturn::Ok
    });

    let stereo = make("capsfilter")?;
    stereo.set_property(
        "caps",
        gst::Caps::builder("audio/x-raw")
            .field("format", "F32LE")
            .field("layout", "interleaved")
            .field("channels", 2)
            .build(),
    );
    let limiter = Mutex::new(Limiter::default());
    stereo
        .static_pad("src")
        .expect("capsfilter has a src pad")
        .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if let Some(buf) = info.buffer_mut() {
                let buf = buf.make_mut();
                if let Ok(mut map) = buf.map_writable() {
                    let samples: &mut [f32] = bytemuck_f32(map.as_mut_slice());
                    limiter.lock().unwrap().process(samples);
                }
            }
            gst::PadProbeReturn::Ok
        });
    Ok(vec![convert, stereo, make("audioresample")?, make("audioconvert")?])
}

/// `&mut [u8]` of F32LE samples as `&mut [f32]` (the buffer is aligned for
/// it; a stray tail byte is left alone).
fn bytemuck_f32(bytes: &mut [u8]) -> &mut [f32] {
    let (head, body, _) = unsafe { bytes.align_to_mut::<f32>() };
    if head.is_empty() { body } else { &mut [] }
}

/// Keeps stereo samples under full scale: the gain drops at once to what
/// the loudest sample needs and comes back over ~0.2 s. Peaks that went
/// over are rare (the downmix of loud moments in several channels at once),
/// so the rest of the film is untouched.
pub(crate) struct Limiter {
    gain: f32,
}

impl Default for Limiter {
    fn default() -> Self {
        Limiter { gain: 1.0 }
    }
}

/// Highest sample level let through.
const CEILING: f32 = 0.97;
/// Per stereo frame at 48 kHz: back to full gain in ~0.2 s.
const RELEASE: f32 = 1.0 / (0.2 * 48_000.0);

impl Limiter {
    pub(crate) fn process(&mut self, frames: &mut [f32]) {
        for f in frames.chunks_exact_mut(2) {
            let peak = f[0].abs().max(f[1].abs());
            let needed = if peak * self.gain > CEILING { CEILING / peak } else { 1.0 };
            self.gain = if needed < self.gain {
                needed
            } else {
                (self.gain + RELEASE).min(1.0)
            };
            f[0] *= self.gain;
            f[1] *= self.gain;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matrix_for_7_1() {
        // FL FR FC LFE RL RR SL SR
        let mask = (1 << 0) | (1 << 1) | (1 << 2) | (1 << 3) | (1 << 4) | (1 << 5) | (1 << 10) | (1 << 11);
        let [l, r] = stereo_matrix(8, mask).unwrap();
        let h = HALF_POWER;
        assert_eq!(l, vec![1.0, 0.0, h, 0.0, h, 0.0, h, 0.0]);
        assert_eq!(r, vec![0.0, 1.0, h, 0.0, 0.0, h, 0.0, h]);
    }

    #[test]
    fn no_matrix_for_stereo_or_unknown_layouts() {
        assert!(stereo_matrix(2, 0b11).is_none());
        assert!(stereo_matrix(6, 0).is_none());
    }

    #[test]
    fn limiter_keeps_quiet_audio_and_caps_peaks() {
        let mut l = Limiter::default();
        let mut quiet = vec![0.3f32; 2000];
        l.process(&mut quiet);
        assert!(quiet.iter().all(|s| (*s - 0.3).abs() < 1e-6));
        let mut loud = vec![0.3f32, -0.3, 2.5, -1.8, 0.3, 0.3];
        l.process(&mut loud);
        assert!(loud.iter().all(|s| s.abs() <= CEILING + 1e-6));
        assert!((loud[0] - 0.3).abs() < 1e-6, "before the peak nothing changes");
    }
}
