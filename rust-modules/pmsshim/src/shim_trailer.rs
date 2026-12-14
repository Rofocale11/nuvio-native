//! YouTube trailer resolution through the in-process innertube resolver
//! ([`InnertubeResolver`], `shim_trailer/innertube.rs`).
//!
//! The shim owns the HTTP dialect; this module owns only the decipher seam:
//! `youtubeId` → a candidate DASH pair (or the muxed MP4 fallback). It never
//! probes and never serves a `Media`/`Part` — `shim_pms` probes the candidate
//! with `ProbeCache` and only then builds the clip row. Resolution is deferred
//! to the player's first Part request (`shim_pms::trailer_shelf_rows` answers
//! the detail shelf without a network call; the first tile is warmed in the
//! background), and a `login_required` answer —
//! YouTube's anonymous age gate, which no client identity can pass — marks the
//! id blocked so the shim walks the title's next trailer (`PLAYBACK.md`). The
//! trailer autoplay (commit → `PreviewStart`, reveal → admit) and one-shot full trailer
//! therefore keep the preview's direct-play-only contract (`plan.rs`,
//! `preview.rs`): no transcode, no timeline, `TRAILER_CONTEXT` still omits
//! `continuous`.
//!
//! The DASH pair's bytes come straight from the signed googlevideo URLs; there
//! is no proxy hop and no UA override. The MPD's BaseURLs are those URLs and the
//! shared HTTPS Range transport fetches their byte ranges; the manifest needs no
//! rewriting. The direct googlevideo path is the only one: `publish_trailer`
//! passes no BaseURL overrides.
//!
//! Design notes (docs/nuvio/ARCHITECTURE.md trailer rule):
//! - Dependency-injected as `TrailerResolver` so tests use a fake and never
//!   touch the network. Production resolves through [`InnertubeResolver`]: the
//!   player POST runs on the platform's own libcurl through `plx_net`, so the
//!   mint carries this television's TLS fingerprint (the grants key on it) and
//!   there is no child process to spawn, prime or respawn. The visitor token is
//!   minted at boot ([`TrailerResolver::prime`]) on a background thread, so no
//!   click pays the probe; a resolve under the process-wide decipher gate is one
//!   POST, and the gate's pacing keeps browsing bursts from throttling the IP.
//!   A transport failure is `Transient`, never a negative cache entry: only a
//!   parsed protocol refusal is cached, so the retry click after a blip resolves
//!   instead of reading it back for 60 s (issue #5).
//! - `TrailerCache` holds at most 256 entries: positive answers 30 min
//!   (signed URLs expire in hours, like `ProbeCache`'s 30-min host+path TTL;
//!   a publish walk that fails entirely on open errors evicts its entry
//!   early — see [`ProbeGate::OpenFailed`]),
//!   protocol-refusal negative answers 60 s (a blip must not freeze a
//!   trailer for half an hour). `resolve_cached` wraps the resolver with
//!   `Flight` single-flight, the same loop `meta()` uses for addon fetches.
//! - A parsed refusal is `Refused` (cached); a transport failure, a timeout or
//!   an unparseable answer is `Transient` (uncached). Either way the caller sees
//!   `None` for this attempt — never an error string with a URL body — and
//!   degrades to thumbnail-only or the next candidate. The URL itself is never
//!   logged.

use crate::rating_key::RatingKey;
use std::collections::HashMap;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

mod innertube;
pub use innertube::InnertubeResolver;

/// A deciphered candidate. The shim re-validates it with `ProbeCache`
/// (`container == "mp4"`, `h264` + decodable `aac`) before serving; a
/// candidate that fails the probe is discarded, never served as a guess.
/// Muxed candidates carry `url`; DASH candidates carry `dash`.
#[derive(Clone, Debug, PartialEq)]
pub struct TrailerResolved {
    pub url: String,
    pub itag: i64,
    pub height: i64,
    pub is_dash: bool,
    pub dash: Option<DashInfo>,
    /// Ranked DASH fallbacks after `dash` — the resolver's next pairs, best
    /// first (height, then codec preference). `publish_trailer` walks them
    /// when the top pair fails its probe/tail gate, so a codec-specific
    /// refusal (av1 → vp9 → h264) demotes rendition instead of the row.
    pub dash_alternates: Vec<DashInfo>,
    /// The 360p muxed fallback, present alongside a DASH pair. The shim
    /// serves the muxed row when the DASH video-track probe refuses (e.g. a
    /// 403 on the video-only URL), so the shelf never empties.
    pub muxed_url: Option<String>,
    pub muxed_itag: i64,
    pub muxed_height: i64,
}

/// A DASH adaptive pair (video-only + audio-only) the resolver returns
/// when a ≥720p plain-url pair exists. The shim synthesizes a static MPD from
/// it; probe validates the video track, audio is trusted from the AAC pick.
#[derive(Clone, Debug, PartialEq)]
pub struct DashInfo {
    pub video_url: String,
    pub audio_url: String,
    pub video_itag: i64,
    pub audio_itag: i64,
    pub width: i64,
    pub height: i64,
    pub fps: i64,
    /// The resolver's HDR verdict for the video track (its `qualityLabel`
    /// carried "HDR"; absent = SDR). Ranking only — equal-height pairs
    /// prefer HDR inside the resolver and across candidates in `best_row`;
    /// playback HDR itself is proven by the stream's own colour metadata
    /// at decision time, as before.
    pub hdr: bool,
    pub video_mime: String,
    pub audio_mime: String,
    pub video_bitrate: i64,
    pub audio_bitrate: i64,
    pub video_init: (i64, i64),
    pub video_index: (i64, i64),
    pub audio_init: (i64, i64),
    pub audio_index: (i64, i64),
    pub duration_ms: i64,
}

/// One trailer the shim can offer: the YouTube id and the name TMDB/Cinemeta
/// gave it ("Official Trailer", "Teaser 2", …).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TrailerCandidate {
    pub(crate) youtube_id: String,
    pub(crate) title: String,
}

/// One hit of a title search: the id to resolve and the upload's own title,
/// which the substituted row is named with. Two chips that end up on the same
/// upload then read as the same trailer instead of as two mysteries.
#[derive(Clone, Debug, PartialEq)]
pub struct SearchHit {
    pub youtube_id: String,
    pub title: String,
}

/// All trailer state the shim publishes and resolves through, grouped so the
/// `Shim` no longer carries ten trailer fields inline. The methods that build
/// and publish clip rows live here too (see the `impl TrailerState` below):
/// they need only this state plus the beside-state [`TrailerDeps`] (the
/// shim's probe cache and worker count), with the candidate list passed in
/// by the caller, because choosing candidates still needs the shim's
/// keys/enrich/meta. Per-field rationale that used
/// to live on the `Shim` fields is condensed here:
///
/// - `reach`: byte-offset reach installed at boot (absent on the host bin);
///   proves a DASH pair can be fetched to its END before publishing.
/// - `reach_verdicts`: short-lived tail-reach verdicts so the detail publish
///   and the player's Part request don't each repeat four googlevideo trips.
/// - `parts`: `part_id -> resolved CDN URL` for muxed fallbacks; DASH parts
///   live in `dash` instead and `part()` checks that map first.
/// - `rows`: published clip rows, reused by the decision read while either
///   Part map still holds the clip.
/// - `tmdb_candidates`: TMDB-derived candidates by `(type, id)` with the
///   `TrailerCache` TTL split (30 min hit / 60 s empty, 256 entries).
/// - `warm`: parents whose first trailer a background thread is resolving
///   (production only; tests resolve inline through the fake).
pub(crate) struct TrailerState {
    pub(crate) reach: Mutex<Option<crate::shim_probe::Reacher>>,
    pub(crate) reach_verdicts: Mutex<HashMap<(String, String), (Instant, bool)>>,
    pub(crate) parts: Mutex<HashMap<i64, String>>,
    pub(crate) rows: Mutex<HashMap<RatingKey, serde_json::Value>>,
    pub(crate) tmdb_candidates: Mutex<HashMap<(String, String), (Instant, Vec<TrailerCandidate>)>>,
    pub(crate) dash: Mutex<HashMap<i64, String>>,
    /// `youtubeId -> resolved candidate` (the `TrailerCache` TTL split).
    pub(crate) cache: TrailerCache,
    /// `query -> (asked at, ids)` for the age-gate fallback's YouTube search
    /// ([`TrailerResolver::search`]), capped at [`SEARCH_ENTRIES`] and reused
    /// for [`SEARCH_TTL`].
    pub(crate) searches: Mutex<HashMap<String, (Instant, Vec<SearchHit>)>>,
    /// `(parent, tile) -> youtube id` for the searched copy a refused tile was
    /// given, so a re-press replays the same video.
    pub(crate) substitutes: Mutex<HashMap<(RatingKey, usize), (Instant, String)>>,
    /// `(parent, tile) -> youtube id` that tile's published row plays, whichever
    /// path built it. `row_at` reads it to notice that a pressed chip is the very
    /// video another chip already shows — the Showgirls duplicate, where the
    /// autoplay tile had published the tallest candidate and chip 1 WAS that
    /// candidate.
    pub(crate) played: Mutex<HashMap<(RatingKey, usize), (Instant, String)>>,
    /// `parent -> every id this title has played as a substitution`, oldest
    /// first. Excluded from later picks, and append-only: the autoplay tile can
    /// publish twice in a race (the background warm and the player's first Part
    /// request both scan), and keeping only the last value handed that same copy
    /// back to the sibling tile — the Irreversible "both chips, one video" report.
    pub(crate) claimed: Mutex<HashMap<RatingKey, (Instant, Vec<String>)>>,
    /// Single-flight gate for the same resolve, so concurrent detail reads
    /// start one resolve, not two.
    pub(crate) flight: crate::shim_flight::Flight,
    /// One publish walk per (parent, tile). The detail warm, the shelf read and the
    /// player's first Part request all ask for the same tile; without this every one of
    /// them ran its own probe + tail reach, and the contention is what made a healthy
    /// pair's 3 s tail check time out and demote (measured 2026-12-14: five identical
    /// walks for one trailer, four of them replaying the cached head verdict).
    pub(crate) publish_flight: crate::shim_flight::Flight,
    #[cfg(not(test))]
    pub(crate) warm: Mutex<std::collections::HashSet<RatingKey>>,
    /// The decipher seam. Production is the in-process innertube resolver; tests swap in a fake.
    pub(crate) resolver: Box<dyn TrailerResolver>,
    /// Boot prime already kicked off (once per process); see
    /// `Shim::prime_trailer_decipher`.
    pub(crate) prime_started: std::sync::atomic::AtomicBool,
    /// Test seam for the live TMDB-videos fallback `fetch_tmdb_videos` on
    /// the `Shim` reads: replaces the real `movie/tv_details_with` fetch and
    /// returns `Some(videos)` for a settled answer (`videos` itself `None`
    /// = details carried no videos block) or `None` for "no settled answer"
    /// (no key / failed call), exactly the production distinction the cache
    /// is allowed to store.
    #[cfg(test)]
    pub(crate) trailer_tmdb_fetch: Mutex<
        Option<
            Arc<
                dyn Fn(&str, &str, RatingKey, bool)
                    -> Option<Option<plx_stremio::addons_tmdb::TmdbVideos>>
                    + Send
                    + Sync,
            >,
        >,
    >,
    /// `prefetch_trailer` calls in tests, as the candidate count passed in
    /// — proves the shelf result is handed through instead of re-asked.
    /// Production spawns the warm thread.
    #[cfg(test)]
    pub(crate) trailer_prefetch_lens: Mutex<Vec<usize>>,
    /// Clip rows built by `build_trailer_row` in tests: the publish counter
    /// the publish-once decision test pins.
    #[cfg(test)]
    pub(crate) trailer_publish_count: std::sync::atomic::AtomicUsize,
}

