//! Container probers (DESIGN §3 `probe`): the media duration of a file from its
//! first bytes, so the engine can tell how fast a stream must arrive to play
//! smoothly (`file_len / duration`).
//!
//! Pure functions over byte slices: no I/O, no allocation, never a panic on
//! garbage, and bounded work (every loop advances by at least one header and
//! stops after a fixed number of elements).
//!
//! - MKV/WebM: EBML header, then Segment → Info → TimecodeScale (0x2AD7B1) and
//!   Duration (0x4489, a 4- or 8-byte float in TimecodeScale units).
//! - MP4/MOV: top-level boxes → `moov` → `mvhd` (version 0 or 1): duration over
//!   timescale. When `moov` follows a large `mdat`, the head does not hold it;
//!   [`mp4_tail_offset`] says where the next top-level box starts so the caller
//!   can probe again from there.
//!
//! [`index_range`] says where the seek index a player reads right after opening
//! lies, so the engine can fetch and keep it: the MKV `Cues` element the SeekHead
//! points to, or the MP4 `moov` box.

use std::ops::Range;
use std::time::Duration;

/// Elements (or boxes) looked at per level before giving up.
const MAX_ELEMENTS: usize = 4096;
/// Durations above this are not media (corrupt headers).
const MAX_DURATION_SECS: f64 = 7.0 * 24.0 * 3600.0;

const EBML_MAGIC: [u8; 4] = [0x1A, 0x45, 0xDF, 0xA3];
const EBML_SEGMENT: u32 = 0x1853_8067;
const EBML_INFO: u32 = 0x1549_A966;
const EBML_CLUSTER: u32 = 0x1F43_B675;
const EBML_TIMECODE_SCALE: u32 = 0x2A_D7B1;
const EBML_DURATION: u32 = 0x4489;
const EBML_SEEK_HEAD: u32 = 0x114D_9B74;
const EBML_SEEK: u32 = 0x4DBB;
const EBML_SEEK_ID: u32 = 0x53AB;
const EBML_SEEK_POSITION: u32 = 0x53AC;
const EBML_CUES: u32 = 0x1C53_BB6B;

/// Longest index range [`index_range`] gives: the rest is read when the player
/// gets there.
pub const MAX_INDEX: u64 = 8 << 20;

/// The media duration in `head` (the first bytes of a file), if it is an MKV/WebM
/// or MP4/MOV file whose header says. `None` for other formats, damaged or
/// truncated headers, and MP4 files whose `moov` box is not in `head`.
///
/// Also accepts bytes that start at a top-level MP4 box elsewhere in the file (see
/// [`mp4_tail_offset`]).
pub fn duration(head: &[u8]) -> Option<Duration> {
    let secs = if head.starts_with(&EBML_MAGIC) {
        mkv_duration(head)?
    } else {
        mp4_duration(head)?
    };
    (secs.is_finite() && secs > 0.0 && secs <= MAX_DURATION_SECS)
        .then(|| Duration::from_secs_f64(secs))
}

/// For an MP4/MOV `head` without a `moov` box: the file offset where the first
/// top-level box past the end of `head` starts (after `mdat`, typically), where
/// `moov` may be. `None` if `head` is not MP4, already holds `moov`, or its last box
/// runs to the end of the file.
pub fn mp4_tail_offset(head: &[u8]) -> Option<u64> {
    let len = head.len() as u64;
    let mut pos = 0u64;
    for _ in 0..MAX_ELEMENTS {
        let rest = head.get(usize::try_from(pos).ok()?..)?;
        let Some(b) = box_header(rest) else {
            // A header cut off by the end of the head: the next box starts here.
            let partial = rest.len() < 8 || (rest.len() < 16 && be32(rest, 0) == Some(1));
            return (pos > 0 && partial).then_some(pos);
        };
        // Only a file that starts like MP4/MOV counts.
        if pos == 0 && !FIRST_BOXES.contains(&b.kind) {
            return None;
        }
        if b.kind == *b"moov" {
            return None;
        }
        pos = pos.checked_add(b.size?)?;
        if pos >= len {
            return Some(pos);
        }
    }
    None
}

