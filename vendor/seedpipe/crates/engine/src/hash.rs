//! The hash pool: a few std threads behind a bounded queue (DESIGN §5). Large piece
//! prefixes are hashed here so runtime workers never hash; small tails are hashed
//! inline by the actor.

use std::sync::{Arc, Mutex, mpsc};

use seedpipe_store::{HashError, PartialPiece};
use seedpipe_types::{Gen, PieceIdx};
use tokio::sync::mpsc as tmpsc;

use crate::actor::ActorMsg;

/// One incremental hash step of one piece. At most one is in flight per piece.
pub(crate) struct HashJob {
    pub piece: Arc<PartialPiece>,
    /// Hash up to this byte offset.
    pub to: u32,
    /// Set when `to` is the end of the piece: compare and record the verdict.
    pub expected: Option<[u8; 20]>,
    pub reply: tmpsc::Sender<ActorMsg>,
    /// The actor run that submitted it: a restarted actor ignores older results.
    pub incarnation: u32,
}

/// What a job reports back (becomes `Event::HashProgress`).
#[derive(Debug)]
pub(crate) struct HashDone {
    pub piece: PieceIdx,
    pub generation: Gen,
    pub upto: u32,
    pub verdict: Option<bool>,
    pub incarnation: u32,
}

/// Run one job on the calling thread.
pub(crate) fn run(job: &HashJob) -> HashDone {
    let p = &job.piece;
    let result = match job.expected {
        Some(expected) => p.finish_hash(&expected).map(Some),
        None => p.hash_to(job.to).map(|_| None),
    };
    let verdict = match result {
        Ok(v) => v,
        Err(HashError::Finished) => p.verdict(),
        Err(e) => {
            tracing::warn!(piece = %p.piece(), ?e, "hash job could not run");
            None
        }
    };
    HashDone {
        piece: p.piece(),
        generation: p.generation(),
        upto: p.hash_cursor(),
        verdict,
        incarnation: job.incarnation,
    }
}

/// The process-wide hash pool. Dropping the last handle stops the threads after
/// their current job.
#[derive(Clone)]
pub struct HashPool {
    tx: mpsc::SyncSender<HashJob>,
    threads: usize,
    /// Actors holding jobs the full queue refused; woken when a slot frees up.
    waiting: Arc<Mutex<Vec<tmpsc::Sender<ActorMsg>>>>,
}

impl HashPool {
    /// `min(2, cores - 1)` threads (at least 1), queue of 2 jobs per thread.
    pub fn new() -> Self {
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        Self::with_threads(cores.saturating_sub(1).clamp(1, 2))
    }

    pub fn with_threads(threads: usize) -> Self {
        let threads = threads.max(1);
        let (tx, rx) = mpsc::sync_channel::<HashJob>(2 * threads);
        let rx = Arc::new(Mutex::new(rx));
        let waiting: Arc<Mutex<Vec<tmpsc::Sender<ActorMsg>>>> = Arc::default();
        for i in 0..threads {
            let rx = rx.clone();
            let waiting = waiting.clone();
            let spawned = std::thread::Builder::new()
                .name(format!("seedpipe-hash-{i}"))
                .spawn(move || {
                    loop {
                        let job = {
                            let rx = rx.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                            rx.recv()
                        };
                        let Ok(job) = job else { return };
                        // A queue slot just freed up: let backlogged actors retry.
                        let woken = std::mem::take(
                            &mut *waiting
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner),
                        );
                        for w in woken {
                            let _ = w.try_send(ActorMsg::Wake);
                        }
                        let done = run(&job);
                        // The actor is gone if this fails; nothing to report to.
                        let _ = job.reply.blocking_send(ActorMsg::Hash(done));
                    }
                });
            if let Err(e) = spawned {
                tracing::error!(?e, "could not start a hash thread");
            }
        }
        Self {
            tx,
            threads,
            waiting,
        }
    }

    /// Wake `actor` (with `ActorMsg::Wake`) once a queue slot frees up.
    pub(crate) fn wake_when_free(&self, actor: &tmpsc::Sender<ActorMsg>) {
        let mut w = self
            .waiting
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !w.iter().any(|x| x.same_channel(actor)) {
            w.push(actor.clone());
        }
    }

    pub fn threads(&self) -> usize {
        self.threads
    }

    /// Queue a job, or hand it back if the queue is full.
    pub(crate) fn submit(&self, job: HashJob) -> Result<(), HashJob> {
        match self.tx.try_send(job) {
            Ok(()) => Ok(()),
            Err(mpsc::TrySendError::Full(job) | mpsc::TrySendError::Disconnected(job)) => Err(job),
        }
    }
}

impl Default for HashPool {
    fn default() -> Self {
        Self::new()
    }
}
