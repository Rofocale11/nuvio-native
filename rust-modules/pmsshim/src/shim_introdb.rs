//! Crowd-sourced skip segments from IntroDB, for addon files with no usable chapter names.
//!
//! Most scene rips carry chapters, but they are named `Chapter 1` … `Chapter N`, which says
//! nothing about where the title sequence or the credits are. IntroDB publishes intro, recap and
//! end-credits boundaries by IMDb id (plus aired-order season/episode for TV), read anonymously.
//! The shim asks for them off the metadata path, caches the answer for the process, and publishes
//! it as the SAME PMS `Marker[]` shape a named chapter would produce — the player never learns
//! which source supplied a segment. A named chapter in the FILE still wins.
//!
//! The read is public and credential-free; nothing here writes to an account, and a failure is a
//! missing answer — never cached on the bounded path, never a reason to change playback.
//! IntroDB's `post_credits` is deliberately
//! not modelled: strict PMS has only `intro`, `credits`, and `commercial` marker kinds.

use crate::shim_flight::{ClaimOutcome, Flight, OwnedClaim};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The three segments the player can act on. `recap` is published as its own
/// `recap` marker so Nuvio can offer a distinct "Skip Recap" pill; strict PMS knows only `intro`,
/// `credits`, and `commercial`. Both recap and intro sit at the front of the file and are skipped
/// forward to their end. `recap` is a documented Nuvio extension, not a strict-PMS marker kind.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Segments {
    pub intro: Option<(i64, i64)>,
    pub recap: Option<(i64, i64)>,
    pub outro: Option<(i64, i64)>,
}

impl Segments {
    pub fn is_empty(self) -> bool {
        self.intro.is_none() && self.recap.is_none() && self.outro.is_none()
    }
}

/// One answer per IMDb key, stored as the RAW reply body. `None` (inner) is a settled
/// miss — just as valuable as a hit, because it keeps a title nobody has timed from being
/// looked up on every metadata read. The body is stored unparsed on purpose: segment
/// acceptance (and the outro clamp) is duration-relative, and a background warm only
/// knows a guessed duration — so the play read parses the stored body under the probed
/// file's real duration instead of serving a guess-parsed answer. Fetches are
/// single-flighted through `flight`: a background warm (detail open / episode click)
/// leads, and a bounded caller joins that turn within its budget instead of
/// launching a second, duplicate GET for the same key (the play read itself is
/// cache-only and never joins).
#[derive(Clone, Default)]
pub struct SegmentsCache {
    answers: Arc<Mutex<HashMap<String, Option<Vec<u8>>>>>,
    /// Keys a background warm already asked and got a definitive empty (404) for:
    /// remembered for the session so poll repeats and detail re-opens do not re-fire
    /// the GET — without settling a miss, which only the play read (real duration)
    /// may do. Transport failures are not remembered (a later open retries).
    attempted: Arc<Mutex<HashSet<String>>>,
    flight: Arc<Flight>,
}

impl SegmentsCache {
    /// The raw stored answer: outer `None` = cold/unsettled, inner `None` = settled
    /// miss, inner `Some(body)` = the definitive HTTP 200 body, unparsed.
    pub fn get(&self, key: &str) -> Option<Option<Vec<u8>>> {
        self.answers.lock().unwrap_or_else(|e| e.into_inner()).get(key).cloned()
    }

    /// [`get`](Self::get) parsed under `duration_ms` (the playing file's duration):
    /// a body that parses empty under this duration reads as a miss HERE without
    /// disturbing the stored body (a later play of a different cut re-parses it).
    pub fn get_parsed(&self, key: &str, duration_ms: i64) -> Option<Option<Segments>> {
        self.get(key).map(|raw| {
            raw.and_then(|body| {
                let s = parse(&body, duration_ms);
                (!s.is_empty()).then_some(s)
            })
        })
    }

