//! Innertube (YouTube) trailer resolution, in-process.
//!
//! This is the production `TrailerResolver`: it POSTs `youtubei/v1/player` through
//! [`plx_net`] (the platform's own libcurl), ranks the returned renditions against what
//! this television decodes, and answers one [`TrailerResolved`]. It replaces the Node
//! decipher child, which existed only because the first cut of trailers wanted a JS
//! engine for HTTP, JSON and sorting — all three of which this tree already has, and two
//! of which it did strictly worse (the child's protocol was untested end-to-end, and its
//! Node-16 TLS stack minted URLs YouTube granted only the first 60 s of).
//!
//! The wire contract is unchanged from the child:
//!
//! - **VISIONOS is the only client served the whole adaptive track.** A POST with no
//!   visitor identity answers `LOGIN_REQUIRED` in a few hundred bytes but its
//!   `responseContext` carries a fresh `visitorData`; retrying with that token (header +
//!   client field) returns the full adaptive list. The token is cached for
//!   [`VISITOR_TTL`] and refreshed on age or when a POST answers `LOGIN_REQUIRED` again —
//!   a long-lived token degrades to prefix-only grants (tails 403) without ever saying
//!   so. The homepage fetch survives only as the fallback for a response that stops
//!   carrying a token.
//! - **Ranking is by the TELEVISION's codec table**, passed in as a preference order
//!   (av1, then vp9, then h264), with the highest listed decoder row (clamped to
//!   1080–2160) as the rendition ceiling. A set with no VP9/AV1 row never receives a
//!   2160p track it cannot decode. Height dominates, HDR beats SDR at equal height, then
//!   codec order. The shim's publish walk re-probes the winner and reaches each track's
//!   last 64 KiB before publishing the `Media`, so this module returns ranked
//!   `alternates` for it to demote through.
//! - **The 360p muxed file always plays.** The ANDROID client's `formats[]` row is
//!   attached to a DASH answer when it answers inside the shim's grace window, so a
//!   video-track refusal still has a floor.
//! - **`signatureCipher` is never deciphered here.** No measured client returns one that
//!   needs it, and the WEB `n` transform is not reproducible on a television.
//!
//! Transport failures are [`ResolveOutcome::Transient`] (never cached); only an answer
//! that parsed and refused the id is a [`ResolveOutcome::Refused`] (cached 60 s), and an
//! anonymous `LOGIN_REQUIRED` blocks the id for [`BLOCK_TTL`] so the shelf walks to the
//! title's next trailer.

