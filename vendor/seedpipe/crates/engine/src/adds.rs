//! Magnet adds as jobs (CDX-10): the ones still fetching metadata, and the
//! ones that failed recently with their reason, so a client that gave up
//! waiting can see what happened and cancel what it no longer wants.

use std::{
    collections::VecDeque,
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use futures::{StreamExt, future::BoxFuture, stream::BoxStream};
use seedpipe_discovery::{MetadataProgress, PeerSource, SourceCtx};
use seedpipe_wire::Id20;

use crate::{Adding, Engine, lock};

/// Failed adds kept for clients to read, at most.
const KEEP_FAILED: usize = 16;
/// How long a failed add stays listed.
const FAILED_FOR: Duration = Duration::from_secs(600);

/// How far one magnet add has got: discovery's offers and the metadata
/// lookup's connections and dial failures.
#[derive(Default)]
pub(crate) struct AddProgress {
    found: AtomicU32,
    pub(crate) metadata: MetadataProgress,
    /// A caller that did not ask for a temporary torrent joined this add: the
    /// add keeps what it registers, though that caller may stop waiting.
    pub(crate) keep: std::sync::atomic::AtomicBool,
}

/// A magnet add running in its own task.
pub(crate) struct InFlight {
    pub(crate) task: Adding,
    started: Instant,
    progress: Arc<AddProgress>,
    abort: tokio::task::AbortHandle,
}

impl InFlight {
    pub(crate) fn new(
        task: Adding,
        started: Instant,
        progress: Arc<AddProgress>,
        abort: tokio::task::AbortHandle,
    ) -> Self {
        Self {
            task,
            started,
            progress,
            abort,
        }
    }

    /// Keep what this add registers ([`AddProgress::keep`]).
    pub(crate) fn keep(&self) {
        self.progress
            .keep
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Whether this is the add that reports into `progress` (each add has its
    /// own).
    pub(crate) fn is(&self, progress: &Arc<AddProgress>) -> bool {
        Arc::ptr_eq(&self.progress, progress)
    }
}

struct FailedAdd {
    info_hash: Id20,
    started: Instant,
    ended: Instant,
    found: u32,
    connected: u32,
    last_error: Option<String>,
    error: String,
}

/// Recently failed adds, oldest first.
#[derive(Default)]
pub(crate) struct Failed(VecDeque<FailedAdd>);

impl Failed {
    fn prune(&mut self, now: Instant) {
        self.0
            .retain(|failed| now.duration_since(failed.ended) < FAILED_FOR);
    }

    fn forget(&mut self, info_hash: &Id20) -> bool {
        let before = self.0.len();
        self.0.retain(|failed| failed.info_hash != *info_hash);
        self.0.len() != before
    }
}

/// A magnet add as clients see it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddJob {
    pub info_hash: Id20,
    /// Since the add started (until it failed, for a failed one).
    pub elapsed: Duration,
    /// Peer addresses discovery has offered so far (trackers, DHT, manual
    /// peers; not PEX), repeats included.
    pub peers_found: u32,
    /// Peers the metadata lookup connected to (PEX-learned ones included).
    pub peers_connected: u32,
    /// The latest peer the lookup could not connect to or handshake with, and why.
    pub last_error: Option<String>,
    /// Why it failed; `None` while it runs.
    pub error: Option<String>,
}

/// Counts the addresses a discovery source offers.
pub(crate) struct Counted {
    inner: Arc<dyn PeerSource>,
    progress: Arc<AddProgress>,
}

impl Counted {
    pub(crate) fn wrap(
        sources: Vec<Arc<dyn PeerSource>>,
        progress: &Arc<AddProgress>,
    ) -> Vec<Arc<dyn PeerSource>> {
        sources
            .into_iter()
            .map(|inner| {
                Arc::new(Self {
                    inner,
                    progress: progress.clone(),
                }) as Arc<dyn PeerSource>
            })
            .collect()
    }
}

impl PeerSource for Counted {
    fn start(&self, info_hash: Id20, context: SourceCtx) -> BoxStream<'static, SocketAddr> {
        let progress = self.progress.clone();
        self.inner
            .start(info_hash, context)
            .inspect(move |_| {
                progress.found.fetch_add(1, Ordering::Relaxed);
            })
            .boxed()
    }

    fn local(&self) -> bool {
        self.inner.local()
    }

    fn configured(&self) -> bool {
        self.inner.configured()
    }

    fn stop(&self) -> BoxFuture<'static, ()> {
        self.inner.stop()
    }
}