/// Beside-own-state dependencies the trailer publish path needs from the
/// `Shim`: the probe cache that vets a resolved candidate before it is
/// published, and the worker count its detached reach threads hold a guard
/// on. `workers` is `&Arc<WorkerCount>` (not `&WorkerCount`) because
/// `WorkerGuard::new` takes `&Arc<WorkerCount>` — the guard it hands to a
/// reach thread owns a clone of that `Arc`.
pub(crate) struct TrailerDeps<'a> {
    pub probes: &'a crate::shim_probe::ProbeCache,
    pub workers: &'a Arc<crate::shim_store::WorkerCount>,
}

/// How slow a DASH pair's HEAD probe may be before the publish walk demotes it as a crawling
/// edge instead of publishing it. A healthy bounded head probe on the set (redirect hops, TLS,
/// init segment, 16 KiB window) lands well under a second; the Shawshank AV1 pair that then
/// held 75 s mid-playback measured multiple seconds even bounded. Demoting a merely-cold pair
/// costs one rendition of quality; publishing a crawling one costs the whole trailer.
const TRAILER_PROBE_SLOW_MS: u64 = 3_000;

/// Total wall budget for one candidate's publish walk (probe+tail per pair, in rank
/// order). Per-pair probes are bounded (head 10 s absolute, tail 3 s, in parallel), but
/// up to ~6 pairs per candidate times several candidates stacked worst-case minutes in
/// the Fetching phase; the walk breaks to the muxed fallback at this budget instead.
const TRAILER_WALK_BUDGET: Duration = Duration::from_secs(30);

/// How many decipher attempts the autoplay scan may spend walking past dead
/// candidates (bot-walled `formats=0`, age-gated, deleted ids — each a paced
/// decipher request behind the process-wide gate, protocol refusals
/// negative-cached 60s; transient transport failures are not cached, so a
/// later retry re-asks the id). The scan settles
/// after [`crate::shim_pms::TRAILER_QUALITY_SCAN`]
/// *resolved* candidates; this bounds the failures it walks through to get
/// there, so two dead ids at the head of a 30-candidate shelf cannot strand a
/// title whose working trailer sits fifth. Decipher stays sequential — the
/// gate exists because concurrent resolves throttle the TV IP into `formats=0`.
const DECIPHER_TRIES: usize = 6;

/// How many searched ids one fallback walk may RESOLVE. The metadata list already
/// spent its own budget; this bounds the fallback's share of a slow set's time.
/// Refusals do not count against it, so a list of gated copies still reaches the
/// trailer behind them.
const TRAILER_SEARCH_TRIES: usize = 4;

/// How many searched ids a tile may be handed at all. The answer's head can be
/// entirely gated (Showgirls: two official trailers age-gated and one walled),
/// and a second tile still needs a genuine trailer behind them — so the list is
/// wider than the resolve budget.
const TRAILER_SEARCH_CANDIDATES: usize = 8;

/// How many searched ids are considered before the claimed ones are removed.
/// It matches the resolver's `SEARCH_HITS`, so every id the search answered with is
/// eligible and the per-tile cap is spent on ids that are actually free.
const TRAILER_SEARCH_HEAD: usize = 12;

/// How long a title search's answer is reused. Shorter than [`BLOCK_TTL`] on
/// purpose: an id the walk was refused stays refused for six hours, so the
/// answer is spent long before that — and the next browse re-searches instead
/// of reading a stale list back.
const SEARCH_TTL: Duration = Duration::from_secs(30 * 60);

/// How long an EMPTY answer is reused. Short, so a title that gains a trailer
/// (or whose upload returns) is picked up, but long enough that pressing its
/// chips repeatedly does not re-pay a search POST each time.
const SEARCH_EMPTY_TTL: Duration = Duration::from_secs(60);

/// Bound on remembered (title, tile) substitutions. Small and cheap (short ids);
/// at the cap the whole table is cleared, because re-choosing a copy is a better
/// failure than unbounded growth on a long session.
const SUBSTITUTE_ENTRIES: usize = 128;

/// Bound on remembered per-tile published ids. Cheap (a short id per tile); at
/// the cap the table is cleared, which at worst loses the duplicate check once.
const PLAYED_ENTRIES: usize = 256;

/// Bound on titles remembered in [`TrailerState::claimed`]; at the cap the whole
/// table is cleared, which at worst lets a one-off title reuse a copy.
const SUBSTITUTE_TITLES: usize = 64;

/// Bound on remembered title queries, like the decipher cache's own cap: the
/// answer holds at most twelve short ids (`SEARCH_HITS` in the resolver), so this
/// is a few kilobytes on a low-RAM set.
const SEARCH_ENTRIES: usize = 32;

/// The publish gate's verdict on one track's head probe (see
/// `probe_dash_logged`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProbeGate {
    /// Answered promptly and identifies as a decodable track.
    Ok,
    /// Answered but took longer than [`TRAILER_PROBE_SLOW_MS`]: demote like a refusal.
    Slow,
    /// Opened and identified, but unrecognised or not decodable here:
    /// demote. (The muxed gate's no-prober case also lands here, unopened.)
    /// Fresh URLs would identify the same, so a total refusal on this
    /// verdict alone keeps the cached decipher answer.
    Refused,
    /// The open itself failed (e.g. `Status(403)` from googlevideo):
    /// demote, and if this candidate's whole publish then fails, its
    /// cached decipher answer is evicted — those signed URLs are dead
    /// (throttled edge, refused session), and the next attempt must mint
    /// fresh ones instead of re-walking them for 30 min (issue #5's
    /// second act, seen on the stable build 2026-12-13).
    OpenFailed,
}

