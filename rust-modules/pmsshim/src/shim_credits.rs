//! crowd-sourced credits boundaries for sources whose FILE has no chapter atoms.
//!
//! Addons and debrid links carry no intro/credits markers, and most scene rips have no named
//! chapters. SkipDB publishes crowd-sourced `outro` segments by IMDb id with a confidence and a
//! duration-match grade; we warm it best-effort in the background off the paint path
//! (a timeout is no answer and never cached — only a definitive HTTP 200 settles in
//! memory for the life of the process), and the play read itself is cache-only: a
//! still-warming answer is appended to the playing item by the player's poll. A
//! chapter from the file always wins (see
//! [`crate::shim_probe::credits_marker`]); this is only the fallback.
//!
//! The read is public and credential-free. Nothing here writes to an account, and a failure is a
//! missing answer, never a reason to change playback.

use crate::shim_flight::{ClaimOutcome, Flight, OwnedClaim};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// One answer per title, stored as the RAW reply body. `None` (inner) is a settled
/// miss — just as valuable as a hit, because it keeps a title no one has submitted from
/// being looked up on every metadata read. The body is stored unparsed: outro
/// acceptance is duration-relative, and a background warm only knows a guessed
/// duration, so readers parse the stored body under the probed file's real
/// duration. Fetches are single-flighted through `flight`: a background warm leads,
/// and a bounded caller joins that turn within its budget instead of duplicating
/// the GET (the play read itself is cache-only and never joins).
#[derive(Clone, Default)]
pub struct CreditsCache {
    answers: Arc<Mutex<HashMap<String, Option<Vec<u8>>>>>,
    /// `(key, duration_ms)` pairs a background warm already asked and got a
    /// definitive empty (404) for, at that duration: the SkipDB URL carries the
    /// duration, so a 404 earned under a guessed detail duration must not suppress
    /// the one re-ask under the probed file duration. Remembered for the session so
    /// poll repeats at the same duration do not re-fire the GET.
    attempted: Arc<Mutex<HashSet<(String, i64)>>>,
    flight: Arc<Flight>,
}

impl CreditsCache {
    /// The raw stored answer: outer `None` = cold/unsettled, inner `None` = settled
    /// miss, inner `Some(body)` = the definitive HTTP 200 body, unparsed.
    pub fn get(&self, key: &str) -> Option<Option<Vec<u8>>> {
        self.answers.lock().unwrap_or_else(|e| e.into_inner()).get(key).cloned()
    }

    /// [`get`](Self::get) parsed under `duration_ms` (the playing file's duration).
    pub fn get_parsed(&self, key: &str, duration_ms: i64) -> Option<Option<(i64, i64)>> {
        self.get(key).map(|raw| raw.and_then(|body| parse_outro(&body, duration_ms)))
    }

