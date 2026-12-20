//! Clear-key Apple SAMPLE-AES for MPEG-2 TS (Apple "MPEG-2 Stream Encryption Format for HTTP
//! Live Streaming").
//!
//! The shim proxy already fetches each live segment and its 16-byte key before serving it; this
//! module turns a SAMPLE-AES-encrypted transport segment into clear MPEG-TS in memory. It
//! handles the protected-block layouts the specification defines for H.264 (NAL units of type 1
//! and 5, 10% skip encryption), AAC (ADTS frames), AC-3 and E-AC-3 frames, parsing the PMT to
//! identify each elementary stream. HEVC and unlisted codecs are refused rather than served as
//! garbage.
//!
//! IPv4/TS parsing here is deliberately small and self-contained: the segment is a live HLS
//! transport stream, not a general-purpose demuxer. Every malformed length or syncword fails
//! closed (the caller answers 502) instead of leaving encrypted bytes to the decoder.

use std::collections::HashMap;

use aes::Aes128;
use cbc::cipher::{block_padding::NoPadding, BlockDecryptMut, KeyIvInit};
use cbc::Decryptor as CbcDecryptor;

const TS_PACKET: usize = 188;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StreamKind {
    H264,
    Hevc,
    Aac,
    Ac3,
    Eac3,
}

/// Decrypt a whole clear-key SAMPLE-AES MPEG-TS segment. `None` means the segment could not be
/// parsed or contains a protected stream layout this module does not implement (HEVC, a missing
/// PAT/PMT, a malformed syncframe); the caller must not serve encrypted bytes as playable.
pub(super) fn decrypt_ts(key: &[u8], iv: &[u8; 16], data: &[u8]) -> Option<Vec<u8>> {
    let key: [u8; 16] = key.try_into().ok()?;
    if data.is_empty() || data.len() % TS_PACKET != 0 || data[0] != 0x47 {
        return None;
    }
    let kinds = parse_pids(data)?;
    if kinds.is_empty() {
        return None;
    }
    let mut out = data.to_vec();
    let mut pending: HashMap<u16, Pending> = HashMap::new();

    for (index, packet) in data.chunks_exact(TS_PACKET).enumerate() {
        if packet[0] != 0x47 {
            return None;
        }
        let pid = (u16::from(packet[1] & 0x1f) << 8) | u16::from(packet[2]);
        let Some(&kind) = kinds.get(&pid) else { continue };
        let pusi = packet[1] & 0x40 != 0;
        let offset = payload_offset(packet)?;
        let payload = &packet[offset..];
        if payload.is_empty() {
            continue;
        }
        let base = index * TS_PACKET + offset;
        let is_pes_start = pusi && payload.len() >= 6 && payload[..3] == [0, 0, 1];
        if is_pes_start {
            if let Some(previous) = pending.remove(&pid) {
                flush(&mut out, previous, &key, iv)?;
            }
            let (header_len, expected) = pes_header(payload)?;
            if header_len > payload.len() {
                return None;
            }
            let body = &payload[header_len..];
            let mut entry = Pending {
                kind,
                buf: Vec::with_capacity(body.len().max(expected.unwrap_or(0))),
                spans: Vec::new(),
                expected,
            };
            if !body.is_empty() {
                entry.buf.extend_from_slice(body);
                entry.spans.push((base + header_len, body.len()));
            }
            pending.insert(pid, entry);
        } else if let Some(entry) = pending.get_mut(&pid) {
            if !pusi && entry.buf.len() < entry.expected.unwrap_or(usize::MAX).saturating_add(0) {
                entry.buf.extend_from_slice(payload);
                entry.spans.push((base, payload.len()));
            } else if pusi {
                // A PES start that is not 00 00 01 means the stream is not MPEG-2 PES; refuse.
                return None;
            }
        } else {
            // Elementary-stream bytes before any PES start: the segment began mid-packet.
            return None;
        }
    }
    for (_, entry) in pending {
        flush(&mut out, entry, &key, iv)?;
    }
    Some(out)
}

