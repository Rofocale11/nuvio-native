//! Cache burst (DESIGN §6.4): the policy that grows the memory cap above its
//! configured size while a reader is download-bound, and brings it back.
//!
//! A download-bound reader's throughput follows how many seconds of consumption
//! its readahead covers (readahead bytes / consumption rate): slow peers finish a
//! piece before its deadline only when that is a few seconds, and the readahead
//! extent is a share of the cap (R2b). So while a reader reads flat out and its
//! readahead covers less than [`BurstConfig::target_secs`], the cap grows in
//! steps toward a limit the platform allows; it goes back to the configured cap
//! [`BurstConfig::shrink_after`] after the last download-bound reader, or at once
//! when the limit drops.
//!
//! A player-paced reader whose readahead the configured cap clamps below what
//! it would fetch (`SchedConfig::burst_paced_secs`) names the cap that would
//! hold it ([`BurstDemand::paced_cap`]). The cap grows toward that while the
//! swarm supplies clearly more than the readers consume
//! ([`BurstDemand::paced_grow`]), and is held while the need is above the
//! configured cap, a stalled swarm included: what it holds is the readahead
//! the player reads next. Held by paced readers alone, it comes down to their
//! need; with none it shrinks as above.
//!
//! [`Burst`] is only the decision. The caller owns the cap: the engine applies it
//! to its process-wide slab pool (one burst shared by every torrent), the
//! simulator to its budget. Growing is immediate; shrinking must never put the
//! memory in use over the cap, so the caller frees memory first (evictable
//! pieces, already-read ones first) and lowers the cap only as far as the memory
//! in use allows, retrying on its next tick until it reaches the target.

use seedpipe_types::{SLAB_LEN, Tick, ticks};

/// Tuning of [`Burst`]. Times are in clock ticks (µs).
#[derive(Clone, Debug, PartialEq)]
pub struct BurstConfig {
    /// Grow while some download-bound reader's readahead covers fewer seconds of
    /// its consumption than this. 20 s: in the sim (hol_desktop at 64 MiB
    /// bursting to 256 MiB, 60 seeds, first 45 s) the read gain grew with it up
    /// to about there (+22% at 8 s, +25% at 12 s, +26% at 20 s and at 30 s).
    pub target_secs: f64,
    /// Each step raises the cap by this fraction of it, at least `min_step` bytes.
    pub step_frac: f64,
    pub min_step: u64,
    /// At most one step this often. A step also waits until the memory in use
    /// reaches the cap less `min_step`: the cap grows only as fast as it fills.
    pub step_every: Tick,
    /// Back to the configured cap this long after no reader is download-bound.
    pub shrink_after: Tick,
}

impl Default for BurstConfig {
    fn default() -> Self {
        Self {
            target_secs: 20.0,
            step_frac: 0.25,
            min_step: 8 << 20,
            step_every: ticks::ms(500),
            shrink_after: ticks::secs(10),
        }
    }
}

/// What the readers ask of the cap at one moment, merged over every torrent
/// sharing it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BurstDemand {
    /// Seconds the readahead covers for the least-covered download-bound
    /// reader; `None` when no reader is download-bound.
    pub readahead_secs: Option<f64>,
    /// The cap in bytes at which every player-paced reader gets the readahead
    /// it would fetch; 0 when there is none. Held while above the base.
    pub paced_cap: u64,
    /// The swarm supplies clearly more than the readers consume: the cap may
    /// grow toward `paced_cap`.
    pub paced_grow: bool,
    /// The cap a prebuffer asks for outright, to hold the seconds its caller
    /// chose (0: none). The cap goes there at once, within the limit, with
    /// none of the growth gates: the caller asked for exactly this much, and
    /// the player is waiting on it. Held like `paced_cap`.
    pub asked_cap: u64,
}

impl BurstDemand {
    /// No reader asks.
    pub const NONE: Self = Self {
        readahead_secs: None,
        paced_cap: 0,
        paced_grow: false,
        asked_cap: 0,
    };

    pub fn bound(&self) -> bool {
        self.readahead_secs.is_some()
    }

