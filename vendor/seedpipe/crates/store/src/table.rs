//! Per-torrent piece table: the current partial and verified instance of each piece,
//! the evictable LRU that cross-torrent eviction reads, and the waiters.
//!
//! The actor owns every transition, inside its turns. The one exception is the pool,
//! which may take an *evictable* verified piece of an *idle* torrent (between turns).
//! The `turn` word makes those two mutually exclusive, and the next turn begins by
//! handing each stolen piece to the scheduler as `Evicted`.

use std::{collections::BTreeSet, task::Waker};

use seedpipe_types::{Gen, Geometry, PieceIdx, Tick};

use crate::{
    piece::{PartialPiece, SealError, VerifiedPiece},
    pool::{BudgetShare, SlabPool, TorrentBudget},
    sync::{Arc, AtomicBool, AtomicU8, AtomicU64, Mutex, Ordering, Swap, lock},
};

const ABSENT: u8 = 0;
const RESIDENT: u8 = 1;
const EVICTABLE: u8 = 2;

const IDLE: u8 = 0;
const IN_TURN: u8 = 1;
const STEALING: u8 = 2;

/// Where a verified piece stands with respect to eviction.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Residency {
    Absent,
    /// Verified and protected.
    Resident,
    /// Verified and on the LRU; the pool may take it while the torrent is idle.
    Evictable,
}

/// Outcome of one steal attempt by the pool.
pub(crate) enum Steal {
    /// Took a piece; its reservation (in slabs) went back to the pool.
    Took(u32),
    /// Popped a stale LRU entry; try again.
    Skipped,
    /// The torrent is in a turn.
    Busy,
    /// Nothing evictable.
    Empty,
}

struct Slot {
    partial: Swap<PartialPiece>,
    verified: Swap<VerifiedPiece>,
    state: AtomicU8,
    lru_tick: AtomicU64,
}

/// Called by the pool after it took `(piece, generation)` from this idle torrent.
/// Must not block; the engine uses it only to wake the actor, whose next
/// [`TorrentStore::begin_turn`] reports the piece.
pub type EvictNotify = Box<dyn Fn(PieceIdx, Gen) + Send + Sync>;

/// Shared state of one torrent's pieces.
pub struct TorrentShared {
    slots: Box<[Slot]>,
    verified_count: AtomicU64,
    slabs_per_piece: Box<[u16]>,
    piece_lens: Box<[u32]>,
    lru: Mutex<BTreeSet<(Tick, u32)>>,
    lru_head: AtomicU64,
    turn: AtomicU8,
    stolen: Mutex<Vec<(PieceIdx, Gen)>>,
    has_stolen: AtomicBool,
    pub(crate) budget: std::sync::Arc<BudgetShare>,
    notify: EvictNotify,
    waiters: WaiterMap,
    pool: SlabPool,
}

/// Why a publish was refused.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum PublishError {
    /// No partial instance with this generation.
    NoPartial,
    Seal(SealError),
}

impl TorrentShared {
    pub fn num_pieces(&self) -> u32 {
        self.slots.len() as u32
    }

    pub fn verified_count(&self) -> u32 {
        self.verified_count.load(Ordering::Relaxed) as u32
    }

    fn slot(&self, p: PieceIdx) -> Option<&Slot> {
        self.slots.get(p.usize())
    }

    pub(crate) fn lru_head(&self) -> Tick {
        self.lru_head.load(Ordering::Acquire)
    }

    fn set_head(&self, lru: &BTreeSet<(Tick, u32)>) {
        let head = lru.first().map_or(Tick::MAX, |&(t, _)| t);
        self.lru_head.store(head, Ordering::Release);
    }

    /// Hit path for readers: lock-free.
    pub fn get(&self, p: PieceIdx) -> Option<Arc<VerifiedPiece>> {
        self.slot(p)?.verified.load()
    }

    pub fn has(&self, p: PieceIdx) -> bool {
        self.slot(p).is_some_and(|s| s.verified.is_some())
    }

    /// The partial instance peer tasks claim blocks in.
    pub fn partial(&self, p: PieceIdx) -> Option<Arc<PartialPiece>> {
        self.slot(p)?.partial.load()
    }

    pub fn residency(&self, p: PieceIdx) -> Residency {
        match self.slot(p).map(|s| s.state.load(Ordering::Acquire)) {
            Some(RESIDENT) => Residency::Resident,
            Some(EVICTABLE) => Residency::Evictable,
            _ => Residency::Absent,
        }
    }

