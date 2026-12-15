//! Core value types shared by every seedpipe crate.
//!
//! Nothing here does I/O or depends on an async runtime, so the scheduler and the
//! simulator can use these types directly.

pub mod build;

mod bitset;
mod budget;
mod clock;
mod geometry;
mod ids;

pub use bitset::BitSet;
pub use budget::{Admit, Full, SlabBudget};
pub use clock::{Clock, ManualClock, Tick, ticks};
pub use geometry::{ByteRange, FileSpan, Geometry, GeometryError};
pub use ids::{BlockKey, FileIdx, Gen, PeerSlot, PieceIdx, ReaderId};

/// Size of a request block, as in every BitTorrent client.
pub const BLOCK_LEN: u32 = 16 * 1024;
/// Unit of RAM reservation. A piece reserves its memory slab by slab as requests go out.
pub const SLAB_LEN: u32 = 64 * 1024;
/// Blocks per slab.
pub const BLOCKS_PER_SLAB: u32 = SLAB_LEN / BLOCK_LEN;
