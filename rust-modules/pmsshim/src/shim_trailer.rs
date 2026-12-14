//! YouTube trailer resolution via the Node child (`js-service/trailer-decipher.js`).
//!
//! The shim owns the HTTP dialect; this module owns only the decipher seam:
//! `youtubeId` → a candidate DASH pair (or the muxed MP4 fallback). It never
//! probes and never serves a `Media`/`Part` — `shim_pms` probes the candidate
//! with `ProbeCache` and only then builds the clip row. Resolution is deferred
//! to the player's first Part request (`shim_pms::trailer_shelf_rows` answers
//! the detail shelf without spawning Node; the first tile is warmed in the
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
//! Design notes (docs/nuvio/ARCHITECTURE.md trailer rule, Node `v16.20.2` floor):
//! - Dependency-injected as `TrailerResolver` so tests use a fake and never
//!   spawn Node. Production resolves through `NodeTrailerResolver`, which
//!   keeps ONE persistent system Node child (`/usr/bin/node`, fallback
//!   `node` on `PATH`) on the shipped script, primed at boot (spawn +
//!   visitor-token mint on a background thread, so no click pays them)
//!   and otherwise spawned lazily on the first resolve: a line-delimited
//!   request/response protocol with a 10 s per-request timeout on the
//!   warm child (expiry kills and respawns it) and a longer cold budget
//!   for the first request after an unprimed spawn — Node boot plus the
//!   visitor probe and player POST can sum past 10 s on a slow set, and
//!   killing the child for it used to refuse the first trailer of a
//!   fresh launch (issue #5). A child respawned after a kill is unprimed
//!   again; its next request is cold. A
//!   transport failure (spawn/write/timeout/desync/disconnect) is
//!   `Transient`, never a negative cache entry: only the child's own
//!   protocol refusal is cached, so the retry click after a cold timeout
//!   resolves on the now-warm child instead of reading the blip back from
//!   a 60 s negative entry. The child caches its YouTube visitor token
//!   across resolves within its 30 s TTL (`VISITOR_TTL_MS` in the child),
//!   which is what makes a warm resolve a single POST instead of a spawn +
//!   a homepage fetch + a POST; the boot prime
//!   ([`TrailerResolver::prime`]) mints that token before any click.
//! - `TrailerCache` holds at most 256 entries: positive answers 30 min
//!   (signed URLs expire in hours, like `ProbeCache`'s 30-min host+path TTL;
//!   a publish walk that fails entirely on open errors evicts its entry
//!   early — see [`ProbeGate::OpenFailed`]),
//!   protocol-refusal negative answers 60 s (a blip must not freeze a
//!   trailer for half an hour). `resolve_cached` wraps the resolver with
//!   `Flight` single-flight, the same loop `meta()` uses for addon fetches.
//! - A protocol `{"ok":false}` is `Refused` (cached); a failed spawn, a
//!   non-zero exit, a timeout, desync or unparseable stdout is `Transient`
//!   (uncached). Either way the caller sees `None` for this attempt —
//!   never an error string with a URL body — and degrades to
//!   thumbnail-only or the next candidate. The URL itself is never logged.

use crate::rating_key::RatingKey;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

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
    /// Ranked DASH fallbacks after `dash` — the child's next pairs, best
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

/// A DASH adaptive pair (video-only + audio-only) the decipher child returns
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
    /// The child's HDR verdict for the video track (its `qualityLabel`
    /// carried "HDR"; absent = SDR). Ranking only — equal-height pairs
    /// prefer HDR inside the child and across candidates in `best_row`;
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
    /// spawn one Node child, not two.
    pub(crate) flight: crate::shim_flight::Flight,
    #[cfg(not(test))]
    pub(crate) warm: Mutex<std::collections::HashSet<RatingKey>>,
    /// The decipher seam. Production is the Node child; tests swap in a fake.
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
/// later retry re-asks the id on the respawned child). The scan settles
/// after [`crate::shim_pms::TRAILER_QUALITY_SCAN`]
/// *resolved* candidates; this bounds the failures it walks through to get
/// there, so two dead ids at the head of a 30-candidate shelf cannot strand a
/// title whose working trailer sits fifth. Decipher stays sequential — the
/// gate exists because concurrent spawns throttle the TV IP into `formats=0`.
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
/// It matches the child's `SEARCH_IDS`, so every id the search answered with is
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
/// answer holds at most twelve short ids (`SEARCH_IDS` in the child), so this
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
            #[cfg(not(test))]
            warm: Mutex::new(std::collections::HashSet::new()),
            resolver: Box::new(NodeTrailerResolver::default_paths()),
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
        // The cap is applied AFTER the claimed filter: the child answers up to
        // SEARCH_IDS ids, and capping first made hits 9-12 unreachable once the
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

    /// Ask the child and cache the answer (empty included).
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
    /// child's ranked order (top pair, then `dash_alternates`): the first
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
        let youtube_id = candidate.youtube_id.as_str();
        // Ranked DASH pairs, best first: the top pair, then the child's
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
                    // failure — the JS child returns a first pair whose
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
            let muxed_url = resolved
                .muxed_url
                .clone()
                .unwrap_or_else(|| resolved.url.clone());
            if muxed_url.is_empty() {
                if saw_open_failure {
                    self.evict_dead_urls(parent, youtube_id);
                }
                return None;
            }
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
        let muxed_url = resolved
            .muxed_url
            .clone()
            .unwrap_or_else(|| resolved.url.clone());
        if muxed_url.is_empty() {
            return None;
        }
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

/// One decipher attempt's verdict. `Refused` is the child's own protocol
/// answer (`ok:false` — age gate, bot wall, no formats): the id is refused
/// for the negative-cache TTL and the shelf walks to the next candidate.
/// `Transient` is a transport failure (spawn, write, timeout, desync, a
/// child that exited): it says nothing about the id, so `resolve_cached`
/// must not cache it — caching it froze a cold-start blip into a 60 s
/// refusal that even the viewer's retry click read back (issue #5).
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

    /// Boot prime: spawn the decipher child and mint its visitor token
    /// now, in the background, so the first trailer click pays neither —
    /// spawn + probe otherwise sit inside that click's latency (and, on
    /// a slow set, past the warm budget: issue #5). Default no-op (test
    /// fakes, `NullTrailerResolver`). Any failure is silent: the first
    /// real resolve falls back to the cold path exactly as before prime
    /// existed. Called once at startup on its own thread; the process
    /// decipher gate serializes it against resolves.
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
    /// resolves at this height, so a 1080p-only set does not pay a second Node
    /// spawn looking for a 4K track it cannot decode. `0` (the default, and
    /// every test fake) makes the scan settle on the first DASH candidate.
    fn max_height(&self) -> i64 {
        0
    }
}

/// Always `Refused`. The default in tests and on hosts without Node/script.
pub struct NullTrailerResolver;

impl TrailerResolver for NullTrailerResolver {
    fn resolve(&self, _youtube_id: &str) -> ResolveOutcome {
        ResolveOutcome::Refused
    }
}

/// Persistent decipher child: system `/usr/bin/node` + the shipped
/// `js-service/trailer-decipher.js`, primed at boot (spawn + visitor
/// token on a background thread) and kept for the process (its lifetime
/// bounded by the stdin pipe — see `spawn_persistent`); if the prime
/// never ran or the child died, the first resolve spawns it lazily as
/// before. The resident Node is the accepted cost of not
/// re-spawning + re-fetching per title; the OOM guard behind the TV RSS
/// gate is the one-child-at-a-time gate above.
/// How long an id YouTube refused anonymously (`LOGIN_REQUIRED`, the
/// age-restricted red-band case) is skipped. Six hours is long enough that a
/// browsing session never re-asks, short enough that a friendlier copy (or a
/// changed policy) is picked up the same evening.
const BLOCK_TTL: Duration = Duration::from_secs(6 * 60 * 60);

/// The prime's total budget (spawn + wait, from prime entry): the shorter
/// of the cold budget and 10 s. The prime's legs are a strict subset of a
/// cold resolve's (spawn + visitor probe, no player POST), so it never
/// needs the full cold budget — and capping it bounds the stack a click
/// queued behind a hung prime can hit (prime wait + its own cold resolve
/// against the /decision client's 30 s deadline).
fn prime_budget(cold_timeout: Duration) -> Duration {
    cold_timeout.min(Duration::from_secs(10))
}

