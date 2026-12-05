//! Decode image subtitles (Blu-ray PGS, DVD VobSub) into bitmaps, so they
//! can be read as text (see `ocr.rs`).
//!
//! Each decoder takes the demuxer's samples in order and turns them into
//! display events: a bitmap shown from a time, or the screen cleared.
//! Only what OCR needs is kept: one grey "ink" value per pixel, how strongly
//! the pixel is glyph fill (bright, opaque) rather than outline or
//! background.

use std::collections::HashMap;

/// An 8-bit image, row-major. In [`Event::Show`], 0 is background and 255
/// is the brightest opaque colour of the subtitle.
#[derive(Debug, Clone, PartialEq)]
pub struct Bitmap {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<u8>,
}

impl Bitmap {
    fn new(width: usize, height: usize) -> Bitmap {
        Bitmap {
            width,
            height,
            pixels: vec![0; width * height],
        }
    }

    /// Smallest box holding every non-zero pixel, with `pad` pixels around.
    pub fn trimmed(&self, pad: usize) -> Option<Bitmap> {
        let (mut x0, mut y0, mut x1, mut y1) = (usize::MAX, usize::MAX, 0, 0);
        for y in 0..self.height {
            for x in 0..self.width {
                if self.pixels[y * self.width + x] > 24 {
                    x0 = x0.min(x);
                    y0 = y0.min(y);
                    x1 = x1.max(x);
                    y1 = y1.max(y);
                }
            }
        }
        if x0 == usize::MAX {
            return None;
        }
        let (w, h) = (x1 - x0 + 1 + 2 * pad, y1 - y0 + 1 + 2 * pad);
        let mut out = Bitmap::new(w, h);
        for y in y0..=y1 {
            let src = &self.pixels[y * self.width + x0..=y * self.width + x1];
            let at = (y - y0 + pad) * w + pad;
            out.pixels[at..at + src.len()].copy_from_slice(src);
        }
        Some(out)
    }

    /// Text for OCR: dark glyphs on white, scaled so a line of text is
    /// roughly 40-60 px tall (Tesseract reads best around there).
    pub fn for_ocr(&self, source_height: usize) -> Option<Bitmap> {
        let b = self.trimmed(4)?;
        // DVD subtitles live on a 480/576-line canvas, Blu-ray on 1080.
        let scale = if source_height < 720 { 2 } else { 1 };
        // Stretch so the brightest ink (the glyph fill; UHD discs use grey
        // to stay dim in HDR) becomes solid black.
        let max = b.pixels.iter().copied().max().unwrap_or(255).max(1) as u32;
        let mut out = Bitmap::new(b.width * scale, b.height * scale);
        for y in 0..out.height {
            for x in 0..out.width {
                let v = b.pixels[(y / scale) * b.width + x / scale] as u32;
                out.pixels[y * out.width + x] = 255 - (v * 255 / max) as u8;
            }
        }
        Some(out)
    }

    /// Binary PGM (what Tesseract reads from stdin).
    pub fn to_pgm(&self) -> Vec<u8> {
        let mut out = format!("P5\n{} {}\n255\n", self.width, self.height).into_bytes();
        out.extend_from_slice(&self.pixels);
        out
    }
}

/// What a subtitle sample does to the screen.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// Show `bitmap` from `time` (seconds, source-file time).
    Show { time: f64, bitmap: Bitmap, height: usize },
    /// Remove whatever is shown at `time`.
    Clear { time: f64 },
}

/// Ink of a palette entry: luma weighted by opacity, so bright opaque fill
/// is high and dark outlines and transparent background are low.
fn ink(y: u8, alpha: u8) -> u8 {
    ((y as u32 * alpha as u32) / 255) as u8
}

// ------------------------------------------------------------------ PGS

#[derive(Default)]
pub struct PgsDecoder {
    palettes: HashMap<u8, [u8; 256]>,
    /// Object id → (width, height, RLE data collected so far).
    objects: HashMap<u16, (usize, usize, Vec<u8>)>,
}

struct Placement {
    object: u16,
    x: usize,
    y: usize,
    crop: Option<(usize, usize, usize, usize)>,
}

