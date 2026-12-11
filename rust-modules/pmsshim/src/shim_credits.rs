//! crowd-sourced credits boundaries for sources whose FILE has no chapter atoms.
//!
//! Addons and debrid links carry no intro/credits markers, and most scene rips have no named
//! chapters. SkipDB publishes crowd-sourced `outro` segments by IMDb id with a confidence and a
//! duration-match grade; we read it best-effort on the play read under the shared 3 s marker
//! deadline, in parallel with IntroDB (a timeout is no answer, never a playback block past the
//! deadline, and never cached — only a definitive HTTP 200 settles in memory for the life of
//! the process). A chapter from the file always wins (see
//! [`crate::shim_probe::credits_marker`]); this is only the fallback.
//!
//! The read is public and credential-free. Nothing here writes to an account, and a failure is a
//! missing answer, never a reason to change playback.

use crate::shim_flight::{ClaimOutcome, Flight};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// One answer per title. `None` is a settled miss — just as valuable as a hit, because it keeps a
/// title no one has submitted from being looked up on every metadata read. Fetches are
/// single-flighted through `flight`: a background warm leads, and the play read joins
/// that turn within its marker deadline instead of duplicating the GET.
#[derive(Clone, Default)]
pub struct CreditsCache {
    answers: Arc<Mutex<HashMap<String, Option<(i64, i64)>>>>,
    flight: Arc<Flight>,
}

impl CreditsCache {
    pub fn get(&self, key: &str) -> Option<Option<(i64, i64)>> {
        self.answers.lock().unwrap_or_else(|e| e.into_inner()).get(key).copied()
    }

    /// Whether a fetch for `key` is currently in flight (a background warm), so a
    /// spawner can skip launching a duplicate behind it. See `Flight::is_claimed`.
    pub fn is_claimed(&self, key: &str) -> bool {
        self.flight.is_claimed(key)
    }

    /// Test-only: hold `key`'s flight turn the way a background warm would, so a
    /// pin can prove a second warm/read joins or skips instead of fetching.
    #[cfg(test)]
    pub fn claim_for_test(&self, key: &str) -> Option<crate::shim_flight::OwnedClaim> {
        self.flight.try_claim_owned(key)
    }

    /// Seed an answer without a network worker, so the routing test can prove that a cached outro
    /// becomes a PMS marker. Production never calls this.
    #[cfg(test)]
    pub fn put_for_test(&self, key: String, value: Option<(i64, i64)>) {
        self.answers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, value);
    }

    /// The one fetch path (there is no async warm anymore): block once for the bounded
    /// GET. A definitive answer (HTTP 200, hit or no-outro) is stored — a no-outro is a
    /// settled miss worth keeping. A transport failure or timeout stores NOTHING: a
    /// leg can still time out inside the shared marker deadline, and one slow
    /// handshake must not poison this title for the whole session — the next play
    /// retries with a fresh budget. Used on the play read under the shared marker
    /// deadline, so a cold key publishes its credits outro on the SAME read — the old
    /// async warm answered after the player had already read its markers, losing the
    /// button for that whole playback.
    pub fn warm_sync_bounded(
        &self,
        key: String,
        url: String,
        duration_ms: i64,
        budget_ms: u64,
    ) -> Option<(i64, i64)> {
        self.warm_bounded_with(key, url, duration_ms, budget_ms, true, fetch_within_outcome)
    }

    /// [`warm_sync_bounded`](Self::warm_sync_bounded) for the background warm (detail
    /// open / episode click, off the paint path): the same single-flight fetch the
    /// play read joins, but a definitive EMPTY answer is not stored — the warm works
    /// from a guessed duration (the show's runtime for an episode), and outro
    /// acceptance is duration-relative, so an empty parsed under the wrong duration
    /// could settle a miss forever. The play read, holding the probed file's real
    /// duration, re-fetches and settles it properly. Hits are stored as usual.
    pub fn warm_background_bounded(
        &self,
        key: String,
        url: String,
        duration_ms: i64,
        budget_ms: u64,
    ) -> Option<(i64, i64)> {
        self.warm_bounded_with(key, url, duration_ms, budget_ms, false, fetch_within_outcome)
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
        F: Fn(&str, i64, u64) -> Option<Option<(i64, i64)>>,
    {
        let deadline = Instant::now() + Duration::from_millis(budget_ms);
        loop {
            if let Some(hit) = self.get(&key) {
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
                    if let Some(answer) = outcome {
                        if settle_empty || answer.is_some() {
                            self.insert(key.clone(), answer);
                        }
                    }
                    drop(claim);
                    return outcome.flatten();
                }
                ClaimOutcome::Finished => continue,
                ClaimOutcome::TimedOut => return self.get(&key).flatten(),
            }
        }
    }

    /// Testable core of [`warm_sync_bounded`](Self::warm_sync_bounded): the injected
    /// answer is definitive by construction, so it is always stored.
    pub fn warm_sync_with<F>(&self, key: String, url: String, duration_ms: i64, fetch_fn: F)
    where
        F: FnOnce(&str, i64) -> Option<(i64, i64)>,
    {
        let answer = fetch_fn(&url, duration_ms);
        self.insert(key, answer);
    }

    fn insert(&self, key: String, answer: Option<(i64, i64)>) {
        let mut a = self.answers.lock().unwrap_or_else(|e| e.into_inner());
        if a.len() > 512 {
            a.clear();
        }
        a.insert(key, answer);
    }
}

