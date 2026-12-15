//! What a media file is, from the bytes of its header already in memory
//! (API-10, info only): the container by its signature, and the duration
//! the container header states. Never fetches; nothing in memory means
//! nothing known yet.

use seedpipe_types::FileIdx;

use crate::container::MediaTrack;

use crate::{
    TorrentHandle,
    container::{self, Probed},
};

/// Bytes of a file's start read to tell its container.
const HEAD: usize = 64;

/// A media file as far as its resident header tells.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct MediaInfo {
    /// Whether the file's first bytes are in memory (otherwise nothing below
    /// is known yet).
    pub header_resident: bool,
    /// The container by its signature: `matroska`, `webm`, `mp4`, `mov`,
    /// `mpegts`, `mpegps`, `avi`, `flv`, `ogg`, `asf`, `flac`, `mp3`, `wav`.
    pub container: Option<&'static str>,
    /// The duration the container header states, when it is in memory.
    pub duration_ms: Option<u64>,
    pub tracks: Option<Vec<MediaTrack>>,
}

/// The container a file starting with `head` is, by its signature.
pub(crate) fn container_kind(head: &[u8]) -> Option<&'static str> {
    let at = |offset: usize, magic: &[u8]| {
        head.get(offset..offset + magic.len())
            .is_some_and(|bytes| bytes == magic)
    };
    if at(0, &[0x1A, 0x45, 0xDF, 0xA3]) {
        // The EBML header names its DocType (0x4282) within its first bytes.
        let webm = head
            .windows(2)
            .position(|w| w == [0x42, 0x82])
            .and_then(|i| {
                // The size is a variable-length integer: its leading zeros
                // give its width.
                let width = head.get(i + 2)?.leading_zeros() as usize + 1;
                head.get(i + 2 + width..i + 6 + width)
            })
            .is_some_and(|doc| doc == b"webm");
        return Some(if webm { "webm" } else { "matroska" });
    }
    if at(4, b"ftyp") {
        return Some(if at(8, b"qt  ") { "mov" } else { "mp4" });
    }
    if at(4, b"moov") || at(4, b"mdat") || at(4, b"wide") || at(4, b"free") {
        return Some("mov");
    }
    if at(0, b"RIFF") && at(8, b"AVI ") {
        return Some("avi");
    }
    if at(0, b"RIFF") && at(8, b"WAVE") {
        return Some("wav");
    }
    let kinds: [(&[u8], &'static str); 6] = [
        (b"FLV", "flv"),
        (b"OggS", "ogg"),
        (b"fLaC", "flac"),
        (b"ID3", "mp3"),
        (&[0x00, 0x00, 0x01, 0xBA], "mpegps"),
        (&[0x30, 0x26, 0xB2, 0x75, 0x8E, 0x66, 0xCF, 0x11], "asf"),
    ];
    if let Some((_, kind)) = kinds.iter().find(|(magic, _)| at(0, magic)) {
        return Some(kind);
    }
    // MPEG-TS: a sync byte every 188 bytes (only the first is in `head`).
    (head.first() == Some(&0x47) && head.len() >= HEAD).then_some("mpegts")
}

impl TorrentHandle {
    /// What `file` is, from header bytes already in memory. `None` for a file
    /// this torrent does not have.
    pub fn media_info(&self, file: FileIdx) -> Option<MediaInfo> {
        let len = self.meta().file(file).filter(|f| !f.padding)?.len;
        let mut head = vec![0; HEAD.min(usize::try_from(len).unwrap_or(HEAD))];
        if head.is_empty() || self.copy_resident(file, 0, &mut head) < head.len() {
            return Some(MediaInfo::default());
        }
        let container = container_kind(&head);
        let mpeg_ts = container == Some("mpegts") && {
            let mut sync = [0u8; 1];
            len <= 188 || (self.copy_resident(file, 188, &mut sync) == 1 && sync[0] == 0x47)
        };
        let duration_ms =
            match container::duration_ms(len, &mut |off, buf| self.copy_resident(file, off, buf)) {
                Probed::Ms(ms) => Some(ms),
                Probed::Absent | Probed::Later => None,
            };
        let tracks = if matches!(container, Some("matroska" | "webm")) {
            container::matroska_tracks(len, &mut |off, buf| self.copy_resident(file, off, buf))
        } else {
            None
        };
        Some(MediaInfo {
            header_resident: true,
            container: container.filter(|kind| *kind != "mpegts" || mpeg_ts),
            duration_ms,
            tracks,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn padded(prefix: &[u8]) -> Vec<u8> {
        let mut head = prefix.to_vec();
        head.resize(HEAD, 0);
        head
    }

    #[test]
    fn signatures_name_their_containers() {
        let webm = padded(&[
            0x1A, 0x45, 0xDF, 0xA3, 0x9F, 0x42, 0x86, 0x81, 0x01, 0x42, 0x82, 0x84, b'w', b'e',
            b'b', b'm',
        ]);
        assert_eq!(container_kind(&webm), Some("webm"));
        let mkv = padded(&[0x1A, 0x45, 0xDF, 0xA3, 0x42, 0x82, 0x88, b'm', b'a', b't']);
        assert_eq!(container_kind(&mkv), Some("matroska"));
        // A DocType with an eight-byte size.
        let wide = padded(&[
            0x1A, 0x45, 0xDF, 0xA3, 0x42, 0x82, 0x01, 0, 0, 0, 0, 0, 0, 4, b'w', b'e', b'b', b'm',
        ]);
        assert_eq!(container_kind(&wide), Some("webm"));
        assert_eq!(container_kind(&padded(b"\0\0\0\x20ftypisom")), Some("mp4"));
        assert_eq!(container_kind(&padded(b"\0\0\0\x14ftypqt  ")), Some("mov"));
        assert_eq!(
            container_kind(&padded(b"RIFF\0\0\0\0AVI LIST")),
            Some("avi")
        );
        assert_eq!(container_kind(&padded(b"OggS")), Some("ogg"));
        assert_eq!(container_kind(&padded(&[0x47, 0x40])), Some("mpegts"));
        assert_eq!(container_kind(&padded(b"Hello, world")), None);
        assert_eq!(container_kind(b"\x47"), None, "too short to tell a TS file");
        assert_eq!(container_kind(&[]), None);
    }
}