use super::{
    decipher_gate, DashInfo, ResolveOutcome, SearchHit, TrailerResolved, TrailerResolver, BLOCK_TTL,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::os::raw::c_long;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const INNERTUBE_KEY: &str = "AIzaSyAO_FJ2SlqU8Q4STEHLGCilw_Y9_11qcW8";
const PLAYER_URL: &str = "https://www.youtube.com/youtubei/v1/player";
const SEARCH_URL: &str = "https://www.youtube.com/youtubei/v1/search";
/// The visitor probe's placeholder id: a bogus video still carries `visitorData` in its
/// `responseContext`, so the boot prime needs no real title.
const PRIME_VIDEO_ID: &str = "AAAAAAAAAAA";
/// One ANDROID attempt: it only supplies the muxed 360p fallback row now.
const ANDROID_VERSION: &str = "20.10.38";
/// Search hits handed to the age-gate fallback.
const SEARCH_HITS: usize = 12;
/// Ranked DASH pairs, best first, before the shim's publish gate walks them.
const DASH_PAIRS: usize = 4;
/// The largest innertube answer this will buffer. A player response with the full
/// adaptive list measured just under 1 MiB; the homepage fallback is similar.
const RESPONSE_BYTES: usize = 4 * 1024 * 1024;
/// One resolve's whole budget, from gate acquisition. A warm set answers in one POST;
/// this bounds the rare visitor refresh + retry without nearing the /decision client's
/// own 30 s deadline.
const RESOLVE_BUDGET: Duration = Duration::from_secs(10);
const SEARCH_BUDGET: Duration = Duration::from_secs(6);
const PRIME_BUDGET: Duration = Duration::from_secs(5);
/// How long the Android muxed attach may hold a ready DASH answer (measured from the
/// resolve's entry). The child had the same 1.5 s window: waiting the branch out cost
/// up to 3.3 s on the set, and losing the attach only costs the 360p floor when every
/// ranked pair is then refused.
const ANDROID_GRACE: Duration = Duration::from_millis(1500);
/// The decoded visitor token's life. An eighth of the old session-long token: that one
/// silently degraded to prefix-only grants (every tail 403) without ever answering
/// `LOGIN_REQUIRED`.
const VISITOR_TTL: Duration = Duration::from_secs(30);

/// One innertube branch's answer: a usable candidate, a parsed refusal (the id itself
/// says no — cached), or a transport failure (says nothing about the id — not cached).
enum Branch<T> {
    Got(T),
    Refused(String),
    Transport(String),
}

/// The VISIONOS client identity. Its `osVersion` is the version youtube.com served the
/// whole adaptive list to when this was measured; the client is chosen for the grant,
/// not for the platform.
fn visionos_client() -> Value {
    json!({
        "clientName": "VISIONOS",
        "clientVersion": "1.02",
        "deviceMake": "Apple",
        "deviceModel": "RealityDevice17,1",
        "osName": "visionOS",
        "osVersion": "26.5.23O471",
        "hl": "en",
        "gl": "US",
    })
}

/// A resolved DASH pair plus the ranked fallbacks behind it.
struct DashPair {
    top: DashInfo,
    alternates: Vec<DashInfo>,
}

/// The ANDROID progressive row (mp4/H264/AAC, itag 18/360p).
struct Muxed {
    url: String,
    itag: i64,
    height: i64,
}

/// The in-process trailer resolver. Cheap to construct and safe to share: the only
/// state is the visitor token and the anonymous age-gate block list.
pub struct InnertubeResolver {
    /// Codec preference order for this SoC (`devcaps`), e.g. `["av1", "vp9", "h264"]`.
    codecs: Vec<String>,
    max_height: i64,
    visitor: Mutex<Option<(String, Instant)>>,
    visitor_ttl: Duration,
    /// Ids YouTube will not serve to any anonymous client. Re-asking costs a POST and
    /// answers the same `LOGIN_REQUIRED`, so remember and walk to the next trailer.
    blocked: Mutex<HashMap<String, Instant>>,
}

impl InnertubeResolver {
    pub fn new() -> InnertubeResolver {
        let visitor_ttl = std::env::var("PLX_TRAILER_VISITOR_TTL_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map(Duration::from_millis)
            .unwrap_or(VISITOR_TTL);
        InnertubeResolver {
            codecs: vec!["h264".to_string()],
            max_height: 1080,
            visitor: Mutex::new(None),
            visitor_ttl,
            blocked: Mutex::new(HashMap::new()),
        }
    }

    /// Limit the rendition ladder to what this television's codec table (`devcaps`) can
    /// decode. Preference order is av1, then vp9, then h264 (least bits first), listing
    /// only codecs the device's own table lists; h264 is always listed, just last. The
    /// pairs are ranked in this order and `publish_trailer` walks them on refusal, so
    /// the preference is a ranking, not a single point of failure.
    pub fn with_device_limits(mut self) -> InnertubeResolver {
        let caps = plx_os::devcaps::caps();
        let mut codecs: Vec<String> = Vec::new();
        let mut max_height = caps.h264_row.1;
        if caps.av1 {
            codecs.push("av1".to_string());
            max_height = max_height.max(caps.av1_row.1);
        }
        if caps.vp9 {
            codecs.push("vp9".to_string());
            max_height = max_height.max(caps.vp9_row.1);
        }
        codecs.push("h264".to_string());
        // YouTube's own ceiling; an 8K row in a device table is not a reason to ask for
        // more than the service publishes.
        if max_height == 0 {
            max_height = 1080;
        }
        self.codecs = codecs;
        self.max_height = (max_height as i64).clamp(1080, 2160);
        plx_base::eventlog::log(&format!(
            "trailer: innertube ceiling {}p, codecs {} (device table)",
            self.max_height,
            self.codecs.join(",")
        ));
        self
    }

    fn visitor_fresh(&self) -> Option<String> {
        let g = self.visitor.lock().unwrap_or_else(|e| e.into_inner());
        match &*g {
            Some((token, at)) if at.elapsed() < self.visitor_ttl => Some(token.clone()),
            _ => None,
        }
    }

    fn store_visitor(&self, token: &str) {
        let mut g = self.visitor.lock().unwrap_or_else(|e| e.into_inner());
        *g = Some((token.to_string(), Instant::now()));
    }

    fn is_blocked(&self, youtube_id: &str) -> bool {
        let mut map = self.blocked.lock().unwrap_or_else(|e| e.into_inner());
        match map.get(youtube_id).copied() {
            Some(at) if at.elapsed() < BLOCK_TTL => true,
            Some(_) => {
                map.remove(youtube_id);
                false
            }
            None => false,
        }
    }

    fn block(&self, youtube_id: &str) {
        let mut map = self.blocked.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, at| at.elapsed() < BLOCK_TTL);
        map.insert(youtube_id.to_string(), Instant::now());
    }

    /// Take the process-wide decipher gate and keep its >=300 ms start gap while holding it.
    /// The guard must live to the end of the call: the stamp is what the NEXT caller paces
    /// against, and releasing the lock before the call's POSTs would let a burst start
    /// together. A poisoned lock is recovered, never propagated.
    fn gate_turn() -> std::sync::MutexGuard<'static, Option<Instant>> {
        let mut gate = decipher_gate().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(last) = *gate {
            let elapsed = last.elapsed();
            let gap = Duration::from_millis(300);
            if elapsed < gap {
                std::thread::sleep(gap - elapsed);
            }
        }
        *gate = Some(Instant::now());
        gate
    }

    /// Mint (or refresh) the visitor token. The no-identity probe is one small POST whose
    /// `LOGIN_REQUIRED` body still carries `responseContext.visitorData`; the ~1 MiB
    /// homepage fetch survives only as the fallback for a response that stops carrying
    /// one. The probe's playability is deliberately NOT noted: every normal video answers
    /// `LOGIN_REQUIRED` to it, and that flag is the age-gate signal for the retry after.
    fn refresh_visitor(&self, video_id: &str, deadline: Instant) -> Option<String> {
        let body = player_body(video_id, "");
        let token = match post_json(PLAYER_URL, &body, &player_headers(None), deadline) {
            Ok(value) => value
                .pointer("/responseContext/visitorData")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            Err(_) => String::new(),
        };
        let token = if token.is_empty() {
            homepage_visitor(deadline)
        } else {
            token
        };
        if token.is_empty() {
            return None;
        }
        self.store_visitor(&token);
        Some(token)
    }

    /// One VISIONOS player POST with a visitor identity.
    fn visionos_case(&self, video_id: &str, visitor: &str, deadline: Instant) -> Branch<DashPair> {
        let body = player_body(video_id, visitor);
        match post_json(PLAYER_URL, &body, &player_headers(Some(visitor)), deadline) {
            Err(reason) => Branch::Transport(reason),
            Ok(value) => {
                if playability(&value) == Some("LOGIN_REQUIRED") {
                    return Branch::Refused("login_required".to_string());
                }
                match dash_pair(&value, &self.codecs, self.max_height) {
                    Some(pair) => Branch::Got(pair),
                    None => Branch::Refused("no dash pair".to_string()),
                }
            }
        }
    }

    /// VISIONOS first — the only anonymous client measured to serve a trailer's adaptive
    /// tracks to their END. A `LOGIN_REQUIRED` answer may mean only that the cached token
    /// went stale, so refresh once and retry, but only with a token that actually
    /// changed; an age-gated id stays `LOGIN_REQUIRED` through the retry and is reported
    /// to the caller so the id is remembered as blocked.
    fn visionos(&self, video_id: &str, deadline: Instant, login: &AtomicBool) -> Branch<DashPair> {
        let token = match self.visitor_fresh() {
            Some(token) => token,
            None => match self.refresh_visitor(video_id, deadline) {
                Some(token) => token,
                None => return Branch::Transport("no visitor token".to_string()),
            },
        };
        let first = self.visionos_case(video_id, &token, deadline);
        if !matches!(&first, Branch::Refused(reason) if reason == "login_required") {
            return first;
        }
        let Some(fresh) = self.refresh_visitor(video_id, deadline) else {
            login.store(true, Ordering::SeqCst);
            return Branch::Refused("login_required".to_string());
        };
        if fresh == token {
            // The token did not move, so this is not staleness: the id itself is gated.
            login.store(true, Ordering::SeqCst);
            return Branch::Refused("login_required".to_string());
        }
        let second = self.visionos_case(video_id, &fresh, deadline);
        if matches!(&second, Branch::Refused(reason) if reason == "login_required") {
            login.store(true, Ordering::SeqCst);
        }
        second
    }

    /// The answer frame: a DASH pair if any branch produced one (VISIONOS preferred),
    /// otherwise the muxed file, otherwise a refusal or a transient. Only an answer that
    /// actually parsed may be cached as a refusal; a transport failure is uncached so the
    /// next click re-asks instead of reading a blip back for a minute.
    fn finish(
        &self,
        youtube_id: &str,
        vision: Branch<DashPair>,
        ios: Branch<DashPair>,
        android: Branch<Muxed>,
        login: &AtomicBool,
    ) -> ResolveOutcome {
        let parsed_refusal = matches!(&vision, Branch::Refused(_))
            || matches!(&ios, Branch::Refused(_))
            || matches!(&android, Branch::Refused(_));
        // The log should name the branch that actually decided. Prefer the first parsed
        // refusal (VISIONOS, then IOS, then ANDROID), else the first transport reason.
        let refused = match &vision {
            Branch::Refused(reason) => Some(reason.clone()),
            _ => match &ios {
                Branch::Refused(reason) => Some(reason.clone()),
                _ => match &android {
                    Branch::Refused(reason) => Some(reason.clone()),
                    _ => None,
                },
            },
        };
        let transport = match &vision {
            Branch::Transport(reason) => Some(reason.clone()),
            _ => match &ios {
                Branch::Transport(reason) => Some(reason.clone()),
                _ => match &android {
                    Branch::Transport(reason) => Some(reason.clone()),
                    _ => None,
                },
            },
        };
        let reason = refused
            .or(transport)
            .unwrap_or_else(|| "no dash and no muxed mp4".to_string());
        let muxed = match android {
            Branch::Got(muxed) => Some(muxed),
            _ => None,
        };
        let dash = match vision {
            Branch::Got(pair) => Some(pair),
            _ => match ios {
                Branch::Got(pair) => Some(pair),
                _ => None,
            },
        };
        if let Some(pair) = dash {
            let resolved = pair.into_resolved(muxed);
            plx_base::eventlog::log(&format!(
                "trailer: innertube resolved (youtube={youtube_id} itag={} height={})",
                resolved.itag, resolved.height
            ));
            return ResolveOutcome::Resolved(resolved);
        }
        if let Some(muxed) = muxed {
            plx_base::eventlog::log(&format!(
                "trailer: innertube resolved muxed (youtube={youtube_id} itag={} height={})",
                muxed.itag, muxed.height
            ));
            return ResolveOutcome::Resolved(muxed_resolved(muxed));
        }
        if login.load(Ordering::SeqCst) {
            // Every anonymous client answers "Sign in to confirm your age" for a red-band
            // video; no client identity fixes that, so remember it and let the caller try
            // the title's next trailer instead of asking again.
            self.block(youtube_id);
            plx_base::eventlog::log(&format!(
                "trailer: youtube id is not anonymously playable (youtube={youtube_id}) \
                 — skipping it for 6h"
            ));
            return ResolveOutcome::Refused;
        }
        if parsed_refusal {
            plx_base::eventlog::log(&format!(
                "trailer: innertube refused (youtube={youtube_id}): {reason}"
            ));
            ResolveOutcome::Refused
        } else {
            plx_base::eventlog::log(&format!(
                "trailer: innertube transport failed (youtube={youtube_id}): {reason}"
            ));
            ResolveOutcome::Transient
        }
    }
}