impl TrailerState {
    pub(crate) fn new() -> Self {
        TrailerState {
            reach: Mutex::new(None),
            reach_verdicts: Mutex::new(HashMap::new()),
            parts: Mutex::new(HashMap::new()),
            rows: Mutex::new(HashMap::new()),
            tmdb_candidates: Mutex::new(HashMap::new()),
            dash: Mutex::new(HashMap::new()),
            cache: TrailerCache::new(),
            searches: Mutex::new(HashMap::new()),
            substitutes: Mutex::new(HashMap::new()),
            played: Mutex::new(HashMap::new()),
            claimed: Mutex::new(HashMap::new()),
            flight: crate::shim_flight::Flight::default(),
            publish_flight: crate::shim_flight::Flight::default(),
            #[cfg(not(test))]
            warm: Mutex::new(std::collections::HashSet::new()),
            resolver: Box::new(InnertubeResolver::new().with_device_limits()),
            prime_started: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            trailer_tmdb_fetch: Mutex::new(None),
            #[cfg(test)]
            trailer_prefetch_lens: Mutex::new(Vec::new()),
            #[cfg(test)]
            trailer_publish_count: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}

impl TrailerState {
    /// Install the byte-offset reach used to gate DASH on its whole file (boot does this).
    pub(crate) fn set_reacher(&self, r: crate::shim_probe::Reacher) {
        *self.reach.lock().unwrap_or_else(|e| e.into_inner()) = Some(r);
    }

    /// Can the whole DASH pair be fetched? googlevideo grants most anonymous client identities
    /// only the first 60 s of a trailer's adaptive track — the head answers and every later range
    /// is `403`, so the track starts and never finishes. Ask for the last 64 KiB of each track and
    /// publish the DASH row only when both answer. `true` when no reacher is installed (host bin,
    /// tests), where the probe alone decides exactly as before.
    ///
    /// The two tracks are checked together: each is head→tail on its own, so serialising them
    /// would spend four round trips where two are enough.
    pub(crate) fn tracks_reachable(&self, d: &TrailerDeps, video: &str, audio: &str) -> bool {
        // 3 s, not 6: a track whose last 64 KiB cannot answer in 3 s is on an edge that will
        // crawl the whole chunk too (the chunk-abandon path covers a merely slow start at
        // play time), and at 6 s a refused pair's walk iteration cost double the head probe
        // beside it — the 2026-12-10 device log shows the gate timing out repeatedly while
        // publish dragged past 15 s per pair.
        self.tracks_reachable_with(d, video, audio, Duration::from_secs(3))
    }

    /// [`tracks_reachable`](Self::tracks_reachable) with the
    /// per-track deadline explicit. Each track's check runs on its own
    /// detached thread reporting over a channel; a track that has not
    /// answered by `deadline` is abandoned (verdict `false`) instead of
    /// holding the publish open — the opener only ever saw the deadline as
    /// a hint, so a stalled googlevideo open used to stall the gate until
    /// the transport's own defaults gave up. The production reacher also
    /// arms its abort at the same deadline (app boot), so the abandoned
    /// thread ends promptly there; a fake that ignores it is simply left
    /// to finish into a dropped channel. The verdict cache is keyed by the
    /// exact `(video, audio)` pair, timeout verdicts included.
    pub(crate) fn tracks_reachable_with(
        &self,
        d: &TrailerDeps,
        video: &str,
        audio: &str,
        deadline: Duration,
    ) -> bool {
        let key = (video.to_string(), audio.to_string());
        let ttl = Duration::from_secs(60);
        {
            let mut g = self
                .reach_verdicts
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            g.retain(|_, (at, _)| now.duration_since(*at) < ttl);
            if let Some((_, ok)) = g.get(&key) {
                return *ok;
            }
        }
        let reach = self
            .reach
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let Some(reach) = reach else { return true };
        let (tx, rx) = std::sync::mpsc::channel::<(&'static str, bool)>();
        let mut expected = 0usize;
        for (label, url) in [("video", video), ("audio", audio)] {
            let reach = reach.clone();
            let sender = tx.clone();
            let owned = url.to_string();
            let guard = crate::shim_store::WorkerGuard::new(d.workers);
            let spawned = std::thread::Builder::new()
                .name(format!("trailer-reach-{label}"))
                .spawn(move || {
                    let _guard = guard;
                    let ok = crate::shim_pms::trailer_track_reachable(&reach, label, &owned, deadline);
                    let _ = sender.send((label, ok));
                });
            if spawned.is_ok() {
                expected += 1;
            }
        }
        drop(tx);
        // Both tracks must answer: a spawn failure is a failed gate, not a pass.
        let mut ok = expected == 2;
        let mut answered = 0usize;
        let until = Instant::now() + deadline;
        while answered < expected {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                plx_base::eventlog::log("trailer: dash reach timed out — abandoning stalled track");
                ok = false;
                break;
            }
            match rx.recv_timeout(left) {
                Ok((_, track_ok)) => {
                    answered += 1;
                    ok = ok && track_ok;
                }
                Err(_) => {
                    plx_base::eventlog::log("trailer: dash reach timed out — abandoning stalled track");
                    ok = false;
                    break;
                }
            }
        }
        {
            let mut g = self
                .reach_verdicts
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            g.insert(key, (Instant::now(), ok));
        }
        if ok {
            plx_base::eventlog::log("trailer: dash pair served to its end");
        }
        ok
    }

    /// Muxed trailer probe: `mp4`/`mov` + `h264` + decodable `aac`. Hard-gated
    /// (the muxed `Media` is only served on `Ok`); logs the verdict. The
    /// `OpenFailed`/`Refused` split is the publish walk's eviction signal
    /// (see [`ProbeGate::OpenFailed`]).
    pub(crate) fn probe_ok_muxed_logged(&self, d: &TrailerDeps, url: &str) -> ProbeGate {
        // The bounded head probe suffices here too (container + stream roster come from the
        // header), and the muxed row is the walk's last resort: a slow head must not spend
        // the movie probe's unbounded window on the autoplay path, and there is no rendition
        // below it to demote to, so the elapsed is logged through the failure line only.
        let Some((res, _ms)) = d.probes.probe_head(url) else {
            plx_base::eventlog::log("trailer: muxed probe no prober");
            return ProbeGate::Refused;
        };
        match res {
            Err(e) => {
                plx_base::eventlog::log(&format!("trailer: muxed probe failed: {e}"));
                ProbeGate::OpenFailed
            }
            Ok(p) => {
                let ok = (p.container == "mp4" || p.container == "mov")
                    && p.video.as_ref().is_some_and(|v| v.codec == "h264")
                    && p.video_decodable
                    && p.audio.iter().any(|a| a.codec == "aac" && a.decodable);
                plx_base::eventlog::log(&format!(
                    "trailer: muxed probe ok={ok} container={} vcodec={} aac={}",
                    p.container,
                    p.video.as_ref().map(|v| v.codec.as_str()).unwrap_or("-"),
                    p.audio.iter().any(|a| a.codec == "aac")
                ));
                if ok { ProbeGate::Ok } else { ProbeGate::Refused }
            }
        }
    }

    /// DASH video-track probe: `mp4`/`mov`/`mkv` + `h264`/`vp9`/`av1` +
    /// decodable video. Probes the raw video-track URL the player will actually open.
    /// `None` = no prober (unverified: the caller publishes the DASH as
    /// before); `Some(OpenFailed)` = the open itself failed (e.g. a 403 on
    /// the video-only URL), which must not ship as a playable `Media` and
    /// marks the signed URLs dead for the walk's eviction decision;
    /// `Some(Refused)` = opened but unrecognised/undecodable here;
    /// `Some(Slow)` = the pair answered but its head took longer than
    /// [`TRAILER_PROBE_SLOW_MS`] to arrive — a crawling edge that would
    /// publish and then stall mid-playback, so the walk demotes it like a
    /// refusal instead of shipping the crawl.
    ///
    /// `mkv` is the WebM arm: YouTube serves VP9/AV1 DASH tracks in a Matroska
    /// container, and `MediaProbe::container()` names that family `mkv` (its
    /// format string is `matroska,webm`), so a `webm`-only allow-list refused
    /// every 4K pair and demoted the shelf to the 360p muxed file.
    ///
    /// The probe is the bounded HEAD probe (`ProbeCache::probe_head`): it reads the header
    /// window only, and its elapsed is the run's own measured time (stored with the cached
    /// verdict), so the slow test is the same on every publish that shares the entry. The
    /// unbounded movie probe measured 8594 ms on a Shawshank AV1 pair (2026-12-10 device
    /// log) and froze autoplay's Fetching phase for the duration.
    pub(crate) fn probe_dash_logged(&self, d: &TrailerDeps, url: &str) -> Option<ProbeGate> {
        let (res, probe_ms) = d.probes.probe_head(url)?;
        match res {
            Err(e) => {
                plx_base::eventlog::log(&format!("trailer: dash probe failed ms={probe_ms}: {e}"));
                Some(ProbeGate::OpenFailed)
            }
            Ok(p) => {
                let ok = matches!(p.container.as_str(), "mp4" | "mov" | "webm" | "mkv")
                    && p.video
                        .as_ref()
                        .is_some_and(|v| v.codec == "h264" || v.codec == "vp9" || v.codec == "av1")
                    && p.video_decodable;
                plx_base::eventlog::log(&format!(
                    "trailer: dash probe ok={ok} container={} vcodec={} ms={probe_ms}",
                    p.container,
                    p.video.as_ref().map(|v| v.codec.as_str()).unwrap_or("-")
                ));
                Some(if !ok {
                    ProbeGate::Refused
                } else if probe_ms > TRAILER_PROBE_SLOW_MS {
                    ProbeGate::Slow
                } else {
                    ProbeGate::Ok
                })
            }
        }
    }

    /// The trailer clip row for one shelf tile: own `ratingKey`
    /// (`trailer_rk_at(parent, index)`), own `Media[]` (DASH idx0 when its
    /// probe passed, muxed idx1) and a Part in each map. `None` = no candidate
    /// or a muxed refusal. The DASH manifest carries the raw googlevideo URLs.
    pub(crate) fn build_trailer_row(
        &self,
        parent: RatingKey,
        index: usize,
        resolved: &TrailerResolved,
        youtube_id: &str,
        title: &str,
    ) -> Option<Value> {
        let clip_rk = crate::rating_key::trailer_rk_at(parent, index);
        let dash_part_id = clip_rk.0 * 1000 + 998;
        let muxed_part_id = clip_rk.0 * 1000 + 999;
        // i64 guard: ~5e9 * 1000 + 999 << i64::MAX, so the stranded part ids
        // can never wrap into another title's range.
        debug_assert!(dash_part_id < i64::MAX && muxed_part_id < i64::MAX);
        let mut media: Vec<Value> = Vec::new();
        if let Some(d) = &resolved.dash {
            let vmime = d.video_mime.to_ascii_lowercase();
            let is_vp9 = vmime.contains("vp9");
            let is_av1 = vmime.contains("av01") || vmime.contains("av1");
            let (container, vcodec) = if is_vp9 {
                ("webm", "vp9")
            } else if is_av1 {
                ("mp4", "av1")
            } else {
                ("mp4", "h264")
            };
            let duration = d.duration_ms;
            let bitrate_kbps = ((d.video_bitrate.max(0) + d.audio_bitrate.max(0)) / 1000) as i64;
            let mpd = crate::shim_pms::dash_manifest(d, None, None);
            self.dash
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(dash_part_id, mpd);
            let frame = if d.fps >= 49 {
                "60p"
            } else if d.fps >= 29 {
                "NTSC"
            } else {
                "24p"
            };
            let res = match crate::shim_pms::trailer_rung(d.width, d.height) {
                2160 => "4k",
                1080 => "1080",
                720 => "720",
                576 => "576",
                _ => "sd",
            };
            media.push(json!({
                "id": dash_part_id,
                "duration": duration,
                "bitrate": bitrate_kbps,
                "width": d.width,
                "height": d.height,
                "videoResolution": res,
                "container": container,
                "videoCodec": vcodec,
                "audioCodec": "aac",
                "audioChannels": 2,
                "videoProfile": "",
                "videoFrameRate": frame,
                "title": format!("Trailer ({}p)", d.height),
                "addon_name": "YouTube",
                "Part": [{
                    "id": dash_part_id,
                    "key": format!("/library/parts/{dash_part_id}/0/file.mpd"),
                    "duration": duration,
                    "file": "",
                    "size": 0,
                    "container": container,
                    "Stream": [
                        {"id": dash_part_id * 10 + 1, "streamType": 1, "codec": vcodec, "index": 0,
                         "width": d.width, "height": d.height, "frameRate": d.fps as f64,
                         "bitDepth": 8, "displayTitle": format!("{} ({})", res.to_uppercase(), vcodec.to_uppercase()),
                         "selected": true, "default": true},
                        {"id": dash_part_id * 10 + 2, "streamType": 2, "codec": "aac", "index": 1,
                         "channels": 2, "language": "en", "languageCode": "en",
                         "title": "AAC", "displayTitle": "en (AAC 2ch)",
                         "selected": true, "default": true},
                    ],
                }],
            }));
        }
        if let Some(muxed_url) = &resolved.muxed_url {
            let duration = resolved.dash.as_ref().map(|d| d.duration_ms).unwrap_or(0);
            let height = resolved.muxed_height;
            let width = match height {
                0 => 0,
                h if h >= 2000 => 3840,
                h if h >= 1000 => 1920,
                h if h >= 700 => 1280,
                h => h * 16 / 9,
            };
            let res = if height >= 1000 || width >= 1900 {
                "1080"
            } else if height >= 700 || width >= 1260 {
                "720"
            } else if height >= 560 {
                "576"
            } else {
                "sd"
            };
            self.parts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(muxed_part_id, muxed_url.clone());
            media.push(json!({
                "id": muxed_part_id,
                "duration": duration,
                "bitrate": 0,
                "width": width,
                "height": height,
                "videoResolution": res,
                "container": "mp4",
                "videoCodec": "h264",
                "audioCodec": "aac",
                "audioChannels": 2,
                "videoProfile": "",
                "videoFrameRate": "24p",
                "title": format!("Trailer ({}p)", height),
                "addon_name": "YouTube",
                "Part": [{
                    "id": muxed_part_id,
                    "key": format!("/library/parts/{muxed_part_id}/0/file.mp4"),
                    "duration": duration,
                    "file": "",
                    "size": 0,
                    "container": "mp4",
                    "Stream": [
                        {"id": muxed_part_id * 10 + 1, "streamType": 1, "codec": "h264", "index": 0,
                         "width": width, "height": height, "frameRate": 24.0,
                         "bitDepth": 8, "displayTitle": format!("{} (H264)", res.to_uppercase()),
                         "selected": true, "default": true},
                        {"id": muxed_part_id * 10 + 2, "streamType": 2, "codec": "aac", "index": 1,
                         "channels": 2, "language": "en", "languageCode": "en",
                         "title": "AAC", "displayTitle": "en (AAC 2ch)",
                         "selected": true, "default": true},
                    ],
                }],
            }));
        }
        if media.is_empty() {
            return None;
        }
        let duration = media[0]["duration"].as_i64().unwrap_or(0);
        let guid = if index == 0 {
            format!("nuvio://trailer/{parent}")
        } else {
            format!("nuvio://trailer/{parent}/{index}")
        };
        #[cfg(test)]
        self.trailer_publish_count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let row = json!({
            "ratingKey": clip_rk.to_string(),
            "key": format!("/library/metadata/{clip_rk}"),
            "guid": guid,
            "type": "clip",
            "subtype": "trailer",
            "extraType": 1,
            "title": title,
            "summary": "",
            "thumb": format!("https://img.youtube.com/vi/{youtube_id}/hqdefault.jpg"),
            "librarySectionID": 1,
            "librarySectionKey": "/library/sections/1",
            "duration": duration,
            "Media": Value::Array(media),
        });
        // Remember the row beside its Part entries: a later decision for
        // this clip reuses it (see `published_row`) instead of
        // resolving, probing and rebuilding an identical row per play.
        self.rows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(clip_rk, row.clone());
        self.note_published(parent, index, youtube_id);
        Some(row)
    }

    /// Record that `tile` now plays `youtube_id`: the per-tile map answers "is
    /// another chip showing this exact video", and the append-only claim list
    /// keeps a searched substitute from picking a copy the title already plays.
    fn note_published(&self, parent: RatingKey, tile: usize, youtube_id: &str) {
        {
            let mut played = self.played.lock().unwrap_or_else(|e| e.into_inner());
            if played.len() >= PLAYED_ENTRIES && !played.contains_key(&(parent, tile)) {
                // Evict ONE row, oldest first: clearing the table would lose the
                // duplicate check for every title at once (the decipher cache
                // made the same move away from `clear()`).
                let _ = crate::shim_store::evict_oldest_by_stamp(&mut played, |(at, _)| *at);
            }
            played.insert((parent, tile), (Instant::now(), youtube_id.to_string()));
        }
        self.claim(parent, youtube_id);
    }

    /// Append `youtube_id` to the title's played set (deduped, bounded).
    fn claim(&self, parent: RatingKey, youtube_id: &str) {
        let mut claimed = self.claimed.lock().unwrap_or_else(|e| e.into_inner());
        if claimed.len() >= SUBSTITUTE_TITLES && !claimed.contains_key(&parent) {
            let _ = crate::shim_store::evict_oldest_by_stamp(&mut claimed, |(at, _)| *at);
        }
        let (stamp, ids) = claimed
            .entry(parent)
            .or_insert_with(|| (Instant::now(), Vec::new()));
        *stamp = Instant::now();
        if !ids.iter().any(|id| id == youtube_id) {
            ids.push(youtube_id.to_string());
        }
        if ids.len() > crate::rating_key::MAX_TRAILERS {
            ids.remove(0);
        }
    }

    /// Whether `tile` is the one showing `youtube_id` on this title.
    fn played_elsewhere(&self, parent: RatingKey, tile: usize, youtube_id: &str) -> bool {
        let played = self.played.lock().unwrap_or_else(|e| e.into_inner());
        played
            .iter()
            .any(|((p, t), (_, id))| *p == parent && *t != tile && id == youtube_id)
    }

    /// The already-published clip row for one shelf tile, when either Part
    /// map still holds it — the same map-miss test `part_req` makes before
    /// resolving. `None` = never published (or its Part entries are gone),
    /// so the caller resolves exactly as before.
    pub(crate) fn published_row(&self, parent: RatingKey, index: usize) -> Option<Value> {
        let clip_rk = crate::rating_key::trailer_rk_at(parent, index);
        let dash_pid = clip_rk.0 * 1000 + 998;
        let muxed_pid = clip_rk.0 * 1000 + 999;
        let published = self
            .dash
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&dash_pid)
            || self
                .parts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(&muxed_pid);
        if !published {
            return None;
        }
        self.rows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&clip_rk)
            .cloned()
    }

