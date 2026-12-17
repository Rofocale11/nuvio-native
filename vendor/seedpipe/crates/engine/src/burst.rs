//! The cache burst controller (DESIGN §6.4): grows the process-wide payload cap
//! above its configured size while a reader is download-bound, and shrinks it
//! back.
//!
//! One controller per engine drives the slab pool's cap, so the burst is one
//! budget shared by every torrent: every actor reads the cap from the pool on
//! its next turn (`Event::CapChanged`). The decision is [`seedpipe_sched::Burst`];
//! this module feeds it the readers' demand (each actor publishes its own about
//! once a second, [`publish`]) and applies its target:
//!
//! - growing sets the pool's cap at once;
//! - shrinking first evicts verified pieces no reader protects, coldest first
//!   (`SlabPool::evict_coldest`: already-read pieces before the readahead a
//!   smaller cap no longer covers), then lowers the cap no further than the
//!   memory still charged (`SlabPool::lower_cap`), so the cap bounds the memory
//!   in use at every moment. What cannot be freed yet (pieces a reader is about
//!   to read, partial pieces, torrents in the middle of a turn) is retried on the
//!   next tick, every 500 ms, until the cap is back at its target.
//!
//! The limit is the configured burst ([`crate::EngineConfig::cache_burst_bytes`])
//! within what the platform allows above the configured cap
//! ([`crate::Engine::set_burst_allowance`]): the desktop daemon computes that from
//! the host's memory, the Android TV app from `ActivityManager` and the memory
//! pressure it is told about, and lowering it shrinks the cap at once.

use std::sync::{Weak, atomic::Ordering};
use std::time::Duration;

use seedpipe_sched::{Burst, BurstConfig, BurstDemand, BurstState};
use seedpipe_store::SlabPool;
use seedpipe_types::{Clock, SLAB_LEN, Tick, ticks};
use tokio_util::sync::CancellationToken;

use crate::{EngineInner, TorrentCounters, TorrentHandle, actor::ActorMsg};

/// How often the controller decides.
pub(crate) const EVERY: Duration = Duration::from_millis(500);

/// A torrent's published demand older than this is ignored (its actor sleeps or
/// stopped publishing).
const STALE: Tick = ticks::secs(3);

/// The controller's state, behind the engine's `burst` mutex (lock it after
/// the torrent registry, never before).
pub(crate) struct Controller {
    policy: Burst,
    /// Most total cap configured; not above the base: off.
    max: u64,
    /// What the platform allows above the base.
    allowance: u64,
    /// The cap was raised above the base by this controller and is not back yet:
    /// only then does it lower the pool's cap (a cap set by anyone else is theirs).
    raised: bool,
    /// The controller's task runs ([`run`]): a burst was configured at start.
    driven: bool,
}

/// What [`Controller::step`] did to the cap, so actors can be woken (outside the lock).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Applied {
    Unchanged,
    Changed,
}

/// The burst as telemetry reports it. Bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BurstStatus {
    pub state: BurstState,
    /// The pool's cap now.
    pub cap: u64,
    /// The configured cap (raised to hold 4 pieces of every torrent).
    pub base: u64,
    /// The cap the burst wants now.
    pub target: u64,
    /// The most the cap may reach now: the configured burst within the allowance.
    pub limit: u64,
    /// The configured burst ([`crate::EngineConfig::cache_burst_bytes`]).
    pub max: u64,
    /// What the platform allows above the configured cap.
    pub allowance: u64,
}

impl Controller {
    pub(crate) fn new(base: u64, max: u64, allowance: u64) -> Self {
        let mut ctl = Self {
            policy: Burst::new(BurstConfig::default(), base),
            max,
            allowance,
            raised: false,
            driven: max > base,
        };
        ctl.relimit();
        ctl
    }

    /// Whether the cap can ever burst (a configured burst above the base cap).
    pub(crate) fn configured(&self) -> bool {
        self.max > self.policy.base()
    }