impl Default for InnertubeResolver {
    fn default() -> InnertubeResolver {
        InnertubeResolver::new()
    }
}

impl TrailerResolver for InnertubeResolver {
    fn resolve(&self, youtube_id: &str) -> ResolveOutcome {
        if !valid_id(youtube_id) || self.is_blocked(youtube_id) {
            return ResolveOutcome::Refused;
        }
        // Pace youtubei: one resolve at a time, >=300 ms between starts. A browsing burst
        // is N concurrent POST triplets and YouTube throttles the TV IP into `formats=0`;
        // the gate is held across the whole call, which is what makes the gap meaningful.
        let _gate = Self::gate_turn();
        let entered = Instant::now();
        let deadline = entered + RESOLVE_BUDGET;
        let login = Arc::new(AtomicBool::new(false));

        // IOS adaptive and ANDROID muxed run beside VISIONOS, as they did in the child:
        // either may be the only answer a set is granted, and the Android row is the 360p
        // floor under a DASH pair.
        let (ios_tx, ios_rx) = mpsc::channel::<Branch<DashPair>>();
        let (android_tx, android_rx) = mpsc::channel::<Branch<Muxed>>();
        {
            let id = youtube_id.to_string();
            let codecs = self.codecs.clone();
            let max_height = self.max_height;
            let login = login.clone();
            spawn_branch(move || ios_case(&id, &codecs, max_height, &login, deadline), ios_tx);
        }
        {
            let id = youtube_id.to_string();
            let login = login.clone();
            spawn_branch(move || android_case(&id, &login, deadline), android_tx);
        }

        let vision = self.visionos(youtube_id, deadline, &login);
        let ready_dash = matches!(vision, Branch::Got(_));
        let (ios, android) = if ready_dash {
            // A ready VISIONOS pair is the answer: give Android only its grace window to
            // attach the muxed floor, never the slow branch's full POST.
            let now = Instant::now();
            // At least 400 ms even when VISIONOS itself took longer than the window: the
            // Android answer usually lands within it, and losing the attach costs the 360p
            // floor exactly when the slow DASH pair is the one likely to be refused.
            let grace = (entered + ANDROID_GRACE)
                .saturating_duration_since(now)
                .max(Duration::from_millis(400))
                .min(deadline.saturating_duration_since(now));
            let android = if grace.is_zero() {
                Branch::Transport("no grace".to_string())
            } else {
                android_rx
                    .recv_timeout(grace)
                    .unwrap_or_else(|_| Branch::Transport("no grace".to_string()))
            };
            (Branch::Transport("not needed".to_string()), android)
        } else {
            let left = deadline.saturating_duration_since(Instant::now());
            let ios = ios_rx
                .recv_timeout(left)
                .unwrap_or_else(|_| Branch::Transport("deadline".to_string()));
            let left = deadline.saturating_duration_since(Instant::now());
            let android = android_rx
                .recv_timeout(left)
                .unwrap_or_else(|_| Branch::Transport("deadline".to_string()));
            (ios, android)
        };
        self.finish(youtube_id, vision, ios, android, &login)
    }

    /// Boot prime: mint the visitor token while the viewer is still on Home, so the first
    /// click pays neither the probe POST nor the retry a stale token would cost. Silent on
    /// failure — the first real resolve refreshes exactly as before prime existed.
    fn prime(&self) {
        let _gate = Self::gate_turn();
        if self.visitor_fresh().is_some() {
            return;
        }
        match self.refresh_visitor(PRIME_VIDEO_ID, Instant::now() + PRIME_BUDGET) {
            Some(_) => {
                plx_base::eventlog::log("trailer: innertube primed (visitor token minted)")
            }
            None => plx_base::eventlog::log("trailer: innertube prime failed (no visitor token)"),
        }
    }

    fn blocked(&self, youtube_id: &str) -> bool {
        self.is_blocked(youtube_id)
    }

    /// The title search behind the age-gate fallback: one innertube search under the same
    /// pace as a resolve (a burst of searches throttles the TV's IP exactly as a burst of
    /// players does). The ids come back in the answer's own relevance order; `None` is a
    /// transport failure the caller may retry, `Some(empty)` an answer with nothing.
    fn search(&self, query: &str) -> Option<Vec<SearchHit>> {
        let query = clean_query(query);
        if query.is_empty() {
            return None;
        }
        let _gate = Self::gate_turn();
        let deadline = Instant::now() + SEARCH_BUDGET;
        let body = json!({
            "context": { "client": visionos_client() },
            "query": query,
        })
        .to_string();
        let value = match post_json(SEARCH_URL, body.as_bytes(), &player_headers(None), deadline) {
            Ok(value) => value,
            Err(reason) => {
                plx_base::eventlog::log(&format!("trailer: {query} search failed — {reason}"));
                return None;
            }
        };
        Some(rank_search_hits(&value, &query))
    }

    fn max_height(&self) -> i64 {
        self.max_height
    }
}

impl DashPair {
    fn into_resolved(self, muxed: Option<Muxed>) -> TrailerResolved {
        let url = self.top.video_url.clone();
        let itag = self.top.video_itag;
        let height = self.top.height;
        TrailerResolved {
            url,
            itag,
            height,
            is_dash: true,
            dash: Some(self.top),
            dash_alternates: self.alternates,
            muxed_url: muxed.as_ref().map(|m| m.url.clone()),
            muxed_itag: muxed.as_ref().map(|m| m.itag).unwrap_or(0),
            muxed_height: muxed.as_ref().map(|m| m.height).unwrap_or(0),
        }
    }
}

fn muxed_resolved(muxed: Muxed) -> TrailerResolved {
    TrailerResolved {
        url: muxed.url.clone(),
        itag: muxed.itag,
        height: muxed.height,
        is_dash: false,
        dash: None,
        dash_alternates: Vec::new(),
        muxed_url: Some(muxed.url),
        muxed_itag: muxed.itag,
        muxed_height: muxed.height,
    }
}

fn spawn_branch<T: Send + 'static>(
    branch: impl FnOnce() -> Branch<T> + Send + 'static,
    tx: mpsc::Sender<Branch<T>>,
) {
    std::thread::spawn(move || {
        let _ = tx.send(branch());
    });
}

fn ios_case(
    youtube_id: &str,
    codecs: &[String],
    max_height: i64,
    login: &AtomicBool,
    deadline: Instant,
) -> Branch<DashPair> {
    let body = json!({
        "context": {
            "client": {
                "clientName": "IOS",
                "clientVersion": "21.03.36",
                "hl": "en",
                "gl": "US",
                "deviceModel": "iPhone16,2",
            }
        },
        "videoId": youtube_id,
    })
    .to_string();
    let headers = vec!["Content-Type: application/json".to_string()];
    match post_json(PLAYER_URL, body.as_bytes(), &headers, deadline) {
        Err(reason) => Branch::Transport(reason),
        Ok(value) => {
            note_playability(&value, login);
            match dash_pair(&value, codecs, max_height) {
                Some(pair) => Branch::Got(pair),
                None => Branch::Refused("ios: no dash pair".to_string()),
            }
        }
    }
}

fn android_case(
    youtube_id: &str,
    login: &AtomicBool,
    deadline: Instant,
) -> Branch<Muxed> {
    let body = json!({
        "context": {
            "client": {
                "clientName": "ANDROID",
                "clientVersion": ANDROID_VERSION,
                "androidVersion": 16,
                "hl": "en",
                "gl": "US",
            }
        },
        "videoId": youtube_id,
    })
    .to_string();
    let headers = vec!["Content-Type: application/json".to_string()];
    match post_json(PLAYER_URL, body.as_bytes(), &headers, deadline) {
        Err(reason) => Branch::Transport(reason),
        Ok(value) => {
            note_playability(&value, login);
            let formats = formats_of(&value, "formats");
            if let Some(muxed) = pick_muxed(&formats) {
                return Branch::Got(muxed);
            }
            let has_cipher = formats
                .iter()
                .any(|f| f.get("signatureCipher").and_then(Value::as_str).is_some());
            Branch::Refused(if has_cipher {
                "signatureCipher only (not deciphered)".to_string()
            } else {
                format!("no muxed mp4 (progressive formats={})", formats.len())
            })
        }
    }
}

