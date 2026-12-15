//! Playback health: whether a stream's torrent downloads fast enough to play it
//! smoothly. The actor computes a verdict per open reader about once a second from
//! a few scalars and stores it in the reader's shared state.

use seedpipe_types::{Tick, ticks};

/// How well a stream keeps up. Ordered "worse is greater", so `max()` gives the
/// worst of several.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StreamHealth {
    /// Not enough evidence yet (warm-up, no media rate known).
    #[default]
    Unknown,
    Ok,
    /// Downloads only a little faster than the media plays.
    Marginal,
    /// Downloads slower than the media plays: playback will stall.
    TooSlow,
}

impl StreamHealth {
    /// `"unknown"`, `"ok"`, `"marginal"` or `"too_slow"`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Ok => "ok",
            Self::Marginal => "marginal",
            Self::TooSlow => "too_slow",
        }
    }

    pub(crate) fn to_u8(self) -> u8 {
        self as u8
    }

    pub(crate) fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Ok,
            2 => Self::Marginal,
            3 => Self::TooSlow,
            _ => Self::Unknown,
        }
    }
}

impl std::fmt::Display for StreamHealth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// No verdict before a reader is this old.
pub(crate) const WARM_UP: Tick = ticks::secs(5);
/// ρ = download / needed thresholds: enter below, leave above.
const TOO_SLOW_ENTER: f64 = 1.0;
const TOO_SLOW_LEAVE: f64 = 1.15;
const MARGINAL_ENTER: f64 = 1.3;
const MARGINAL_LEAVE: f64 = 1.45;
/// Without a media rate: flowing this long without a wait is Ok.
const FLOWING_OK: Tick = ticks::secs(10);

/// Time constant of the smoothed download rate the verdicts use.
const DL_TAU: Tick = ticks::secs(5);

/// The torrent download rate smoothed over its 1 s samples (EWMA, τ = 5 s), so one
/// bad second does not flip a verdict. It starts at the first non-zero sample: the
/// seconds before any data flows (peers still connecting) are the warm-up's to
/// cover, and would otherwise drag the first verdicts down for a while.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Smoothed {
    value: f64,
    /// Tick of the last sample (0 = no data yet).
    at: Tick,
}

impl Smoothed {
    pub fn update(&mut self, sample: u64, now: Tick) {
        let sample = sample as f64;
        if self.at == 0 {
            if sample > 0.0 {
                self.value = sample;
                self.at = now.max(1);
            }
            return;
        }
        let dt = now.saturating_sub(self.at);
        if dt == 0 {
            return;
        }
        let a = 1.0 - (-(dt as f64) / DL_TAU as f64).exp();
        self.value += a * (sample - self.value);
        self.at = now;
    }

    /// Bytes/s (0 before any data).
    pub fn get(&self) -> u64 {
        self.value as u64
    }
}

/// What one verdict looks at.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Input {
    /// Time since the reader opened.
    pub age: Tick,
    /// Media rate (bytes/s): probed, else the sampled playback rate.
    pub needed: Option<u64>,
    /// Torrent download rate (bytes/s).
    pub download: u64,
    /// Every byte from the position to the reader's end is verified in memory.
    pub all_resident: bool,
    /// The readahead the scheduler protects is filled: the download is not what
    /// limits the stream, whatever its rate says (the scheduler stops fetching).
    pub buffer_full: bool,
    /// How long the reader has waited for a piece (None = not waiting).
    pub waiting: Option<Tick>,
    /// Bytes handed to the player.
    pub served: u64,
    /// Time since the reader last stopped waiting (or opened), while not waiting.
    pub flowing: Tick,
    /// The scheduler's stall threshold that pokes discovery (stall_ladder[1], 3 s).
    pub stall_after: Tick,
}

