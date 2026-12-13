//! One fetch per key at a time, with everyone else waiting for its answer.
//!
//! A check-then-fetch cache with the lock released during the fetch (the shape both the shim's
//! addon-meta cache and the TMDB response cache use) lets two callers miss together and both go to
//! the network. That is exactly what a detail open's parallel legs produce: the item read and the
//! related/extras reads beside it ask for the same meta and TMDB answers, and without the gate the
//! second caller pays for a download the first is already making.
//!
//! [`Flight::claim`] gives one caller the turn for a key ([`Claim`]); every other caller blocks
//! until that turn ends and then re-reads its cache. The cache itself stays the caller's: this
//! module only serialises the fetch, so a failed fetch (or a panicking one, through `Drop`) simply
//! releases the next caller to try.
//!
//! Callers must re-check their cache after `None` — the finished fetch may have produced it, and
//! may not have. The usual shape is a loop:
//!
//! ```ignore
//! loop {
//!     if let Some(hit) = cache.read(&key) { return hit; }
//!     let Some(_turn) = flight.claim(&key) else { continue };
//!     let value = fetch()?;      // dropping `_turn` releases the waiters
//!     cache.write(key, value.clone());
//!     return value;
//! }
//! ```

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// The keyed single-flight registry. One per cache it fronts.
#[derive(Default, Debug)]
pub struct Flight {
    gates: Mutex<HashMap<String, Arc<Gate>>>,
}

#[derive(Default, Debug)]
struct Gate {
    done: Mutex<bool>,
    cv: Condvar,
}

/// The turn granted to one caller for one key. Dropping it — normally, by a panic, or after a
/// failed fetch — releases every waiter, who then re-checks its cache.
pub struct Claim<'a> {
    flight: &'a Flight,
    key: String,
    gate: Arc<Gate>,
}

impl Flight {
    /// Take the turn for `key`, or wait for the caller that holds it and return `None`.
    ///
    /// `Some` means this caller must perform the fetch and keep the [`Claim`] alive until the
    /// result is stored (a block scoped around both is enough). `None` means a fetch for the same
    /// key finished while this caller waited: re-read the cache and, if it is still empty, call
    /// `claim` again — the failed or empty fetch has released the key.
    ///
    /// Never claim a key while this thread already holds its [`Claim`]: the second call waits for
    /// the first, which only ends when this call returns.
    pub fn claim(&self, key: &str) -> Option<Claim<'_>> {
        let gate = {
            let mut gates = self.gates.lock().unwrap_or_else(|e| e.into_inner());
            match gates.get(key) {
                Some(gate) => Arc::clone(gate),
                None => {
                    let gate = Arc::new(Gate::default());
                    gates.insert(key.to_string(), Arc::clone(&gate));
                    return Some(Claim {
                        flight: self,
                        key: key.to_string(),
                        gate,
                    });
                }
            }
        };
        // The map lock is released before waiting: the leader removes its own gate from the map
        // on the way out and must never need this lock while a waiter holds it.
        let mut done = gate.done.lock().unwrap_or_else(|e| e.into_inner());
        while !*done {
            done = gate.cv.wait(done).unwrap_or_else(|e| e.into_inner());
        }
        None
    }

    /// [`claim`](Self::claim) for a caller with its own deadline (the play read joining a
    /// background marker warm): wait at most `timeout` for the current leader, then
    /// report [`ClaimOutcome::TimedOut`] instead of parking past the caller's budget.
    /// `Finished` means a leader's turn ended — re-read the cache, then claim again.
    pub fn claim_timeout(&self, key: &str, timeout: Duration) -> ClaimOutcome<'_> {
        let gate = {
            let mut gates = self.gates.lock().unwrap_or_else(|e| e.into_inner());
            match gates.get(key) {
                Some(gate) => Arc::clone(gate),
                None => {
                    let gate = Arc::new(Gate::default());
                    gates.insert(key.to_string(), Arc::clone(&gate));
                    return ClaimOutcome::Led(Claim {
                        flight: self,
                        key: key.to_string(),
                        gate,
                    });
                }
            }
        };
        let deadline = Instant::now() + timeout;
        let mut done = gate.done.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if *done {
                return ClaimOutcome::Finished;
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return ClaimOutcome::TimedOut;
            };
            if remaining.is_zero() {
                return ClaimOutcome::TimedOut;
            }
            let (guard, timed_out) = gate
                .cv
                .wait_timeout(done, remaining)
                .unwrap_or_else(|e| e.into_inner());
            done = guard;
            if timed_out.timed_out() && !*done {
                return ClaimOutcome::TimedOut;
            }
        }
    }

    /// Whether a leader currently holds `key`'s turn. A peek, never a wait: warm
    /// spawners check it to avoid launching a duplicate fetch behind one already
    /// running (picker polls repeat every second or so).
    pub fn is_claimed(&self, key: &str) -> bool {
        self.gates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(key)
    }

    /// Take `key`'s turn without waiting, in an owned handle that can move to the
    /// spawned worker that will do the fetch: `Some` only when nobody leads the key.
    /// The caller claims synchronously (so a second spawner sees `is_claimed`
    /// immediately) and moves the claim into the fetch thread.
    pub fn try_claim_owned(self: &Arc<Self>, key: &str) -> Option<OwnedClaim> {
        let mut gates = self.gates.lock().unwrap_or_else(|e| e.into_inner());
        if gates.contains_key(key) {
            return None;
        }
        let gate = Arc::new(Gate::default());
        gates.insert(key.to_string(), Arc::clone(&gate));
        Some(OwnedClaim {
            flight: Arc::clone(self),
            key: key.to_string(),
            gate,
        })
    }
}