fn player_body(video_id: &str, visitor: &str) -> Vec<u8> {
    let mut client = visionos_client();
    if !visitor.is_empty() {
        client["visitorData"] = Value::String(visitor.to_string());
    }
    json!({
        "context": {
            "client": client,
            "user": { "lockedSafetyMode": false },
            "request": { "useSsl": true },
        },
        "videoId": video_id,
        "contentCheckOk": true,
        "racyCheckOk": true,
    })
    .to_string()
    .into_bytes()
}

fn player_headers(visitor: Option<&str>) -> Vec<String> {
    // No `User-Agent:` here: `plx_net` owns the process's one name and refuses a caller's
    // (a custom one would REPLACE it inside libcurl and desync the app's identity). YouTube's
    // player answers the client identity in the JSON body; the UA is not part of the grant.
    let mut headers = vec!["Content-Type: application/json".to_string()];
    if let Some(visitor) = visitor {
        headers.push(format!("X-Goog-Visitor-Id: {visitor}"));
    }
    headers
}

/// One blocked POST on the platform's libcurl, bounded by what is left of the caller's
/// deadline. `Err` is a short, URL-free reason: transport, `http <code>`, or unparseable.
fn post_json(
    url: &str,
    body: &[u8],
    headers: &[String],
    deadline: Instant,
) -> Result<Value, String> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err("deadline".to_string());
    }
    let total_ms = left.as_millis().min(20_000) as c_long;
    let timeouts = plx_net::net::Timeouts {
        connect_s: 5,
        total_s: 25,
        total_ms,
        low_speed_bps: 0,
        low_speed_s: 0,
    };
    let url = format!("{url}?key={INNERTUBE_KEY}&prettyPrint=false");
    let Some(response) = plx_net::net::request(
        &url,
        headers,
        "POST",
        Some(body),
        timeouts,
        false,
        Some(RESPONSE_BYTES),
        None,
    ) else {
        return Err("transport".to_string());
    };
    if !response.ok() {
        return Err(format!("http {}", response.status));
    }
    serde_json::from_slice(&response.body).map_err(|_| "unparseable".to_string())
}

/// The fallback visitor token: youtube.com's own page carries `"visitorData":"…"`. Only
/// reached when a player answer stops carrying one in `responseContext`.
fn homepage_visitor(deadline: Instant) -> String {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return String::new();
    }
    let timeouts = plx_net::net::Timeouts {
        connect_s: 3,
        total_s: 25,
        total_ms: left.as_millis().min(20_000) as c_long,
        low_speed_bps: 0,
        low_speed_s: 0,
    };
    let headers = vec!["Accept-Language: en-US,en;q=0.9".to_string()];
    let Some(response) = plx_net::net::request(
        "https://www.youtube.com/",
        &headers,
        "GET",
        None,
        timeouts,
        false,
        Some(RESPONSE_BYTES),
        None,
    ) else {
        return String::new();
    };
    if !response.ok() {
        return String::new();
    }
    let text = String::from_utf8_lossy(&response.body);
    let marker = "\"visitorData\":\"";
    let Some(start) = text.find(marker) else {
        return String::new();
    };
    let rest = &text[start + marker.len()..];
    let Some(end) = rest.find('"') else {
        return String::new();
    };
    rest[..end]
        .replace("\\u003d", "=")
        .replace("\\u0026", "&")
}

/// One of the player answer's rendition lists, or an empty slice when the answer carries
/// none. `adaptiveFormats` holds the video-only/audio-only rows DASH pairs are made from;
/// `formats` holds the progressive (muxed) rows — the 360p fallback — and some clients now
/// answer it empty.
fn formats_of(value: &Value, list: &str) -> Vec<Value> {
    value
        .pointer(&format!("/streamingData/{list}"))
        .and_then(Value::as_array)
        .map(|rows| rows.to_vec())
        .unwrap_or_default()
}

fn playability(value: &Value) -> Option<&str> {
    value
        .pointer("/playabilityStatus/status")
        .and_then(Value::as_str)
}

fn note_playability(value: &Value, login: &AtomicBool) {
    if playability(value) == Some("LOGIN_REQUIRED") {
        login.store(true, Ordering::SeqCst);
    }
}

fn duration_ms(value: &Value) -> i64 {
    let secs = value
        .pointer("/videoDetails/lengthSeconds")
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
        })
        .unwrap_or(0);
    secs.saturating_mul(1000)
}

/// The whole DASH answer: the top pair plus the ranked fallbacks behind it.
fn dash_pair(value: &Value, codecs: &[String], max_height: i64) -> Option<DashPair> {
    let formats = formats_of(value, "adaptiveFormats");
    let mut pairs = pick_dash_pairs(&formats, codecs, max_height, duration_ms(value));
    if pairs.is_empty() {
        return None;
    }
    let top = pairs.remove(0);
    Some(DashPair {
        top,
        alternates: pairs,
    })
}

fn codec_of(mime_low: &str) -> Option<&'static str> {
    if mime_low.contains("avc1") {
        Some("h264")
    } else if mime_low.contains("vp9") || mime_low.contains("vp09") {
        Some("vp9")
    } else if mime_low.contains("av01") {
        Some("av1")
    } else {
        None
    }
}

/// YouTube now returns one audio track per auto-dub (German, Spanish, Hindi, …) alongside
/// the original, all with the same itag and bitrate. `audioIsDefault` is exactly the
/// "original" entry, and a track flagged `isAutoDubbed` must never win over an untagged
/// one.
fn audio_score(format: &Value) -> i64 {
    let track = format.get("audioTrack");
    let rank = match track {
        Some(t) if t.get("audioIsDefault").and_then(Value::as_bool) == Some(true) => 3,
        Some(t) if t.get("isAutoDubbed").and_then(Value::as_bool) == Some(true) => 1,
        _ => 2,
    };
    let itag = format.get("itag").and_then(Value::as_i64).unwrap_or(0);
    rank * 1000 + if itag == 140 { 100 } else { 0 }
}

/// YouTube writes range offsets as strings (`"start": "0"` on some answers, numbers on
/// others), so both spellings parse to the same number.
fn int_of(value: Option<&Value>) -> i64 {
    value
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
        })
        .unwrap_or(0)
}

fn range_of(format: &Value) -> Option<((i64, i64), (i64, i64))> {
    let init = format.get("initRange")?;
    let index = format.get("indexRange")?;
    // A URL without its byte ranges cannot be turned into a manifest.
    Some((
        (int_of(init.get("start")), int_of(init.get("end"))),
        (int_of(index.get("start")), int_of(index.get("end"))),
    ))
}

fn https_url(format: &Value) -> Option<&str> {
    let url = format.get("url").and_then(Value::as_str)?;
    (url.starts_with("https://") && url.contains('.')).then_some(url)
}

fn dash_info(video: &Value, audio: &Value, duration_ms: i64) -> Option<DashInfo> {
    let video_url = https_url(video)?;
    let audio_url = https_url(audio)?;
    let (video_init, video_index) = range_of(video)?;
    let (audio_init, audio_index) = range_of(audio)?;
    Some(DashInfo {
        video_url: video_url.to_string(),
        audio_url: audio_url.to_string(),
        video_itag: video.get("itag").and_then(Value::as_i64).unwrap_or(0),
        audio_itag: audio.get("itag").and_then(Value::as_i64).unwrap_or(140),
        width: video.get("width").and_then(Value::as_i64).unwrap_or(0),
        height: video.get("height").and_then(Value::as_i64).unwrap_or(0),
        fps: video.get("fps").and_then(Value::as_i64).unwrap_or(0),
        hdr: video
            .get("qualityLabel")
            .and_then(Value::as_str)
            .is_some_and(|label| label.contains("HDR")),
        video_mime: video
            .get("mimeType")
            .and_then(Value::as_str)
            .unwrap_or("video/mp4")
            .to_string(),
        audio_mime: audio
            .get("mimeType")
            .and_then(Value::as_str)
            .unwrap_or("audio/mp4")
            .to_string(),
        video_bitrate: video.get("bitrate").and_then(Value::as_i64).unwrap_or(0),
        audio_bitrate: audio.get("bitrate").and_then(Value::as_i64).unwrap_or(0),
        video_init,
        video_index,
        audio_init,
        audio_index,
        duration_ms,
    })
}

