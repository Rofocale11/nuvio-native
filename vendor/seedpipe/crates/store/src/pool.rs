//! The process-wide slab pool and the per-torrent budget the scheduler reserves from.
//!
//! **Accounting.** One counter, `used`, is checked against the cap. It is the sum of:
//! - scheduler reservations (the "ledger"): a slab is charged when the scheduler
//!   reserves it, whether or not memory has been allocated for it yet;
//! - orphans: slabs still alive (a late writer, a hash job or an HTTP body holds
//!   them) after the reservation of the piece they belonged to was released;
//! - provisional charges: a slab being allocated, until it is known to be covered by
//!   one of the above.
//!
//! `used` and the cap share one atomic word, so the cap can move while torrents
//! reserve: a reservation never passes the cap in effect, and [`SlabPool::lower_cap`]
//! (a cache burst shrinking) never puts the cap below `used`.
//!
//! A reset or evicted piece first marks its live slabs as orphans (`used` goes up),
//! and only then is its reservation released (`used` goes down), so `used` never
//! undercounts the memory in use. An orphan leaves `used` when its last reference drops.
//!
//! **Turns.** The scheduler only touches its budget inside an actor turn
//! ([`crate::TorrentStore::begin_turn`] .. [`crate::TorrentStore::end_turn`]). The
//! pool may steal a torrent's evictable pieces only between its turns, and the next
//! turn reports each stolen piece so the scheduler sees it as `Evicted`. The steal
//! already returned that piece's reservation, so the scheduler's release of it is
//! absorbed by a credit rather than becoming reusable. A steal therefore never races
//! a release, or a reserve that reuses a release, inside a turn.
#![allow(unsafe_code)]

use std::ptr::NonNull;

use seedpipe_types::{Admit, Clock, Full, SLAB_LEN, SlabBudget, Tick, ticks};

use crate::{
    mem::{ARENA_SLABS, Arena, DECOMMITS},
    sync::{Arc, AtomicBool, AtomicU64, Mutex, Ordering, lock},
    table::{Steal, TorrentShared},
};

/// Pool tuning. Times are in clock ticks (µs).
#[derive(Clone, Debug)]
pub struct PoolConfig {
    /// Memory cap for piece payload, in bytes (rounded down to whole slabs).
    pub cap_bytes: u64,
    /// Free slabs kept committed for reuse, in bytes.
    pub hot_bytes: u64,
    /// A free slab is decommitted after this long.
    pub decommit_after: Tick,
    /// An arena whose slabs are all free is unmapped after this long.
    pub unmap_after: Tick,
    /// Return the pages of idle free slabs to the OS. Defaults to whether this
    /// platform can; where it cannot, it stays off whatever is asked, free slabs
    /// stay committed (hot) and only whole idle arenas go back to the OS.
    pub decommit: bool,
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            cap_bytes: 64 << 20,
            hot_bytes: 8 << 20,
            decommit_after: ticks::secs(5),
            unmap_after: ticks::secs(10),
            decommit: DECOMMITS,
        }
    }
}

/// Point-in-time pool counters, in slabs unless named otherwise.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PoolStats {
    pub cap: u64,
    /// Reservations, orphans and provisional charges: what the cap is checked against.
    pub used: u64,
    /// Live slabs whose reservation was already released.
    pub orphans: u64,
    /// Slabs handed out and not yet returned.
    pub live: u64,
    /// Free slabs that are still committed.
    pub hot: u64,
    /// Free slabs whose pages went back to the OS (or were never touched). Where
    /// decommit is off, freed slabs stay committed and count as hot instead.
    pub cold: u64,
    pub arenas: u64,
    /// Decommit calls (`madvise`, `VirtualFree`) made by sweeps; contiguous runs
    /// are coalesced. Never counts a call that does not return memory.
    pub decommit_calls: u64,
    pub arenas_unmapped: u64,
    /// Verified pieces taken from idle torrents by cross-torrent eviction.
    pub steals: u64,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct SlabId {
    arena: u32,
    idx: u32,
}

struct HotSlab {
    id: SlabId,
    since: Tick,
}

struct ArenaSlot {
    mem: std::sync::Arc<Arena>,
    /// Free slabs, wherever they are (hot, cold or being decommitted).
    free: u32,
    /// Slabs a sweep is decommitting right now (in no list).
    busy: u32,
    empty_since: Option<Tick>,
    /// Slabs decommitted with a mode that needs an explicit reuse call (macOS,
    /// Windows).
    needs_reuse: u64,
}

