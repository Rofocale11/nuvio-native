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
}

impl BurstDemand {
    /// No reader is download-bound.
    pub const NONE: Self = Self {
        readahead_secs: None,
    };

    pub fn bound(&self) -> bool {
        self.readahead_secs.is_some()
    }

    /// Both demands together: bound when either is, covered as the less covered.
    #[must_use]
    pub fn merge(self, other: Self) -> Self {
        let readahead_secs = match (self.readahead_secs, other.readahead_secs) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        Self { readahead_secs }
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
        if demand.bound() {
            self.last_bound = Some(now);
        }
        let recent = self
            .last_bound
            .is_some_and(|t| now.saturating_sub(t) < self.cfg.shrink_after);
        if !recent {
            self.target = self.base;
            self.last_bound = None;
        } else if let Some(secs) = demand.readahead_secs
            && secs < self.cfg.target_secs
            && self.target < self.limit
            && cap >= self.target
            && used.saturating_add(self.cfg.min_step) >= cap
            && self
                .last_step
                .is_none_or(|t| now.saturating_sub(t) >= self.cfg.step_every)
        {
            let step = ((self.target as f64 * self.cfg.step_frac) as u64).max(self.cfg.min_step);
            self.target = slabs_down(self.target.saturating_add(step)).min(self.limit);
            self.last_step = Some(now);
        }
        self.target
    }
}

/// `bytes` rounded down to whole slabs, as the budgets count the cap.
fn slabs_down(bytes: u64) -> u64 {
    bytes / SLAB_LEN as u64 * SLAB_LEN as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1 << 20;

    fn bound(secs: f64) -> BurstDemand {
        BurstDemand {
            readahead_secs: Some(secs),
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

    #[test]
    fn demands_merge_to_the_least_covered() {
        let none = BurstDemand::NONE;
        assert_eq!(none.merge(none), none);
        assert_eq!(none.merge(bound(3.0)), bound(3.0));
        assert_eq!(bound(5.0).merge(none), bound(5.0));
        assert_eq!(bound(5.0).merge(bound(3.0)), bound(3.0));
    }
}