struct Pending {
    kind: StreamKind,
    buf: Vec<u8>,
    /// `(offset in the TS output, length)` of each contiguous TS payload run in `buf`.
    spans: Vec<(usize, usize)>,
    expected: Option<usize>,
}

fn flush(out: &mut [u8], mut entry: Pending, key: &[u8; 16], iv: &[u8; 16]) -> Option<()> {
    if let Some(expected) = entry.expected {
        if entry.buf.len() < expected {
            return None;
        }
        entry.buf.truncate(expected);
    }
    let plain = match entry.kind {
        StreamKind::H264 => decrypt_h264_es(&entry.buf, key, iv)?,
        StreamKind::Hevc => return None,
        StreamKind::Aac => decrypt_aac_frames(&entry.buf, key, iv)?,
        StreamKind::Ac3 => decrypt_ac3_frames(&entry.buf, key, iv, false)?,
        StreamKind::Eac3 => decrypt_ac3_frames(&entry.buf, key, iv, true)?,
    };
    if plain.len() != entry.buf.len() {
        return None;
    }
    let mut source = 0usize;
    for (offset, length) in entry.spans {
        if offset + length > out.len() {
            return None;
        }
        if source < plain.len() {
            let take = (plain.len() - source).min(length);
            out[offset..offset + take].copy_from_slice(&plain[source..source + take]);
            source += take;
            if take < length {
                // Removing emulation-prevention bytes from an H.264 NAL can shorten the PES
                // payload; legal zero padding fills the rest of the fixed TS payload.
                out[offset + take..offset + length].fill(0);
            }
        } else {
            out[offset..offset + length].fill(0);
        }
    }
    if source != plain.len() {
        return None;
    }
    Some(())
}

/// Offset of the payload inside one 188-byte TS packet, honouring the adaptation field.
fn payload_offset(packet: &[u8]) -> Option<usize> {
    let afc = (packet[3] >> 4) & 3;
    if afc == 0 || afc == 2 {
        return None; // reserved or adaptation-only: no payload
    }
    if afc == 1 {
        return Some(4);
    }
    let length = usize::from(packet[4]);
    let offset = 5 + length;
    (offset <= TS_PACKET).then_some(offset)
}

