//! The engine's monotonic clock: microseconds since the engine started, on tokio's
//! clock so tests with paused time stay deterministic.

use seedpipe_types::{Clock, Tick};
use tokio::time::Instant;

#[derive(Debug)]
pub struct MonoClock {
    start: Instant,
}

impl MonoClock {
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
        }
    }

    /// The instant at which the clock reads `tick`.
    pub fn instant(&self, tick: Tick) -> Instant {
        self.start + std::time::Duration::from_micros(tick)
    }
}

impl Default for MonoClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for MonoClock {
    fn now(&self) -> Tick {
        Instant::now()
            .saturating_duration_since(self.start)
            .as_micros()
            .try_into()
            .unwrap_or(Tick::MAX)
    }
}