/// Where the seek index lies, relative to the start of `bytes`, which hold a file
/// from some offset on (`rest` bytes from there to its end):
/// - MKV/WebM (`bytes` from the start of the file): the `Cues` element the first
///   SeekHead points to. Unless its header is in `bytes`, it is taken to end where
///   the next element the SeekHead lists starts, or at the Segment's end.
/// - MP4/MOV: the first top-level `moov` box whose header is in `bytes`.
///
/// At most [`MAX_INDEX`] long and never past `rest`; `None` if `bytes` do not say.
pub fn index_range(bytes: &[u8], rest: u64) -> Option<Range<u64>> {
    let r = if bytes.starts_with(&EBML_MAGIC) {
        mkv_cues(bytes, rest)?
    } else {
        mp4_moov(bytes, rest)?
    };
    let end = r.end.min(rest).min(r.start.saturating_add(MAX_INDEX));
    (r.start < end).then_some(r.start..end)
}

/// Top-level boxes an MP4/MOV file starts with.
const FIRST_BOXES: [[u8; 4]; 9] = [
    *b"ftyp", *b"styp", *b"moov", *b"mdat", *b"free", *b"skip", *b"wide", *b"pnot", *b"uuid",
];

// ---------------------------------------------------------------- MKV / WebM

/// An EBML element header: ID (with its length marker), data size (`None` =
/// unknown), and the header length.
struct Element {
    id: u32,
    size: Option<u64>,
    header: usize,
}

/// A variable-length EBML integer at the start of `b`: (value without the marker,
/// length, all value bits set).
fn vint(b: &[u8]) -> Option<(u64, usize, bool)> {
    let first = *b.first()?;
    if first == 0 {
        return None;
    }
    let len = first.leading_zeros() as usize + 1;
    let bytes = b.get(..len)?;
    let mask = if len == 8 { 0 } else { 0xFFu8 >> len };
    let mut v = u64::from(first & mask);
    for &x in &bytes[1..] {
        v = (v << 8) | u64::from(x);
    }
    let all_ones = v == (1u64 << (7 * len)) - 1;
    Some((v, len, all_ones))
}

fn element(b: &[u8]) -> Option<Element> {
    let first = *b.first()?;
    let id_len = first.leading_zeros() as usize + 1;
    if id_len > 4 {
        return None;
    }
    let id = b
        .get(..id_len)?
        .iter()
        .fold(0u32, |acc, &x| (acc << 8) | u32::from(x));
    let (size, size_len, unknown) = vint(b.get(id_len..)?)?;
    Some(Element {
        id,
        size: (!unknown).then_some(size),
        header: id_len + size_len,
    })
}

/// Duration in seconds from an EBML file's Segment Info.
fn mkv_duration(b: &[u8]) -> Option<f64> {
    // The EBML header element.
    let hdr = element(b)?;
    let mut pos = hdr.header.checked_add(usize::try_from(hdr.size?).ok()?)?;
    // Skip to the Segment (Void or other top-level elements may come first).
    let seg = loop_elements(b, pos, |e, at| (e.id == EBML_SEGMENT).then_some(at))?;
    let seg_el = element(b.get(seg..)?)?;
    pos = seg + seg_el.header;
    let seg_end = match seg_el.size {
        Some(n) => pos.saturating_add(usize::try_from(n).unwrap_or(usize::MAX)),
        None => b.len(),
    }
    .min(b.len());
    let seg_data = b.get(..seg_end)?;
    // Segment children: stop at the first Cluster (Info always precedes them).
    let info = loop_elements(seg_data, pos, |e, at| match e.id {
        EBML_INFO => Some(Some(at)),
        EBML_CLUSTER => Some(None),
        _ => None,
    })??;
    let info_el = element(seg_data.get(info..)?)?;
    let start = info + info_el.header;
    // Info is small; it must be whole in the head (a truncated one reads to its end).
    let end = start
        .saturating_add(usize::try_from(info_el.size?).unwrap_or(usize::MAX))
        .min(seg_data.len());
    let data = seg_data.get(start..end)?;
    let mut scale = 1_000_000u64;
    let mut dur: Option<f64> = None;
    let mut at = 0usize;
    for _ in 0..MAX_ELEMENTS {
        let Some(e) = data.get(at..).and_then(element) else {
            break;
        };
        let Some(size) = e.size.and_then(|s| usize::try_from(s).ok()) else {
            break;
        };
        let body_start = at + e.header;
        let Some(body) = body_start
            .checked_add(size)
            .and_then(|body_end| data.get(body_start..body_end))
        else {
            break;
        };
        match e.id {
            EBML_TIMECODE_SCALE => {
                if body.is_empty() || body.len() > 8 {
                    return None;
                }
                scale = body.iter().fold(0u64, |acc, &x| (acc << 8) | u64::from(x));
            }
            EBML_DURATION => {
                dur = Some(match body.len() {
                    4 => f64::from(f32::from_be_bytes(body.try_into().ok()?)),
                    8 => f64::from_be_bytes(body.try_into().ok()?),
                    _ => return None,
                });
            }
            _ => {}
        }
        at = body_start + size;
    }
    if scale == 0 {
        return None;
    }
    Some(dur? * scale as f64 / 1e9)
}

