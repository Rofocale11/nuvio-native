//! Temporary torrents ([`crate::AddOptions::temporary`]): added to play and
//! never stored, they are removed once idle for
//! [`crate::EngineConfig::temporary_linger`].

use std::{
    collections::HashMap,
    sync::{Arc, Weak, atomic::Ordering},
    time::{Duration, Instant},
};

use seedpipe_wire::Id20;
use tokio_util::sync::CancellationToken;

use crate::{Engine, EngineInner, TorrentHandle, persist::Idle};

/// How often the temporary torrents are looked at: a few atomics and locks each.
const CHECK_EVERY: Duration = Duration::from_secs(5);

impl Engine {
    /// Remove the temporary torrents unused ([`unused`]) for `temporary_linger`. `idle` is when each was first seen idle.
    async fn drop_idle_temporary(&self, idle: &mut HashMap<Id20, Idle>) {
        let after = self.inner.cfg.temporary_linger;
        let now = Instant::now();
        let temporary: Vec<_> = self
            .list()
            .into_iter()
            .filter(|t| t.is_temporary())
            .collect();
        idle.retain(|ih, _| temporary.iter().any(|t| t.info_hash() == *ih));
        let mut due = Vec::new();
        for t in temporary {
            let ih = t.info_hash();
            if !unused(&t) {
                idle.remove(&ih);
                continue;
            }
            let opened = t.opened();
            let seen = idle.entry(ih).or_insert(Idle { since: now, opened });
            if seen.opened != opened {
                *seen = Idle { since: now, opened };
            }
            if now.duration_since(seen.since) >= after {
                due.push((ih, opened));
            }
        }
        for (ih, opened) in due {
            idle.remove(&ih);
            self.drop_temporary(&ih, opened).await;
        }
    }

    /// Remove a temporary torrent unless it was kept or used since it was
    /// found idle (`opened` streams then), as [`Engine::remove`] would.
    async fn drop_temporary(&self, ih: &Id20, opened: u64) {
        let _lifecycle = self.inner.wake.lock().await;
        let handle = {
            let mut registry = self.registry_mut();
            let Some(t) = registry.get(ih) else { return };
            if !t.is_temporary() || !unused(t) || t.opened() != opened {
                return;
            }
            // Refuse new streams first, then look again for one that took its
            // reader id before seeing `closing` (as an idle unload does).
            t.inner.closing.store(true, Ordering::SeqCst);
            if t.opened() != opened {
                t.inner.closing.store(false, Ordering::SeqCst);
                return;
            }
            let handle = registry.remove(ih);
            self.payload_cap(&registry, 0);
            handle
        };
        let Some(handle) = handle else { return };
        tracing::info!(torrent = %handle.meta().name, "idle temporary torrent removed");
        handle.stop().await;
    }
}

/// Idle ([`TorrentHandle::is_idle`]), or failed: a failed torrent serves
/// nothing, and a temporary one is not kept for someone to remove.
fn unused(t: &TorrentHandle) -> bool {
    t.is_idle() || t.failure().is_some()
}

/// Looks for idle temporary torrents until the engine stops.
pub(crate) async fn run(inner: Weak<EngineInner>, cancel: CancellationToken) {
    let mut every = tokio::time::interval(CHECK_EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut idle = HashMap::new();
    loop {
        tokio::select! {
            () = cancel.cancelled() => return,
            _ = every.tick() => {}
        }
        let Some(inner) = inner.upgrade() else { return };
        let engine = Engine {
            inner: Arc::clone(&inner),
        };
        drop(inner);
        engine.drop_idle_temporary(&mut idle).await;
    }
}
