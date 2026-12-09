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
//! A queued title is asked once per process (`seen`), so a shelf repainted before the answer lands
//! cannot flood the queue, and a failed read is not retried until the next launch.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::Duration;

use plx_stremio::model::Meta;

use crate::shim_backend::Backend;
use crate::shim_store::MetaCache;

/// Titles per `content_gen` bump while a batch is being filled. Home re-reads its cached hubs on
/// each move, which is cheap (no network) but still a repaint, so a 160-title cold shelf must not
/// produce 160 of them.
const BUMP_EVERY: usize = 12;

/// Bounded queue: a viewer scrolling a huge catalog must not grow it without limit. A dropped job
/// is simply asked again by a later paint (the process `seen` set is cleared at [`SEEN_MAX`]).
const QUEUE_MAX: usize = 1024;

/// The process `seen` set is cleared past this many titles, so a long session does not keep every
/// id it has ever asked.
const SEEN_MAX: usize = 8192;

/// How long the worker idles before treating a batch as finished.
const IDLE: Duration = Duration::from_secs(3);

struct FactsFill {
    /// `None` once the queue is full; the receiver owns the worker.
    tx: Mutex<Option<mpsc::SyncSender<(String, String)>>>,
    // Nested by type so the membership check borrows (`&str` keys) and a repaint of an
    // already-asked title allocates nothing; the owned tuple set forced two `to_string`s
    // per row per repaint just to learn the title was already queued.
    seen: Mutex<std::collections::HashMap<Box<str>, HashSet<Box<str>>>>,
}

static FILL: OnceLock<FactsFill> = OnceLock::new();

/// Install the one worker for this process. Called from [`Shim::new`](crate::shim_pms::Shim::new)
/// on the TV; a host test builds [`Worker`] directly instead, so tests never share a thread or a
/// backend.
#[cfg(not(test))]
pub(crate) fn install(backend: Arc<dyn Backend>, metas: Arc<MetaCache>, content_gen: Arc<AtomicU64>) {
    let (tx, rx) = mpsc::sync_channel::<(String, String)>(QUEUE_MAX);
    Worker::spawn(backend, metas, content_gen, rx);
    let _ = FILL.set(FactsFill { tx: Mutex::new(Some(tx)), seen: Mutex::new(std::collections::HashMap::new()) });
}