/// Ranked pairs, best first: height dominates, then HDR over SDR at equal height, then
/// the codec preference in the device table (av1 before vp9 before h264). Deduped to the
/// first track per (codec, height, HDR) — the HDR twins must survive de-dup to be ranked
/// at all — and capped so the shim's walk stays bounded, with one guarantee past the cap:
/// the best pair of every listed codec is present, so the walk always ends at that
/// codec's best rendition before the shim concedes to muxed.
fn pick_dash_pairs(
    formats: &[Value],
    codecs: &[String],
    max_height: i64,
    duration_ms: i64,
) -> Vec<DashInfo> {
    let mut audio: Option<&Value> = None;
    for format in formats {
        let mime = format
            .get("mimeType")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_lowercase();
        // The winner is used for EVERY pair, so it must itself be usable: an audio row with
        // no https URL or no byte ranges would otherwise poison the whole answer.
        if mime.contains("audio/mp4")
            && mime.contains("mp4a")
            && https_url(format).is_some()
            && range_of(format).is_some()
            && audio.is_none_or(|best| audio_score(format) > audio_score(best))
        {
            audio = Some(format);
        }
    }
    let Some(audio) = audio else {
        return Vec::new();
    };

    struct Ranked<'a> {
        format: &'a Value,
        codec: usize,
        height: i64,
        score: i64,
    }
    let mut seen: HashSet<(usize, i64, bool)> = HashSet::new();
    let mut ranked: Vec<Ranked> = Vec::new();
    for format in formats {
        let Some(url) = https_url(format) else {
            continue;
        };
        let mime = format
            .get("mimeType")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_lowercase();
        if !mime.starts_with("video/") || url.is_empty() {
            continue;
        }
        let Some(codec) = codec_of(&mime) else {
            continue;
        };
        let Some(index) = codecs.iter().position(|listed| listed == codec) else {
            continue;
        };
        let height = format.get("height").and_then(Value::as_i64).unwrap_or(0);
        if height == 0 || height > max_height {
            continue;
        }
        let hdr = format
            .get("qualityLabel")
            .and_then(Value::as_str)
            .is_some_and(|label| label.contains("HDR"));
        // The dedupe key is per (codec, height, HDR), so it may only be claimed by a row
        // that can actually become a pair: a range-less duplicate must not hide a ranged
        // twin behind it.
        if range_of(format).is_none() || !seen.insert((index, height, hdr)) {
            continue;
        }
        ranked.push(Ranked {
            format,
            codec: index,
            height,
            score: height * 100 - index as i64 + if hdr { 10 } else { 0 },
        });
    }
    ranked.sort_by(|a, b| b.score.cmp(&a.score));

    let mut pairs: Vec<DashInfo> = Vec::new();
    let mut represented: HashSet<usize> = HashSet::new();
    for entry in &ranked {
        if pairs.len() >= DASH_PAIRS {
            break;
        }
        if entry.height < 720 {
            continue;
        }
        if let Some(info) = dash_info(entry.format, audio, duration_ms) {
            if info.height >= 720 {
                represented.insert(entry.codec);
                pairs.push(info);
            }
        }
    }
    // Best pair per listed codec, even past the cap: with 1440p renditions in the list
    // the top four can crowd h264 out entirely, and a set whose AV1 and VP9 decoders
    // both refuse would then fall to 360p muxed instead of the h264 rendition it can play.
    for (index, _codec) in codecs.iter().enumerate() {
        if represented.contains(&index) {
            continue;
        }
        for entry in &ranked {
            if entry.codec == index && entry.height >= 720 {
                if let Some(info) = dash_info(entry.format, audio, duration_ms) {
                    pairs.push(info);
                    represented.insert(index);
                    break;
                }
            }
        }
    }
    pairs
}

fn pick_muxed(formats: &[Value]) -> Option<Muxed> {
    let mut best: Option<Muxed> = None;
    for format in formats {
        let Some(url) = https_url(format) else {
            continue;
        };
        let mime = format
            .get("mimeType")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_lowercase();
        if !mime.contains("video/mp4") || !mime.contains("avc1") || !mime.contains("mp4a") {
            continue;
        }
        let mut height = format.get("height").and_then(Value::as_i64).unwrap_or(0);
        if height == 0 {
            if let Some(label) = format.get("qualityLabel").and_then(Value::as_str) {
                height = label_height(label).unwrap_or(0);
            }
        }
        let candidate = Muxed {
            url: url.to_string(),
            itag: format.get("itag").and_then(Value::as_i64).unwrap_or(0),
            height,
        };
        if best.as_ref().is_none_or(|current| candidate.height > current.height) {
            best = Some(candidate);
        }
    }
    best
}

/// The `NNNp` rendition height in a label; scans backwards from the `p` so "HD 360p"
/// reads as 360, the way the regex `/(\d+)p/` it replaced did.
fn label_height(label: &str) -> Option<i64> {
    let bytes = label.as_bytes();
    for (index, byte) in bytes.iter().enumerate() {
        if *byte != b'p' || index == 0 {
            continue;
        }
        let mut start = index;
        while start > 0 && bytes[start - 1].is_ascii_digit() {
            start -= 1;
        }
        if start < index {
            if let Ok(height) = label[start..index].parse::<i64>() {
                return Some(height);
            }
        }
    }
    None
}

