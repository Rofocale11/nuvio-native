//! the shim's subtitle CANDIDATE cache.
//
// The player asks for subtitles on every detail open and again from the Search page; the automatic
// lane and the builtin OpenSubtitles provider both fan out over the network. Keeping the candidates
// in the one redb store saves that fan-out on a reopen, but only if the cache knows what it is
// storing. The old `Vec`-returning backend call could not tell an addon that timed out from one
// that answered `{"subtitles":[]}`; persisting that answer would make a provider outage look like
// "this title has no subtitles" for the whole TTL. So the three states are kept apart:
//
// - a successful non-empty answer — cached for [`CANDIDATE_TTL`];
// - a real empty answer — cached for the much shorter [`EMPTY_TTL`], because a newly installed
//   addon can change it;
// - a provider fault — NEVER cached. Only a short in-memory [`FAULT_BACKOFF`] stops a dead host
//   being asked on every poll, and an explicit Retry (or the backoff) asks it again.
//
// This is a fork-owned file; the only edit to `shim_pms.rs` is the field, the routed call sites and
// the `addons_changed()` clear.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use plx_stremio::model::{Fetch, Subtitle};

/// Candidates are stable for a long time (release names and languages do not change).
pub const CANDIDATE_TTL: Duration = Duration::from_secs(6 * 60 * 60);
/// "No subtitles" is real information, but it is not permanent — a new addon can supply them.
pub const EMPTY_TTL: Duration = Duration::from_secs(10 * 60);
/// A fault is not an answer. Keep the backoff in memory only; it must not survive a restart as a
/// reason to refuse to ask a now-healthy provider.
pub const FAULT_BACKOFF: Duration = Duration::from_secs(30);

const MAX_ROWS: usize = 512;
const MAX_CANDIDATES: usize = 80;
/// Distinct titles whose post-fault backoff is remembered. A fault entry is tiny (a key and an
/// `Instant`) and only matters for [`FAULT_BACKOFF`]; 256 is far above the titles that can fault
/// inside overlapping backoff windows. Past it the oldest fault is dropped, which merely lets
/// that provider be asked again sooner — a dropped fault is never read as an empty answer.
const MAX_FAULTS: usize = 256;

#[derive(serde::Serialize, serde::Deserialize)]
struct Answer {
    empty: bool,
    subs: Vec<Subtitle>,
}

#[derive(Default)]
struct Inner {
    rows: HashMap<String, (Instant, bool, Arc<Vec<Subtitle>>)>,
    faults: HashMap<String, Instant>,
}

/// One cache for the whole shim. Rows are shared as `Arc<Vec<_>>` so a reader never copies a list
/// under the lock; the redb table does the persistence and applies the 50 MiB budget's shedding.
pub struct SubtitleCache {
    /// The injected store; `None` is memory-only (the tests that pass `None` stay isolated
    /// from every other test's durable rows by construction, not by a cfg(test) fork).
    store: Option<Arc<plx_nuvio_store::Store>>,
    inner: Mutex<Inner>,
    flight: crate::shim_flight::Flight,
}

impl Default for SubtitleCache {
    fn default() -> Self {
        SubtitleCache { store: None, inner: Mutex::new(Inner::default()), flight: crate::shim_flight::Flight::default() }
    }
}

impl SubtitleCache {
    pub fn open(store: Option<Arc<plx_nuvio_store::Store>>) -> Arc<SubtitleCache> {
        Arc::new(SubtitleCache { store, ..SubtitleCache::default() })
    }

    /// The redb key for one item. The type is part of it: a movie and a show can share an id.
    pub fn key(type_: &str, id: &str) -> String {
        format!("{type_}\u{0}{id}")
    }

    fn ttl(empty: bool) -> Duration {
        if empty { EMPTY_TTL } else { CANDIDATE_TTL }
    }

    fn durable_get(&self, key: &str) -> Option<Vec<u8>> {
        self.store.as_deref()?.cache_get(plx_nuvio_store::NuvioCache::Subtitles, key)
    }

    fn durable_put(&self, key: &str, bytes: &[u8], ttl: Duration) {
        if let Some(store) = self.store.as_deref() {
            let _ = store.cache_put(plx_nuvio_store::NuvioCache::Subtitles, key, ttl, bytes);
        }
    }

