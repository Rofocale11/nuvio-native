//! **A catalog card's missing facts, filled once from the title's own addon `meta`.**
//!
//! A catalog entry is thin. Cinemeta's `metas` carry a runtime, but Nuvio's TMDB catalogs send
//! neither a runtime nor a rating, and those are the two facts the Under posters details line
//! words Length and Age rating from — a row without them draws only its year, exactly as a real
//! PMS row never would. A real server knows a film's duration because it stores the file; here the
//! same fact lives in the addon's `meta`, one request per title.
//!
//! So a card that has no runtime enqueues its title here. ONE worker thread (`Backend::meta` is
//! Sync; a title's answer is persisted by [`MetaCache`]) fetches it, and a title whose meta names
//! a runtime or a rating is written back into the same cache `preview_row` already reads. The next
//! Home paint borrows it, so the cost is one request per title EVER (a movie's meta row lives 30
//! days, a show's 6 hours), not one per card or per shelf.
//!
//! Home re-reads its hubs when `content_gen` moves, so the worker bumps it in small batches: the
//! rating/length appears within a few seconds of a cold Home, and at once for every later launch.
//! A queued title is asked once per shim (`seen`), so a shelf repainted before the answer lands
//! cannot flood the queue, and a failed read is not retried until the next launch.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use plx_stremio::model::Meta;

use crate::shim_backend::Backend;
#[cfg(test)]
use crate::shim_backend::Fetch;
use crate::shim_store::MetaCache;

/// Titles per `content_gen` bump while a batch is being filled. Home re-reads its cached hubs on
/// each move, which is cheap (no network) but still a repaint, so a 160-title cold shelf must not
/// produce 160 of them.
const BUMP_EVERY: usize = 12;

/// Bounded queue: a viewer scrolling a huge catalog must not grow it without limit. A dropped job
/// is simply asked again by a later paint (the shim's `seen` set is cleared at [`SEEN_MAX`]).
const QUEUE_MAX: usize = 1024;

/// The shim's `seen` set is cleared past this many titles, so a long session does not keep every
/// id it has ever asked.
const SEEN_MAX: usize = 8192;

/// How long the worker idles before treating a batch as finished.
const IDLE: Duration = Duration::from_secs(3);

/// One shim's facts-fill queue and worker handle. Owned by the `Shim` that
/// spawned it (`Shim::new` constructs one per shim, with that shim's own
/// backend, meta cache and content generation), so a second shim in one
/// process can never silently fill the first shim's caches through a
/// process-global, and dropping the shim drops the sender and ends its
/// worker. Tests inject a [`FactsFill::disabled`] handle instead, so no test
/// shim shares a thread or a backend with another.
pub(crate) struct FactsFill {
    /// `None` once the queue is full; the receiver owns the worker.
    tx: Mutex<Option<mpsc::SyncSender<(String, String)>>>,
    // Nested by type so the membership check borrows (`&str` keys) and a repaint of an
    // already-asked title allocates nothing; the owned tuple set forced two `to_string`s
    // per row per repaint just to learn the title was already queued.
    seen: Mutex<std::collections::HashMap<Box<str>, HashSet<Box<str>>>>,
}

impl FactsFill {
    /// Spawn this shim's one worker and return its handle. Called from
    /// [`Shim::new`](crate::shim_pms::Shim::new) on the TV; host tests never
    /// spawn it (see [`FactsFill::disabled`]), so no test shares a thread or
    /// a backend. The worker captures the passed backend/metas/generation
    /// directly — never a global — so each shim's fill lands in its own
    /// caches, and it exits once this handle's sender is dropped.
    #[cfg(not(test))]
    pub(crate) fn spawn(
        backend: Arc<dyn Backend>,
        metas: Arc<MetaCache>,
        content_gen: Arc<AtomicU64>,
        workers: Option<Arc<crate::shim_store::WorkerCount>>,
    ) -> Arc<Self> {
        let (tx, rx) = mpsc::sync_channel::<(String, String)>(QUEUE_MAX);
        let guard = workers.map(|count| crate::shim_store::WorkerGuard::new(&count));
        Worker::spawn(backend, metas, content_gen, rx, guard);
        Arc::new(FactsFill {
            tx: Mutex::new(Some(tx)),
            seen: Mutex::new(std::collections::HashMap::new()),
        })
    }

    /// A handle with no worker and no queue: a title is never enqueued.
    /// Test shims carry this so `preview_row_card`'s missing-facts ask is a
    /// no-op exactly as it was when the fill was a process global a test
    /// never installed.
    #[cfg(test)]
    pub(crate) fn disabled() -> Arc<Self> {
        Arc::new(FactsFill {
            tx: Mutex::new(None),
            seen: Mutex::new(std::collections::HashMap::new()),
        })
    }