fn valid_id(youtube_id: &str) -> bool {
    let len = youtube_id.len();
    (6..=64).contains(&len)
        && youtube_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn clean_query(query: &str) -> String {
    let cleaned: String = query
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    cleaned
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(120)
        .collect()
}

/// YouTube's own title search: the age-gate fallback. Some ids are refused to every
/// anonymous client permanently and the metadata sources only name a handful, so a title
/// whose whole list is gated has nothing left to play. A search is the one source that is
/// both anonymous and unbounded. Only the id list crosses the wire: the shim resolves
/// each id through the normal path, so the block map, the cache and the quality scan all
/// apply unchanged.
fn rank_search_hits(value: &Value, query: &str) -> Vec<SearchHit> {
    const FULL: usize = 200;
    let mut found: Vec<(String, String, i64)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    // Array order is the answer's own relevance and is preserved (children are pushed
    // reversed so they pop in order). Object keys are NOT insertion-ordered here —
    // `serde_json` is built without `preserve_order` — so a tie between two hits nested
    // under different keys of one object breaks alphabetically instead of by YouTube's
    // order. Every realistic hit lives in the `contents` arrays, and the score sort is
    // stable, so this only moves exact-score ties.
    let mut stack: Vec<&Value> = vec![value];
    while let Some(node) = stack.pop() {
        if found.len() >= FULL {
            break;
        }
        match node {
            Value::Array(rows) => {
                for row in rows.iter().rev() {
                    stack.push(row);
                }
            }
            Value::Object(fields) => {
                let id = fields.get("videoId").and_then(Value::as_str);
                let title = title_of(node);
                // Only a video RENDERER carries a title beside its id. A bare
                // `watchEndpoint.videoId` (a playlist's first item, a channel's featured
                // video) has none; taking it would rank it above real hits and, via
                // `seen`, could hide the same id's titled copy later in the answer.
                if let (Some(id), Some(title)) = (id, title) {
                    if is_video_id(id) && seen.insert(id.to_string()) {
                        let score = search_score(&title, query);
                        found.push((id.to_string(), title, score));
                    }
                }
                for (key, child) in fields.iter().rev() {
                    if key != "videoId" {
                        stack.push(child);
                    }
                }
            }
            _ => {}
        }
    }
    // Stable sort: equal scores keep the collection order above (array order is YouTube's,
    // object-key order is alphabetical — see the walk).
    found.sort_by(|a, b| b.2.cmp(&a.2));
    // One id per TITLE. A popular trailer appears many times as reuploads with the same
    // title, and handing those to different tiles plays one video on every chip.
    let mut titles: HashSet<String> = HashSet::new();
    let mut hits = Vec::new();
    for (id, title, _) in found {
        if hits.len() >= SEARCH_HITS {
            break;
        }
        let key = title_key(&title);
        if !key.is_empty() && !titles.insert(key) {
            continue;
        }
        hits.push(SearchHit {
            youtube_id: id,
            title,
        });
    }
    hits
}

fn title_of(node: &Value) -> Option<String> {
    let title = node.get("title")?;
    if let Some(text) = title.get("simpleText").and_then(Value::as_str) {
        if !text.is_empty() {
            return Some(text.to_string());
        }
    }
    let runs = title.get("runs")?.as_array()?;
    let mut text = String::new();
    for run in runs {
        if let Some(part) = run.get("text").and_then(Value::as_str) {
            text.push_str(part);
        }
    }
    (!text.is_empty()).then_some(text)
}

fn is_video_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn title_key(title: &str) -> String {
    let mut key = String::with_capacity(title.len());
    for c in title.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            key.push(c);
        } else {
            key.push(' ');
        }
    }
    key.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn has_word(text: &str, word: &str) -> bool {
    let bytes = text.as_bytes();
    let mut from = 0;
    while let Some(found) = text[from..].find(word) {
        let start = from + found;
        let end = start + word.len();
        // `_` is a word character, as it is to the regex this replaced.
        let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
        let before = start == 0 || !word(bytes[start - 1]);
        let after = end >= bytes.len() || !word(bytes[end]);
        if before && after {
            return true;
        }
        from = end.max(start + 1);
    }
    false
}

fn any_contains(text: &str, words: &[&str]) -> bool {
    words.iter().any(|word| text.contains(word))
}

/// Ranking is by TIER first, then quality:
///   named + trailer  >  named  >  trailer  >  neutral  >  noise
/// Naming the film must outrank "is a trailer", because a documentary ABOUT the film
/// ("You Don't Nomi OFFICIAL TRAILER" for Showgirls) is a trailer that is not the film's.
fn search_score(title: &str, query: &str) -> i64 {
    let text = title.to_lowercase();
    let lowered = query.to_lowercase();
    let words: Vec<&str> = lowered
        .split_whitespace()
        .filter(|word| {
            word.len() >= 3
                && !is_year(word)
                && !matches!(*word, "trailer" | "teaser" | "the" | "and" | "official" | "movie")
        })
        .collect();
    let named = words.iter().filter(|word| text.contains(*word)).count();
    let mut score = 0;
    if named > 0 {
        score += 4000 + (named as i64 * 15).min(30);
    }
    if any_contains(
        &text,
        &[
            "trailer",
            "teaser",
            "bande-annonce",
            "bande annonce",
            "tráiler",
            "trailer oficial",
            "official trailer",
        ],
    ) {
        score += 1000;
    }
    // One point, not two hundred: "Official/HD/4K" only breaks a tie between two hits of
    // the same tier, it never promotes a hit past a better-named one.
    if text.contains("official")
        || has_word(&text, "hd")
        || has_word(&text, "4k")
        || has_word(&text, "2160p")
        || has_word(&text, "2160")
        || has_word(&text, "1080p")
        || has_word(&text, "1080")
        || text.contains("remaster")
        || text.contains("restauré")
        || text.contains("restaure")
        || text.contains("restaured")
        || text.contains("restauration")
        || text.contains("restored")
    {
        score += 1;
    }
    // Noise loses to everything, including a neutral hit: "Official Trailer | Reaction" is
    // a reaction, and a music video is not a trailer at all.
    if is_noise(&text) {
        score -= 5000;
    }
    score
}

/// `/why .* is/`: "why", a space, then " is" later — so "This Is Why…" (a real
/// documentary title, wrong order) and "Why Is…" (no word between the spaces) both stay
/// neutral, and the substring inside "whydah" cannot match either.
fn has_why_is(text: &str) -> bool {
    let Some(why) = text.find("why ") else {
        return false;
    };
    text[why + "why ".len()..].contains(" is")
}

fn is_year(word: &str) -> bool {
    word.len() == 4 && word.bytes().all(|b| b.is_ascii_digit())
}

