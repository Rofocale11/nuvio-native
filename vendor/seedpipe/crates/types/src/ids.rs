use std::fmt;

/// Index of a piece in a torrent.
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash, Debug, Default)]
pub struct PieceIdx(pub u32);

impl PieceIdx {
    pub const fn get(self) -> u32 {
        self.0
    }
    pub const fn usize(self) -> usize {
        self.0 as usize
    }
}

impl fmt::Display for PieceIdx {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// A 16 KiB block inside a piece. The last block of the last piece may be shorter.
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash, Debug)]
pub struct BlockKey {
    pub piece: PieceIdx,
    pub block: u16,
}

impl BlockKey {
    pub const fn new(piece: u32, block: u16) -> Self {
        Self {
            piece: PieceIdx(piece),
            block,
        }
    }
}

impl fmt::Display for BlockKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.piece.0, self.block)
    }
}

/// Generation of a piece's memory. Every reset or eviction bumps it, so anything
/// carrying an older generation (a late block, a stale hash result) is ignored.
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash, Debug, Default)]
pub struct Gen(pub u32);

impl Gen {
    #[must_use]
    pub const fn next(self) -> Self {
        Self(self.0.wrapping_add(1))
    }
}

/// Index of a file inside a torrent.
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash, Debug)]
pub struct FileIdx(pub u32);

/// A peer connection's slot in a torrent's peer table. Slots are reused after a peer
/// leaves, so anything keyed by slot must be cleared on `PeerLeft`.
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash, Debug)]
pub struct PeerSlot(pub u32);

/// An open HTTP stream (a "reader") inside a torrent.
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash, Debug)]
pub struct ReaderId(pub u64);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gen_wraps() {
        assert_eq!(Gen(u32::MAX).next(), Gen(0));
        assert_eq!(Gen(1).next(), Gen(2));
    }
}