impl PgsDecoder {
    /// One display set (as Matroska stores it: segments without the `PG`
    /// header; `.sup`-style headers are accepted too) shown at `pts`.
    pub fn decode(&mut self, data: &[u8], pts: f64) -> Option<Event> {
        let mut pos = 0;
        let mut screen = (0usize, 0usize);
        let mut palette_id = 0u8;
        let mut placements: Option<Vec<Placement>> = None;
        while pos + 3 <= data.len() {
            if data[pos..].starts_with(b"PG") {
                pos += 10;
                if pos + 3 > data.len() {
                    break;
                }
            }
            let kind = data[pos];
            let len = u16::from_be_bytes([data[pos + 1], data[pos + 2]]) as usize;
            let body = data.get(pos + 3..pos + 3 + len)?;
            pos += 3 + len;
            match kind {
                // Presentation composition: what to show where.
                0x16 if body.len() >= 11 => {
                    screen = (be16(body, 0) as usize, be16(body, 2) as usize);
                    palette_id = body[9];
                    let count = body[10] as usize;
                    let mut list = Vec::new();
                    let mut at = 11;
                    for _ in 0..count {
                        let Some(o) = body.get(at..at + 8) else { break };
                        let cropped = o[3] & 0x80 != 0;
                        let crop = if cropped {
                            body.get(at + 8..at + 16).map(|c| {
                                (
                                    be16(c, 0) as usize,
                                    be16(c, 2) as usize,
                                    be16(c, 4) as usize,
                                    be16(c, 6) as usize,
                                )
                            })
                        } else {
                            None
                        };
                        list.push(Placement {
                            object: be16(o, 0),
                            x: be16(o, 4) as usize,
                            y: be16(o, 6) as usize,
                            crop,
                        });
                        at += if cropped { 16 } else { 8 };
                    }
                    placements = Some(list);
                }
                // Palette definition.
                0x14 if body.len() >= 2 => {
                    let p = self.palettes.entry(body[0]).or_insert([0; 256]);
                    for e in body[2..].chunks_exact(5) {
                        p[e[0] as usize] = ink(e[1], e[4]);
                    }
                }
                // Object definition, possibly split over several segments.
                0x15 if body.len() >= 4 => {
                    let id = be16(body, 0);
                    let first = body[3] & 0x80 != 0;
                    if first && body.len() >= 11 {
                        let (w, h) = (be16(body, 7) as usize, be16(body, 9) as usize);
                        self.objects.insert(id, (w, h, body[11..].to_vec()));
                    } else if let Some(o) = self.objects.get_mut(&id) {
                        o.2.extend_from_slice(&body[4..]);
                    }
                }
                _ => {}
            }
        }

        let placements = placements?;
        if placements.is_empty() {
            return Some(Event::Clear { time: pts });
        }
        let palette = self.palettes.get(&palette_id).copied().unwrap_or([0; 256]);
        let (sw, sh) = screen;
        if sw == 0 || sh == 0 || sw > 8192 || sh > 8192 {
            return None;
        }
        let mut canvas = Bitmap::new(sw, sh);
        for p in &placements {
            let Some((w, h, rle)) = self.objects.get(&p.object) else {
                continue;
            };
            let indexes = pgs_rle(rle, *w, *h);
            let (cx, cy, cw, ch) = p.crop.unwrap_or((0, 0, *w, *h));
            for y in cy..(cy + ch).min(*h) {
                for x in cx..(cx + cw).min(*w) {
                    let (dx, dy) = (p.x + x - cx, p.y + y - cy);
                    if dx < sw && dy < sh {
                        canvas.pixels[dy * sw + dx] = palette[indexes[y * w + x] as usize];
                    }
                }
            }
        }
        Some(Event::Show {
            time: pts,
            bitmap: canvas,
            height: sh,
        })
    }
}

fn be16(b: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([b[at], b[at + 1]])
}

/// PGS run-length data → palette indexes, `w`×`h`.
fn pgs_rle(data: &[u8], w: usize, h: usize) -> Vec<u8> {
    let mut out = vec![0u8; w * h];
    let (mut x, mut y, mut i) = (0usize, 0usize, 0usize);
    let mut put = |x: &mut usize, y: usize, len: usize, c: u8| {
        for _ in 0..len {
            if *x < w && y < h {
                out[y * w + *x] = c;
            }
            *x += 1;
        }
    };
    while i < data.len() && y < h {
        let b = data[i];
        i += 1;
        if b != 0 {
            put(&mut x, y, 1, b);
            continue;
        }
        let Some(&f) = data.get(i) else { break };
        i += 1;
        if f == 0 {
            x = 0;
            y += 1;
            continue;
        }
        let mut len = (f & 0x3F) as usize;
        if f & 0x40 != 0 {
            len = (len << 8) | *data.get(i).unwrap_or(&0) as usize;
            i += 1;
        }
        let color = if f & 0x80 != 0 {
            let c = *data.get(i).unwrap_or(&0);
            i += 1;
            c
        } else {
            0
        };
        put(&mut x, y, len, color);
    }
    out
}

