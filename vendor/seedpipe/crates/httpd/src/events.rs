//! `GET /api/v1/events`: a Server-Sent Events stream of library changes
//! (API-6), so clients stop polling.
//!
//! One sampler per router compares the engine's state once a second and
//! broadcasts what changed. It runs only while someone listens. Each client
//! reads from a shared ring of [`BUFFERED`] events: one that falls behind
//! gets a `resync` event (refetch the state) instead of the events it missed,
//! so a slow client costs no memory.

use std::{
    collections::{BTreeMap, BTreeSet},
    convert::Infallible,
    sync::{Arc, Mutex, atomic::Ordering},
    time::Duration,
};

use axum::{
    Extension,
    extract::State,
    http::{StatusCode, header},
    response::{
        IntoResponse, Response, Sse,
        sse::{Event, KeepAlive},
    },
};
use futures::{Stream, StreamExt, stream};
use seedpipe_engine::{Engine, Entry};
use seedpipe_wire::Id20;
use serde_json::json;
use tokio::sync::broadcast;

use crate::problem::Problem;

/// Events kept for slow clients.
const BUFFERED: usize = 256;
/// Most clients at once.
pub(crate) const MAX_CLIENTS: usize = 32;
/// How often the sampler compares states.
const SAMPLE_EVERY: Duration = Duration::from_secs(1);

/// The router's event source: a sampler started by the first client.
#[derive(Clone)]
pub(crate) struct Hub(Arc<HubInner>);

struct HubInner {
    events: broadcast::Sender<Arc<Change>>,
    /// Whether a sampler runs (checked with the receiver count under this lock,
    /// so a client that subscribes as the last one leaves finds a sampler).
    sampling: Mutex<bool>,
}

impl Default for Hub {
    fn default() -> Self {
        Self(Arc::new(HubInner {
            events: broadcast::channel(BUFFERED).0,
            sampling: Mutex::new(false),
        }))
    }
}

/// One change as sent: its event name and JSON data.
#[derive(Debug, PartialEq)]
struct Change {
    kind: &'static str,
    data: serde_json::Value,
}

/// What the sampler compares, per torrent.
#[derive(Clone, PartialEq, Default)]
struct Seen {
    state: &'static str,
    /// Open streams: id, file index and whether it is a prebuffer session.
    streams: BTreeMap<u64, (u32, bool)>,
}

#[derive(Default)]
struct Snapshot {
    torrents: BTreeMap<Id20, Seen>,
    /// Adds in flight, and those that failed.
    resolving: BTreeSet<Id20>,
    failed: BTreeSet<Id20>,
}

fn state_of(entry: &Entry) -> &'static str {
    match entry {
        Entry::Stored(_) => "stored",
        Entry::Active(t) if t.failure().is_some() => "failed",
        Entry::Active(t) if t.counters().asleep.load(Ordering::Relaxed) => "asleep",
        Entry::Active(_) => "awake",
    }
}

fn snapshot(engine: &Engine) -> Snapshot {
    let mut torrents = BTreeMap::new();
    for entry in engine.entries() {
        let streams = match &entry {
            Entry::Active(t) => t
                .stream_statuses()
                .into_iter()
                .map(|s| (s.id.0, (s.file.0, s.prebuffer)))
                .collect(),
            Entry::Stored(_) => BTreeMap::new(),
        };
        let state = state_of(&entry);
        torrents.insert(entry.info_hash(), Seen { state, streams });
    }
    let mut resolving = BTreeSet::new();
    let mut failed = BTreeSet::new();
    for job in engine.add_jobs() {
        if job.error.is_some() {
            failed.insert(job.info_hash);
        } else {
            resolving.insert(job.info_hash);
        }
    }
    Snapshot {
        torrents,
        resolving,
        failed,
    }
}

/// What changed from `old` to `new`, in a stable order.
fn changes(old: &Snapshot, new: &Snapshot, engine: &Engine) -> Vec<Change> {
    let mut out = Vec::new();
    let change = |kind, data| Change { kind, data };
    for ih in new.resolving.difference(&old.resolving) {
        out.push(change("add.started", json!({"info_hash": ih.as_string()})));
    }
    for ih in new.failed.difference(&old.failed) {
        let error = engine.add_job(ih).and_then(|job| job.error);
        out.push(change(
            "add.failed",
            json!({"info_hash": ih.as_string(), "error": error}),
        ));
    }
    for (ih, seen) in &new.torrents {
        let hash = ih.as_string();
        match old.torrents.get(ih) {
            None => out.push(change(
                "torrent.added",
                json!({"info_hash": hash, "state": seen.state}),
            )),
            Some(before) if before.state != seen.state => out.push(change(
                "torrent.state",
                json!({"info_hash": hash, "state": seen.state, "previous": before.state}),
            )),
            Some(_) => {}
        }
        let before = old.torrents.get(ih).map(|s| &s.streams);
        for (id, (file, prebuffer)) in &seen.streams {
            if before.is_none_or(|b| !b.contains_key(id)) {
                out.push(change(
                    "stream.started",
                    json!({"info_hash": hash, "stream_id": id, "file_index": file, "prebuffer": prebuffer}),
                ));
            }
        }
        for (id, (file, prebuffer)) in before.into_iter().flatten() {
            if !seen.streams.contains_key(id) {
                out.push(change(
                    "stream.stopped",
                    json!({"info_hash": hash, "stream_id": id, "file_index": file, "prebuffer": prebuffer}),
                ));
            }
        }
    }
    for (ih, seen) in &old.torrents {
        if !new.torrents.contains_key(ih) {
            let hash = ih.as_string();
            for (id, (file, prebuffer)) in &seen.streams {
                out.push(change(
                    "stream.stopped",
                    json!({"info_hash": hash, "stream_id": id, "file_index": file, "prebuffer": prebuffer}),
                ));
            }
            out.push(change("torrent.removed", json!({"info_hash": hash})));
        }
    }
    out
}