    fn relimit(&mut self) {
        let base = self.policy.base();
        let limit = if self.max > base {
            self.max.min(base.saturating_add(self.allowance))
        } else {
            base
        };
        self.policy.set_limit(limit);
    }

    /// A new base cap (torrents added or removed), applied to `pool` under the
    /// same lock as the controller's ticks, so a grow step cannot be lost in
    /// between. Returns the pool's cap after it.
    ///
    /// The cap wanted is the base, or the burst's target while it is raised. A
    /// higher one is set at once. A lower one (the burst shrinking, a
    /// large-piece torrent gone, a smaller allowance) is reached as the
    /// controller's ticks reach it: evicting what no reader protects and
    /// lowering the cap no further than what is charged ([`SlabPool::lower_cap`]),
    /// the rest on the next ticks. Without the controller's task (no burst
    /// configured) the cap is set as before the burst existed.
    pub(crate) fn set_base(&mut self, base: u64, pool: &SlabPool) -> (u64, Applied) {
        self.policy.set_base(base);
        self.relimit();
        let want = if self.raised {
            self.policy.target().max(base)
        } else {
            base
        };
        let cap = pool.cap_bytes();
        if want >= cap || !self.driven {
            if want == cap {
                self.raised &= want > base;
                return (cap, Applied::Unchanged);
            }
            pool.set_cap(want);
            self.raised &= want > base;
            return (want, Applied::Changed);
        }
        let slab = SLAB_LEN as u64;
        let over = pool.stats().used.saturating_sub(want / slab);
        if over > 0 {
            pool.evict_coldest(u32::try_from(over).unwrap_or(u32::MAX));
        }
        let lowered = pool.lower_cap(want);
        // Above the base, the controller's ticks take the cap the rest of the way.
        self.raised = lowered > base;
        let applied = if lowered < cap {
            Applied::Changed
        } else {
            Applied::Unchanged
        };
        (lowered, applied)
    }

    pub(crate) fn set_allowance(&mut self, bytes: u64) {
        self.allowance = bytes;
        self.relimit();
    }

    pub(crate) fn status(&self, pool: &SlabPool) -> BurstStatus {
        let cap = pool.cap_bytes();
        let state = match self.policy.state(cap) {
            // A cap someone else raised is not a burst to shrink.
            BurstState::Shrinking if !self.raised => BurstState::Idle,
            state => state,
        };
        BurstStatus {
            state,
            cap,
            base: self.policy.base(),
            target: self.policy.target(),
            limit: self.policy.limit(),
            max: self.max,
            allowance: self.allowance,
        }
    }

    /// One decision at `now` with the readers' `demand`, applied to `pool`.
    pub(crate) fn step(&mut self, now: Tick, demand: BurstDemand, pool: &SlabPool) -> Applied {
        let slab = SLAB_LEN as u64;
        let stats = pool.stats();
        let (cap, used) = (stats.cap * slab, stats.used * slab);
        let want = self.policy.tick(now, demand, cap, used);
        if want > cap {
            pool.set_cap(want);
            self.raised = true;
            return Applied::Changed;
        }
        if want == cap || !self.raised {
            if want == cap && want <= self.policy.base() {
                self.raised = false;
            }
            return Applied::Unchanged;
        }
        let over = (used / slab).saturating_sub(want / slab);
        if over > 0 {
            pool.evict_coldest(u32::try_from(over).unwrap_or(u32::MAX));
        }
        let lowered = pool.lower_cap(want);
        if lowered <= self.policy.base() {
            self.raised = false;
        }
        if lowered < cap {
            Applied::Changed
        } else {
            Applied::Unchanged
        }
    }
}