    /// Whether a background warm already earned a definitive empty for `key` at
    /// `duration_ms` this session (see `attempted`): spawners skip re-firing the
    /// GET at that duration; a different duration (the probed file's, at play)
    /// re-asks once.
    pub fn warm_attempted(&self, key: &str, duration_ms: i64) -> bool {
        self.attempted
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&(key.to_string(), duration_ms))
    }

    /// Whether a warm was attempted for `key` at ANY duration (test spin-polls and
    /// other duration-blind checks; spawners use [`warm_attempted`](Self::warm_attempted)).
    pub fn warm_attempted_any(&self, key: &str) -> bool {
        self.attempted
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|(k, _)| k == key)
    }

    fn mark_warm_attempted(&self, key: &str, duration_ms: i64) {
        let mut a = self.attempted.lock().unwrap_or_else(|e| e.into_inner());
        if a.len() > 512 {
            a.clear();
        }
        a.insert((key.to_string(), duration_ms));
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

    /// Seed an answer without a network worker, so the routing test can prove that a cached outro
    /// becomes a PMS marker. Production never calls this.
    #[cfg(test)]
    pub fn put_for_test(&self, key: String, value: Option<(i64, i64)>) {
        self.insert(key, value.map(|o| outro_body(o)));
    }

    /// The one bounded fetch path: block once for the GET inside `budget_ms`. A
    /// definitive answer (HTTP 200, hit or no-outro) is stored — a no-outro is a
    /// settled miss worth keeping. A transport failure or timeout stores NOTHING, so
    /// one slow handshake must not poison this title for the whole session — the next
    /// caller retries with a fresh budget. The production play read passes budget 0
    /// (cache-only) and never calls this; it remains for bounded callers and tests.
    pub fn warm_sync_bounded(
        &self,
        key: String,
        url: String,
        duration_ms: i64,
        budget_ms: u64,
    ) -> Option<(i64, i64)> {
        self.warm_bounded_with(key, url, duration_ms, budget_ms, true, fetch_within_outcome_raw)
    }

    /// [`warm_sync_bounded`](Self::warm_sync_bounded) for the background warm (detail
    /// open / episode click, off the paint path): the same single-flight fetch.
    /// The raw 200 body is stored unparsed (parsing happens at play under the probed
    /// duration), but a definitive EMPTY (404) is only remembered in `attempted`
    /// for that duration, never settled as a miss by the warm.
    pub fn warm_background_bounded(
        &self,
        key: String,
        url: String,
        duration_ms: i64,
        budget_ms: u64,
    ) -> Option<(i64, i64)> {
        self.warm_bounded_with(key, url, duration_ms, budget_ms, false, fetch_within_outcome_raw)
    }

    /// The background warm with a claim the SPAWNER took synchronously
    /// ([`try_claim_owned`](Self::try_claim_owned)): fetches once under the claim,
    /// stores the raw body (or marks a definitive empty attempted), and only then
    /// releases the turn.
    pub fn warm_background_with_claim(
        &self,
        claim: OwnedClaim,
        key: String,
        url: String,
        duration_ms: i64,
        budget_ms: u64,
    ) -> Option<(i64, i64)> {
        let outcome = fetch_within_outcome_raw(&url, duration_ms, budget_ms);
        let parsed = self.store_outcome(&key, outcome, false, duration_ms);
        drop(claim);
        parsed
    }

    /// Store one fetch outcome and return it parsed under `duration_ms` (see
    /// `SegmentsCache::store_outcome` in `shim_introdb` for the shared contract).
    fn store_outcome(
        &self,
        key: &str,
        outcome: Option<Option<Vec<u8>>>,
        settle_empty: bool,
        duration_ms: i64,
    ) -> Option<(i64, i64)> {
        match outcome {
            Some(Some(body)) => {
                let parsed = parse_outro(&body, duration_ms);
                self.insert(key.to_string(), Some(body));
                parsed
            }
            Some(None) => {
                if settle_empty {
                    self.insert(key.to_string(), None);
                } else {
                    self.mark_warm_attempted(key, duration_ms);
                }
                None
            }
            None => None,
        }
    }

    /// The claim-loop core both bounded paths share (see `SegmentsCache`'s twin in
    /// `shim_introdb`): join an in-flight leader within the budget, fetch once as
    /// leader, and settle a definitive empty only when `settle_empty` says so.
    fn warm_bounded_with<F>(
        &self,
        key: String,
        url: String,
        duration_ms: i64,
        budget_ms: u64,
        settle_empty: bool,
        fetch_fn: F,
    ) -> Option<(i64, i64)>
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

    /// Testable core of [`warm_sync_bounded`](Self::warm_sync_bounded): the injected
    /// answer is definitive by construction, so it is always stored (as a raw body).
    pub fn warm_sync_with<F>(&self, key: String, url: String, duration_ms: i64, fetch_fn: F)
    where
        F: FnOnce(&str, i64) -> Option<(i64, i64)>,
    {
        let answer = fetch_fn(&url, duration_ms);
        self.insert(key, answer.map(outro_body));
    }

    fn insert(&self, key: String, answer: Option<Vec<u8>>) {
        let mut a = self.answers.lock().unwrap_or_else(|e| e.into_inner());
        if a.len() > 512 {
            a.clear();
        }
        a.insert(key, answer);
    }
}