impl Hub {
    fn subscribe(&self, engine: &Engine) -> Option<broadcast::Receiver<Arc<Change>>> {
        let mut sampling = self
            .0
            .sampling
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.0.events.receiver_count() >= MAX_CLIENTS {
            return None;
        }
        let rx = self.0.events.subscribe();
        if !*sampling {
            *sampling = true;
            tokio::spawn(sample(self.clone(), engine.clone()));
        }
        Some(rx)
    }
}

/// Compare states every [`SAMPLE_EVERY`] and broadcast the changes, until no
/// client listens.
async fn sample(hub: Hub, engine: Engine) {
    let mut seen = snapshot(&engine);
    let mut every = tokio::time::interval(SAMPLE_EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    every.tick().await;
    loop {
        every.tick().await;
        {
            let mut sampling = hub
                .0
                .sampling
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if hub.0.events.receiver_count() == 0 {
                *sampling = false;
                return;
            }
        }
        let now = snapshot(&engine);
        for change in changes(&seen, &now, &engine) {
            let _ = hub.0.events.send(Arc::new(change));
        }
        seen = now;
    }
}

const TOO_MANY_CLIENTS: Problem = Problem::new(
    StatusCode::SERVICE_UNAVAILABLE,
    "too-many-event-clients",
    "too many clients are reading events; retry later",
)
.with_retry_after("5");

fn event(change: &Change, id: u64) -> Event {
    Event::default()
        .event(change.kind)
        .id(id.to_string())
        .data(change.data.to_string())
}

fn stream_of(
    rx: broadcast::Receiver<Arc<Change>>,
) -> impl Stream<Item = Result<Event, Infallible>> + Send {
    let ready = Event::default().event("ready").data("{}");
    let changes = stream::unfold((rx, 0u64), |(mut rx, id)| async move {
        let id = id + 1;
        match rx.recv().await {
            Ok(change) => Some((event(&change, id), (rx, id))),
            Err(broadcast::error::RecvError::Lagged(missed)) => {
                let data = json!({ "missed": missed }).to_string();
                Some((Event::default().event("resync").data(data), (rx, id)))
            }
            Err(broadcast::error::RecvError::Closed) => None,
        }
    });
    stream::once(async { ready }).chain(changes).map(Ok)
}

/// `GET /api/v1/events`.
pub(crate) async fn events(
    State(engine): State<Engine>,
    Extension(hub): Extension<Hub>,
) -> Response {
    let Some(rx) = hub.subscribe(&engine) else {
        return TOO_MANY_CLIENTS.into_response();
    };
    (
        [(header::CACHE_CONTROL, "no-store")],
        Sse::new(stream_of(rx)).keep_alive(KeepAlive::default()),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash(n: u8) -> Id20 {
        Id20::new([n; 20])
    }

    #[tokio::test]
    async fn changes_name_what_came_went_and_moved() {
        let engine = Engine::start(seedpipe_engine::EngineConfig {
            listen: None,
            dht: false,
            upnp: false,
            ..seedpipe_engine::EngineConfig::default()
        })
        .await;
        let seen = |state, streams: &[(u64, u32, bool)]| Seen {
            state,
            streams: streams.iter().map(|&(id, f, p)| (id, (f, p))).collect(),
        };
        let old = Snapshot {
            torrents: [
                (hash(1), seen("stored", &[])),
                (hash(2), seen("awake", &[(7, 0, false)])),
            ]
            .into(),
            resolving: [hash(9)].into(),
            failed: BTreeSet::new(),
        };
        let new = Snapshot {
            torrents: [
                (hash(1), seen("awake", &[(8, 1, true)])),
                (hash(3), seen("stored", &[])),
            ]
            .into(),
            resolving: BTreeSet::new(),
            failed: [hash(9)].into(),
        };
        let kinds: Vec<&str> = changes(&old, &new, &engine)
            .iter()
            .map(|c| c.kind)
            .collect();
        assert_eq!(
            kinds,
            [
                "add.failed",
                "torrent.state",
                "stream.started",
                "torrent.added",
                "stream.stopped",
                "torrent.removed"
            ]
        );
        assert!(changes(&new, &new, &engine).is_empty());
        engine.shutdown().await;
    }

    /// Clients are capped, and the sampler stops once the last one leaves.
    #[tokio::test]
    async fn the_sampler_runs_only_while_clients_listen() {
        let engine = Engine::start(seedpipe_engine::EngineConfig {
            listen: None,
            dht: false,
            upnp: false,
            ..seedpipe_engine::EngineConfig::default()
        })
        .await;
        let hub = Hub::default();
        let sampling = || *hub.0.sampling.lock().unwrap_or_else(|e| e.into_inner());
        assert!(!sampling());
        let clients: Vec<_> = (0..MAX_CLIENTS)
            .map_while(|_| hub.subscribe(&engine))
            .collect();
        assert_eq!(clients.len(), MAX_CLIENTS);
        assert!(hub.subscribe(&engine).is_none(), "over the cap");
        assert!(sampling());
        drop(clients);
        tokio::time::sleep(SAMPLE_EVERY * 2 + Duration::from_millis(200)).await;
        assert!(!sampling(), "the sampler outlived its clients");
        let again = hub.subscribe(&engine);
        assert!(again.is_some() && sampling(), "a new client restarts it");
        engine.shutdown().await;
    }
}
