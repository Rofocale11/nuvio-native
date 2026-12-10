//! crowd-sourced credits boundaries for sources whose FILE has no chapter atoms.
//!
//! Addons and debrid links carry no intro/credits markers, and most scene rips have no named
//! chapters. SkipDB publishes crowd-sourced `outro` segments by IMDb id with a confidence and a
//! duration-match grade; we read it best-effort on the play read under the shared 3 s marker
//! budget (a timeout is a settled miss, never a playback block past the budget) and keep the
//! answer in memory for the life of the process. A chapter from the file always wins (see
//! [`crate::shim_probe::credits_marker`]); this is only the fallback.
//!
//! The read is public and credential-free. Nothing here writes to an account, and a failure is a
//! missing answer, never a reason to change playback.

use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// One answer per title. `None` is a settled miss — just as valuable as a hit, because it keeps a
/// title no one has submitted from being looked up on every metadata read.
#[derive(Default)]
pub struct CreditsCache {
    answers: Arc<Mutex<HashMap<String, Option<(i64, i64)>>>>,
}

impl CreditsCache {
    pub fn get(&self, key: &str) -> Option<Option<(i64, i64)>> {
        self.answers.lock().unwrap_or_else(|e| e.into_inner()).get(key).copied()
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
    /// GET, store either a hit or a settled miss (a timeout is a miss, cached as one).
    /// Used on the play read under the shared marker budget, so a cold key publishes its
    /// credits outro on the SAME read — the old async warm answered after the player had
    /// already read its markers, losing the button for that whole playback.
    pub fn warm_sync_bounded(&self, key: String, url: String, duration_ms: i64, budget_ms: u64) {
        self.warm_sync_with(key, url, duration_ms, move |u, d| fetch_within(u, d, budget_ms));
    }

    /// Testable core of [`warm_sync_bounded`](Self::warm_sync_bounded).
    pub fn warm_sync_with<F>(&self, key: String, url: String, duration_ms: i64, fetch_fn: F)
    where
        F: FnOnce(&str, i64) -> Option<(i64, i64)>,
    {
        let answer = fetch_fn(&url, duration_ms);
        let mut a = self.answers.lock().unwrap_or_else(|e| e.into_inner());
        if a.len() > 512 {
            a.clear();
        }
        a.insert(key, answer);
    }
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
/// budget): connect shrinks with it. A timeout is a settled miss to the caller — playback
/// proceeds without the marker, never blocked past the budget.
pub fn fetch_within(url: &str, duration_ms: i64, total_ms: u64) -> Option<(i64, i64)> {
    let timeouts = plx_net::net::Timeouts {
        connect_s: ((total_ms + 999) / 1000).clamp(1, 2) as i64,
        total_s: 0,
        total_ms: total_ms as i64,
        low_speed_bps: 0,
        low_speed_s: 0,
    };
    let r = plx_net::net::request_result_evidence(
        url,
        &[],
        "GET",
        None,
        timeouts,
        true,
        Some(32 * 1024),
        None,
        false,
    )
    .ok()?;
    if !r.ok() {
        return None;
    }
    parse_outro(&r.body, duration_ms)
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
}
