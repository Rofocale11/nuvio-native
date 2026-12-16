//! A media file's playback duration from its container header, for players that
//! report no position (VLC): a resume byte offset becomes a time by scaling with it.
//!
//! Two containers are understood:
//! - Matroska/WebM: `EBML`, then `Segment > Info > Duration` (a 4 or 8 byte float)
//!   times `TimecodeScale` (default 1 ms, in ns).
//! - MP4/MOV/M4V: `moov > mvhd` duration / timescale (version 0 or 1).
//!
//! Reading goes through a caller-supplied `read` that copies only bytes already
//! in memory and never fetches. Only element and box headers are read (a few bytes
//! each) plus `Info` (at most 64 KiB) or the start of `mvhd`, so a `moov` at the
//! end of an MP4 costs one header read there, and only once a player has fetched
//! that tail itself. Missing bytes answer [`Probed::Later`].
//!
//! The input is untrusted: every loop and read is bounded, arithmetic is checked
//! and malformed structure answers [`Probed::Absent`], never a panic.

/// What a container header says about a file's duration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Probed {
    /// The duration, in milliseconds.
    Ms(u64),
    /// Not a container this understands, malformed, or without a duration:
    /// reading it again would not help.
    Absent,
    /// The bytes needed are not in memory yet.
    Later,
}

/// Longest believable duration (1000 hours); anything longer is malformed.
const MAX_MS: u64 = 1000 * 3600 * 1000;
/// Reads a probe may make (each a header or one small body).
const MAX_READS: u32 = 192;
/// Largest `Info` element read whole.
const MAX_INFO: u64 = 64 << 10;
/// Elements or boxes walked at one level.
const MAX_SIBLINGS: u32 = 64;

const EBML: u32 = 0x1A45_DFA3;
const SEGMENT: u32 = 0x1853_8067;
const INFO: u32 = 0x1549_A966;
const CLUSTER: u32 = 0x1F43_B675;
const TIMECODE_SCALE: u32 = 0x2A_D7B1;
const DURATION: u32 = 0x4489;

/// The playback duration of a file of `len` bytes. `read(offset, buf)` copies
/// file bytes from `offset` into `buf` and returns how many it copied: fewer than
/// asked when the rest is not in memory (or past the end).
pub fn duration_ms(len: u64, read: &mut dyn FnMut(u64, &mut [u8]) -> usize) -> Probed {
    let mut src = Src {
        len,
        read,
        reads: 0,
    };
    let found = match src.upto(0, 12) {
        Ok(head) if head.starts_with(&EBML.to_be_bytes()) => matroska(&mut src),
        Ok(head) if head.len() >= 8 && opens_mp4(&head[4..8]) => mp4(&mut src),
        Ok(_) => Err(Stop::Absent),
        Err(stop) => Err(stop),
    };
    match found {
        Ok(ms) => Probed::Ms(ms),
        Err(Stop::Absent) => Probed::Absent,
        Err(Stop::Later) => Probed::Later,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stop {
    Absent,
    Later,
}

struct Src<'a> {
    len: u64,
    read: &'a mut dyn FnMut(u64, &mut [u8]) -> usize,
    reads: u32,
}

impl Src<'_> {
    /// Up to `n` bytes at `off`, fewer only at the end of the file.
    fn upto(&mut self, off: u64, n: usize) -> Result<Vec<u8>, Stop> {
        self.reads += 1;
        if self.reads > MAX_READS || off >= self.len {
            return Err(Stop::Absent);
        }
        let want = usize::try_from((self.len - off).min(n as u64)).map_err(|_| Stop::Absent)?;
        let mut buf = vec![0; want];
        let got = (self.read)(off, &mut buf).min(want);
        if got < want {
            return Err(Stop::Later);
        }
        Ok(buf)
    }

    /// Exactly `n` bytes at `off`; structure pointing past the end is malformed.
    fn exact(&mut self, off: u64, n: usize) -> Result<Vec<u8>, Stop> {
        if off.checked_add(n as u64).is_none_or(|end| end > self.len) {
            return Err(Stop::Absent);
        }
        self.upto(off, n)
    }
}

fn duration_from(ms: f64) -> Result<u64, Stop> {
    if ms.is_finite() && ms >= 1.0 && ms <= MAX_MS as f64 {
        Ok(ms.round() as u64)
    } else {
        Err(Stop::Absent)
    }
}

// --- Matroska / WebM ---------------------------------------------------------

/// An element ID (1 to 4 bytes, marker bits kept) and its length.
fn ebml_id(b: &[u8]) -> Option<(u32, usize)> {
    let first = *b.first()?;
    let n = first.leading_zeros() as usize + 1;
    if n > 4 || b.len() < n {
        return None;
    }
    Some((b[..n].iter().fold(0u32, |id, &x| id << 8 | u32::from(x)), n))
}