    /// Whether a background warm already earned a definitive empty for `key` this
    /// session (see `attempted`): spawners skip re-firing the GET.
    pub fn warm_attempted(&self, key: &str) -> bool {
        self.attempted.lock().unwrap_or_else(|e| e.into_inner()).contains(key)
    }

    fn mark_warm_attempted(&self, key: &str) {
        let mut a = self.attempted.lock().unwrap_or_else(|e| e.into_inner());
        if a.len() > 512 {
            a.clear();
        }
        a.insert(key.to_string());
    }

    /// Whether a fetch for `key` is currently in flight (a background warm), so a
    /// spawner can skip launching a duplicate behind it. See `Flight::is_claimed`.
    pub fn is_claimed(&self, key: &str) -> bool {
        self.flight.is_claimed(key)
    }

    /// Claim `key`'s flight turn without waiting (the spawner's synchronous dedup):
    /// `Some` only when nobody leads it. See `Flight::try_claim_owned`.
    pub fn try_claim_owned(&self, key: &str) -> Option<OwnedClaim> {
        self.flight.try_claim_owned(key)
    }

    /// Test-only: hold `key`'s flight turn the way a background warm would, so a
    /// pin can prove a second warm/read joins or skips instead of fetching.
    #[cfg(test)]
    pub fn claim_for_test(&self, key: &str) -> Option<OwnedClaim> {
        self.flight.try_claim_owned(key)
    }

    /// Seed an answer without a network worker, so the routing test can prove that a cached
    /// segment becomes a PMS marker. Production never calls this.
    #[cfg(test)]
    pub fn put_for_test(&self, key: String, value: Option<Segments>) {
        self.insert(key, value.map(|s| segments_body(&s)));
    }

    /// The one fetch path: blocks once for the bounded GET, stores either a hit or a
    /// settled miss, and returns; the caller re-reads [`get`](Self::get). Used on the
    /// play read so a cold key still publishes its markers (recap/intro/outro) on the
    /// SAME read — the old async ordering left a playing item's markers empty before
    /// IntroDB answered. Production calls
    /// [`warm_sync_bounded`](Self::warm_sync_bounded) under the shared marker budget;
    /// tests inject `fetch_fn` via [`warm_sync_with`](Self::warm_sync_with).
    pub fn warm_sync(&self, key: String, url: String, duration_ms: i64) {
        let _ = self.warm_bounded_with(key, url, duration_ms, 5_000, true, fetch_within_outcome_raw);
    }

    /// [`warm_sync_bounded`](Self::warm_sync_bounded) for the background warm (detail
    /// open / episode click, off the paint path): the same single-flight fetch.
    /// The raw 200 body is stored unparsed (parsing happens at play under the probed
    /// duration — see the cache doc), but a definitive EMPTY (404) is not stored as
    /// a settled miss: it is only remembered in `attempted` for the session.
    pub fn warm_background_bounded(
        &self,
        key: String,
        url: String,
        duration_ms: i64,
        budget_ms: u64,
    ) -> Option<Segments> {
        self.warm_bounded_with(key, url, duration_ms, budget_ms, false, fetch_within_outcome_raw)
    }

    /// The background warm with a claim the SPAWNER took synchronously
    /// ([`try_claim_owned`](Self::try_claim_owned)): fetches once under the claim,
    /// stores the raw body (or marks a definitive empty attempted), and only then
    /// releases the turn — so poll repeats arriving while the warm runs see
    /// `is_claimed` and never spawn a duplicate thread.
    pub fn warm_background_with_claim(
        &self,
        claim: OwnedClaim,
        key: String,
        url: String,
        duration_ms: i64,
        budget_ms: u64,
    ) -> Option<Segments> {
        let outcome = fetch_within_outcome_raw(&url, duration_ms, budget_ms);
        let parsed = self.store_outcome(&key, outcome, false, duration_ms);
        drop(claim);
        parsed
    }

