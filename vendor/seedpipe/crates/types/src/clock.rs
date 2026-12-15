use std::sync::atomic::{AtomicU64, Ordering};

/// Monotonic time in microseconds since an arbitrary start.
pub type Tick = u64;

/// Convenience constructors for [`Tick`] durations.
pub mod ticks {
    use super::Tick;
    pub const fn us(n: u64) -> Tick {
        n
    }
    pub const fn ms(n: u64) -> Tick {
        n * 1_000
    }
    pub const fn secs(n: u64) -> Tick {
        n * 1_000_000
    }
    pub fn from_secs_f64(s: f64) -> Tick {
        if s <= 0.0 { 0 } else { (s * 1e6) as Tick }
    }
    pub fn as_secs_f64(t: Tick) -> f64 {
        t as f64 / 1e6
    }
}

/// Source of time. The engine uses a monotonic clock; tests and the simulator use
/// [`ManualClock`] so every run is deterministic.
pub trait Clock: Send + Sync + 'static {
    fn now(&self) -> Tick;
}

/// A clock that only moves when told to.
#[derive(Debug, Default)]
pub struct ManualClock(AtomicU64);

impl ManualClock {
    pub fn new(start: Tick) -> Self {
        Self(AtomicU64::new(start))
    }
    pub fn advance(&self, by: Tick) {
        self.0.fetch_add(by, Ordering::Relaxed);
    }
    /// Move to `t`. Never moves backwards.
    pub fn set(&self, t: Tick) {
        self.0.fetch_max(t, Ordering::Relaxed);
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Tick {
        self.0.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_clock_is_monotonic() {
        let c = ManualClock::new(10);
        c.advance(5);
        assert_eq!(c.now(), 15);
        c.set(12);
        assert_eq!(c.now(), 15, "set never moves backwards");
        c.set(20);
        assert_eq!(c.now(), 20);
    }

    #[test]
    fn tick_conversions() {
        assert_eq!(ticks::ms(3), 3_000);
        assert_eq!(ticks::secs(2), 2_000_000);
        assert_eq!(ticks::from_secs_f64(0.25), 250_000);
        assert_eq!(ticks::from_secs_f64(-1.0), 0);
        assert!((ticks::as_secs_f64(1_500_000) - 1.5).abs() < 1e-9);
    }
}
