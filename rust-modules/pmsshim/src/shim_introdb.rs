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
//! settled miss rather than a reason to change playback. IntroDB's `post_credits` is deliberately
//! not modelled: strict PMS has only `intro`, `credits`, and `commercial` marker kinds.

use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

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

/// One answer per IMDb key. `None` is a settled miss — just as valuable as a hit, because it keeps
/// a title nobody has timed from being looked up on every metadata read.
#[derive(Default)]
pub struct SegmentsCache {
    answers: Arc<Mutex<HashMap<String, Option<Segments>>>>,
    inflight: Arc<Mutex<HashSet<String>>>,
}

impl SegmentsCache {
    pub fn get(&self, key: &str) -> Option<Option<Segments>> {
        self.answers.lock().unwrap_or_else(|e| e.into_inner()).get(key).copied()
    }

    /// Seed an answer without a network worker, so the routing test can prove that a cached
    /// segment becomes a PMS marker. Production never calls this.
    #[cfg(test)]
    pub fn put_for_test(&self, key: String, value: Option<Segments>) {
        self.answers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, value);
    }

    /// Start one bounded worker for a key. The worker stores either a hit or a settled miss; a
    /// second caller for the same title never starts a second request. Same shape as the SkipDB
    /// fallback in [`crate::shim_credits`] — one warm-up per title, never on the metadata path.
    pub fn warm(&self, key: String, url: String, duration_ms: i64) {
        self.warm_with(key, url, duration_ms, fetch);
    }

    /// Testable core of [`warm`](Self::warm): `fetch_fn(url, duration_ms)`
    /// produces the answer on the worker thread; this call only claims the
    /// in-flight slot and spawns.
    pub fn warm_with<F>(&self, key: String, url: String, duration_ms: i64, fetch_fn: F)
    where
        F: FnOnce(&str, i64) -> Option<Segments> + Send + 'static,
    {
        {
            let mut g = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
            if !g.insert(key.clone()) {
                return;
            }
        }
        let answers = Arc::clone(&self.answers);
        let inflight = Arc::clone(&self.inflight);
        let k = key.clone();
        let spawned = std::thread::Builder::new()
            .name("pmsshim-introdb".into())
            .spawn(move || {
                let answer = fetch_fn(&url, duration_ms);
                let mut a = answers.lock().unwrap_or_else(|e| e.into_inner());
                // 512-entry full-clear: noted, deliberately unchanged here (eviction is
                // out of the current scope; the inflight claim above bounds workers).
                if a.len() > 512 {
                    a.clear();
                }
                a.insert(k.clone(), answer);
                drop(a);
                inflight.lock().unwrap_or_else(|e| e.into_inner()).remove(&k);
            });
        if spawned.is_err() {
            self.inflight
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&key);
        }
    }

    /// synchronous-first-read variant. Blocks once for the bounded GET, stores
    /// either a hit or a settled miss, and returns; the caller re-reads [`get`](Self::get). Used on
    /// the metadata path so a cold key still publishes its markers (recap/intro/outro) on the SAME
    /// read instead of only on a later re-read — the async [`warm`](Self::warm) ordering left a
    /// playing item's markers empty before IntroDB answered. Policy in `introdb_segments` is
    /// unchanged; only cold-key timing changes. Production calls [`warm_sync`](Self::warm_sync);
    /// tests inject `fetch_fn` via [`warm_sync_with`](Self::warm_sync_with).
    pub fn warm_sync(&self, key: String, url: String, duration_ms: i64) {
        self.warm_sync_with(key, url, duration_ms, fetch);
    }

    /// Testable core of [`warm_sync`](Self::warm_sync): `fetch_fn(url, duration_ms)` produces the
    /// answer; it is called once, off any held lock.
    pub fn warm_sync_with<F>(&self, key: String, url: String, duration_ms: i64, fetch_fn: F)
    where
        F: FnOnce(&str, i64) -> Option<Segments>,
    {
        let answer = fetch_fn(&url, duration_ms);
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
/// most of the decision budget. 3 s to connect, 5 s whole-request.
const INTRODB_TIMEOUTS: plx_net::net::Timeouts = plx_net::net::Timeouts {
    connect_s: 3,
    total_s: 0,
    total_ms: 5_000,
    low_speed_bps: 0,
    low_speed_s: 0,
};

/// One public, body-bounded GET. A non-200, a transport failure and bad JSON all become a settled
/// miss, cached as such.
pub fn fetch(url: &str, duration_ms: i64) -> Option<Segments> {
    let r = match plx_net::net::request_result_evidence(
        url,
        &[],
        "GET",
        None,
        INTRODB_TIMEOUTS,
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
    if !r.ok() {
        plx_base::eventlog::log(&format!("introdb: GET {url} -> HTTP {}", r.status));
        return None;
    }
    let s = parse(&r.body, duration_ms);
    plx_base::eventlog::log(&format!(
        "introdb: GET {url} -> {} bytes, intro={:?} recap={:?} outro={:?} (file {} ms)",
        r.body.len(), s.intro, s.recap, s.outro, duration_ms
    ));
    (!s.is_empty()).then_some(s)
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
        assert_eq!(cache.get(&key), Some(Some(recap)), "first read already carries recap");
        // A settled miss is cached as a miss, not left cold.
        let miss = "tt0411008|Some(2)|Some(4)".to_string();
        cache.warm_sync_with(miss.clone(), "http://unused".into(), 2_595_604, |_, _| None);
        assert_eq!(cache.get(&miss), Some(None));
    }

    /// The detail-read path warms asynchronously: starting the fetch must not
    /// block the caller on the network leg (a play read uses `warm_sync`
    /// instead, so its markers still land on the same read).
    #[test]
    fn async_warm_starts_off_path_and_settles_on_the_worker() {
        let cache = SegmentsCache::default();
        let key = "tt0411008|Some(2)|Some(9)".to_string();
        let seg = Segments { intro: Some((2_500, 58_000)), recap: None, outro: None };
        let started = std::time::Instant::now();
        cache.warm_with(key.clone(), "http://unused".into(), 2_551_572, move |_, _| {
            std::thread::sleep(std::time::Duration::from_millis(400));
            Some(seg)
        });
        assert!(
            started.elapsed() < std::time::Duration::from_millis(200),
            "warm_with returned after the fetch, not at spawn"
        );
        assert_eq!(cache.get(&key), None, "not settled yet");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while cache.get(&key).is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(cache.get(&key), Some(Some(seg)), "the worker settled the answer");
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