    /// [`warm_sync`](Self::warm_sync) under a caller's remaining time budget: the play
    /// read's shared marker deadline (IntroDB + SkipDB together, 3 s wall) passes what
    /// is left at call time. A definitive HTTP 200 (answer or confirmed-empty) is
    /// stored; a transport failure or timeout stores NOTHING, so the next play retries
    /// with a fresh budget instead of keeping a miss one slow handshake earned. A
    /// budget of zero fetches nothing and caches nothing.
    ///
    /// Single-flight: if a background warm already leads this key, a bounded caller
    /// joins its turn within the same budget (the deadline is tracked here, so the
    /// join plus a possible own fetch never outlive `budget_ms`) instead of paying
    /// for a second duplicate GET. The production play read passes budget 0 and
    /// never calls this; it remains for bounded callers and tests.
    pub fn warm_sync_bounded(
        &self,
        key: String,
        url: String,
        duration_ms: i64,
        budget_ms: u64,
    ) -> Option<Segments> {
        self.warm_bounded_with(key, url, duration_ms, budget_ms, true, fetch_within_outcome_raw)
    }

    /// Store one fetch outcome and return it parsed under `duration_ms`. `Some(body)`
    /// (definitive 200) stores the raw body; `Some(None)` (definitive 404) settles a
    /// miss only when `settle_empty`, else marks the key warm-attempted; `None`
    /// (transport/timeout) stores nothing.
    fn store_outcome(
        &self,
        key: &str,
        outcome: Option<Option<Vec<u8>>>,
        settle_empty: bool,
        duration_ms: i64,
    ) -> Option<Segments> {
        match outcome {
            Some(Some(body)) => {
                let parsed = parse(&body, duration_ms);
                self.insert(key.to_string(), Some(body));
                (!parsed.is_empty()).then_some(parsed)
            }
            Some(None) => {
                if settle_empty {
                    self.insert(key.to_string(), None);
                } else {
                    self.mark_warm_attempted(key);
                }
                None
            }
            None => None,
        }
    }