#[derive(Default)]
struct Free {
    arenas: Vec<Option<ArenaSlot>>,
    /// Committed free slabs, oldest first.
    hot: Vec<HotSlab>,
    cold: Vec<SlabId>,
}

pub(crate) struct PoolInner {
    /// The cap and `used` (see the module docs).
    ledger: Ledger,
    orphans: AtomicU64,
    live: AtomicU64,
    hot_slabs: AtomicU64,
    decommit_calls: AtomicU64,
    arenas_unmapped: AtomicU64,
    steals: AtomicU64,
    decommit_after: Tick,
    unmap_after: Tick,
    decommit: bool,
    clock: std::sync::Arc<dyn Clock>,
    free: Mutex<Free>,
    torrents: Mutex<Vec<std::sync::Weak<TorrentShared>>>,
}

/// The cap and `used`, in slabs, in one word: the cap in the high 32 bits,
/// `used` in the low 32 (2^32 slabs is 256 TiB). A charge then checks the cap
/// it is charged against, and a cap change the charges it must stay above, in
/// one atomic step: a charge never passes the cap in effect, and a cap lowered
/// with [`Ledger::lower_cap`] never falls below what is charged.
struct Ledger(AtomicU64);

const USED_BITS: u32 = 32;
const USED_MASK: u64 = (1 << USED_BITS) - 1;

impl Ledger {
    fn new(cap: u64) -> Self {
        Self(AtomicU64::new(cap.min(USED_MASK) << USED_BITS))
    }

    /// (cap, used).
    fn load(&self) -> (u64, u64) {
        split(self.0.load(Ordering::Acquire))
    }

    fn cap(&self) -> u64 {
        self.load().0
    }

    /// Charge unconditionally (orphans, provisional charges).
    fn add(&self, slabs: u64) {
        let old = self.0.fetch_add(slabs, Ordering::AcqRel);
        debug_assert!((old & USED_MASK) + slabs <= USED_MASK, "ledger overflow");
    }

    fn sub(&self, slabs: u64) {
        let old = self.0.fetch_sub(slabs, Ordering::AcqRel);
        debug_assert!(old & USED_MASK >= slabs, "ledger underflow");
    }

    /// Apply `f` to (cap, used) atomically; `None` from `f` leaves it.
    /// Returns the (cap, used) `f` last saw and whether it was applied.
    fn update(&self, mut f: impl FnMut(u64, u64) -> Option<(u64, u64)>) -> ((u64, u64), bool) {
        let mut word = self.0.load(Ordering::Acquire);
        loop {
            let (cap, used) = split(word);
            let Some((new_cap, new_used)) = f(cap, used) else {
                return ((cap, used), false);
            };
            let new = (new_cap.min(USED_MASK) << USED_BITS) | new_used;
            match self
                .0
                .compare_exchange_weak(word, new, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return ((cap, used), true),
                Err(now) => word = now,
            }
        }
    }

    fn set_cap(&self, cap: u64) {
        self.update(|_, used| Some((cap, used)));
    }

    /// Charge `need` if `used + need` stays within the cap plus `over`.
    fn try_charge(&self, need: u64, over: u64) -> bool {
        self.update(|cap, used| (used + need <= cap + over).then_some((cap, used + need)))
            .1
    }

    /// Lower the cap toward `target`, never below `used` and never up. Returns the cap.
    fn lower_cap(&self, target: u64) -> u64 {
        let ((cap, used), applied) = self.update(|cap, used| {
            let new = target.max(used);
            (new < cap).then_some((new, used))
        });
        if applied { target.max(used) } else { cap }
    }
}

fn split(word: u64) -> (u64, u64) {
    (word >> USED_BITS, word & USED_MASK)
}

/// The global slab pool. Cloning is cheap and shares the pool.
#[derive(Clone)]
pub struct SlabPool {
    pub(crate) inner: Arc<PoolInner>,
}

/// One 64 KiB slab. Dropping it returns the slab to the pool.
pub struct SlabRef {
    ptr: NonNull<u8>,
    id: SlabId,
    pool: Arc<PoolInner>,
    orphan: AtomicBool,
}

// SAFETY: a SlabRef is the unique owner of its slab's memory; who may touch which
// bytes is decided by the block claim protocol in `piece`, not by the SlabRef.
unsafe impl Send for SlabRef {}
// SAFETY: as above; `&SlabRef` only exposes the raw pointer.
unsafe impl Sync for SlabRef {}