/// Cache-first bounded lookup: a cache hit returns at once, a zero budget (the
/// play read's cache-only path) fetches nothing, otherwise one bounded GET whose
/// definitive answer settles in the cache (see
/// [`CreditsCache::warm_sync_bounded`]).
pub fn lookup(
    cache: &CreditsCache,
    key: String,
    url: String,
    duration_ms: i64,
    budget_ms: u64,
) -> Option<(i64, i64)> {
    if let Some(hit) = cache.get_parsed(&key, duration_ms) {
        return hit;
    }
    if budget_ms == 0 {
        return None;
    }
    cache.warm_sync_bounded(key, url, duration_ms, budget_ms)
}

/// Parse the `outro` segment of a SkipDB `/api/segments` reply. Pure so the acceptance rule can be
/// tested without network. A low-confidence or poorly matched timestamp is worse than no answer:
/// it would put Up Next in the middle of an episode.
///
/// Timestamps are milliseconds; `duration_ms` is the PLAYING file's duration, which is what makes
/// a segment stored for a slightly different cut usable.
pub fn parse_outro(body: &[u8], duration_ms: i64) -> Option<(i64, i64)> {
    if duration_ms <= 0 {
        return None;
    }
    let v: Value = serde_json::from_slice(body).ok()?;
    let o = v.get("segments")?.get("outro")?;
    let start = o.get("start_ms")?.as_i64()?;
    if o.get("end_ms").and_then(Value::as_i64).is_none() {
        // SkipDB allows an omitted outro end (credits run to the end), but requiring it here keeps
        // the marker's finality check local and the answer easy to reason about.
        return None;
    }
    let end = o["end_ms"].as_i64()?;
    let grade = o.get("match").and_then(Value::as_str).unwrap_or("");
    if !matches!(grade, "exact" | "shifted") {
        return None;
    }
    if o.get("confidence").and_then(Value::as_f64).unwrap_or(0.0) < 0.7 {
        return None;
    }
    // Credits cannot start in the first half of a normal episode, and the segment must be inside
    // the file we are actually playing.
    if start < duration_ms / 2 || start >= duration_ms || end <= start || end > duration_ms + 2_000 {
        return None;
    }
    Some((start, end.max(duration_ms)))
}

/// One public, body-bounded GET. A non-200, a transport failure and bad JSON all become `None`.
pub fn fetch(url: &str, duration_ms: i64) -> Option<(i64, i64)> {
    fetch_within(url, duration_ms, 3_000)
}

/// [`fetch`] under a caller-supplied whole-request budget (the play read's shared marker
/// deadline): connect shrinks with it. The answer is the caller's either way — playback
/// proceeds without the marker, never blocked past the budget.
pub fn fetch_within(url: &str, duration_ms: i64, total_ms: u64) -> Option<(i64, i64)> {
    fetch_within_outcome(url, duration_ms, total_ms).flatten()
}

/// Serialize an outro back into a reply body for the test-seeding paths
/// (`warm_sync_with`/`put_for_test`): the cache stores raw bodies, and a seeded
/// outro must parse back to itself under any duration its bounds allow.
fn outro_body(outro: (i64, i64)) -> Vec<u8> {
    let body = json!({
        "segments": {
            "outro": {
                "start_ms": outro.0, "end_ms": outro.1,
                "match": "exact", "confidence": 1.0
            }
        }
    });
    serde_json::to_vec(&body).unwrap_or_default()
}

/// [`fetch_within`] keeping the two failure kinds apart, PARSED: `Some(answer)` is
/// definitive (inner `None` = no usable outro — worth caching as a settled miss),
/// `None` is a transport failure, timeout or non-200 other than 404 (worth nothing —
/// the next play retries). Thin wrapper over [`fetch_within_outcome_raw`]; the
/// caches store the raw body via the raw outcome.
pub fn fetch_within_outcome(
    url: &str,
    duration_ms: i64,
    total_ms: u64,
) -> Option<Option<(i64, i64)>> {
    fetch_within_outcome_raw(url, duration_ms, total_ms)
        .map(|raw| raw.and_then(|body| parse_outro(&body, duration_ms)))
}