    /// Both demands together: bound when either is, covered as the less covered,
    /// the larger paced cap (growing as that one may).
    #[must_use]
    pub fn merge(self, other: Self) -> Self {
        let readahead_secs = match (self.readahead_secs, other.readahead_secs) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let paced_grow = match self.paced_cap.cmp(&other.paced_cap) {
            std::cmp::Ordering::Greater => self.paced_grow,
            std::cmp::Ordering::Less => other.paced_grow,
            std::cmp::Ordering::Equal => self.paced_grow || other.paced_grow,
        };
        Self {
            readahead_secs,
            paced_cap: self.paced_cap.max(other.paced_cap),
            paced_grow,
            asked_cap: self.asked_cap.max(other.asked_cap),
        }
    }
}

/// Where the burst stands, for telemetry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BurstState {
    /// Not configured, or the platform allows nothing above the configured cap.
    Off,
    /// At the configured cap.
    Idle,
    /// Above the configured cap, and the target is at or above the cap.
    Active,
    /// The target is below the cap: memory is being freed to lower it.
    Shrinking,
}

impl BurstState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Idle => "idle",
            Self::Active => "active",
            Self::Shrinking => "shrinking",
        }
    }
}

/// The burst decision: what the cap should be now. All sizes in bytes.
#[derive(Clone, Debug)]
pub struct Burst {
    cfg: BurstConfig,
    /// The configured cap; the cap never goes below it.
    base: u64,
    /// The most the cap may reach (at least `base`).
    limit: u64,
    /// The cap wanted now.
    target: u64,
    /// When a reader was last download-bound.
    last_bound: Option<Tick>,
    /// When a player-paced reader last needed more than the base.
    last_paced: Option<Tick>,
    last_step: Option<Tick>,
}

impl Burst {
    /// No burst yet: the cap stays at `base` until [`Self::set_limit`] allows more.
    pub fn new(cfg: BurstConfig, base: u64) -> Self {
        Self {
            cfg,
            base,
            limit: base,
            target: base,
            last_bound: None,
            last_paced: None,
            last_step: None,
        }
    }

    pub fn config(&self) -> &BurstConfig {
        &self.cfg
    }

    pub fn base(&self) -> u64 {
        self.base
    }

    pub fn limit(&self) -> u64 {
        self.limit
    }

    /// The cap wanted now.
    pub fn target(&self) -> u64 {
        self.target
    }

    /// A new configured cap. The target never drops below it; a lower one is
    /// reached by shrinking.
    pub fn set_base(&mut self, base: u64) {
        self.base = base;
        self.limit = self.limit.max(base);
        self.target = self.target.clamp(base, self.limit);
    }

    /// The most the cap may reach now (whole slabs, raised to the configured
    /// cap). A lower limit lowers the target at once.
    pub fn set_limit(&mut self, limit: u64) {
        self.limit = slabs_down(limit).max(self.base);
        self.target = self.target.min(self.limit);
    }

    /// Where the burst stands with the cap at `cap`.
    pub fn state(&self, cap: u64) -> BurstState {
        if self.target < cap {
            BurstState::Shrinking
        } else if self.target > self.base {
            BurstState::Active
        } else if self.limit > self.base {
            BurstState::Idle
        } else {
            BurstState::Off
        }
    }