    /// Resolve the BEST trailer for `parent` — the autoplay tile. The first
    /// candidate is not necessarily the best one: TMDB routinely lists a 1080p
    /// cut first and the 2160p VP9/AV1 rendition later, and picking candidate
    /// 0 pinned autoplay to that 1080p trailer. So the scan resolves up to
    /// `crate::shim_pms::TRAILER_QUALITY_SCAN` candidates (stopping at the device's ceiling)
    /// and publishes the tallest DASH pair, trying the next-tallest if the
    /// probe/tail gate refuses one. The first verified muxed row is kept only
    /// when no DASH candidate survives. The result is published at index 0, so
    /// the shelf's autoplay tile and `GET /library/metadata/{rk}/trailer`
    /// agree.
    ///
    /// This never runs on a detail open: `/extras` answers the shelf rows from
    /// `trailer_shelf_rows`, and the resolve happens on the player's first Part
    /// request (`part`) or in the background warm that request then finds.
    ///
    /// When the metadata's own list yields nothing — the age-gate case, where
    /// every id YouTube listed is refused to anonymous playback — the title is
    /// searched once ([`TrailerResolver::search`]) and the answer walked the
    /// same way. That is the difference between "this title's trailer is
    /// missing" and "this title's trailer is under an id TMDB never named".
    pub(crate) fn best_row(
        &self,
        d: &TrailerDeps,
        parent: RatingKey,
        candidates: &[TrailerCandidate],
        fallback_query: &dyn Fn() -> String,
    ) -> Option<Value> {
        if let Some((row, _)) = self.scan(
            d,
            parent,
            0,
            candidates,
            crate::shim_pms::TRAILER_QUALITY_SCAN,
            DECIPHER_TRIES,
            true,
        ) {
            return Some(row);
        }
        // The fallback exists for ids that were REFUSED; a title that named no
        // trailer at all has nothing to search for.
        if candidates.is_empty() {
            return None;
        }
        // Only now is the query worth building: for a synthetic key it costs a
        // meta fetch, which the detail open must not pay for every trailer Part.
        let query = fallback_query();
        match self.publish_fallback(d, parent, 0, &query, candidates) {
            Some((row, id, _title)) => {
                // The upload title is viewing content (`eventlog::scrub`); the id names the video
                // and the parent key names the item we were asked about.
                plx_base::eventlog::log(&format!(
                    "trailer: search fallback found a playable trailer rk={parent} \
                     ({} metadata candidate(s) refused) — {id}",
                    candidates.len()
                ));
                Some(row)
            }
            None => {
                plx_base::eventlog::log(&format!(
                    "trailer: search fallback found nothing playable rk={parent}"
                ));
                None
            }
        }
    }

    /// Resolve a candidate list and publish the best row it can verify. The
    /// budgets ([`DECIPHER_TRIES`], `TRAILER_QUALITY_SCAN`) are per call, so a
    /// fallback search's ids get a walk of their own.
    /// `out_index` is the shelf tile the row is published ON (0 for the autoplay
    /// tile, the pressed index for a substitution), so a substitute lands on the
    /// tile the viewer asked for. Returns the row and the candidate index it was
    /// built from, which is how the caller names the copy in the log.
    fn scan(
        &self,
        d: &TrailerDeps,
        parent: RatingKey,
        out_index: usize,
        candidates: &[TrailerCandidate],
        resolved_budget: usize,
        attempt_budget: usize,
        skip_played_by_others: bool,
    ) -> Option<(Value, usize)> {
        let max_height = self.resolver.max_height();
        let ceiling_rung = if max_height > 0 {
            crate::shim_pms::trailer_rung(0, max_height)
        } else {
            0
        };
        let mut dash: Vec<((i64, i64, i64), usize, TrailerResolved)> = Vec::new();
        let mut muxed_only: Option<(usize, TrailerResolved)> = None;
        let mut tried = 0usize;
        let mut resolved_count = 0usize;
        for (index, candidate) in candidates.iter().enumerate() {
            // A copy another chip already shows is skipped, not resolved: this is
            // what keeps the chips distinct when a pressed tile publishes before
            // the autoplay tile (the reverse of the common order).
            if skip_played_by_others
                && self.played_elsewhere(parent, out_index, &candidate.youtube_id)
            {
                continue;
            }
            // The scan budget counts RESOLVED candidates, not attempts: a dead
            // id (decipher refused) must not eat the slot a working trailer
            // behind it needs. Attempts are bounded separately.
            if tried >= attempt_budget || resolved_count >= resolved_budget {
                break;
            }
            tried += 1;
            let Some(resolved) = resolve_cached(
                self.resolver.as_ref(),
                &self.cache,
                &self.flight,
                &candidate.youtube_id,
            ) else {
                continue;
            };
            resolved_count += 1;
            match &resolved.dash {
                Some(d) => {
                    // HDR breaks an equal-rung/equal-height tie between two
                    // already-resolved candidates (the ceiling early-break
                    // above still settles the scan first, so this never
                    // buys an extra resolve).
                    let rank = (
                        crate::shim_pms::trailer_rung(d.width, d.height),
                        d.height,
                        d.hdr as i64,
                    );
                    dash.push((rank, index, resolved));
                    if ceiling_rung > 0 && rank.0 >= ceiling_rung {
                        break;
                    }
                }
                None => {
                    if muxed_only.is_none() {
                        muxed_only = Some((index, resolved));
                    }
                }
            }
        }
        dash.sort_by_key(|(rank, ..)| std::cmp::Reverse(*rank));
        for (_, index, resolved) in dash {
            // The skip at loop entry is not enough: a concurrent walk (the warm
            // thread and a press both scan) can publish between our resolve and
            // ours. Re-checking here shrinks the window to the probe, so two
            // chips do not end up on one upload.
            if skip_played_by_others
                && self.played_elsewhere(parent, out_index, &candidates[index].youtube_id)
            {
                continue;
            }
            if let Some(row) =
                self.publish_trailer(d, parent, out_index, resolved, &candidates[index])
            {
                return Some((row, index));
            }
        }
        let (index, resolved) = muxed_only?;
        if skip_played_by_others
            && self.played_elsewhere(parent, out_index, &candidates[index].youtube_id)
        {
            return None;
        }
        self.publish_trailer(d, parent, out_index, resolved, &candidates[index])
            .map(|row| (row, index))
    }