    /// A live answer, from memory or from the durable table. A row past its TTL is dropped, not
    /// returned — the same rule `plx_nuvio_store::cache_get` applies to the on-disk envelope.
    pub fn get(&self, key: &str) -> Option<Arc<Vec<Subtitle>>> {
        {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((at, empty, rows)) = g.rows.get(key) {
                if at.elapsed() < Self::ttl(*empty) {
                    return Some(Arc::clone(rows));
                }
                g.rows.remove(key);
            }
        }
        // Durable read + decode outside the lock (redb IO must not block other titles);
        // publishing re-checks under the lock so a concurrent commit's fresher row wins
        // over this older durable snapshot instead of being clobbered by it.
        let bytes = self.durable_get(key)?;
        let answer: Answer = serde_json::from_slice(&bytes).ok()?;
        let rows = if answer.empty { Arc::new(Vec::new()) } else { Arc::new(answer.subs) };
        self.publish(key, Instant::now(), answer.empty, &rows);
        Some(rows)
    }

    /// Evict the oldest row when the map is full, so an insert never grows it past
    /// [`MAX_ROWS`]. The evicted title's candidates stay in the redb table (or are
    /// re-fetched), so no title becomes unreachable. Caller holds the lock.
    fn evict_oldest_row(rows: &mut HashMap<String, (Instant, bool, Arc<Vec<Subtitle>>)>) {
        if rows.len() >= MAX_ROWS {
            if let Some(oldest) = rows.iter().min_by_key(|(_, (at, _, _))| *at).map(|(k, _)| k.clone()) {
                rows.remove(&oldest);
            }
        }
    }

    /// Insert a row under the lock, evicting the oldest past [`MAX_ROWS`]. If a live row
    /// for `key` already landed (a concurrent commit), it is kept: later reads serve the
    /// fresher row, so it is never lost to this older durable snapshot. The in-flight
    /// caller still answers from the durable row it fetched, as the locked version did.
    fn publish(&self, key: &str, at: Instant, empty: bool, rows: &Arc<Vec<Subtitle>>) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((existing_at, existing_empty, _)) = g.rows.get(key) {
            if existing_at.elapsed() < Self::ttl(*existing_empty) {
                return;
            }
            g.rows.remove(key);
        }
        Self::evict_oldest_row(&mut g.rows);
        g.rows.insert(key.to_string(), (at, empty, Arc::clone(rows)));
    }

    /// Is this key inside its short post-fault backoff? A `true` means "do not ask again yet",
    /// never "the answer is empty".
    pub fn faulted(&self, key: &str) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
            .faults.get(key).is_some_and(|at| at.elapsed() < FAULT_BACKOFF)
    }

    fn note_fault(&self, key: &str) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        // Past [`MAX_FAULTS`] drop the oldest fault: its backoff simply ends early and the
        // provider is asked again on the next try. Re-noting a remembered fault only
        // refreshes its timestamp and evicts nobody.
        if !g.faults.contains_key(key) && g.faults.len() >= MAX_FAULTS {
            if let Some(oldest) = g.faults.iter().min_by_key(|(_, at)| *at).map(|(k, _)| k.clone()) {
                g.faults.remove(&oldest);
            }
        }
        g.faults.insert(key.to_string(), Instant::now());
    }

    fn commit(&self, key: &str, fetched: &Fetch<Subtitle>) {
        let empty = fetched.rows.is_empty();
        let answer = Answer { empty, subs: fetched.rows.iter().take(MAX_CANDIDATES).cloned().collect() };
        if let Ok(bytes) = serde_json::to_vec(&answer) {
            self.durable_put(key, &bytes, Self::ttl(empty));
        }
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.faults.remove(key);
        Self::evict_oldest_row(&mut g.rows);
        g.rows.insert(key.to_string(), (Instant::now(), empty, Arc::new(answer.subs)));
    }

    /// Drop everything that depends on the addon set (Settings change, profile switch). Faults go
    /// too: a provider that was down under the old set must be asked at once under the new one.
    pub fn clear(&self) {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).faults.clear();
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).rows.clear();
        if let Some(store) = self.store.as_deref() {
            let _ = plx_nuvio_store::clear_table_in(store, plx_nuvio_store::Table::SubtitleCache);
        }
    }
}