    /// The claim-loop core both bounded paths share. `fetch_fn(url, duration_ms,
    /// budget_ms)` returns the RAW outcome split ([`fetch_within_outcome_raw`]'s
    /// shape); the returned answer is parsed under `duration_ms`.
    fn warm_bounded_with<F>(
        &self,
        key: String,
        url: String,
        duration_ms: i64,
        budget_ms: u64,
        settle_empty: bool,
        fetch_fn: F,
    ) -> Option<Segments>
    where
        F: Fn(&str, i64, u64) -> Option<Option<Vec<u8>>>,
    {
        let deadline = Instant::now() + Duration::from_millis(budget_ms);
        loop {
            if let Some(hit) = self.get_parsed(&key, duration_ms) {
                return hit;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            match self.flight.claim_timeout(&key, remaining) {
                ClaimOutcome::Led(claim) => {
                    let left_ms =
                        deadline.saturating_duration_since(Instant::now()).as_millis() as u64;
                    let outcome = fetch_fn(&url, duration_ms, left_ms);
                    let parsed = self.store_outcome(&key, outcome, settle_empty, duration_ms);
                    drop(claim);
                    return parsed;
                }
                ClaimOutcome::Finished => continue,
                ClaimOutcome::TimedOut => return self.get_parsed(&key, duration_ms).flatten(),
            }
        }
    }

    /// Testable core of [`warm_sync`](Self::warm_sync): `fetch_fn(url, duration_ms)` produces the
    /// answer (definitive by construction, so it is always stored as a raw body); it is
    /// called once, off any held lock.
    pub fn warm_sync_with<F>(&self, key: String, url: String, duration_ms: i64, fetch_fn: F)
    where
        F: FnOnce(&str, i64) -> Option<Segments>,
    {
        let answer = fetch_fn(&url, duration_ms);
        self.insert(key, answer.map(|s| segments_body(&s)));
    }

    fn insert(&self, key: String, answer: Option<Vec<u8>>) {
        let mut a = self.answers.lock().unwrap_or_else(|e| e.into_inner());
        if a.len() > 512 {
            a.clear();
        }
        a.insert(key, answer);
    }
}

/// Parse one segment of an IntroDB reply. `opening` selects the front-of-file bounds; `max_ms`
/// is IntroDB's own submission ceiling for that kind.
///
/// The acceptance rules are deliberately conservative. A timestamp stored for a different cut is
/// worse than no answer: it would skip real story or put Up Next in the middle of an episode.
/// `duration_ms` is the PLAYING file's duration, which is what makes those bounds possible.
fn segment(v: &Value, name: &str, duration_ms: i64, max_ms: i64, opening: bool) -> Option<(i64, i64)> {
    let s = v.get(name)?;
    if s.is_null() {
        return None;
    }
    let start = s.get("start_ms")?.as_i64()?;
    let end = s.get("end_ms")?.as_i64()?;
    if s.get("confidence").and_then(Value::as_f64).unwrap_or(0.0) < 0.5
        || s.get("submission_count").and_then(Value::as_u64).unwrap_or(0) == 0
    {
        return None;
    }
    let len = end - start;
    if start < 0 || len < 5_000 || len > max_ms {
        return None;
    }
    if opening {
        // IntroDB's ceiling is on the LENGTH (already checked above), not on the end timestamp:
        // a community-timed opening can start well into a long episode (Stranger Things S1E1 is
        // 8:25-9:15). Keep it to the front HALF of the file, not the front tenth.
        if end > duration_ms / 2 {
            return None;
        }
    } else if start < duration_ms / 2 || start >= duration_ms || end > duration_ms + 2_000 {
        // Credits belong to the back half and must not run past the file being played.
        return None;
    }
    Some((start, end))
}

/// Parse an IntroDB `/segments` reply. Pure so the acceptance rules are testable without network.
/// Timestamps on the wire are milliseconds, already aggregated across submissions.
pub fn parse(body: &[u8], duration_ms: i64) -> Segments {
    let mut out = Segments::default();
    if duration_ms <= 0 {
        return out;
    }
    let Ok(v) = serde_json::from_slice::<Value>(body) else {
        return out;
    };
    // A community-confirmed "no such segment" outranks a row still in the reply.
    let no = |flag: &str| v.get(flag).and_then(Value::as_bool).unwrap_or(false);
    if !no("no_intro") {
        out.intro = segment(&v, "intro", duration_ms, 300_000, true);
    }
    if !no("no_recap") {
        out.recap = segment(&v, "recap", duration_ms, 480_000, true);
    }
    if !no("no_outro") {
        out.outro = segment(&v, "outro", duration_ms, 900_000, false)
            // A `final` marker runs to i64::MAX in the app, but keep the wire shape honest.
            .map(|(start, end)| (start, end.max(duration_ms)));
    }
    out
}

/// Deadlines for the one GET this module makes: a ≤32 KiB JSON body behind
/// `warm_sync` on a play read. The shared API deadlines (8 s connect / 25 s
/// total) were sized for account calls a person waits on; for a crowd-sourced
/// segment hint they let a stalled TLS handshake hold the first play read for
/// most of the decision budget. Unbounded callers get 3 s to connect and a 5 s
/// whole-request cap ([`fetch`]); the play read's shared marker budget passes
/// its remainder through [`fetch_within`] instead.

/// One public, body-bounded GET. A non-200, a transport failure and bad JSON all become
/// `None` here; whether an answer settles in a cache is the caller's business (the bounded
/// path stores only definitive answers — see [`fetch_within_outcome`]).
pub fn fetch(url: &str, duration_ms: i64) -> Option<Segments> {
    fetch_within(url, duration_ms, 5_000)
}

/// [`fetch`] under a caller-supplied whole-request budget (the play read's shared marker
/// deadline): the connect timeout shrinks with it, the 32 KiB body cap does not change.
pub fn fetch_within(url: &str, duration_ms: i64, total_ms: u64) -> Option<Segments> {
    fetch_within_outcome(url, duration_ms, total_ms).flatten()
}

/// Serialize a `Segments` back into a reply body, for the test-seeding paths
/// (`warm_sync_with`/`put_for_test`): the cache stores raw bodies, and a seeded
/// segment must parse back to itself under any duration its bounds allow.
fn segments_body(seg: &Segments) -> Vec<u8> {
    let seg_json = |s: Option<(i64, i64)>| match s {
        Some((start, end)) => json!({
            "start_ms": start, "end_ms": end, "confidence": 1.0, "submission_count": 1
        }),
        None => Value::Null,
    };
    let body = json!({
        "intro": seg_json(seg.intro),
        "recap": seg_json(seg.recap),
        "outro": seg_json(seg.outro),
        "no_intro": seg.intro.is_none(),
        "no_recap": seg.recap.is_none(),
        "no_outro": seg.outro.is_none(),
    });
    serde_json::to_vec(&body).unwrap_or_default()
}

/// [`fetch_within`] keeping the two failure kinds apart, PARSED: `Some(answer)` is
/// definitive (inner `None` = confirmed-empty segments — worth caching as a settled
/// miss), `None` is a transport failure, timeout or non-200 other than 404 (worth
/// nothing — the next play retries with a fresh budget). Thin wrapper over
/// [`fetch_within_outcome_raw`] for callers that only need the parsed answer; the
/// caches store the raw body via the raw outcome.
pub fn fetch_within_outcome(
    url: &str,
    duration_ms: i64,
    total_ms: u64,
) -> Option<Option<Segments>> {
    fetch_within_outcome_raw(url, duration_ms, total_ms).map(|raw| {
        raw.and_then(|body| {
            let s = parse(&body, duration_ms);
            (!s.is_empty()).then_some(s)
        })
    })
}

/// [`fetch_within_outcome`] without the parse: `Some(Some(body))` is a definitive
/// HTTP 200 (the body stored raw; acceptance is duration-relative and re-judged at
/// play time), `Some(None)` is a definitive 404, `None` is transport/timeout/non-200.
/// A 200 whose body does not parse is still stored raw — parsing it under the play
/// read's real duration is the cache's business, and a truncated body re-parsing
/// empty beats refetching every play. Every outcome logs, as before. A zero budget
/// answers `None` without touching the network (the net layer reads `total_ms == 0`
/// as no deadline at all, which a public caller here must never inherit).
pub fn fetch_within_outcome_raw(
    url: &str,
    duration_ms: i64,
    total_ms: u64,
) -> Option<Option<Vec<u8>>> {
    if total_ms == 0 {
        return None;
    }
    let timeouts = plx_net::net::Timeouts {
        connect_s: ((total_ms + 999) / 1000).clamp(1, 3) as _,
        total_s: 0,
        total_ms: total_ms as _,
        low_speed_bps: 0,
        low_speed_s: 0,
    };
    let r = match plx_net::net::request_result_evidence(
        url,
        &[],
        "GET",
        None,
        timeouts,
        true,
        Some(32 * 1024),
        None,
        false,
    ) {
        Ok(r) => r,
        Err(e) => {
            plx_base::eventlog::log(&format!("introdb: GET failed {url} ({e:?})"));
            return None;
        }
    };
    if r.status == 404 {
        plx_base::eventlog::log(&format!(
            "introdb: GET {url} -> HTTP 404 (definitive empty)"
        ));
        return Some(None);
    }
    if !r.ok() {
        plx_base::eventlog::log(&format!("introdb: GET {url} -> HTTP {}", r.status));
        return None;
    }
    let s = parse(&r.body, duration_ms);
    plx_base::eventlog::log(&format!(
        "introdb: GET {url} -> {} bytes, intro={:?} recap={:?} outro={:?} (file {} ms)",
        r.body.len(), s.intro, s.recap, s.outro, duration_ms
    ));
    Some(Some(r.body.clone()))
}

/// The documented public read. TV is keyed by IMDb id + aired-order season/episode; a movie drops
/// both and sends `is_movie=true`. The id is validated by the caller (`is_imdb_id`), so it needs
/// no further escaping here.
pub fn url(imdb_id: &str, season: Option<u32>, episode: Option<u32>) -> String {
    let mut u = format!("https://api.introdb.app/segments?imdb_id={imdb_id}");
    match (season, episode) {
        (Some(s), Some(e)) => u.push_str(&format!("&season={s}&episode={e}")),
        _ => u.push_str("&is_movie=true"),
    }
    u
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(intro: &str, recap: &str, outro: &str, no_intro: bool, no_recap: bool, no_outro: bool) -> Vec<u8> {
        serde_json::json!({
            "imdb_id": "tt0903747", "media_type": "tv", "is_movie": false,
            "season": 1, "episode": 1,
            "intro": serde_json::from_str::<Value>(intro).unwrap(),
            "recap": serde_json::from_str::<Value>(recap).unwrap(),
            "outro": serde_json::from_str::<Value>(outro).unwrap(),
            "post_credits": null,
            "no_intro": no_intro, "no_recap": no_recap, "no_outro": no_outro,
        })
        .to_string()
        .into_bytes()
    }

    #[test]
    fn a_live_segments_reply_supplies_intro_and_outro() {
        let body = reply(
            r#"{"start_ms":2500,"end_ms":58000,"confidence":0.92,"submission_count":14}"#,
            "null",
            r#"{"start_ms":3050000,"end_ms":3130720,"confidence":1,"submission_count":6}"#,
            false, true, false,
        );
        assert_eq!(
            parse(&body, 3_130_720),
            Segments {
                intro: Some((2_500, 58_000)),
                recap: None,
                outro: Some((3_050_000, 3_130_720)),
            }
        );
    }

    #[test]
    fn a_recap_becomes_the_front_marker_when_there_is_no_intro() {
        let body = reply(
            "null",
            r#"{"start_ms":0,"end_ms":90000,"confidence":0.8,"submission_count":3}"#,
            "null",
            false, false, true,
        );
        let s = parse(&body, 1_400_000);
        assert_eq!(s.intro, None);
        assert_eq!(s.recap, Some((0, 90_000)));
    }

    /// Fork Nuvio regression: a cold key must be cached on the SAME read, not only a later
    /// one. Previously a cold key returned nothing on first read (`warm` async + `None`), so a
    /// playing item's markers were read once before IntroDB answered and Skip Recap never appeared
    /// (Lost S2E2 `tt0411008` S2E2 recap=`(1000,122000)`; `playing item markers=0`, no re-read).
    #[test]
    fn synchronous_first_read_caches_recap_on_a_cold_key() {
        let cache = SegmentsCache::default();
        let key = "tt0411008|Some(2)|Some(2)".to_string();
        assert!(cache.get(&key).is_none(), "starts cold");
        let recap = Segments { intro: Some((250_528, 262_788)), recap: Some((1_000, 122_000)), outro: None };
        cache.warm_sync_with(key.clone(), "http://unused".into(), 2_551_572, |_, _| Some(recap));
        assert_eq!(cache.get_parsed(&key, 2_551_572), Some(Some(recap)), "first read already carries recap");
        // A settled miss is cached as a miss, not left cold.
        let miss = "tt0411008|Some(2)|Some(4)".to_string();
        cache.warm_sync_with(miss.clone(), "http://unused".into(), 2_595_604, |_, _| None);
        assert_eq!(cache.get(&miss), Some(None));
    }

    /// The bounded sync path (the only fetch path now): a refused connection returns
    /// no answer inside the budget instead of blocking past it — playback proceeds
    /// without markers, and NOTHING is cached, so the next play retries with a fresh
    /// budget. (Caching the refusal as a settled miss was the old rule: one slow
    /// handshake silenced the title until relaunch.)
    #[test]
    fn a_bounded_sync_refusal_caches_nothing_and_the_next_play_retries() {
        let cache = SegmentsCache::default();
        let key = "tt0411008|Some(2)|Some(9)".to_string();
        let started = std::time::Instant::now();
        let answer = cache.warm_sync_bounded(
            key.clone(),
            "http://127.0.0.1:1/segments".into(),
            2_551_572,
            3_000,
        );
        assert_eq!(answer, None);
        assert!(cache.get(&key).is_none(), "a refused fetch earns no settled miss");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(3),
            "the bounded fetch overran its budget ({:?})",
            started.elapsed()
        );
    }