    /// Forget which titles were asked. Called when the addon set changes and [`MetaCache`] is
    /// cleared with it: the answers those titles were queued for are gone, and a new provider may now
    /// be the one that has a fact the old set did not (the case a viewer sees after turning a metadata
    /// addon off — the certified rows were cached, then cleared, and a per-shim "already asked" set
    /// would leave every card blank until the app restarted).
    pub(crate) fn reset(&self) {
        self.seen.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    /// Drop the queue sender: the worker drains queued jobs, then sees the
    /// disconnect and exits. Called by `Shim::shutdown_workers`; dropping the
    /// handle at Shim drop does the same thing.
    pub(crate) fn close(&self) {
        let _ = self.tx.lock().unwrap_or_else(|e| e.into_inner()).take();
    }

    /// Ask for one title's facts, at most once per shim. Returns whether the
    /// title was enqueued.
    pub(crate) fn want(&self, type_: &str, id: &str) -> bool {
        want_in(self, type_, id)
    }
}

/// The queueing half of [`FactsFill::want`], over an explicit fill so a test can observe the queue
/// without a spawned worker. Returns whether the title was enqueued. The seen
/// check borrows both strings; allocations happen only for a title asked for the first
/// time (and, on a full queue, for the job that is then dropped and un-marked).
fn want_in(fill: &FactsFill, type_: &str, id: &str) -> bool {
    let mut seen = fill.seen.lock().unwrap_or_else(|e| e.into_inner());
    let total: usize = seen.values().map(HashSet::len).sum();
    if total >= SEEN_MAX {
        seen.clear();
    }
    if seen.get(type_).is_some_and(|ids| ids.contains(id)) {
        return false;
    }
    seen.entry(Box::from(type_)).or_default().insert(Box::from(id));
    let mut tx = fill.tx.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(tx) = tx.as_ref() {
        // A full queue drops the job; the `seen` entry keeps a repaint from hammering it.
        if tx.try_send((type_.to_string(), id.to_string())).is_err() {
            if let Some(ids) = seen.get_mut(type_) {
                ids.remove(id);
            }
            return false;
        }
        true
    } else {
        drop(tx.take());
        false
    }
}

// Crate-visible (never public API) so a `shim_pms` test can run the real fill against a
// `Shim`'s own `metas` beside the Continue Watching rows it stamps; testing from here
// instead would mean widening `Shim`'s private fields and row builders to reach the same rows.
pub(crate) struct Worker;

impl Worker {
    fn spawn(
        backend: Arc<dyn Backend>,
        metas: Arc<MetaCache>,
        content_gen: Arc<AtomicU64>,
        rx: mpsc::Receiver<(String, String)>,
        guard: Option<crate::shim_store::WorkerGuard>,
    ) {
        std::thread::spawn(move || {
            let _guard = guard;
            let mut filled_in_batch = 0usize;
            loop {
                // Wait for the first job of a batch. A timeout ends the batch: Home is repainted
                // for whatever landed, and ids gathered during the next few seconds form the next.
                let Ok((type_, id)) = rx.recv_timeout(IDLE) else {
                    if filled_in_batch > 0 {
                        content_gen.fetch_add(1, Ordering::Relaxed);
                        filled_in_batch = 0;
                    }
                    if matches!(
                        rx.try_recv(),
                        Err(mpsc::TryRecvError::Disconnected)
                    ) {
                        return;
                    }
                    continue;
                };
                let mut job = Some((type_, id));
                while let Some((type_, id)) = job.take() {
                    if Self::fill_one(backend.as_ref(), &metas, &type_, &id) {
                        filled_in_batch += 1;
                        if filled_in_batch >= BUMP_EVERY {
                            content_gen.fetch_add(1, Ordering::Relaxed);
                            filled_in_batch = 0;
                        }
                    }
                    job = rx.try_recv().ok();
                }
            }
        });
    }

