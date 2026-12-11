//! Where a file's video keyframes are, from its own index: Matroska `Cues`
//! or the MP4 sample tables. Read without going through the file, so the
//! VOD playlist can list segments that start exactly at keyframes (see
//! `vod::Grid`): players that line segments up by the playlist (Shaka, the
//! Cast receiver's HLS player) then put the picture where it belongs.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// Presentation times of the first video track's keyframes, seconds,
/// ascending; `None` when the file has no usable index.
pub fn video_keyframes(path: &Path) -> Option<Vec<f64>> {
    let mut f = File::open(path).ok()?;
    let mut magic = [0u8; 8];
    f.read_exact(&mut magic).ok()?;
    let mut keys = if magic[..4] == [0x1A, 0x45, 0xDF, 0xA3] {
        matroska(&mut f)?
    } else if &magic[4..8] == b"ftyp" {
        mp4(&mut f)?
    } else {
        return None;
    };
    keys.sort_by(f64::total_cmp);
    keys.dedup_by(|a, b| (*a - *b).abs() < 1e-6);
    (keys.len() >= 2).then_some(keys)
}

// ---------------------------------------------------------------- Matroska

const SEGMENT: u32 = 0x1853_8067;
const SEEK_HEAD: u32 = 0x114D_9B74;
const SEEK: u32 = 0x4DBB;
const SEEK_ID: u32 = 0x53AB;
const SEEK_POSITION: u32 = 0x53AC;
const INFO: u32 = 0x1549_A966;
const TIMESTAMP_SCALE: u32 = 0x2AD7B1;
const TRACKS: u32 = 0x1654_AE6B;
const TRACK_ENTRY: u32 = 0xAE;
const TRACK_NUMBER: u32 = 0xD7;
const TRACK_TYPE: u32 = 0x83;
const CUES: u32 = 0x1C53_BB6B;
const CUE_POINT: u32 = 0xBB;
const CUE_TIME: u32 = 0xB3;
const CUE_TRACK_POSITIONS: u32 = 0xB7;
const CUE_TRACK: u32 = 0xF7;
const CLUSTER: u32 = 0x1F43_B675;

/// Largest index element read into memory (Cues of a long film are well
/// under 1 MB).
const MAX_ELEMENT: u64 = 64 << 20;

/// An EBML variable-length number at the start of `b`: (value, length). IDs
/// keep their marker bit, sizes don't (`None` value: unknown size).
fn vint(b: &[u8], keep_marker: bool) -> Option<(Option<u64>, usize)> {
    let first = *b.first()?;
    let len = first.leading_zeros() as usize + 1;
    if len > 8 || b.len() < len {
        return None;
    }
    let mut v = if keep_marker { first as u64 } else { (first as u64) & (0xFF >> len) };
    for x in &b[1..len] {
        v = (v << 8) | *x as u64;
    }
    let all_ones = !keep_marker && v == (1u64 << (7 * len)) - 1;
    Some(((!all_ones).then_some(v), len))
}

/// Element header at the file position: (id, data size, header length).
fn header(f: &mut File, at: u64) -> Option<(u32, Option<u64>, u64)> {
    let mut b = [0u8; 12];
    f.seek(SeekFrom::Start(at)).ok()?;
    let n = f.read(&mut b).ok()?;
    let (id, il) = vint(&b[..n], true)?;
    let (size, sl) = vint(&b[il..n], false)?;
    Some((id? as u32, size, (il + sl) as u64))
}

/// Children of an element body: (id, body).
fn children(mut b: &[u8]) -> Vec<(u32, &[u8])> {
    let mut out = Vec::new();
    while let Some((Some(id), il)) = vint(b, true) {
        let Some((Some(size), sl)) = vint(&b[il..], false) else { break };
        let start = il + sl;
        let Some(body) = b.get(start..start + size as usize) else { break };
        out.push((id as u32, body));
        b = &b[start + size as usize..];
    }
    out
}

fn uint(b: &[u8]) -> u64 {
    b.iter().take(8).fold(0, |v, x| (v << 8) | *x as u64)
}

