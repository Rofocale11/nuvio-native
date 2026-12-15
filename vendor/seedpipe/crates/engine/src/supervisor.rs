//! The torrent actor's supervisor (DESIGN §5, §10).
//!
//! A panic in the actor must not leave a torrent that answers 503 forever. The
//! supervisor runs the actor; after a panic it logs and counts it, ends the open
//! streams (they read from the dead actor's piece table), and starts a fresh actor
//! with an empty scheduler and store on the same inbox. Peers are redialled by the
//! connector. More than [`MAX_RESTARTS`] panics within [`RESTART_WINDOW`] leave the
//! torrent failed: it refuses streams with [`EngineError::Internal`] and reports
//! the panic in its status until it is removed.

use std::{
    collections::VecDeque,
    net::SocketAddr,
    sync::{Arc, Weak, atomic::Ordering},
    time::Duration,
};

use futures::FutureExt;
use seedpipe_sched::{SchedConfig, Scheduler};
use seedpipe_store::{SlabPool, TorrentShared, TorrentStore};
use seedpipe_types::Tick;
use tokio::sync::{Notify, mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::{
    EngineError, HashPool, MonoClock, TorrentCounters, TorrentInner,
    actor::{Actor, ActorMsg},
    lock,
    meta::Meta,
};

/// Restarts allowed per torrent within [`RESTART_WINDOW`]; one more panic fails it.
pub(crate) const MAX_RESTARTS: usize = 3;
pub(crate) const RESTART_WINDOW: Duration = Duration::from_secs(60);
/// What a failed torrent answers instead of a stream.
pub(crate) const FAILED: EngineError =
    EngineError::Internal("the torrent failed repeatedly; remove it and add it again");

/// Everything a fresh actor for one torrent is built from.
pub(crate) struct ActorSeed {
    pub meta: Arc<Meta>,
    pub pool: SlabPool,
    pub clock: Arc<MonoClock>,
    pub hash: HashPool,
    pub tx: mpsc::Sender<ActorMsg>,
    pub counters: Arc<TorrentCounters>,
    pub peer_target: usize,
    pub banned: Arc<std::sync::Mutex<crate::banlist::BanList>>,
    pub poke: Arc<Notify>,
    pub cancel: CancellationToken,
    /// The connector's phase. Kept here so it outlives a dead actor: the connector
    /// stops when every sender is gone.
    pub activity: watch::Sender<Option<CancellationToken>>,
    pub network_changes: watch::Receiver<()>,
    pub sched: SchedConfig,
    pub pause_after: Tick,
    pub sleep_after: Tick,
    pub keep_warm: Tick,
    pub closed: mpsc::Sender<(SocketAddr, crate::actor::CloseNote)>,
    pub uploads: Arc<crate::outbox::UploadBudget>,
    pub swarm: Arc<crate::ext::Swarm>,
    pub limits: Arc<crate::rate::RateLimits>,
}

impl ActorSeed {
    /// Run `incarnation` of the actor, with its own scheduler and piece store, and
    /// that store's piece table (what readers read from).
    pub fn build(&self, incarnation: u32) -> (Actor, Arc<TorrentShared>) {
        let mut sched = self.sched.clone();
        sched.cap_bytes = self.pool.stats().cap * seedpipe_types::SLAB_LEN as u64;
        let wake = self.tx.clone();
        let store = TorrentStore::new(
            &self.pool,
            &self.meta.geometry,
            Box::new(move |_, _| {
                let _ = wake.try_send(ActorMsg::Wake);
            }),
        );
        let shared = store.shared().clone();
        let mut network_changes = self.network_changes.clone();
        network_changes.borrow_and_update();
        let mut actor = Actor::new(
            self.meta.clone(),
            Scheduler::new(self.meta.geometry.clone(), sched),
            store,
            self.clock.clone(),
            self.hash.clone(),
            self.tx.clone(),
            self.counters.clone(),
            self.peer_target,
            self.banned.clone(),
            self.poke.clone(),
            self.cancel.clone(),
            self.activity.clone(),
            network_changes,
        );
        actor.pause_after = self.pause_after;
        actor.sleep_after = self.sleep_after;
        actor.keep_warm = self.keep_warm;
        actor.closed = Some(self.closed.clone());
        actor.uploads = self.uploads.clone();
        actor.swarm = self.swarm.clone();
        actor.limits = self.limits.clone();
        actor.set_incarnation(incarnation);
        (actor, shared)
    }
}

/// Run the torrent's actor until it stops, restarting it after a panic.
pub(crate) async fn supervise(
    seed: ActorSeed,
    first: Actor,
    mut inbox: mpsc::Receiver<ActorMsg>,
    torrent: Weak<TorrentInner>,
) {
    let mut actor = first;
    let mut panics: VecDeque<tokio::time::Instant> = VecDeque::new();
    let mut incarnation = 0u32;
    loop {
        let run = std::panic::AssertUnwindSafe(actor.run(&mut inbox))
            .catch_unwind()
            .await;
        let Err(payload) = run else { return };
        let why = panic_message(payload.as_ref());
        // Counted once the panic is handled: a message sent after the count
        // moves reaches the next actor instead of the dead one's drained inbox.
        let counted = || {
            seed.counters
                .engine
                .actor_panics
                .fetch_add(1, Ordering::Relaxed);
        };
        let now = tokio::time::Instant::now();
        while panics
            .front()
            .is_some_and(|&at| now.duration_since(at) >= RESTART_WINDOW)
        {
            panics.pop_front();
        }
        let give_up = panics.len() >= MAX_RESTARTS;
        panics.push_back(now);
        tracing::error!(
            torrent = %seed.meta.name,
            panic = %why,
            restart = !give_up,
            "torrent actor panicked"
        );
        let Some(torrent) = torrent.upgrade() else {
            counted();
            return;
        };
        if give_up {
            *lock(&torrent.failed) = Some(why);
            end_streams(&torrent, &torrent.shared());
            reset_counters(&seed.counters);
            inbox.close();
            drain(&mut inbox);
            // Stops the connector and refuses new peers; `open` reports the failure.
            seed.cancel.cancel();
            counted();
            return;
        }
        // The new piece table first, then the inbox: a reader opened before the
        // drain is ended by it, and one opened after reads the new table.
        incarnation += 1;
        let (next, shared) = seed.build(incarnation);
        let dead = std::mem::replace(
            &mut *torrent
                .shared
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            shared,
        );
        end_streams(&torrent, &dead);
        reset_counters(&seed.counters);
        if drain(&mut inbox) {
            counted();
            return;
        }
        drop(torrent);
        // The connector drops the dead actor's peers from its live set and redials.
        if let Some(old) = seed.activity.send_replace(Some(seed.cancel.child_token())) {
            old.cancel();
        }
        counted();
        actor = next;
    }
}

/// End every open stream and prebuffer: they wait on the dead actor's piece
/// table, `dead`.
fn end_streams(torrent: &TorrentInner, dead: &TorrentShared) {
    for entry in lock(&torrent.streams).drain(..) {
        if let Some(state) = entry.state.upgrade() {
            state.remove();
        }
    }
    lock(&torrent.prebuffers).clear();
    dead.waiters().wake_all();
}

/// The gauges the dead actor kept: nothing is connected or resident any more.
fn reset_counters(c: &TorrentCounters) {
    for gauge in [
        &c.peers,
        &c.peers_open,
        &c.connected_seeders,
        &c.unchoked,
        &c.pieces_resident,
        &c.pieces_partial,
        &c.readers,
        &c.readers_paused,
    ] {
        gauge.store(0, Ordering::Relaxed);
    }
    c.requests_on_wire.store(0, Ordering::Relaxed);
    c.asleep.store(false, Ordering::Release);
}

/// Handle what was queued for the dead actor. Returns true if the torrent is
/// being stopped (a `Shutdown` was queued).
fn drain(inbox: &mut mpsc::Receiver<ActorMsg>) -> bool {
    let mut stop = false;
    while let Ok(m) = inbox.try_recv() {
        match m {
            ActorMsg::ReaderOpen { state, .. } => state.remove(),
            ActorMsg::Shutdown(done) => {
                let _ = done.send(());
                stop = true;
            }
            _ => {}
        }
    }
    stop
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".to_owned())
}
