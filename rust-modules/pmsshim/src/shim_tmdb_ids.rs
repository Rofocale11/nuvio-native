//! permanent IMDb -> TMDB id lookups (DETAIL-LATENCY Stage 2C).
//!
//! Cinemeta usually sends `moviedb_id`, but not every addon does. The `/find` fallback answers a
//! question that never changes — an IMDb id names one film or one show forever — yet the old code
//! paid for it every 15 minutes when the TMDB response cache expired. This wrapper is a child of
//! the upstream shim's resolver surface: the only edit needed in `shim_pms.rs` is making its
//! existing `TmdbIdLookup` trait visible here, plus wrapping the four real-client call sites.
//!
//! Values in `Table::ImdbTmdb` are plain 8-byte big-endian u64s with no TTL envelope. Negative
//! answers are never stored: a transient `/find` failure must be retried on the next open.

use super::shim_pms::TmdbIdLookup;
use plx_nuvio_store::Table;
use std::sync::Arc;

pub(crate) struct PersistentIdLookup<'a, L> {
    inner: &'a L,
    /// The injected store; `None` is memory-only (no permanent rows read or written).
    store: Option<Arc<plx_nuvio_store::Store>>,
}

impl<'a, L> PersistentIdLookup<'a, L> {
    pub(crate) fn new(inner: &'a L, store: Option<Arc<plx_nuvio_store::Store>>) -> Self {
        Self { inner, store }
    }

    /// A permanent row is only meaningful for an IMDb-shaped id. Addon-local ids are not stable
    /// across installs (and a `tmdb:` id needs no lookup at all), so they are never cached.
    fn cached(&self, prefix: &str, id: &str) -> Option<u64> {
        if !id.starts_with("tt") {
            return None;
        }
        let store = self.store.as_deref()?;
        let bytes = store.get(Table::ImdbTmdb, &format!("{prefix}:{id}"))?;
        Some(u64::from_be_bytes(bytes.try_into().ok()?))
    }

    fn persist(&self, prefix: &str, id: &str, tmdb_id: u64) {
        if !id.starts_with("tt") {
            return;
        }
        // A durable store failure must never turn a resolved id into a failed detail open.
        if let Some(store) = self.store.as_deref() {
            let _ = store.put(Table::ImdbTmdb, &format!("{prefix}:{id}"), &tmdb_id.to_be_bytes());
        }
    }
}

impl<L: TmdbIdLookup> TmdbIdLookup for PersistentIdLookup<'_, L> {
    fn movie_id(&self, id: &str) -> plx_stremio::model::Result<Option<u64>> {
        if let Some(cached) = self.cached("movie", id) {
            return Ok(Some(cached));
        }
        let found = self.inner.movie_id(id)?;
        if let Some(tmdb_id) = found {
            self.persist("movie", id, tmdb_id);
        }
        Ok(found)
    }

    fn series_id(&self, id: &str) -> plx_stremio::model::Result<Option<u64>> {
        if let Some(cached) = self.cached("show", id) {
            return Ok(Some(cached));
        }
        let found = self.inner.series_id(id)?;
        if let Some(tmdb_id) = found {
            self.persist("show", id, tmdb_id);
        }
        Ok(found)
    }
}

/// The IMDb id permanently paired with `tmdb_id`, read cache-only (no TMDB call):
/// the reverse direction of the rows above, keyed `tmdbrev:{prefix}:{tmdb_id}` with
/// the IMDb id's bytes as the value. `prefix` is `"movie"` or `"show"`, matching the
/// forward rows' spelling. Negatives are never stored (as forward), so a miss here
/// means "not resolved yet", never "no IMDb id exists".
pub(crate) fn imdb_for_tmdb(store: Option<&plx_nuvio_store::Store>, prefix: &str, tmdb_id: u64) -> Option<String> {
    let bytes = store?.get(Table::ImdbTmdb, &format!("tmdbrev:{prefix}:{tmdb_id}"))?;
    String::from_utf8(bytes).ok().filter(|s| s.len() > 2 && s.starts_with("tt"))
}

/// The TMDB id permanently paired with an IMDb id, read cache-only (the forward
/// rows above, without going through a lookup wrapper): `None` when never learned.
pub(crate) fn tmdb_for_imdb(store: Option<&plx_nuvio_store::Store>, prefix: &str, imdb_id: &str) -> Option<u64> {
    let bytes = store?.get(Table::ImdbTmdb, &format!("{prefix}:{imdb_id}"))?;
    Some(u64::from_be_bytes(bytes.try_into().ok()?))
}