    /// The candidates a refused tile may substitute, in the order the walk
    /// should try them.
    ///
    /// A tile that was already given a copy keeps it (stable across re-presses).
    /// Otherwise the copy is taken from the title search, minus the ids the
    /// metadata named, the ones the block map holds, and the ones ANOTHER tile
    /// of this title already plays. That last exclusion is the point: with a
    /// plain "start further down the answer" offset the tallest copy still fell
    /// inside every tile's window and Irreversible's two gated trailers kept
    /// playing the same 4K re-upload (the quality ranking re-picked it).
    fn fallback_candidates(
        &self,
        parent: RatingKey,
        tile: usize,
        query: &str,
        known: &[TrailerCandidate],
    ) -> (Vec<TrailerCandidate>, bool) {
        if let Some(id) = self.remembered_substitute(parent, tile) {
            if !self.resolver.blocked(&id) {
                let title = self
                    .search_cached_title(query, &id)
                    .unwrap_or_else(|| query.trim().to_string());
                return (vec![TrailerCandidate { youtube_id: id, title }], true);
            }
        }
        (self.search_candidates(parent, query, known), false)
    }

    /// Every searched id a tile may use, INCLUDING the ones another tile already
    /// plays: the last-resort list for a tile whose substitution would otherwise
    /// find nothing. Blocked and metadata-named ids are still excluded.
    fn all_searched_candidates(
        &self,
        query: &str,
        known: &[TrailerCandidate],
        limit: usize,
    ) -> Vec<TrailerCandidate> {
        let mut out = Vec::new();
        for hit in self.search_cached(query) {
            if out.len() >= limit {
                break;
            }
            if known.iter().any(|c| c.youtube_id == hit.youtube_id)
                || self.resolver.blocked(&hit.youtube_id)
            {
                continue;
            }
            out.push(TrailerCandidate {
                youtube_id: hit.youtube_id,
                title: if hit.title.trim().is_empty() {
                    query.trim().to_string()
                } else {
                    hit.title.trim().to_string()
                },
            });
        }
        out
    }

    /// The upload title a search answer gave an id, when the answer is cached.
    fn search_cached_title(&self, query: &str, youtube_id: &str) -> Option<String> {
        let searches = self.searches.lock().unwrap_or_else(|e| e.into_inner());
        let (_, hits) = searches.get(query.trim())?;
        hits.iter()
            .find(|hit| hit.youtube_id == youtube_id)
            .map(|hit| hit.title.clone())
            .filter(|title| !title.trim().is_empty())
    }

    /// The fallback walk both the autoplay tile and a pressed tile use: the
    /// tile's remembered copy first, then a fresh search when that copy no
    /// longer plays. Returns the row, the id it plays and that upload's title.
    fn publish_fallback(
        &self,
        d: &TrailerDeps,
        parent: RatingKey,
        out_index: usize,
        query: &str,
        known: &[TrailerCandidate],
    ) -> Option<(Value, String, String)> {
        let (mut fallback, remembered) = self.fallback_candidates(parent, out_index, query, known);
        // An empty list is not a failure yet: every searched id may already be
        // playing on another tile, and the last-resort pass below may still hand
        // this tile one of them.
        let mut picked = if fallback.is_empty() {
            None
        } else {
            self.scan(
                d,
                parent,
                out_index,
                &fallback,
                TRAILER_SEARCH_TRIES,
                TRAILER_SEARCH_CANDIDATES,
                true,
            )
        };
        if picked.is_none() && remembered {
            // The copy this tile was pinned to stopped playing (deleted, walled,
            // gate-refused). Forgetting it and choosing again beats a tile that
            // 404s on every press from now on.
            self.forget_substitute(parent, out_index);
            fallback = self.search_candidates(parent, query, known);
            if !fallback.is_empty() {
                picked = self.scan(
                    d,
                    parent,
                    out_index,
                    &fallback,
                    TRAILER_SEARCH_TRIES,
                    TRAILER_SEARCH_CANDIDATES,
                    true,
                );
            }
        }
        if picked.is_none() {
            // Nothing unclaimed is playable. A copy another chip shows beats a
            // press that does nothing, so the walk is repeated WITHOUT the
            // distinctness filter as a last resort.
            let all = self.all_searched_candidates(query, known, TRAILER_SEARCH_CANDIDATES);
            if !all.is_empty() {
                picked = self.scan(
                    d,
                    parent,
                    out_index,
                    &all,
                    TRAILER_SEARCH_TRIES,
                    TRAILER_SEARCH_CANDIDATES,
                    false,
                );
                if picked.is_some() {
                    fallback = all;
                }
            }
        }
        let (row, at) = picked?;
        let id = fallback[at].youtube_id.clone();
        self.remember_substitute(parent, out_index, &id);
        Some((row, id, fallback[at].title.clone()))
    }

    /// The searched ids this tile may still use: none the metadata named (they
    /// were just tried), none the block map holds, and none another tile of the
    /// same title already plays.
    fn search_candidates(
        &self,
        parent: RatingKey,
        query: &str,
        known: &[TrailerCandidate],
    ) -> Vec<TrailerCandidate> {
        if query.trim().is_empty() {
            return Vec::new();
        }
        let taken: Vec<String> = {
            let claimed = self.claimed.lock().unwrap_or_else(|e| e.into_inner());
            claimed
                .get(&parent)
                .map(|(_, ids)| ids.clone())
                .unwrap_or_default()
        };
        // The cap is applied AFTER the claimed filter: the resolver answers up to
        // SEARCH_HITS ids, and capping first made hits 9-12 unreachable once the
        // earlier tiles had claimed the head.
        self.all_searched_candidates(query, known, TRAILER_SEARCH_HEAD)
            .into_iter()
            .filter(|candidate| !taken.contains(&candidate.youtube_id))
            .take(TRAILER_SEARCH_CANDIDATES)
            .collect()
    }

    /// The copy this tile was already given, if any.
    fn remembered_substitute(&self, parent: RatingKey, tile: usize) -> Option<String> {
        let substitutes = self.substitutes.lock().unwrap_or_else(|e| e.into_inner());
        substitutes.get(&(parent, tile)).map(|(_, id)| id.clone())
    }

    /// Pin a tile to the copy it played, so a re-press replays it and a sibling
    /// tile has to take a different one.
    fn remember_substitute(&self, parent: RatingKey, tile: usize, youtube_id: &str) {
        let mut substitutes = self.substitutes.lock().unwrap_or_else(|e| e.into_inner());
        if substitutes.len() >= SUBSTITUTE_ENTRIES && !substitutes.contains_key(&(parent, tile)) {
            let _ = crate::shim_store::evict_oldest_by_stamp(&mut substitutes, |(at, _)| *at);
        }
        substitutes.insert((parent, tile), (Instant::now(), youtube_id.to_string()));
    }