/// [`fetch_within_outcome`] without the parse: `Some(Some(body))` is a definitive
/// HTTP 200 (stored raw; acceptance is duration-relative and re-judged at play
/// time), `Some(None)` is a definitive 404, `None` is transport/timeout/non-200.
/// Every outcome logs, mirroring `shim_introdb`'s fetch: a silent fetch here made
/// the play read's SkipDB leg undiagnosable from the TV log (the owner saw seconds
/// spent and `markers=0`, with nothing saying timeout vs 403 vs genuine no-data).
/// A zero budget answers `None` without touching the network (the net layer reads
/// `total_ms == 0` as no deadline at all, which a public caller here must never
/// inherit).
pub fn fetch_within_outcome_raw(
    url: &str,
    duration_ms: i64,
    total_ms: u64,
) -> Option<Option<Vec<u8>>> {
    if total_ms == 0 {
        return None;
    }
    let timeouts = plx_net::net::Timeouts {
        connect_s: ((total_ms + 999) / 1000).clamp(1, 2) as _,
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
            plx_base::eventlog::log(&format!("skipdb: GET failed {url} ({e:?})"));
            return None;
        }
    };
    if r.status == 404 {
        plx_base::eventlog::log(&format!(
            "skipdb: GET {url} -> HTTP 404 (definitive empty)"
        ));
        return Some(None);
    }
    if !r.ok() {
        plx_base::eventlog::log(&format!("skipdb: GET {url} -> HTTP {}", r.status));
        return None;
    }
    let outro = parse_outro(&r.body, duration_ms);
    plx_base::eventlog::log(&format!(
        "skipdb: GET {url} -> {} bytes, outro={outro:?} (file {duration_ms} ms)",
        r.body.len()
    ));
    Some(Some(r.body.clone()))
}