/// Parse PAT and PMT from one contiguous segment, returning its encrypted elementary-stream
/// PIDs and what each carries.
fn parse_pids(data: &[u8]) -> Option<HashMap<u16, StreamKind>> {
    let mut pmt_pid = None;
    for packet in data.chunks_exact(TS_PACKET) {
        if packet[0] != 0x47 {
            return None;
        }
        let pid = (u16::from(packet[1] & 0x1f) << 8) | u16::from(packet[2]);
        if packet[1] & 0x40 == 0 || pid != 0 {
            continue;
        }
        let offset = payload_offset(packet)?;
        let payload = &packet[offset..];
        if payload.is_empty() {
            continue;
        }
        let pointer = usize::from(payload[0]);
        let section = payload.get(1 + pointer..)?;
        if section.len() < 8 || section[0] != 0x00 {
            continue;
        }
        let section_length = (usize::from(section[1] & 0x0f) << 8) | usize::from(section[2]);
        if section_length < 9 || 3 + section_length > section.len() {
            return None;
        }
        let end = 3 + section_length - 4;
        let mut p = 8usize;
        while p + 4 <= end {
            let program = (u16::from(section[p]) << 8) | u16::from(section[p + 1]);
            let map_pid = (u16::from(section[p + 2] & 0x1f) << 8) | u16::from(section[p + 3]);
            if program != 0 {
                pmt_pid = Some(map_pid);
                break;
            }
            p += 4;
        }
        if pmt_pid.is_some() {
            break;
        }
    }
    let pmt_pid = pmt_pid?;
    for packet in data.chunks_exact(TS_PACKET) {
        let pid = (u16::from(packet[1] & 0x1f) << 8) | u16::from(packet[2]);
        if packet[1] & 0x40 == 0 || pid != pmt_pid {
            continue;
        }
        let offset = payload_offset(packet)?;
        let payload = &packet[offset..];
        if payload.is_empty() {
            continue;
        }
        let pointer = usize::from(payload[0]);
        let section = payload.get(1 + pointer..)?;
        if section.len() < 12 || section[0] != 0x02 {
            continue;
        }
        let section_length = (usize::from(section[1] & 0x0f) << 8) | usize::from(section[2]);
        if section_length < 13 || 3 + section_length > section.len() {
            return None;
        }
        let end = 3 + section_length - 4;
        let program_info_len =
            (usize::from(section[10] & 0x0f) << 8) | usize::from(section[11]);
        let mut p = 12 + program_info_len;
        let mut kinds = HashMap::new();
        while p + 5 <= end {
            let stream_type = section[p];
            let es_pid = (u16::from(section[p + 1] & 0x1f) << 8) | u16::from(section[p + 2]);
            let es_info_len = (usize::from(section[p + 3] & 0x0f) << 8)
                | usize::from(section[p + 4]);
            let kind = match stream_type {
                0x1b => Some(StreamKind::H264),
                0x24 => Some(StreamKind::Hevc),
                0x0f => Some(StreamKind::Aac),
                0x81 => Some(StreamKind::Ac3),
                0x87 => Some(StreamKind::Eac3),
                _ => None,
            };
            if let Some(kind) = kind {
                kinds.insert(es_pid, kind);
            }
            p += 5 + es_info_len;
        }
        return Some(kinds);
    }
    None
}

/// `(header_len, expected body length)` of one MPEG-2 PES payload.
fn pes_header(payload: &[u8]) -> Option<(usize, Option<usize>)> {
    if payload.len() < 6 || payload[..3] != [0, 0, 1] {
        return None;
    }
    let packet_len = (usize::from(payload[4]) << 8) | usize::from(payload[5]);
    let header_len = if payload.len() >= 9 && payload[6] & 0xc0 == 0x80 {
        9 + usize::from(payload[8])
    } else {
        return None;
    };
    let expected = if packet_len == 0 {
        None
    } else {
        let total = 6 + packet_len;
        Some(total.checked_sub(header_len)?)
    };
    Some((header_len, expected))
}

fn decrypt_blocks(key: &[u8; 16], iv: &[u8; 16], blocks: &mut [u8]) -> Option<()> {
    if blocks.is_empty() {
        return Some(());
    }
    if blocks.len() % 16 != 0 {
        return None;
    }
    let mut buf = blocks.to_vec();
    let n = CbcDecryptor::<Aes128>::new(key.into(), iv.into())
        .decrypt_padded_mut::<NoPadding>(&mut buf)
        .ok()?
        .len();
    if n != blocks.len() {
        return None;
    }
    blocks.copy_from_slice(&buf[..n]);
    Some(())
}

/// Undo one layer of H.264 start-code emulation prevention (`00 00 03 xx` -> `00 00 xx`).
fn remove_scep3(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut i = 0usize;
    while i < nal.len() {
        if i + 3 < nal.len()
            && nal[i] == 0
            && nal[i + 1] == 0
            && nal[i + 2] == 3
            && nal[i + 3] <= 3
        {
            out.push(0);
            out.push(0);
            i += 3;
        } else {
            out.push(nal[i]);
            i += 1;
        }
    }
    out
}

fn next_start_code(data: &[u8], from: usize) -> usize {
    let mut p = from;
    while p + 3 <= data.len() {
        if data[p] == 0 && data[p + 1] == 0 {
            if data[p + 2] == 1 {
                return p;
            }
            if p + 4 <= data.len() && data[p + 2] == 0 && data[p + 3] == 1 {
                return p;
            }
        }
        p += 1;
    }
    data.len()
}