    /// A background warm must not settle a definitive empty: it parses under a guessed
    /// duration, and segment acceptance is duration-relative, so an empty there could
    /// poison the title for the session. The play path (real probed duration) settles
    /// the same empty properly.
    #[test]
    fn a_background_warm_caches_no_empty_but_the_play_path_settles_it() {
        let cache = SegmentsCache::default();
        let key = "tt1254207|None|None".to_string();
        let empty = |_: &str, _: i64, _: u64| Some(None);
        assert_eq!(
            cache.warm_bounded_with(key.clone(), "http://unused".into(), 5_000_000, 3_000, false, empty),
            None
        );
        assert!(cache.get(&key).is_none(), "a background empty stays cold for the play read");
        assert!(cache.warm_attempted(&key), "but is remembered, so spawners do not re-fire it");
        assert_eq!(
            cache.warm_bounded_with(key.clone(), "http://unused".into(), 5_000_000, 3_000, true, empty),
            None
        );
        assert_eq!(cache.get(&key), Some(None), "the play path settles the definitive empty");
    }

    /// The play read joins a background warm's flight instead of fetching twice: the
    /// gated leader holds the key, the play-side call waits on the claim (inside its
    /// budget), and both come back with the leader's one answer.
    #[test]
    fn the_play_read_joins_a_background_warm_without_a_second_fetch() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;
        let cache = SegmentsCache::default();
        let key = "tt0411008|Some(2)|Some(2)".to_string();
        let seg = Segments { intro: Some((10_000, 20_000)), ..Default::default() };
        let calls = Arc::new(AtomicUsize::new(0));
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        std::thread::scope(|scope| {
            let leader_cache = cache.clone();
            let leader_calls = Arc::clone(&calls);
            let leader_key = key.clone();
            let leader = scope.spawn(move || {
                leader_cache.warm_bounded_with(
                    leader_key,
                    "http://unused".into(),
                    2_551_572,
                    3_000,
                    false,
                    move |_, _, _| {
                        leader_calls.fetch_add(1, Ordering::SeqCst);
                        release_rx.recv().unwrap();
                        Some(Some(segments_body(&seg)))
                    },
                )
            });
            let deadline = Instant::now() + Duration::from_secs(2);
            while !cache.is_claimed(&key) {
                assert!(Instant::now() < deadline, "the background leader never claimed the key");
                std::thread::sleep(Duration::from_millis(5));
            }
            let play_calls = Arc::clone(&calls);
            scope.spawn(move || {
                std::thread::sleep(Duration::from_millis(150));
                release_tx.send(()).unwrap();
            });
            let joined = cache.warm_bounded_with(
                key.clone(),
                "http://unused-other".into(),
                2_551_572,
                3_000,
                true,
                move |_, _, _| {
                    play_calls.fetch_add(1, Ordering::SeqCst);
                    Some(Some(segments_body(&Segments::default())))
                },
            );
            assert_eq!(leader.join().unwrap(), Some(seg), "the background warm returns its answer");
            assert_eq!(joined, Some(seg), "the play read joins the warm's answer");
        });
        assert_eq!(calls.load(Ordering::SeqCst), 1, "one fetch served both callers");
        assert_eq!(cache.get_parsed(&key, 2_551_572), Some(Some(seg)), "and the answer is cached");
    }

    /// One-shot loopback HTTP responder for the status-boundary pins below.
    fn serve_once(status: u16, body: &str) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let body = body.to_string();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                let resp = format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        format!("http://{addr}/segments")
    }

    /// The status boundary of the definitive-answer rule: 404 and a 200 with no
    /// segments settle as a definitive miss; a 500 settles nothing, so the next
    /// play retries instead of keeping a miss one bad response earned.
    #[test]
    fn status_boundary_404_and_empty_200_settle_but_500_retries() {
        plx_net::net::global_init();
        let settle = |status: u16, body: &str| {
            let cache = SegmentsCache::default();
            let key = "tt0411008|Some(2)|Some(9)".to_string();
            let answer = cache.warm_sync_bounded(
                key.clone(),
                serve_once(status, body),
                2_551_572,
                3_000,
            );
            (answer, cache.get(&key))
        };
        assert_eq!(
            settle(404, r#"{"error":"not found"}"#),
            (None, Some(None)),
            "404 is a definitive empty"
        );
        assert_eq!(
            settle(500, r#"{"error":"boom"}"#),
            (None, None),
            "a 500 caches nothing"
        );
        assert_eq!(
            settle(200, "{}"),
            (None, Some(Some(b"{}".to_vec()))),
            "a 200 body is stored raw (parsing empty under this duration reads as a miss)"
        );

        // The background wrapper on the same 404: cold in `answers`, remembered in
        // `attempted` — spawners skip it, the play read above settles it for real.
        let cache = SegmentsCache::default();
        let key = "tt0411008|Some(2)|Some(9)".to_string();
        assert_eq!(
            cache.warm_background_bounded(
                key.clone(),
                serve_once(404, r#"{"error":"not found"}"#),
                2_551_572,
                3_000,
            ),
            None
        );
        assert!(cache.get(&key).is_none(), "a background 404 settles no miss");
        assert!(cache.warm_attempted(&key), "but is remembered for the session");
    }

    #[test]
    fn confirmed_absence_and_low_confidence_are_not_overridden() {
        let body = reply(
            r#"{"start_ms":2500,"end_ms":58000,"confidence":1,"submission_count":9}"#,
            "null",
            r#"{"start_ms":3000000,"end_ms":3130720,"confidence":0.2,"submission_count":1}"#,
            true, true, false,
        );
        let s = parse(&body, 3_130_720);
        assert!(s.is_empty(), "no_intro wins and a 0.2 outro is not trusted");
    }

    #[test]
    fn a_late_but_short_community_intro_is_accepted() {
        // IntroDB's own live S1E1 value for Stranger Things: 505-555 s of a 47:32 episode.
        let body = reply(
            r#"{"start_ms":505000,"end_ms":555000,"confidence":1,"submission_count":3}"#,
            "null",
            "null",
            false, true, true,
        );
        assert_eq!(parse(&body, 2_852_000).intro, Some((505_000, 555_000)));
    }

    #[test]
    fn a_mid_file_intro_or_a_short_credits_segment_is_rejected() {
        let late_intro = reply(
            r#"{"start_ms":900000,"end_ms":960000,"confidence":1,"submission_count":4}"#,
            "null", "null", false, true, true,
        );
        assert_eq!(parse(&late_intro, 1_400_000).intro, None, "not an opening");

        let early_credits = reply(
            "null", "null",
            r#"{"start_ms":300000,"end_ms":360000,"confidence":1,"submission_count":4}"#,
            true, true, false,
        );
        assert_eq!(parse(&early_credits, 1_400_000).outro, None, "not the ending");
    }

    #[test]
    fn a_movie_url_drops_the_episode_and_an_error_body_is_a_miss() {
        assert_eq!(
            url("tt0371746", None, None),
            "https://api.introdb.app/segments?imdb_id=tt0371746&is_movie=true"
        );
        assert_eq!(
            url("tt0903747", Some(1), Some(2)),
            "https://api.introdb.app/segments?imdb_id=tt0903747&season=1&episode=2"
        );
        assert!(parse(br#"{"error":"not found"}"#, 1_400_000).is_empty());
    }
}
