//! Durable catalog pages for the shim's Home/Library shelves — stale-while-revalidate.
//!
//! The catalog rows used to live only in [`crate::shim_pms`]'s in-memory `catalogs` map, so every
//! TV relaunch re-fetched the first page of every addon catalog (the ~15 s cold launch). This
//! module keeps the last successful fill in the one redb store. A relaunch with an unchanged addon
//! set paints Home/Library from those rows immediately, then revalidates them in the background.
//!
//! [`CATALOG_TTL`] is a FRESHNESS hint, not an expiry: a row older than it is still served, and its
//! reader starts a background revalidation. That is what keeps a launch fast even after a long gap
//! — an addon publishes no "content changed" signal, so the only alternative is to ask it before
//! painting, which is the slow launch this module removed. The durable envelope uses a much longer
//! window so budget maintenance cannot throw away a still-useful row; the row's own `at` travels
//! with it, so a stale row cannot masquerade as fresh after a restart.
//!
//! Configuration changes are detected exactly by the caller: the key is namespaced by the addon
//! fingerprint AND the catalog declarations from the installed manifests. Adding, removing,
//! disabling or re-pointing an addon — or a manifest that adds a catalog or changes its genres —
//! produces a different namespace, so old rows are simply missed. A provider fault is never
//! written; the caller's existing 30 s backoff governs retries.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use plx_stremio::model::MetaPreview;

/// When a row counts as fresh. Past this age a reader still serves it but revalidates it.
pub const CATALOG_TTL: Duration = Duration::from_secs(15 * 60);

/// The redb envelope's own window. Longer than `CATALOG_TTL` on purpose: an old row is still the
/// best answer we have until the revalidation lands, so maintenance must not purge it underneath
/// the reader. The row carries its real fetch time in `CachedCatalog::at`.
const CATALOG_DURABLE_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// In-memory ceiling on the catalog answers held at once. Each entry is a whole catalog page
/// (~100 previews), so 128 bounds memory at ~12,800 previews worst-case while staying comfortably
/// above the shelves one launch paints (a few dozen); genre-by-genre browsing past it is the
/// unbounded tail this cuts off. Past the ceiling the oldest-inserted answer is evicted from
/// memory ONLY — its durable redb row stays, so the next paint re-reads the store (the `get`
/// path's existing lock-free decode) instead of re-fetching from the addon.
const MAX_CATALOG_ROWS: usize = 128;

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct CachedCatalog {
    pub rows: Vec<MetaPreview>,
    pub exhausted: bool,
    /// Unix seconds when the rows were fetched. Travels with the durable row so a restart keeps
    /// the age honest: a stale row must be recognised and revalidated, not treated as fresh.
    pub at: i64,
}

#[derive(Default)]
struct Inner {
    /// `(insertion sequence, answer)` per key. The sequence — not `CachedCatalog::at`, which is
    /// the fetch time and ties within a second — makes oldest-first eviction deterministic.
    rows: HashMap<String, (u64, CachedCatalog)>,
    next_seq: u64,
}

impl Inner {
    /// Insert or refresh an in-memory answer, evicting the oldest-inserted entry past
    /// [`MAX_CATALOG_ROWS`]. Memory only: the durable row is left untouched and remains the
    /// backstop. Refreshing an existing key evicts nobody.
    fn insert(&mut self, key: String, answer: CachedCatalog) {
        if !self.rows.contains_key(&key) && self.rows.len() >= MAX_CATALOG_ROWS {
            if let Some(oldest) =
                self.rows.iter().min_by_key(|(_, (seq, _))| *seq).map(|(k, _)| k.clone())
            {
                self.rows.remove(&oldest);
            }
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        self.rows.insert(key, (seq, answer));
    }
}

pub struct CatalogCache {
    /// The injected store; `None` is memory-only.
    store: Option<Arc<plx_nuvio_store::Store>>,
    inner: Mutex<Inner>,
}

impl Default for CatalogCache {
    fn default() -> Self {
        CatalogCache { store: None, inner: Mutex::new(Inner::default()) }
    }
}

fn now_secs() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// The store wraps cached values in an 8-byte big-endian expiry. Read the payload with or without
/// that prefix so a row written by either format can still be served.
/// Whether `b` is still the same fill as `a` (same fetch time, exhaustion and row
/// identities). Used to keep a stale-mark from publishing over a fresher concurrent fill;
/// `MetaPreview` has no `PartialEq`, so identity is compared on the fields a fill changes.
fn same_catalog_snapshot(a: &CachedCatalog, b: &CachedCatalog) -> bool {
    a.at == b.at
        && a.exhausted == b.exhausted
        && a.rows.len() == b.rows.len()
        && a.rows.iter().zip(&b.rows).all(|(x, y)| x.type_ == y.type_ && x.id == y.id && x.name == y.name)
}

fn decode_answer(bytes: &[u8]) -> Option<CachedCatalog> {
    serde_json::from_slice::<CachedCatalog>(bytes)
        .ok()
        .or_else(|| serde_json::from_slice::<CachedCatalog>(bytes.get(8..)?).ok())
}

impl CatalogCache {
    pub fn open(store: Option<Arc<plx_nuvio_store::Store>>) -> CatalogCache {
        CatalogCache { store, inner: Mutex::new(Inner::default()) }
    }