/// The next verdict for a reader whose last one was `prev`.
pub(crate) fn verdict(prev: StreamHealth, i: &Input) -> StreamHealth {
    if i.all_resident {
        return StreamHealth::Ok;
    }
    if i.age < WARM_UP {
        return StreamHealth::Unknown;
    }
    match i.needed.filter(|&n| n > 0) {
        Some(needed) => {
            if i.buffer_full && i.waiting.is_none() {
                return StreamHealth::Ok;
            }
            let rho = i.download as f64 / needed as f64;
            match prev {
                StreamHealth::TooSlow if rho <= TOO_SLOW_LEAVE => StreamHealth::TooSlow,
                StreamHealth::TooSlow | StreamHealth::Marginal if rho <= MARGINAL_LEAVE => {
                    if rho < TOO_SLOW_ENTER {
                        StreamHealth::TooSlow
                    } else {
                        StreamHealth::Marginal
                    }
                }
                _ if rho < TOO_SLOW_ENTER => StreamHealth::TooSlow,
                _ if rho < MARGINAL_ENTER => StreamHealth::Marginal,
                _ => StreamHealth::Ok,
            }
        }
        None => {
            if i.waiting.is_some_and(|w| w >= i.stall_after) && i.served > 0 {
                StreamHealth::TooSlow
            } else if i.waiting.is_none() && i.served > 0 && i.flowing >= FLOWING_OK {
                StreamHealth::Ok
            } else {
                StreamHealth::Unknown
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: u64 = 1_000_000;

    fn known(dl: u64) -> Input {
        Input {
            age: ticks::secs(30),
            needed: Some(MB),
            download: dl,
            stall_after: ticks::secs(3),
            ..Input::default()
        }
    }

    fn run(prev: StreamHealth, dl: f64) -> StreamHealth {
        verdict(prev, &known((dl * MB as f64) as u64))
    }

    #[test]
    fn names_and_order() {
        use StreamHealth::*;
        assert_eq!(
            [Unknown, Ok, Marginal, TooSlow].map(StreamHealth::as_str),
            ["unknown", "ok", "marginal", "too_slow"]
        );
        assert_eq!(
            [Ok, TooSlow, Unknown, Marginal].into_iter().max(),
            Some(TooSlow)
        );
        assert_eq!([Ok, Unknown].into_iter().max(), Some(Ok));
        for h in [Unknown, Ok, Marginal, TooSlow] {
            assert_eq!(StreamHealth::from_u8(h.to_u8()), h);
        }
    }

    #[test]
    fn thresholds_from_a_fresh_verdict() {
        use StreamHealth::*;
        for prev in [Unknown, Ok] {
            assert_eq!(run(prev, 0.5), TooSlow);
            assert_eq!(run(prev, 0.99), TooSlow);
            assert_eq!(run(prev, 1.0), Marginal);
            assert_eq!(run(prev, 1.29), Marginal);
            assert_eq!(run(prev, 1.3), Ok);
            assert_eq!(run(prev, 5.0), Ok);
        }
    }

    #[test]
    fn hysteresis() {
        use StreamHealth::*;
        // TooSlow holds up to 1.15, then goes to Marginal, and to Ok above 1.45.
        assert_eq!(run(TooSlow, 1.05), TooSlow);
        assert_eq!(run(TooSlow, 1.15), TooSlow);
        assert_eq!(run(TooSlow, 1.2), Marginal);
        assert_eq!(run(TooSlow, 1.45), Marginal);
        assert_eq!(run(TooSlow, 1.5), Ok);
        // Marginal holds up to 1.45, and drops to TooSlow below 1.0.
        assert_eq!(run(Marginal, 1.4), Marginal);
        assert_eq!(run(Marginal, 1.0), Marginal);
        assert_eq!(run(Marginal, 0.99), TooSlow);
        assert_eq!(run(Marginal, 1.46), Ok);
        // A ρ hovering around 1.0 does not flap.
        let mut h = Ok;
        let mut changes = 0;
        for (k, dl) in [0.98, 1.02, 0.99, 1.1, 0.97, 1.12, 1.01]
            .into_iter()
            .enumerate()
        {
            let next = run(h, dl);
            changes += usize::from(next != h);
            h = next;
            assert_eq!(h, TooSlow, "step {k}");
        }
        assert_eq!(changes, 1);
    }

    #[test]
    fn one_bad_second_does_not_flip_ok() {
        use StreamHealth::*;
        let mut dl = Smoothed::default();
        let mut h = Unknown;
        let mut t = ticks::secs(1);
        // Nothing flows while peers connect, then 2 MB/s for a needed 1 MB/s.
        for _ in 0..3 {
            dl.update(0, t);
            t += ticks::secs(1);
        }
        for _ in 0..20 {
            dl.update(2 * MB, t);
            h = verdict(h, &known(dl.get()));
            assert_eq!(h, Ok, "the connecting seconds do not count");
            t += ticks::secs(1);
        }
        // One second with nothing arriving.
        dl.update(0, t);
        t += ticks::secs(1);
        h = verdict(h, &known(dl.get()));
        assert_eq!(h, Ok, "one zero second: {} B/s", dl.get());
        // The raw sample would have said TooSlow.
        assert_eq!(verdict(Ok, &known(0)), TooSlow);
        // A sustained drop does get through, within a few seconds.
        let mut secs = 1;
        while h != TooSlow {
            dl.update(0, t);
            t += ticks::secs(1);
            h = verdict(h, &known(dl.get()));
            secs += 1;
            assert!(secs <= 6, "still {h:?} after {secs} s at 0");
        }
    }

    #[test]
    fn warm_up_and_resident() {
        use StreamHealth::*;
        let mut i = known(0);
        i.age = ticks::secs(4);
        assert_eq!(verdict(Unknown, &i), Unknown, "warm-up");
        i.all_resident = true;
        assert_eq!(verdict(Unknown, &i), Ok, "fully resident is Ok at once");
        i.age = ticks::secs(60);
        assert_eq!(verdict(TooSlow, &i), Ok);
        // A filled readahead is not a slow download, even at rate 0.
        let mut i = known(0);
        i.buffer_full = true;
        assert_eq!(verdict(TooSlow, &i), Ok);
        i.waiting = Some(ticks::secs(1));
        assert_eq!(verdict(Ok, &i), TooSlow);
    }

    #[test]
    fn unknown_needed() {
        use StreamHealth::*;
        let base = Input {
            age: ticks::secs(30),
            needed: None,
            download: 10 * MB,
            stall_after: ticks::secs(3),
            ..Input::default()
        };
        assert_eq!(verdict(Ok, &base), Unknown, "nothing served yet");
        let waiting = |w: u64, served: u64| Input {
            waiting: Some(ticks::secs(w)),
            served,
            ..base
        };
        assert_eq!(verdict(Unknown, &waiting(3, 1)), TooSlow);
        assert_eq!(verdict(Unknown, &waiting(2, 1)), Unknown);
        assert_eq!(verdict(Unknown, &waiting(10, 0)), Unknown, "never served");
        let flowing = |f: u64| Input {
            flowing: ticks::secs(f),
            served: 5 * MB,
            ..base
        };
        assert_eq!(verdict(Unknown, &flowing(10)), Ok);
        assert_eq!(verdict(TooSlow, &flowing(9)), Unknown);
        let mut i = known(0);
        i.needed = Some(0);
        assert_eq!(verdict(Ok, &i), Unknown, "a zero rate is no rate");
    }
}