    /// Drop a tile's remembered copy: the one it was pinned to stopped playing.
    /// The id stays in `claimed`, so the fresh walk cannot hand it straight back.
    fn forget_substitute(&self, parent: RatingKey, tile: usize) {
        self.substitutes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&(parent, tile));
    }

    /// The ids a title search returned, cached for [`SEARCH_TTL`].
    ///
    /// The cache life is deliberately shorter than [`BLOCK_TTL`]: an id that
    /// this walk gets refused stays refused for six hours, so the whole
    /// cached answer is useless long before it expires — and re-searching is
    /// how a changed answer (or a title whose uploads moved) is picked up.
    fn search_cached(&self, query: &str) -> Vec<SearchHit> {
        let query = query.trim();
        if query.is_empty() {
            return Vec::new();
        }
        // Single-flight on the query: the background warm and the player's first
        // Part request miss together, and two identical POSTs cost a pacing turn
        // on the press path for nothing. The gate is the same `Flight` the
        // decipher resolves use, and `claim` blocks on the gate's condvar — so a
        // waiter sleeps until the leader is done instead of polling, then takes
        // the turn itself if the leader published nothing (a transport failure).
        let gate = format!("trailsearch\0{query}");
        loop {
            if let Some(hits) = self.cached_search(query) {
                return hits;
            }
            if let Some(_turn) = self.flight.claim(&gate) {
                // Re-read first: the leader we may have just waited on could have
                // published between our miss and the turn.
                if let Some(hits) = self.cached_search(query) {
                    return hits;
                }
                return self.search_now(query);
            }
        }
    }

    /// The cached answer for `query`, if it is still inside its TTL. An EMPTY
    /// answer is cached briefly too: a title YouTube has nothing for must not
    /// re-pay the search POST on every press.
    fn cached_search(&self, query: &str) -> Option<Vec<SearchHit>> {
        let searches = self.searches.lock().unwrap_or_else(|e| e.into_inner());
        let (at, hits) = searches.get(query)?;
        let ttl = if hits.is_empty() { SEARCH_EMPTY_TTL } else { SEARCH_TTL };
        (at.elapsed() < ttl).then(|| hits.clone())
    }

    /// Ask the resolver and cache the answer (empty included).
    fn search_now(&self, query: &str) -> Vec<SearchHit> {
        // A transport failure is NOT cached: the next press must be able to ask
        // again (the 60 s empty TTL is for a search that answered and had
        // nothing, not for a cold spawn or a timeout).
        let Some(hits) = self.resolver.search(query) else {
            return Vec::new();
        };
        let hits: Vec<SearchHit> = hits
            .into_iter()
            .filter(|hit| !hit.youtube_id.is_empty())
            .collect();
        let mut searches = self.searches.lock().unwrap_or_else(|e| e.into_inner());
        if searches.len() >= SEARCH_ENTRIES && !searches.contains_key(query) {
            let oldest = searches
                .iter()
                .min_by_key(|(_, (at, _))| *at)
                .map(|(key, _)| key.clone());
            if let Some(key) = oldest {
                searches.remove(&key);
            }
        }
        searches.insert(query.to_string(), (Instant::now(), hits.clone()));
        hits
    }

    /// Resolve the trailer at `index` exactly — the tile the viewer clicked,
    /// not whichever candidate answers best.
    ///
    /// A tile that plays always plays its own copy. When that copy is refused,
    /// the title search substitutes one rather than 404 the press — the same
    /// substitution the autoplay tile makes, and the only reason a walled tile
    /// (one the block map does not hold, like a `formats=0` upload) still
    /// leads anywhere.
    ///
    /// Index 0 is the AUTOPLAY tile, and it is deliberately not "candidate 0":
    /// it is the title's best-resolved trailer ([`Self::best_row`]), so the
    /// background warm and the player's first Part request pick the same 4K
    /// rendition the shelf cannot promise without resolving.
    pub(crate) fn row_at(
        &self,
        d: &TrailerDeps,
        parent: RatingKey,
        index: usize,
        candidates: &[TrailerCandidate],
        fallback_query: &dyn Fn() -> String,
    ) -> Option<Value> {
        if index == 0 {
            return self.best_row(d, parent, candidates, fallback_query);
        }
        let mut duplicate = false;
        let mut own_unpublishable = false;
        match candidates.get(index) {
            Some(candidate) => {
                // When another chip of this title already plays this exact id,
                // pressing this one would show the same video twice. The autoplay
                // tile publishes the TALLEST resolved candidate rather than
                // candidate 0, so that collision is real: Showgirls' first trailer
                // plays `wGvXwCU7i10` as the autoplay row and its second chip IS
                // `wGvXwCU7i10`. A chip that plays its own copy when nobody else
                // shows it keeps doing so.
                let elsewhere = self.played_elsewhere(parent, index, &candidate.youtube_id);
                if elsewhere {
                    duplicate = true;
                } else if let Some(resolved) = resolve_cached(
                    self.resolver.as_ref(),
                    &self.cache,
                    &self.flight,
                    &candidate.youtube_id,
                ) {
                    if let Some(row) =
                        self.publish_trailer(d, parent, index, resolved, candidate)
                    {
                        return Some(row);
                    }
                    // It resolved, but no rendition passed the publish gate — the
                    // dead/crawling signed URLs this whole walk exists for. The
                    // substitution below is exactly what such a tile needs, so
                    // this must not be the end of the press.
                    own_unpublishable = true;
                }
            }
            // A real shelf never holds more than MAX_TRAILERS, so an index below
            // that IS a tile whose list changed under the page that drew it (a
            // metadata refresh). Substituting is better than a press that does
            // nothing; anything larger is not a trailer Part at all.
            None if index < crate::rating_key::MAX_TRAILERS => {}
            None => return None,
        }
        // The pressed tile's own copy is refused (the age gate, a walled id), or
        // another chip is already showing it. A playable trailer on this tile
        // beats a 404: the viewer asked to watch this title's trailer, not for
        // that particular upload.
        let query = fallback_query();
        let (fallback, _) = self.fallback_candidates(parent, index, &query, candidates);
        plx_base::eventlog::log(&format!(
            "trailer: pressed tile {index} rk={parent} — {} — searching for a \
             playable copy ({} unclaimed id(s))",
            if duplicate {
                "that copy already plays on another tile"
            } else if own_unpublishable {
                "its own copy would not publish"
            } else {
                "its own copy was refused"
            },
            fallback.len()
        ));
        // The same ranked walk the autoplay tile uses, so this tile gets the
        // tallest copy among the ids it is allowed, not merely the first that
        // opens.
        if let Some((row, id, _title)) =
            self.publish_fallback(d, parent, index, &query, candidates)
        {
            plx_base::eventlog::log(&format!(
                "trailer: pressed tile {index} rk={parent} — playing the searched \
                 copy {id}"
            ));
            return Some(row);
        }
        // The substitution found nothing. When the reason was duplication (not a
        // refusal) its own copy is playable, and a repeated video is better than
        // a press that does nothing.
        if duplicate {
            if let Some(candidate) = candidates.get(index) {
                if let Some(resolved) = resolve_cached(
                    self.resolver.as_ref(),
                    &self.cache,
                    &self.flight,
                    &candidate.youtube_id,
                ) {
                    return self.publish_trailer(d, parent, index, resolved, candidate);
                }
            }
        }
        None
    }

    /// Evict one candidate's cached decipher answer after a publish walk
    /// failed on open errors: the signed URLs it minted are dead, and the
    /// next attempt (retry click, next detail open) must mint fresh ones
    /// rather than re-walking the dead set until the positive TTL runs out.
    fn evict_dead_urls(&self, parent: RatingKey, youtube_id: &str) {
        self.cache.invalidate(youtube_id);
        plx_base::eventlog::log(&format!(
            "trailer: evicted cached decipher for {youtube_id} rk={parent} — dead URLs, reminting on next attempt"
        ));
    }

    /// Probe/tail-gate one resolved candidate and build its clip row, or
    /// `None` when it must not be served. DASH pairs are walked in the
    /// resolver's ranked order (top pair, then `dash_alternates`): the first
    /// pair passing both gates publishes, a refusal demotes to the next
    /// rendition, and only when every pair refuses does the verified muxed
    /// row publish. `index` names the shelf tile this candidate belongs
    /// to, so its clip key and Part ids are that tile's.
    pub(crate) fn publish_trailer(
        &self,
        d: &TrailerDeps,
        parent: RatingKey,
        index: usize,
        resolved: TrailerResolved,
        candidate: &TrailerCandidate,
    ) -> Option<Value> {
        // One walk per tile: the first caller leads, the rest block until its turn ends
        // and then read the row it published. A walk that published nothing releases its
        // waiters, who share that failure — the next click is the retry, exactly as the
        // addon-meta flight does it. A caller that arrives with no walk in flight leads
        // even when an older row exists: a re-press after dead URLs must re-walk, not
        // serve the row its own eviction was meant to replace.
        let clip_rk = crate::rating_key::trailer_rk_at(parent, index);
        let gate = format!("trailer-publish\0{parent}\0{index}");
        match self.publish_flight.claim(&gate) {
            Some(_turn) => {
                // A re-walk must not leave the previous generation's row visible to a
                // waiter: it can be the dead one this walk is replacing, and a load that
                // reads it after the leader's turn ends would serve the row the eviction
                // just retired. The leader repopulates on success.
                self.rows
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&clip_rk);
                self.publish_walk(d, parent, index, resolved, candidate)
            }
            None => self
                .rows
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&clip_rk)
                .cloned(),
        }
    }

    fn publish_walk(
        &self,
        d: &TrailerDeps,
        parent: RatingKey,
        index: usize,
        resolved: TrailerResolved,
        candidate: &TrailerCandidate,
    ) -> Option<Value> {
        let youtube_id = candidate.youtube_id.as_str();
        // Ranked DASH pairs, best first: the top pair, then the resolver's
        // alternates. The first pair passing both gates publishes; a
        // refusal demotes to the next rendition (av1 → vp9 → h264 at equal
        // height), not the row. A pair with no prober (`None`) publishes
        // unverified exactly as the single-pair gate did, so host/tests
        // keep their old behaviour.
        let ranked: Vec<DashInfo> = {
            let mut pairs: Vec<DashInfo> = Vec::new();
            if let Some(top) = &resolved.dash {
                pairs.push(top.clone());
            }
            pairs.extend(resolved.dash_alternates.iter().cloned());
            pairs
        };
        let walk_started = Instant::now();
        // Any pair whose open failed marks this candidate's signed URLs as
        // possibly dead; if the walk then publishes nothing, the cached
        // decipher answer is evicted so the next attempt mints fresh URLs
        // instead of re-walking dead ones for 30 min (see `ProbeGate`).
        let mut saw_open_failure = false;
        for dash in &ranked {
            if walk_started.elapsed() > TRAILER_WALK_BUDGET {
                plx_base::eventlog::log(&format!(
                    "trailer: dash publish walk budget exhausted rk={parent} — falling back to the muxed row"
                ));
                break;
            }
            // Direct googlevideo bytes: the manifest carries the signed https
            // BaseURLs, and `curlio` states the bounded window those URLs
            // require (no UA override, no proxy hop).
            // Probe picks the codec; reach proves the file's END. A throttled
            // pair passes the probe and then fails mid-playback, which is worse
            // than the next rendition. Both asks are independent network
            // reads — run them together so the gate costs one round trip, not
            // two, on the autoplay path.
            let (reachable, probed) = std::thread::scope(|scope| {
                let reach =
                    scope.spawn(|| self.tracks_reachable(d, &dash.video_url, &dash.audio_url));
                let probe = self.probe_dash_logged(d, &dash.video_url);
                (reach.join().unwrap_or(false), probe)
            });
            // Slow is a demotion of its own: the pair is decodable and its tail answers, but
            // its head took seconds to arrive — the same crawling edge that then holds
            // mid-playback in long silence holds. Walking costs one rendition; publishing
            // costs the trailer. (Measured elapsed travels with the cached head verdict, so
            // this is the same call on every publish that shares the entry.) Slow alone
            // never sets `saw_open_failure`: its verdict expires in 10 s and the muxed
            // probe ignores elapsed, so a slow-only total self-recovers without a remint.
            match probed {
                Some(ProbeGate::Slow) => {
                    plx_base::eventlog::log(&format!(
                        "trailer: dash pair slow itag={} height={} rk={parent} — walking to the next rendition (rate demotion)",
                        dash.video_itag, dash.height
                    ));
                    continue;
                }
                Some(ProbeGate::Refused) => {
                    plx_base::eventlog::log(&format!(
                        "trailer: dash pair refused itag={} height={} rk={parent} — walking to the next rendition",
                        dash.video_itag, dash.height
                    ));
                    continue;
                }
                Some(ProbeGate::OpenFailed) => {
                    saw_open_failure = true;
                    plx_base::eventlog::log(&format!(
                        "trailer: dash pair open failed itag={} height={} rk={parent} — walking to the next rendition",
                        dash.video_itag, dash.height
                    ));
                    continue;
                }
                Some(ProbeGate::Ok) if !reachable => {
                    // The head opened but the tail refused (or the reach open
                    // failed): the signed URLs are as dead as an open
                    // failure — the resolver returns a first pair whose
                    // tails both refused, and this gate is the only thing
                    // catching it. Count it for eviction so a total refusal
                    // remints instead of re-walking the dead pair for 30 min.
                    saw_open_failure = true;
                    plx_base::eventlog::log(&format!(
                        "trailer: dash pair refused itag={} height={} rk={parent} — walking to the next rendition",
                        dash.video_itag, dash.height
                    ));
                    continue;
                }
                Some(ProbeGate::Ok) | None => {
                    let mut publishable = resolved.clone();
                    publishable.dash = Some(dash.clone());
                    publishable.dash_alternates.clear();
                    let row = self.build_trailer_row(
                        parent,
                        index,
                        &publishable,
                        youtube_id,
                        &candidate.title,
                    );
                    // Unreachable today (a Some dash always builds media);
                    // defensive, so a future empty-media path cannot strand
                    // dead URLs in the positive cache.
                    if row.is_none() && saw_open_failure {
                        self.evict_dead_urls(parent, youtube_id);
                    }
                    return row;
                }
            }
        }
        if !ranked.is_empty() {
            // Every DASH pair refused (e.g. a 403 on each video-only URL):
            // fall back to the verified muxed row so autoplay still plays
            // 360p instead of erroring on idx0.
            // Only a real progressive row may be probed here. Falling back to
            // `resolved.url` on a DASH answer probes the video-ONLY track as if it were
            // muxed: it always fails the AAC check, costs a head probe on a heavy
            // rendition, and hides "there is no 360p floor" behind a generic refusal.
            // YouTube's ANDROID client now answers `formats` empty, so this is the usual
            // shape, not a corner.
            let Some(muxed_url) = resolved.muxed_url.clone() else {
                plx_base::eventlog::log(&format!(
                    "trailer: no muxed row rk={parent} — the decoder has no 360p floor"
                ));
                if saw_open_failure {
                    self.evict_dead_urls(parent, youtube_id);
                }
                return None;
            };
            let muxed_gate = self.probe_ok_muxed_logged(d, &muxed_url);
            if muxed_gate != ProbeGate::Ok {
                plx_base::eventlog::log(&format!(
                    "trailer: muxed probe refusal rk={parent} (dash fallback)"
                ));
                if saw_open_failure || muxed_gate == ProbeGate::OpenFailed {
                    self.evict_dead_urls(parent, youtube_id);
                }
                return None;
            }
            let mut muxed_only = resolved.clone();
            muxed_only.dash = None;
            muxed_only.dash_alternates.clear();
            let row = self.build_trailer_row(
                parent,
                index,
                &muxed_only,
                youtube_id,
                &candidate.title,
            );
            if row.is_none() && saw_open_failure {
                self.evict_dead_urls(parent, youtube_id);
            }
            return row;
        }
        let Some(muxed_url) = resolved.muxed_url.clone() else {
            plx_base::eventlog::log(&format!(
                "trailer: no muxed row rk={parent} — the decoder has no 360p floor"
            ));
            return None;
        };
        let muxed_gate = self.probe_ok_muxed_logged(d, &muxed_url);
        if muxed_gate != ProbeGate::Ok {
            plx_base::eventlog::log(&format!("trailer: muxed probe refusal rk={parent}"));
            if muxed_gate == ProbeGate::OpenFailed {
                self.evict_dead_urls(parent, youtube_id);
            }
            return None;
        }
        let row = self.build_trailer_row(
            parent,
            index,
            &resolved,
            youtube_id,
            &candidate.title,
        );
        if row.is_none() && saw_open_failure {
            self.evict_dead_urls(parent, youtube_id);
        }
        row
    }

    pub(crate) fn shelf_row_at(
        &self,
        parent: RatingKey,
        index: usize,
        candidate: &TrailerCandidate,
    ) -> Value {
        let clip_rk = crate::rating_key::trailer_rk_at(parent, index);
        let dash_part_id = clip_rk.0 * 1000 + 998;
        let guid = if index == 0 {
            format!("nuvio://trailer/{parent}")
        } else {
            format!("nuvio://trailer/{parent}/{index}")
        };
        json!({
            "ratingKey": clip_rk.to_string(),
            "key": format!("/library/metadata/{clip_rk}"),
            "guid": guid,
            "type": "clip",
            "subtype": "trailer",
            "extraType": 1,
            "title": candidate.title,
            "summary": "",
            "thumb": format!(
                "https://img.youtube.com/vi/{}/hqdefault.jpg",
                candidate.youtube_id
            ),
            "librarySectionID": 1,
            "librarySectionKey": "/library/sections/1",
            "duration": 0,
            "Media": [{
                "id": dash_part_id,
                "duration": 0,
                "bitrate": 0,
                "width": 1920,
                "height": 1080,
                "videoResolution": "1080",
                "container": "mp4",
                "videoCodec": "h264",
                "audioCodec": "aac",
                "audioChannels": 2,
                "videoProfile": "",
                "videoFrameRate": "24p",
                "title": "Trailer",
                "addon_name": "YouTube",
                "Part": [{
                    "id": dash_part_id,
                    "key": format!("/library/parts/{dash_part_id}/0/file.mpd"),
                    "duration": 0,
                    "file": "",
                    "size": 0,
                    "container": "mp4",
                    "Stream": [],
                }],
            }],
        })
    }
}