/// An element size (1 to 8 bytes, marker removed; all ones is unknown) and its length.
fn ebml_size(b: &[u8]) -> Option<(Option<u64>, usize)> {
    let first = *b.first()?;
    let n = first.leading_zeros() as usize + 1;
    if n > 8 || b.len() < n {
        return None;
    }
    let mask = if n == 8 { 0 } else { 0xFFu8 >> n };
    let mut v = u64::from(first & mask);
    let mut all_ones = first & mask == mask;
    for &x in &b[1..n] {
        v = v << 8 | u64::from(x);
        all_ones &= x == 0xFF;
    }
    Some(((!all_ones).then_some(v), n))
}

/// Element header at `off`: ID, size (None = unknown), header length.
fn element(src: &mut Src<'_>, off: u64) -> Result<(u32, Option<u64>, u64), Stop> {
    let b = src.upto(off, 12)?;
    let (id, a) = ebml_id(&b).ok_or(Stop::Absent)?;
    let (size, c) = ebml_size(&b[a..]).ok_or(Stop::Absent)?;
    Ok((id, size, (a + c) as u64))
}

fn segment_bounds(src: &mut Src<'_>) -> Result<(u64, u64), Stop> {
    let (id, size, header) = element(src, 0)?;
    if id != EBML {
        return Err(Stop::Absent);
    }
    let mut off = size
        .and_then(|s| header.checked_add(s))
        .ok_or(Stop::Absent)?;
    // The Segment, after the EBML header (and any Void elements).
    (0..4)
        .find_map(|_| match element(src, off) {
            Err(stop) => Some(Err(stop)),
            Ok((SEGMENT, size, header)) => {
                let start = off + header;
                let end = size.and_then(|s| start.checked_add(s)).unwrap_or(src.len);
                Some(Ok((start, end.min(src.len))))
            }
            Ok((_, Some(size), header)) => {
                match off.checked_add(header).and_then(|o| o.checked_add(size)) {
                    Some(next) => {
                        off = next;
                        None
                    }
                    None => Some(Err(Stop::Absent)),
                }
            }
            Ok(_) => Some(Err(Stop::Absent)),
        })
        .ok_or(Stop::Absent)?
}

fn matroska_child(src: &mut Src<'_>, wanted: u32) -> Result<Vec<u8>, Stop> {
    let (start, end) = segment_bounds(src)?;
    // Header metadata normally precedes the first Cluster.
    let mut off = start;
    for _ in 0..MAX_SIBLINGS {
        if off >= end {
            break;
        }
        let (id, size, header) = element(src, off)?;
        let size = size.ok_or(Stop::Absent)?;
        let body = off.checked_add(header).ok_or(Stop::Absent)?;
        off = body
            .checked_add(size)
            .filter(|next| *next <= end)
            .ok_or(Stop::Absent)?;
        if id == CLUSTER {
            break;
        }
        if id == wanted {
            if size > MAX_INFO {
                return Err(Stop::Absent);
            }
            return src.exact(body, size as usize);
        }
    }
    Err(Stop::Absent)
}

fn matroska(src: &mut Src<'_>) -> Result<u64, Stop> {
    info_duration(&matroska_child(src, INFO)?)
}

/// A Matroska/WebM track, as declared by its container metadata.
#[derive(Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct MediaTrack {
    pub kind: &'static str,
    pub codec: Option<String>,
    pub language: Option<String>,
    pub name: Option<String>,
    pub width: Option<u64>,
    pub height: Option<u64>,
    pub hdr_transfer: Option<&'static str>,
}

pub(crate) fn matroska_tracks(
    len: u64,
    read: &mut dyn FnMut(u64, &mut [u8]) -> usize,
) -> Option<Vec<MediaTrack>> {
    let tracks = matroska_child(
        &mut Src {
            len,
            read,
            reads: 0,
        },
        0x1654_AE6B,
    )
    .ok()?;
    let mut result = Vec::new();
    for (id, body) in children(&tracks) {
        if id == 0xAE
            && let Some(track) = media_track(body)
        {
            result.push(track);
        }
    }
    Some(result)
}

fn children(mut bytes: &[u8]) -> impl Iterator<Item = (u32, &[u8])> {
    std::iter::from_fn(move || {
        let (id, id_len) = ebml_id(bytes)?;
        let (size, size_len) = ebml_size(&bytes[id_len..])?;
        let (body, remaining) =
            bytes[id_len + size_len..].split_at_checked(usize::try_from(size?).ok()?)?;
        bytes = remaining;
        Some((id, body))
    })
    .take(MAX_SIBLINGS as usize)
}

