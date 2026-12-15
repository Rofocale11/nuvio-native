//! Partial pieces (blocks being written by peer tasks) and verified pieces (read by
//! HTTP bodies and uploads without locks).
//!
//! **Block protocol.** Each block is `Empty`, `Writing` or `Filled`.
//! - `claim` moves Empty → Writing. A Writing block's bytes belong to that claim alone.
//! - `commit` moves Writing → Filled. Filled is terminal for this instance: its bytes
//!   are never written again, so the hash job and readers may share them.
//! - Dropping a claim without committing moves Writing → Empty.
//!
//! **Retirement.** A reset never reuses an instance. It retires the old one (claims on
//! it fail, commits report `false`) and marks its slabs as orphans, so a late writer
//! still holding a claim writes into memory nobody will read, and that memory stays
//! counted until the last reference drops.
//!
//! **Locks.** Commits take none. A claim takes the pool's free-list mutex only when it
//! is the first block of its 64 KiB slab (one pop). Hashing takes the per-piece cursor
//! mutex, which only the one in-flight hash job contends for.
#![allow(unsafe_code)]

use std::ptr::NonNull;

use bytes::Bytes;
use seedpipe_types::{BLOCK_LEN, BLOCKS_PER_SLAB, Gen, PeerSlot, PieceIdx, SLAB_LEN};

use crate::{
    pool::{SlabPool, SlabRef},
    sync::{Arc, AtomicBool, AtomicPtr, AtomicU8, AtomicU64, Mutex, Ordering, lock},
};

const EMPTY: u8 = 0;
const WRITING: u8 = 1;
const FILLED: u8 = 2;

/// Distinct contributors recorded per piece (DESIGN §4: `SmallVec<[PeerSlot; 8]>`).
pub const MAX_CONTRIBUTORS: usize = 8;

/// State of one block, for tests and diagnostics.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum BlockState {
    Empty,
    Writing,
    Filled,
}