/// Publish what a torrent's readers ask of the burst: the readahead seconds of
/// its least-covered download-bound reader, in ms plus one (0: none), the cap
/// a player-paced reader asks for (doubled, plus one when it may grow), and
/// when.
pub(crate) fn publish(counters: &TorrentCounters, demand: BurstDemand, now: Tick) {
    let ms = demand.readahead_secs.map_or(0, |secs| {
        (secs * 1e3).clamp(0.0, (u64::MAX - 1) as f64) as u64 + 1
    });
    counters.burst_demand.store(ms, Ordering::Relaxed);
    let paced = demand.paced_cap.saturating_mul(2) | u64::from(demand.paced_grow);
    counters.burst_paced.store(paced, Ordering::Relaxed);
    counters
        .burst_asked
        .store(demand.asked_cap, Ordering::Relaxed);
    counters.burst_demand_at.store(now, Ordering::Release);
}

/// A torrent's published demand at `now` (none once stale).
pub(crate) fn demand_of(counters: &TorrentCounters, now: Tick) -> BurstDemand {
    let at = counters.burst_demand_at.load(Ordering::Acquire);
    let ms = counters.burst_demand.load(Ordering::Relaxed);
    let paced = counters.burst_paced.load(Ordering::Relaxed);
    if now.saturating_sub(at) > STALE {
        return BurstDemand::NONE;
    }
    BurstDemand {
        readahead_secs: ms.checked_sub(1).map(|ms| ms as f64 / 1e3),
        paced_cap: paced / 2,
        paced_grow: paced & 1 == 1,
        asked_cap: counters.burst_asked.load(Ordering::Relaxed),
    }
}

/// The demand of every torrent, merged.
pub(crate) fn demand(torrents: &[TorrentHandle], now: Tick) -> BurstDemand {
    torrents
        .iter()
        .map(|t| demand_of(t.counters(), now))
        .fold(BurstDemand::NONE, BurstDemand::merge)
}

/// One controller tick on the engine.
pub(crate) fn tick(inner: &EngineInner) {
    let torrents: Vec<TorrentHandle> = inner
        .torrents
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .values()
        .cloned()
        .collect();
    let now = inner.clock.now();
    let demand = demand(&torrents, now);
    let applied = crate::lock(&inner.burst).step(now, demand, &inner.pool);
    if applied == Applied::Changed {
        wake(&torrents);
    }
}

/// Each actor reads the cap from the pool on its next turn; a full inbox means
/// that turn is coming anyway.
pub(crate) fn wake<'a>(torrents: impl IntoIterator<Item = &'a TorrentHandle>) {
    for t in torrents {
        let _ = t.inner.ctl.try_send(ActorMsg::Wake);
    }
}