// --------------------------------------------------------------- VobSub

/// DVD subpictures. The 16-colour CLUT comes from the stream's
/// `dvd-spu-clut-change` event (Matroska's `.idx` palette) when the demuxer
/// sends one; without it, colours 1-3 are guessed from their opacity.
#[derive(Default)]
pub struct VobSubDecoder {
    /// Luma of the 16 CLUT entries.
    clut: Option<[u8; 16]>,
    /// Canvas height (480 or 576), for scaling.
    pub canvas_height: usize,
}

impl VobSubDecoder {
    /// A decoder for subpictures on a `canvas_height`-line picture.
    pub fn new(canvas_height: usize) -> Self {
        VobSubDecoder {
            clut: None,
            canvas_height,
        }
    }

    /// Set the CLUT from `dvd-spu-clut-change` values (0x00YYCrCb each).
    pub fn set_clut(&mut self, entries: &[u32]) {
        let mut c = [0u8; 16];
        for (i, e) in entries.iter().take(16).enumerate() {
            c[i] = ((e >> 16) & 0xFF) as u8;
        }
        self.clut = Some(c);
    }

    /// One subpicture packet at `pts`: a show event (and a clear, when the
    /// packet says when it ends).
    pub fn decode(&mut self, data: &[u8], pts: f64) -> Vec<Event> {
        let mut out = Vec::new();
        if data.len() < 4 {
            return out;
        }
        let ctrl = be16(data, 2) as usize;
        let (mut start, mut stop) = (None, None);
        let (mut colors, mut alphas) = ([0u8; 4], [0u8; 4]);
        let mut area = None;
        let mut offsets = None;
        let mut seq = ctrl;
        // Control sequences: date, next sequence, then commands.
        for _ in 0..16 {
            let Some(hdr) = data.get(seq..seq + 4) else { break };
            let date = be16(hdr, 0) as f64 * 1024.0 / 90_000.0;
            let next = be16(hdr, 2) as usize;
            let mut i = seq + 4;
            while let Some(&cmd) = data.get(i) {
                i += 1;
                match cmd {
                    0x00 | 0x01 => start = Some(date),
                    0x02 => stop = Some(date),
                    0x03 => {
                        let Some(b) = data.get(i..i + 2) else { break };
                        colors = [b[0] >> 4, b[0] & 0xF, b[1] >> 4, b[1] & 0xF];
                        i += 2;
                    }
                    0x04 => {
                        let Some(b) = data.get(i..i + 2) else { break };
                        alphas = [b[0] >> 4, b[0] & 0xF, b[1] >> 4, b[1] & 0xF];
                        i += 2;
                    }
                    0x05 => {
                        let Some(b) = data.get(i..i + 6) else { break };
                        let x1 = ((b[0] as usize) << 4) | (b[1] as usize >> 4);
                        let x2 = ((b[1] as usize & 0xF) << 8) | b[2] as usize;
                        let y1 = ((b[3] as usize) << 4) | (b[4] as usize >> 4);
                        let y2 = ((b[4] as usize & 0xF) << 8) | b[5] as usize;
                        area = Some((x1, x2, y1, y2));
                        i += 6;
                    }
                    0x06 => {
                        let Some(b) = data.get(i..i + 4) else { break };
                        offsets = Some((be16(b, 0) as usize, be16(b, 2) as usize));
                        i += 4;
                    }
                    _ => break, // 0xFF ends the sequence
                }
            }
            if next == seq || next >= data.len() {
                break;
            }
            seq = next;
        }

        let (Some((x1, x2, y1, y2)), Some((top, bottom))) = (area, offsets) else {
            return out;
        };
        if x2 < x1 || y2 < y1 || x2 - x1 > 4096 || y2 - y1 > 4096 {
            return out;
        }
        let (w, h) = (x2 - x1 + 1, y2 - y1 + 1);
        // Ink of the 4 colour slots (the spec lists them in reverse order).
        let mut slot_ink = [0u8; 4];
        for s in 0..4 {
            let (c, a) = (colors[3 - s], alphas[3 - s]);
            let alpha = a * 17;
            let luma = match &self.clut {
                Some(clut) => clut[c as usize],
                // Usual DVD authoring: slot 1 is the text, 2-3 the outline.
                None => [0, 235, 16, 128][s],
            };
            slot_ink[s] = ink(luma, alpha);
        }
        let mut bm = Bitmap::new(w, h);
        for (field, offset) in [(0, top), (1, bottom)] {
            let mut r = Nibbles { data, pos: offset * 2 };
            let mut y = field;
            while y < h {
                let mut x = 0;
                while x < w {
                    let Some(v) = r.code() else { break };
                    let (len, c) = ((v >> 2) as usize, (v & 3) as usize);
                    let len = if len == 0 { w - x } else { len.min(w - x) };
                    for p in &mut bm.pixels[y * w + x..y * w + x + len] {
                        *p = slot_ink[c];
                    }
                    x += len;
                }
                r.align();
                y += 2;
                if r.pos / 2 >= data.len() {
                    break;
                }
            }
        }
        let canvas = if self.canvas_height > 0 { self.canvas_height } else { 576 };
        out.push(Event::Show {
            time: pts + start.unwrap_or(0.0),
            bitmap: bm,
            height: canvas,
        });
        if let Some(stop) = stop {
            out.push(Event::Clear { time: pts + stop });
        }
        out
    }
}

