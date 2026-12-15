use std::ops::Range;

use crate::{BLOCK_LEN, BlockKey, FileIdx, PieceIdx, SLAB_LEN};

/// Half-open byte range `[start, end)` in torrent (not file) coordinates.
#[derive(Copy, Clone, Eq, PartialEq, Debug, Default)]
pub struct ByteRange {
    pub start: u64,
    pub end: u64,
}

impl ByteRange {
    pub const fn new(start: u64, end: u64) -> Self {
        Self { start, end }
    }
    pub const fn len(&self) -> u64 {
        self.end.saturating_sub(self.start)
    }
    pub const fn is_empty(&self) -> bool {
        self.end <= self.start
    }
    pub const fn contains(&self, off: u64) -> bool {
        off >= self.start && off < self.end
    }
    /// Intersection, empty if they don't overlap.
    pub fn intersect(&self, other: &ByteRange) -> ByteRange {
        let start = self.start.max(other.start);
        let end = self.end.min(other.end);
        if end <= start {
            ByteRange::new(start, start)
        } else {
            ByteRange::new(start, end)
        }
    }
}

/// Where a file lives inside the torrent's byte space.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct FileSpan {
    pub offset: u64,
    pub len: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GeometryError {
    ZeroPieceLength,
    PieceTooLarge(u32),
    Empty,
    TooManyPieces(u64),
}

impl std::fmt::Display for GeometryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ZeroPieceLength => f.write_str("piece length is zero"),
            Self::PieceTooLarge(l) => write!(f, "piece length {l} exceeds {MAX_PIECE_LEN}"),
            Self::Empty => f.write_str("torrent has no data"),
            Self::TooManyPieces(n) => write!(f, "{n} pieces exceed u32"),
        }
    }
}

impl std::error::Error for GeometryError {}

/// Largest supported piece: block indexes must fit in u16.
pub const MAX_PIECE_LEN: u32 = 256 * 1024 * 1024;

/// Layout of a torrent: piece size, total size and where each file sits.
///
/// All offsets are in torrent coordinates (files laid end to end, in metainfo order,
/// padding files included).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Geometry {
    piece_len: u32,
    total_len: u64,
    num_pieces: u32,
    files: Vec<FileSpan>,
}

impl Geometry {
    /// `file_lens` in metainfo order. Zero-length files are allowed.
    pub fn new(piece_len: u32, file_lens: &[u64]) -> Result<Self, GeometryError> {
        if piece_len == 0 {
            return Err(GeometryError::ZeroPieceLength);
        }
        if piece_len > MAX_PIECE_LEN {
            return Err(GeometryError::PieceTooLarge(piece_len));
        }
        let mut files = Vec::with_capacity(file_lens.len());
        let mut offset = 0u64;
        for &len in file_lens {
            files.push(FileSpan { offset, len });
            offset = offset
                .checked_add(len)
                .ok_or(GeometryError::TooManyPieces(u64::MAX))?;
        }
        if offset == 0 {
            return Err(GeometryError::Empty);
        }
        let pieces = offset.div_ceil(piece_len as u64);
        let num_pieces = u32::try_from(pieces).map_err(|_| GeometryError::TooManyPieces(pieces))?;
        Ok(Self {
            piece_len,
            total_len: offset,
            num_pieces,
            files,
        })
    }

    pub const fn piece_len(&self) -> u32 {
        self.piece_len
    }
    pub const fn total_len(&self) -> u64 {
        self.total_len
    }
    pub const fn num_pieces(&self) -> u32 {
        self.num_pieces
    }
    pub fn num_files(&self) -> usize {
        self.files.len()
    }
    pub fn files(&self) -> &[FileSpan] {
        &self.files
    }
    pub fn file(&self, f: FileIdx) -> Option<FileSpan> {
        self.files.get(f.0 as usize).copied()
    }

    pub fn piece(&self, idx: u32) -> Option<PieceIdx> {
        (idx < self.num_pieces).then_some(PieceIdx(idx))
    }

    /// Size of a piece; only the last one can be short.
    pub fn piece_size(&self, p: PieceIdx) -> u32 {
        let start = p.0 as u64 * self.piece_len as u64;
        (self.total_len.saturating_sub(start)).min(self.piece_len as u64) as u32
    }