fn read_body(f: &mut File, at: u64, size: u64) -> Option<Vec<u8>> {
    if size > MAX_ELEMENT {
        return None;
    }
    let mut body = vec![0u8; size as usize];
    f.seek(SeekFrom::Start(at)).ok()?;
    f.read_exact(&mut body).ok()?;
    Some(body)
}

fn matroska(f: &mut File) -> Option<Vec<f64>> {
    let file_len = f.metadata().ok()?.len();
    // EBML header, then the Segment.
    let (_, Some(ebml_size), hl) = header(f, 0)? else { return None };
    let seg_at = hl + ebml_size;
    let (id, seg_size, hl) = header(f, seg_at)?;
    if id != SEGMENT {
        return None;
    }
    let data = seg_at + hl;
    let seg_end = seg_size.map_or(file_len, |s| (data + s).min(file_len));

    let mut scale = 1_000_000u64;
    let mut video_track = None;
    let mut cues: Option<Vec<u8>> = None;
    let mut seek_to: Vec<(u32, u64)> = Vec::new();
    let mut read = |f: &mut File, id: u32, at: u64, size: u64, seek_to: &mut Vec<(u32, u64)>| {
        let Some(body) = read_body(f, at, size) else { return };
        match id {
            SEEK_HEAD => {
                for (_, seek) in children(&body).into_iter().filter(|c| c.0 == SEEK) {
                    let kids = children(seek);
                    let target = kids.iter().find(|c| c.0 == SEEK_ID).map(|c| uint(c.1) as u32);
                    let pos = kids.iter().find(|c| c.0 == SEEK_POSITION).map(|c| uint(c.1));
                    if let (Some(t), Some(p)) = (target, pos) {
                        seek_to.push((t, data + p));
                    }
                }
            }
            INFO => {
                if let Some(s) = children(&body).iter().find(|c| c.0 == TIMESTAMP_SCALE) {
                    scale = uint(s.1).max(1);
                }
            }
            TRACKS => {
                for (_, entry) in children(&body).into_iter().filter(|c| c.0 == TRACK_ENTRY) {
                    let kids = children(entry);
                    let kind = kids.iter().find(|c| c.0 == TRACK_TYPE).map(|c| uint(c.1));
                    let number = kids.iter().find(|c| c.0 == TRACK_NUMBER).map(|c| uint(c.1));
                    if kind == Some(1) && video_track.is_none() {
                        video_track = number;
                    }
                }
            }
            CUES => cues = Some(body),
            _ => {}
        }
    };

    // The elements before the first cluster, then what the SeekHead points
    // at (Cues usually sit at the end).
    let mut seen = Vec::new();
    let mut at = data;
    while at < seg_end {
        let Some((id, Some(size), hl)) = header(f, at) else { break };
        if id == CLUSTER {
            break;
        }
        if matches!(id, SEEK_HEAD | INFO | TRACKS | CUES) {
            read(f, id, at + hl, size, &mut seek_to);
            seen.push(at);
        }
        at += hl + size;
    }
    let mut i = 0;
    while i < seek_to.len() {
        let (id, pos) = seek_to[i];
        i += 1;
        if seen.contains(&pos) || !matches!(id, SEEK_HEAD | INFO | TRACKS | CUES) {
            continue;
        }
        seen.push(pos);
        if let Some((found, Some(size), hl)) = header(f, pos)
            && found == id
        {
            read(f, id, pos + hl, size, &mut seek_to);
        }
    }

    let track = video_track?;
    let cues = cues?;
    let keys = children(&cues)
        .into_iter()
        .filter(|c| c.0 == CUE_POINT)
        .filter_map(|(_, point)| {
            let kids = children(point);
            let time = kids.iter().find(|c| c.0 == CUE_TIME).map(|c| uint(c.1))?;
            kids.iter()
                .filter(|c| c.0 == CUE_TRACK_POSITIONS)
                .any(|c| children(c.1).iter().any(|t| t.0 == CUE_TRACK && uint(t.1) == track))
                .then(|| time as f64 * scale as f64 / 1e9)
        })
        .collect();
    Some(keys)
}