/// Walk sibling elements of `b` from `pos`; `f` gets each one and its offset and
/// returns `Some` to stop. Ends at the data's end, an unknown-size element (whose
/// end cannot be known) that `f` passed over, or malformed bytes.
fn loop_elements<T>(
    b: &[u8],
    mut pos: usize,
    mut f: impl FnMut(&Element, usize) -> Option<T>,
) -> Option<T> {
    for _ in 0..MAX_ELEMENTS {
        let e = element(b.get(pos..)?)?;
        if let Some(found) = f(&e, pos) {
            return Some(found);
        }
        let size = usize::try_from(e.size?).ok()?;
        pos = pos.checked_add(e.header)?.checked_add(size)?;
    }
    None
}

/// The Cues range from the first SeekHead in `b` (see [`index_range`]).
fn mkv_cues(b: &[u8], rest: u64) -> Option<Range<u64>> {
    let hdr = element(b)?;
    let pos = hdr.header.checked_add(usize::try_from(hdr.size?).ok()?)?;
    let seg = loop_elements(b, pos, |e, at| (e.id == EBML_SEGMENT).then_some(at))?;
    let seg_el = element(b.get(seg..)?)?;
    let data = seg + seg_el.header;
    let data_at = data as u64;
    let seg_end = seg_el
        .size
        .and_then(|n| data_at.checked_add(n))
        .map_or(rest, |e| e.min(rest));
    // Segment children up to the first Cluster: the SeekHead comes first.
    let (start, size) = loop_elements(b, data, |e, at| match e.id {
        EBML_SEEK_HEAD => Some(Some((at + e.header, e.size))),
        EBML_CLUSTER => Some(None),
        _ => None,
    })??;
    let end = start
        .saturating_add(usize::try_from(size?).unwrap_or(usize::MAX))
        .min(b.len());
    let seek_head = b.get(start..end)?;
    let mut cues = None;
    seek_entries(seek_head, |id, p| {
        if id == EBML_CUES && cues.is_none() {
            cues = Some(p);
        }
    });
    let cues = data_at.checked_add(cues?)?;
    if cues >= seg_end {
        return None;
    }
    // Its own header, if the head holds it; else the next listed element bounds it.
    if let Some(e) = usize::try_from(cues)
        .ok()
        .and_then(|c| b.get(c..))
        .and_then(element)
        .filter(|e| e.id == EBML_CUES)
    {
        let len = e.size.map_or(seg_end, |n| {
            (e.header as u64).saturating_add(n).saturating_add(cues)
        });
        return Some(cues..len.min(seg_end));
    }
    let mut end = seg_end;
    seek_entries(seek_head, |_, p| {
        if let Some(p) = data_at.checked_add(p).filter(|&p| p > cues) {
            end = end.min(p);
        }
    });
    Some(cues..end)
}

/// Each Seek entry in a SeekHead body: the element ID it names and its position
/// (relative to the Segment's data).
fn seek_entries(mut b: &[u8], mut f: impl FnMut(u32, u64)) {
    for _ in 0..MAX_ELEMENTS {
        let Some((id, body)) = take_element(&mut b) else {
            return;
        };
        if id != EBML_SEEK {
            continue;
        }
        let (mut seek_id, mut seek_pos) = (None, None);
        let mut fields = body;
        for _ in 0..8 {
            let Some((fid, v)) = take_element(&mut fields) else {
                break;
            };
            if v.is_empty() || v.len() > 8 {
                continue;
            }
            let n = v.iter().fold(0u64, |acc, &x| (acc << 8) | u64::from(x));
            match fid {
                EBML_SEEK_ID if v.len() <= 4 => seek_id = Some(n as u32),
                EBML_SEEK_POSITION => seek_pos = Some(n),
                _ => {}
            }
        }
        if let (Some(id), Some(p)) = (seek_id, seek_pos) {
            f(id, p);
        }
    }
}