    pub fn piece_range(&self, p: PieceIdx) -> ByteRange {
        let start = p.0 as u64 * self.piece_len as u64;
        ByteRange::new(start, start + self.piece_size(p) as u64)
    }

    pub fn blocks_in(&self, p: PieceIdx) -> u16 {
        self.piece_size(p).div_ceil(BLOCK_LEN) as u16
    }

    /// Absolute byte range of a block. The last block of the last piece may be short.
    pub fn block_range(&self, k: BlockKey) -> ByteRange {
        let piece = self.piece_range(k.piece);
        let start = piece.start + k.block as u64 * BLOCK_LEN as u64;
        ByteRange::new(
            start.min(piece.end),
            (start + BLOCK_LEN as u64).min(piece.end),
        )
    }

    pub fn block_size(&self, k: BlockKey) -> u32 {
        self.block_range(k).len() as u32
    }

    /// Number of 64 KiB slabs a fully downloaded piece occupies.
    pub fn slabs_in(&self, p: PieceIdx) -> u16 {
        self.piece_size(p).div_ceil(SLAB_LEN) as u16
    }

    /// Slab (inside its piece) that holds a block.
    pub const fn slab_of(block: u16) -> u16 {
        block / (SLAB_LEN / BLOCK_LEN) as u16
    }

    /// Absolute byte range of a file.
    pub fn file_span(&self, f: FileIdx) -> Option<ByteRange> {
        self.file(f)
            .map(|s| ByteRange::new(s.offset, s.offset + s.len))
    }

    /// Pieces that overlap `r`. Empty for an empty range.
    pub fn pieces_for(&self, r: ByteRange) -> Range<u32> {
        let r = r.intersect(&ByteRange::new(0, self.total_len));
        if r.is_empty() {
            return 0..0;
        }
        let pl = self.piece_len as u64;
        (r.start / pl) as u32..r.end.div_ceil(pl) as u32
    }

    pub fn piece_at(&self, off: u64) -> Option<PieceIdx> {
        (off < self.total_len).then(|| PieceIdx((off / self.piece_len as u64) as u32))
    }