// --------------------------------------------------------------------- MP4

/// Body of the first box of type `kind` among the boxes in `b`.
fn mp4_box<'a>(b: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    mp4_boxes(b).into_iter().find(|x| &x.0 == kind).map(|x| x.1)
}

fn mp4_boxes(mut b: &[u8]) -> Vec<([u8; 4], &[u8])> {
    let mut out = Vec::new();
    while b.len() >= 8 {
        let size = u32::from_be_bytes(b[0..4].try_into().unwrap()) as u64;
        let kind: [u8; 4] = b[4..8].try_into().unwrap();
        let (hl, size) = match size {
            1 if b.len() >= 16 => (16, u64::from_be_bytes(b[8..16].try_into().unwrap())),
            0 => (8, b.len() as u64),
            s => (8, s),
        };
        if size < hl || size as usize > b.len() {
            break;
        }
        out.push((kind, &b[hl as usize..size as usize]));
        b = &b[size as usize..];
    }
    out
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn be64(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

fn mp4(f: &mut File) -> Option<Vec<f64>> {
    // Find `moov` among the top-level boxes without reading `mdat`.
    let len = f.metadata().ok()?.len();
    let mut at = 0u64;
    let moov = loop {
        if at + 8 > len {
            return None;
        }
        let mut h = [0u8; 16];
        f.seek(SeekFrom::Start(at)).ok()?;
        f.read_exact(&mut h[..8]).ok()?;
        let mut size = u32::from_be_bytes(h[0..4].try_into().unwrap()) as u64;
        let mut hl = 8;
        if size == 1 {
            f.read_exact(&mut h[8..16]).ok()?;
            size = u64::from_be_bytes(h[8..16].try_into().unwrap());
            hl = 16;
        } else if size == 0 {
            size = len - at;
        }
        if size < hl {
            return None;
        }
        if &h[4..8] == b"moov" {
            break read_body(f, at + hl, size - hl)?;
        }
        at += size;
    };
    for (kind, trak) in mp4_boxes(&moov) {
        if &kind != b"trak" {
            continue;
        }
        let mdia = mp4_box(trak, b"mdia")?;
        if mp4_box(mdia, b"hdlr").and_then(|h| h.get(8..12)) != Some(b"vide") {
            continue;
        }
        return mp4_track_keys(trak, mdia);
    }
    None
}

fn mp4_track_keys(trak: &[u8], mdia: &[u8]) -> Option<Vec<f64>> {
    let mdhd = mp4_box(mdia, b"mdhd")?;
    let timescale = if mdhd.first() == Some(&1) { be32(mdhd, 20)? } else { be32(mdhd, 12)? } as f64;
    let stbl = mp4_box(mp4_box(mdia, b"minf")?, b"stbl")?;
    // No sync table: every sample is a keyframe (or the file is fragmented).
    let stss = mp4_box(stbl, b"stss")?;
    let stts = mp4_box(stbl, b"stts")?;

    // Decode time of each sample.
    let mut dts = Vec::new();
    let mut t = 0u64;
    for i in 0..be32(stts, 4)? as usize {
        let (count, delta) = (be32(stts, 8 + i * 8)?, be32(stts, 12 + i * 8)?);
        for _ in 0..count {
            dts.push(t);
            t += delta as u64;
        }
    }
    // Composition offsets.
    let mut cts = vec![0i64; dts.len()];
    if let Some(ctts) = mp4_box(stbl, b"ctts") {
        let signed = ctts.first() == Some(&1);
        let mut n = 0;
        for i in 0..be32(ctts, 4)? as usize {
            let count = be32(ctts, 8 + i * 8)?;
            let raw = be32(ctts, 12 + i * 8)?;
            let off = if signed { raw as i32 as i64 } else { raw as i64 };
            for _ in 0..count {
                if let Some(c) = cts.get_mut(n) {
                    *c = off;
                }
                n += 1;
            }
        }
    }
    // The edit list's start (what demuxers subtract from every time).
    let mut shift = 0i64;
    if let Some(elst) = mp4_box(trak, b"edts").and_then(|e| mp4_box(e, b"elst")) {
        let v1 = elst.first() == Some(&1);
        let entry = if v1 { 16 } else { 8 };
        for i in 0..be32(elst, 4)? as usize {
            let at = 8 + i * entry;
            let media_time = if v1 { be64(elst, at + 8)? as i64 } else { be32(elst, at + 4)? as i32 as i64 };
            if media_time >= 0 {
                shift = media_time;
                break;
            }
        }
    }
    let keys = (0..be32(stss, 4)? as usize)
        .filter_map(|i| {
            let n = be32(stss, 8 + i * 4)? as usize;
            let s = n.checked_sub(1)?;
            let pts = *dts.get(s)? as i64 + cts.get(s).copied().unwrap_or(0) - shift;
            Some(pts as f64 / timescale)
        })
        .collect();
    Some(keys)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ebml_numbers() {
        assert_eq!(vint(&[0x81], false), Some((Some(1), 1)));
        assert_eq!(vint(&[0x40, 0x02], false), Some((Some(2), 2)));
        assert_eq!(vint(&[0xFF], false), Some((None, 1)), "unknown size");
        assert_eq!(vint(&[0x1A, 0x45, 0xDF, 0xA3], true), Some((Some(0x1A45_DFA3), 4)));
    }

    /// An element: id bytes, size, body.
    fn el(id: &[u8], body: &[u8]) -> Vec<u8> {
        let mut v = id.to_vec();
        v.push(0x80 | body.len() as u8);
        v.extend_from_slice(body);
        v
    }

    #[test]
    fn matroska_cues_of_the_video_track() {
        let video = el(&[0xAE], &[el(&[0xD7], &[1]), el(&[0x83], &[1])].concat());
        let audio = el(&[0xAE], &[el(&[0xD7], &[2]), el(&[0x83], &[2])].concat());
        let tracks = el(&[0x16, 0x54, 0xAE, 0x6B], &[video, audio].concat());
        let point = |ms: u8, track: u8| {
            el(&[0xBB], &[el(&[0xB3], &[ms]), el(&[0xB7], &el(&[0xF7], &[track]))].concat())
        };
        let cues = el(&[0x1C, 0x53, 0xBB, 0x6B], &[point(0, 1), point(50, 2), point(100, 1)].concat());
        let segment = el(&[0x18, 0x53, 0x80, 0x67], &[tracks, cues].concat());
        let file = [el(&[0x1A, 0x45, 0xDF, 0xA3], &[]), segment].concat();
        let path = std::env::temp_dir().join(format!("film-cast-keys-{}.mkv", std::process::id()));
        std::fs::write(&path, file).unwrap();
        let keys = video_keyframes(&path);
        let _ = std::fs::remove_file(&path);
        assert_eq!(keys, Some(vec![0.0, 0.1]));
    }
}

#[cfg(test)]
mod real_file {
    /// `FILM_CAST_KEYS_FILE=<film> cargo test --lib keyframes -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn print_keyframes_of_a_file() {
        let path = std::env::var("FILM_CAST_KEYS_FILE").expect("FILM_CAST_KEYS_FILE");
        let t = std::time::Instant::now();
        let keys = super::video_keyframes(std::path::Path::new(&path)).expect("no index");
        let gaps: Vec<f64> = keys.windows(2).map(|w| w[1] - w[0]).collect();
        let max = gaps.iter().cloned().fold(0.0, f64::max);
        println!(
            "{} keyframes in {:.0} ms, first {:?}, max gap {max:.3}s, around 2118: {:?}",
            keys.len(),
            t.elapsed().as_secs_f64() * 1000.0,
            &keys[..3],
            keys.iter().filter(|k| (2110.0..2130.0).contains(*k)).collect::<Vec<_>>()
        );
    }
}