    pub fn waiters(&self) -> &WaiterMap {
        &self.waiters
    }

    /// The partial instance for `(p, generation)`, created on first use. An older
    /// instance is retired. Actor only.
    pub fn begin(&self, p: PieceIdx, generation: Gen) -> Option<Arc<PartialPiece>> {
        let slot = self.slot(p)?;
        if let Some(cur) = slot.partial.load()
            && cur.generation() == generation
            && !cur.is_retired()
        {
            return Some(cur);
        }
        let fresh = PartialPiece::new(p, generation, self.piece_lens[p.usize()], self.pool.clone());
        if let Some(old) = slot.partial.swap(Some(fresh.clone())) {
            old.retire();
        }
        Some(fresh)
    }

    /// Drop everything held for `p` (partial and verified). The scheduler releases
    /// the reservation in the same turn. Actor only.
    pub fn reset(&self, p: PieceIdx) {
        let Some(slot) = self.slot(p) else { return };
        if let Some(old) = slot.partial.swap(None) {
            old.retire();
        }
        self.evict(p);
    }

    /// Drop the verified instance of `p`. Returns false if there was none. Actor only.
    pub fn evict(&self, p: PieceIdx) -> bool {
        let Some(slot) = self.slot(p) else {
            return false;
        };
        match slot.state.load(Ordering::Acquire) {
            ABSENT => false,
            s => {
                if s == EVICTABLE {
                    self.unlink(p, slot);
                }
                self.drop_verified(slot);
                true
            }
        }
    }

    fn drop_verified(&self, slot: &Slot) -> Option<Gen> {
        let old = slot.verified.swap(None);
        if let Some(v) = &old {
            self.verified_count.fetch_sub(1, Ordering::Relaxed);
            v.partial().orphan_slabs();
        }
        slot.state.store(ABSENT, Ordering::Release);
        old.map(|v| v.generation())
    }

    fn unlink(&self, p: PieceIdx, slot: &Slot) {
        let tick = slot.lru_tick.load(Ordering::Acquire);
        let mut lru = lock(&self.lru);
        lru.remove(&(tick, p.get()));
        self.set_head(&lru);
    }

    /// Make the current partial instance of `(p, generation)` readable and wake its
    /// waiters. The piece starts Resident (protected). Actor only.
    pub fn publish(
        &self,
        p: PieceIdx,
        generation: Gen,
    ) -> Result<Arc<VerifiedPiece>, PublishError> {
        let slot = self.slot(p).ok_or(PublishError::NoPartial)?;
        let partial = slot
            .partial
            .load()
            .filter(|x| x.generation() == generation)
            .ok_or(PublishError::NoPartial)?;
        let verified = PartialPiece::seal(&partial).map_err(PublishError::Seal)?;
        // A previous verified instance (should not exist) is dropped first.
        self.evict(p);
        slot.verified.swap(Some(verified.clone()));
        self.verified_count.fetch_add(1, Ordering::Relaxed);
        slot.state.store(RESIDENT, Ordering::Release);
        slot.partial.swap(None);
        self.waiters.wake(p);
        Ok(verified)
    }

    /// Allow (`on`) or forbid eviction of verified piece `p` by the pool. Returns false
    /// if `p` is not verified. Actor only, inside a turn (so the pool cannot be
    /// stealing from this torrent meanwhile).
    pub fn mark_evictable(&self, p: PieceIdx, on: bool, now: Tick) -> bool {
        let Some(slot) = self.slot(p) else {
            return false;
        };
        let (from, to) = if on {
            (RESIDENT, EVICTABLE)
        } else {
            (EVICTABLE, RESIDENT)
        };
        match slot.state.load(Ordering::Acquire) {
            s if s == to => return true,
            s if s == from => {}
            _ => return false,
        }
        if on {
            // Link and flip under the LRU lock, so an entry the pool pops always
            // belongs to an Evictable piece.
            let mut lru = lock(&self.lru);
            slot.lru_tick.store(now, Ordering::Release);
            lru.insert((now, p.get()));
            slot.state.store(EVICTABLE, Ordering::Release);
            self.set_head(&lru);
        } else {
            let tick = slot.lru_tick.load(Ordering::Acquire);
            let mut lru = lock(&self.lru);
            lru.remove(&(tick, p.get()));
            slot.state.store(RESIDENT, Ordering::Release);
            self.set_head(&lru);
        }
        true
    }