    pub fn block_at(&self, off: u64) -> Option<BlockKey> {
        let p = self.piece_at(off)?;
        let in_piece = off - p.0 as u64 * self.piece_len as u64;
        Some(BlockKey {
            piece: p,
            block: (in_piece / BLOCK_LEN as u64) as u16,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const KIB: u64 = 1024;

    #[test]
    fn rejects_bad_input() {
        assert_eq!(Geometry::new(0, &[10]), Err(GeometryError::ZeroPieceLength));
        assert_eq!(Geometry::new(16384, &[]), Err(GeometryError::Empty));
        assert_eq!(Geometry::new(16384, &[0, 0]), Err(GeometryError::Empty));
        assert!(matches!(
            Geometry::new(MAX_PIECE_LEN + 1, &[1]),
            Err(GeometryError::PieceTooLarge(_))
        ));
    }

    #[test]
    fn short_last_piece_and_block() {
        // 2.5 pieces of 64 KiB; last piece is 32 KiB + 100 bytes.
        let g = Geometry::new(64 * 1024, &[64 * KIB * 2 + 32 * KIB + 100]).unwrap();
        assert_eq!(g.num_pieces(), 3);
        let last = PieceIdx(2);
        assert_eq!(g.piece_size(last), 32 * 1024 + 100);
        assert_eq!(g.blocks_in(last), 3);
        assert_eq!(g.block_size(BlockKey::new(2, 2)), 100);
        assert_eq!(g.slabs_in(last), 1);
        assert_eq!(g.slabs_in(PieceIdx(0)), 1);
        assert_eq!(g.block_at(g.total_len() - 1), Some(BlockKey::new(2, 2)));
        assert_eq!(g.block_at(g.total_len()), None);
    }

    #[test]
    fn slabs_for_large_pieces() {
        let g = Geometry::new(2 * 1024 * 1024, &[10 * 1024 * 1024]).unwrap();
        assert_eq!(g.slabs_in(PieceIdx(0)), 32);
        assert_eq!(g.blocks_in(PieceIdx(0)), 128);
        assert_eq!(Geometry::slab_of(0), 0);
        assert_eq!(Geometry::slab_of(3), 0);
        assert_eq!(Geometry::slab_of(4), 1);
        assert_eq!(Geometry::slab_of(127), 31);
    }

    #[test]
    fn pieces_for_edges() {
        let g = Geometry::new(100, &[250]).unwrap();
        assert_eq!(g.pieces_for(ByteRange::new(0, 0)), 0..0);
        assert_eq!(g.pieces_for(ByteRange::new(0, 1)), 0..1);
        assert_eq!(g.pieces_for(ByteRange::new(99, 101)), 0..2);
        assert_eq!(g.pieces_for(ByteRange::new(100, 200)), 1..2);
        assert_eq!(g.pieces_for(ByteRange::new(200, 10_000)), 2..3);
        assert_eq!(g.pieces_for(ByteRange::new(300, 400)), 0..0);
    }

    #[test]
    fn zero_length_files_have_empty_spans() {
        let g = Geometry::new(16384, &[0, 100, 0, 50]).unwrap();
        assert_eq!(g.file_span(FileIdx(0)), Some(ByteRange::new(0, 0)));
        assert_eq!(g.file_span(FileIdx(1)), Some(ByteRange::new(0, 100)));
        assert_eq!(g.file_span(FileIdx(2)), Some(ByteRange::new(100, 100)));
        assert_eq!(g.file_span(FileIdx(3)), Some(ByteRange::new(100, 150)));
        assert_eq!(g.file_span(FileIdx(4)), None);
    }

    fn arb_geometry() -> impl Strategy<Value = Geometry> {
        let piece_len = prop_oneof![
            Just(16384u32),
            Just(32768),
            Just(262_144),
            Just(2 * 1024 * 1024),
            1u32..100_000
        ];
        let files = prop::collection::vec(prop_oneof![Just(0u64), 1u64..10_000_000], 1..200);
        (piece_len, files).prop_filter_map("non-empty", |(pl, f)| Geometry::new(pl, &f).ok())
    }

    proptest! {
        // Spans tile the torrent exactly, in order, with no gaps or overlap.
        #[test]
        fn geometry_spans_cover_exactly(g in arb_geometry()) {
            let mut next = 0u64;
            for (i, s) in g.files().iter().enumerate() {
                let span = g.file_span(FileIdx(i as u32)).unwrap();
                prop_assert_eq!(span.start, next);
                prop_assert_eq!(span.len(), s.len);
                next = span.end;
            }
            prop_assert_eq!(next, g.total_len());

            // Pieces tile too, and blocks tile each piece.
            let mut covered = 0u64;
            for p in 0..g.num_pieces() {
                let p = PieceIdx(p);
                let r = g.piece_range(p);
                prop_assert_eq!(r.start, covered);
                prop_assert!(!r.is_empty());
                let mut in_piece = r.start;
                for b in 0..g.blocks_in(p) {
                    let br = g.block_range(BlockKey { piece: p, block: b });
                    prop_assert_eq!(br.start, in_piece);
                    prop_assert!(!br.is_empty() && br.len() <= BLOCK_LEN as u64);
                    in_piece = br.end;
                }
                prop_assert_eq!(in_piece, r.end);
                covered = r.end;
            }
            prop_assert_eq!(covered, g.total_len());
        }

        // Every offset maps to the piece and block that contain it.
        #[test]
        fn offsets_map_to_containing_block(g in arb_geometry(), frac in 0.0f64..1.0) {
            let off = ((g.total_len() - 1) as f64 * frac) as u64;
            let k = g.block_at(off).unwrap();
            prop_assert!(g.block_range(k).contains(off));
            prop_assert!(g.piece_range(k.piece).contains(off));
            let pieces = g.pieces_for(ByteRange::new(off, off + 1));
            prop_assert_eq!(pieces, k.piece.0..k.piece.0 + 1);
        }

        // Same piece layout as the protocol library's Lengths (cross-check).
        #[test]
        fn geometry_matches_leaf_lengths(g in arb_geometry()) {
            let l = librqbit_core::lengths::Lengths::new(g.total_len(), g.piece_len()).unwrap();
            prop_assert_eq!(l.total_pieces(), g.num_pieces());
            for p in [0, g.num_pieces() / 2, g.num_pieces() - 1] {
                let vp = l.validate_piece_index(p).unwrap();
                prop_assert_eq!(l.piece_length(vp), g.piece_size(PieceIdx(p)));
                prop_assert_eq!(l.piece_offset(vp), g.piece_range(PieceIdx(p)).start);
            }
        }
    }
}