    /// The key includes the namespace so a configuration change cannot read stale rows, and the
    /// genre because a genre-filtered fill stores a different set.
    pub fn key(namespace: &str, catalog: &str, genre: Option<&str>) -> String {
        format!("{namespace}\u{0}{catalog}\u{0}{}", genre.unwrap_or(""))
    }

    /// Read the raw table, NOT `cache_get`: the envelope's expiry is a maintenance hint, not a
    /// reason to blank a shelf. Freshness is the caller's decision, made from `CachedCatalog::at`.
    fn durable_get(&self, key: &str) -> Option<Vec<u8>> {
        self.store.as_deref()?.get(plx_nuvio_store::Table::CatalogCache, key)
    }

    fn durable_put(&self, key: &str, bytes: &[u8]) {
        if let Some(store) = self.store.as_deref() {
            let _ = store.cache_put(
                plx_nuvio_store::NuvioCache::Catalogs, key, CATALOG_DURABLE_TTL, bytes,
            );
        }
    }

    /// The last known rows, from memory or from the durable table. A row past [`CATALOG_TTL`] is
    /// still returned — the caller uses `CachedCatalog::at` to decide whether to revalidate it.
    /// Missing rows (first launch, addon change, or a cleared table) still miss.
    pub fn get(&self, key: &str) -> Option<CachedCatalog> {
        {
            let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((_, answer)) = g.rows.get(key) {
                return Some(answer.clone());
            }
        }
        // The durable read and the JSON decode run OUTSIDE the lock: they are redb IO and
        // CPU work a hub repaint used to pay while every other reader waited. Publishing
        // re-checks under the lock, so a fill that landed meanwhile (fresher rows) is
        // served instead of being clobbered by this older snapshot.
        let bytes = self.durable_get(key)?;
        let answer = decode_answer(&bytes)?;
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, existing)) = g.rows.get(key) {
            return Some(existing.clone());
        }
        g.insert(key.to_string(), answer.clone());
        Some(answer)
    }

    /// Store a successful fill. Faults are the caller's business and never reach this method.
    pub fn put(&self, key: &str, rows: Vec<MetaPreview>, exhausted: bool) {
        let answer = CachedCatalog { rows, exhausted, at: now_secs() };
        if let Ok(bytes) = serde_json::to_vec(&answer) {
            self.durable_put(key, &bytes);
        }
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).insert(key.to_string(), answer);
    }

    /// Mark a row stale without dropping it. Used by the explicit Sync action: the rows stay
    /// painted, but the next reader sees an old `at` and revalidates them from the addon.
    pub fn mark_stale(&self, key: &str) {
        let old = now_secs() - CATALOG_TTL.as_secs() as i64 - 1;
        // Snapshot the row to stale under the lock (or off the durable table), then do the
        // serialize + durable write with no lock held — redb IO must not block readers.
        let base = {
            let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.rows.get(key).map(|(_, answer)| answer.clone())
        }
        .or_else(|| self.durable_get(key).and_then(|bytes| decode_answer(&bytes)));
        let Some(base) = base else { return };
        let mut marked = base.clone();
        marked.at = old;
        if let Ok(bytes) = serde_json::to_vec(&marked) {
            self.durable_put(key, &bytes);
        }
        self.publish_marked(key, &base, marked);
    }

    /// Publish a stale-marked row only if the in-memory row is still the snapshot that was
    /// marked. A fill that landed meanwhile carries fresher rows/`at` and must not be
    /// overwritten with the stale-marked older answer (its own durable write already
    /// landed too, and a marked-stale durable row self-heals through the reader's
    /// background revalidation). Returns whether the mark was published.
    fn publish_marked(&self, key: &str, base: &CachedCatalog, marked: CachedCatalog) -> bool {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, current)) = g.rows.get(key) {
            if !same_catalog_snapshot(current, base) {
                return false;
            }
        }
        g.insert(key.to_string(), marked);
        true
    }

    /// An addon-set change makes every row's namespace stale. Drop the durable rows too, so the
    /// 50 MiB budget is not spent on answers that can never be read again.
    pub fn clear(&self) {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).rows.clear();
        if let Some(store) = self.store.as_deref() {
            let _ = plx_nuvio_store::clear_table_in(store, plx_nuvio_store::Table::CatalogCache);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preview(id: &str) -> MetaPreview {
        MetaPreview { id: id.into(), type_: "movie".into(), name: id.into(), ..Default::default() }
    }

    #[test]
    fn a_seeded_catalog_is_served_without_touching_the_addon() {
        let cache = CatalogCache::open(None);
        let key = CatalogCache::key("ns-1", "addon/movie/top", None);
        assert!(cache.get(&key).is_none());
        cache.put(&key, vec![preview("tt1"), preview("tt2")], true);
        let got = cache.get(&key).expect("the seeded answer survives the read");
        assert_eq!(got.rows.len(), 2);
        assert!(got.exhausted);
        assert_eq!(got.rows[0].id, "tt1");
    }

    #[test]
    fn the_namespace_and_genre_are_part_of_the_key() {
        let a = CatalogCache::key("ns-1", "cat", None);
        let b = CatalogCache::key("ns-2", "cat", None);
        let c = CatalogCache::key("ns-1", "cat", Some("horror"));
        assert_ne!(a, b, "an addon-set change must miss the old rows");
        assert_ne!(a, c, "a genre-filtered fill is a different answer");
    }

    /// The shim test at `shim_pms.rs`'s `a_relaunch_reads_catalog_pages_from_the_durable_window`
    /// only clears the old in-memory map; the new cache still answers from its own memory. This
    /// one closes and reopens the actual redb so a warm shelf after a real TV relaunch is covered.
    #[test]
    fn a_relaunch_reopens_the_store_and_reads_the_catalog_page() {
        let dir = std::env::temp_dir().join(format!("nuvio-catalog-restart-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("t.redb");
        let key = CatalogCache::key("restart-ns", "addon/movie/top", None);

        let store = plx_nuvio_store::Store::open_at(&path).unwrap();
        let before = CatalogCache::open(Some(store.clone()));
        before.put(&key, vec![preview("tt-persisted")], true);
        drop(before);
        drop(store);

        let reopened_store = plx_nuvio_store::Store::open_at(&path).unwrap();
        let after = CatalogCache::open(Some(reopened_store.clone()));
        let got = after.get(&key).expect("the shelf survived a full store reopen");
        assert_eq!(got.rows[0].id, "tt-persisted");
        assert!(got.exhausted);

        // A row past its freshness window is STILL served — the caller revalidates it in the
        // background instead of blanking the shelf while an addon answers.
        let stale_key = CatalogCache::key("restart-ns", "addon/movie/old", None);
        let stale = CachedCatalog {
            rows: vec![preview("tt-old")],
            exhausted: true,
            at: now_secs() - CATALOG_TTL.as_secs() as i64 - 60,
        };
        reopened_store.cache_put(
            plx_nuvio_store::NuvioCache::Catalogs,
            &stale_key,
            CATALOG_DURABLE_TTL,
            serde_json::to_vec(&stale).unwrap().as_slice(),
        ).unwrap();
        let got = after.get(&stale_key).expect("a stale row is served, not dropped");
        assert_eq!(got.rows[0].id, "tt-old");
        assert!(now_secs().saturating_sub(got.at) >= CATALOG_TTL.as_secs() as i64);

        // An explicit Sync marks the row stale without dropping it: it still answers, but with
        // an old timestamp so the shim's reader revalidates it from the addon.
        after.mark_stale(&key);
        let marked = after.get(&key).expect("stale marking must never blank a shelf");
        assert_eq!(marked.rows[0].id, "tt-persisted");
        assert!(now_secs().saturating_sub(marked.at) >= CATALOG_TTL.as_secs() as i64);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A stale-mark computed from an older snapshot must not publish over a fresher fill
    /// that landed while the mark was being prepared (the lock-free window in
    /// [`CatalogCache::mark_stale`]).
    #[test]
    fn a_stale_mark_does_not_clobber_a_fresher_fill() {
        let cache = CatalogCache::open(None);
        let key = CatalogCache::key("ns-race", "addon/movie/top", None);
        cache.put(&key, vec![preview("tt-old")], true);
        let base = cache.get(&key).unwrap();
        let mut marked = base.clone();
        marked.at = now_secs() - CATALOG_TTL.as_secs() as i64 - 1;

        // A fresher fill lands first, as it would from a concurrent revalidation.
        cache.put(&key, vec![preview("tt-fresh")], true);
        let fresh_at = cache.get(&key).unwrap().at;
        assert!(!cache.publish_marked(&key, &base, marked.clone()), "the stale snapshot must be refused");
        let after = cache.get(&key).unwrap();
        assert_eq!(after.rows[0].id, "tt-fresh");
        assert_eq!(after.at, fresh_at);

        // The same mark over the current snapshot still publishes (the Sync action's path).
        let current = cache.get(&key).unwrap();
        let mut marked2 = current.clone();
        marked2.at = now_secs() - CATALOG_TTL.as_secs() as i64 - 1;
        assert!(cache.publish_marked(&key, &current, marked2));
        assert!(now_secs().saturating_sub(cache.get(&key).unwrap().at) >= CATALOG_TTL.as_secs() as i64);
    }

    /// Past [`MAX_CATALOG_ROWS`] the oldest-inserted answer leaves memory; refreshing an
    /// existing key at the cap evicts nobody. Memory-only here, so eviction reads as a miss.
    #[test]
    fn the_in_memory_catalog_map_is_capped_oldest_first() {
        let cache = CatalogCache::open(None);
        let key = |name: &str| CatalogCache::key("cap-ns", name, None);
        for i in 0..MAX_CATALOG_ROWS {
            cache.put(&key(&format!("cat-{i}")), vec![preview("tt")], true);
        }
        assert!(cache.get(&key("cat-0")).is_some(), "at the cap nothing is evicted yet");
        let extra = key("cat-extra");
        cache.put(&extra, vec![preview("tt-new")], true);
        assert!(cache.get(&key("cat-0")).is_none(), "the oldest-inserted answer is evicted");
        assert!(cache.get(&extra).is_some());
        assert!(cache.get(&key("cat-1")).is_some(), "only the oldest leaves");

        cache.put(&key("cat-1"), vec![preview("tt-updated")], true);
        let refreshed = cache.get(&key("cat-1")).expect("the refreshed answer stays");
        assert_eq!(refreshed.rows[0].id, "tt-updated");
        assert!(cache.get(&key("cat-2")).is_some(), "a refresh at the cap evicts nobody");
    }

    /// Memory eviction must not delete the durable row: an evicted shelf is re-read from
    /// redb on its next paint (the backstop), never re-fetched from the addon.
    #[test]
    fn memory_eviction_leaves_the_durable_catalog_row_in_place() {
        let dir = std::env::temp_dir().join(format!("nuvio-catalog-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("t.redb");
        let store = plx_nuvio_store::Store::open_at(&path).unwrap();
        let cache = CatalogCache::open(Some(store));
        let key = |name: &str| CatalogCache::key("cap-durable-ns", name, None);
        for i in 0..=MAX_CATALOG_ROWS {
            cache.put(&key(&format!("cat-{i}")), vec![preview(&format!("tt-{i}"))], true);
        }
        let got = cache.get(&key("cat-0")).expect("the evicted shelf still answers from redb");
        assert_eq!(got.rows[0].id, "tt-0");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
