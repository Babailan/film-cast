//! One frame of a video as a small image for the library cards.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use gstreamer as gst;
use gstreamer::prelude::*;

/// Decode the frame about 10% into `path`, scaled to `width` pixels wide,
/// and return it as a `data:image/bmp;base64,…` URL. Blocking.
pub fn grab(path: &Path, duration: Option<f64>, width: u32) -> Result<String> {
    gst::init()?;
    let uri = gst::glib::filename_to_uri(path, None).context("file path")?;
    let playbin = gst::ElementFactory::make("playbin")
        .property("uri", uri.as_str())
        .build()?;
    // Video only (GST_PLAY_FLAG_VIDEO); decoded into system memory so
    // convert-sample can read it even when a GPU decoder is picked.
    playbin.set_property_from_str("flags", "video");
    let sink = gst::parse::bin_from_description(
        "capsfilter caps=video/x-raw ! fakesink sync=false",
        true,
    )?;
    playbin.set_property("video-sink", &sink);
    playbin.set_property("audio-sink", gst::ElementFactory::make("fakesink").build()?);

    let result = (|| {
        playbin.set_state(gst::State::Paused)?;
        wait_preroll(&playbin)?;
        if let Some(d) = duration.filter(|d| *d > 30.0) {
            let at = gst::ClockTime::from_seconds_f64((d * 0.1).min(600.0));
            playbin.seek_simple(gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT, at)?;
            wait_preroll(&playbin)?;
        }
        let caps = gst::Caps::builder("video/x-raw")
            .field("format", "BGR")
            .field("width", width as i32)
            .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
            .build();
        let sample = playbin
            .emit_by_name::<Option<gst::Sample>>("convert-sample", &[&caps])
            .ok_or_else(|| anyhow!("no frame decoded"))?;
        to_bmp_url(&sample)
    })();
    let _ = playbin.set_state(gst::State::Null);
    result
}

fn wait_preroll(pipeline: &gst::Element) -> Result<()> {
    let bus = pipeline.bus().context("no bus")?;
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let left = deadline
            .checked_duration_since(std::time::Instant::now())
            .ok_or_else(|| anyhow!("timed out reading a frame"))?;
        let Some(msg) = bus.timed_pop_filtered(
            gst::ClockTime::from_nseconds(left.as_nanos() as u64),
            &[gst::MessageType::AsyncDone, gst::MessageType::Error],
        ) else {
            bail!("timed out reading a frame");
        };
        match msg.view() {
            gst::MessageView::AsyncDone(_) => return Ok(()),
            gst::MessageView::Error(e) => bail!("{}", e.error()),
            _ => {}
        }
    }
}

/// BGR sample → 24-bit BMP data URL. GStreamer pads BGR rows to 4 bytes,
/// exactly like BMP, so rows copy over as they are (bottom-up).
fn to_bmp_url(sample: &gst::Sample) -> Result<String> {
    let s = sample
        .caps()
        .and_then(|c| c.structure(0).map(|s| s.to_owned()))
        .context("frame has no caps")?;
    let w = s.get::<i32>("width")? as usize;
    let h = s.get::<i32>("height")? as usize;
    let buffer = sample.buffer().context("frame has no data")?;
    let map = buffer.map_readable()?;
    let stride = (w * 3 + 3) & !3;
    if map.len() < stride * h {
        bail!("frame is {} bytes, expected {}", map.len(), stride * h);
    }

    let pixels = stride * h;
    let mut bmp = Vec::with_capacity(54 + pixels);
    let u32le = |v: usize| (v as u32).to_le_bytes();
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&u32le(54 + pixels));
    bmp.extend_from_slice(&[0; 4]);
    bmp.extend_from_slice(&u32le(54));
    bmp.extend_from_slice(&u32le(40));
    bmp.extend_from_slice(&u32le(w));
    bmp.extend_from_slice(&u32le(h));
    bmp.extend_from_slice(&1u16.to_le_bytes());
    bmp.extend_from_slice(&24u16.to_le_bytes());
    bmp.extend_from_slice(&[0; 4]);
    bmp.extend_from_slice(&u32le(pixels));
    bmp.extend_from_slice(&[0; 16]);
    for row in (0..h).rev() {
        bmp.extend_from_slice(&map[row * stride..(row + 1) * stride]);
    }
    Ok(format!("data:image/bmp;base64,{}", base64(&bmp)))
}

fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if c.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn base64_matches_rfc4648() {
        assert_eq!(super::base64(b""), "");
        assert_eq!(super::base64(b"f"), "Zg==");
        assert_eq!(super::base64(b"fo"), "Zm8=");
        assert_eq!(super::base64(b"foobar"), "Zm9vYmFy");
    }
}