/// The documented public read. `type=outro` keeps the reply small and avoids the other three
/// segment types entirely. `duration` is in SECONDS on the wire.
pub fn url(imdb_id: &str, season: Option<u32>, episode: Option<u32>, duration_ms: i64) -> String {
    let mut u = format!(
        "https://api.skipdb.tv/api/segments?imdb_id={imdb_id}&type=outro&duration={}",
        duration_ms / 1000
    );
    if let (Some(s), Some(e)) = (season, episode) {
        u.push_str(&format!("&season={s}&episode={e}"));
    }
    u
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_confident_shifted_outro_is_accepted_as_the_credits_boundary() {
        let body = br#"{"segments":{"outro":{"start_ms":9057631,"end_ms":9654048,"match":"shifted","confidence":0.82}}}"#;
        assert_eq!(parse_outro(body, 9_654_048), Some((9_057_631, 9_654_048)));
    }

    #[test]
    fn an_out_of_range_or_low_confidence_answer_is_not_trusted() {
        let bad = |grade: &str, conf: f64| -> Vec<u8> {
            serde_json::json!({"segments": {"outro": {
                "start_ms": 1000, "end_ms": 2000, "match": grade, "confidence": conf
            }}})
            .to_string()
            .into_bytes()
        };
        assert!(parse_outro(&bad("out-of-range", 0.9), 3_000_000).is_none());
        assert!(parse_outro(&bad("exact", 0.4), 3_000_000).is_none());
        assert!(parse_outro(&bad("exact", 0.9), 3_000_000).is_none(), "a segment in the first half is not credits");
    }

    /// A transport failure inside the budget earns no settled miss: the cache stays
    /// cold so the next play retries with a fresh budget. (The old rule cached the
    /// timeout as a miss for the session, so one slow handshake — the play read's
    /// SkipDB leg gets only IntroDB's leftover — silenced this title until relaunch.)
    #[test]
    fn a_bounded_transport_failure_caches_nothing_and_the_next_play_retries() {
        let cache = CreditsCache::default();
        let key = "tt0903747|Some(1)|Some(1)".to_string();
        let started = std::time::Instant::now();
        let answer = cache.warm_sync_bounded(
            key.clone(),
            "http://127.0.0.1:1/api/segments".into(),
            3_500_000,
            3_000,
        );
        assert_eq!(answer, None);
        assert!(cache.get(&key).is_none(), "a refused fetch is not a settled miss");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(3),
            "the bounded fetch overran its budget ({:?})",
            started.elapsed()
        );
        // And the outcome split reports it as not-definitive, not as a no-outro answer.
        assert_eq!(
            fetch_within_outcome("http://127.0.0.1:1/api/segments", 3_500_000, 3_000),
            None
        );
    }

    /// A background warm must not settle a definitive empty (parsed under a guessed
    /// duration, acceptance is duration-relative); the play path settles it. And the
    /// play read joins a background leader's flight instead of fetching twice.
    #[test]
    fn a_background_warm_caches_no_empty_and_the_play_read_joins_its_flight() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;
        let cache = CreditsCache::default();
        let key = "tt0903747|Some(1)|Some(1)".to_string();
        // Definitive empty is Some(None) on the RAW outcome (a 404); plain None is a
        // transport failure, which stores nothing regardless of settle_empty.
        let empty = |_: &str, _: i64, _: u64| Some(None);
        assert_eq!(
            cache.warm_bounded_with(key.clone(), "http://unused".into(), 3_500_000, 3_000, false, empty),
            None
        );
        assert!(cache.get(&key).is_none(), "a background empty stays cold for the play read");
        assert!(cache.warm_attempted(&key, 3_500_000), "but is remembered, so spawners do not re-fire it");
        assert!(!cache.warm_attempted(&key, 3_600_000), "a different duration re-asks once");
        assert_eq!(
            cache.warm_bounded_with(key.clone(), "http://unused".into(), 3_500_000, 3_000, true, empty),
            None
        );
        assert_eq!(cache.get(&key), Some(None), "the play path settles the definitive empty");

        // Join phase on a fresh key (the empty phase above settled `key`).
        let key = "tt0903747|Some(1)|Some(2)".to_string();
        let outro = (3_000_000i64, 3_500_000i64);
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
                    3_500_000,
                    3_000,
                    false,
                    move |_, _, _| {
                        leader_calls.fetch_add(1, Ordering::SeqCst);
                        release_rx.recv().unwrap();
                        Some(Some(outro_body(outro)))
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
                3_500_000,
                3_000,
                true,
                move |_, _, _| {
                    play_calls.fetch_add(1, Ordering::SeqCst);
                    Some(Some(outro_body((1, 2))))
                },
            );
            assert_eq!(leader.join().unwrap(), Some(outro));
            assert_eq!(joined, Some(outro), "the play read joins the warm's answer");
        });
        assert_eq!(calls.load(Ordering::SeqCst), 1, "one fetch served both callers");
        assert_eq!(cache.get_parsed(&key, 3_500_000), Some(Some(outro)));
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
        format!("http://{addr}/api/segments")
    }

    /// The status boundary of the definitive-answer rule: 404 and a 200 with no
    /// outro settle as a definitive miss; a 500 settles nothing, so the next play
    /// retries instead of keeping a miss one bad response earned.
    #[test]
    fn status_boundary_404_and_empty_200_settle_but_500_retries() {
        plx_net::net::global_init();
        let settle = |status: u16, body: &str| {
            let cache = CreditsCache::default();
            let key = "tt0903747|Some(1)|Some(1)".to_string();
            let answer = cache.warm_sync_bounded(
                key.clone(),
                serve_once(status, body),
                3_500_000,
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
            settle(
                200,
                r#"{"segments":{"intro":null,"recap":null,"outro":null,"preview":null}}"#
            ),
            (
                None,
                Some(Some(
                    br#"{"segments":{"intro":null,"recap":null,"outro":null,"preview":null}}"#.to_vec()
                ))
            ),
            "a 200 body is stored raw (parsing no-outro under this duration reads as a miss)"
        );

        // The background wrapper on the same 404: cold in `answers`, remembered in
        // `attempted` — spawners skip it, the play read settles it for real.
        let cache = CreditsCache::default();
        let key = "tt0903747|Some(1)|Some(1)".to_string();
        assert_eq!(
            cache.warm_background_bounded(
                key.clone(),
                serve_once(404, r#"{"error":"not found"}"#),
                3_500_000,
                3_000,
            ),
            None
        );
        assert!(cache.get(&key).is_none(), "a background 404 settles no miss");
        assert!(cache.warm_attempted(&key, 3_500_000), "but is remembered for the session");
    }
}