/// Decrypt one H.264 Annex-B access unit's NAL units: type 1 and 5 larger than 48 bytes carry
/// a 32-byte clear leader followed by 16-byte encrypted blocks separated by 144 clear bytes.
fn decrypt_h264_es(input: &[u8], key: &[u8; 16], iv: &[u8; 16]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0usize;
    while i < input.len() {
        let starts = input[i..].starts_with(&[0, 0, 0, 1])
            || input[i..].starts_with(&[0, 0, 1]);
        if !starts {
            out.push(input[i]);
            i += 1;
            continue;
        }
        let start_len = if input[i..].starts_with(&[0, 0, 0, 1]) { 4 } else { 3 };
        let nal_start = i + start_len;
        let next = next_start_code(input, nal_start);
        if nal_start >= next {
            out.extend_from_slice(&input[i..next]);
            i = next;
            continue;
        }
        let nal = &input[nal_start..next];
        let nal_type = nal[0] & 0x1f;
        if (nal_type == 1 || nal_type == 5) && nal.len() > 48 {
            let mut clear = remove_scep3(nal);
            let mut offsets = Vec::new();
            let mut pos = 32usize;
            while pos < clear.len() {
                let remaining = clear.len() - pos;
                if remaining > 16 {
                    offsets.push(pos);
                    pos += 16;
                }
                let skip = (clear.len() - pos).min(144);
                pos += skip;
            }
            if !offsets.is_empty() {
                let mut blocks = Vec::with_capacity(offsets.len() * 16);
                for &offset in &offsets {
                    blocks.extend_from_slice(&clear[offset..offset + 16]);
                }
                decrypt_blocks(key, iv, &mut blocks)?;
                for (index, &offset) in offsets.iter().enumerate() {
                    clear[offset..offset + 16]
                        .copy_from_slice(&blocks[index * 16..index * 16 + 16]);
                }
            }
            out.extend_from_slice(&input[i..nal_start]);
            out.extend_from_slice(&clear);
        } else {
            out.extend_from_slice(&input[i..next]);
        }
        i = next;
    }
    Some(out)
}

/// Decrypt ADTS AAC frames in one PES payload.
fn decrypt_aac_frames(payload: &[u8], key: &[u8; 16], iv: &[u8; 16]) -> Option<Vec<u8>> {
    let mut out = payload.to_vec();
    let mut pos = 0usize;
    while pos < out.len() {
        if pos + 7 > out.len() || out[pos] != 0xff || out[pos + 1] & 0xf6 != 0xf0 {
            return None;
        }
        let header_len = if out[pos + 1] & 1 == 1 { 7 } else { 9 };
        if pos + header_len > out.len() {
            return None;
        }
        let frame_len = ((usize::from(out[pos + 3]) & 0x03) << 11)
            | (usize::from(out[pos + 4]) << 3)
            | (usize::from(out[pos + 5]) >> 5);
        if frame_len < header_len || pos + frame_len > out.len() {
            return None;
        }
        let clear_leader = header_len + 16;
        if frame_len > clear_leader {
            let encrypted_len = ((frame_len - clear_leader) / 16) * 16;
            if encrypted_len > 0 {
                let start = pos + clear_leader;
                decrypt_blocks(key, iv, &mut out[start..start + encrypted_len])?;
            }
        }
        pos += frame_len;
    }
    Some(out)
}