/// The next whole element of known size in `b`: its ID and body, and `b` moves
/// past it.
fn take_element<'a>(b: &mut &'a [u8]) -> Option<(u32, &'a [u8])> {
    let e = element(b)?;
    let size = usize::try_from(e.size?).ok()?;
    let body = b.get(e.header..e.header.checked_add(size)?)?;
    *b = &b[e.header + size..];
    Some((e.id, body))
}

// ---------------------------------------------------------------- MP4 / MOV

struct BoxHeader {
    kind: [u8; 4],
    /// Total box size including the header; `None` = runs to the end of the file.
    size: Option<u64>,
    header: usize,
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn be64(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

fn box_header(b: &[u8]) -> Option<BoxHeader> {
    let size32 = be32(b, 0)?;
    let kind: [u8; 4] = b.get(4..8)?.try_into().ok()?;
    // Box types are four printable characters (`©xyz` aside, which only appears in
    // metadata, not at the levels walked here).
    if !kind.iter().all(|c| (0x20..0x7F).contains(c)) {
        return None;
    }
    let (size, header) = match size32 {
        0 => (None, 8),
        1 => (Some(be64(b, 8)?), 16),
        n => (Some(u64::from(n)), 8),
    };
    if size.is_some_and(|s| s < header as u64) {
        return None;
    }
    Some(BoxHeader { kind, size, header })
}

/// Seconds from the `mvhd` box inside a top-level `moov`, walking boxes from the
/// start of `b`.
fn mp4_duration(b: &[u8]) -> Option<f64> {
    let mut pos = 0usize;
    for _ in 0..MAX_ELEMENTS {
        let h = box_header(b.get(pos..)?)?;
        let end = match h.size {
            Some(s) => pos.saturating_add(usize::try_from(s).unwrap_or(usize::MAX)),
            None => b.len(),
        };
        if h.kind == *b"moov" {
            // A truncated moov still yields its mvhd, which comes first.
            let body = b.get(pos + h.header..end.min(b.len()))?;
            return mvhd_in(body);
        }
        if end >= b.len() {
            return None;
        }
        pos = end;
    }
    None
}

/// The first top-level `moov` box whose header is in `b` (see [`index_range`]).
fn mp4_moov(b: &[u8], rest: u64) -> Option<Range<u64>> {
    let mut pos = 0u64;
    for _ in 0..MAX_ELEMENTS {
        let h = box_header(b.get(usize::try_from(pos).ok()?..)?)?;
        let end = h.size.map_or(rest, |s| pos.saturating_add(s));
        if h.kind == *b"moov" {
            return Some(pos..end);
        }
        if end >= b.len() as u64 {
            return None;
        }
        pos = end;
    }
    None
}

fn mvhd_in(moov: &[u8]) -> Option<f64> {
    let mut pos = 0usize;
    for _ in 0..MAX_ELEMENTS {
        let h = box_header(moov.get(pos..)?)?;
        let end = match h.size {
            Some(s) => pos.saturating_add(usize::try_from(s).unwrap_or(usize::MAX)),
            None => moov.len(),
        };
        if h.kind == *b"mvhd" {
            let body = moov.get(pos + h.header..end.min(moov.len()))?;
            let version = *body.first()?;
            let (timescale, duration) = match version {
                0 => (be32(body, 12)?, u64::from(be32(body, 16)?)),
                1 => (be32(body, 20)?, be64(body, 24)?),
                _ => return None,
            };
            // All ones: duration unknown (fragmented files).
            let unknown = (version == 0 && duration == u64::from(u32::MAX))
                || (version == 1 && duration == u64::MAX);
            if timescale == 0 || duration == 0 || unknown {
                return None;
            }
            return Some(duration as f64 / f64::from(timescale));
        }
        if end >= moov.len() {
            return None;
        }
        pos = end;
    }
    None
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    // ---- EBML builders

    fn ebml_id(id: u32) -> Vec<u8> {
        let bytes = id.to_be_bytes();
        let skip = bytes.iter().position(|&b| b != 0).unwrap_or(3);
        bytes[skip..].to_vec()
    }

    /// An 8-byte size vint (always valid, never all ones unless asked).
    fn ebml_size(n: u64) -> Vec<u8> {
        let mut v = vec![0x01];
        v.extend_from_slice(&n.to_be_bytes()[1..]);
        v
    }

    fn el(id: u32, body: &[u8]) -> Vec<u8> {
        let mut v = ebml_id(id);
        v.extend(ebml_size(body.len() as u64));
        v.extend_from_slice(body);
        v
    }

    fn el_unknown(id: u32, body: &[u8]) -> Vec<u8> {
        let mut v = ebml_id(id);
        v.push(0xFF); // 1-byte all-ones size: unknown.
        v.extend_from_slice(body);
        v
    }

    fn ebml_header() -> Vec<u8> {
        // DocType "webm" inside the EBML header.
        el(0x1A45_DFA3, &el(0x4282, b"webm"))
    }

    fn info(scale: Option<u64>, duration: &[u8]) -> Vec<u8> {
        let mut body = Vec::new();
        if let Some(s) = scale {
            let b = s.to_be_bytes();
            let skip = b.iter().position(|&x| x != 0).unwrap_or(7);
            body.extend(el(EBML_TIMECODE_SCALE, &b[skip..]));
        }
        body.extend(el(0x4D80, b"seedpipe-test")); // MuxingApp
        body.extend(el(EBML_DURATION, duration));
        el(EBML_INFO, &body)
    }

    fn mkv(segment_known: bool, info: Vec<u8>) -> Vec<u8> {
        let mut seg = el(0x114D_9B74, &[0u8; 40]); // SeekHead
        seg.extend(el(0xEC, &[0u8; 7])); // Void
        seg.extend(info);
        seg.extend(el_unknown(EBML_CLUSTER, &[0xA3, 0x81, 0x00]));
        let mut v = ebml_header();
        v.extend(if segment_known {
            el(EBML_SEGMENT, &seg)
        } else {
            el_unknown(EBML_SEGMENT, &seg)
        });
        v
    }

    #[test]
    fn mkv_float64_duration_default_scale() {
        // 5025.5 s at the default 1 ms timecode scale.
        let f = mkv(true, info(None, &5_025_500.0f64.to_be_bytes()));
        let d = duration(&f).unwrap();
        assert!((d.as_secs_f64() - 5025.5).abs() < 1e-6, "{d:?}");
    }

    #[test]
    fn webm_unknown_size_segment_float32() {
        let f = mkv(false, info(Some(1_000_000), &90_000.0f32.to_be_bytes()));
        let d = duration(&f).unwrap();
        assert!((d.as_secs_f64() - 90.0).abs() < 1e-3, "{d:?}");
    }

    #[test]
    fn mkv_custom_timecode_scale() {
        // Scale 100 µs: 36_000_000 units = 3600 s.
        let f = mkv(true, info(Some(100_000), &36_000_000.0f64.to_be_bytes()));
        let d = duration(&f).unwrap();
        assert!((d.as_secs_f64() - 3600.0).abs() < 1e-6, "{d:?}");
    }

    #[test]
    fn mkv_without_duration_or_cluster_first_is_none() {
        // Info without Duration (live streams).
        let mut body = Vec::new();
        body.extend(el(EBML_TIMECODE_SCALE, &[0x0F, 0x42, 0x40]));
        let f = mkv(true, el(EBML_INFO, &body));
        assert_eq!(duration(&f), None);
        // A Cluster before Info: stop there.
        let mut seg = el_unknown(EBML_CLUSTER, &[0xA3, 0x81, 0x00]);
        seg.extend(info(None, &1000.0f64.to_be_bytes()));
        let mut v = ebml_header();
        v.extend(el_unknown(EBML_SEGMENT, &seg));
        assert_eq!(duration(&v), None);
    }

    #[test]
    fn mkv_bad_values_are_none() {
        for bad in [
            f64::NAN.to_be_bytes().to_vec(),
            f64::INFINITY.to_be_bytes().to_vec(),
            (-5.0f64).to_be_bytes().to_vec(),
            0.0f64.to_be_bytes().to_vec(),
            vec![1, 2, 3],
        ] {
            let f = mkv(true, info(None, &bad));
            assert_eq!(duration(&f), None, "{bad:?}");
        }
        let f = mkv(true, info(Some(0), &1000.0f64.to_be_bytes()));
        assert_eq!(duration(&f), None, "zero scale");
    }

    fn seek(id: u32, pos: u64) -> Vec<u8> {
        let mut body = el(EBML_SEEK_ID, &id.to_be_bytes());
        body.extend(el(EBML_SEEK_POSITION, &pos.to_be_bytes()[2..]));
        el(EBML_SEEK, &body)
    }

    /// An MKV head whose SeekHead lists `entries` (positions in the Segment's
    /// data), with a Segment of `seg_size` data bytes (`None`: unknown), and the
    /// offset of the Segment's data in the file.
    fn mkv_seek_head(entries: &[(u32, u64)], seg_size: Option<u64>) -> (Vec<u8>, u64) {
        let mut sh = Vec::new();
        for &(id, pos) in entries {
            sh.extend(seek(id, pos));
        }
        let mut seg = el(EBML_SEEK_HEAD, &sh);
        seg.extend(info(None, &1000.0f64.to_be_bytes()));
        seg.extend(el_unknown(EBML_CLUSTER, &[0xA3, 0x81, 0x00]));
        let mut v = ebml_header();
        v.extend(ebml_id(EBML_SEGMENT));
        match seg_size {
            Some(n) => v.extend(ebml_size(n)),
            None => v.push(0xFF),
        }
        let data = v.len() as u64;
        v.extend(seg);
        (v, data)
    }

    #[test]
    fn mkv_cues_from_the_seek_head() {
        let file_len = 4u64 << 30;
        // Cues near the end, Tags after them: the Cues end where the Tags start.
        let entries = [
            (EBML_INFO, 100),
            (EBML_CUES, 4_000_000_000),
            (0x1254_C367, 4_003_000_000), // Tags
            (0x1654_AE6B, 200),           // Tracks, before the Cues
        ];
        let (head, data) = mkv_seek_head(&entries, Some(file_len - 64));
        assert_eq!(
            index_range(&head, file_len),
            Some(data + 4_000_000_000..data + 4_003_000_000)
        );
        // The head itself still probes.
        assert!(duration(&head).is_some());
        // Cues last: they end with the Segment (or the file, if its size is
        // unknown, at most MAX_INDEX on).
        let (head, data) = mkv_seek_head(&[(EBML_CUES, 4_290_000_000)], Some(file_len - 64));
        assert_eq!(
            index_range(&head, file_len),
            Some(data + 4_290_000_000..data + file_len - 64)
        );
        let (head, data) = mkv_seek_head(&[(EBML_CUES, 1_000_000)], None);
        assert_eq!(
            index_range(&head, file_len),
            Some(data + 1_000_000..data + 1_000_000 + MAX_INDEX)
        );
        // Cues past the end of the Segment, or none listed: nothing.
        let (head, _) = mkv_seek_head(&[(EBML_CUES, 5_000)], Some(4_000));
        assert_eq!(index_range(&head, file_len), None);
        let (head, _) = mkv_seek_head(&[(EBML_INFO, 0)], Some(4_000));
        assert_eq!(index_range(&head, file_len), None);
        // The plain test file has a SeekHead of zeros.
        let f = mkv(true, info(None, &1000.0f64.to_be_bytes()));
        assert_eq!(index_range(&f, 1 << 30), None);
    }

    #[test]
    fn mkv_cues_in_the_head_have_their_own_size() {
        // Positions are fixed-width, so the file's length does not depend on them.
        let (probe, data) = mkv_seek_head(&[(EBML_CUES, 0)], None);
        let at = probe.len() as u64 - data;
        let (mut head, _) = mkv_seek_head(&[(EBML_CUES, at)], None);
        let cues = el(EBML_CUES, &[0u8; 300]);
        let cues_len = cues.len() as u64;
        head.extend(cues);
        let start = data + at;
        assert_eq!(index_range(&head, 1 << 30), Some(start..start + cues_len));
    }

    // ---- MP4 builders

    fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        v.extend_from_slice(kind);
        v.extend_from_slice(body);
        v
    }

    fn mvhd_v0(timescale: u32, duration: u32) -> Vec<u8> {
        let mut b = vec![0u8; 4]; // version 0, flags
        b.extend(1u32.to_be_bytes()); // creation
        b.extend(2u32.to_be_bytes()); // modification
        b.extend(timescale.to_be_bytes());
        b.extend(duration.to_be_bytes());
        b.extend([0u8; 80]);
        bx(b"mvhd", &b)
    }

    fn mvhd_v1(timescale: u32, duration: u64) -> Vec<u8> {
        let mut b = vec![1u8, 0, 0, 0];
        b.extend(1u64.to_be_bytes());
        b.extend(2u64.to_be_bytes());
        b.extend(timescale.to_be_bytes());
        b.extend(duration.to_be_bytes());
        b.extend([0u8; 80]);
        bx(b"mvhd", &b)
    }

    fn ftyp() -> Vec<u8> {
        bx(b"ftyp", b"isom\0\0\x02\0isomiso2mp41")
    }

    fn moov(mvhd: Vec<u8>) -> Vec<u8> {
        let mut body = mvhd;
        body.extend(bx(b"trak", &[0u8; 64]));
        bx(b"moov", &body)
    }

    #[test]
    fn mp4_mvhd_v0_in_head() {
        let mut f = ftyp();
        f.extend(bx(b"free", &[0u8; 16]));
        f.extend(moov(mvhd_v0(600, 600 * 7200)));
        f.extend(bx(b"mdat", &[0u8; 256]));
        let d = duration(&f).unwrap();
        assert!((d.as_secs_f64() - 7200.0).abs() < 1e-9, "{d:?}");
        assert_eq!(mp4_tail_offset(&f), None);
    }

    #[test]
    fn mp4_mvhd_v1_and_largesize_mdat() {
        let mut f = ftyp();
        // A 64-bit-size mdat that fits in the buffer, then moov.
        let mut mdat = 1u32.to_be_bytes().to_vec();
        mdat.extend_from_slice(b"mdat");
        mdat.extend(((16 + 32) as u64).to_be_bytes());
        mdat.extend([0u8; 32]);
        f.extend(mdat);
        f.extend(moov(mvhd_v1(90_000, 90_000 * 1234 + 45_000)));
        let d = duration(&f).unwrap();
        assert!((d.as_secs_f64() - 1234.5).abs() < 1e-9, "{d:?}");
    }

    #[test]
    fn mp4_moov_after_mdat_needs_the_tail() {
        let mdat_len: u64 = 700 * 1024 * 1024;
        let mut f = ftyp();
        let ftyp_len = f.len() as u64;
        f.extend(((mdat_len) as u32).to_be_bytes());
        f.extend_from_slice(b"mdat");
        f.extend([0u8; 4096]); // the head ends inside mdat
        assert_eq!(duration(&f), None, "moov is not in the head");
        let off = mp4_tail_offset(&f).unwrap();
        assert_eq!(off, ftyp_len + mdat_len);
        // Probing the bytes from there finds moov.
        let mut tail = moov(mvhd_v0(1000, 1000 * 42));
        assert!((duration(&tail).unwrap().as_secs_f64() - 42.0).abs() < 1e-9);
        // A truncated moov still holds its mvhd.
        tail.truncate(150);
        assert!((duration(&tail).unwrap().as_secs_f64() - 42.0).abs() < 1e-9);
        // A 64-bit mdat that runs past the head.
        let mut g = ftyp();
        g.extend(1u32.to_be_bytes());
        g.extend_from_slice(b"mdat");
        g.extend((5u64 << 32).to_be_bytes());
        g.extend([0u8; 100]);
        assert_eq!(
            mp4_tail_offset(&g),
            Some(g.len() as u64 - 116 + (5u64 << 32))
        );
        // mdat to the end of the file (size 0): nothing after it.
        let mut h = ftyp();
        h.extend(0u32.to_be_bytes());
        h.extend_from_slice(b"mdat");
        h.extend([0u8; 100]);
        assert_eq!(mp4_tail_offset(&h), None);
        assert_eq!(duration(&h), None);
    }

    #[test]
    fn mp4_moov_range() {
        // moov in the head: its range.
        let mut f = ftyp();
        let at = f.len() as u64;
        let m = moov(mvhd_v0(600, 600 * 7200));
        let m_len = m.len() as u64;
        f.extend(m);
        f.extend(bx(b"mdat", &[0u8; 256]));
        assert_eq!(index_range(&f, f.len() as u64), Some(at..at + m_len));
        // moov after mdat: not in the head; the bytes from the tail offset on say.
        let mdat_len: u64 = 700 * 1024 * 1024;
        let mut g = ftyp();
        g.extend((mdat_len as u32).to_be_bytes());
        g.extend_from_slice(b"mdat");
        g.extend([0u8; 4096]);
        assert_eq!(index_range(&g, 1 << 30), None);
        let mut tail = bx(b"free", &[0u8; 8]);
        tail.extend(moov(mvhd_v0(1000, 1000 * 42)));
        let rest = tail.len() as u64;
        tail.truncate(40); // only the header is fetched yet
        assert_eq!(index_range(&tail, rest), Some(16..rest));
        // A moov running to the end of the file, and one larger than MAX_INDEX.
        let mut h = 0u32.to_be_bytes().to_vec();
        h.extend_from_slice(b"moov");
        assert_eq!(index_range(&h, 5000), Some(0..5000));
        let mut h = 1u32.to_be_bytes().to_vec();
        h.extend_from_slice(b"moov");
        h.extend((64u64 << 20).to_be_bytes());
        assert_eq!(index_range(&h, 1 << 30), Some(0..MAX_INDEX));
    }

    #[test]
    fn mp4_unknown_or_zero_durations_are_none() {
        for m in [
            mvhd_v0(0, 100),
            mvhd_v0(1000, 0),
            mvhd_v0(1000, u32::MAX),
            mvhd_v1(1000, u64::MAX),
        ] {
            let mut f = ftyp();
            f.extend(moov(m));
            assert_eq!(duration(&f), None);
        }
    }

    // ---- garbage

    fn xorshift(seed: u64) -> impl FnMut() -> u64 {
        let mut x = seed | 1;
        move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        }
    }