fn track_text(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() || bytes.len() > 256 {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?.trim();
    (!text.is_empty() && !text.chars().any(char::is_control)).then(|| text.to_owned())
}

fn track_number(bytes: &[u8]) -> Option<u64> {
    (!bytes.is_empty() && bytes.len() <= 8).then(|| {
        bytes
            .iter()
            .fold(0, |value, &byte| (value << 8) | u64::from(byte))
    })
}

fn media_track(body: &[u8]) -> Option<MediaTrack> {
    let mut track = MediaTrack::default();
    let mut language_ietf = None;
    for (id, data) in children(body) {
        match id {
            0x83 => {
                track.kind = match track_number(data) {
                    Some(1) => "video",
                    Some(2) => "audio",
                    Some(17) => "subtitle",
                    _ => return None,
                }
            }
            0x86 => track.codec = track_text(data),
            0x536E => track.name = track_text(data),
            0x22_B59C => track.language = track_text(data),
            0x22_B59D => language_ietf = track_text(data),
            0xE0 => {
                for (id, data) in children(data) {
                    match id {
                        0xB0 => track.width = track_number(data),
                        0xBA => track.height = track_number(data),
                        0x55B0 => {
                            track.hdr_transfer = children(data)
                                .find(|(id, _)| *id == 0x55BA)
                                .and_then(|(_, data)| match track_number(data) {
                                    Some(16) => Some("PQ"),
                                    Some(18) => Some("HLG"),
                                    _ => None,
                                });
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    track.language = language_ietf.or(track.language);
    (!track.kind.is_empty()).then_some(track)
}

/// Duration × TimecodeScale from the body of an `Info` element, in ms.
fn info_duration(mut b: &[u8]) -> Result<u64, Stop> {
    let mut scale: u64 = 1_000_000;
    let mut duration = None;
    for _ in 0..MAX_SIBLINGS {
        if b.is_empty() {
            break;
        }
        let (id, a) = ebml_id(b).ok_or(Stop::Absent)?;
        let (size, c) = ebml_size(&b[a..]).ok_or(Stop::Absent)?;
        let size = usize::try_from(size.ok_or(Stop::Absent)?).map_err(|_| Stop::Absent)?;
        let rest = &b[a + c..];
        let body = rest.get(..size).ok_or(Stop::Absent)?;
        match id {
            TIMECODE_SCALE => {
                if body.is_empty() || body.len() > 8 {
                    return Err(Stop::Absent);
                }
                scale = body.iter().fold(0u64, |v, &x| v << 8 | u64::from(x));
                if scale == 0 {
                    return Err(Stop::Absent);
                }
            }
            DURATION => {
                duration = Some(match *body {
                    [a, b, c, d] => f64::from(f32::from_be_bytes([a, b, c, d])),
                    [a, b, c, d, e, f, g, h] => f64::from_be_bytes([a, b, c, d, e, f, g, h]),
                    _ => return Err(Stop::Absent),
                });
            }
            _ => {}
        }
        b = &rest[size..];
    }
    duration_from(duration.ok_or(Stop::Absent)? * scale as f64 / 1e6)
}

// --- Matroska track metadata ------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackKind {
    Video,
    Audio,
    Subtitle,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatroskaTrack {
    pub number: u64,
    pub kind: TrackKind,
    pub codec: String,
    pub language: String,
    pub name: Option<String>,
    pub default: bool,
    pub forced: bool,
    pub enabled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProbedTracks {
    Found(Vec<MatroskaTrack>),
    Absent,
    Later,
}

const TRACKS: u32 = 0x1654_AE6B;
const SEEK_HEAD: u32 = 0x114D_9B74;
const MAX_TRACKS_BYTES: u64 = 512 << 10;
const MAX_TRACKS: usize = 128;

pub fn matroska_playback_tracks(
    len: u64,
    read: &mut dyn FnMut(u64, &mut [u8]) -> usize,
) -> ProbedTracks {
    let mut src = Src {
        len,
        read,
        reads: 0,
    };
    match read_tracks(&mut src) {
        Ok(tracks) => ProbedTracks::Found(tracks),
        Err(Stop::Later) => ProbedTracks::Later,
        Err(Stop::Absent) => ProbedTracks::Absent,
    }
}

fn read_tracks(src: &mut Src<'_>) -> Result<Vec<MatroskaTrack>, Stop> {
    let (start, end) = segment_bounds(src)?;
    let mut off = start;
    let mut indexed = None;
    for _ in 0..MAX_SIBLINGS {
        if off >= end {
            break;
        }
        let (id, size, head) = element(src, off)?;
        if id == CLUSTER {
            break;
        }
        let size = size.ok_or(Stop::Absent)?;
        let body = off.checked_add(head).ok_or(Stop::Absent)?;
        off = body
            .checked_add(size)
            .filter(|&next| next <= end)
            .ok_or(Stop::Absent)?;
        if id == TRACKS {
            return tracks_at(src, body, size);
        }
        if id == SEEK_HEAD && indexed.is_none() && size <= MAX_INFO {
            indexed = tracks_seek_position(&src.exact(body, size as usize)?)?;
        }
    }
    let off = start
        .checked_add(indexed.ok_or(Stop::Absent)?)
        .filter(|&off| off < end)
        .ok_or(Stop::Absent)?;
    let (id, size, head) = element(src, off)?;
    let size = size.ok_or(Stop::Absent)?;
    let body = off.checked_add(head).ok_or(Stop::Absent)?;
    if id != TRACKS || body.checked_add(size).is_none_or(|next| next > end) {
        return Err(Stop::Absent);
    }
    tracks_at(src, body, size)
}

fn tracks_seek_position(mut entries: &[u8]) -> Result<Option<u64>, Stop> {
    for _ in 0..MAX_SIBLINGS {
        let Some((0x4DBB, mut fields)) = pop_element(&mut entries)? else {
            if entries.is_empty() {
                break;
            }
            continue;
        };
        let mut target = false;
        let mut offset = None;
        for _ in 0..MAX_SIBLINGS {
            match pop_element(&mut fields)? {
                Some((0x53AB, id)) => target = id == TRACKS.to_be_bytes(),
                Some((0x53AC, bytes)) => offset = Some(ebml_uint(bytes)?),
                Some(_) => {}
                None => break,
            }
        }
        if target {
            return Ok(offset);
        }
    }
    Ok(None)
}

fn tracks_at(src: &mut Src<'_>, body: u64, size: u64) -> Result<Vec<MatroskaTrack>, Stop> {
    if size > MAX_TRACKS_BYTES {
        return Err(Stop::Absent);
    }
    let bytes = src.exact(body, size as usize)?;
    let mut entries = bytes.as_slice();
    let mut found = Vec::new();
    for _ in 0..MAX_TRACKS {
        let Some((id, fields)) = pop_element(&mut entries)? else {
            break;
        };
        if id == 0xAE
            && let Some(track) = track_entry(fields)?
        {
            if found
                .iter()
                .any(|existing: &MatroskaTrack| existing.number == track.number)
            {
                return Err(Stop::Absent);
            }
            found.push(track);
        }
    }
    if !entries.is_empty() {
        return Err(Stop::Absent);
    }
    Ok(found)
}

fn track_entry(mut fields: &[u8]) -> Result<Option<MatroskaTrack>, Stop> {
    let (mut number, mut kind, mut codec) = (None, None, None);
    let (mut language, mut language_tag, mut name) = (None, None, None);
    let (mut default, mut forced, mut enabled) = (true, false, true);
    for _ in 0..MAX_SIBLINGS {
        let Some((id, bytes)) = pop_element(&mut fields)? else {
            break;
        };
        match id {
            0xD7 => number = Some(ebml_uint(bytes)?),
            0x83 => {
                kind = match ebml_uint(bytes)? {
                    1 => Some(TrackKind::Video),
                    2 => Some(TrackKind::Audio),
                    17 => Some(TrackKind::Subtitle),
                    _ => None,
                }
            }
            0x86 => codec = track_string(bytes),
            0x22_B59C => language = track_string(bytes),
            0x22_B59D => language_tag = track_string(bytes),
            0x536E => name = track_string(bytes),
            0x88 => default = ebml_uint(bytes)? != 0,
            0x55AA => forced = ebml_uint(bytes)? != 0,
            0xB9 => enabled = ebml_uint(bytes)? != 0,
            _ => {}
        }
    }
    if !fields.is_empty() {
        return Err(Stop::Absent);
    }
    let Some(kind) = kind else { return Ok(None) };
    Ok(Some(MatroskaTrack {
        number: number.filter(|&number| number != 0).ok_or(Stop::Absent)?,
        kind,
        codec: codec.ok_or(Stop::Absent)?,
        language: language_tag
            .or(language)
            .unwrap_or_else(|| "eng".to_owned()),
        name,
        default,
        forced: kind == TrackKind::Subtitle && forced,
        enabled,
    }))
}

fn track_string(bytes: &[u8]) -> Option<String> {
    if bytes.len() > 256 {
        return None;
    }
    let value = std::str::from_utf8(bytes)
        .ok()?
        .trim_end_matches('\0')
        .trim();
    (!value.is_empty() && !value.chars().any(char::is_control)).then(|| value.to_owned())
}

fn ebml_uint(bytes: &[u8]) -> Result<u64, Stop> {
    if bytes.len() > 8 {
        return Err(Stop::Absent);
    }
    Ok(bytes
        .iter()
        .fold(0, |value, &byte| (value << 8) | u64::from(byte)))
}

fn pop_element<'a>(input: &mut &'a [u8]) -> Result<Option<(u32, &'a [u8])>, Stop> {
    if input.is_empty() {
        return Ok(None);
    }
    let (id, a) = ebml_id(input).ok_or(Stop::Absent)?;
    let (size, b) = ebml_size(&input[a..]).ok_or(Stop::Absent)?;
    let size = usize::try_from(size.ok_or(Stop::Absent)?).map_err(|_| Stop::Absent)?;
    let (body, rest) = input[a + b..].split_at_checked(size).ok_or(Stop::Absent)?;
    *input = rest;
    Ok(Some((id, body)))
}

// --- MP4 / MOV ---------------------------------------------------------------

/// Box types an MP4 or QuickTime file starts with.
fn opens_mp4(kind: &[u8]) -> bool {
    matches!(
        kind,
        b"ftyp" | b"moov" | b"mdat" | b"free" | b"skip" | b"wide" | b"pdin" | b"styp"
    )
}

/// Box header at `off` inside a parent ending at `end`: type, total size, header length.
fn mp4_box(src: &mut Src<'_>, off: u64, end: u64) -> Result<([u8; 4], u64, u64), Stop> {
    let b = src.upto(off, 16)?;
    if b.len() < 8 {
        return Err(Stop::Absent);
    }
    let size = u64::from(u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
    let kind = [b[4], b[5], b[6], b[7]];
    let (size, header) = match size {
        0 => (end - off, 8),
        1 => {
            let large = b.get(8..16).ok_or(Stop::Absent)?;
            let mut v = [0; 8];
            v.copy_from_slice(large);
            (u64::from_be_bytes(v), 16)
        }
        n => (n, 8),
    };
    if size < header || off.checked_add(size).is_none_or(|e| e > end) {
        return Err(Stop::Absent);
    }
    Ok((kind, size, header))
}

fn mp4(src: &mut Src<'_>) -> Result<u64, Stop> {
    let end = src.len;
    let mut off = 0;
    for _ in 0..MAX_SIBLINGS {
        if off >= end {
            break;
        }
        let (kind, size, header) = mp4_box(src, off, end)?;
        if &kind == b"moov" {
            return moov(src, off + header, off + size);
        }
        off += size;
    }
    Err(Stop::Absent)
}

fn moov(src: &mut Src<'_>, start: u64, end: u64) -> Result<u64, Stop> {
    let mut off = start;
    for _ in 0..MAX_SIBLINGS {
        if off >= end {
            break;
        }
        let (kind, size, header) = mp4_box(src, off, end)?;
        if &kind == b"mvhd" {
            let body = size - header;
            let b = src.exact(off + header, body.min(32) as usize)?;
            return mvhd(&b);
        }
        off += size;
    }
    Err(Stop::Absent)
}

/// Duration / timescale from the body of an `mvhd` box, in ms.
fn mvhd(b: &[u8]) -> Result<u64, Stop> {
    let u32_at = |i: usize| -> Result<u64, Stop> {
        let s = b.get(i..i + 4).ok_or(Stop::Absent)?;
        Ok(u64::from(u32::from_be_bytes([s[0], s[1], s[2], s[3]])))
    };
    let (timescale, duration) = match b.first() {
        Some(0) => {
            let d = u32_at(16)?;
            (u32_at(12)?, (d != u64::from(u32::MAX)).then_some(d))
        }
        Some(1) => {
            let s = b.get(24..32).ok_or(Stop::Absent)?;
            let mut v = [0; 8];
            v.copy_from_slice(s);
            let d = u64::from_be_bytes(v);
            (u32_at(20)?, (d != u64::MAX).then_some(d))
        }
        _ => return Err(Stop::Absent),
    };
    let duration = duration.filter(|&d| d > 0).ok_or(Stop::Absent)?;
    if timescale == 0 {
        return Err(Stop::Absent);
    }
    let ms = u128::from(duration) * 1000 / u128::from(timescale);
    u64::try_from(ms)
        .ok()
        .filter(|&ms| (1..=MAX_MS).contains(&ms))
        .ok_or(Stop::Absent)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// Probe bytes, with only the first `resident` of them in memory.
    fn probe_with(file: &[u8], resident: usize) -> Probed {
        duration_ms(file.len() as u64, &mut |off, buf| {
            let Ok(off) = usize::try_from(off) else {
                return 0;
            };
            let end = (off + buf.len()).min(resident).min(file.len());
            let n = end.saturating_sub(off);
            buf[..n].copy_from_slice(&file[off..off + n]);
            n
        })
    }

    fn probe(file: &[u8]) -> Probed {
        probe_with(file, file.len())
    }

    /// An EBML element with an 8-byte size.
    fn el(id: &[u8], body: &[u8]) -> Vec<u8> {
        let mut v = id.to_vec();
        v.push(0x01);
        v.extend_from_slice(&(body.len() as u64).to_be_bytes()[1..]);
        v.extend_from_slice(body);
        v
    }

    fn mkv(info: &[u8], before_info: &[u8]) -> Vec<u8> {
        let mut file = el(&EBML.to_be_bytes(), &el(&[0x42, 0x82], b"matroska"));
        let mut seg = before_info.to_vec();
        seg.extend(el(&INFO.to_be_bytes(), info));
        seg.extend(el(&CLUSTER.to_be_bytes(), &[0; 64]));
        file.extend(el(&SEGMENT.to_be_bytes(), &seg));
        file
    }

    fn mp4_box_bytes(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        v.extend_from_slice(kind);
        v.extend_from_slice(body);
        v
    }

    fn mvhd_v0(timescale: u32, duration: u32) -> Vec<u8> {
        let mut b = vec![0, 0, 0, 0];
        b.extend([0; 8]);
        b.extend(timescale.to_be_bytes());
        b.extend(duration.to_be_bytes());
        b.extend([0; 80]);
        mp4_box_bytes(b"mvhd", &b)
    }

    fn mvhd_v1(timescale: u32, duration: u64) -> Vec<u8> {
        let mut b = vec![1, 0, 0, 0];
        b.extend([0; 16]);
        b.extend(timescale.to_be_bytes());
        b.extend(duration.to_be_bytes());
        b.extend([0; 80]);
        mp4_box_bytes(b"mvhd", &b)
    }

    #[test]
    fn matroska_reports_embedded_tracks_only_when_resident() {
        let mut audio = el(&[0x83], &[2]);
        audio.extend(el(&[0x86], b"A_AAC"));
        audio.extend(el(&[0x22, 0xB5, 0x9C], b"eng"));
        audio.extend(el(&[0x22, 0xB5, 0x9D], b"ru-RU"));
        let header = mkv(&[], &el(&[0x16, 0x54, 0xAE, 0x6B], &el(&[0xAE], &audio)));
        let read = |resident: usize| {
            matroska_tracks(header.len() as u64, &mut |off, out| {
                let start = off as usize;
                let end = (start + out.len()).min(resident);
                if end <= start {
                    return 0;
                }
                out[..end - start].copy_from_slice(&header[start..end]);
                end - start
            })
        };
        let tracks = read(header.len()).unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].kind, "audio");
        assert_eq!(tracks[0].codec.as_deref(), Some("A_AAC"));
        assert_eq!(tracks[0].language.as_deref(), Some("ru-RU"));
        assert!(read(16).is_none());
    }

    #[test]
    fn matroska_duration_with_default_and_custom_scale() {
        // 5400 s as an 8-byte float of 1 ms ticks.
        let info = el(&[0x44, 0x89], &5_400_000f64.to_be_bytes());
        let file = mkv(&info, &el(&[0xEC], &[0; 300]));
        assert_eq!(probe(&file), Probed::Ms(5_400_000));
        // A 4-byte float of 10 ms ticks (scale 10,000,000 ns), after other fields.
        let mut info = el(&[0x2A, 0xD7, 0xB1], &10_000_000u32.to_be_bytes());
        info.extend(el(&[0x4D, 0x80], b"muxer"));
        info.extend(el(&[0x44, 0x89], &360_000f32.to_be_bytes()));
        assert_eq!(probe(&mkv(&info, &[])), Probed::Ms(3_600_000));
    }

    #[test]
    fn matroska_without_info_or_duration_is_absent() {
        let no_duration = mkv(&el(&[0x4D, 0x80], b"muxer"), &[]);
        assert_eq!(probe(&no_duration), Probed::Absent);
        let zero_scale = mkv(&el(&[0x2A, 0xD7, 0xB1], &[0]), &[]);
        assert_eq!(probe(&zero_scale), Probed::Absent);
        let nan = mkv(&el(&[0x44, 0x89], &f64::NAN.to_be_bytes()), &[]);
        assert_eq!(probe(&nan), Probed::Absent);
        let negative = mkv(&el(&[0x44, 0x89], &(-5.0f64).to_be_bytes()), &[]);
        assert_eq!(probe(&negative), Probed::Absent);
    }

    #[test]
    fn mp4_mvhd_versions_at_the_start_and_the_end() {
        let ftyp = mp4_box_bytes(b"ftyp", b"isom\0\0\0\0isomavc1");
        let mut start = ftyp.clone();
        start.extend(mp4_box_bytes(b"moov", &mvhd_v0(600, 600 * 3723)));
        start.extend(mp4_box_bytes(b"mdat", &[0; 4096]));
        assert_eq!(probe(&start), Probed::Ms(3_723_000));

        let mut moov = mp4_box_bytes(b"iods", &[0; 16]);
        moov.extend(mvhd_v1(90_000, 90_000 * 5400 + 45_000));
        let mut end = ftyp;
        end.extend(mp4_box_bytes(b"mdat", &[0; 4096]));
        let moov_at = end.len();
        end.extend(mp4_box_bytes(b"moov", &moov));
        assert_eq!(probe(&end), Probed::Ms(5_400_500));
        // Only the head in memory: the moov at the end is not fetched for this.
        assert_eq!(probe_with(&end, moov_at), Probed::Later);
        assert_eq!(probe_with(&end, 0), Probed::Later);
    }

    #[test]
    fn mp4_unknown_or_zero_durations_are_absent() {
        let file = |mvhd: Vec<u8>| mp4_box_bytes(b"moov", &mvhd);
        assert_eq!(probe(&file(mvhd_v0(0, 10))), Probed::Absent);
        assert_eq!(probe(&file(mvhd_v0(1000, 0))), Probed::Absent);
        assert_eq!(probe(&file(mvhd_v0(1000, u32::MAX))), Probed::Absent);
        assert_eq!(probe(&file(mvhd_v1(1, u64::MAX))), Probed::Absent);
        assert_eq!(
            probe(&file(mvhd_v1(1, u64::MAX - 1))),
            Probed::Absent,
            "beyond 1000 h"
        );
        let mut v2 = mvhd_v0(1000, 1000);
        v2[8] = 2;
        assert_eq!(probe(&file(v2)), Probed::Absent);
        // A large-size box (size 1) is followed.
        let mut big = 1u32.to_be_bytes().to_vec();
        big.extend(b"free");
        big.extend(24u64.to_be_bytes());
        big.extend([0; 8]);
        big.extend(file(mvhd_v0(1000, 2500)));
        assert_eq!(probe(&big), Probed::Ms(2500));
    }

    #[test]
    fn other_files_are_absent() {
        assert_eq!(probe(b""), Probed::Absent);
        assert_eq!(probe(b"RIFF\0\0\0\0AVI LIST"), Probed::Absent);
        assert_eq!(probe(&[0x47; 188]), Probed::Absent, "MPEG-TS");
    }

    #[test]
    fn truncations_never_panic_and_never_invent_a_duration() {
        let info = el(&[0x44, 0x89], &5_400_000f64.to_be_bytes());
        let mkv = mkv(&info, &el(&[0xEC], &[0; 40]));
        let mut mp4 = mp4_box_bytes(b"ftyp", b"isom");
        mp4.extend(mp4_box_bytes(b"moov", &mvhd_v1(1000, 7000)));
        for (file, ms) in [(mkv, 5_400_000), (mp4, 7000)] {
            for n in 0..file.len() {
                // A shorter file is malformed (or not that container).
                assert_ne!(probe(&file[..n]), Probed::Later, "cut at {n}");
                // Bytes not in memory yet: try later, or the answer.
                let partial = probe_with(&file, n);
                assert!(
                    matches!(partial, Probed::Later) || partial == Probed::Ms(ms),
                    "{n}: {partial:?}"
                );
            }
        }
    }

    /// The committed seeds of the `container` fuzz target, decoded as the target
    /// does (claimed length, resident count, body), probe as their names say.
    #[test]
    fn fuzz_seeds_probe_as_named() {
        let dir =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fuzz/seeds/container");
        let expected = [
            ("mkv_f64", Probed::Ms(5_400_000)),
            ("mkv_scaled_f32", Probed::Ms(3_600_000)),
            ("mkv_partial", Probed::Later),
            ("mkv_seek_head_cues", Probed::Ms(5_400_000)),
            ("mp4_moov_first", Probed::Ms(3_723_000)),
            ("mp4_moov_last", Probed::Ms(7_200_000)),
            ("mp4_tail_not_resident", Probed::Later),
            ("mp4_claimed_longer", Probed::Ms(3_723_000)),
            ("not_media", Probed::Absent),
        ];
        for (name, want) in expected {
            let seed = std::fs::read(dir.join(name)).unwrap_or_default();
            let (head, body) = seed.split_at(10.min(seed.len()));
            assert_eq!(head.len(), 10, "{name}: missing seed");
            let claimed = u64::from_le_bytes(head[..8].try_into().unwrap_or_default());
            let resident = usize::from(u16::from_le_bytes([head[8], head[9]])).min(body.len());
            let got = duration_ms(claimed.max(body.len() as u64), &mut |off, buf| {
                let off = usize::try_from(off).unwrap_or(usize::MAX);
                let end = off.saturating_add(buf.len()).min(resident);
                let n = end.saturating_sub(off);
                if n > 0 {
                    buf[..n].copy_from_slice(&body[off..end]);
                }
                n
            });
            assert_eq!(got, want, "{name}");
        }
        // The stream-rate prober finds the Cues its SeekHead lists, 512 KiB up to
        // the Tags.
        let seed = std::fs::read(dir.join("mkv_seek_head_cues")).unwrap_or_default();
        let ix = crate::probe::index_range(seed.get(10..).unwrap_or_default(), 2 << 20);
        assert_eq!(
            ix.clone().map(|r| r.end - r.start),
            Some(512 << 10),
            "{ix:?}"
        );
    }

    #[test]
    fn hostile_sizes_are_bounded() {
        // A box claiming to be larger than the file, and one claiming size 4.
        let mut lie = u32::MAX.to_be_bytes().to_vec();
        lie.extend(b"ftyp");
        assert_eq!(probe(&lie), Probed::Absent);
        let mut tiny = 4u32.to_be_bytes().to_vec();
        tiny.extend(b"ftyp\0\0\0\0");
        assert_eq!(probe(&tiny), Probed::Absent);
        // Thousands of empty Void elements before Info: the walk gives up.
        let voids: Vec<u8> = (0..5000).flat_map(|_| [0xEC, 0x80]).collect();
        let file = mkv(&el(&[0x44, 0x89], &1000f64.to_be_bytes()), &voids);
        assert_eq!(probe(&file), Probed::Absent);
        // Unknown-size and 8-byte-maximum sizes.
        let mut unknown = EBML.to_be_bytes().to_vec();
        unknown.push(0xFF);
        assert_eq!(probe(&unknown), Probed::Absent);
        let mut huge = EBML.to_be_bytes().to_vec();
        huge.extend([0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFE]);
        assert_eq!(probe(&huge), Probed::Absent);
    }

    proptest! {
        #[test]
        fn garbage_never_panics(bytes in proptest::collection::vec(any::<u8>(), 0..512), resident in 0usize..600) {
            let _ = probe_with(&bytes, resident);
        }

        #[test]
        fn mangled_headers_never_panic(at in 0usize..200, value in any::<u8>(), cut in 0usize..400) {
            let info = el(&[0x44, 0x89], &5_400_000f64.to_be_bytes());
            let mut a = mkv(&info, &el(&[0xEC], &[0; 20]));
            let mut b = mp4_box_bytes(b"ftyp", b"isom");
            b.extend(mp4_box_bytes(b"moov", &mvhd_v0(1000, 7000)));
            for file in [&mut a, &mut b] {
                if let Some(x) = file.get_mut(at) {
                    *x = value;
                }
                let _ = probe(file);
                let _ = probe(&file[..cut.min(file.len())]);
                if let Probed::Ms(ms) = probe(file) {
                    prop_assert!((1..=MAX_MS).contains(&ms));
                }
            }
        }
    }
}

#[cfg(test)]
mod track_tests {
    use super::*;
    use std::io::Read;

    fn el(id: &[u8], payload: &[u8]) -> Vec<u8> {
        assert!(payload.len() < 127);
        [id, &[0x80 | payload.len() as u8], payload].concat()
    }

    fn header() -> Vec<u8> {
        let audio = [
            el(&[0xd7], &[5]),
            el(&[0x83], &[2]),
            el(&[0x86], b"A_EAC3"),
            el(&[0x22, 0xb5, 0x9c], b"eng"),
            el(&[0x22, 0xb5, 0x9d], b"fr-CA"),
            el(&[0x53, 0x6e], b"Commentary"),
        ]
        .concat();
        let subs = [
            el(&[0xd7], &[9]),
            el(&[0x83], &[17]),
            el(&[0x86], b"S_TEXT/UTF8"),
            el(&[0x88], &[0]),
            el(&[0x55, 0xaa], &[1]),
        ]
        .concat();
        let tracks = el(
            &[0x16, 0x54, 0xae, 0x6b],
            &[el(&[0xae], &audio), el(&[0xae], &subs)].concat(),
        );
        [
            el(&EBML.to_be_bytes(), &[]),
            el(&SEGMENT.to_be_bytes(), &tracks),
        ]
        .concat()
    }

    fn parse(bytes: &[u8], resident: usize) -> ProbedTracks {
        matroska_playback_tracks(bytes.len() as u64, &mut |off, out| {
            bytes[..resident]
                .get(off as usize..)
                .unwrap_or_default()
                .read(out)
                .unwrap_or_default()
        })
    }

    #[test]
    fn tracks_report_ids_languages_and_selection_flags() {
        let bytes = header();
        let ProbedTracks::Found(tracks) = parse(&bytes, bytes.len()) else {
            panic!("missing tracks")
        };
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].number, 5);
        assert_eq!(tracks[0].kind, TrackKind::Audio);
        assert_eq!(
            (&*tracks[0].codec, &*tracks[0].language),
            ("A_EAC3", "fr-CA")
        );
        assert_eq!(tracks[0].name.as_deref(), Some("Commentary"));
        assert!(tracks[0].default && !tracks[0].forced);
        assert_eq!(tracks[1].number, 9);
        assert_eq!(tracks[1].kind, TrackKind::Subtitle);
        assert!(!tracks[1].default && tracks[1].forced);
    }

    #[test]
    fn tracks_follow_a_seek_head_past_the_first_cluster() {
        let header = header();
        let ebml = el(&EBML.to_be_bytes(), &[]);
        let tracks = &header[ebml.len() + 5..];
        let cluster = el(&CLUSTER.to_be_bytes(), &[]);
        let seek_head = |offset| {
            let target = el(&[0x53, 0xab], &TRACKS.to_be_bytes());
            let position = el(&[0x53, 0xac], &[offset]);
            let entry = el(&[0x4d, 0xbb], &[target, position].concat());
            el(&SEEK_HEAD.to_be_bytes(), &entry)
        };
        let seek_head = seek_head((seek_head(0).len() + cluster.len()) as u8);
        let segment = el(
            &SEGMENT.to_be_bytes(),
            &[&seek_head[..], &cluster[..], tracks].concat(),
        );
        let indexed = [ebml, segment].concat();
        assert_eq!(parse(&indexed, indexed.len()), parse(&header, header.len()));
    }

    #[test]
    fn tracks_distinguish_missing_bytes_from_malformed_input() {
        let bytes = header();
        assert_eq!(parse(&bytes, bytes.len() - 3), ProbedTracks::Later);
        let invalid = el(&EBML.to_be_bytes(), &[]);
        assert_eq!(parse(&invalid, invalid.len()), ProbedTracks::Absent);
    }
}