/// Persist both directions of one learned pairing. A durable failure must never fail
/// the read that learned it, so writes are best-effort, as in `persist` above.
pub(crate) fn persist_id_pair(store: Option<&plx_nuvio_store::Store>, prefix: &str, tmdb_id: u64, imdb_id: &str) {
    let Some(store) = store else { return };
    if imdb_id.len() > 2 && imdb_id.starts_with("tt") {
        let _ = store.put(Table::ImdbTmdb, &format!("{prefix}:{imdb_id}"), &tmdb_id.to_be_bytes());
        let _ = store.put(Table::ImdbTmdb, &format!("tmdbrev:{prefix}:{tmdb_id}"), imdb_id.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn serial() -> std::sync::MutexGuard<'static, ()> {
        static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
        SERIAL.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Each test builds its own temp store and passes it into the lookup it exercises.
    fn test_store() -> Arc<plx_nuvio_store::Store> {
        static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "nuvio-tmdb-ids-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        plx_nuvio_store::Store::open_at(&dir.join("t.redb")).unwrap()
    }

    #[derive(Default)]
    struct CountingLookup {
        movies: AtomicUsize,
        shows: AtomicUsize,
    }

    impl TmdbIdLookup for CountingLookup {
        fn movie_id(&self, id: &str) -> plx_stremio::model::Result<Option<u64>> {
            self.movies.fetch_add(1, Ordering::Relaxed);
            Ok(match id {
                "tt9900001" => Some(1001),
                "tt9900002" => Some(1002),
                "tt9900004" => Some(1004),
                "local:9900003" => Some(2003),
                _ => None,
            })
        }
        fn series_id(&self, id: &str) -> plx_stremio::model::Result<Option<u64>> {
            self.shows.fetch_add(1, Ordering::Relaxed);
            Ok((id == "tt9900011").then_some(1101))
        }
    }

    #[test]
    fn an_imdb_id_is_looked_up_once_and_a_different_id_again() {
        let _guard = serial();
        let store = test_store();
        let lookup = CountingLookup::default();
        let persistent = PersistentIdLookup::new(&lookup, Some(store.clone()));
        assert_eq!(persistent.movie_id("tt9900001").unwrap(), Some(1001));
        assert_eq!(persistent.movie_id("tt9900001").unwrap(), Some(1001));
        assert_eq!(lookup.movies.load(Ordering::Relaxed), 1, "the second answer must come from the durable store");
        assert_eq!(persistent.movie_id("tt9900002").unwrap(), Some(1002));
        assert_eq!(lookup.movies.load(Ordering::Relaxed), 2);
        assert_eq!(persistent.series_id("tt9900011").unwrap(), Some(1101));
        assert_eq!(persistent.series_id("tt9900011").unwrap(), Some(1101));
        assert_eq!(lookup.shows.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_new_wrapper_reads_the_same_permanent_row() {
        let _guard = serial();
        let store = test_store();
        let lookup = CountingLookup::default();
        assert_eq!(PersistentIdLookup::new(&lookup, Some(store.clone())).movie_id("tt9900004").unwrap(), Some(1004));
        assert_eq!(PersistentIdLookup::new(&lookup, Some(store.clone())).movie_id("tt9900004").unwrap(), Some(1004));
        assert_eq!(lookup.movies.load(Ordering::Relaxed), 1);
        assert_eq!(store.get(Table::ImdbTmdb, "movie:tt9900004").unwrap(), 1004u64.to_be_bytes());
    }

    /// The reverse direction round-trips under both prefixes, and a pair persisted in
    /// the forward direction only is not mistaken for a reverse row.
    #[test]
    fn a_pair_round_trips_in_both_directions_under_both_prefixes() {
        let _guard = serial();
        let store = test_store();
        assert_eq!(imdb_for_tmdb(Some(&store), "movie", 603), None, "unresolved reads as a miss");
        persist_id_pair(Some(&store), "movie", 603, "tt0133093");
        persist_id_pair(Some(&store), "show", 1399, "tt8501");
        assert_eq!(imdb_for_tmdb(Some(&store), "movie", 603).as_deref(), Some("tt0133093"));
        assert_eq!(imdb_for_tmdb(Some(&store), "show", 1399).as_deref(), Some("tt8501"));
        assert_eq!(tmdb_for_imdb(Some(&store), "movie", "tt0133093"), Some(603), "the forward direction reads back");
        assert_eq!(tmdb_for_imdb(Some(&store), "show", "tt0133093"), None, "prefixes do not cross");
        assert_eq!(imdb_for_tmdb(Some(&store), "movie", 1399), None, "prefixes do not cross");
        assert_eq!(imdb_for_tmdb(Some(&store), "show", 603), None, "prefixes do not cross");
        // Forward rows keep the established shape the wrapper reads.
        assert_eq!(store.get(Table::ImdbTmdb, "movie:tt0133093").unwrap(), 603u64.to_be_bytes());
        assert_eq!(store.get(Table::ImdbTmdb, "show:tt8501").unwrap(), 1399u64.to_be_bytes());
        // A fresh wrapper still answers the forward direction from the pair's row.
        let lookup = CountingLookup::default();
        assert_eq!(PersistentIdLookup::new(&lookup, Some(store.clone())).movie_id("tt0133093").unwrap(), Some(603));
        assert_eq!(lookup.movies.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_non_imdb_id_is_never_cached() {
        let _guard = serial();
        let store = test_store();
        let lookup = CountingLookup::default();
        let persistent = PersistentIdLookup::new(&lookup, Some(store.clone()));
        assert_eq!(persistent.movie_id("local:9900003").unwrap(), Some(2003));
        assert_eq!(persistent.movie_id("local:9900003").unwrap(), Some(2003));
        assert_eq!(lookup.movies.load(Ordering::Relaxed), 2, "addon-local ids must not become permanent rows");
        assert_eq!(store.get(Table::ImdbTmdb, "movie:local:9900003"), None);
    }
}