/// One decipher attempt's verdict. `Refused` is a parsed protocol refusal
/// (age gate, bot wall, no formats): the id is refused for the negative-cache
/// TTL and the shelf walks to the next candidate. `Transient` is a transport
/// failure (timeout, TLS, an unparseable answer): it says nothing about the
/// id, so `resolve_cached` must not cache it — caching it froze a cold-start
/// blip into a 60 s refusal that even the viewer's retry click read back
/// (issue #5).
#[derive(Clone, Debug, PartialEq)]
pub enum ResolveOutcome {
    Resolved(TrailerResolved),
    Refused,
    Transient,
}

/// The decipher seam. `Refused`/`Transient` = no playable trailer this
/// attempt (thumbnail-only unless the caller walks on).
pub trait TrailerResolver: Send + Sync {
    fn resolve(&self, youtube_id: &str) -> ResolveOutcome;

    /// Boot prime: mint the innertube visitor token now, in the background, so
    /// the first trailer click pays neither the probe POST nor the retry a
    /// stale token would cost (issue #5). Default no-op (test fakes,
    /// `NullTrailerResolver`). Any failure is silent: the first real resolve
    /// refreshes exactly as before prime existed. Called once at startup on its
    /// own thread; the process decipher gate serializes it against resolves.
    fn prime(&self) {}

    /// True when this id was refused in a way no retry can fix (YouTube's
    /// anonymous `LOGIN_REQUIRED` age gate). The shim uses it to decide whether
    /// asking TMDB for the title's other trailers is worth a network hop; a
    /// plain transient failure must not trigger one.
    fn blocked(&self, _youtube_id: &str) -> bool {
        false
    }

    /// YouTube's own title search, used only when EVERY metadata candidate was
    /// refused (the anonymous age gate, a bot wall, a deleted id).
    ///
    /// The metadata sources name a handful of ids; when all of them are dead
    /// the title's trailer is usually still on YouTube under an id nobody
    /// listed, and that copy is usually not age-gated. Returns the ids in the
    /// answer's own relevance order; `Some(empty)` means the search answered and
    /// had nothing, `None` means the transport failed and the caller may retry.
    /// Default `None`: test fakes and `NullTrailerResolver` never search.
    fn search(&self, _query: &str) -> Option<Vec<SearchHit>> {
        None
    }

    /// The tallest rendition this host decodes — the device's own ceiling — or
    /// `0` when unknown. The autoplay quality scan stops as soon as a candidate
    /// resolves at this height, so a 1080p-only set does not spend a second
    /// resolve looking for a 4K track it cannot decode. `0` (the default, and
    /// every test fake) makes the scan settle on the first DASH candidate.
    fn max_height(&self) -> i64 {
        0
    }
}

/// Always `Refused`. The default in tests and on hosts with no resolver.
pub struct NullTrailerResolver;

impl TrailerResolver for NullTrailerResolver {
    fn resolve(&self, _youtube_id: &str) -> ResolveOutcome {
        ResolveOutcome::Refused
    }
}

/// How long an id YouTube refused anonymously (`LOGIN_REQUIRED`, the
/// age-restricted red-band case) is skipped. Six hours is long enough that a
/// browsing session never re-asks, short enough that a friendlier copy (or a
/// changed policy) is picked up the same evening.
const BLOCK_TTL: Duration = Duration::from_secs(6 * 60 * 60);

const POS_TTL: Duration = Duration::from_secs(30 * 60);

/// Process-wide decipher pacer: one decipher request at a time, 300 ms gap.
/// Browsing bursts trigger N concurrent youtubei POSTs (2 per title) and
/// YouTube throttles the TV IP into `formats=0`; serializing here keeps the
/// decipher reliable without changing the per-ID single-flight.
/// Production-only: the fake resolver in tests bypasses `InnertubeResolver`.
fn decipher_gate() -> &'static Mutex<Option<Instant>> {
    static GATE: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
    GATE.get_or_init(|| Mutex::new(None))
}
const NEG_TTL: Duration = Duration::from_secs(60);
const MAX_ENTRIES: usize = 256;

/// `youtubeId` → resolved candidate, with the TTL split above. Interior
/// `Mutex` so `Shim` holds one instance without `RwLock` boilerplate.
#[derive(Default)]
pub struct TrailerCache {
    rows: Mutex<HashMap<String, (Instant, Option<TrailerResolved>)>>,
}