pub struct NodeTrailerResolver {
    node: String,
    script: PathBuf,
    /// Per-request budget on the warm child.
    timeout: Duration,
    /// Per-request budget for the first request after an unprimed spawn:
    /// Node boot is inside it, and the child's cold legs (visitor probe
    /// POST, player POST) sum past the warm budget on a slow set.
    /// Killing that first request at the warm budget refused the fresh
    /// launch's first trailer even though the same resolve succeeds
    /// seconds later on the respawned child (issue #5). The boot prime
    /// normally makes the first click take the warm budget instead;
    /// this remains the net for respawns after a kill.
    cold_timeout: Duration,
    /// Ids YouTube will not serve to any anonymous client. Re-asking costs a
    /// decipher round-trip and answers the same `LOGIN_REQUIRED`, so the shim remembers
    /// and walks straight to the title's next trailer candidate.
    blocked: Mutex<HashMap<String, Instant>>,
    /// What THIS SoC decodes, handed to the child as `PLX_TRAILER_CODECS` /
    /// `PLX_TRAILER_MAXH`: the resolver must not pick a 2160p VP9 track on a
    /// set whose codec table has no VP9 row. The order is the preference
    /// (av1, vp9, h264 — see `with_device_limits`); the child ranks its
    /// pairs by it and the shim walks them on refusal.
    codecs: String,
    max_height: u32,
    /// The persistent decipher child, spawned on first use. Always touched
    /// under the process-wide decipher gate, which serializes resolves, so
    /// request/response pairs can never interleave on the pipe.
    child: Mutex<Option<PersistentChild>>,
    /// Request sequence numbers echoed by the child, so a desync (a late
    /// answer to a request this process already gave up on) is detected
    /// instead of being read as the current resolve's answer.
    seq: AtomicU64,
}

impl NodeTrailerResolver {
    pub fn new(node: String, script: PathBuf) -> NodeTrailerResolver {
        NodeTrailerResolver {
            node,
            script,
            timeout: Duration::from_secs(10),
            cold_timeout: Duration::from_secs(20),
            blocked: Mutex::new(HashMap::new()),
            codecs: "h264".to_string(),
            max_height: 1080,
            child: Mutex::new(None),
            seq: AtomicU64::new(1),
        }
    }

    /// Limit the child to what this television's codec table (`devcaps`) can
    /// decode. Preference order is av1, then vp9, then h264 (least bits
    /// first), listing only codecs the device's own table lists; h264 is
    /// always listed (every webOS SoC has it), just last. The child returns
    /// its pairs ranked in this order and `publish_trailer` walks them on
    /// refusal, so the preference is a ranking, not a single point of
    /// failure.
    pub fn with_device_limits(mut self) -> NodeTrailerResolver {
        let caps = plx_os::devcaps::caps();
        let mut codecs: Vec<&str> = Vec::new();
        let mut max_height = caps.h264_row.1;
        if caps.av1 {
            codecs.push("av1");
            max_height = max_height.max(caps.av1_row.1);
        }
        if caps.vp9 {
            codecs.push("vp9");
            max_height = max_height.max(caps.vp9_row.1);
        }
        codecs.push("h264");
        // YouTube's own ceiling; a 8K row in a device table is not a reason to
        // ask for more than the service publishes.
        if max_height == 0 {
            max_height = 1080;
        }
        self.codecs = codecs.join(",");
        self.max_height = max_height.min(2160).max(1080);
        plx_base::eventlog::log(&format!(
            "trailer: child quality ceiling {}p, codecs {} (device table)",
            self.max_height, self.codecs
        ));
        self
    }

    /// Production paths: absolute `/usr/bin/node` first (the jail's `PATH`
    /// may not carry Node even though the binary exists), `node` fallback;
    /// script discovered beside the running binary (`js-service/…` under
    /// `app_dir`), else relative `js-service/trailer-decipher.js`.
    pub fn default_paths() -> NodeTrailerResolver {
        let node = if std::path::Path::new("/usr/bin/node").is_file() {
            "/usr/bin/node".to_string()
        } else {
            "node".to_string()
        };
        let script = std::env::current_exe()
            .ok()
            .and_then(|exe| {
                exe.parent()
                    .map(|p| p.join("js-service/trailer-decipher.js"))
            })
            .filter(|p| p.is_file())
            .unwrap_or_else(|| PathBuf::from("js-service/trailer-decipher.js"));
        NodeTrailerResolver::new(node, script).with_device_limits()
    }
}

impl NodeTrailerResolver {
    /// One line request → one answer line through the persistent child, under
    /// the process-wide decipher gate and its pacing. `label` only names the
    /// request in log lines (the youtube id, or the search query).
    ///
    /// `None` is a TRANSIENT transport outcome — a spawn refusal, a write
    /// failure, a timeout, a desync, or a child that exited twice — never a
    /// protocol refusal, so no caller caches it. Two attempts: a child that
    /// died while idle (or was killed by an earlier timeout) is replaced and
    /// the request retried once. A timeout kills without retrying (the caller
    /// walks to its next candidate, exactly as a timed-out spawn used to). One
    /// deadline bounds the whole call: each attempt's wait is capped at what
    /// remains of the first attempt's budget, so a disconnect retry after a
    /// long wait cannot stack a second full budget (and blow the /decision
    /// client's own 30 s deadline) behind the first.
    /// `mark_resolved_on_ok` records a resolve answer as the child's warmth while
    /// the child lock is still held. Marking it AFTER the exchange (the first cut)
    /// let a concurrent request see an unprimed child, replace it, and then have
    /// the late mark applied to the replacement — the next resolve then took the
    /// warm budget with no minted visitor token (the issue-#5 cold-kill shape).
    fn exchange(&self, request: &Value, label: &str, mark_resolved_on_ok: bool) -> Option<String> {
        // Pace youtubei: one decipher request at a time, >=300ms between starts.
        // Hold the gate across the request so browsing bursts cannot run N
        // concurrent decipher POST pairs and throttle the TV IP into
        // `formats=0`. The gap is kept while holding the lock.
        let mut gate = decipher_gate().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(last) = *gate {
            let elapsed = last.elapsed();
            let gap = Duration::from_millis(300);
            if elapsed < gap {
                std::thread::sleep(gap - elapsed);
            }
        }
        *gate = Some(Instant::now());
        // `_gate` holds the lock until this function returns (drop at scope
        // end), serializing all decipher starts process-wide.
        let _gate = gate;
        let seq = request.get("id").and_then(Value::as_u64);
        let text = request.to_string();
        let mut slot = self.child.lock().unwrap_or_else(|e| e.into_inner());
        let mut deadline: Option<Instant> = None;
        for attempt in 0..2 {
            // The first request after an unprimed spawn gets the cold
            // budget: Node boot plus the visitor probe and player POST
            // sum past the warm 10 s on a slow set, and the timeout used
            // to kill exactly that first resolve of a fresh launch. The
            // boot prime (spawn + token) or a resolve that minted the
            // token makes the child warm; a child whose answer came from
            // a fallback branch without ever minting its visitor token
            // is still cold on the next request.
            let fresh = match &*slot {
                None => true,
                Some(child) => !child.answered_resolved && !child.token_primed,
            };
            if fresh {
                match spawn_persistent(&self.node, &self.script, &self.codecs, self.max_height) {
                    Ok(p) => *slot = Some(p),
                    Err(reason) => {
                        plx_base::eventlog::log(&format!(
                            "trailer: decipher child spawn failed ({label}) — {reason}"
                        ));
                        // A spawn refused under boot-burst fork pressure can
                        // succeed moments later; spend the second attempt on
                        // it instead of refusing the id outright.
                        if attempt == 0 {
                            std::thread::sleep(Duration::from_millis(250));
                            continue;
                        }
                        return None;
                    }
                }
            }
            let budget = if fresh { self.cold_timeout } else { self.timeout };
            let until = *deadline.get_or_insert_with(|| Instant::now() + budget);
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let child = slot.as_mut().expect("just spawned");
                let excerpt = child.kill();
                *slot = None;
                plx_base::eventlog::log(&format!(
                    "trailer: decipher child budget exhausted ({label}) stderr={}",
                    log_excerpt(&excerpt)
                ));
                return None;
            }
            let child = slot.as_mut().expect("just spawned");
            if let Err(error) = writeln!(child.stdin, "{text}").and_then(|()| child.stdin.flush()) {
                let excerpt = child.kill();
                *slot = None;
                plx_base::eventlog::log(&format!(
                    "trailer: decipher child write failed ({label}) — {error} \
                     stderr={}",
                    log_excerpt(&excerpt)
                ));
                if attempt == 0 {
                    continue;
                }
                return None;
            }
            match child.lines.recv_timeout(remaining) {
                Ok(line) => {
                    let echoed = serde_json::from_str::<Value>(line.as_str())
                        .ok()
                        .and_then(|v| v.get("id").and_then(|x| x.as_u64()));
                    if echoed != seq {
                        let excerpt = child.kill();
                        *slot = None;
                        plx_base::eventlog::log(&format!(
                            "trailer: decipher child desync ({label}) — answer id {echoed:?}, \
                             expected {seq:?}; respawning stderr={}",
                            log_excerpt(&excerpt)
                        ));
                        return None;
                    }
                    if mark_resolved_on_ok && parse_resolved(&line).is_some() {
                        child.answered_resolved = true;
                    }
                    return Some(line);
                }
                Err(RecvTimeoutError::Timeout) => {
                    let excerpt = child.kill();
                    *slot = None;
                    plx_base::eventlog::log(&format!(
                        "trailer: decipher child timeout ({label}) after {}ms \
                         stderr={}",
                        remaining.as_millis(),
                        log_excerpt(&excerpt)
                    ));
                    return None;
                }
                Err(RecvTimeoutError::Disconnected) => {
                    let excerpt = child.kill();
                    *slot = None;
                    plx_base::eventlog::log(&format!(
                        "trailer: decipher child exited ({label}) stderr={}",
                        log_excerpt(&excerpt)
                    ));
                    if attempt == 0 {
                        continue;
                    }
                    return None;
                }
            }
        }
        None
    }

}