    /// One decision at `now`: the readers' `demand`, the cap in effect (`cap`)
    /// and the memory charged against it (`used`). Returns the cap wanted now.
    pub fn tick(&mut self, now: Tick, demand: BurstDemand, cap: u64, used: u64) -> u64 {
        let paced = demand.paced_cap.max(demand.asked_cap) > self.base;
        if demand.bound() {
            self.last_bound = Some(now);
        }
        if paced {
            self.last_paced = Some(now);
        }
        let within =
            |t: Option<Tick>| t.is_some_and(|t| now.saturating_sub(t) < self.cfg.shrink_after);
        let (bulk_recent, paced_recent) = (within(self.last_bound), within(self.last_paced));
        let bulk_wants = demand
            .readahead_secs
            .is_some_and(|secs| secs < self.cfg.target_secs);
        let paced_wants = paced && demand.paced_grow && self.target < demand.paced_cap;
        if !bulk_recent && !paced_recent {
            self.target = self.base;
            self.last_bound = None;
            self.last_paced = None;
        } else if !bulk_recent && paced {
            // Only a paced reader holds the burst: down to what it needs, once
            // the cap is well above that.
            let need = slabs_up(demand.paced_cap.max(demand.asked_cap));
            if self.target > need.saturating_add(need / 4) {
                self.target = need.max(self.base);
            }
        }
        if demand.asked_cap > self.target && self.target < self.limit {
            self.target = slabs_up(demand.asked_cap).min(self.limit);
            self.last_step = Some(now);
        }
        if (bulk_wants || paced_wants)
            && self.target < self.limit
            && cap >= self.target
            && used.saturating_add(self.cfg.min_step) >= cap
            && self
                .last_step
                .is_none_or(|t| now.saturating_sub(t) >= self.cfg.step_every)
        {
            let step = ((self.target as f64 * self.cfg.step_frac) as u64).max(self.cfg.min_step);
            let mut next = slabs_down(self.target.saturating_add(step));
            if !bulk_wants {
                // A paced reader asks no more than its readahead needs.
                next = next.min(slabs_up(demand.paced_cap));
            }
            self.target = next.min(self.limit);
            self.last_step = Some(now);
        }
        self.target
    }
}

/// `bytes` rounded down to whole slabs, as the budgets count the cap.
fn slabs_down(bytes: u64) -> u64 {
    bytes / SLAB_LEN as u64 * SLAB_LEN as u64
}