/// Decrypt AC-3 / E-AC-3 frames in one PES payload. AC-3 resets the CBC IV at each syncframe;
/// E-AC-3 chains across syncframes inside the audio frame (one PES payload here).
fn decrypt_ac3_frames(
    payload: &[u8],
    key: &[u8; 16],
    iv: &[u8; 16],
    enhanced: bool,
) -> Option<Vec<u8>> {
    let mut out = payload.to_vec();
    let mut pos = 0usize;
    let mut chain: Vec<(usize, usize)> = Vec::new();
    while pos < out.len() {
        if pos + 6 > out.len() || out[pos] != 0x0b || out[pos + 1] != 0x77 {
            return None;
        }
        let frame_len = if enhanced {
            if pos + 4 > out.len() {
                return None;
            }
            let frmsiz = ((usize::from(out[pos + 2]) & 0x07) << 8) | usize::from(out[pos + 3]);
            (frmsiz + 1) * 2
        } else {
            if pos + 6 > out.len() {
                return None;
            }
            let fscod = usize::from(out[pos + 4] >> 6);
            let frmsizecod = usize::from(out[pos + 4] & 0x3f);
            let words = *AC3_FRAME_WORDS.get(frmsizecod)?.get(fscod)?;
            usize::from(words) * 2
        };
        if frame_len < 6 || pos + frame_len > out.len() {
            return None;
        }
        let clear_leader = 16usize;
        if frame_len > clear_leader {
            let encrypted_len = ((frame_len - clear_leader) / 16) * 16;
            if encrypted_len > 0 {
                let start = pos + clear_leader;
                if enhanced {
                    chain.push((start, encrypted_len));
                } else {
                    decrypt_blocks(key, iv, &mut out[start..start + encrypted_len])?;
                }
            }
        }
        pos += frame_len;
    }
    if !chain.is_empty() {
        let mut blocks = Vec::with_capacity(chain.iter().map(|&(_, n)| n).sum());
        for &(start, len) in &chain {
            blocks.extend_from_slice(&out[start..start + len]);
        }
        decrypt_blocks(key, iv, &mut blocks)?;
        let mut cursor = 0usize;
        for &(start, len) in &chain {
            out[start..start + len].copy_from_slice(&blocks[cursor..cursor + len]);
            cursor += len;
        }
    }
    Some(out)
}

/// AC-3 frame size in 16-bit words for `frmsizecod` (0..=37), indexed by `fscod` (48, 44.1,
/// 32 kHz), from ATSC A/52's standard frame-size table.
const AC3_FRAME_WORDS: [[u16; 3]; 38] = [
    [64, 69, 96], [64, 70, 96], [80, 87, 120], [80, 88, 120],
    [96, 104, 144], [96, 105, 144], [112, 121, 168], [112, 122, 168],
    [128, 139, 192], [128, 140, 192], [160, 174, 240], [160, 175, 240],
    [192, 208, 288], [192, 209, 288], [224, 243, 336], [224, 244, 336],
    [256, 278, 384], [256, 279, 384], [320, 348, 480], [320, 349, 480],
    [384, 417, 576], [384, 418, 576], [448, 487, 672], [448, 488, 672],
    [512, 557, 768], [512, 558, 768], [640, 696, 960], [640, 697, 960],
    [768, 835, 1152], [768, 836, 1152], [896, 975, 1344], [896, 976, 1344],
    [1024, 1114, 1536], [1024, 1115, 1536], [1152, 1253, 1728], [1152, 1254, 1728],
    [1280, 1393, 1920], [1280, 1394, 1920],
];

#[cfg(test)]
mod tests {
    use super::*;
    use cbc::cipher::BlockEncryptMut;
    use cbc::Encryptor as CbcEncryptor;

    fn encrypt_blocks(key: &[u8; 16], iv: &[u8; 16], blocks: &mut [u8]) {
        let out = CbcEncryptor::<Aes128>::new(key.into(), iv.into())
            .encrypt_padded_vec_mut::<NoPadding>(blocks);
        blocks.copy_from_slice(&out);
    }

    fn apply_scep3(nal: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(nal.len() + 4);
        let mut zeros = 0usize;
        for &byte in nal {
            if zeros >= 2 && byte <= 3 {
                out.push(3);
                zeros = 0;
            }
            out.push(byte);
            if byte == 0 {
                zeros += 1;
            } else {
                zeros = 0;
            }
        }
        out
    }