    /// Pool side: take the coldest evictable piece of this torrent, if it is idle.
    pub(crate) fn steal_coldest(&self) -> Steal {
        if self
            .turn
            .compare_exchange(IDLE, STEALING, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Steal::Busy;
        }
        let (outcome, taken) = self.steal_locked();
        self.turn.store(IDLE, Ordering::Release);
        if let Some((p, generation)) = taken {
            (self.notify)(p, generation);
        }
        outcome
    }

    /// Body of a steal, run while `turn` is STEALING (the actor is not running).
    fn steal_locked(&self) -> (Steal, Option<(PieceIdx, Gen)>) {
        let head = {
            let mut lru = lock(&self.lru);
            let head = lru.pop_first();
            self.set_head(&lru);
            head
        };
        let Some((tick, p)) = head else {
            return (Steal::Empty, None);
        };
        let p = PieceIdx(p);
        let Some(slot) = self.slot(p) else {
            return (Steal::Skipped, None);
        };
        if slot.state.load(Ordering::Acquire) != EVICTABLE
            || slot.lru_tick.load(Ordering::Acquire) != tick
        {
            return (Steal::Skipped, None);
        }
        // Orphans first (used goes up), then the reservation goes back to the pool on
        // the scheduler's behalf. The next turn reports it; the scheduler's release of
        // it on `Evicted` is absorbed by the budget's stolen credit.
        let Some(generation) = self.drop_verified(slot) else {
            return (Steal::Skipped, None);
        };
        let slabs = self.slabs_per_piece[p.usize()] as u32;
        self.budget.held.fetch_sub(slabs as u64, Ordering::AcqRel);
        self.pool.uncharge(slabs as u64);
        self.pool.count_steal();
        lock(&self.stolen).push((p, generation));
        self.has_stolen.store(true, Ordering::Release);
        (Steal::Took(slabs), Some((p, generation)))
    }

    /// Drop every piece and wake every waiter. Actor only.
    pub fn clear(&self) {
        for p in 0..self.num_pieces() {
            self.reset(PieceIdx(p));
        }
        self.waiters.wake_all();
    }
}

/// A torrent's store: its piece table and its budget.
///
/// The actor brackets every scheduler call and the execution of its commands with
/// [`Self::begin_turn`] and [`Self::end_turn`]. Dropping the store drops every piece
/// before the budget returns its reservations, so memory still pinned by readers
/// stays counted as orphans.
pub struct TorrentStore {
    shared: std::sync::Arc<TorrentShared>,
    budget: TorrentBudget,
    in_turn: bool,
}

impl TorrentStore {
    pub fn new(pool: &SlabPool, geom: &Geometry, notify: EvictNotify) -> Self {
        let n = geom.num_pieces();
        let pieces = (0..n).map(PieceIdx);
        let emergency = pieces.clone().map(|p| geom.slabs_in(p)).max().unwrap_or(0);
        let budget = pool.budget(emergency as u32);
        let shared = std::sync::Arc::new(TorrentShared {
            slots: (0..n)
                .map(|_| Slot {
                    partial: Swap::empty(),
                    verified: Swap::empty(),
                    state: AtomicU8::new(ABSENT),
                    lru_tick: AtomicU64::new(0),
                })
                .collect(),
            verified_count: AtomicU64::new(0),
            slabs_per_piece: pieces.clone().map(|p| geom.slabs_in(p)).collect(),
            piece_lens: pieces.map(|p| geom.piece_size(p)).collect(),
            lru: Mutex::new(BTreeSet::new()),
            lru_head: AtomicU64::new(Tick::MAX),
            turn: AtomicU8::new(IDLE),
            stolen: Mutex::new(Vec::new()),
            has_stolen: AtomicBool::new(false),
            budget: budget.share.clone(),
            notify,
            waiters: WaiterMap::default(),
            pool: pool.clone(),
        });
        let _ = budget
            .share
            .owner
            .set(std::sync::Arc::as_ptr(&shared) as usize);
        pool.register(&shared);
        Self {
            shared,
            budget,
            in_turn: false,
        }
    }

    pub fn shared(&self) -> &std::sync::Arc<TorrentShared> {
        &self.shared
    }

    /// The pool this torrent's pieces live in.
    pub fn pool(&self) -> &SlabPool {
        self.budget.pool()
    }

    /// Reservations the torrent holds in the pool (deferred releases included).
    pub fn budget_held(&self) -> u64 {
        self.budget.held()
    }

    /// The scheduler's budget. Use it only between `begin_turn` and `end_turn`.
    pub fn budget(&mut self) -> &mut TorrentBudget {
        debug_assert!(self.in_turn, "budget used outside a turn");
        &mut self.budget
    }