impl Engine {
    /// Magnet adds still fetching metadata, then those that failed in the last
    /// ten minutes (at most 16), each newest first.
    pub fn add_jobs(&self) -> Vec<AddJob> {
        let now = Instant::now();
        let mut jobs: Vec<AddJob> = lock(&self.inner.adding)
            .iter()
            .map(|(info_hash, job)| AddJob {
                info_hash: *info_hash,
                elapsed: now.duration_since(job.started),
                peers_found: job.progress.found.load(Ordering::Relaxed),
                peers_connected: job.progress.metadata.connected(),
                last_error: job.progress.metadata.last_error(),
                error: None,
            })
            .collect();
        jobs.sort_by_key(|job| job.elapsed);
        let mut failed = lock(&self.inner.failed_adds);
        failed.prune(now);
        jobs.extend(
            failed
                .0
                .iter()
                .rev()
                .filter(|f| !jobs.iter().any(|job| job.info_hash == f.info_hash))
                .map(|f| AddJob {
                    info_hash: f.info_hash,
                    elapsed: f.ended.duration_since(f.started),
                    peers_found: f.found,
                    peers_connected: f.connected,
                    last_error: f.last_error.clone(),
                    error: Some(f.error.clone()),
                })
                .collect::<Vec<_>>(),
        );
        jobs
    }

    /// The add of `info_hash`, running or recently failed.
    pub fn add_job(&self, info_hash: &Id20) -> Option<AddJob> {
        self.add_jobs()
            .into_iter()
            .find(|job| job.info_hash == *info_hash)
    }

    /// Stop the magnet add of `info_hash` (its callers get
    /// [`crate::EngineError::Cancelled`]), or forget its failure. False when
    /// there was neither. An add whose metadata already arrived may still
    /// finish registering.
    pub fn cancel_add(&self, info_hash: &Id20) -> bool {
        let running = lock(&self.inner.adding)
            .remove(info_hash)
            .map(|job| job.abort.abort())
            .is_some();
        let failed = lock(&self.inner.failed_adds).forget(info_hash);
        running || failed
    }

    /// Note why the add of `info_hash` failed, replacing an older entry.
    pub(crate) fn add_failed(
        &self,
        info_hash: Id20,
        started: Instant,
        progress: &AddProgress,
        error: String,
    ) {
        let now = Instant::now();
        let mut failed = lock(&self.inner.failed_adds);
        failed.forget(&info_hash);
        failed.prune(now);
        if failed.0.len() >= KEEP_FAILED {
            failed.0.pop_front();
        }
        failed.0.push_back(FailedAdd {
            info_hash,
            started,
            ended: now,
            found: progress.found.load(Ordering::Relaxed),
            connected: progress.metadata.connected(),
            last_error: progress.metadata.last_error(),
            error,
        });
    }

    /// A new add of `info_hash` started: its old failure no longer applies.
    pub(crate) fn add_restarted(&self, info_hash: &Id20) {
        lock(&self.inner.failed_adds).forget(info_hash);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failures_are_bounded_and_expire() {
        let start = Instant::now();
        let mut failed = Failed::default();
        for i in 0..20u8 {
            failed.0.push_back(FailedAdd {
                info_hash: Id20::new([i; 20]),
                started: start,
                ended: start + Duration::from_secs(u64::from(i)),
                found: 0,
                connected: 0,
                last_error: None,
                error: String::new(),
            });
        }
        failed.prune(start + FAILED_FOR + Duration::from_secs(5));
        assert_eq!(failed.0.len(), 14, "the first six expired");
        assert!(failed.forget(&Id20::new([10; 20])));
        assert!(!failed.forget(&Id20::new([10; 20])));
    }
}