impl TrailerResolver for NodeTrailerResolver {
    fn resolve(&self, youtube_id: &str) -> ResolveOutcome {
        if youtube_id.is_empty() || self.is_blocked(youtube_id) {
            return ResolveOutcome::Refused;
        }
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let request = json!({"id": seq, "youtubeId": youtube_id});
        let Some(line) = self.exchange(&request, youtube_id, true) else {
            return ResolveOutcome::Transient;
        };
        self.answer(&line, youtube_id)
    }

    /// The title search behind the age-gate fallback: one innertube search,
    /// under the same process-wide gate and pacing as a resolve (a burst of
    /// searches throttles the TV's IP exactly as a burst of players does).
    /// The ids are returned in the answer's own relevance order; an empty
    /// answer is a fallback that found nothing, never an error the caller
    /// has to tell apart from "no fallback".
    fn search(&self, query: &str) -> Option<Vec<SearchHit>> {
        let query = query.trim();
        if query.is_empty() {
            return None;
        }
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let request = json!({"id": seq, "search": query});
        // The label is the query itself: a failed search is otherwise
        // indistinguishable from a failed resolve in the log, and the query
        // is the title the viewer already sees.
        let label = format!("search {query}");
        // A search is not a resolve: it must not mark the child warm, because it
        // may have spawned it without minting the visitor token.
        // None = the transport failed (timeout, desync, spawn); Some(empty) = the
        // search answered and had nothing. The caller caches only the second.
        let line = self.exchange(&request, &label, false)?;
        let value = serde_json::from_str::<Value>(&line).ok()?;
        if value.get("ok").and_then(Value::as_bool) != Some(true) {
            plx_base::eventlog::log(&format!(
                "trailer: {query} search refused — {}",
                value
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("no reason")
            ));
            return Some(Vec::new());
        }
        // `videos` carries the upload's title; a child that only answers `ids`
        // (or a title-less renderer) still resolves, with an empty title.
        if let Some(rows) = value.get("videos").and_then(Value::as_array) {
            return Some(
                rows.iter()
                    .filter_map(|row| {
                        let id = row.get("id").and_then(Value::as_str)?.to_string();
                        (!id.is_empty()).then(|| SearchHit {
                            youtube_id: id,
                            title: row
                                .get("title")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                        })
                    })
                    .collect(),
            );
        }
        Some(
            value
                .get("ids")
                .and_then(Value::as_array)
                .map(|rows| {
                    rows.iter()
                        .filter_map(Value::as_str)
                        .filter(|id| !id.is_empty())
                        .map(|id| SearchHit {
                            youtube_id: id.to_string(),
                            title: String::new(),
                        })
                        .collect()
                })
                .unwrap_or_default(),
        )
    }

    fn prime(&self) {
        // Same gate + pacing as a resolve: one decipher at a time, and a
        // resolve that arrives mid-prime waits here, then rides the
        // minted token instead of paying spawn + probe itself.
        let mut gate = decipher_gate().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(last) = *gate {
            let elapsed = last.elapsed();
            let gap = Duration::from_millis(300);
            if elapsed < gap {
                std::thread::sleep(gap - elapsed);
            }
        }
        *gate = Some(Instant::now());
        let _gate = gate;
        // The budget clock starts once the gate is ours (spawn included);
        // time queued behind another decipher is that waiter's own wait,
        // exactly as a resolve's deadline starts after gate acquisition.
        let started = Instant::now();
        let mut slot = self.child.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(child) = slot.as_ref() {
            if child.answered_resolved || child.token_primed {
                return;
            }
        }
        if slot.is_none() {
            match spawn_persistent(&self.node, &self.script, &self.codecs, self.max_height) {
                Ok(p) => *slot = Some(p),
                Err(reason) => {
                    // Silent by design: the first real resolve retries
                    // the spawn on the cold path, exactly as pre-prime.
                    plx_base::eventlog::log(&format!("trailer: prime spawn failed — {reason}"));
                    return;
                }
            }
        }
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let request = json!({"id": seq, "prime": true}).to_string();
        let child = slot.as_mut().expect("just spawned");
        if let Err(error) = writeln!(child.stdin, "{request}").and_then(|()| child.stdin.flush()) {
            let excerpt = child.kill();
            *slot = None;
            plx_base::eventlog::log(&format!(
                "trailer: prime write failed — {error} stderr={}",
                log_excerpt(&excerpt)
            ));
            return;
        }
        let budget = prime_budget(self.cold_timeout);
        let remaining = budget.saturating_sub(started.elapsed());
        match child.lines.recv_timeout(remaining) {
            Ok(line) => {
                let parsed = serde_json::from_str::<Value>(line.as_str()).ok();
                let echoed = parsed
                    .as_ref()
                    .and_then(|v| v.get("id"))
                    .and_then(|x| x.as_u64());
                if echoed != Some(seq) {
                    let excerpt = child.kill();
                    *slot = None;
                    plx_base::eventlog::log(&format!(
                        "trailer: prime desync — answer id {echoed:?}, expected {seq} \
                         stderr={}",
                        log_excerpt(&excerpt)
                    ));
                    return;
                }
                let primed = parsed
                    .as_ref()
                    .and_then(|v| v.get("ok"))
                    .and_then(|x| x.as_bool())
                    .unwrap_or(false)
                    && parsed
                        .and_then(|v| v.get("primed").and_then(|x| x.as_bool()))
                        .unwrap_or(false);
                if primed {
                    child.token_primed = true;
                    plx_base::eventlog::log(
                        "trailer: decipher primed (child spawned, visitor token minted)",
                    );
                } else {
                    // No token was minted, so this child has nothing the
                    // next resolve needs: kill it now rather than holding
                    // an idle Node resident and letting the resolve's
                    // fresh-spawn overwrite pay a second boot anyway.
                    let excerpt = child.kill();
                    *slot = None;
                    plx_base::eventlog::log(&format!(
                        "trailer: prime refused by child — first resolve respawns cold \
                         stderr={}",
                        log_excerpt(&excerpt)
                    ));
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                let excerpt = child.kill();
                *slot = None;
                plx_base::eventlog::log(&format!(
                    "trailer: prime timeout after {}ms stderr={}",
                    budget.as_millis(),
                    log_excerpt(&excerpt)
                ));
            }
            Err(RecvTimeoutError::Disconnected) => {
                let excerpt = child.kill();
                *slot = None;
                plx_base::eventlog::log(&format!(
                    "trailer: prime child exited stderr={}",
                    log_excerpt(&excerpt)
                ));
            }
        }
    }

    fn blocked(&self, youtube_id: &str) -> bool {
        self.blocked_id(youtube_id)
    }

    fn max_height(&self) -> i64 {
        self.max_height as i64
    }
}

impl NodeTrailerResolver {
    /// One protocol answer from the live child: parse it, log it, and apply
    /// the age-gate block on a `login_required` refusal. A non-ok answer is
    /// a valid protocol reply — the child stays up.
    fn answer(&self, line: &str, youtube_id: &str) -> ResolveOutcome {
        if let Some(resolved) = parse_resolved(line) {
            plx_base::eventlog::log(&format!(
                "trailer: node resolved (youtube={youtube_id} itag={} height={})",
                resolved.itag, resolved.height
            ));
            return ResolveOutcome::Resolved(resolved);
        }
        // A parseable `ok:false` refusal carries its error string. Anything
        // else that reached here (malformed success, protocol drift) says
        // nothing about the id: Transient, uncached, retried next click.
        let Some(err) = extract_error(line) else {
            plx_base::eventlog::log(&format!(
                "trailer: node answer unparseable (youtube={youtube_id}, {} bytes)",
                line.len()
            ));
            return ResolveOutcome::Transient;
        };
        plx_base::eventlog::log(&format!(
            "trailer: node returned non-ok (youtube={youtube_id}): {err}"
        ));
        if err.starts_with("login_required") {
            // Every anonymous client (VISIONOS, IOS, ANDROID, TV, WEB) answers
            // "Sign in to confirm your age" for a red-band video; no client
            // identity fixes that, so mark the id and let the caller try the
            // title's next trailer instead of asking Node for it again.
            self.block(youtube_id);
            plx_base::eventlog::log(&format!(
                "trailer: youtube id is not anonymously playable (youtube={youtube_id}) \
                 — skipping it for 6h"
            ));
        }
        ResolveOutcome::Refused
    }