    /// Start a turn: shut out the pool's steals and return every piece the pool stole
    /// since the last turn. Feed each to the scheduler as `Event::Evicted` this turn.
    /// The scheduler's release of a stolen piece is absorbed (the pool already gave
    /// its reservation to the stealer), so it is never recycled into new reservations.
    pub fn begin_turn(&mut self) -> Vec<(PieceIdx, Gen)> {
        while self
            .shared
            .turn
            .compare_exchange(IDLE, IN_TURN, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            // The pool is mid-steal: a handful of atomic steps.
            yield_now();
        }
        self.in_turn = true;
        if !self.shared.has_stolen.swap(false, Ordering::AcqRel) {
            return Vec::new();
        }
        let stolen = std::mem::take(&mut *lock(&self.shared.stolen));
        let slabs: u64 = stolen
            .iter()
            .map(|(p, _)| self.shared.slabs_per_piece[p.usize()] as u64)
            .sum();
        self.budget.add_stolen_credit(slabs as u32);
        stolen
    }

    /// End a turn: return deferred releases to the pool and let it steal again.
    pub fn end_turn(&mut self) {
        self.budget.flush();
        self.in_turn = false;
        self.shared.turn.store(IDLE, Ordering::Release);
    }
}

impl std::ops::Deref for TorrentStore {
    type Target = TorrentShared;
    fn deref(&self) -> &TorrentShared {
        &self.shared
    }
}

impl Drop for TorrentStore {
    fn drop(&mut self) {
        if !self.in_turn {
            self.begin_turn();
        }
        self.budget.forget_stolen_credit();
        self.shared.clear();
        self.budget.flush();
        // The budget's own Drop returns everything it still holds. Leave the turn
        // closed: the torrent is gone, the pool must not steal from it again.
    }
}

#[cfg(loom)]
fn yield_now() {
    loom::thread::yield_now();
}
#[cfg(not(loom))]
fn yield_now() {
    std::thread::yield_now();
}

const SHARDS: usize = 16;

/// Wakers of HTTP bodies waiting for a piece, sharded by piece.
///
/// A body registers, then re-checks the slot; the publisher stores the slot, then
/// wakes. The shard mutex orders the two, so a wakeup cannot be lost.
#[derive(Default)]
pub struct WaiterMap {
    shards: [Mutex<Vec<(u32, Waker)>>; SHARDS],
}

impl WaiterMap {
    fn shard(&self, p: PieceIdx) -> &Mutex<Vec<(u32, Waker)>> {
        &self.shards[p.usize() % SHARDS]
    }

    /// Register `waker` for `p`. Returns true when this added a new entry:
    /// for a body that had registered for `p` before, a wake consumed that
    /// entry (the piece was published and, since the body missed it again,
    /// evicted).
    pub fn register(&self, p: PieceIdx, waker: &Waker) -> bool {
        let mut shard = lock(self.shard(p));
        if let Some(entry) = shard
            .iter_mut()
            .find(|(q, w)| *q == p.get() && w.will_wake(waker))
        {
            entry.1 = waker.clone();
            return false;
        }
        shard.push((p.get(), waker.clone()));
        true
    }

    /// Forget a body's registration for `p` (it was dropped or moved on).
    /// Returns false if there was none: a wake consumed it.
    ///
    /// Entries are keyed by piece and waker, so bodies polled by one task
    /// (one waker) share an entry for the same piece: poll each body from its
    /// own task, as the HTTP server does.
    pub fn unregister(&self, p: PieceIdx, waker: &Waker) -> bool {
        let mut shard = lock(self.shard(p));
        let before = shard.len();
        shard.retain(|(q, w)| !(*q == p.get() && w.will_wake(waker)));
        shard.len() != before
    }

    pub fn wake(&self, p: PieceIdx) {
        let woken: Vec<Waker> = {
            let mut shard = lock(self.shard(p));
            let mut out = Vec::new();
            shard.retain(|(q, w)| {
                if *q == p.get() {
                    out.push(w.clone());
                    false
                } else {
                    true
                }
            });
            out
        };
        woken.into_iter().for_each(Waker::wake);
    }

    pub fn wake_all(&self) {
        for shard in &self.shards {
            let woken = std::mem::take(&mut *lock(shard));
            woken.into_iter().for_each(|(_, w)| w.wake());
        }
    }

    pub fn len(&self) -> usize {
        self.shards.iter().map(|s| lock(s).len()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