/// Forget which titles were asked. Called when the addon set changes and [`MetaCache`] is
/// cleared with it: the answers those titles were queued for are gone, and a new provider may now
/// be the one that has a fact the old set did not (the case a viewer sees after turning a metadata
/// addon off — the certified rows were cached, then cleared, and a per-process "already asked" set
/// would leave every card blank until the app restarted).
pub(crate) fn reset() {
    if let Some(fill) = FILL.get() {
        fill.seen.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

/// Ask for one title's facts, at most once per process.
pub(crate) fn want(type_: &str, id: &str) {
    let Some(fill) = FILL.get() else { return };
    want_in(fill, type_, id);
}

/// The queueing half of [`want`], over an explicit fill so a test can observe the queue
/// without the process-global worker. Returns whether the title was enqueued. The seen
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

struct Worker;

impl Worker {
    fn spawn(
        backend: Arc<dyn Backend>,
        metas: Arc<MetaCache>,
        content_gen: Arc<AtomicU64>,
        rx: mpsc::Receiver<(String, String)>,
    ) {
        std::thread::spawn(move || {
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
    /// answer together ([`Backend::meta_and_rated`]) and the *rated* answer replaces the
    /// first, as the old second query did — minus the second round of downloads. An addon
    /// that names neither fact is not cached, so a later launch may ask once more rather
    /// than pinning an empty row for a movie's 30-day TTL.
    fn fill_one(backend: &dyn Backend, metas: &Arc<MetaCache>, type_: &str, id: &str) -> bool {
        let cached = metas.get(type_, id);
        if cached.as_deref().is_some_and(has_rating) {
            return false;
        }
        let (first, rated) = backend.meta_and_rated(type_, id);
        let meta = rated.or(first);
        let Some(meta) = meta else { return false };
        // Write when there is something the row did not have: a rating, or a runtime where the
        // cached row had none. Re-inserting the same unrated answer every launch is churn.
        let had_runtime = cached.as_ref().and_then(|m| m.runtime.as_deref()).is_some();
        if !(has_rating(&meta) || (!had_runtime && meta.runtime.is_some())) {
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
        ) -> Result<Vec<plx_stremio::model::MetaPreview>, ()> {
            Ok(Vec::new())
        }
        fn search(&self, _query: &str) -> Vec<(crate::shim_backend::CatalogInfo, Vec<plx_stremio::model::MetaPreview>)> {
            Vec::new()
        }
        fn meta(&self, _type_: &str, _id_: &str) -> Option<Meta> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.meta.clone()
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
        ) -> Result<Vec<plx_stremio::model::MetaPreview>, ()> {
            Ok(Vec::new())
        }
        fn search(&self, _query: &str) -> Vec<(crate::shim_backend::CatalogInfo, Vec<plx_stremio::model::MetaPreview>)> {
            Vec::new()
        }
        fn meta(&self, _type_: &str, _id_: &str) -> Option<Meta> {
            self.legacy.fetch_add(1, Ordering::SeqCst);
            self.first.clone()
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
        let metas = MetaCache::open(None);
        let gen = Arc::new(AtomicU64::new(7));
        let (tx, rx) = mpsc::sync_channel(QUEUE_MAX);
        Worker::spawn(Arc::clone(&backend) as Arc<dyn Backend>, Arc::clone(&metas), Arc::clone(&gen), rx);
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
        let metas = MetaCache::open(None);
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
        let metas = MetaCache::open(None);
        metas.insert("movie", "tt2", Arc::new(meta(Some("101 min"), Some("PG-13"))));
        assert!(!Worker::fill_one(backend.as_ref(), &metas, "movie", "tt2"));
        assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
        assert_eq!(backend.rating_calls.load(Ordering::SeqCst), 0);
        assert_eq!(metas.get("movie", "tt2").unwrap().runtime.as_deref(), Some("101 min"));
    }

    /// **The Age rating case**: Cinemeta answers the meta with a runtime and no certificate. The
    /// runtime alone must not end the fill — the rated provider is asked once and its answer
    /// replaces the unrated row.
    #[test]
    fn a_runtime_only_answer_is_upgraded_by_the_rating() {
        let backend = Arc::new(OneMeta {
            calls: AtomicUsize::new(0),
            meta: Some(meta(Some("136 min"), None)),
            rated: Some(meta(Some("136 min"), Some("R"))),
            rating_calls: AtomicUsize::new(0),
        });
        let metas = MetaCache::open(None);
        assert!(Worker::fill_one(backend.as_ref(), &metas, "movie", "tt3"));
        let cached = metas.get("movie", "tt3").expect("the rated answer replaced the thin one");
        assert_eq!(cached.certification.as_deref(), Some("R"));
        assert_eq!(cached.runtime.as_deref(), Some("136 min"));
        assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
        assert_eq!(backend.rating_calls.load(Ordering::SeqCst), 1);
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
        let metas = MetaCache::open(None);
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

    /// A repaint asks for the same titles again; the borrowed seen-check must enqueue each
    /// distinct title exactly once and never a second copy.
    #[test]
    fn want_enqueues_each_title_exactly_once() {
        let (tx, rx) = mpsc::sync_channel(8);
        let fill = FactsFill {
            tx: Mutex::new(Some(tx)),
            seen: Mutex::new(std::collections::HashMap::new()),
        };
        assert!(want_in(&fill, "movie", "tt1"));
        assert!(!want_in(&fill, "movie", "tt1"), "a repaint must not re-enqueue");
        assert!(!want_in(&fill, "movie", "tt1"));
        assert!(want_in(&fill, "series", "tt1"), "the type is part of the identity");
        assert!(want_in(&fill, "movie", "tt2"));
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
            ]
        );
    }
}