    fn encrypt_h264_nal(clear: &[u8], key: &[u8; 16], iv: &[u8; 16]) -> Vec<u8> {
        let mut enc = clear.to_vec();
        let mut offsets = Vec::new();
        let mut pos = 32usize;
        while pos < enc.len() {
            let remaining = enc.len() - pos;
            if remaining > 16 {
                offsets.push(pos);
                pos += 16;
            }
            pos += (enc.len() - pos).min(144);
        }
        let mut blocks = Vec::new();
        for &offset in &offsets {
            blocks.extend_from_slice(&enc[offset..offset + 16]);
        }
        encrypt_blocks(key, iv, &mut blocks);
        for (index, &offset) in offsets.iter().enumerate() {
            enc[offset..offset + 16].copy_from_slice(&blocks[index * 16..index * 16 + 16]);
        }
        apply_scep3(&enc)
    }

    fn adts_frame(header: [u8; 7], body: &[u8]) -> Vec<u8> {
        let mut frame = Vec::with_capacity(7 + body.len());
        frame.extend_from_slice(&header);
        frame.extend_from_slice(body);
        frame
    }

    fn ts_packet(pid: u16, pusi: bool, payload: &[u8]) -> Vec<u8> {
        assert!(payload.len() <= 184);
        let mut packet = vec![0xFFu8; TS_PACKET];
        packet[0] = 0x47;
        packet[1] = ((pid >> 8) as u8 & 0x1f) | if pusi { 0x40 } else { 0 };
        packet[2] = pid as u8;
        if payload.len() == 184 {
            packet[3] = 0x10;
            packet[4..].copy_from_slice(payload);
        } else {
            packet[3] = 0x30; // adaptation field + payload
            let adaptation_len = 183 - payload.len();
            packet[4] = adaptation_len as u8;
            if adaptation_len > 0 {
                packet[5] = 0x00; // flags; stuffing follows
            }
            let start = 5 + adaptation_len;
            packet[start..start + payload.len()].copy_from_slice(payload);
        }
        packet
    }

    fn pes_packets(pid: u16, stream_id: u8, body: &[u8]) -> Vec<u8> {
        let packet_len = 3 + body.len();
        let mut pes = vec![
            0, 0, 1,
            stream_id,
            (packet_len >> 8) as u8,
            packet_len as u8,
            0x80,
            0x80,
            0x00,
        ];
        pes.extend_from_slice(body);
        let mut out = Vec::new();
        for (index, chunk) in pes.chunks(184).enumerate() {
            out.extend_from_slice(&ts_packet(pid, index == 0, chunk));
        }
        out
    }

    fn pat_packet(pmt_pid: u16) -> Vec<u8> {
        let section_len = 13u16;
        let mut section = vec![0x00, 0xB0 | (section_len >> 8) as u8, section_len as u8];
        section.extend_from_slice(&[0, 1, 0xC1, 0, 0]);
        section.extend_from_slice(&[0, 1, 0xE0 | (pmt_pid >> 8) as u8, pmt_pid as u8]);
        section.extend_from_slice(&[0, 0, 0, 0]);
        let mut payload = vec![0u8]; // pointer field
        payload.extend_from_slice(&section);
        ts_packet(0, true, &payload)
    }

    fn pmt_packet(pmt_pid: u16, entries: &[(u8, u16)]) -> Vec<u8> {
        let section_len = (13 + 5 * entries.len()) as u16;
        let mut section = vec![0x02, 0xB0 | (section_len >> 8) as u8, section_len as u8];
        section.extend_from_slice(&[0, 1, 0xC1, 0, 0]);
        section.extend_from_slice(&[0xE1, 0x00, 0xF0, 0x00]);
        for &(stream_type, pid) in entries {
            section.extend_from_slice(&[
                stream_type,
                0xE0 | (pid >> 8) as u8,
                pid as u8,
                0xF0,
                0x00,
            ]);
        }
        section.extend_from_slice(&[0, 0, 0, 0]);
        let mut payload = vec![0u8];
        payload.extend_from_slice(&section);
        ts_packet(pmt_pid, true, &payload)
    }