    fn blocked_id(&self, youtube_id: &str) -> bool {
        self.is_blocked(youtube_id)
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
}

/// The persistent decipher child: one Node process speaking the line
/// protocol in `trailer-decipher.js` (`PLX_TRAILER_PERSISTENT=1`). Stdout
/// lines arrive on a reader thread into `lines` (a closed channel is the
/// child-is-gone signal); stderr is drained by the usual capped reader so
/// a chatty child can never block on a full pipe and its excerpt survives
/// to the log when it is killed. `Err` from [`spawn_persistent`] carries a
/// short, URL-free reason, because every silent `None` used to leave a TV
/// run unable to tell a missing binary from a 403 from YouTube.
struct PersistentChild {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
    err_reader: Option<std::thread::JoinHandle<String>>,
    /// True once this child has answered a resolve successfully. Until
    /// then its next request still pays cold legs (a first answer served
    /// by a fallback branch may never have minted the visitor token), so
    /// it keeps the cold budget.
    answered_resolved: bool,
    /// True once the boot prime minted this child's visitor token. The
    /// next resolve is then a single player POST — warm legs — so it
    /// takes the warm budget even though no resolve has answered yet.
    token_primed: bool,
}

impl Drop for PersistentChild {
    /// Kill + reap on drop, not just stdin-EOF: teardown paths that drop the
    /// resolver mid-process (tests, shim shutdown) must not leave the child
    /// draining around its keep-alive sockets until process exit. After an
    /// explicit `kill()` this is a no-op error pair.
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl PersistentChild {
    /// Kill and reap the child, returning its kept stderr for the log.
    fn kill(&mut self) -> String {
        let _ = self.child.kill();
        let _ = self.child.wait();
        join_pipe_reader(self.err_reader.take())
    }
}

fn spawn_persistent(
    node: &str,
    script: &PathBuf,
    codecs: &str,
    max_height: u32,
) -> Result<PersistentChild, String> {
    let mut cmd = Command::new(node);
    cmd.env("PLX_TRAILER_CODECS", codecs)
        .env("PLX_TRAILER_MAXH", max_height.to_string())
        .env("PLX_TRAILER_PERSISTENT", "1")
        .arg(script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_remove("LD_PRELOAD");
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Match boot.rs (start_p2p_service_inner): the expected ppid after
        // fork is THIS process's pid, not `getppid()` before spawn. Using
        // `getppid()` here makes the hook fire on every successful fork
        // and Rust reports it as EINVAL (os error 22) — the TV resolver
        // miss this fixes.
        let expected_ppid = std::process::id() as libc::pid_t;
        unsafe {
            cmd.pre_exec(move || {
                if libc::getppid() != expected_ppid {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Other,
                        "parent died",
                    ));
                }
                Ok(())
            });
        }
        // No PR_SET_PDEATHSIG: it fires on the death of the parent THREAD,
        // and resolves run on transient warm/request threads — measured on
        // the television 2026-12-11, the persistent child died between
        // titles (10 spawns, 9 broken pipes) while surviving within one.
        // The child's lifetime is instead bounded by its stdin pipe: this
        // process's death closes the write end, the child's readline ends,
        // and it exits. Shutdown drops the same pipe the long way round.
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("spawn {node} {script:?}: {e}"))?;
    // Log which binary/script we actually tried, so a `/usr/bin/node` vs
    // PATH fallback, or a wrong script path, is visible on the TV. Once per
    // spawn, not per resolve: the child now outlives a resolve.
    plx_base::eventlog::log(&format!(
        "trailer: decipher child spawning (node={node} script={})",
        script.display()
    ));
    let stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");
    let err_reader = child.stderr.take().map(spawn_pipe_reader);
    let (tx, lines) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if tx.send(line.clone()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    Ok(PersistentChild {
        child,
        stdin,
        lines,
        err_reader,
        answered_resolved: false,
        token_primed: false,
    })
}

/// Bytes of a Node child's stdout/stderr kept for the log and the parse.
/// Past this the reader drains and discards (see `spawn_pipe_reader`); the
/// decipher answer is one JSON line, so this is generous headroom, not a
/// bound on any list the viewer reaches.
const NODE_PIPE_KEEP_BYTES: usize = 1024 * 1024;

/// Spawn the thread that drains one child pipe to EOF, keeping the first
/// `NODE_PIPE_KEEP_BYTES` and discarding the rest. Discarding (not stopping)
/// matters: a reader that stopped at the kept prefix would refill the pipe
/// buffer and block the child exactly as having no reader does.
fn spawn_pipe_reader<R: Read + Send + 'static>(mut pipe: R) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut kept: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    let room = NODE_PIPE_KEEP_BYTES.saturating_sub(kept.len());
                    let take = room.min(n);
                    if take > 0 {
                        kept.extend_from_slice(&chunk[..take]);
                    }
                }
                Err(_) => break,
            }
        }
        String::from_utf8_lossy(&kept).into_owned()
    })
}

fn join_pipe_reader(reader: Option<std::thread::JoinHandle<String>>) -> String {
    reader
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default()
}

/// Truncate a child output excerpt for the event log: control runs collapse,
/// over-long text is cut. Never call this on a line containing a signed URL.
fn log_excerpt(s: &str) -> String {
    let one_line: String = s
        .trim()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if one_line.len() > 300 {
        format!("{}…", &one_line[..300])
    } else {
        one_line
    }
}

/// The `"error":"…"` field the decipher child answers with on `ok:false`
/// (e.g. `http 403`, `no muxed mp4 (formats=0)`). `None` when stdout is not
/// that shape — the caller logs the byte count instead of the raw body,
/// because a success body carries a signed URL that must never be logged.
fn extract_error(stdout: &str) -> Option<String> {
    let line = stdout.lines().map(str::trim).find(|l| !l.is_empty())?;
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    value
        .get("error")
        .and_then(|v| v.as_str())
        .map(str::to_string)
}