impl TrailerCache {
    pub fn new() -> TrailerCache {
        TrailerCache::default()
    }

    pub fn get(&self, youtube_id: &str) -> Option<Option<TrailerResolved>> {
        let g = self.rows.lock().unwrap_or_else(|e| e.into_inner());
        let (at, answer) = g.get(youtube_id)?;
        let ttl = if answer.is_some() { POS_TTL } else { NEG_TTL };
        (at.elapsed() < ttl).then(|| answer.clone())
    }

    /// Drop one id's entry (positive or negative) so the next resolve
    /// re-asks the resolver. The publish walk calls this when every URL a
    /// cached answer handed it failed to open: those signed URLs are dead,
    /// and keeping them for the 30 min positive TTL re-refuses every retry
    /// until a remint (issue #5's second act). A no-op when absent.
    pub fn invalidate(&self, youtube_id: &str) {
        let mut g = self.rows.lock().unwrap_or_else(|e| e.into_inner());
        g.remove(youtube_id);
    }

    pub fn insert(&self, youtube_id: &str, answer: Option<TrailerResolved>) {
        let mut g = self.rows.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if !g.contains_key(youtube_id) {
            // Drop rows whose TTL has already run out first: a positive answer holds signed
            // URLs that can no longer be used, a negative one is a long-forgotten blip.
            g.retain(|_, (at, answer)| {
                at.elapsed() < if answer.is_some() { POS_TTL } else { NEG_TTL }
            });
            // Evict ONE row, the oldest surviving id. Clearing the whole table at the cap
            // threw away every still-valid 30-minute answer after ~21 titles (12 trailers
            // each), so browsing back paid a fresh resolve for each trailer.
            if g.len() >= MAX_ENTRIES {
                let _ = crate::shim_store::evict_oldest_by_stamp(&mut g, |(at, _)| *at);
            }
        }
        g.insert(youtube_id.to_string(), (now, answer));
    }
}

/// Cached, single-flight resolve: the `meta()` loop shape. Callers re-check
/// the cache after `Flight::claim` returns `None` (a leader finished while
/// they waited); a waiter that still finds no entry shares that leader's
/// failure and returns `None` rather than leading a second attempt inside
/// the same call — the next caller is the retry.
///
/// Only a protocol refusal is cached (the 60 s negative entry). A transient
/// transport failure caches nothing: the next caller retries on the
/// resolver, instead of every caller inside the minute reading the
/// cold blip back as a refusal (issue #5).
pub fn resolve_cached(
    resolver: &dyn TrailerResolver,
    cache: &TrailerCache,
    flight: &crate::shim_flight::Flight,
    youtube_id: &str,
) -> Option<TrailerResolved> {
    // A caller that waited on another leader and still finds no cache entry
    // shares that leader's failure instead of becoming a second leader: on
    // a Transient the re-lead would pay a fresh cold spawn behind the same
    // click, and stacked attempts overrun the /decision client's deadline.
    // A NEW caller re-asks from scratch, which is the retry that recovers.
    let mut waited = false;
    loop {
        if let Some(answer) = cache.get(youtube_id) {
            return answer;
        }
        if waited {
            return None;
        }
        let gate = format!("trailer\0{youtube_id}");
        let Some(_turn) = flight.claim(&gate) else {
            waited = true;
            continue;
        };
        return match resolver.resolve(youtube_id) {
            ResolveOutcome::Resolved(resolved) => {
                cache.insert(youtube_id, Some(resolved.clone()));
                Some(resolved)
            }
            ResolveOutcome::Refused => {
                cache.insert(youtube_id, None);
                None
            }
            ResolveOutcome::Transient => None,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolved() -> TrailerResolved {
        TrailerResolved {
            url: "https://cdn.example/trailer.mp4?token=abc".into(),
            itag: 22,
            height: 720,
            is_dash: false,
            dash: None,
            dash_alternates: Vec::new(),
            muxed_url: Some("https://cdn.example/trailer.mp4?token=abc".into()),
            muxed_itag: 22,
            muxed_height: 720,
        }
    }

    #[test]
    fn cache_hits_positive_and_negative_within_their_ttl() {
        let cache = TrailerCache::new();
        cache.insert("a", Some(resolved()));
        cache.insert("b", None);
        assert_eq!(cache.get("a"), Some(Some(resolved())));
        assert_eq!(cache.get("b"), Some(None));
        assert_eq!(cache.get("missing"), None);
    }

    #[test]
    fn a_full_cache_evicts_only_the_oldest_entry() {
        let cache = TrailerCache::new();
        for i in 0..MAX_ENTRIES {
            cache.insert(&format!("id-{i}"), Some(resolved()));
        }
        cache.insert("new", Some(resolved()));
        assert_eq!(cache.get("id-0"), None, "the oldest id should be evicted");
        for i in 1..MAX_ENTRIES {
            assert_eq!(
                cache.get(&format!("id-{i}")),
                Some(Some(resolved())),
                "every other still-valid answer must survive"
            );
        }
        assert_eq!(cache.get("new"), Some(Some(resolved())));
        // Updating an existing id at the cap is not an eviction.
        cache.insert("id-1", Some(resolved()));
        assert_eq!(cache.get("id-2"), Some(Some(resolved())));
        assert_eq!(cache.rows.lock().unwrap().len(), MAX_ENTRIES);
    }

    #[test]
    fn resolve_cached_shares_one_spawn() {
        struct SlowResolver {
            calls: std::sync::atomic::AtomicUsize,
        }
        impl TrailerResolver for SlowResolver {
            fn resolve(&self, _youtube_id: &str) -> ResolveOutcome {
                self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(80));
                ResolveOutcome::Resolved(resolved())
            }
        }
        let resolver = SlowResolver {
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let cache = TrailerCache::new();
        let flight = crate::shim_flight::Flight::default();
        std::thread::scope(|scope| {
            for _ in 0..2 {
                let (resolver, cache, flight) = (&resolver, &cache, &flight);
                scope.spawn(move || {
                    assert_eq!(
                        resolve_cached(resolver, cache, flight, "youtube123"),
                        Some(resolved())
                    );
                });
            }
        });
        assert_eq!(resolver.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// Regression (issue #5): a transient transport failure must not enter
    /// the negative cache. The next caller re-asks the resolver and gets
    /// the now-warm answer, instead of reading the blip back for 60 s.
    #[test]
    fn transient_is_not_cached_and_retry_resolves() {
        struct FlakyResolver {
            calls: std::sync::atomic::AtomicUsize,
        }
        impl TrailerResolver for FlakyResolver {
            fn resolve(&self, _youtube_id: &str) -> ResolveOutcome {
                if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    ResolveOutcome::Transient
                } else {
                    ResolveOutcome::Resolved(resolved())
                }
            }
        }
        let resolver = FlakyResolver {
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let cache = TrailerCache::new();
        let flight = crate::shim_flight::Flight::default();
        assert_eq!(resolve_cached(&resolver, &cache, &flight, "youtube123"), None);
        assert_eq!(cache.get("youtube123"), None, "a transient caches nothing");
        assert_eq!(
            resolve_cached(&resolver, &cache, &flight, "youtube123"),
            Some(resolved()),
            "the retry re-asks instead of reading a cached refusal"
        );
        assert_eq!(resolver.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// The other half of the split: a parsed protocol refusal is
    /// still cached negatively, so a dead id costs one decipher, not one
    /// per click.
    #[test]
    fn refused_is_still_cached() {
        struct RefusingResolver {
            calls: std::sync::atomic::AtomicUsize,
        }
        impl TrailerResolver for RefusingResolver {
            fn resolve(&self, _youtube_id: &str) -> ResolveOutcome {
                self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                ResolveOutcome::Refused
            }
        }
        let resolver = RefusingResolver {
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let cache = TrailerCache::new();
        let flight = crate::shim_flight::Flight::default();
        assert_eq!(resolve_cached(&resolver, &cache, &flight, "youtube123"), None);
        assert_eq!(resolve_cached(&resolver, &cache, &flight, "youtube123"), None);
        assert_eq!(resolver.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// A caller that waited on a leader whose attempt failed transiently
    /// shares that failure (one attempt per joined group); a NEW caller
    /// after the group is the retry and resolves. Pins the no-stampede
    /// rule: waiters must not each become a fresh cold leader in turn.
    #[test]
    fn flight_waiter_shares_leader_transient_then_new_caller_retries() {
        struct SlowFlakyResolver {
            calls: std::sync::atomic::AtomicUsize,
            entered: std::sync::atomic::AtomicBool,
        }
        impl TrailerResolver for SlowFlakyResolver {
            fn resolve(&self, _youtube_id: &str) -> ResolveOutcome {
                self.entered.store(true, std::sync::atomic::Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(300));
                if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    ResolveOutcome::Transient
                } else {
                    ResolveOutcome::Resolved(resolved())
                }
            }
        }
        let resolver = Arc::new(SlowFlakyResolver {
            calls: std::sync::atomic::AtomicUsize::new(0),
            entered: std::sync::atomic::AtomicBool::new(false),
        });
        let cache = Arc::new(TrailerCache::new());
        let flight = Arc::new(crate::shim_flight::Flight::default());
        let leader = {
            let (resolver, cache, flight) = (resolver.clone(), cache.clone(), flight.clone());
            std::thread::spawn(move || resolve_cached(&*resolver, &cache, &flight, "youtube123"))
        };
        // Wait until the leader is inside resolve(), so the waiter below
        // deterministically joins its flight instead of leading itself.
        while !resolver.entered.load(std::sync::atomic::Ordering::SeqCst) {
            std::thread::yield_now();
        }
        let waiter = {
            let (resolver, cache, flight) = (resolver.clone(), cache.clone(), flight.clone());
            std::thread::spawn(move || resolve_cached(&*resolver, &cache, &flight, "youtube123"))
        };
        assert_eq!(leader.join().expect("leader thread"), None);
        assert_eq!(waiter.join().expect("waiter thread"), None);
        assert_eq!(
            resolver.calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the joined group spent one attempt, not one per caller"
        );
        assert_eq!(
            resolve_cached(&*resolver, &cache, &flight, "youtube123"),
            Some(resolved()),
            "a new caller retries and resolves"
        );
        assert_eq!(resolver.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

}