/// The result of [`Flight::claim_timeout`].
pub enum ClaimOutcome<'a> {
    /// This caller leads the key and must fetch (keep the claim until the result is stored).
    Led(Claim<'a>),
    /// The previous leader finished; re-read the cache and claim again if still empty.
    Finished,
    /// The caller's timeout expired while the leader was still fetching.
    TimedOut,
}

/// An owned [`Claim`]: the same turn, held by an `Arc<Flight>` so it can move into a
/// spawned fetch thread. Dropping it releases the waiters exactly as `Claim` does.
pub struct OwnedClaim {
    flight: Arc<Flight>,
    key: String,
    gate: Arc<Gate>,
}

impl Drop for OwnedClaim {
    fn drop(&mut self) {
        self.flight
            .gates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.key);
        let mut done = self.gate.done.lock().unwrap_or_else(|e| e.into_inner());
        *done = true;
        self.gate.cv.notify_all();
    }
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        // Remove first, so the next caller can become the leader as soon as the turn ends; the
        // waiters below only ever look at this gate, never at the map.
        self.flight
            .gates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.key);
        let mut done = self.gate.done.lock().unwrap_or_else(|e| e.into_inner());
        *done = true;
        self.gate.cv.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// this tree has no `plx_base::testrace`; a barrier is enough for the one
    /// test that needs a simultaneous release.
    fn race<F: Fn(usize) + Send + Sync>(n: usize, body: F) {
        let barrier = std::sync::Barrier::new(n);
        std::thread::scope(|scope| {
            for i in 0..n {
                let body = &body;
                let barrier = &barrier;
                scope.spawn(move || { barrier.wait(); body(i); });
            }
        });
    }
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::OnceLock;
    use std::time::Duration;

    /// Four callers released together: exactly one is handed the turn, and the others return only
    /// after it ends.
    #[test]
    fn one_caller_leads_the_key_and_the_rest_wait_for_it() {
        static FLIGHT: OnceLock<Flight> = OnceLock::new();
        static LEADS: AtomicUsize = AtomicUsize::new(0);
        static WOKEN_AFTER_LEAD: AtomicUsize = AtomicUsize::new(0);
        let flight = FLIGHT.get_or_init(Flight::default);
        race(4, move |_| {
            match flight.claim("same-key") {
                Some(_turn) => {
                    // Hold the turn until the others have arrived at the gate, so this really is
                    // the overlap concurrent detail reads produce rather than four serial claims.
                    std::thread::sleep(Duration::from_millis(50));
                    LEADS.fetch_add(1, Ordering::SeqCst);
                }
                None => {
                    assert_eq!(LEADS.load(Ordering::SeqCst), 1, "a waiter returned before the lead finished");
                    WOKEN_AFTER_LEAD.fetch_add(1, Ordering::SeqCst);
                }
            }
        });
        assert_eq!(LEADS.load(Ordering::SeqCst), 1);
        assert_eq!(WOKEN_AFTER_LEAD.load(Ordering::SeqCst), 3);
    }

    /// A lead that finds nothing (an addon refused the read) releases the key instead of leaving
    /// its waiters parked until the process ends.
    #[test]
    fn a_failed_fetch_releases_the_key_to_the_next_caller() {
        static FLIGHT: OnceLock<Flight> = OnceLock::new();
        let flight = FLIGHT.get_or_init(Flight::default);
        let key = "refused";
        let (arrived, waiter_started) = std::sync::mpsc::channel();
        let (made, first_lead) = std::sync::mpsc::channel();
        let lead = flight.claim(key).expect("the test is the first caller");
        std::thread::scope(|scope| {
            scope.spawn(move || {
                arrived.send(()).unwrap();
                // `None` is the first (finished, empty) answer; the loop's second claim is ours.
                assert!(flight.claim(key).is_none(), "a waiter must not lead while a fetch is in flight");
                let second = flight.claim(key).expect("the abandoned key is free again");
                made.send(()).unwrap();
                drop(second);
            });
            waiter_started.recv().unwrap();
            // Give the waiter time to reach the gate before the lead gives up.
            std::thread::sleep(Duration::from_millis(50));
            drop(lead);
            first_lead.recv_timeout(Duration::from_secs(10)).expect("the waiter never took the released key");
        });
    }

    /// Distinct keys do not wait on each other — the prefetch of one card must never serialize
    /// behind another card's fetch.
    /// A bounded waiter gives up at its timeout while the leader still holds the key,
    /// reports `Finished` once the leader drops, and the next claim leads again. This
    /// is the play read joining a background warm inside the marker deadline.
    #[test]
    fn claim_timeout_times_out_then_finishes() {
        static FLIGHT: OnceLock<Flight> = OnceLock::new();
        let flight = FLIGHT.get_or_init(Flight::default);
        let key = "bounded-waiter";
        let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        std::thread::scope(|scope| {
            let leader = scope.spawn(move || {
                let _turn = flight.claim(key).expect("the test is the first caller");
                held_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            });
            held_rx.recv().unwrap();
            assert!(flight.is_claimed(key), "the leader holds the key");
            let started = Instant::now();
            assert!(
                matches!(
                    flight.claim_timeout(key, Duration::from_millis(60)),
                    ClaimOutcome::TimedOut
                ),
                "a 60ms bounded wait must time out behind a held leader"
            );
            assert!(started.elapsed() >= Duration::from_millis(50), "the wait honoured its timeout");
            release_tx.send(()).unwrap();
            leader.join().unwrap();
            // The gate is gone once the leader dropped; the next bounded claim leads.
            assert!(
                matches!(
                    flight.claim_timeout(key, Duration::from_secs(1)),
                    ClaimOutcome::Led(_)
                ),
                "after the leader drops, the next caller leads"
            );
        });
    }

    #[test]
    fn distinct_keys_lead_at_the_same_time() {
        static FLIGHT: OnceLock<Flight> = OnceLock::new();
        let flight = FLIGHT.get_or_init(Flight::default);
        let first = flight.claim("a").expect("key a is free");
        let second = flight.claim("b").expect("key b leads while a is still held");
        drop(first);
        assert!(flight.claim("a").is_some(), "a finished key can be claimed again");
        drop(second);
    }
}
