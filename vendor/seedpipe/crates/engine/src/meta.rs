//! Torrent metadata: the file table, piece hashes and geometry.

use std::sync::Arc;

use librqbit_bencode::ByteBuf;
use librqbit_core::torrent_metainfo::{TorrentMetaV1Info, torrent_from_bytes};
use librqbit_sha1_wrapper::{ISha1, Sha1};
use seedpipe_types::{FileIdx, Geometry, PieceIdx};
use seedpipe_wire::Id20;

#[derive(Debug, thiserror::Error)]
pub enum MetaError {
    #[error("not a valid torrent: {0}")]
    Decode(String),
    #[error("invalid torrent: {0}")]
    Invalid(String),
    #[error("metadata does not match the info hash")]
    HashMismatch,
}

/// One file of the torrent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileInfo {
    /// Path components below the torrent's name.
    pub path: Vec<String>,
    pub len: u64,
    /// Offset of the file's first byte in the torrent.
    pub offset: u64,
    /// BEP 47 padding file: not shown, never streamed.
    pub padding: bool,
}

/// Parsed, validated metadata. Shared by the actor, readers and HTTP.
#[derive(Debug)]
pub struct Meta {
    pub info_hash: Id20,
    pub name: String,
    pub geometry: Arc<Geometry>,
    pub files: Vec<FileInfo>,
    hashes: Box<[[u8; 20]]>,
    /// The raw info dictionary (served to peers over ut_metadata later).
    pub info_bytes: Box<[u8]>,
    pub trackers: Vec<String>,
    /// BEP 27: peers come from the torrent's trackers only (no DHT).
    pub private: bool,
}

impl Meta {
    /// Parse a `.torrent` file.
    pub fn from_torrent(bytes: &[u8]) -> Result<Self, MetaError> {
        let t = torrent_from_bytes(bytes).map_err(|e| MetaError::Decode(e.to_string()))?;
        let trackers = t
            .iter_announce()
            .filter_map(|u| std::str::from_utf8(u.as_ref()).ok().map(str::to_owned))
            .collect();
        Self::build(t.info_hash, t.info.raw_bytes.as_ref(), trackers)
    }

    /// Build from an info dictionary fetched over ut_metadata; checks the hash.
    pub fn from_info(
        info_hash: Id20,
        info: &[u8],
        trackers: Vec<String>,
    ) -> Result<Self, MetaError> {
        let mut h = Sha1::new();
        h.update(info);
        if Id20::new(h.finish()) != info_hash {
            return Err(MetaError::HashMismatch);
        }
        Self::build(info_hash, info, trackers)
    }

    fn build(info_hash: Id20, info: &[u8], trackers: Vec<String>) -> Result<Self, MetaError> {
        let parsed: TorrentMetaV1Info<ByteBuf<'_>> =
            librqbit_bencode::from_bytes(info).map_err(|e| MetaError::Decode(e.to_string()))?;
        let piece_len = parsed.piece_length;
        let private = parsed.private;
        let pieces = parsed.pieces.as_ref().to_vec();
        // Check the geometry with our own checked arithmetic first: the
        // dependency's `validate` divides by the piece length and sums file
        // lengths unchecked, so a hostile info dict could panic it.
        let raw_lens: Vec<u64> = match (parsed.length, parsed.files.as_ref()) {
            (Some(len), None) => vec![len],
            (None, Some(fs)) => fs.iter().map(|f| f.length).collect(),
            _ => {
                return Err(MetaError::Invalid(
                    "needs exactly one of length or files".into(),
                ));
            }
        };
        Geometry::new(piece_len, &raw_lens).map_err(|e| MetaError::Invalid(format!("{e:?}")))?;
        let valid = parsed
            .validate()
            .map_err(|e| MetaError::Invalid(e.to_string()))?;
        let name = valid.name().map(|n| n.into_owned()).unwrap_or_default();
        let mut files = Vec::new();
        let mut offset = 0u64;
        for f in valid.iter_file_details() {
            files.push(FileInfo {
                path: f.filename.to_vec(),
                len: f.len,
                offset,
                padding: f.attrs().padding,
            });
            offset += f.len;
        }
        let lens: Vec<u64> = files.iter().map(|f| f.len).collect();
        let geometry =
            Geometry::new(piece_len, &lens).map_err(|e| MetaError::Invalid(format!("{e:?}")))?;
        let (hashes, rest) = pieces.as_chunks::<20>();
        if !rest.is_empty() || hashes.len() != geometry.num_pieces() as usize {
            return Err(MetaError::Invalid("piece hash count does not match".into()));
        }
        let hashes = Box::from(hashes);
        Ok(Self {
            info_hash,
            name,
            geometry: Arc::new(geometry),
            files,
            hashes,
            info_bytes: info.into(),
            trackers,
            private,
        })
    }

    pub fn piece_hash(&self, p: PieceIdx) -> Option<&[u8; 20]> {
        self.hashes.get(p.usize())
    }

    pub fn file(&self, f: FileIdx) -> Option<&FileInfo> {
        self.files.get(f.0 as usize)
    }

    /// The largest non-padding file (what `--largest` streams).
    pub fn largest_file(&self) -> Option<FileIdx> {
        self.files
            .iter()
            .enumerate()
            .filter(|(_, f)| !f.padding)
            .max_by_key(|(_, f)| f.len)
            .map(|(i, _)| FileIdx(i as u32))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(piece_len: u32, body: &str, extra: &str) -> Vec<u8> {
        format!(
            "d{body}4:name1:x12:piece lengthi{piece_len}e6:pieces20:aaaaaaaaaaaaaaaaaaaa{extra}e"
        )
        .into_bytes()
    }

    fn build(bytes: &[u8]) -> Result<Meta, MetaError> {
        Meta::build(Id20::new([0; 20]), bytes, vec![])
    }

    #[test]
    fn zero_piece_length_is_rejected_not_a_panic() {
        let r = build(&info(0, "6:lengthi10e", ""));
        assert!(matches!(r, Err(MetaError::Invalid(_))), "{r:?}");
    }

    #[test]
    fn overflowing_file_lengths_are_rejected() {
        let half = u64::MAX / 2 + 1;
        let body = format!("5:filesld6:lengthi{half}e4:pathl1:aeed6:lengthi{half}e4:pathl1:beee");
        let r = build(&info(16384, &body, ""));
        assert!(matches!(r, Err(MetaError::Invalid(_))), "{r:?}");
    }

    #[test]
    fn length_and_files_together_are_rejected() {
        let r = build(&info(
            16384,
            "5:filesld6:lengthi1e4:pathl1:aeee6:lengthi1e",
            "",
        ));
        assert!(matches!(r, Err(MetaError::Invalid(_))), "{r:?}");
    }

    #[test]
    fn private_flag_is_kept() {
        let public = build(&info(16384, "6:lengthi10e", "")).unwrap();
        assert!(!public.private);
        let private = build(&info(16384, "6:lengthi10e", "7:privatei1e")).unwrap();
        assert!(private.private);
    }
}