/// One `{video, audio}` pair object from the child → [`DashInfo`], under
/// the same https-URL rule the top pair has always had. `None` = malformed;
/// the caller decides whether that kills the resolve (the top pair) or
/// just the entry (an alternate).
fn dash_info_from(
    video: &serde_json::Value,
    audio: &serde_json::Value,
    duration_ms: i64,
) -> Option<DashInfo> {
    let vurl = video.get("url").and_then(|v| v.as_str())?;
    let aurl = audio.get("url").and_then(|v| v.as_str())?;
    if !(vurl.starts_with("https://")
        && vurl.contains('.')
        && aurl.starts_with("https://")
        && aurl.contains('.'))
    {
        return None;
    }
    let range = |o: &serde_json::Value, key: &str| -> (i64, i64) {
        (
            o.get(key)
                .and_then(|r| r.get("start"))
                .and_then(|v| v.as_i64())
                .unwrap_or(0),
            o.get(key)
                .and_then(|r| r.get("end"))
                .and_then(|v| v.as_i64())
                .unwrap_or(0),
        )
    };
    let video_range = video.get("range")?;
    let audio_range = audio.get("range")?;
    Some(DashInfo {
        video_url: vurl.to_string(),
        audio_url: aurl.to_string(),
        video_itag: video.get("itag").and_then(|v| v.as_i64()).unwrap_or(0),
        audio_itag: audio.get("itag").and_then(|v| v.as_i64()).unwrap_or(140),
        width: video.get("width").and_then(|v| v.as_i64()).unwrap_or(0),
        height: video.get("height").and_then(|v| v.as_i64()).unwrap_or(0),
        fps: video.get("fps").and_then(|v| v.as_i64()).unwrap_or(0),
        hdr: video.get("hdr").and_then(|v| v.as_bool()).unwrap_or(false),
        video_mime: video
            .get("mime")
            .and_then(|v| v.as_str())
            .unwrap_or("video/mp4")
            .to_string(),
        audio_mime: audio
            .get("mime")
            .and_then(|v| v.as_str())
            .unwrap_or("audio/mp4")
            .to_string(),
        video_bitrate: video.get("bitrate").and_then(|v| v.as_i64()).unwrap_or(0),
        audio_bitrate: audio.get("bitrate").and_then(|v| v.as_i64()).unwrap_or(0),
        video_init: range(video_range, "init"),
        video_index: range(video_range, "index"),
        audio_init: range(audio_range, "init"),
        audio_index: range(audio_range, "index"),
        duration_ms,
    })
}