    #[test]
    fn garbage_and_truncation_never_panic() {
        let good = [
            mkv(true, info(Some(100_000), &36_000_000.0f64.to_be_bytes())),
            mkv(false, info(None, &90_000.0f32.to_be_bytes())),
            {
                let mut f = ftyp();
                f.extend(moov(mvhd_v1(90_000, 90_000 * 60)));
                f
            },
        ];
        // Every truncation of a valid file.
        for f in &good {
            for n in 0..=f.len() {
                let _ = duration(&f[..n]);
                let _ = mp4_tail_offset(&f[..n]);
                let _ = index_range(&f[..n], f.len() as u64);
            }
        }
        // Random bytes, random bytes behind valid magic, and bit flips of valid files.
        let mut rng = xorshift(0x5EED);
        for round in 0..3000 {
            let len = (rng() % 512) as usize;
            let mut buf: Vec<u8> = (0..len).map(|_| rng() as u8).collect();
            match round % 3 {
                0 => {}
                1 => {
                    let magic: &[u8] = if round % 2 == 0 {
                        &EBML_MAGIC
                    } else {
                        b"\0\0\0\x20ftyp"
                    };
                    buf.splice(0..0, magic.iter().copied());
                }
                _ => {
                    buf = good[round % good.len()].clone();
                    for _ in 0..1 + rng() % 4 {
                        let i = (rng() as usize) % buf.len();
                        buf[i] ^= 1 << (rng() % 8);
                    }
                }
            }
            if let Some(d) = duration(&buf) {
                assert!(d.as_secs_f64() > 0.0 && d.as_secs_f64() <= MAX_DURATION_SECS);
            }
            let _ = mp4_tail_offset(&buf);
            if let Some(r) = index_range(&buf, 1 << 40) {
                assert!(r.start < r.end && r.end - r.start <= MAX_INDEX, "{r:?}");
            }
        }
        // Adversarial sizes: all-ones, huge, zero-length elements.
        let mut f = EBML_MAGIC.to_vec();
        f.push(0xFF);
        f.extend([
            0x18, 0x53, 0x80, 0x67, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        ]);
        assert_eq!(duration(&f), None);
        let zeros = vec![0u8; 4096];
        assert_eq!(duration(&zeros), None);
        assert_eq!(mp4_tail_offset(&zeros), None);
        // Many tiny boxes: the walk is bounded.
        let tiny: Vec<u8> = (0..20_000).flat_map(|_| bx(b"free", &[])).collect();
        assert_eq!(duration(&tiny), None);
    }
}