fn is_noise(text: &str) -> bool {
    any_contains(
        text,
        &[
            "music video",
            "visualizer",
            "lyrics",
            "lyric video",
            "soundtrack",
            "remix",
            "reaction",
            "recap",
            "behind the scenes",
            "interview",
            "commentary",
            "explained",
            "breakdown",
            "analysis",
            "podcast",
            "best movie",
        ],
    ) || has_word(text, "song")
        || has_word(text, "ost")
        || has_word(text, "review")
        || has_word(text, "scene")
        || has_word(text, "edit")
        || has_why_is(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video(
        url: &str,
        itag: i64,
        height: i64,
        mime: &str,
        label: &str,
        bitrate: i64,
    ) -> Value {
        json!({
            "url": url,
            "itag": itag,
            "width": height * 16 / 9,
            "height": height,
            "fps": 24,
            "mimeType": mime,
            "qualityLabel": label,
            "bitrate": bitrate,
            "initRange": { "start": "0", "end": "100" },
            "indexRange": { "start": "101", "end": "200" },
        })
    }

    fn audio(itag: i64, default: bool) -> Value {
        let mut value = json!({
            "url": "https://example.com/a",
            "itag": itag,
            "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
            "bitrate": 128000,
            "initRange": { "start": "0", "end": "60" },
            "indexRange": { "start": "61", "end": "120" },
        });
        if default {
            value["audioTrack"] = json!({ "audioIsDefault": true });
        }
        value
    }

    fn codecs() -> Vec<String> {
        vec!["av1".into(), "vp9".into(), "h264".into()]
    }

    #[test]
    fn height_dominates_then_hdr_then_codec_order() {
        let formats = vec![
            video("https://example.com/vp9-1080", 248, 1080, "video/webm; codecs=\"vp9\"", "1080p", 4_000_000),
            video("https://example.com/av1-2160", 401, 2160, "video/mp4; codecs=\"av01.0.13M.08\"", "2160p", 14_000_000),
            video("https://example.com/vp9-2160-sdr", 313, 2160, "video/webm; codecs=\"vp9\"", "2160p", 15_000_000),
            video("https://example.com/vp9-2160-hdr", 337, 2160, "video/webm; codecs=\"vp9\"", "2160p HDR", 22_000_000),
            audio(140, true),
        ];
        let pairs = pick_dash_pairs(&formats, &codecs(), 2160, 145_000);
        assert_eq!(pairs.len(), 4, "one pair per codec and height, capped");
        assert_eq!(pairs[0].video_itag, 337, "2160p HDR VP9 outranks 2160p SDR VP9");
        assert_eq!(pairs[0].hdr, true);
        assert_eq!(pairs[1].video_itag, 401, "equal height: av1 before vp9");
        assert_eq!(pairs[2].video_itag, 313, "SDR copy of the same rendition survives de-dup");
        assert_eq!(pairs[3].video_itag, 248, "1080p points still rank behind 2160p");
        assert!(pairs.iter().all(|pair| pair.height >= 720));
        assert_eq!(pairs[0].duration_ms, 145_000);
        assert_eq!(pairs[0].audio_itag, 140);
    }

    #[test]
    fn a_codec_the_device_lacks_is_never_returned() {
        let formats = vec![
            video("https://example.com/av1", 401, 2160, "video/mp4; codecs=\"av01.0.13M.08\"", "2160p", 1),
            video("https://example.com/h264", 137, 1080, "video/mp4; codecs=\"avc1.640028\"", "1080p", 1),
            audio(140, true),
        ];
        let pairs = pick_dash_pairs(&formats, &["h264".to_string()], 1080, 0);
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].video_itag, 137);
    }

    #[test]
    fn a_pair_above_the_decoder_row_is_dropped() {
        let formats = vec![
            video("https://example.com/2160", 313, 2160, "video/webm; codecs=\"vp9\"", "2160p", 1),
            video("https://example.com/1080", 248, 1080, "video/webm; codecs=\"vp9\"", "1080p", 1),
            audio(140, true),
        ];
        let pairs = pick_dash_pairs(&formats, &["vp9".to_string()], 1080, 0);
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].height, 1080);
    }

    #[test]
    fn the_best_pair_per_listed_codec_survives_the_cap() {
        // Four tall VP9 renditions would crowd h264 out of a naive top-4.
        let formats = vec![
            video("https://example.com/a", 337, 2160, "video/webm; codecs=\"vp9\"", "2160p HDR", 4),
            video("https://example.com/b", 313, 2160, "video/webm; codecs=\"vp9\"", "2160p", 3),
            video("https://example.com/c", 311, 1440, "video/webm; codecs=\"vp9\"", "1440p", 2),
            video("https://example.com/d", 248, 1080, "video/webm; codecs=\"vp9\"", "1080p", 1),
            video("https://example.com/e", 137, 1080, "video/mp4; codecs=\"avc1.640028\"", "1080p", 1),
            audio(140, true),
        ];
        let pairs = pick_dash_pairs(&formats, &["av1".into(), "vp9".into(), "h264".into()], 2160, 0);
        assert!(pairs.len() > DASH_PAIRS, "one codec's best pair is appended past the cap");
        assert!(
            pairs.iter().any(|pair| pair.video_itag == 137),
            "the h264 rendition the set can play must be offered"
        );
    }

    #[test]
    fn original_audio_beats_auto_dubs_and_untagged() {
        let formats = vec![
            video("https://example.com/v", 137, 1080, "video/mp4; codecs=\"avc1\"", "1080p", 1),
            {
                let mut dubbed = audio(140, false);
                dubbed["url"] = json!("https://example.com/dubbed");
                dubbed["audioTrack"] = json!({ "isAutoDubbed": true });
                dubbed
            },
            {
                let mut untagged = audio(139, false);
                untagged["url"] = json!("https://example.com/untagged");
                untagged
            },
            {
                let mut original = audio(140, true);
                original["url"] = json!("https://example.com/original");
                original
            },
        ];
        let pairs = pick_dash_pairs(&formats, &["h264".to_string()], 1080, 0);
        assert_eq!(pairs.len(), 1);
        assert_eq!(
            pairs[0].audio_url, "https://example.com/original",
            "the default track must win over untagged and dubbed rows"
        );
    }

    #[test]
    fn an_unusable_audio_row_cannot_poison_the_pairs() {
        // The selected audio feeds every pair; an http:// or range-less default row must
        // not win, or the whole answer becomes unplayable.
        let mut insecure = audio(140, true);
        insecure["url"] = json!("http://example.com/insecure");
        let mut rangeless = audio(140, false);
        rangeless.as_object_mut().unwrap().remove("indexRange");
        let formats = vec![
            video("https://example.com/v", 137, 1080, "video/mp4; codecs=\"avc1\"", "1080p", 1),
            insecure,
            rangeless,
            audio(139, false),
        ];
        let pairs = pick_dash_pairs(&formats, &["h264".to_string()], 1080, 0);
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].audio_itag, 139);
    }

    #[test]
    fn a_rangeless_duplicate_cannot_hide_its_ranged_twin() {
        let mut broken = video("https://example.com/broken", 137, 1080, "video/mp4; codecs=\"avc1\"", "1080p", 1);
        broken.as_object_mut().unwrap().remove("indexRange");
        let formats = vec![
            broken,
            video("https://example.com/good", 137, 1080, "video/mp4; codecs=\"avc1\"", "1080p", 1),
            audio(140, true),
        ];
        let pairs = pick_dash_pairs(&formats, &["h264".to_string()], 1080, 0);
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].video_url, "https://example.com/good");
    }

    #[test]
    fn a_format_without_byte_ranges_cannot_become_a_manifest() {
        let mut broken = video("https://example.com/v", 137, 1080, "video/mp4; codecs=\"avc1\"", "1080p", 1);
        broken.as_object_mut().unwrap().remove("initRange");
        let formats = vec![broken, audio(140, true)];
        assert!(pick_dash_pairs(&formats, &["h264".to_string()], 1080, 0).is_empty());
    }

    #[test]
    fn muxed_requires_mp4_avc1_and_aac_over_https() {
        let formats = vec![
            json!({ "url": "https://example.com/webm", "itag": 43, "height": 360, "mimeType": "video/webm" }),
            json!({ "url": "http://example.com/insecure", "itag": 18, "height": 360, "mimeType": "video/mp4; codecs=\"avc1.42001E, mp4a.40.2\"" }),
            json!({ "url": "https://example.com/m", "itag": 18, "height": 360, "mimeType": "video/mp4; codecs=\"avc1.42001E, mp4a.40.2\"" }),
        ];
        let muxed = pick_muxed(&formats).expect("the https muxed row");
        assert_eq!(muxed.itag, 18);
        assert_eq!(muxed.height, 360);
        assert_eq!(muxed.url, "https://example.com/m");
        assert!(pick_muxed(&formats[..2]).is_none(), "no other row is a muxed mp4");
    }

    #[test]
    fn a_new_resolver_starts_at_h264_and_1080() {
        let resolver = InnertubeResolver::new();
        assert_eq!(resolver.max_height(), 1080);
        assert_eq!(resolver.codecs, vec!["h264".to_string()]);
    }

    #[test]
    fn the_gate_keeps_a_300ms_start_gap() {
        drop(InnertubeResolver::gate_turn());
        let started = Instant::now();
        drop(InnertubeResolver::gate_turn());
        assert!(
            started.elapsed() >= Duration::from_millis(280),
            "the second start came {:?} after the first",
            started.elapsed()
        );
    }

    #[test]
    fn search_prefers_a_named_trailer_over_noise_and_tangents() {
        let query = "Showgirls 1995";
        let film = search_score("Showgirls (1995) Official Trailer - HD", query);
        let documentary = search_score("You Don't Nomi OFFICIAL TRAILER", query);
        let music = search_score("Showgirls - Music Video", query);
        let neutral = search_score("Showgirls 1995 Full Movie", query);
        assert!(film > documentary, "naming the film outranks merely being a trailer");
        assert!(film > neutral);
        assert!(neutral > music, "noise loses to everything");
        assert!(documentary > music);
    }

    #[test]
    fn search_ranks_by_tier_then_caps_and_dedupes_titles() {
        let value = json!({
            "contents": [
                { "videoRenderer": { "videoId": "AAAAAAAAAAA", "title": { "runs": [
                    { "text": "Showgirls (1995) Official Trailer" } ] } } },
                { "videoRenderer": { "videoId": "BBBBBBBBBBB", "title": { "simpleText": "Showgirls (1995) Official Trailer" } } },
                { "videoRenderer": { "videoId": "CCCCCCCCCCC", "title": { "simpleText": "Showgirls Music Video" } } },
                { "videoRenderer": { "videoId": "DDDDDDDDDDD", "title": { "simpleText": "Unrelated Thing" } } },
            ]
        });
        let hits = rank_search_hits(&value, "Showgirls 1995");
        assert_eq!(hits.len(), 3, "the duplicate title is collapsed to one id");
        assert_eq!(hits[0].youtube_id, "AAAAAAAAAAA");
        assert_eq!(hits[0].title, "Showgirls (1995) Official Trailer");
        assert_eq!(hits[2].youtube_id, "CCCCCCCCCCC", "the music video is last");
    }

    #[test]
    fn a_bare_watch_endpoint_id_is_not_a_search_hit() {
        let value = json!({
            "contents": [
                { "playlistRenderer": { "videoId": "AAAAAAAAAAA", "watchEndpoint": { "videoId": "BBBBBBBBBBB" } } },
                { "videoRenderer": { "videoId": "CCCCCCCCCCC", "title": { "simpleText": "Real Trailer" } } },
            ]
        });
        let hits = rank_search_hits(&value, "Real");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].youtube_id, "CCCCCCCCCCC");
    }

    #[test]
    fn an_empty_simple_text_falls_through_to_runs() {
        let value = json!({
            "contents": [
                { "videoRenderer": { "videoId": "AAAAAAAAAAA", "title": {
                    "simpleText": "",
                    "runs": [{ "text": "Showgirls (1995) Official Trailer" }] } } },
            ]
        });
        let hits = rank_search_hits(&value, "Showgirls 1995");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "Showgirls (1995) Official Trailer");
    }

    #[test]
    fn word_boundaries_treat_underscore_as_a_word_character() {
        assert!(!has_word("my_hd_rip", "hd"), "the regex this replaced saw one word");
        assert!(has_word("my hd rip", "hd"));
        assert!(!has_word("hdx", "hd"));
    }

    #[test]
    fn a_why_is_title_is_noise_only_in_order() {
        // `is_noise` receives the lowered text, as `search_score` passes it.
        assert!(is_noise("why the sequel is bad"), "why…is in order is the noise form");
        assert!(!is_noise("this is why we fight"), "the reverse order is a real title");
        assert!(!is_noise("why is this movie so bad"), "a word must sit between the spaces");
        assert!(!is_noise("whydah is a documentary"), "the substring inside a word is not `why`");
    }

    #[test]
    fn a_muxed_label_height_is_read_from_its_digits() {
        assert_eq!(label_height("HD 360p"), Some(360));
        assert_eq!(label_height("1080p60"), Some(1080));
        assert_eq!(label_height("4K"), None);
    }

    #[test]
    fn ids_and_queries_are_validated() {
        assert!(valid_id("dQw4w9WgXcQ"));
        assert!(!valid_id(""));
        assert!(!valid_id("has spaces"));
        assert!(!valid_id("short"));
        assert_eq!(clean_query("  a\u{0}b \n c "), "a b c");
    }

    #[test]
    fn an_age_gate_is_remembered_and_expires() {
        let resolver = InnertubeResolver::new();
        assert!(!resolver.blocked("BBBBBBBBBBB"));
        resolver.block("BBBBBBBBBBB");
        assert!(resolver.blocked("BBBBBBBBBBB"));
        assert!(!resolver.blocked("CCCCCCCCCCC"));
        {
            let mut map = resolver.blocked.lock().unwrap();
            let at = map.get_mut("BBBBBBBBBBB").expect("blocked id");
            *at = Instant::now() - BLOCK_TTL - Duration::from_secs(1);
        }
        assert!(!resolver.blocked("BBBBBBBBBBB"), "the block expires with its TTL");
    }

    fn pair_with(itag: i64, url: &str, height: i64) -> DashPair {
        let formats = vec![
            video(url, itag, height, "video/mp4; codecs=\"avc1\"", "1080p", 1),
            audio(140, true),
        ];
        dash_pair(
            &json!({
                "streamingData": { "adaptiveFormats": formats },
                "videoDetails": { "lengthSeconds": "10" },
            }),
            &["h264".to_string()],
            1080,
        )
        .expect("a pair")
    }


    #[test]
    fn finish_is_transient_when_every_branch_failed_transport() {
        let resolver = InnertubeResolver::new();
        let login = AtomicBool::new(false);
        let outcome = resolver.finish(
            "AAAAAAAAAAA",
            Branch::Transport("t1".into()),
            Branch::Transport("t2".into()),
            Branch::Transport("t3".into()),
            &login,
        );
        assert_eq!(outcome, ResolveOutcome::Transient, "a blip is never cached");
        assert!(!resolver.blocked("AAAAAAAAAAA"));
    }

    #[test]
    fn finish_is_refused_when_any_branch_parsed_a_refusal() {
        let resolver = InnertubeResolver::new();
        let login = AtomicBool::new(false);
        let outcome = resolver.finish(
            "AAAAAAAAAAA",
            Branch::Refused("no dash pair".into()),
            Branch::Transport("deadline".into()),
            Branch::Transport("deadline".into()),
            &login,
        );
        assert_eq!(outcome, ResolveOutcome::Refused);
        assert!(!resolver.blocked("AAAAAAAAAAA"), "a plain refusal is not an age gate");
    }

    #[test]
    fn finish_prefers_a_playable_muxed_row_over_the_age_gate() {
        let resolver = InnertubeResolver::new();
        let login = AtomicBool::new(true);
        let muxed = Muxed {
            url: "https://example.com/m".into(),
            itag: 18,
            height: 360,
        };
        let outcome = resolver.finish(
            "AAAAAAAAAAA",
            Branch::Refused("login_required".into()),
            Branch::Transport("deadline".into()),
            Branch::Got(muxed),
            &login,
        );
        assert!(matches!(outcome, ResolveOutcome::Resolved(_)));
        assert!(!resolver.blocked("AAAAAAAAAAA"));
    }

    #[test]
    fn finish_blocks_an_age_gated_id_with_nothing_playable() {
        let resolver = InnertubeResolver::new();
        let login = AtomicBool::new(true);
        let outcome = resolver.finish(
            "AAAAAAAAAAA",
            Branch::Refused("login_required".into()),
            Branch::Transport("deadline".into()),
            Branch::Transport("deadline".into()),
            &login,
        );
        assert_eq!(outcome, ResolveOutcome::Refused);
        assert!(resolver.blocked("AAAAAAAAAAA"), "the id is skipped for 6 h");
    }

    #[test]
    fn finish_prefers_visionos_over_ios() {
        let resolver = InnertubeResolver::new();
        let login = AtomicBool::new(false);
        let vision = pair_with(137, "https://example.com/visionos", 1080);
        let ios = pair_with(136, "https://example.com/ios", 720);
        let vision_itag = vision.top.video_itag;
        let outcome = resolver.finish(
            "AAAAAAAAAAA",
            Branch::Got(vision),
            Branch::Got(ios),
            Branch::Transport("deadline".into()),
            &login,
        );
        match outcome {
            ResolveOutcome::Resolved(resolved) => {
                assert_eq!(resolved.itag, vision_itag);
                assert!(resolved.is_dash);
            }
            other => panic!("expected a resolved pair, got {other:?}"),
        }
    }

    /// Manual host smoke against the real endpoint:
    /// `cargo test -p plx_pmsshim --lib live_innertube_smoke -- --ignored --nocapture`.
    /// Ignored by default — it needs network — so the suite stays offline; run it after a
    /// payload or ranking change to prove the visitor mint, the client identity and the
    /// rendition list still match YouTube's answer.
    #[test]
    #[ignore]
    fn live_innertube_smoke() {
        assert!(plx_net::net::global_init(), "libcurl must bind on this host");
        let resolver = InnertubeResolver::new().with_device_limits();
        let outcome = resolver.resolve("dQw4w9WgXcQ");
        eprintln!(
            "live resolve: height={:?}",
            match &outcome {
                ResolveOutcome::Resolved(resolved) => Some((resolved.itag, resolved.height)),
                _ => None,
            }
        );
        match outcome {
            ResolveOutcome::Resolved(resolved) => {
                assert!(resolved.url.starts_with("https://"));
                assert!(resolved.height >= 144);
            }
            other => panic!("live resolve failed: {other:?}"),
        }
    }

    #[test]
    fn login_required_is_read_from_playability_status() {
        let login = AtomicBool::new(false);
        note_playability(&json!({ "playabilityStatus": { "status": "LOGIN_REQUIRED" } }), &login);
        assert!(login.load(Ordering::SeqCst));
        let ok = AtomicBool::new(false);
        note_playability(&json!({ "playabilityStatus": { "status": "OK" } }), &ok);
        assert!(!ok.load(Ordering::SeqCst));
    }
}