    /// One title's answer, written only when it carries a fact the cache does not have yet.
    ///
    /// The first provider can be authoritative for a runtime and silent about the certificate
    /// (Cinemeta sends `runtime`, no `certification`), which is exactly the case that left Age
    /// rating blank. So one candidate pass collects the first answer and the first rated
    /// answer together ([`Backend::meta_and_rated`]), and the merged row is built on the
    /// *first* provider's meta — the cached row if there is one, else the first answer —
    /// borrowing from the rated answer only the certificate and any field the base lacks,
    /// never overwriting a non-empty base field. Replacing the first meta wholesale with
    /// the rated one flipped a title's backdrop Cinemeta → Nuvio Catalog when the fill
    /// landed after first paint, because CW/detail stamping prefers the current cached meta
    /// over the stored snapshot. `provider` is never borrowed, so provenance (and the
    /// addon-change retention accounting that reads it) stays the base provider's. An addon
    /// that names neither fact is not cached, so a later launch may ask once more rather
    /// than pinning an empty row for a movie's 30-day TTL. Rows an older build already
    /// cached wholesale (rated, other provider's art) early-return untouched above and
    /// converge only at TTL expiry or an addon change.
    ///
    /// A completed pass whose answers gained neither fact is a deterministic dead end —
    /// the cert-less film TMDB has no `ageRating` for is re-asked every launch otherwise —
    /// so it is stamped ([`MetaCache::stamp_facts_attempt`]) and the next fill within the
    /// retry window returns before any backend call. The stamp never refreshes the meta
    /// row's own clock and is cleared by the next gain write; a pass with no answer at all
    /// is a provider failure, never stamped, so the next encounter retries it at once.
    pub(crate) fn fill_one(backend: &dyn Backend, metas: &Arc<MetaCache>, type_: &str, id: &str) -> bool {
        let cached = metas.get(type_, id);
        let cached_at = metas.row_at(type_, id);
        if cached.as_deref().is_some_and(has_rating) {
            return false;
        }
        if metas.facts_recently_tried(type_, id) {
            return false;
        }
        let (first, rated) = backend.meta_and_rated(type_, id);
        // Whether any provider actually answered this pass. A deterministic answer that
        // gains nothing is stamped below; no answer at all is a (possibly transient)
        // failure and must not be.
        let answered = first.is_some() || rated.is_some();
        // A series past its episode-refresh window must not base the merge on
        // the cached row: its `videos` would be kept (merge only fills blanks)
        // and the insert below would re-stamp that stale episode list as
        // fresh. The fresh `first` answer already fetched here becomes the
        // base instead; the cached row remains the fallback when no provider
        // answered.
        let refresh_due = metas.series_refresh_due(type_, id);
        let cached_meta = cached.as_deref().cloned();
        let Some(mut meta) = (if refresh_due {
            first.clone().or(cached_meta).or(rated.clone())
        } else {
            cached_meta.or(first).or(rated.clone())
        }) else { return false };
        let had_rating = cached.as_deref().is_some_and(has_rating);
        let had_runtime = cached
            .as_deref()
            .is_some_and(|m| m.runtime.as_deref().is_some_and(|r| !r.trim().is_empty()));
        // Borrow from the rated answer ONLY into fields the base lacks — its certificate
        // first and foremost, then any other blank scalar/option/vector. A non-empty base
        // field (art included) is never overwritten, and `provider` is never borrowed.
        if let Some(rated) = &rated {
            let blank_str = |v: &str| v.trim().is_empty();
            let blank_opt = |v: Option<&String>| v.is_none_or(|v| v.trim().is_empty());
            let blank_value = |v: &serde_json::Value| {
                v.is_null() || v.as_object().is_some_and(|o| o.is_empty()) || v.as_array().is_some_and(|a| a.is_empty())
            };
            if blank_str(&meta.id) && !blank_str(&rated.id) {
                meta.id.clone_from(&rated.id);
            }
            if blank_str(&meta.type_) && !blank_str(&rated.type_) {
                meta.type_.clone_from(&rated.type_);
            }
            if blank_str(&meta.name) && !blank_str(&rated.name) {
                meta.name.clone_from(&rated.name);
            }
            if blank_opt(meta.poster.as_ref()) && !blank_opt(rated.poster.as_ref()) {
                meta.poster.clone_from(&rated.poster);
            }
            if blank_opt(meta.background.as_ref()) && !blank_opt(rated.background.as_ref()) {
                meta.background.clone_from(&rated.background);
            }
            // The merge must not copy a vector wordmark into the cache: the poster decoder is
            // raster-only, and a stored SVG would read as a wordmark to `enrich_appends` (see
            // `crate::shim_pms::drawable_logo`). The base-side test is drawable-aware too, so a
            // provider's raster heals a cache entry an older writer poisoned with an SVG.
            let base_logo_missing = meta
                .logo
                .as_deref()
                .is_none_or(|logo| logo.trim().is_empty() || !crate::shim_pms::drawable_logo(logo));
            if base_logo_missing
                && rated.logo.as_deref().is_some_and(crate::shim_pms::drawable_logo)
            {
                meta.logo.clone_from(&rated.logo);
            }
            if blank_opt(meta.description.as_ref()) && !blank_opt(rated.description.as_ref()) {
                meta.description.clone_from(&rated.description);
            }
            if blank_opt(meta.release_info.as_ref()) && !blank_opt(rated.release_info.as_ref()) {
                meta.release_info.clone_from(&rated.release_info);
            }
            if blank_opt(meta.released.as_ref()) && !blank_opt(rated.released.as_ref()) {
                meta.released.clone_from(&rated.released);
            }
            if blank_opt(meta.imdb_rating.as_ref()) && !blank_opt(rated.imdb_rating.as_ref()) {
                meta.imdb_rating.clone_from(&rated.imdb_rating);
            }
            if blank_value(&meta.ratings) && !blank_value(&rated.ratings) {
                meta.ratings.clone_from(&rated.ratings);
            }
            if blank_value(&meta.mdb_list_ratings) && !blank_value(&rated.mdb_list_ratings) {
                meta.mdb_list_ratings.clone_from(&rated.mdb_list_ratings);
            }
            if blank_opt(meta.rotten_tomatoes_rating.as_ref()) && !blank_opt(rated.rotten_tomatoes_rating.as_ref()) {
                meta.rotten_tomatoes_rating.clone_from(&rated.rotten_tomatoes_rating);
            }
            if blank_opt(meta.runtime.as_ref()) && !blank_opt(rated.runtime.as_ref()) {
                meta.runtime.clone_from(&rated.runtime);
            }
            if blank_opt(meta.certification.as_ref()) && !blank_opt(rated.certification.as_ref()) {
                meta.certification.clone_from(&rated.certification);
            }
            if meta.genres.is_empty() && !rated.genres.is_empty() {
                meta.genres.clone_from(&rated.genres);
            }
            if meta.cast.is_empty() && !rated.cast.is_empty() {
                meta.cast.clone_from(&rated.cast);
            }
            if meta.director.is_empty() && !rated.director.is_empty() {
                meta.director.clone_from(&rated.director);
            }
            if meta.writer.is_empty() && !rated.writer.is_empty() {
                meta.writer.clone_from(&rated.writer);
            }
            if blank_opt(meta.country.as_ref()) && !blank_opt(rated.country.as_ref()) {
                meta.country.clone_from(&rated.country);
            }
            if meta.videos.is_empty() && !rated.videos.is_empty() {
                meta.videos.clone_from(&rated.videos);
            }
            if blank_opt(meta.imdb_id.as_ref()) && !blank_opt(rated.imdb_id.as_ref()) {
                meta.imdb_id.clone_from(&rated.imdb_id);
            }
            if meta.moviedb_id.is_none() {
                meta.moviedb_id = rated.moviedb_id;
            }
            if meta.trailers.is_empty() && !rated.trailers.is_empty() {
                meta.trailers.clone_from(&rated.trailers);
            }
            if meta.trailer_streams.is_empty() && !rated.trailer_streams.is_empty() {
                meta.trailer_streams.clone_from(&rated.trailer_streams);
            }
            if meta.links.is_empty() && !rated.links.is_empty() {
                meta.links.clone_from(&rated.links);
            }
            if blank_value(&meta.behavior_hints) && !blank_value(&rated.behavior_hints) {
                meta.behavior_hints.clone_from(&rated.behavior_hints);
            }
        }
        // Write only on a gain over the cached row: a rating the cache lacked, or a runtime
        // where it had none. Re-inserting the same unrated merged answer every launch is churn.
        let gained_rating = !had_rating && has_rating(&meta);
        let gained_runtime = !had_runtime && meta.runtime.as_deref().is_some_and(|r| !r.trim().is_empty());
        if !gained_rating && !gained_runtime {
            // Deterministic dead end: providers answered and the merged row has nothing
            // new. Stamp the attempt so the next launch's fill is a cache check, not
            // another pass over the same providers; the meta row itself is not rewritten
            // (its `at`, art and provider stay exactly as they were) and no repaint is
            // owed, so `content_gen` does not move. No answer at all stamps nothing.
            if answered {
                metas.stamp_facts_attempt(type_, id);
            }
            return false;
        }
        // The cache moved under this fill (a revalidate-on-open landed fresher
        // episodes since the read): abort rather than overwrite it with a
        // merge based on the older row. The next encounter re-bases.
        if metas.row_at(type_, id) != cached_at {
            return false;
        }
        metas.insert(type_, id, Arc::new(meta));
        true
    }
}

fn has_rating(meta: &Meta) -> bool {
    meta.certification
        .as_deref()
        .is_some_and(|c| !c.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shim_store::{now_secs, FACTS_RETRY_SECS};
    use std::sync::atomic::AtomicUsize;
    use std::time::Instant;

    struct OneMeta {
        calls: AtomicUsize,
        meta: Option<Meta>,
        /// What `meta_with_rating` answers: the provider that has a certificate.
        rated: Option<Meta>,
        rating_calls: AtomicUsize,
    }

    impl Backend for OneMeta {
        fn catalogs(&self) -> Vec<crate::shim_backend::CatalogInfo> {
            Vec::new()
        }
        fn catalog_page(
            &self,
            _key: &str,
            _skip: u32,
            _genre: Option<&str>,
        ) -> Fetch<plx_stremio::model::MetaPreview> {
            crate::shim_backend::Fetch::ok(Vec::new(), 1, 1)
        }
        fn search(&self, _query: &str) -> Vec<(crate::shim_backend::CatalogInfo, Vec<plx_stremio::model::MetaPreview>)> {
            Vec::new()
        }
        fn meta(&self, _type_: &str, _id_: &str) -> Fetch<Meta> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.meta.clone().map(|m| Fetch::ok(vec![m], 1, 1)).unwrap_or_else(|| Fetch::ok(Vec::new(), 0, 1))
        }
        fn meta_with_rating(&self, _type_: &str, _id_: &str) -> Option<Meta> {
            self.rating_calls.fetch_add(1, Ordering::SeqCst);
            self.rated.clone()
        }
        fn streams(
            &self,
            _type_: &str,
            _id: &str,
            _deadline: Duration,
            _on_batch: &mut dyn FnMut(&[plx_stremio::model::Stream]),
        ) -> Vec<plx_stremio::model::Stream> {
            Vec::new()
        }
        fn subtitles(&self, _type_: &str, _id: &str) -> Vec<plx_stremio::model::Subtitle> {
            Vec::new()
        }
    }

    /// A backend with the single-pass seam: counts passes, and fails the test if the
    /// worker falls back to the old two-call shape (`meta` + `meta_with_rating`).
    struct SinglePass {
        passes: AtomicUsize,
        legacy: AtomicUsize,
        first: Option<Meta>,
        rated: Option<Meta>,
    }

    impl Backend for SinglePass {
        fn catalogs(&self) -> Vec<crate::shim_backend::CatalogInfo> {
            Vec::new()
        }
        fn catalog_page(
            &self,
            _key: &str,
            _skip: u32,
            _genre: Option<&str>,
        ) -> Fetch<plx_stremio::model::MetaPreview> {
            crate::shim_backend::Fetch::ok(Vec::new(), 1, 1)
        }
        fn search(&self, _query: &str) -> Vec<(crate::shim_backend::CatalogInfo, Vec<plx_stremio::model::MetaPreview>)> {
            Vec::new()
        }
        fn meta(&self, _type_: &str, _id_: &str) -> Fetch<Meta> {
            self.legacy.fetch_add(1, Ordering::SeqCst);
            self.first.clone().map(|m| Fetch::ok(vec![m], 1, 1)).unwrap_or_else(|| Fetch::ok(Vec::new(), 0, 1))
        }
        fn meta_with_rating(&self, _type_: &str, _id_: &str) -> Option<Meta> {
            self.legacy.fetch_add(1, Ordering::SeqCst);
            self.rated.clone()
        }
        fn meta_and_rated(&self, _type_: &str, _id_: &str) -> (Option<Meta>, Option<Meta>) {
            self.passes.fetch_add(1, Ordering::SeqCst);
            (self.first.clone(), self.rated.clone())
        }
        fn streams(
            &self,
            _type_: &str,
            _id: &str,
            _deadline: Duration,
            _on_batch: &mut dyn FnMut(&[plx_stremio::model::Stream]),
        ) -> Vec<plx_stremio::model::Stream> {
            Vec::new()
        }
        fn subtitles(&self, _type_: &str, _id: &str) -> Vec<plx_stremio::model::Subtitle> {
            Vec::new()
        }
    }

    fn meta(runtime: Option<&str>, cert: Option<&str>) -> Meta {
        Meta {
            id: "tt1".into(),
            runtime: runtime.map(str::to_string),
            certification: cert.map(str::to_string),
            ..Default::default()
        }
    }

    /// **The point of the worker**: a catalog row with no facts asks once, the answer lands in the
    /// cache `preview_row` reads, and Home is told to repaint once per batch.
    #[test]
    fn one_request_fills_the_cache_and_bumps_content_once() {
        let backend = Arc::new(OneMeta {
            calls: AtomicUsize::new(0),
            meta: Some(meta(Some("136 min"), Some("R"))),
            rated: None,
            rating_calls: AtomicUsize::new(0),
        });
        let metas = MetaCache::open_with_store(Some(crate::shim_store::test_store()), None);
        let gen = Arc::new(AtomicU64::new(7));
        let (tx, rx) = mpsc::sync_channel(QUEUE_MAX);
        Worker::spawn(Arc::clone(&backend) as Arc<dyn Backend>, Arc::clone(&metas), Arc::clone(&gen), rx, None);
        tx.send(("movie".into(), "tt1".into())).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while metas.get("movie", "tt1").is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let cached = metas.get("movie", "tt1").expect("the meta landed in the card cache");
        assert_eq!(cached.runtime.as_deref(), Some("136 min"));
        assert_eq!(cached.certification.as_deref(), Some("R"));
        assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
        let deadline = Instant::now() + Duration::from_secs(5);
        while gen.load(Ordering::Relaxed) == 7 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(gen.load(Ordering::Relaxed), 8, "one bump for the batch");
    }

    /// An answer with neither fact is not cached: pinning an empty row for a movie's 30-day TTL
    /// would keep the card blank long after the addon could have answered.
    #[test]
    fn an_answer_with_no_fact_is_not_cached() {
        let backend = Arc::new(OneMeta {
            calls: AtomicUsize::new(0),
            meta: Some(meta(None, None)),
            rated: None,
            rating_calls: AtomicUsize::new(0),
        });
        let metas = MetaCache::open_with_store(Some(crate::shim_store::test_store()), None);
        assert!(!Worker::fill_one(backend.as_ref(), &metas, "movie", "tt9"));
        assert!(metas.get("movie", "tt9").is_none());
        assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
    }

    /// A title whose cache already carries a **rating** is complete: no request at all.
    #[test]
    fn a_cached_complete_answer_is_not_refetched() {
        let backend = Arc::new(OneMeta {
            calls: AtomicUsize::new(0),
            meta: Some(meta(Some("90 min"), None)),
            rated: None,
            rating_calls: AtomicUsize::new(0),
        });
        let metas = MetaCache::open_with_store(Some(crate::shim_store::test_store()), None);
        metas.insert("movie", "tt2", Arc::new(meta(Some("101 min"), Some("PG-13"))));
        assert!(!Worker::fill_one(backend.as_ref(), &metas, "movie", "tt2"));
        assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
        assert_eq!(backend.rating_calls.load(Ordering::SeqCst), 0);
        assert_eq!(metas.get("movie", "tt2").unwrap().runtime.as_deref(), Some("101 min"));
    }

    /// **The Age rating case**: Cinemeta answers the meta with a runtime and no certificate. The
    /// runtime alone must not end the fill — the rated provider is asked once and lends the
    /// unrated row its certificate (the row itself, art and provider included, stays the first
    /// provider's; `a_rated_fill_keeps_the_first_providers_art_and_provider` pins that).
    #[test]
    fn a_runtime_only_answer_is_upgraded_by_the_rating() {
        let backend = Arc::new(OneMeta {
            calls: AtomicUsize::new(0),
            meta: Some(meta(Some("136 min"), None)),
            rated: Some(meta(Some("136 min"), Some("R"))),
            rating_calls: AtomicUsize::new(0),
        });
        let metas = MetaCache::open_with_store(Some(crate::shim_store::test_store()), None);
        assert!(Worker::fill_one(backend.as_ref(), &metas, "movie", "tt3"));
        let cached = metas.get("movie", "tt3").expect("the rated answer upgraded the thin one");
        assert_eq!(cached.certification.as_deref(), Some("R"));
        assert_eq!(cached.runtime.as_deref(), Some("136 min"));
        assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
        assert_eq!(backend.rating_calls.load(Ordering::SeqCst), 1);
    }

    /// The audience-bearing containers lend whole, like every other blank field: a base meta
    /// with no `ratings`/`mdbListRatings` gains the rated answer's popcorn score, so the
    /// detail row built from the cached base can emit it (the emission pin lives in
    /// `shim_pms.rs`'s rating tests).
    #[test]
    fn a_rated_fill_lends_the_audience_containers_to_a_base_without_them() {
        let mut rated = meta(Some("136 min"), Some("R"));
        rated.mdb_list_ratings = serde_json::json!({"popcorn": 95});
        let backend = Arc::new(OneMeta {
            calls: AtomicUsize::new(0),
            meta: Some(meta(Some("136 min"), None)),
            rated: Some(rated),
            rating_calls: AtomicUsize::new(0),
        });
        let metas = MetaCache::open_with_store(Some(crate::shim_store::test_store()), None);
        assert!(Worker::fill_one(backend.as_ref(), &metas, "movie", "tt-aud"));
        let cached = metas.get("movie", "tt-aud").expect("the rated answer upgraded the thin one");
        assert_eq!(cached.mdb_list_ratings["popcorn"], 95, "the popcorn container lent whole");
        assert_eq!(cached.certification.as_deref(), Some("R"));
    }

    /// **Pin the first provider's art**: the rated provider lends only the certificate (and any
    /// field the first answer lacks). Wholesale-replacing the first meta with the rated one made
    /// a backdrop flip MetaHub → TMDB mid-paint — CW/detail stamping prefers the current cached
    /// meta over the stored snapshot, so the fill landing after first paint re-keyed the art.
    /// Holds with an empty cache (base = first) and with the first meta pre-seeded exactly as
    /// `Shim::meta` seeds it (base = cached), and `provider` stays the first provider's so the
    /// addon-change retention accounting keeps naming the row truthfully.
    #[test]
    fn a_rated_fill_keeps_the_first_providers_art_and_provider() {
        let id = "tt-artpin";
        let first = Meta {
            id: id.into(),
            type_: "movie".into(),
            name: "Film".into(),
            runtime: Some("136 min".into()),
            poster: Some("https://images.metahub.space/poster/medium/tt0068646/img".into()),
            background: Some("https://images.metahub.space/background/medium/tt0068646/img".into()),
            provider: Some(plx_stremio::addons::CINEMETA_URL.into()),
            ..Default::default()
        };
        let rated = Meta {
            id: id.into(),
            type_: "movie".into(),
            name: "Film".into(),
            runtime: Some("140 min".into()),
            certification: Some("R".into()),
            poster: Some("https://image.tmdb.org/t/p/w500/rated-poster.jpg".into()),
            background: Some("https://image.tmdb.org/t/p/original/rated-backdrop.jpg".into()),
            logo: Some("https://image.tmdb.org/t/p/original/rated-logo.png".into()),
            provider: Some(plx_stremio::addons::NUVIO_CATALOG_URL.into()),
            ..Default::default()
        };
        let backend = SinglePass {
            passes: AtomicUsize::new(0),
            legacy: AtomicUsize::new(0),
            first: Some(first.clone()),
            rated: Some(rated),
        };
        let check = |cached: &Meta, case: &str| {
            assert_eq!(cached.background.as_deref(), first.background.as_deref(), "{case}: background stays the first provider's");
            assert_eq!(cached.poster.as_deref(), first.poster.as_deref(), "{case}: poster stays the first provider's");
            assert_eq!(cached.provider.as_deref(), Some(plx_stremio::addons::CINEMETA_URL), "{case}: provider stays the first provider's");
            assert_eq!(cached.certification.as_deref(), Some("R"), "{case}: the certificate is lent by the rated answer");
            assert_eq!(cached.runtime.as_deref(), Some("136 min"), "{case}: a non-empty runtime is never overwritten");
            assert_eq!(cached.logo.as_deref(), Some("https://image.tmdb.org/t/p/original/rated-logo.png"), "{case}: a field the base lacks is blank-filled");
        };

        // Empty cache: the base is the first answer.
        let metas = MetaCache::open_with_store(Some(crate::shim_store::test_store()), None);
        assert!(Worker::fill_one(&backend, &metas, "movie", id));
        let cached = metas.get("movie", id).expect("the merged answer landed in the cache");
        check(&cached, "empty cache");

        // Pre-seeded with the first answer, as `Shim::meta` caches it: the base is the cached row.
        let metas = MetaCache::open_with_store(Some(crate::shim_store::test_store()), None);
        metas.insert("movie", id, Arc::new(first.clone()));
        assert!(Worker::fill_one(&backend, &metas, "movie", id));
        let cached = metas.get("movie", id).expect("the merged answer replaced the seeded one");
        check(&cached, "pre-seeded cache");
    }

    /// **One pass per title**: the worker asks `meta_and_rated` once — never the legacy
    /// `meta`/`meta_with_rating` pair — takes the rated answer's certificate, and an
    /// answer with neither fact (or no answer at all) still caches nothing.
    #[test]
    fn one_pass_collects_the_rated_answer_and_caches_nothing_without_a_fact() {
        let backend = SinglePass {
            passes: AtomicUsize::new(0),
            legacy: AtomicUsize::new(0),
            first: Some(meta(Some("136 min"), None)),
            rated: Some(meta(Some("136 min"), Some("R"))),
        };
        let metas = MetaCache::open_with_store(Some(crate::shim_store::test_store()), None);
        assert!(Worker::fill_one(&backend, &metas, "movie", "tt-single"));
        let cached = metas.get("movie", "tt-single").expect("the rated answer landed");
        assert_eq!(cached.certification.as_deref(), Some("R"));
        assert_eq!(backend.passes.load(Ordering::SeqCst), 1);
        assert_eq!(backend.legacy.load(Ordering::SeqCst), 0, "the two-call shape must not be used");

        let unrated = SinglePass {
            passes: AtomicUsize::new(0),
            legacy: AtomicUsize::new(0),
            first: Some(meta(None, None)),
            rated: None,
        };
        assert!(!Worker::fill_one(&unrated, &metas, "movie", "tt-blank"));
        assert!(metas.get("movie", "tt-blank").is_none(), "an answer with no fact caches nothing");
        assert_eq!(unrated.passes.load(Ordering::SeqCst), 1);

        let missing = SinglePass {
            passes: AtomicUsize::new(0),
            legacy: AtomicUsize::new(0),
            first: None,
            rated: None,
        };
        assert!(!Worker::fill_one(&missing, &metas, "movie", "tt-missing"));
        assert!(metas.get("movie", "tt-missing").is_none(), "a meta-less title is still skipped");
        assert_eq!(missing.passes.load(Ordering::SeqCst), 1);
    }

    fn thin_meta(id: &str) -> Meta {
        Meta {
            id: id.into(),
            type_: "movie".into(),
            name: "Film".into(),
            runtime: Some("136 min".into()),
            poster: Some("https://images.metahub.space/poster/medium/tt0068646/img".into()),
            background: Some("https://images.metahub.space/background/medium/tt0068646/img".into()),
            provider: Some(plx_stremio::addons::CINEMETA_URL.into()),
            ..Default::default()
        }
    }

    /// **The cert-less title stops being re-asked every launch.** Cinemeta's cached meta has
    /// a runtime and no certificate; the rated answer has no certificate either (TMDB has no
    /// `ageRating` for this film), so the fill gains nothing. It stamps the attempt instead
    /// of leaving the title to be re-asked next launch: the next fill makes zero backend
    /// calls, the cached meta is byte-for-byte the row it was, and only once the stamp is
    /// older than the retry window does a fill ask again (and re-stamp).
    #[test]
    fn a_gain_nothing_fill_is_throttled_for_seven_days() {
        let id = "tt-throttle";
        let cached = thin_meta(id);
        let backend = SinglePass {
            passes: AtomicUsize::new(0),
            legacy: AtomicUsize::new(0),
            first: Some(cached.clone()),
            rated: Some(cached.clone()),
        };
        let metas = MetaCache::open_with_store(Some(crate::shim_store::test_store()), None);
        metas.insert("movie", id, Arc::new(cached.clone()));

        assert!(!Worker::fill_one(&backend, &metas, "movie", id), "nothing was gained");
        assert_eq!(backend.passes.load(Ordering::SeqCst), 1);
        assert!(metas.facts_recently_tried("movie", id), "the gain-nothing attempt was stamped");
        let after = metas.get("movie", id).expect("the cached meta is still there");
        assert_eq!(after.runtime.as_deref(), cached.runtime.as_deref());
        assert_eq!(after.background.as_deref(), cached.background.as_deref());
        assert_eq!(after.poster.as_deref(), cached.poster.as_deref());
        assert_eq!(after.provider.as_deref(), cached.provider.as_deref());
        assert!(after.certification.is_none(), "stamping changed no fact");

        assert!(!Worker::fill_one(&backend, &metas, "movie", id));
        assert_eq!(backend.passes.load(Ordering::SeqCst), 1, "the stamped fill asks nobody");

        metas.stamp_facts_attempt_at("movie", id, now_secs() - FACTS_RETRY_SECS - 3600);
        assert!(!Worker::fill_one(&backend, &metas, "movie", id));
        assert_eq!(backend.passes.load(Ordering::SeqCst), 2, "past the window the fill asks again");
        assert!(metas.facts_recently_tried("movie", id), "and the new dead end re-stamps");
        assert!(!Worker::fill_one(&backend, &metas, "movie", id));
        assert_eq!(backend.passes.load(Ordering::SeqCst), 2);
    }

    /// **A blank answer is throttled without caching anything.** No provider names either
    /// fact and there is no cached row: nothing is pinned for the meta TTL, but the attempt
    /// is still stamped, so the title is not re-asked until the window passes.
    #[test]
    fn an_answer_with_no_fact_is_throttled_without_caching_anything() {
        let backend = SinglePass {
            passes: AtomicUsize::new(0),
            legacy: AtomicUsize::new(0),
            first: Some(meta(None, None)),
            rated: None,
        };
        let metas = MetaCache::open_with_store(Some(crate::shim_store::test_store()), None);
        assert!(!Worker::fill_one(&backend, &metas, "movie", "tt-blankstamp"));
        assert!(metas.get("movie", "tt-blankstamp").is_none(), "no empty row is pinned");
        assert!(metas.facts_recently_tried("movie", "tt-blankstamp"));
        assert!(!Worker::fill_one(&backend, &metas, "movie", "tt-blankstamp"));
        assert_eq!(backend.passes.load(Ordering::SeqCst), 1);
    }

    /// **No answer at all is never throttled.** A pass where every provider fails says
    /// nothing about what the providers know — the next encounter must ask again, with or
    /// without a cached row beside it.
    #[test]
    fn a_total_provider_failure_is_not_throttled() {
        let backend = SinglePass {
            passes: AtomicUsize::new(0),
            legacy: AtomicUsize::new(0),
            first: None,
            rated: None,
        };
        let metas = MetaCache::open_with_store(Some(crate::shim_store::test_store()), None);
        assert!(!Worker::fill_one(&backend, &metas, "movie", "tt-failnone"));
        assert!(metas.facts_attempt_at("movie", "tt-failnone").is_none());
        assert!(!Worker::fill_one(&backend, &metas, "movie", "tt-failnone"));
        assert_eq!(backend.passes.load(Ordering::SeqCst), 2, "the next fill still asks");

        let cached = thin_meta("tt-failcached");
        metas.insert("movie", "tt-failcached", Arc::new(cached));
        assert!(!Worker::fill_one(&backend, &metas, "movie", "tt-failcached"));
        assert!(metas.facts_attempt_at("movie", "tt-failcached").is_none(), "a failure beside a cached row stamps nothing");
        assert!(!Worker::fill_one(&backend, &metas, "movie", "tt-failcached"));
        assert_eq!(backend.passes.load(Ordering::SeqCst), 4);
    }

    /// **A rating published inside the window lands after it.** With the stamp backdated
    /// past the window, a rated answer gains the certificate onto the cached (first
    /// provider's) row — art and provider stay the base's, per the art-pin merge — and the
    /// gain write clears the stamp.
    #[test]
    fn a_rating_found_after_the_window_lands_with_the_base_art() {
        let id = "tt-latecert";
        let cached = thin_meta(id);
        let rated = Meta {
            certification: Some("R".into()),
            poster: Some("https://image.tmdb.org/t/p/w500/rated-poster.jpg".into()),
            background: Some("https://image.tmdb.org/t/p/original/rated-backdrop.jpg".into()),
            provider: Some(plx_stremio::addons::NUVIO_CATALOG_URL.into()),
            ..cached.clone()
        };
        let backend = SinglePass {
            passes: AtomicUsize::new(0),
            legacy: AtomicUsize::new(0),
            first: Some(cached.clone()),
            rated: Some(rated),
        };
        let metas = MetaCache::open_with_store(Some(crate::shim_store::test_store()), None);
        metas.insert("movie", id, Arc::new(cached.clone()));
        metas.stamp_facts_attempt_at("movie", id, now_secs() - FACTS_RETRY_SECS - 3600);

        assert!(Worker::fill_one(&backend, &metas, "movie", id));
        let after = metas.get("movie", id).expect("the upgraded meta landed");
        assert_eq!(after.certification.as_deref(), Some("R"));
        assert_eq!(after.background.as_deref(), cached.background.as_deref(), "art stays the base provider's");
        assert_eq!(after.poster.as_deref(), cached.poster.as_deref());
        assert_eq!(after.provider.as_deref(), Some(plx_stremio::addons::CINEMETA_URL));
        assert!(metas.facts_attempt_at("movie", id).is_none(), "the gain write cleared the stamp");
    }

    /// A repaint asks for the same titles again; the borrowed seen-check must enqueue each
    /// distinct title exactly once and never a second copy.
    #[test]
    fn want_enqueues_each_title_exactly_once() {
        let (tx, rx) = mpsc::sync_channel(8);
        let fill = Arc::new(FactsFill {
            tx: Mutex::new(Some(tx)),
            seen: Mutex::new(std::collections::HashMap::new()),
        });
        assert!(fill.want("movie", "tt1"));
        assert!(!fill.want("movie", "tt1"), "a repaint must not re-enqueue");
        assert!(!fill.want("movie", "tt1"));
        assert!(fill.want("series", "tt1"), "the type is part of the identity");
        assert!(fill.want("movie", "tt2"));
        // `reset` (the addon-change path) forgets the seen set, so a title
        // cleared with its cached row is asked again under the new set.
        fill.reset();
        assert!(fill.want("movie", "tt1"), "reset re-asks a title once");
        let mut queued: Vec<(String, String)> = Vec::new();
        while let Ok(job) = rx.try_recv() {
            queued.push(job);
        }
        assert_eq!(
            queued,
            vec![
                ("movie".to_string(), "tt1".to_string()),
                ("series".to_string(), "tt1".to_string()),
                ("movie".to_string(), "tt2".to_string()),
                ("movie".to_string(), "tt1".to_string()),
            ]
        );
    }

    /// The handle a test shim carries: no worker behind it, so a missing-facts
    /// ask enqueues nothing and no backend is ever called from a test shim.
    #[test]
    fn a_disabled_fill_enqueues_nothing() {
        let fill = FactsFill::disabled();
        assert!(!fill.want("movie", "tt1"), "no worker, no enqueue");
        fill.reset();
        assert!(!fill.want("movie", "tt1"), "reset does not conjure a queue");
    }
}