/// Read through the cache, or make exactly one fetch and cache it. A failed fetch is returned to
/// the caller with its rows (partial answers are useful) but sets only the in-memory backoff;
/// nothing about the outage is persisted. `Flight` keeps a miss from being fetched twice when the
/// automatic lane and the Search page ask for the same title together.
pub fn fetch_cached(
    cache: &Arc<SubtitleCache>,
    key: &str,
    fetch: impl FnOnce() -> Fetch<Subtitle>,
) -> Fetch<Subtitle> {
    loop {
        if let Some(rows) = cache.get(key) {
            return Fetch::ok((*rows).clone(), 1, 1);
        }
        if cache.faulted(key) {
            return Fetch::with_fault(Vec::new(), 0, 1);
        }
        let Some(_turn) = cache.flight.claim(key) else { continue };
        let fetched = fetch();
        if !fetched.faulted {
            cache.commit(key, &fetched);
            return fetched;
        }
        cache.note_fault(key);
        return fetched;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(lang: &str) -> Subtitle {
        Subtitle { url: format!("https://example.test/{lang}.srt"), lang: lang.into(), ..Default::default() }
    }

    #[test]
    fn an_empty_answer_is_cached_but_a_fault_is_not() {
        let cache = SubtitleCache::open(None);
        let key = SubtitleCache::key("movie", "tt-empty");
        let first = fetch_cached(&cache, &key, || Fetch::ok(Vec::new(), 1, 1));
        assert!(!first.faulted && first.rows.is_empty());
        let mut calls = 0;
        let second = fetch_cached(&cache, &key, || { calls += 1; Fetch::ok(vec![row("en")], 1, 1) });
        assert_eq!(calls, 0, "a real empty answer is cached for a short while");
        assert!(second.rows.is_empty());

        let fault_key = SubtitleCache::key("movie", "tt-fault");
        let fault = fetch_cached(&cache, &fault_key, || Fetch::with_fault(Vec::new(), 0, 1));
        assert!(fault.faulted);
        // Inside the backoff, no provider call is made; the returned state is still a FAULT.
        let backed_off = fetch_cached(&cache, &fault_key, || { calls += 1; Fetch::ok(vec![row("en")], 1, 1) });
        assert!(backed_off.faulted && calls == 0);
        cache.inner.lock().unwrap().faults.remove(&fault_key);
        let recovered = fetch_cached(&cache, &fault_key, || Fetch::ok(vec![row("en")], 1, 1));
        assert!(!recovered.faulted && recovered.rows.len() == 1);
    }

    /// A durable snapshot decoded while a fresher commit lands must not clobber that
    /// commit when it publishes (the lock-free window in [`SubtitleCache::get`]).
    #[test]
    fn an_older_snapshot_publish_does_not_clobber_a_fresher_commit() {
        let cache = SubtitleCache::open(None);
        let key = SubtitleCache::key("movie", "tt-race");
        cache.publish(&key, Instant::now(), false, &Arc::new(vec![row("fr")]));
        // The older snapshot's publish is a no-op against the live row.
        cache.publish(&key, Instant::now(), false, &Arc::new(vec![row("de")]));
        let got = cache.get(&key).expect("the committed row is served");
        assert_eq!(got[0].lang, "fr");
    }

    /// Past [`MAX_FAULTS`] the oldest fault is dropped; re-noting a remembered fault at
    /// the cap refreshes it and evicts nobody. A dropped fault ends the backoff only —
    /// the next ask goes to the provider, it does not read as an empty answer.
    #[test]
    fn the_fault_map_is_capped_oldest_first() {
        let cache = SubtitleCache::open(None);
        let key = |id: &str| SubtitleCache::key("movie", id);
        for i in 0..MAX_FAULTS {
            cache.note_fault(&key(&format!("tt-fault-{i}")));
        }
        assert!(cache.faulted(&key("tt-fault-0")), "at the cap the oldest fault still backs off");

        let extra = key("tt-fault-extra");
        cache.note_fault(&extra);
        assert!(!cache.faulted(&key("tt-fault-0")), "the oldest fault is dropped past the cap");
        assert!(cache.faulted(&extra));
        assert!(cache.faulted(&key("tt-fault-1")), "only the oldest fault leaves");

        cache.note_fault(&key("tt-fault-1"));
        assert!(cache.faulted(&key("tt-fault-1")), "re-noting refreshes the same fault");
        assert!(cache.faulted(&key("tt-fault-2")), "a refresh at the cap evicts nobody");

        // The dropped fault is asked again — the three-state contract survives the cap.
        let mut calls = 0;
        let got = fetch_cached(&cache, &key("tt-fault-0"), || {
            calls += 1;
            Fetch::ok(vec![row("en")], 1, 1)
        });
        assert_eq!(calls, 1, "a dropped fault re-asks the provider instead of answering empty");
        assert!(!got.faulted && got.rows.len() == 1);
    }
}