impl SlabRef {
    pub(crate) fn ptr(&self) -> NonNull<u8> {
        self.ptr
    }

    /// Count this slab as an orphan, once. Returns true the first time.
    pub(crate) fn mark_orphan(&self) -> bool {
        if self.orphan.swap(true, Ordering::AcqRel) {
            return false;
        }
        self.pool.ledger.add(1);
        self.pool.orphans.fetch_add(1, Ordering::Relaxed);
        true
    }
}

impl Drop for SlabRef {
    fn drop(&mut self) {
        {
            let mut free = lock(&self.pool.free);
            let now = self.pool.clock.now();
            let free = &mut *free;
            if let Some(Some(arena)) = free.arenas.get_mut(self.id.arena as usize) {
                arena.free += 1;
                if arena.free == ARENA_SLABS {
                    arena.empty_since = Some(now);
                }
                free.hot.push(HotSlab {
                    id: self.id,
                    since: now,
                });
            }
        }
        self.pool.live.fetch_sub(1, Ordering::Relaxed);
        if self.orphan.load(Ordering::Acquire) {
            self.pool.ledger.sub(1);
            self.pool.orphans.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

fn slabs_of(bytes: u64) -> u64 {
    bytes / SLAB_LEN as u64
}

/// Take one free slab: hot first (LIFO), then the cold slab of the fullest arena.
/// With `committed_only`, only cold slabs that need no recommit qualify (used after
/// the OS refused to recommit one).
fn pop_free(free: &mut Free, committed_only: bool) -> Option<SlabId> {
    if let Some(hot) = free.hot.pop() {
        return Some(hot.id);
    }
    let slot = |id: &SlabId| free.arenas.get(id.arena as usize).and_then(Option::as_ref);
    let used = |id: &SlabId| slot(id).map_or(0, |s| ARENA_SLABS - s.free);
    let committed = |id: &SlabId| slot(id).is_some_and(|s| s.needs_reuse & (1 << id.idx) == 0);
    let i = free
        .cold
        .iter()
        .enumerate()
        .filter(|(_, id)| !committed_only || committed(id))
        .max_by_key(|(_, id)| (used(id), std::cmp::Reverse(id.idx)))
        .map(|(i, _)| i)?;
    Some(free.cold.swap_remove(i))
}

/// Take a slab off the free lists and mark it in use: its id, its memory, and its
/// arena when it must be recommitted first.
fn take_free(
    free: &mut Free,
    committed_only: bool,
) -> Option<(SlabId, NonNull<u8>, Option<std::sync::Arc<Arena>>)> {
    let id = pop_free(free, committed_only)?;
    let slot = free.arenas.get_mut(id.arena as usize)?.as_mut()?;
    slot.free -= 1;
    slot.empty_since = None;
    let bit = 1u64 << id.idx;
    let reuse = slot.needs_reuse & bit != 0;
    slot.needs_reuse &= !bit;
    Some((id, slot.mem.slab(id.idx), reuse.then(|| slot.mem.clone())))
}

/// Return a slab `alloc` took but could not recommit, still decommitted.
fn put_back_cold(free: &mut Free, id: SlabId, now: Tick) {
    if let Some(Some(slot)) = free.arenas.get_mut(id.arena as usize) {
        slot.free += 1;
        if slot.free == ARENA_SLABS {
            slot.empty_since = Some(now);
        }
        slot.needs_reuse |= 1 << id.idx;
        free.cold.push(id);
    }
}

impl SlabPool {
    pub fn new(cfg: PoolConfig, clock: std::sync::Arc<dyn Clock>) -> Self {
        Self {
            inner: Arc::new(PoolInner {
                ledger: Ledger::new(slabs_of(cfg.cap_bytes)),
                orphans: AtomicU64::new(0),
                live: AtomicU64::new(0),
                hot_slabs: AtomicU64::new(slabs_of(cfg.hot_bytes)),
                decommit_calls: AtomicU64::new(0),
                arenas_unmapped: AtomicU64::new(0),
                steals: AtomicU64::new(0),
                decommit_after: cfg.decommit_after,
                unmap_after: cfg.unmap_after,
                decommit: cfg.decommit && DECOMMITS,
                clock,
                free: Mutex::new(Free::default()),
                torrents: Mutex::new(Vec::new()),
            }),
        }
    }

    /// Change the cap. Existing reservations are kept; new ones see the new cap.
    pub fn set_cap(&self, cap_bytes: u64) {
        self.inner.ledger.set_cap(slabs_of(cap_bytes));
    }

    /// Lower the cap toward `cap_bytes`, but no further than what is charged now,
    /// so the cap bounds the memory in use at every moment (a cache burst
    /// shrinking). Never raises it. Returns the cap in bytes; it reaches
    /// `cap_bytes` once enough memory is freed and this is called again.
    pub fn lower_cap(&self, cap_bytes: u64) -> u64 {
        self.inner.ledger.lower_cap(slabs_of(cap_bytes)) * SLAB_LEN as u64
    }

    /// The cap in bytes, as the last [`Self::set_cap`] left it (whole slabs).
    pub fn cap_bytes(&self) -> u64 {
        self.inner.ledger.cap() * SLAB_LEN as u64
    }

    /// Change how many free slabs stay committed.
    pub fn set_hot(&self, hot_bytes: u64) {
        self.inner
            .hot_slabs
            .store(slabs_of(hot_bytes), Ordering::Relaxed);
    }

    pub(crate) fn charge(&self, slabs: u64) {
        self.inner.ledger.add(slabs);
    }

    pub(crate) fn uncharge(&self, slabs: u64) {
        self.inner.ledger.sub(slabs);
    }

    pub(crate) fn count_steal(&self) {
        self.inner.steals.fetch_add(1, Ordering::Relaxed);
    }

    /// Hand out a slab. The caller must account for it (a reservation or a
    /// provisional charge); the pool does not check. `None` only when the OS refuses
    /// memory: a new arena, or (Windows) committing a decommitted slab again. A new
    /// arena is mapped outside the free-list lock.
    pub fn alloc(&self) -> Option<SlabRef> {
        let mut fresh: Option<Arena> = None;
        loop {
            let got = {
                let mut free = lock(&self.inner.free);
                let free = &mut *free;
                if let Some(mem) = fresh.take() {
                    // Born fully free: if a racing thread's arena serves this
                    // allocation instead, this one still unmaps after `unmap_after`.
                    let now = self.inner.clock.now();
                    let arena = match free.arenas.iter().position(Option::is_none) {
                        Some(i) => i,
                        None => {
                            free.arenas.push(None);
                            free.arenas.len() - 1
                        }
                    };
                    free.arenas[arena] = Some(ArenaSlot {
                        mem: std::sync::Arc::new(mem),
                        free: ARENA_SLABS,
                        busy: 0,
                        empty_since: Some(now),
                        needs_reuse: 0,
                    });
                    let arena = arena as u32;
                    free.cold
                        .extend((0..ARENA_SLABS).rev().map(|idx| SlabId { arena, idx }));
                }
                take_free(free, false)
            };
            match got {
                Some((mut id, mut ptr, reuse)) => {
                    if let Some(arena) = reuse
                        && !arena.recommit(id.idx)
                    {
                        // Still-committed free slabs need no new commit charge.
                        let mut free = lock(&self.inner.free);
                        let other = take_free(&mut free, true);
                        put_back_cold(&mut free, id, self.inner.clock.now());
                        (id, ptr) = match other {
                            Some((id, ptr, _)) => (id, ptr),
                            None => return None,
                        };
                    }
                    self.inner.live.fetch_add(1, Ordering::Relaxed);
                    return Some(SlabRef {
                        ptr,
                        id,
                        pool: self.inner.clone(),
                        orphan: AtomicBool::new(false),
                    });
                }
                None => fresh = Some(Arena::new()?),
            }
        }
    }

    /// Decommit slabs free for longer than `decommit_after`, and the oldest free
    /// slabs beyond the hot quota (when decommit is on). Unmap arenas that stayed
    /// fully free for `unmap_after`. Call about once a second.
    pub fn sweep(&self) {
        let now = self.inner.clock.now();
        let quota = self.inner.hot_slabs.load(Ordering::Relaxed) as usize;
        let mut work: Vec<(std::sync::Arc<Arena>, SlabId)> = if !self.inner.decommit {
            Vec::new()
        } else {
            let mut free = lock(&self.inner.free);
            let free = &mut *free;
            let expired = free
                .hot
                .iter()
                .take_while(|h| h.since.saturating_add(self.inner.decommit_after) <= now)
                .count();
            let n = expired.max(free.hot.len().saturating_sub(quota));
            free.hot
                .drain(..n)
                .filter_map(|h| {
                    let slot = free.arenas.get_mut(h.id.arena as usize)?.as_mut()?;
                    slot.busy += 1;
                    Some((slot.mem.clone(), h.id))
                })
                .collect()
        };
        work.sort_by_key(|(_, id)| (id.arena, id.idx));
        let mut calls = 0;
        let mut i = 0;
        while i < work.len() {
            let mut j = i + 1;
            while j < work.len()
                && work[j].1.arena == work[i].1.arena
                && work[j].1.idx == work[j - 1].1.idx + 1
            {
                j += 1;
            }
            work[i].0.decommit(work[i].1.idx, (j - i) as u32);
            calls += 1;
            i = j;
        }
        self.inner
            .decommit_calls
            .fetch_add(calls, Ordering::Relaxed);
        let unmapped: Vec<ArenaSlot> = {
            let mut free = lock(&self.inner.free);
            let free = &mut *free;
            for (_, id) in &work {
                if let Some(Some(slot)) = free.arenas.get_mut(id.arena as usize) {
                    slot.busy -= 1;
                    slot.needs_reuse |= 1 << id.idx;
                    free.cold.push(*id);
                }
            }
            let mut gone = Vec::new();
            for (a, entry) in free.arenas.iter_mut().enumerate() {
                let idle = entry.as_ref().is_some_and(|s| {
                    s.free == ARENA_SLABS
                        && s.busy == 0
                        && s.empty_since
                            .is_some_and(|t| t.saturating_add(self.inner.unmap_after) <= now)
                });
                if idle && let Some(slot) = entry.take() {
                    gone.push((a as u32, slot));
                }
            }
            if !gone.is_empty() {
                let dead = |id: &SlabId| gone.iter().any(|(a, _)| *a == id.arena);
                free.hot.retain(|h| !dead(&h.id));
                free.cold.retain(|id| !dead(id));
            }
            gone.into_iter().map(|(_, slot)| slot).collect()
        };
        self.inner
            .arenas_unmapped
            .fetch_add(unmapped.len() as u64, Ordering::Relaxed);
        drop(unmapped);
    }

    pub fn stats(&self) -> PoolStats {
        let (hot, cold, arenas) = {
            let free = lock(&self.inner.free);
            (
                free.hot.len() as u64,
                free.cold.len() as u64,
                free.arenas.iter().flatten().count() as u64,
            )
        };
        let (cap, used) = self.inner.ledger.load();
        PoolStats {
            cap,
            used,
            orphans: self.inner.orphans.load(Ordering::Relaxed),
            live: self.inner.live.load(Ordering::Relaxed),
            hot,
            cold,
            arenas,
            decommit_calls: self.inner.decommit_calls.load(Ordering::Relaxed),
            arenas_unmapped: self.inner.arenas_unmapped.load(Ordering::Relaxed),
            steals: self.inner.steals.load(Ordering::Relaxed),
        }
    }

    /// A budget for one torrent. `emergency_slabs` is one piece of that torrent:
    /// how far [`Admit::Critical`] may go over the cap (rule R1).
    pub(crate) fn budget(&self, emergency_slabs: u32) -> TorrentBudget {
        TorrentBudget {
            pool: self.clone(),
            share: std::sync::Arc::new(BudgetShare::default()),
            emergency: emergency_slabs,
            pending: 0,
            stolen_credit: 0,
        }
    }

    pub(crate) fn register(&self, torrent: &std::sync::Arc<TorrentShared>) {
        let mut list = lock(&self.inner.torrents);
        list.retain(|t| t.strong_count() > 0);
        list.push(std::sync::Arc::downgrade(torrent));
    }

    /// Evict verified, evictable pieces of idle torrents, coldest first, until
    /// `need` slabs of reservations are returned or nothing more can be taken.
    /// Returns the slabs returned. Torrents in the middle of a turn are skipped;
    /// owners are told through their eviction notifier.
    ///
    /// Memory pinned by readers (HTTP bodies, uploads) stays counted until it drops.
    pub fn evict_coldest(&self, need: u32) -> u32 {
        self.evict_coldest_except(need, None)
    }

    /// As [`Self::evict_coldest`], but stop as soon as `own` holds the coldest
    /// evictable piece: its own scheduler evicts that one itself, in its own order.
    pub(crate) fn evict_coldest_except(&self, need: u32, own: Option<usize>) -> u32 {
        let mut torrents: Vec<std::sync::Arc<TorrentShared>> = {
            let mut list = lock(&self.inner.torrents);
            list.retain(|t| t.strong_count() > 0);
            list.iter().filter_map(std::sync::Weak::upgrade).collect()
        };
        let mut freed = 0u32;
        while freed < need {
            let Some((i, victim)) = torrents
                .iter()
                .enumerate()
                .filter(|(_, t)| t.lru_head() != Tick::MAX)
                .min_by_key(|(_, t)| t.lru_head())
            else {
                break;
            };
            // Compared by address only; never turned back into a pointer.
            if own == Some(std::sync::Arc::as_ptr(victim) as usize) {
                break;
            }
            match victim.steal_coldest() {
                Steal::Took(slabs) => freed += slabs,
                Steal::Skipped => {}
                Steal::Busy | Steal::Empty => {
                    torrents.swap_remove(i);
                }
            }
        }
        freed
    }
}

/// Per-torrent ledger state shared with the pool for cross-torrent eviction.
#[derive(Default)]
pub(crate) struct BudgetShare {
    /// Reservations this torrent holds in the pool's `used` (deferred releases
    /// included until they are flushed).
    pub(crate) held: AtomicU64,
    /// The torrent this budget belongs to, so its own pieces are not stolen for it.
    pub(crate) owner: std::sync::OnceLock<usize>,
}

/// A torrent's view of the pool, handed to its scheduler as the [`SlabBudget`].
///
/// Releases are deferred until the end of the turn, when the actor has executed the
/// turn's commands. A piece's slabs are therefore marked as orphans (by
/// `Reset`/`Evict`) before its reservation leaves the cap, and a release followed by
/// a reserve in the same turn reuses the slabs without touching the pool.
///
/// When the pool is full, a Normal or Critical reservation first takes evictable
/// pieces from other, idle torrents that are colder than this torrent's own coldest
/// evictable piece (cross-torrent eviction, DESIGN §6), then retries once.
pub struct TorrentBudget {
    pool: SlabPool,
    pub(crate) share: std::sync::Arc<BudgetShare>,
    emergency: u32,
    pending: u32,
    /// Slabs of pieces the pool stole since the last turn, whose reservations it
    /// already returned. The scheduler's release of those pieces (on `Evicted`) is
    /// absorbed here instead of becoming reusable `pending`.
    stolen_credit: u32,
}

impl TorrentBudget {
    pub fn pool(&self) -> &SlabPool {
        &self.pool
    }

    /// Reservations this torrent holds, including deferred releases.
    pub fn held(&self) -> u64 {
        self.share.held.load(Ordering::Acquire)
    }

    pub fn set_emergency(&mut self, slabs: u32) {
        self.emergency = slabs;
    }

    /// Return deferred releases to the pool. A stolen piece the scheduler did not
    /// release this turn (it should always have) is charged back, so `used` never
    /// undercounts what the scheduler believes it holds.
    pub(crate) fn flush(&mut self) {
        let n = std::mem::take(&mut self.pending) as u64;
        if n > 0 {
            self.share.held.fetch_sub(n, Ordering::AcqRel);
            self.pool.uncharge(n);
        }
        let unclaimed = std::mem::take(&mut self.stolen_credit) as u64;
        debug_assert_eq!(unclaimed, 0, "a stolen piece was not released as Evicted");
        if unclaimed > 0 {
            self.share.held.fetch_add(unclaimed, Ordering::AcqRel);
            self.pool.charge(unclaimed);
        }
    }

    pub(crate) fn add_stolen_credit(&mut self, slabs: u32) {
        self.stolen_credit += slabs;
    }

    /// The torrent is going away: its scheduler will never release the stolen pieces,
    /// and their reservations are already back in the pool.
    pub(crate) fn forget_stolen_credit(&mut self) {
        self.stolen_credit = 0;
    }

    /// Charge `need` slabs if they fit under the cap plus `over`.
    fn charge_upto(&self, need: u64, over: u64) -> bool {
        self.pool.inner.ledger.try_charge(need, over)
    }
}

impl SlabBudget for TorrentBudget {
    fn try_reserve(&mut self, slabs: u32, admit: Admit) -> Result<(), Full> {
        let recycled = slabs.min(self.pending);
        let need = (slabs - recycled) as u64;
        if need > 0 {
            let over = match admit {
                Admit::Normal => 0,
                Admit::Critical => self.emergency as u64,
            };
            let own = self.share.owner.get().copied();
            // Bounded: each extra round needs either memory freed by someone else
            // (short == 0) or a successful steal.
            let mut rounds = 0;
            while !self.charge_upto(need, over) {
                rounds += 1;
                let (cap, used) = self.pool.inner.ledger.load();
                let short = (used + need).saturating_sub(cap + over);
                if rounds > 4
                    || (short > 0 && self.pool.evict_coldest_except(short as u32, own) == 0)
                {
                    return Err(Full);
                }
            }
            self.share.held.fetch_add(need, Ordering::AcqRel);
        }
        self.pending -= recycled;
        Ok(())
    }

    fn release(&mut self, slabs: u32) {
        // The release of a piece the pool stole: its reservation already went to
        // whoever stole it, so it must not be recycled here.
        let credited = slabs.min(self.stolen_credit);
        self.stolen_credit -= credited;
        self.pending += slabs - credited;
    }

    fn headroom(&self) -> u32 {
        let (cap, used) = self.pool.inner.ledger.load();
        let free = cap.saturating_sub(used);
        u32::try_from(free + self.pending as u64).unwrap_or(u32::MAX)
    }
}

impl Drop for TorrentBudget {
    fn drop(&mut self) {
        self.flush();
        let held = self.share.held.swap(0, Ordering::AcqRel);
        self.pool.uncharge(held);
    }
}

#[cfg(all(test, not(loom)))]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn slot(free: u32, needs_reuse: u64) -> Option<ArenaSlot> {
        Some(ArenaSlot {
            mem: std::sync::Arc::new(Arena::new().unwrap()),
            free,
            busy: 0,
            empty_since: None,
            needs_reuse,
        })
    }

    #[test]
    fn ledger_charges_within_the_cap_and_lowers_no_further_than_used() {
        let l = Ledger::new(10);
        assert!(l.try_charge(6, 0));
        assert!(!l.try_charge(5, 0));
        assert!(l.try_charge(5, 2), "critical headroom");
        assert_eq!(l.load(), (10, 11));
        l.sub(3);
        // Toward 4: stops at what is charged; never raises.
        assert_eq!(l.lower_cap(4), 8);
        assert_eq!(l.lower_cap(9), 8);
        assert!(!l.try_charge(1, 0));
        l.sub(4);
        assert_eq!(l.lower_cap(4), 4);
        assert_eq!(l.load(), (4, 4));
        l.set_cap(1 << 40);
        assert_eq!(l.cap(), USED_MASK, "clamped to the field");
        l.add(2);
        assert_eq!(l.load(), (USED_MASK, 6));
    }

    #[test]
    fn committed_only_skips_slabs_that_need_recommit() {
        // Arena 0 is the fuller one, but its only cold slab was decommitted.
        let mut free = Free {
            arenas: vec![slot(1, 1 << 5), slot(ARENA_SLABS, 0)],
            hot: Vec::new(),
            cold: vec![
                SlabId { arena: 0, idx: 5 },
                SlabId { arena: 1, idx: 0 },
                SlabId { arena: 1, idx: 1 },
            ],
        };
        assert_eq!(pop_free(&mut free, true), Some(SlabId { arena: 1, idx: 0 }));
        assert_eq!(
            pop_free(&mut free, false),
            Some(SlabId { arena: 0, idx: 5 })
        );
        assert_eq!(pop_free(&mut free, true), Some(SlabId { arena: 1, idx: 1 }));
        assert_eq!(pop_free(&mut free, true), None);
    }

    #[test]
    fn put_back_cold_keeps_the_slab_decommitted() {
        let mut free = Free {
            arenas: vec![slot(ARENA_SLABS, 1 << 3)],
            ..Free::default()
        };
        free.cold.push(SlabId { arena: 0, idx: 3 });
        let (id, _, reuse) = take_free(&mut free, false).unwrap();
        assert!(reuse.is_some(), "a decommitted slab must be recommitted");
        assert!(take_free(&mut free, true).is_none());
        put_back_cold(&mut free, id, 7);
        let s = free.arenas[0].as_ref().unwrap();
        assert_eq!(
            (s.free, s.needs_reuse, s.empty_since),
            (ARENA_SLABS, 1 << 3, Some(7))
        );
        assert_eq!(free.cold, vec![id]);
    }
}