/// Parse the child's single JSON line. `kind":"dash"` → a DASH pair;
/// `kind":"muxed"` (or legacy no-kind) → a single URL. Only `ok:true` with
/// an `https://` URL is a candidate; everything else is `None`.
fn parse_resolved(stdout: &str) -> Option<TrailerResolved> {
    let line = stdout.lines().map(str::trim).find(|l| !l.is_empty())?;
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    if value.get("ok").and_then(|v| v.as_bool()) != Some(true) {
        return None;
    }
    let kind = value
        .get("kind")
        .and_then(|v| v.as_str())
        .unwrap_or("muxed");
    if kind == "dash" {
        let duration_ms = value
            .get("durationSec")
            .and_then(|v| v.as_i64())
            .unwrap_or(0)
            * 1000;
        let top = dash_info_from(value.get("video")?, value.get("audio")?, duration_ms)?;
        let height = top.height;
        let url = top.video_url.clone();
        let itag = top.video_itag;
        // Ranked fallbacks the shim walks on a probe/tail refusal. A
        // malformed entry is skipped, never fatal: the top pair already
        // parsed, and one bad alternate must not demote the whole trailer.
        let dash_alternates: Vec<DashInfo> = value
            .get("alternates")
            .and_then(|v| v.as_array())
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|entry| match (entry.get("video"), entry.get("audio")) {
                        (Some(video), Some(audio)) => dash_info_from(video, audio, duration_ms),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        let muxed = value.get("muxed");
        let muxed_url = muxed
            .and_then(|m| m.get("url"))
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let muxed_itag = muxed
            .and_then(|m| m.get("itag"))
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let muxed_height = muxed
            .and_then(|m| m.get("height"))
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        return Some(TrailerResolved {
            url,
            itag,
            height,
            is_dash: true,
            dash: Some(top),
            dash_alternates,
            muxed_url,
            muxed_itag,
            muxed_height,
        });
    }
    let url = value.get("url").and_then(|v| v.as_str())?;
    if !(url.starts_with("https://") && url.contains('.')) {
        return None;
    }
    let itag = value.get("itag").and_then(|v| v.as_i64()).unwrap_or(0);
    let height = value.get("height").and_then(|v| v.as_i64()).unwrap_or(0);
    Some(TrailerResolved {
        url: url.to_string(),
        itag,
        height,
        is_dash: false,
        dash: None,
        dash_alternates: Vec::new(),
        muxed_url: Some(url.to_string()),
        muxed_itag: itag,
        muxed_height: height,
    })
}

const POS_TTL: Duration = Duration::from_secs(30 * 60);

/// Process-wide decipher pacer: one decipher request at a time, 300 ms gap.
/// Browsing bursts trigger N concurrent youtubei POSTs (2 per title) and
/// YouTube throttles the TV IP into `formats=0`; serializing here keeps the
/// decipher reliable without changing the per-ID single-flight.
/// Production-only: the fake resolver in tests bypasses `NodeTrailerResolver`.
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
            // each), so browsing back paid a fresh Node spawn for each trailer.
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
/// respawned child, instead of every caller inside the minute reading the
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

    /// The other half of the split: the child's own protocol refusal is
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

    /// The cold budget applies to the first request after a spawn only:
    /// a child answering slower than the warm budget resolves cold, then
    /// times out warm on the very next request. Regression for the
    /// selection the shared stub test masks by setting both budgets equal.
    #[test]
    fn cold_budget_covers_first_request_after_spawn_only() {
        if std::process::Command::new("node")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let dir = std::env::temp_dir().join(format!("plx-trailer-cold-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("stub dir");
        let script = dir.join("stub.js");
        std::fs::write(
            &script,
            r##"
const readline = require('readline');
const rl = readline.createInterface({ input: process.stdin });
rl.on('line', (line) => {
  const req = JSON.parse(line);
  setTimeout(() => {
    const video = { url: 'https://example.com/v', itag: 401, width: 3840, height: 1080, fps: 24, mime: 'video/mp4; codecs="av01.0.12M.08"', bitrate: 8000000, range: { init: { start: 0, end: 10 }, index: { start: 11, end: 20 }, contentLength: 1000000 } };
    const audio = { url: 'https://example.com/a', itag: 140, mime: 'audio/mp4; codecs="mp4a.40.2"', bitrate: 128000, range: { init: { start: 0, end: 10 }, index: { start: 11, end: 20 }, contentLength: 1000000 } };
    process.stdout.write(JSON.stringify({ id: req.id, ok: true, kind: 'dash', video, audio, durationSec: 10 }) + '\n');
  }, 700);
});
"##,
        )
        .expect("stub script");
        let mut resolver = NodeTrailerResolver::new("node".to_string(), script);
        resolver.timeout = Duration::from_millis(200);
        resolver.cold_timeout = Duration::from_secs(5);
        assert!(
            matches!(resolver.resolve("abc1234567"), ResolveOutcome::Resolved(_)),
            "the first (fresh) request gets the cold budget"
        );
        assert_eq!(
            resolver.resolve("def9876543"),
            ResolveOutcome::Transient,
            "the second (warm) request is capped by the warm budget"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Boot prime pays the spawn + visitor-token legs ahead of any click:
    /// after a successful prime the first real resolve takes the *warm*
    /// budget (the stub's 700 ms answer times out warm but resolves
    /// cold). A prime against a missing binary is a silent no-op — the
    /// resolve after it falls back to the cold spawn path.
    #[test]
    fn prime_makes_first_resolve_warm_and_missing_node_prime_is_noop() {
        if std::process::Command::new("node")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let dir = std::env::temp_dir().join(format!("plx-trailer-prime-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("stub dir");
        let script = dir.join("stub.js");
        std::fs::write(
            &script,
            r##"
const readline = require('readline');
const rl = readline.createInterface({ input: process.stdin });
rl.on('line', (line) => {
  const req = JSON.parse(line);
  if (req.prime) {
    process.stdout.write(JSON.stringify({ id: req.id, ok: true, primed: true }) + '\n');
    return;
  }
  setTimeout(() => {
    const video = { url: 'https://example.com/v', itag: 401, width: 3840, height: 1080, fps: 24, mime: 'video/mp4; codecs="av01.0.12M.08"', bitrate: 8000000, range: { init: { start: 0, end: 10 }, index: { start: 11, end: 20 }, contentLength: 1000000 } };
    const audio = { url: 'https://example.com/a', itag: 140, mime: 'audio/mp4; codecs="mp4a.40.2"', bitrate: 128000, range: { init: { start: 0, end: 10 }, index: { start: 11, end: 20 }, contentLength: 1000000 } };
    process.stdout.write(JSON.stringify({ id: req.id, ok: true, kind: 'dash', video, audio, durationSec: 10 }) + '\n');
  }, 700);
});
"##,
        )
        .expect("stub script");
        let mut resolver = NodeTrailerResolver::new("node".to_string(), script);
        resolver.timeout = Duration::from_millis(200);
        resolver.cold_timeout = Duration::from_secs(5);
        resolver.prime();
        assert_eq!(
            resolver.resolve("abc1234567"),
            ResolveOutcome::Transient,
            "a primed child is warm: the 700 ms answer exceeds the warm budget"
        );
        let _ = std::fs::remove_dir_all(&dir);

        let dead = NodeTrailerResolver::new(
            "/nonexistent/node-plx-test".to_string(),
            std::path::PathBuf::from("js-service/trailer-decipher.js"),
        );
        dead.prime();
        let started = Instant::now();
        assert_eq!(dead.resolve("abc1234567"), ResolveOutcome::Transient);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "prime + cold resolve against a missing binary must not hang: {:?}",
            started.elapsed()
        );
    }

    /// A refused prime minted no token: the child is dropped and the next
    /// resolve takes the cold path (700 ms answer resolves inside the
    /// cold budget, where a wrongly-warm child would time out warm).
    #[test]
    fn prime_refused_then_resolve_takes_cold_path() {
        if std::process::Command::new("node")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let dir = std::env::temp_dir().join(format!("plx-trailer-prime-refused-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("stub dir");
        let script = dir.join("stub.js");
        std::fs::write(
            &script,
            r##"
const readline = require('readline');
const rl = readline.createInterface({ input: process.stdin });
rl.on('line', (line) => {
  const req = JSON.parse(line);
  if (req.prime) {
    process.stdout.write(JSON.stringify({ id: req.id, ok: false, error: 'prime failed', primed: false }) + '\n');
    return;
  }
  setTimeout(() => {
    const video = { url: 'https://example.com/v', itag: 401, width: 3840, height: 1080, fps: 24, mime: 'video/mp4; codecs="av01.0.12M.08"', bitrate: 8000000, range: { init: { start: 0, end: 10 }, index: { start: 11, end: 20 }, contentLength: 1000000 } };
    const audio = { url: 'https://example.com/a', itag: 140, mime: 'audio/mp4; codecs="mp4a.40.2"', bitrate: 128000, range: { init: { start: 0, end: 10 }, index: { start: 11, end: 20 }, contentLength: 1000000 } };
    process.stdout.write(JSON.stringify({ id: req.id, ok: true, kind: 'dash', video, audio, durationSec: 10 }) + '\n');
  }, 700);
});
"##,
        )
        .expect("stub script");
        let mut resolver = NodeTrailerResolver::new("node".to_string(), script);
        resolver.timeout = Duration::from_millis(200);
        resolver.cold_timeout = Duration::from_secs(5);
        resolver.prime();
        assert!(
            resolver
                .child
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_none(),
            "a refused prime drops the child instead of holding it idle-resident"
        );
        assert!(
            matches!(resolver.resolve("abc1234567"), ResolveOutcome::Resolved(_)),
            "a refused prime leaves the child cold: the resolve takes the cold budget"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The prime budget cap itself: a cold budget above 10 s is clamped,
    /// one below passes through (the timeout integration test below sets
    /// cold=1 s and cannot distinguish the cap by behavior alone).
    #[test]
    fn prime_budget_is_capped_at_ten_seconds() {
        assert_eq!(prime_budget(Duration::from_secs(20)), Duration::from_secs(10));
        assert_eq!(prime_budget(Duration::from_secs(10)), Duration::from_secs(10));
        assert_eq!(prime_budget(Duration::from_secs(5)), Duration::from_secs(5));
    }

    /// `ok:true` without `primed:true` is still a refusal: no token was
    /// minted, so the child is dropped and the next resolve is cold.
    #[test]
    fn prime_ok_without_primed_counts_as_refused() {
        if std::process::Command::new("node")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let dir = std::env::temp_dir().join(format!("plx-trailer-prime-half-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("stub dir");
        let script = dir.join("stub.js");
        std::fs::write(
            &script,
            r##"
const readline = require('readline');
const rl = readline.createInterface({ input: process.stdin });
rl.on('line', (line) => {
  const req = JSON.parse(line);
  if (req.prime) {
    process.stdout.write(JSON.stringify({ id: req.id, ok: true, primed: false }) + '\n');
    return;
  }
  setTimeout(() => {
    const video = { url: 'https://example.com/v', itag: 401, width: 3840, height: 1080, fps: 24, mime: 'video/mp4; codecs="av01.0.12M.08"', bitrate: 8000000, range: { init: { start: 0, end: 10 }, index: { start: 11, end: 20 }, contentLength: 1000000 } };
    const audio = { url: 'https://example.com/a', itag: 140, mime: 'audio/mp4; codecs="mp4a.40.2"', bitrate: 128000, range: { init: { start: 0, end: 10 }, index: { start: 11, end: 20 }, contentLength: 1000000 } };
    process.stdout.write(JSON.stringify({ id: req.id, ok: true, kind: 'dash', video, audio, durationSec: 10 }) + '\n');
  }, 700);
});
"##,
        )
        .expect("stub script");
        let mut resolver = NodeTrailerResolver::new("node".to_string(), script);
        resolver.timeout = Duration::from_millis(200);
        resolver.cold_timeout = Duration::from_secs(5);
        resolver.prime();
        assert!(
            resolver
                .child
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_none(),
            "ok without primed mints nothing: the child is dropped"
        );
        assert!(
            matches!(resolver.resolve("abc1234567"), ResolveOutcome::Resolved(_)),
            "the resolve after a half-primed answer takes the cold budget"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A prime that never answers inside its budget kills the child: the
    /// next resolve respawns and answers on the new pipe. (If the timed-out
    /// child survived, the resolve would consume its late prime answer and
    /// desync to Transient.)
    #[test]
    fn prime_timeout_kills_child_and_next_resolve_respawns() {
        if std::process::Command::new("node")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let dir = std::env::temp_dir().join(format!("plx-trailer-prime-timeout-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("stub dir");
        let script = dir.join("stub.js");
        std::fs::write(
            &script,
            r##"
const readline = require('readline');
const rl = readline.createInterface({ input: process.stdin });
rl.on('line', (line) => {
  const req = JSON.parse(line);
  if (req.prime) {
    setTimeout(() => {
      process.stdout.write(JSON.stringify({ id: req.id, ok: true, primed: true }) + '\n');
    }, 2000);
    return;
  }
  const video = { url: 'https://example.com/v', itag: 401, width: 3840, height: 1080, fps: 24, mime: 'video/mp4; codecs="av01.0.12M.08"', bitrate: 8000000, range: { init: { start: 0, end: 10 }, index: { start: 11, end: 20 }, contentLength: 1000000 } };
  const audio = { url: 'https://example.com/a', itag: 140, mime: 'audio/mp4; codecs="mp4a.40.2"', bitrate: 128000, range: { init: { start: 0, end: 10 }, index: { start: 11, end: 20 }, contentLength: 1000000 } };
  process.stdout.write(JSON.stringify({ id: req.id, ok: true, kind: 'dash', video, audio, durationSec: 10 }) + '\n');
});
"##,
        )
        .expect("stub script");
        let mut resolver = NodeTrailerResolver::new("node".to_string(), script);
        resolver.timeout = Duration::from_secs(5);
        resolver.cold_timeout = Duration::from_millis(1000);
        resolver.prime();
        assert!(
            matches!(resolver.resolve("abc1234567"), ResolveOutcome::Resolved(_)),
            "the resolve after a prime timeout answers on a respawned child"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Prime against a live but unprimed child (a first resolve that
    /// refused and left both flags clear): the prime rides the existing
    /// child — stub state proves continuity — and marks it warm.
    #[test]
    fn prime_on_live_unprimed_child_marks_it_warm() {
        if std::process::Command::new("node")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let dir = std::env::temp_dir().join(format!("plx-trailer-prime-live-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("stub dir");
        let script = dir.join("stub.js");
        std::fs::write(
            &script,
            r##"
const readline = require('readline');
const rl = readline.createInterface({ input: process.stdin });
let resolves = 0;
rl.on('line', (line) => {
  const req = JSON.parse(line);
  if (req.prime) {
    process.stdout.write(JSON.stringify({ id: req.id, ok: true, primed: true }) + '\n');
    return;
  }
  resolves += 1;
  if (resolves === 1) {
    process.stdout.write(JSON.stringify({ id: req.id, ok: false, error: 'boom' }) + '\n');
    return;
  }
  setTimeout(() => {
    const video = { url: 'https://example.com/v', itag: 401, width: 3840, height: 1080, fps: 24, mime: 'video/mp4; codecs="av01.0.12M.08"', bitrate: 8000000, range: { init: { start: 0, end: 10 }, index: { start: 11, end: 20 }, contentLength: 1000000 } };
    const audio = { url: 'https://example.com/a', itag: 140, mime: 'audio/mp4; codecs="mp4a.40.2"', bitrate: 128000, range: { init: { start: 0, end: 10 }, index: { start: 11, end: 20 }, contentLength: 1000000 } };
    process.stdout.write(JSON.stringify({ id: req.id, ok: true, kind: 'dash', video, audio, durationSec: 10 }) + '\n');
  }, 700);
});
"##,
        )
        .expect("stub script");
        let mut resolver = NodeTrailerResolver::new("node".to_string(), script);
        resolver.timeout = Duration::from_millis(200);
        resolver.cold_timeout = Duration::from_secs(5);
        assert_eq!(resolver.resolve("abc1234567"), ResolveOutcome::Refused);
        resolver.prime();
        assert_eq!(
            resolver.resolve("abc1234567"),
            ResolveOutcome::Transient,
            "prime on the live child marks it warm (and reuses it: stub state survives)"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A missing Node binary is a transport failure, not a refusal: the
    /// spawn is retried once, then Transient (uncached by resolve_cached).
    #[test]
    fn a_missing_node_binary_is_transient_not_refused() {
        let resolver = NodeTrailerResolver::new(
            "/nonexistent/node-plx-test".to_string(),
            std::path::PathBuf::from("js-service/trailer-decipher.js"),
        );
        let started = Instant::now();
        assert_eq!(resolver.resolve("abc1234567"), ResolveOutcome::Transient);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "two spawn attempts must not hang: {:?}",
            started.elapsed()
        );
    }

    /// YouTube refuses age-restricted trailers to every anonymous client, so a
    /// `login_required` answer is permanent for the process (six hours) and
    /// must not cost a Node spawn on every later open.
    #[test]
    fn an_age_gated_id_is_remembered_as_blocked() {
        let resolver = NodeTrailerResolver::new(
            "node".into(),
            std::path::PathBuf::from("js-service/trailer-decipher.js"),
        );
        assert!(!resolver.blocked("BBBBBBBBBBB"));
        resolver.block("BBBBBBBBBBB");
        assert!(resolver.blocked("BBBBBBBBBBB"));
        assert!(!resolver.blocked("CCCCCCCCCCC"));
    }

    #[test]
    fn parse_accepts_only_ok_https_lines() {
        let want = resolved();
        assert_eq!(
            parse_resolved(
                r#"{"ok":true,"url":"https://cdn.example/trailer.mp4?token=abc","itag":22,"height":720}"#
            ),
            Some(want)
        );
        assert_eq!(parse_resolved(r#"{"ok":false,"error":"stub"}"#), None);
        assert_eq!(parse_resolved("not json"), None);
        assert_eq!(
            parse_resolved(r#"{"ok":true,"url":"/library/parts/1/0/file.mp4"}"#),
            None
        );
    }

    #[test]
    fn parse_dash_pair() {
        let text = r#"{"ok":true,"kind":"dash","video":{"url":"https://example.com/v?sig=abc&exp=1","itag":137,"width":1920,"height":1080,"fps":24,"mime":"video/mp4; codecs=\"avc1.640028\"","bitrate":4000000,"range":{"init":{"start":0,"end":740},"index":{"start":741,"end":2000},"contentLength":42834313}},"audio":{"url":"https://example.com/a?sig=def&exp=1","itag":140,"mime":"audio/mp4; codecs=\"mp4a.40.2\"","bitrate":128000,"range":{"init":{"start":0,"end":600},"index":{"start":601,"end":1500},"contentLength":1000000}},"durationSec":145,"muxed":{"url":"https://example.com/m?sig=xyz","itag":18,"height":360}}"#;
        let r = parse_resolved(text).expect("a dash pair parses");
        assert!(r.is_dash);
        assert_eq!(r.height, 1080);
        let d = r.dash.as_ref().unwrap();
        assert_eq!(d.video_itag, 137);
        assert_eq!(d.audio_itag, 140);
        assert_eq!(d.video_init, (0, 740));
        assert_eq!(d.video_index, (741, 2000));
        assert_eq!(d.duration_ms, 145_000);
        assert_eq!(
            r.muxed_url.as_deref(),
            Some("https://example.com/m?sig=xyz")
        );
        assert_eq!(r.muxed_height, 360);
    }

    #[test]
    fn parse_dash_pair_carries_the_hdr_flag() {
        let text = r#"{"ok":true,"kind":"dash","video":{"url":"https://example.com/v?sig=abc&exp=1","itag":337,"width":3840,"height":2160,"fps":24,"hdr":true,"mime":"video/webm; codecs=\"vp9\"","bitrate":22522000,"range":{"init":{"start":0,"end":219},"index":{"start":220,"end":2421},"contentLength":1400000000}},"audio":{"url":"https://example.com/a?sig=def&exp=1","itag":140,"mime":"audio/mp4; codecs=\"mp4a.40.2\"","bitrate":128000,"range":{"init":{"start":0,"end":600},"index":{"start":601,"end":1500},"contentLength":1000000}},"alternates":[{"video":{"url":"https://example.com/sdr?sig=ghi&exp=1","itag":313,"width":3840,"height":2160,"fps":24,"mime":"video/webm; codecs=\"vp9\"","bitrate":15898000,"range":{"init":{"start":0,"end":219},"index":{"start":220,"end":2421},"contentLength":900000000}},"audio":{"url":"https://example.com/a?sig=def&exp=1","itag":140,"mime":"audio/mp4; codecs=\"mp4a.40.2\"","bitrate":128000,"range":{"init":{"start":0,"end":600},"index":{"start":601,"end":1500},"contentLength":1000000}}}],"durationSec":145}"#;
        let r = parse_resolved(text).expect("an HDR dash pair parses");
        assert!(r.dash.as_ref().unwrap().hdr, "the HDR flag reaches the shim");
        assert!(!r.dash_alternates[0].hdr, "an absent flag reads as SDR");
    }

    #[test]
    fn parse_dash_alternates_skips_malformed_entries() {
        let text = r#"{"ok":true,"kind":"dash","video":{"url":"https://example.com/av1?sig=abc&exp=1","itag":401,"width":3840,"height":2160,"fps":60,"mime":"video/mp4; codecs=\"av01.0.13M.08\"","bitrate":14000000,"range":{"init":{"start":0,"end":700},"index":{"start":701,"end":2208},"contentLength":700000000}},"audio":{"url":"https://example.com/a?sig=def&exp=1","itag":140,"mime":"audio/mp4; codecs=\"mp4a.40.2\"","bitrate":128000,"range":{"init":{"start":0,"end":722},"index":{"start":723,"end":1522},"contentLength":10000000}},"alternates":[{"video":{"url":"https://example.com/vp9?sig=ghi&exp=1","itag":315,"width":3840,"height":2160,"fps":60,"mime":"video/webm; codecs=\"vp9\"","bitrate":26000000,"range":{"init":{"start":0,"end":219},"index":{"start":220,"end":2421},"contentLength":1400000000}},"audio":{"url":"https://example.com/a?sig=def&exp=1","itag":140,"mime":"audio/mp4; codecs=\"mp4a.40.2\"","bitrate":128000,"range":{"init":{"start":0,"end":722},"index":{"start":723,"end":1522},"contentLength":10000000}},"durationSec":145},{"video":{"url":"https://example.com/bad?sig=x"}}],"durationSec":145,"muxed":{"url":"https://example.com/m?sig=xyz","itag":18,"height":360}}"#;
        let r = parse_resolved(text).expect("dash pair with alternates parses");
        assert_eq!(r.dash.as_ref().unwrap().video_itag, 401);
        assert_eq!(r.dash_alternates.len(), 1, "the malformed alternate is skipped");
        let alt = &r.dash_alternates[0];
        assert_eq!(alt.video_itag, 315);
        assert_eq!(alt.height, 2160);
        assert_eq!(alt.duration_ms, 145_000);
    }

    #[test]
    fn extract_error_reads_short_reason_without_url() {
        assert_eq!(
            extract_error(r#"{"ok":false,"error":"http 403"}"#).as_deref(),
            Some("http 403")
        );
        assert_eq!(
            extract_error(r#"{"ok":false,"error":"no muxed mp4 (formats=0)"}"#).as_deref(),
            Some("no muxed mp4 (formats=0)")
        );
        // A success body must not leak its signed URL through the error path.
        assert_eq!(
            extract_error(r#"{"ok":true,"url":"https://cdn.example/trailer.mp4?token=abc"}"#),
            None
        );
        assert_eq!(extract_error("not json"), None);
    }

    #[test]
    fn log_excerpt_collapses_and_truncates() {
        assert_eq!(log_excerpt("  http   403\n"), "http 403");
        let long = "a".repeat(500);
        assert!(log_excerpt(&long).len() <= 310);
    }

    #[test]
    fn pipe_reader_keeps_only_the_first_mib() {
        let flood = vec![b'x'; NODE_PIPE_KEEP_BYTES + 4096];
        let reader = spawn_pipe_reader(std::io::Cursor::new(flood));
        let kept = reader.join().expect("pipe reader thread");
        assert_eq!(kept.len(), NODE_PIPE_KEEP_BYTES);
        assert!(kept.bytes().all(|b| b == b'x'));
    }

    /// Regression: a child writing more than the ~64 KiB pipe buffer must
    /// not block just because nobody reads until it exits. The writer
    /// thread here can only finish (and so can the reader, at EOF) when
    /// `spawn_pipe_reader` drains concurrently.
    #[cfg(unix)]
    #[test]
    fn pipe_reader_drains_a_writer_past_the_pipe_buffer() {
        use std::io::Write;
        use std::os::unix::io::FromRawFd;
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let mut write_end = unsafe { std::fs::File::from_raw_fd(fds[1]) };
        let read_end = unsafe { std::fs::File::from_raw_fd(fds[0]) };
        let reader = spawn_pipe_reader(read_end);
        let writer = std::thread::spawn(move || {
            let _ = write_end.write_all(&vec![b'e'; 256 * 1024]);
        });
        writer.join().expect("writer past the pipe buffer");
        // The writer's end closed when its thread vanished, so the reader
        // sees EOF and returns everything it kept.
        let kept = reader.join().expect("pipe reader thread");
        assert_eq!(kept.len(), 256 * 1024);
        assert!(kept.bytes().all(|b| b == b'e'));
    }

    /// The persistent decipher child: sequential resolves are answered by the
    /// SAME process (the stub's counter climbs), a hung request times out and
    /// the next resolve respawns a fresh child (counter restarts). The stub
    /// speaks the line protocol only — no network is touched. Skipped where
    /// no `node` binary exists, mirroring the resolver's own absence path.
    #[test]
    fn persistent_child_reuses_one_process_and_respawns_after_a_timeout() {
        if std::process::Command::new("node")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let dir = std::env::temp_dir().join(format!("plx-trailer-stub-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("stub dir");
        let script = dir.join("stub.js");
        std::fs::write(
            &script,
            r##"
const readline = require('readline');
const rl = readline.createInterface({ input: process.stdin });
let count = 0;
rl.on('line', (line) => {
  const req = JSON.parse(line);
  if (req.youtubeId === 'hang000001') { return; }
  count += 1;
  const h = 1000 + count;
  const video = { url: 'https://example.com/v' + count, itag: 401, width: 3840, height: h, fps: 24, mime: 'video/mp4; codecs="av01.0.12M.08"', bitrate: 8000000, range: { init: { start: 0, end: 10 }, index: { start: 11, end: 20 }, contentLength: 1000000 } };
  const audio = { url: 'https://example.com/a', itag: 140, mime: 'audio/mp4; codecs="mp4a.40.2"', bitrate: 128000, range: { init: { start: 0, end: 10 }, index: { start: 11, end: 20 }, contentLength: 1000000 } };
  process.stdout.write(JSON.stringify({ id: req.id, ok: true, kind: 'dash', video, audio, durationSec: 10 }) + '\n');
});
"##,
        )
        .expect("stub script");
        let mut resolver = NodeTrailerResolver::new("node".to_string(), script);
        resolver.timeout = Duration::from_millis(400);
        resolver.cold_timeout = Duration::from_millis(400);
        let a = match resolver.resolve("abc1234567") {
            ResolveOutcome::Resolved(r) => r,
            other => panic!("first resolve answers, got {other:?}"),
        };
        assert_eq!(a.height, 1001);
        let b = match resolver.resolve("def9876543") {
            ResolveOutcome::Resolved(r) => r,
            other => panic!("second resolve answers, got {other:?}"),
        };
        assert_eq!(b.height, 1002, "the same child process answered again");
        assert_eq!(
            resolver.resolve("hang000001"),
            ResolveOutcome::Transient,
            "a hung request times out transiently (uncached)"
        );
        let c = match resolver.resolve("ghi5555555") {
            ResolveOutcome::Resolved(r) => r,
            other => panic!("a fresh child answers after the kill, got {other:?}"),
        };
        assert_eq!(c.height, 1001, "the respawned child's counter restarted");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression (measured on the television 2026-12-11): the child must
    /// survive the thread that spawned it. `PR_SET_PDEATHSIG` fires on
    /// parent-THREAD death and resolves run on transient warm threads, so
    /// the child used to die between titles; its lifetime is now the stdin
    /// pipe. The stub's climbing counter proves the same process answered.
    #[test]
    fn persistent_child_survives_its_spawning_thread() {
        if std::process::Command::new("node")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let dir = std::env::temp_dir().join(format!("plx-trailer-stub-threads-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("stub dir");
        let script = dir.join("stub.js");
        std::fs::write(
            &script,
            r##"
const readline = require('readline');
const rl = readline.createInterface({ input: process.stdin });
let count = 0;
rl.on('line', (line) => {
  const req = JSON.parse(line);
  count += 1;
  const h = 1000 + count;
  const video = { url: 'https://example.com/v' + count, itag: 401, width: 3840, height: h, fps: 24, mime: 'video/mp4; codecs="av01.0.12M.08"', bitrate: 8000000, range: { init: { start: 0, end: 10 }, index: { start: 11, end: 20 }, contentLength: 1000000 } };
  const audio = { url: 'https://example.com/a', itag: 140, mime: 'audio/mp4; codecs="mp4a.40.2"', bitrate: 128000, range: { init: { start: 0, end: 10 }, index: { start: 11, end: 20 }, contentLength: 1000000 } };
  process.stdout.write(JSON.stringify({ id: req.id, ok: true, kind: 'dash', video, audio, durationSec: 10 }) + '\n');
});
"##,
        )
        .expect("stub script");
        let resolver = Arc::new(NodeTrailerResolver::new("node".to_string(), script));
        let spawning = resolver.clone();
        let first = std::thread::spawn(move || match spawning.resolve("abc1234567") {
            ResolveOutcome::Resolved(r) => Some(r.height),
            _ => None,
        })
        .join()
        .expect("spawning thread");
        assert_eq!(first, Some(1001));
        // The spawning thread has exited; the same child must still answer.
        let second = match resolver.resolve("def9876543") {
            ResolveOutcome::Resolved(r) => r,
            other => panic!("the same child answers after its spawner died, got {other:?}"),
        };
        assert_eq!(second.height, 1002, "no respawn: the counter climbed in the same process");
        drop(resolver);
        let _ = std::fs::remove_dir_all(&dir);
    }

}