/// Cache-first bounded lookup shared by the play read's synchronous path and its
/// detached parallel warm thread: a cache hit returns at once, a zero budget
/// fetches nothing, otherwise one bounded GET whose definitive answer settles in
/// the cache (see [`CreditsCache::warm_sync_bounded`]).
pub fn lookup(
    cache: &CreditsCache,
    key: String,
    url: String,
    duration_ms: i64,
    budget_ms: u64,
) -> Option<(i64, i64)> {
    if let Some(hit) = cache.get(&key) {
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

/// [`fetch_within`] keeping the two failure kinds apart: `Some(answer)` is definitive
/// (inner `None` = no usable outro — worth caching as a settled miss), `None` is a
/// transport failure, timeout or non-200 other than 404 (worth nothing — the next play
/// retries). A 404 settles as definitive-empty: the title is simply not in SkipDB's
/// database, and refetching it on every play earns nothing. A 200 whose body does not
/// parse also settles empty — accepted: these are first-party JSON endpoints, and a
/// truncated body caching empty beats refetching every play. Every outcome logs,
/// mirroring `shim_introdb`'s fetch: a silent fetch here made the play read's SkipDB
/// leg undiagnosable from the TV log (the owner saw seconds spent and `markers=0`,
/// with nothing saying timeout vs 403 vs genuine no-data). A zero budget answers
/// `None` without touching the network (the net layer reads `total_ms == 0` as no
/// deadline at all, which a public caller here must never inherit).
pub fn fetch_within_outcome(
    url: &str,
    duration_ms: i64,
    total_ms: u64,
) -> Option<Option<(i64, i64)>> {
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
    Some(outro)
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
        let empty = |_: &str, _: i64, _: u64| None;
        assert_eq!(
            cache.warm_bounded_with(key.clone(), "http://unused".into(), 3_500_000, 3_000, false, empty),
            None
        );
        assert!(cache.get(&key).is_none(), "a background empty stays cold for the play read");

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
                        Some(Some(outro))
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
                    Some(Some((1, 2)))
                },
            );
            assert_eq!(leader.join().unwrap(), Some(outro));
            assert_eq!(joined, Some(outro), "the play read joins the warm's answer");
        });
        assert_eq!(calls.load(Ordering::SeqCst), 1, "one fetch served both callers");
        assert_eq!(cache.get(&key), Some(Some(outro)));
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
            (None, Some(None)),
            "a 200 with no outro is a definitive miss"
        );
    }
}