/// `bytes` rounded up to whole slabs.
fn slabs_up(bytes: u64) -> u64 {
    bytes.div_ceil(SLAB_LEN as u64) * SLAB_LEN as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1 << 20;

    fn bound(secs: f64) -> BurstDemand {
        BurstDemand {
            readahead_secs: Some(secs),
            ..BurstDemand::NONE
        }
    }

    fn paced(cap: u64) -> BurstDemand {
        BurstDemand {
            readahead_secs: None,
            paced_cap: cap,
            paced_grow: true,
            asked_cap: 0,
        }
    }

    /// Ticks every 500 ms with the cache full, as a flat-out reader keeps it.
    fn run(b: &mut Burst, from: Tick, to: Tick, demand: BurstDemand, cap: &mut u64) -> Tick {
        let mut t = from;
        while t < to {
            *cap = b.tick(t, demand, *cap, *cap);
            t += ticks::ms(500);
        }
        t
    }

    #[test]
    fn grows_in_steps_up_to_the_limit_while_bound() {
        let mut b = Burst::new(BurstConfig::default(), 64 * MIB);
        b.set_limit(256 * MIB);
        assert_eq!(b.state(64 * MIB), BurstState::Idle);
        let mut cap = 64 * MIB;
        let mut caps = Vec::new();
        let mut t = 0;
        for _ in 0..12 {
            cap = b.tick(t, bound(3.0), cap, cap);
            caps.push(cap / MIB);
            t += ticks::ms(500);
        }
        assert_eq!(
            caps,
            [80, 100, 125, 156, 195, 244, 256, 256, 256, 256, 256, 256]
        );
        assert_eq!(b.state(cap), BurstState::Active);
    }

    #[test]
    fn does_not_grow_when_covered_or_not_full_or_too_soon() {
        let mut b = Burst::new(BurstConfig::default(), 64 * MIB);
        b.set_limit(256 * MIB);
        // Enough seconds of readahead.
        assert_eq!(b.tick(0, bound(25.0), 64 * MIB, 64 * MIB), 64 * MIB);
        // Not bound.
        assert_eq!(
            b.tick(ticks::secs(1), BurstDemand::NONE, 64 * MIB, 64 * MIB),
            64 * MIB
        );
        // The cache has not filled the cap.
        assert_eq!(
            b.tick(ticks::secs(2), bound(2.0), 64 * MIB, 40 * MIB),
            64 * MIB
        );
        assert_eq!(
            b.tick(ticks::secs(3), bound(2.0), 64 * MIB, 64 * MIB),
            80 * MIB
        );
        // The last step is not applied yet, or came too soon.
        assert_eq!(
            b.tick(ticks::secs(4), bound(2.0), 64 * MIB, 64 * MIB),
            80 * MIB
        );
        assert_eq!(
            b.tick(
                ticks::secs(3) + ticks::ms(100),
                bound(2.0),
                80 * MIB,
                80 * MIB
            ),
            80 * MIB
        );
        assert_eq!(
            b.tick(ticks::secs(5), bound(2.0), 80 * MIB, 80 * MIB),
            100 * MIB
        );
    }

    #[test]
    fn shrinks_after_the_hysteresis_and_at_once_when_the_limit_drops() {
        let mut b = Burst::new(BurstConfig::default(), 64 * MIB);
        b.set_limit(256 * MIB);
        let mut cap = 64 * MIB;
        let t = run(&mut b, 0, ticks::secs(5), bound(2.0), &mut cap);
        assert_eq!(cap, 256 * MIB);
        // Not bound any more: the target holds for 10 s after the last bound tick.
        let last = t - ticks::ms(500);
        let mut s = t;
        while s < last + ticks::secs(10) {
            assert_eq!(b.tick(s, BurstDemand::NONE, cap, cap), 256 * MIB, "at {s}");
            s += ticks::ms(500);
        }
        assert_eq!(b.tick(s, BurstDemand::NONE, cap, cap), 64 * MIB);
        assert_eq!(b.state(cap), BurstState::Shrinking);
        assert_eq!(b.state(64 * MIB), BurstState::Idle);

        // Bound again: grows; a bound tick inside the hysteresis restarts it.
        let mut cap = 64 * MIB;
        let t = run(&mut b, s, s + ticks::secs(5), bound(2.0), &mut cap);
        assert_eq!(cap, 256 * MIB);
        assert_eq!(
            b.tick(t + ticks::secs(9), BurstDemand::NONE, cap, cap),
            256 * MIB
        );
        assert_eq!(b.tick(t + ticks::secs(9), bound(25.0), cap, cap), 256 * MIB);
        assert_eq!(
            b.tick(t + ticks::secs(18), BurstDemand::NONE, cap, cap),
            256 * MIB
        );

        // The platform takes the allowance back: at once, never below the base.
        b.set_limit(100 * MIB);
        assert_eq!(b.target(), 100 * MIB);
        assert_eq!(b.state(cap), BurstState::Shrinking);
        b.set_limit(0);
        assert_eq!(b.target(), 64 * MIB);
        assert_eq!(b.state(64 * MIB), BurstState::Off);
        assert_eq!(
            b.tick(t + ticks::secs(19), bound(1.0), 64 * MIB, 64 * MIB),
            64 * MIB
        );
    }

    #[test]
    fn base_changes_keep_the_target_within_bounds() {
        let mut b = Burst::new(BurstConfig::default(), 64 * MIB);
        b.set_limit(128 * MIB);
        assert_eq!(b.tick(0, bound(1.0), 64 * MIB, 64 * MIB), 80 * MIB);
        // A large-piece torrent raises the base above the burst.
        b.set_base(160 * MIB);
        assert_eq!((b.target(), b.limit()), (160 * MIB, 160 * MIB));
        assert_eq!(b.state(160 * MIB), BurstState::Off);
        b.set_base(64 * MIB);
        assert_eq!(b.target(), 160 * MIB, "lowered by shrinking, not at once");
        b.set_limit(128 * MIB);
        assert_eq!(b.target(), 128 * MIB);
    }

    /// A prebuffer's cap is taken at once, past every growth gate (an
    /// unfilled cache, the step pace), up to the limit, and held while asked.
    #[test]
    fn an_asked_cap_is_taken_at_once_up_to_the_limit() {
        let mut b = Burst::new(BurstConfig::default(), 64 * MIB);
        b.set_limit(128 * MIB);
        let ask = |cap| BurstDemand {
            asked_cap: cap,
            ..BurstDemand::NONE
        };
        // Half the cache in use: a player would not grow it yet.
        assert_eq!(b.tick(0, ask(100 * MIB), 64 * MIB, 32 * MIB), 100 * MIB);
        // More than the limit: the limit.
        assert_eq!(
            b.tick(ticks::ms(1), ask(500 * MIB), 100 * MIB, 32 * MIB),
            128 * MIB
        );
        // Held while asked, back to the base once nobody asks.
        let t = ticks::secs(5);
        assert_eq!(b.tick(t, ask(500 * MIB), 128 * MIB, 32 * MIB), 128 * MIB);
        let later = t + BurstConfig::default().shrink_after + 1;
        assert_eq!(
            b.tick(later, BurstDemand::NONE, 128 * MIB, 32 * MIB),
            64 * MIB
        );
    }

    #[test]
    fn a_paced_reader_grows_to_its_need_and_holds_it() {
        let mut b = Burst::new(BurstConfig::default(), 32 * MIB);
        b.set_limit(128 * MIB);
        let need = 70 * MIB + 1;
        let held = BurstDemand {
            paced_grow: false,
            ..paced(need)
        };
        // No spare supply: nothing grows, but nothing is asked back either.
        assert_eq!(b.tick(0, held, 32 * MIB, 32 * MIB), 32 * MIB);
        // Spare supply: steps up to the need (in whole slabs), no further.
        let mut cap = 32 * MIB;
        let t = run(
            &mut b,
            ticks::secs(1),
            ticks::secs(6),
            paced(need),
            &mut cap,
        );
        assert_eq!(cap, 70 * MIB + SLAB_LEN as u64);
        assert_eq!(b.state(cap), BurstState::Active);
        // Supply gone (a stalled swarm): held while the reader still needs it.
        let t = run(&mut b, t, t + ticks::secs(30), held, &mut cap);
        assert_eq!(cap, 70 * MIB + SLAB_LEN as u64);
        // A need at or below the base asks nothing: back 10 s after the last
        // tick that needed more.
        let low = paced(32 * MIB);
        let mut s = t;
        while s < t - ticks::ms(500) + ticks::secs(10) {
            assert_eq!(b.tick(s, low, cap, cap), cap, "at {s}");
            s += ticks::ms(500);
        }
        assert_eq!(b.tick(s, low, cap, cap), 32 * MIB);
    }

    #[test]
    fn a_paced_reader_alone_holds_only_what_it_needs() {
        let mut b = Burst::new(BurstConfig::default(), 32 * MIB);
        b.set_limit(128 * MIB);
        let mut cap = 32 * MIB;
        let t = run(&mut b, 0, ticks::secs(5), bound(2.0), &mut cap);
        assert_eq!(cap, 128 * MIB);
        // The download-bound reader is gone; a player needing 60 MiB holds
        // the burst at 128 MiB while the download's hysteresis runs...
        let need = paced(60 * MIB);
        assert_eq!(b.tick(t, need, cap, cap), 128 * MIB);
        // ...and once it is over, comes down to the player's need.
        assert_eq!(b.tick(t + ticks::secs(10), need, cap, cap), 60 * MIB);
        // Within a quarter above the need it stays put.
        let mut b = Burst::new(BurstConfig::default(), 32 * MIB);
        b.set_limit(128 * MIB);
        let mut cap = 32 * MIB;
        run(&mut b, 0, ticks::secs(5), paced(72 * MIB), &mut cap);
        assert_eq!(cap, 72 * MIB);
        assert_eq!(b.tick(ticks::secs(20), paced(60 * MIB), cap, cap), 72 * MIB);
    }

    #[test]
    fn demands_merge_to_the_least_covered() {
        let none = BurstDemand::NONE;
        assert_eq!(none.merge(none), none);
        assert_eq!(none.merge(bound(3.0)), bound(3.0));
        assert_eq!(bound(5.0).merge(none), bound(5.0));
        assert_eq!(bound(5.0).merge(bound(3.0)), bound(3.0));
        let held = BurstDemand {
            paced_grow: false,
            ..paced(80 * MIB)
        };
        // The larger need decides whether to grow.
        assert_eq!(held.merge(paced(60 * MIB)), held);
        assert_eq!(paced(90 * MIB).merge(held), paced(90 * MIB));
        assert_eq!(held.merge(paced(80 * MIB)), paced(80 * MIB));
        assert_eq!(bound(3.0).merge(held).readahead_secs, Some(3.0));
    }
}