struct Nibbles<'a> {
    data: &'a [u8],
    /// Position in nibbles.
    pos: usize,
}

impl Nibbles<'_> {
    fn next(&mut self) -> Option<u16> {
        let b = *self.data.get(self.pos / 2)?;
        let n = if self.pos % 2 == 0 { b >> 4 } else { b & 0xF };
        self.pos += 1;
        Some(n as u16)
    }

    /// One run-length code (1-4 nibbles).
    fn code(&mut self) -> Option<u16> {
        let mut v = self.next()?;
        if v < 0x4 {
            v = (v << 4) | self.next()?;
            if v < 0x10 {
                v = (v << 4) | self.next()?;
                if v < 0x40 {
                    v = (v << 4) | self.next()?;
                }
            }
        }
        Some(v)
    }

    fn align(&mut self) {
        self.pos += self.pos % 2;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A display set showing one 4×2 object at (10, 20) on a 64×48 screen.
    fn pgs_show() -> Vec<u8> {
        let mut d = Vec::new();
        let seg = |d: &mut Vec<u8>, kind: u8, body: &[u8]| {
            d.push(kind);
            d.extend_from_slice(&(body.len() as u16).to_be_bytes());
            d.extend_from_slice(body);
        };
        // PCS: 64×48, fps, comp 1, state, palette update 0, palette 0, 1 object.
        let mut pcs = vec![0, 64, 0, 48, 0x10, 0, 1, 0x80, 0, 0, 1];
        pcs.extend_from_slice(&[0, 7, 0, 0, 0, 10, 0, 20]);
        seg(&mut d, 0x16, &pcs);
        // PDS: palette 0; entry 1 = white opaque, entry 2 = black opaque.
        seg(&mut d, 0x14, &[0, 0, 1, 235, 128, 128, 255, 2, 16, 128, 128, 255]);
        // ODS: object 7, first and last, 4×2:
        // row 0: [1,1,2,0]: 1, 1, 2, then 00 0x01 (1 px of colour 0), EOL
        // row 1: 00 0x84 0x01 (4 px of colour 1), EOL
        let rle = [1, 1, 2, 0, 0x01, 0, 0, 0, 0x84, 0x01, 0, 0];
        let mut ods = vec![0, 7, 0, 0xC0];
        let len = (rle.len() + 4) as u32;
        ods.extend_from_slice(&len.to_be_bytes()[1..]);
        ods.extend_from_slice(&[0, 4, 0, 2]);
        ods.extend_from_slice(&rle);
        seg(&mut d, 0x15, &ods);
        seg(&mut d, 0x80, &[]);
        d
    }

    #[test]
    fn pgs_show_and_clear() {
        let mut dec = PgsDecoder::default();
        let Some(Event::Show { time, bitmap, .. }) = dec.decode(&pgs_show(), 34.0) else {
            panic!("expected a show event");
        };
        assert_eq!(time, 34.0);
        let px = |x: usize, y: usize| bitmap.pixels[y * 64 + x];
        assert_eq!((px(10, 20), px(11, 20), px(12, 20), px(13, 20)), (235, 235, 16, 0));
        assert_eq!((px(10, 21), px(13, 21), px(9, 21)), (235, 235, 0));
        let t = bitmap.trimmed(0).unwrap();
        assert_eq!((t.width, t.height), (4, 2));

        // A composition with no objects clears the screen.
        let clear = [0x16, 0, 11, 0, 64, 0, 48, 0x10, 0, 2, 0, 0, 0, 0, 0x80, 0, 0];
        assert_eq!(dec.decode(&clear, 36.8), Some(Event::Clear { time: 36.8 }));
    }

    #[test]
    fn vobsub_packet() {
        // 4×2 area; both fields: one run of 4 pixels of colour slot 1.
        // Code for len 4, colour 1 = (4<<2)|1 = 0x11 → 2 nibbles "11";
        // with 3 lines... each field line: 0x11 (byte aligned).
        let mut d = vec![0, 0, 0, 0];
        let top = d.len();
        d.push(0x11);
        let bottom = d.len();
        d.push(0x11);
        let ctrl = d.len();
        d[2..4].copy_from_slice(&(ctrl as u16).to_be_bytes());
        // date 0, next = self (last), start, colours, alpha, area, offsets, end
        d.extend_from_slice(&(0u16).to_be_bytes());
        d.extend_from_slice(&(ctrl as u16).to_be_bytes());
        d.push(0x01);
        d.extend_from_slice(&[0x03, 0x0F, 0x10]); // slot colours (unused without CLUT)
        d.extend_from_slice(&[0x04, 0x0F, 0xF0]); // alpha: slot 1 opaque, others clear
        d.extend_from_slice(&[0x05, 0x00, 0x00, 0x03, 0x00, 0x00, 0x01]);
        d.push(0x06);
        d.extend_from_slice(&(top as u16).to_be_bytes());
        d.extend_from_slice(&(bottom as u16).to_be_bytes());
        d.push(0xFF);
        let len = d.len() as u16;
        d[0..2].copy_from_slice(&len.to_be_bytes());

        let mut dec = VobSubDecoder::default();
        let ev = dec.decode(&d, 10.0);
        let Some(Event::Show { time, bitmap, .. }) = ev.first() else {
            panic!("no show event: {ev:?}");
        };
        assert_eq!(*time, 10.0);
        assert_eq!((bitmap.width, bitmap.height), (4, 2));
        assert!(bitmap.pixels.iter().all(|&p| p == 235), "{:?}", bitmap.pixels);
    }

    #[test]
    fn ocr_image_is_dark_on_white() {
        let mut b = Bitmap::new(8, 4);
        b.pixels[1 * 8 + 2] = 255;
        let o = b.for_ocr(1080).unwrap();
        assert_eq!((o.width, o.height), (9, 9));
        assert_eq!(o.pixels[4 * 9 + 4], 0);
        assert_eq!(o.pixels[0], 255);
        assert!(o.to_pgm().starts_with(b"P5\n9 9\n255\n"));
    }
}

#[cfg(test)]
mod real_data {
    use super::*;

    /// `FILM_CAST_SUP=file.sup cargo test sup_file -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn sup_file() {
        let data = std::fs::read(std::env::var("FILM_CAST_SUP").unwrap()).unwrap();
        // Split the .sup into display sets at END segments.
        let mut dec = PgsDecoder::default();
        let (mut pos, mut set_start) = (0, 0);
        while pos + 13 <= data.len() {
            let pts = u32::from_be_bytes(data[pos + 2..pos + 6].try_into().unwrap()) as f64 / 90_000.0;
            let len = u16::from_be_bytes([data[pos + 11], data[pos + 12]]) as usize;
            let kind = data[pos + 10];
            pos += 13 + len;
            if kind == 0x80 {
                let ev = dec.decode(&data[set_start..pos], pts);
                match ev {
                    Some(Event::Show { time, bitmap, .. }) => {
                        let t = bitmap.trimmed(0);
                        println!("{time:.3} show {:?}", t.map(|t| (t.width, t.height)));
                    }
                    other => println!("{pts:.3} {other:?}"),
                }
                set_start = pos;
            }
        }
    }
}
