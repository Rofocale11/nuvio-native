//! Engine-wide upload and download rate limits: one token bucket per direction,
//! shared by every peer of every torrent, adjustable while running.
//!
//! Peer tasks take tokens for piece payload only (control frames are tiny and
//! never wait). A download waits before the payload is read from the socket, so
//! the kernel's receive window fills and TCP slows the sender; an upload waits
//! before the payload is written, while the peer's other messages still go out.
//!
//! Ordinary blocks wait in turn, first come first served, and take their tokens
//! only once they pass, so parked blocks hold no tokens. Streaming priority: a
//! block the scheduler requested for a reader's critical range (the bytes right
//! after its read position) skips that queue and does not wait while the
//! bucket's debt is under [`PRIORITY_DEBT`] of the limit; it goes into debt
//! instead, which the next ordinary blocks repay. The average rate still matches
//! the limit, unless critical traffic alone exceeds it, and then critical
//! blocks wait too. A critical block can still queue behind an ordinary block
//! that the same peer sent first.

use std::{
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use seedpipe_types::BLOCK_LEN;
use tokio::{
    sync::Notify,
    time::{Instant, sleep},
};

/// Bucket depth: this much of a second's limit may pass at once after idling.
const BURST: Duration = Duration::from_millis(250);
/// How far into debt a critical block may take the bucket without waiting.
const PRIORITY_DEBT: Duration = Duration::from_secs(1);
/// The lowest limit, in bytes per second (0 is unlimited): one block a second.
/// Lower would hold a block longer than peers wait for it.
pub const MIN_RATE: u64 = BLOCK_LEN as u64;

/// One direction's limit.
#[derive(Debug)]
pub struct RateLimit {
    /// Bytes per second; 0 is unlimited. Read without the lock on every block.
    rate: AtomicU64,
    bucket: Mutex<Bucket>,
    /// Woken when the limit changes, so no block waits on a stale one.
    changed: Notify,
    /// Ordinary blocks wait their turn here; critical blocks skip it.
    turn: tokio::sync::Mutex<()>,
}

#[derive(Debug)]
struct Bucket {
    /// Negative while in debt.
    tokens: f64,
    last: Instant,
}

impl Bucket {
    fn refill(&mut self, rate: u64) {
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        self.last = now;
        self.tokens = (self.tokens + elapsed * rate as f64).min(burst(rate));
    }
}

impl RateLimit {
    /// `rate` in bytes per second; 0 is unlimited, others are raised to [`MIN_RATE`].
    pub fn new(rate: u64) -> Self {
        let limit = Self {
            rate: AtomicU64::new(0),
            bucket: Mutex::new(Bucket {
                tokens: 0.0,
                last: Instant::now(),
            }),
            changed: Notify::new(),
            turn: tokio::sync::Mutex::new(()),
        };
        limit.set(rate);
        limit
    }

    /// Bytes per second; 0 is unlimited.
    pub fn get(&self) -> u64 {
        self.rate.load(Ordering::Relaxed)
    }

    /// Change the limit. Waiting blocks re-check under the new one; debt carries
    /// over. Setting the current limit again changes nothing.
    pub fn set(&self, rate: u64) {
        let rate = if rate == 0 { 0 } else { rate.max(MIN_RATE) };
        {
            let mut bucket = lock(&self.bucket);
            let old = self.get();
            if old == rate {
                return;
            }
            if old == 0 {
                bucket.tokens = burst(rate);
                bucket.last = Instant::now();
            } else {
                bucket.refill(old);
                bucket.tokens = bucket.tokens.min(burst(rate));
            }
            self.rate.store(rate, Ordering::Relaxed);
        }
        self.changed.notify_waiters();
    }

    /// Wait until `bytes` may pass. `critical`: a block for a reader's critical
    /// range (see the module docs). Cancel-safe: tokens are taken only when it
    /// returns, and a dropped call gives up its turn.
    pub async fn take(&self, bytes: usize, critical: bool) {
        if self.get() == 0 {
            return;
        }
        let _turn = if critical {
            None
        } else {
            Some(self.turn.lock().await)
        };
        loop {
            let changed = self.changed.notified();
            let wait = {
                let mut bucket = lock(&self.bucket);
                let rate = self.get();
                if rate == 0 {
                    return;
                }
                bucket.refill(rate);
                // Critical: may leave the bucket up to PRIORITY_DEBT in debt.
                // Ordinary: waits until the bucket holds the block (or a full burst).
                let needed = if critical {
                    bytes as f64 - PRIORITY_DEBT.as_secs_f64() * rate as f64
                } else {
                    (bytes as f64).min(burst(rate))
                };
                // Half a byte absorbs float rounding of the sleep.
                let deficit = needed - bucket.tokens;
                if deficit <= 0.5 {
                    bucket.tokens -= bytes as f64;
                    return;
                }
                Duration::from_secs_f64(deficit / rate as f64)
            };
            tokio::select! {
                () = sleep(wait) => {}
                () = changed => {}
            }
        }
    }
}

fn burst(rate: u64) -> f64 {
    (BURST.as_secs_f64() * rate as f64).max(f64::from(BLOCK_LEN))
}

fn lock(m: &Mutex<Bucket>) -> std::sync::MutexGuard<'_, Bucket> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The engine's two limits.
#[derive(Debug)]
pub struct RateLimits {
    pub download: RateLimit,
    pub upload: RateLimit,
}

impl RateLimits {
    pub fn new(download: u64, upload: u64) -> Self {
        Self {
            download: RateLimit::new(download),
            upload: RateLimit::new(upload),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KIB: u64 = 1024;

    /// Bytes `limit` lets through in `secs` of virtual time, taking `block`-sized
    /// chunks as fast as it allows.
    async fn pass(limit: &RateLimit, block: usize, critical: bool, secs: u64) -> u64 {
        let start = Instant::now();
        let mut passed = 0u64;
        while start.elapsed() < Duration::from_secs(secs) {
            limit.take(block, critical).await;
            passed += block as u64;
        }
        passed
    }

    #[tokio::test(start_paused = true)]
    async fn holds_the_average_to_the_limit() {
        let limit = RateLimit::new(256 * KIB);
        let passed = pass(&limit, BLOCK_LEN as usize, false, 10).await;
        let expected = 10 * 256 * KIB;
        // The burst (a quarter second) plus at most one block over.
        assert!(passed >= expected, "{passed} < {expected}");
        assert!(
            passed <= expected + 64 * KIB + u64::from(BLOCK_LEN) * 2,
            "{passed}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn unlimited_never_waits() {
        let limit = RateLimit::new(0);
        let start = Instant::now();
        for _ in 0..1000 {
            limit.take(BLOCK_LEN as usize, false).await;
        }
        assert_eq!(start.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn critical_blocks_borrow_up_to_a_second_then_wait() {
        let limit = RateLimit::new(64 * KIB);
        let start = Instant::now();
        // The burst (16 KiB) and one second of debt (64 KiB) pass at once.
        for _ in 0..5 {
            limit.take(BLOCK_LEN as usize, true).await;
        }
        assert_eq!(start.elapsed(), Duration::ZERO);
        // An ordinary block now repays the debt first: 64 KiB plus its own 16 KiB.
        limit.take(BLOCK_LEN as usize, false).await;
        assert_eq!(start.elapsed(), Duration::from_millis(1250));
        // Critical traffic alone over the limit is held to it.
        let passed = pass(&limit, BLOCK_LEN as usize, true, 10).await;
        assert!(passed <= 11 * 64 * KIB + u64::from(BLOCK_LEN), "{passed}");
    }

    /// Ordinary blocks parked in the queue hold no tokens, so a critical block
    /// passes them at once.
    #[tokio::test(start_paused = true)]
    async fn critical_blocks_pass_queued_ordinary_blocks() {
        let limit = std::sync::Arc::new(RateLimit::new(64 * KIB));
        let waiters: Vec<_> = (0..8)
            .map(|_| {
                let limit = limit.clone();
                tokio::spawn(async move { limit.take(BLOCK_LEN as usize, false).await })
            })
            .collect();
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        let start = Instant::now();
        limit.take(BLOCK_LEN as usize, true).await;
        assert_eq!(start.elapsed(), Duration::ZERO);
        for w in waiters {
            assert!(w.await.is_ok());
        }
        // The burst, then 7 ordinary blocks and the critical one at the limit.
        assert_eq!(start.elapsed(), Duration::from_secs(2));
    }

    /// A cancelled take leaves the bucket as it was.
    #[tokio::test(start_paused = true)]
    async fn a_dropped_take_holds_no_tokens() {
        let limit = RateLimit::new(MIN_RATE);
        let start = Instant::now();
        limit.take(BLOCK_LEN as usize, false).await;
        let dropped = tokio::time::timeout(
            Duration::from_millis(100),
            limit.take(BLOCK_LEN as usize, false),
        )
        .await;
        assert!(dropped.is_err());
        limit.take(BLOCK_LEN as usize, false).await;
        assert_eq!(start.elapsed(), Duration::from_secs(1));
    }

    /// Saving the same limit (any settings save) neither frees waiting blocks
    /// nor forgives debt.
    #[tokio::test(start_paused = true)]
    async fn setting_the_same_limit_changes_nothing() {
        let limit = std::sync::Arc::new(RateLimit::new(MIN_RATE));
        limit.take(BLOCK_LEN as usize, false).await;
        let waiter = {
            let limit = limit.clone();
            tokio::spawn(async move {
                let start = Instant::now();
                limit.take(BLOCK_LEN as usize, false).await;
                start.elapsed()
            })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        limit.set(MIN_RATE);
        limit.set(1);
        let waited = waiter.await.unwrap_or(Duration::ZERO);
        assert_eq!(waited, Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn a_new_limit_releases_waiters_and_applies_at_once() {
        let limit = std::sync::Arc::new(RateLimit::new(MIN_RATE));
        limit.take(BLOCK_LEN as usize, false).await;
        let waiter = {
            let limit = limit.clone();
            tokio::spawn(async move {
                let start = Instant::now();
                limit.take(BLOCK_LEN as usize, false).await;
                start.elapsed()
            })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        limit.set(0);
        let waited = waiter.await.unwrap_or(Duration::MAX);
        assert_eq!(waited, Duration::from_millis(100), "released by the change");
        assert_eq!(limit.get(), 0);
        limit.set(1);
        assert_eq!(limit.get(), MIN_RATE, "raised to the floor");
    }
}