    fn collect_pes_body(ts: &[u8], pid: u16) -> Vec<u8> {
        let mut payload = Vec::new();
        for packet in ts.chunks_exact(TS_PACKET) {
            let p = (u16::from(packet[1] & 0x1f) << 8) | u16::from(packet[2]);
            if p != pid {
                continue;
            }
            let offset = payload_offset(packet).unwrap();
            payload.extend_from_slice(&packet[offset..]);
        }
        payload[9..].to_vec()
    }

    #[test]
    fn scep_removal_only_undoes_emulation_prevention() {
        assert_eq!(remove_scep3(&[0, 0, 3, 1, 0, 0, 3, 4]), vec![0, 0, 1, 0, 0, 3, 4]);
    }

    #[test]
    fn a_sample_aes_ts_segment_decrypts_video_nal_and_aac_frame() {
        let key: [u8; 16] = [0x11; 16];
        let iv: [u8; 16] = [0x22; 16];
        let clear_nal_body: Vec<u8> = (0..120).map(|i| ((i * 7) % 251 + 1) as u8).collect();
        let mut clear_nal = vec![0x65];
        clear_nal.extend_from_slice(&clear_nal_body);
        let encrypted_nal = encrypt_h264_nal(&clear_nal, &key, &iv);
        let mut video_body = vec![0, 0, 0, 1];
        video_body.extend_from_slice(&encrypted_nal);
        let video_ts = pes_packets(0x100, 0xE0, &video_body);

        let mut clear_aac_body = Vec::new();
        clear_aac_body.extend_from_slice(&[0x10; 16]);
        clear_aac_body.extend_from_slice(&[0x30; 32]);
        clear_aac_body.extend_from_slice(&[0x40; 3]);
        let frame_len = 7 + clear_aac_body.len();
        let header = [
            0xFF,
            0xF1,
            0x50,
            0x80 | (((frame_len >> 11) & 3) as u8),
            ((frame_len >> 3) & 0xff) as u8,
            (((frame_len & 7) << 5) | 0x1f) as u8,
            0xFC,
        ];
        let mut encrypted_aac = clear_aac_body.clone();
        encrypt_blocks(&key, &iv, &mut encrypted_aac[16..48]);
        let clear_aac = adts_frame(header, &clear_aac_body);
        let encrypted_aac_frame = adts_frame(header, &encrypted_aac);
        let audio_ts = pes_packets(0x101, 0xC0, &encrypted_aac_frame);

        let mut ts = pat_packet(0x1000);
        ts.extend_from_slice(&pmt_packet(0x1000, &[(0x1b, 0x100), (0x0f, 0x101)]));
        ts.extend_from_slice(&video_ts);
        ts.extend_from_slice(&audio_ts);

        let out = decrypt_ts(&key, &iv, &ts).expect("decrypts the sample-aes segment");
        assert_eq!(out.len(), ts.len());
        assert!(out.chunks_exact(TS_PACKET).all(|p| p[0] == 0x47));
        let video_plain = collect_pes_body(&out, 0x100);
        let mut expected_nal = vec![0, 0, 0, 1];
        expected_nal.extend_from_slice(&clear_nal);
        assert!(video_plain.starts_with(&expected_nal), "video NAL decrypted");
        let audio_plain = collect_pes_body(&out, 0x101);
        assert!(audio_plain.starts_with(&clear_aac), "AAC frame decrypted");
    }

    #[test]
    fn a_hevc_sample_aes_segment_is_refused() {
        let key = [0x11; 16];
        let iv = [0x22; 16];
        let mut ts = pat_packet(0x1000);
        ts.extend_from_slice(&pmt_packet(0x1000, &[(0x24, 0x200)]));
        let body = vec![0u8; 32];
        ts.extend_from_slice(&pes_packets(0x200, 0xE0, &body));
        assert!(decrypt_ts(&key, &iv, &ts).is_none());
    }
}
