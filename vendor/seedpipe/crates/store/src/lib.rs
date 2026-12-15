//! The RAM piece store (DESIGN §6).
//!
//! - [`SlabPool`]: one process-wide pool of 64 KiB slabs with a hard cap, a hot free
//!   list and decommit of idle memory; [`TorrentBudget`] is a torrent's
//!   [`seedpipe_types::SlabBudget`] view of it.
//! - [`PartialPiece`] / [`BlockClaim`]: lock-free block writes by peer tasks, with
//!   generation checks and incremental hashing.
//! - [`VerifiedPiece`]: immutable, served as zero-copy [`bytes::Bytes`] slices.
//! - [`TorrentStore`] / [`TorrentShared`]: the per-torrent piece table, the evictable
//!   LRU for cross-torrent eviction, and the [`WaiterMap`].

mod mem;
mod piece;
mod pool;
mod sync;
mod table;

pub use mem::ARENA_SLABS;
pub use piece::{
    BlockClaim, BlockState, ClaimError, HashError, MAX_CONTRIBUTORS, PartialPiece, SealError,
    VerifiedPiece,
};
pub use pool::{PoolConfig, PoolStats, SlabPool, SlabRef, TorrentBudget};
pub use table::{EvictNotify, PublishError, Residency, TorrentShared, TorrentStore, WaiterMap};