/// The controller task: a tick every [`EVERY`] until `cancel`.
pub(crate) async fn run(inner: Weak<EngineInner>, cancel: CancellationToken) {
    let mut every = tokio::time::interval(EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = cancel.cancelled() => return,
            _ = every.tick() => {}
        }
        let Some(inner) = inner.upgrade() else {
            return;
        };
        tick(&inner);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::Arc;

    use librqbit_sha1_wrapper::{ISha1, Sha1};
    use seedpipe_store::{PoolConfig, SlabPool, TorrentStore};
    use seedpipe_types::{
        Admit, BLOCK_LEN, Gen, Geometry, ManualClock, PeerSlot, PieceIdx, SlabBudget,
    };

    use super::*;

    const SL: u64 = SLAB_LEN as u64;
    /// Pieces of two slabs.
    const PIECE: u32 = 2 * SLAB_LEN;

    fn bound(secs: f64) -> BurstDemand {
        BurstDemand {
            readahead_secs: Some(secs),
            ..BurstDemand::NONE
        }
    }

    fn pool(cap_slabs: u64) -> SlabPool {
        let cfg = PoolConfig {
            cap_bytes: cap_slabs * SL,
            ..PoolConfig::default()
        };
        SlabPool::new(cfg, Arc::new(ManualClock::new(0)))
    }

    /// A torrent of `pieces` two-slab pieces on `pool`, in a turn.
    fn torrent(pool: &SlabPool, pieces: u64) -> TorrentStore {
        let geom = Geometry::new(PIECE, &[pieces * PIECE as u64]).unwrap();
        let mut store = TorrentStore::new(pool, &geom, Box::new(|_, _| {}));
        store.begin_turn();
        store
    }

    /// Download and publish piece `p`, as the actor does; false when the
    /// budget refused it.
    fn download(store: &mut TorrentStore, p: u32) -> bool {
        let piece = store.begin(PieceIdx(p), Gen(0)).unwrap();
        if store
            .budget()
            .try_reserve(piece.num_slabs(), Admit::Normal)
            .is_err()
        {
            return false;
        }
        let data = vec![p as u8; PIECE as usize];
        for b in 0..piece.num_blocks() {
            let mut claim = piece.claim(b, Gen(0)).unwrap();
            let start = b as usize * BLOCK_LEN as usize;
            let len = claim.buf().len();
            claim.buf().copy_from_slice(&data[start..start + len]);
            assert!(claim.commit(PeerSlot(1)));
        }
        let mut h = Sha1::new();
        h.update(&data);
        assert!(piece.finish_hash(&h.finish()).unwrap());
        store.publish(PieceIdx(p), Gen(0)).unwrap();
        true
    }

    /// Start a turn as the actor does: the scheduler releases what the pool
    /// stole in between.
    fn wake(store: &mut TorrentStore) {
        for _ in store.begin_turn() {
            store.budget().release(PIECE / SLAB_LEN);
        }
    }

    /// End the turn and start the next.
    fn turn(store: &mut TorrentStore) {
        store.end_turn();
        wake(store);
    }

    fn used(pool: &SlabPool) -> u64 {
        pool.stats().used
    }

    /// One burst for two torrents on one pool: it grows the shared cap, both
    /// fill it, and shrinking frees only evictable pieces, coldest first, with
    /// the cap never below what is charged, until it is back at the base.
    #[test]
    fn one_burst_shared_by_torrents_shrinks_without_passing_used() {
        let pool = pool(8);
        let mut ctl = Controller::new(8 * SL, 32 * SL, u64::MAX);
        assert_eq!(ctl.status(&pool).state, BurstState::Idle);
        let (mut a, mut b) = (torrent(&pool, 16), torrent(&pool, 16));
        assert_eq!(ctl.step(0, bound(2.0), &pool), Applied::Changed);
        assert_eq!(pool.cap_bytes(), 32 * SL, "one step: the limit is near");
        assert_eq!(ctl.status(&pool).state, BurstState::Active);
        for p in 0..8 {
            assert!(download(&mut a, p));
            assert!(download(&mut b, p));
        }
        assert!(!download(&mut a, 8), "the burst is a cap too");
        assert_eq!(used(&pool), 32);
        // Read pieces fall behind the readers; the rest stays protected.
        for p in 0..3 {
            assert!(a.mark_evictable(PieceIdx(p), true, 10 + u64::from(p)));
        }
        assert!(b.mark_evictable(PieceIdx(0), true, 5));
        turn(&mut a);
        turn(&mut b);

        // Bound until 1 s, then not: the cap holds for 10 s.
        assert_eq!(
            ctl.step(ticks::secs(1), bound(2.0), &pool),
            Applied::Unchanged
        );
        let quiet = ticks::secs(10);
        assert_eq!(
            ctl.step(quiet, BurstDemand::NONE, &pool),
            Applied::Unchanged
        );
        assert_eq!(pool.cap_bytes(), 32 * SL);
        let at = ticks::secs(11);
        a.end_turn();
        b.end_turn();
        assert_eq!(ctl.step(at, BurstDemand::NONE, &pool), Applied::Changed);
        // Four evictable pieces went (8 slabs); the cap stops at what is left.
        assert_eq!(used(&pool), 24);
        assert_eq!(pool.cap_bytes(), 24 * SL);
        assert_eq!(ctl.status(&pool).state, BurstState::Shrinking);
        // Nothing fits until more is freed: the cap bounds what is charged.
        wake(&mut b);
        assert_eq!(
            b.budget().try_reserve(1, Admit::Normal),
            Err(seedpipe_types::Full)
        );
        b.end_turn();
        // Nothing more to free yet: it waits.
        assert_eq!(
            ctl.step(at + EVERY_TICKS, BurstDemand::NONE, &pool),
            Applied::Unchanged
        );
        assert_eq!(pool.cap_bytes(), 24 * SL);

        // The schedulers see their pieces gone; the smaller cap unprotects more.
        wake(&mut a);
        wake(&mut b);
        for p in 3..8 {
            assert!(a.mark_evictable(PieceIdx(p), true, 20 + u64::from(p)));
        }
        for p in 1..8 {
            assert!(b.mark_evictable(PieceIdx(p), true, 30 + u64::from(p)));
        }
        turn(&mut a);
        turn(&mut b);
        a.end_turn();
        b.end_turn();
        assert_eq!(
            ctl.step(at + 2 * EVERY_TICKS, BurstDemand::NONE, &pool),
            Applied::Changed
        );
        assert_eq!(pool.cap_bytes(), 8 * SL);
        assert!(used(&pool) <= 8);
        let status = ctl.status(&pool);
        assert_eq!((status.state, status.target), (BurstState::Idle, 8 * SL));
        // Back at the base, a cap someone else sets is left alone.
        pool.set_cap(100 * SL);
        assert_eq!(
            ctl.step(at + 3 * EVERY_TICKS, BurstDemand::NONE, &pool),
            Applied::Unchanged
        );
        assert_eq!(pool.cap_bytes(), 100 * SL);
        assert_eq!(ctl.status(&pool).state, BurstState::Idle);
        wake(&mut a);
        wake(&mut b);
    }

    const EVERY_TICKS: Tick = ticks::ms(500);

    /// The platform takes the allowance back: the cap shrinks at once, and a
    /// smaller allowance bounds the growth.
    #[test]
    fn allowance_bounds_the_burst_and_its_drop_shrinks_at_once() {
        let pool = pool(8);
        let mut ctl = Controller::new(8 * SL, 64 * SL, 0);
        assert!(ctl.configured());
        assert_eq!(ctl.status(&pool).state, BurstState::Off);
        assert_eq!(ctl.step(0, bound(1.0), &pool), Applied::Unchanged);
        ctl.set_allowance(12 * SL);
        assert_eq!(
            ctl.step(ticks::secs(1), bound(1.0), &pool),
            Applied::Changed
        );
        assert_eq!(pool.cap_bytes(), 20 * SL);
        assert_eq!(ctl.status(&pool).limit, 20 * SL);
        let mut a = torrent(&pool, 16);
        for p in 0..5 {
            assert!(download(&mut a, p));
            assert!(a.mark_evictable(PieceIdx(p), true, u64::from(p)));
        }
        a.end_turn();
        // Memory pressure: still bound, but the allowance is gone.
        ctl.set_allowance(0);
        assert_eq!(
            ctl.step(ticks::secs(2), bound(1.0), &pool),
            Applied::Changed
        );
        assert_eq!(pool.cap_bytes(), 8 * SL);
        assert_eq!(used(&pool), 8, "the coldest pieces went first");
        assert_eq!(ctl.status(&pool).state, BurstState::Off);
        wake(&mut a);
        assert_eq!(used(&pool), 8);
    }

    /// A base raised for large pieces takes over a burst below it; a lower
    /// base is reached by shrinking.
    #[test]
    fn base_changes_while_raised() {
        let pool = pool(8);
        let mut ctl = Controller::new(8 * SL, 32 * SL, u64::MAX);
        ctl.step(0, bound(1.0), &pool);
        assert_eq!(pool.cap_bytes(), 32 * SL);
        assert_eq!(
            ctl.set_base(8 * SL, &pool),
            (32 * SL, Applied::Unchanged),
            "keeps the burst"
        );
        assert_eq!(ctl.set_base(40 * SL, &pool), (40 * SL, Applied::Changed));
        assert_eq!(ctl.status(&pool).state, BurstState::Off);
        assert_eq!(
            ctl.set_base(8 * SL, &pool),
            (8 * SL, Applied::Changed),
            "nothing charged: down at once"
        );
        let off = Controller::new(64 * SL, 32 * SL, u64::MAX);
        assert!(!off.configured());
    }

    /// A torrent added or removed while the burst shrinks (or after the
    /// allowance dropped) never takes the cap below what is charged: it lowers
    /// it as a tick would, and the ticks finish the shrink.
    #[test]
    fn new_base_while_shrinking_keeps_the_cap_above_used() {
        let pool = pool(8);
        let mut ctl = Controller::new(8 * SL, 32 * SL, u64::MAX);
        ctl.step(0, bound(2.0), &pool);
        let mut a = torrent(&pool, 16);
        for p in 0..16 {
            assert!(download(&mut a, p));
        }
        assert_eq!(used(&pool), 32);
        for p in 0..2 {
            assert!(a.mark_evictable(PieceIdx(p), true, u64::from(p)));
        }
        a.end_turn();
        // Quiet for 10 s: the target is back at the base; nothing ticked yet.
        let quiet = ticks::secs(11);
        ctl.set_allowance(u64::MAX);
        assert_eq!(
            ctl.set_base(8 * SL, &pool),
            (32 * SL, Applied::Unchanged),
            "still raised: the burst's target"
        );
        ctl.policy.tick(quiet, BurstDemand::NONE, 32 * SL, 32 * SL);
        assert_eq!(ctl.policy.target(), 8 * SL);
        // A torrent comes or goes now: the evictable pieces go, the cap stops at used.
        assert_eq!(ctl.set_base(8 * SL, &pool), (28 * SL, Applied::Changed));
        assert_eq!(used(&pool), 28);
        assert_eq!(ctl.status(&pool).state, BurstState::Shrinking);
        // The allowance drops to a little above the base: same.
        ctl.set_allowance(4 * SL);
        assert_eq!(ctl.set_base(8 * SL, &pool), (28 * SL, Applied::Unchanged));
        // The controller's ticks finish once the reader moves on.
        wake(&mut a);
        for p in 2..16 {
            assert!(a.mark_evictable(PieceIdx(p), true, u64::from(p)));
        }
        a.end_turn();
        assert_eq!(
            ctl.step(quiet + EVERY_TICKS, BurstDemand::NONE, &pool),
            Applied::Changed
        );
        assert_eq!(pool.cap_bytes(), 8 * SL);
        assert!(used(&pool) <= 8);
        assert_eq!(ctl.status(&pool).state, BurstState::Idle);
        wake(&mut a);
    }

    #[test]
    fn demand_is_published_merged_and_goes_stale() {
        let (a, b) = (TorrentCounters::default(), TorrentCounters::default());
        assert_eq!(demand_of(&a, 0), BurstDemand::NONE);
        publish(&a, bound(3.25), ticks::secs(1));
        publish(&b, bound(1.5), ticks::secs(1));
        let now = ticks::secs(2);
        let merged = demand_of(&a, now).merge(demand_of(&b, now));
        assert_eq!(merged, bound(1.5));
        assert_eq!(demand_of(&a, now), bound(3.25));
        publish(&b, BurstDemand::NONE, ticks::secs(2));
        assert_eq!(demand_of(&b, now), BurstDemand::NONE);
        assert_eq!(demand_of(&a, ticks::secs(5)), BurstDemand::NONE, "stale");
    }
}