/// Why a claim was refused.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ClaimError {
    /// The request's generation is not this instance's, or the instance was retired.
    Stale,
    /// Another copy is being written or already arrived.
    Duplicate,
    /// No such block in this piece.
    OutOfRange,
    /// The OS refused memory for a new arena.
    NoMemory,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum HashError {
    /// A block in the requested range is not Filled.
    NotFilled,
    /// The range goes past the piece or before the cursor.
    BadRange,
    /// The piece was already finished.
    Finished,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SealError {
    /// The hash has not finished, or it failed.
    NotVerified,
    /// The instance was retired.
    Stale,
}

/// SHA1 for piece hashes. Miri cannot run the C/asm backends, so it gets a
/// pure-Rust one.
#[cfg(not(miri))]
use librqbit_sha1_wrapper::{ISha1, Sha1};
#[cfg(miri)]
struct Sha1(sha1_smol::Sha1);
#[cfg(miri)]
impl Sha1 {
    fn new() -> Self {
        Self(sha1_smol::Sha1::new())
    }
    fn update(&mut self, data: &[u8]) {
        self.0.update(data);
    }
    fn finish(self) -> [u8; 20] {
        self.0.digest().bytes()
    }
}

/// Methods on `Arc<Self>`. Loom's `Arc` cannot be a receiver, so under `--cfg loom`
/// the same function takes the Arc as a plain argument: call it as `Type::f(&arc, ..)`,
/// which also works in normal builds.
macro_rules! arc_self {
    ($(#[$m:meta])* pub fn $name:ident($($arg:ident: $ty:ty),*) -> $ret:ty => $imp:ident) => {
        $(#[$m])*
        #[cfg(not(loom))]
        pub fn $name(self: &Arc<Self>, $($arg: $ty),*) -> $ret {
            Self::$imp(self, $($arg),*)
        }
        $(#[$m])*
        #[cfg(loom)]
        pub fn $name(this: &Arc<Self>, $($arg: $ty),*) -> $ret {
            Self::$imp(this, $($arg),*)
        }
    };
}

struct HashCursor {
    pos: u32,
    sha: Option<Sha1>,
    verdict: Option<bool>,
}

/// A piece being downloaded. Shared by the actor, peer tasks and the hash pool.
pub struct PartialPiece {
    piece: PieceIdx,
    generation: Gen,
    len: u32,
    pool: SlabPool,
    /// Each cell is null or a `Box<Arc<SlabRef>>` published once and freed on drop.
    slabs: Box<[AtomicPtr<Arc<SlabRef>>]>,
    blocks: Box<[AtomicU8]>,
    retired: AtomicBool,
    hash: Mutex<HashCursor>,
    /// Contributor slots: 0 = free, else `PeerSlot + 1`.
    contrib: [AtomicU64; MAX_CONTRIBUTORS],
    contrib_overflow: AtomicBool,
}

impl PartialPiece {
    pub fn new(piece: PieceIdx, generation: Gen, len: u32, pool: SlabPool) -> Arc<Self> {
        let nblocks = len.div_ceil(BLOCK_LEN) as usize;
        let nslabs = len.div_ceil(SLAB_LEN) as usize;
        Arc::new(Self {
            piece,
            generation,
            len,
            pool,
            slabs: (0..nslabs)
                .map(|_| AtomicPtr::new(std::ptr::null_mut()))
                .collect(),
            blocks: (0..nblocks).map(|_| AtomicU8::new(EMPTY)).collect(),
            retired: AtomicBool::new(false),
            hash: Mutex::new(HashCursor {
                pos: 0,
                sha: Some(Sha1::new()),
                verdict: None,
            }),
            contrib: std::array::from_fn(|_| AtomicU64::new(0)),
            contrib_overflow: AtomicBool::new(false),
        })
    }

    pub fn piece(&self) -> PieceIdx {
        self.piece
    }
    pub fn generation(&self) -> Gen {
        self.generation
    }
    pub fn len(&self) -> u32 {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub fn num_blocks(&self) -> u16 {
        self.blocks.len() as u16
    }
    pub fn num_slabs(&self) -> u32 {
        self.slabs.len() as u32
    }
    pub fn is_retired(&self) -> bool {
        self.retired.load(Ordering::Acquire)
    }

    fn block_len(&self, block: u16) -> u32 {
        let start = block as u32 * BLOCK_LEN;
        (self.len - start).min(BLOCK_LEN)
    }

    pub fn block_state(&self, block: u16) -> Option<BlockState> {
        Some(
            match self.blocks.get(block as usize)?.load(Ordering::Acquire) {
                EMPTY => BlockState::Empty,
                WRITING => BlockState::Writing,
                _ => BlockState::Filled,
            },
        )
    }

    /// Run `f` on `block`'s bytes if it is Filled (smart-ban digests a failed
    /// piece's blocks to compare them with the verified copy later).
    pub fn with_filled_block<R>(&self, block: u16, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
        if self.block_state(block)? != BlockState::Filled {
            return None;
        }
        let len = self.block_len(block);
        // SAFETY: the block was just observed Filled (Acquire), so it is never
        // written again; a block never crosses a slab or the piece end.
        let bytes = unsafe { self.filled_bytes(block as u32 * BLOCK_LEN, len) }?;
        Some(f(bytes))
    }

    /// Slabs allocated so far.
    pub fn allocated_slabs(&self) -> u32 {
        self.slabs
            .iter()
            .filter(|s| !s.load(Ordering::Acquire).is_null())
            .count() as u32
    }

    /// Bytes from the start of the piece covered by Filled blocks.
    pub fn filled_prefix(&self) -> u32 {
        let n = self
            .blocks
            .iter()
            .take_while(|b| b.load(Ordering::Acquire) == FILLED)
            .count() as u32;
        (n * BLOCK_LEN).min(self.len)
    }

    /// Peers that committed at least one block (up to [`MAX_CONTRIBUTORS`]), and
    /// whether more contributed than could be recorded.
    pub fn contributors(&self) -> (Vec<PeerSlot>, bool) {
        let peers = self
            .contrib
            .iter()
            .map(|c| c.load(Ordering::Acquire))
            .filter(|&v| v != 0)
            .map(|v| PeerSlot((v - 1) as u32))
            .collect();
        (peers, self.contrib_overflow.load(Ordering::Acquire))
    }

    fn record(&self, from: PeerSlot) {
        let v = from.0 as u64 + 1;
        for cell in &self.contrib {
            match cell.compare_exchange(0, v, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return,
                Err(cur) if cur == v => return,
                Err(_) => {}
            }
        }
        self.contrib_overflow.store(true, Ordering::Release);
    }

    arc_self! {
        /// Start writing `block` for a request of generation `generation`.
        pub fn claim(block: u16, generation: Gen) -> Result<BlockClaim, ClaimError> => claim_in
    }

    fn claim_in(this: &Arc<Self>, block: u16, generation: Gen) -> Result<BlockClaim, ClaimError> {
        if generation != this.generation || this.is_retired() {
            return Err(ClaimError::Stale);
        }
        let state = this
            .blocks
            .get(block as usize)
            .ok_or(ClaimError::OutOfRange)?;
        state
            .compare_exchange(EMPTY, WRITING, Ordering::Acquire, Ordering::Relaxed)
            .map_err(|_| ClaimError::Duplicate)?;
        // From here on the claim owns the block; dropping it resets the block.
        let claim = BlockClaim {
            piece: this.clone(),
            block,
            committed: false,
        };
        let (slab, fresh) = this.ensure_slab(block as u32 / BLOCKS_PER_SLAB)?;
        // Pairs with `retire`: either the retirer sees this slab, or this sees the
        // retirement. Both sides use SeqCst, and `mark_orphan` counts once.
        let retired = this.retired.load(Ordering::SeqCst);
        if retired {
            slab.mark_orphan();
        }
        if fresh {
            // The slab is now covered by the scheduler's reservation (not retired,
            // and any later retire marks it before that reservation is released) or
            // counted as an orphan: drop the provisional charge.
            this.pool.uncharge(1);
        }
        if retired {
            return Err(ClaimError::Stale);
        }
        Ok(claim)
    }

    /// The slab cell `idx`, allocating it if needed. `fresh` is true if this call
    /// published a new slab; it then carries a provisional charge of one slab in
    /// the pool, so the slab is never live and uncounted, even on a piece that was
    /// retired (and whose reservation was released) concurrently.
    fn ensure_slab(&self, idx: u32) -> Result<(&SlabRef, bool), ClaimError> {
        let cell = &self.slabs[idx as usize];
        let cur = cell.load(Ordering::Acquire);
        if !cur.is_null() {
            // SAFETY: a published cell stays valid until `self` drops.
            return Ok((unsafe { &**cur }, false));
        }
        self.pool.charge(1);
        let Some(slab) = self.pool.alloc() else {
            self.pool.uncharge(1);
            return Err(ClaimError::NoMemory);
        };
        let fresh = Box::into_raw(Box::new(Arc::new(slab)));
        match cell.compare_exchange(
            std::ptr::null_mut(),
            fresh,
            Ordering::SeqCst,
            Ordering::Acquire,
        ) {
            // SAFETY: we just published `fresh`; it lives until `self` drops.
            Ok(_) => Ok((unsafe { &**fresh }, true)),
            Err(winner) => {
                // SAFETY: `fresh` was never published, so we still own it.
                drop(unsafe { Box::from_raw(fresh) });
                self.pool.uncharge(1);
                // SAFETY: as for `cur` above.
                Ok((unsafe { &**winner }, false))
            }
        }
    }

    /// The slab holding byte `off`, if allocated.
    fn slab_at(&self, off: u32) -> Option<&Arc<SlabRef>> {
        let p = self
            .slabs
            .get((off / SLAB_LEN) as usize)?
            .load(Ordering::Acquire);
        // SAFETY: published cells stay valid until `self` drops.
        (!p.is_null()).then(|| unsafe { &*p })
    }

    /// Bytes `off..off + len` of Filled blocks, all inside one slab.
    ///
    /// # Safety
    /// Every block overlapping the range must be Filled (observed with Acquire), and the
    /// range must not cross a slab boundary or the piece end.
    unsafe fn filled_bytes(&self, off: u32, len: u32) -> Option<&[u8]> {
        let slab = self.slab_at(off)?;
        let within = (off % SLAB_LEN) as usize;
        // SAFETY: the range is inside the slab and its blocks are Filled, so no
        // claim can write it again (caller's contract).
        Some(unsafe { std::slice::from_raw_parts(slab.ptr().as_ptr().add(within), len as usize) })
    }

    /// Retire this instance after a reset: refuse new claims, fail later commits,
    /// and count its slabs as orphans. Idempotent.
    pub fn retire(&self) {
        self.retired.store(true, Ordering::SeqCst);
        self.orphan_slabs();
    }

    /// Count this instance's slabs as orphans (SeqCst loads: see `claim`).
    pub(crate) fn orphan_slabs(&self) {
        for cell in self.slabs.iter() {
            let p = cell.load(Ordering::SeqCst);
            if !p.is_null() {
                // SAFETY: published cells stay valid until `self` drops.
                unsafe { &*p }.mark_orphan();
            }
        }
    }

    /// Hash bytes from the cursor up to `to`. `to` must be a block boundary or the
    /// piece end, and every block below it Filled. Returns the new cursor.
    pub fn hash_to(&self, to: u32) -> Result<u32, HashError> {
        let mut cur = lock(&self.hash);
        self.advance(&mut cur, to)
    }

    fn advance(&self, cur: &mut HashCursor, to: u32) -> Result<u32, HashError> {
        let Some(sha) = cur.sha.as_mut() else {
            return Err(HashError::Finished);
        };
        if to > self.len || (!to.is_multiple_of(BLOCK_LEN) && to != self.len) {
            return Err(HashError::BadRange);
        }
        if to <= cur.pos {
            return Ok(cur.pos);
        }
        let first = cur.pos / BLOCK_LEN;
        let last = to.div_ceil(BLOCK_LEN);
        if (first..last).any(|b| self.blocks[b as usize].load(Ordering::Acquire) != FILLED) {
            return Err(HashError::NotFilled);
        }
        let mut off = cur.pos;
        while off < to {
            let end = to.min((off / SLAB_LEN + 1) * SLAB_LEN);
            // SAFETY: every block in [cur.pos, to) was just observed Filled, and the
            // chunk stays inside one slab and the piece.
            let bytes = unsafe { self.filled_bytes(off, end - off) }.ok_or(HashError::NotFilled)?;
            sha.update(bytes);
            off = end;
        }
        cur.pos = to;
        Ok(to)
    }

    /// Hash whatever is left and compare with `expected`. Records and returns the verdict.
    pub fn finish_hash(&self, expected: &[u8; 20]) -> Result<bool, HashError> {
        let mut cur = lock(&self.hash);
        self.advance(&mut cur, self.len)?;
        let sha = cur.sha.take().ok_or(HashError::Finished)?;
        let ok = sha.finish() == *expected;
        cur.verdict = Some(ok);
        Ok(ok)
    }

    pub fn hash_cursor(&self) -> u32 {
        lock(&self.hash).pos
    }

    pub fn verdict(&self) -> Option<bool> {
        lock(&self.hash).verdict
    }

    arc_self! {
        /// Turn a verified instance into a readable piece. No bytes are copied.
        pub fn seal() -> Result<Arc<VerifiedPiece>, SealError> => seal_in
    }

    fn seal_in(this: &Arc<Self>) -> Result<Arc<VerifiedPiece>, SealError> {
        if this.is_retired() {
            return Err(SealError::Stale);
        }
        if this.verdict() != Some(true) {
            return Err(SealError::NotVerified);
        }
        Ok(Arc::new(VerifiedPiece {
            inner: this.clone(),
        }))
    }
}

impl Drop for PartialPiece {
    fn drop(&mut self) {
        for cell in self.slabs.iter() {
            let p = cell.swap(std::ptr::null_mut(), Ordering::AcqRel);
            if !p.is_null() {
                // SAFETY: the pointer came from Box::into_raw in `ensure_slab`, and we
                // are the last owner of the piece.
                drop(unsafe { Box::from_raw(p) });
            }
        }
    }
}

/// Exclusive write access to one block. Drop without [`BlockClaim::commit`] returns
/// the block to Empty.
pub struct BlockClaim {
    piece: Arc<PartialPiece>,
    block: u16,
    committed: bool,
}

impl BlockClaim {
    pub fn block(&self) -> u16 {
        self.block
    }

    pub fn piece(&self) -> &Arc<PartialPiece> {
        &self.piece
    }

    /// The block's bytes. Exactly the block's length (the last block may be short).
    pub fn buf(&mut self) -> &mut [u8] {
        let start = self.block as u32 * BLOCK_LEN;
        let len = self.piece.block_len(self.block) as usize;
        match self.piece.slab_at(start) {
            Some(slab) => {
                let within = (start % SLAB_LEN) as usize;
                // SAFETY: this claim holds the block in Writing, which gives it sole
                // access to these bytes; the range lies inside the slab.
                unsafe { std::slice::from_raw_parts_mut(slab.ptr().as_ptr().add(within), len) }
            }
            // Unreachable: `claim` allocates the slab before returning the claim.
            None => &mut [],
        }
    }

    /// Mark the block Filled and record `from` as a contributor. Returns false if
    /// the piece was retired meanwhile (the bytes will never be used).
    pub fn commit(mut self, from: PeerSlot) -> bool {
        self.piece.record(from);
        self.piece.blocks[self.block as usize].store(FILLED, Ordering::Release);
        self.committed = true;
        !self.piece.retired.load(Ordering::Acquire)
    }
}

impl Drop for BlockClaim {
    fn drop(&mut self) {
        if !self.committed {
            self.piece.blocks[self.block as usize].store(EMPTY, Ordering::Release);
        }
    }
}

/// A verified, immutable piece.
pub struct VerifiedPiece {
    inner: Arc<PartialPiece>,
}

impl VerifiedPiece {
    pub fn piece(&self) -> PieceIdx {
        self.inner.piece
    }
    pub fn generation(&self) -> Gen {
        self.inner.generation
    }
    pub fn len(&self) -> u32 {
        self.inner.len
    }
    pub fn is_empty(&self) -> bool {
        self.inner.len == 0
    }
    pub fn num_slabs(&self) -> u32 {
        self.inner.num_slabs()
    }

    pub(crate) fn partial(&self) -> &Arc<PartialPiece> {
        &self.inner
    }

    /// Up to `max` bytes starting at `off`, without copying. A slice never crosses a
    /// 64 KiB slab boundary, so callers chain slices to fill larger frames. A slice
    /// keeps only its own slab alive, not the whole piece.
    pub fn slice(&self, off: u32, max: u32) -> Bytes {
        if off >= self.len() || max == 0 {
            return Bytes::new();
        }
        let end = self
            .len()
            .min(off.saturating_add(max))
            .min((off / SLAB_LEN + 1) * SLAB_LEN);
        match self.inner.slab_at(off) {
            Some(slab) => {
                // SAFETY: the offset is inside the slab (`off % SLAB_LEN`).
                let ptr = unsafe { slab.ptr().add((off % SLAB_LEN) as usize) };
                Bytes::from_owner(Slice {
                    _slab: slab.clone(),
                    ptr,
                    len: (end - off) as usize,
                })
            }
            None => Bytes::new(),
        }
    }

    /// Copy bytes starting at `off` into `dst`. Returns how many were copied.
    pub fn copy_to(&self, mut off: u32, dst: &mut [u8]) -> usize {
        let mut done = 0;
        while done < dst.len() && off < self.len() {
            let chunk = self.slice(off, (dst.len() - done) as u32);
            dst[done..done + chunk.len()].copy_from_slice(&chunk);
            done += chunk.len();
            off += chunk.len() as u32;
        }
        done
    }
}

/// Owner behind a zero-copy [`Bytes`] slice.
struct Slice {
    _slab: Arc<SlabRef>,
    ptr: NonNull<u8>,
    len: usize,
}

// SAFETY: the bytes are immutable (they belong to a verified piece, whose blocks are
// all Filled and never written again) and `_slab` keeps them alive.
unsafe impl Send for Slice {}

impl AsRef<[u8]> for Slice {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: `ptr..ptr+len` lies in `_slab`, which belonged to a verified piece:
        // every block was Filled and is never written again, and no other instance
        // can own the slab while this Arc keeps it out of the pool.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}
