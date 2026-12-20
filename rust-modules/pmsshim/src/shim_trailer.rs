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
//!   click pays the probe; it is kept until a resolve refuses it or the publish
//!   gate sees refused URLs, then refreshed before the same-id remint. A resolve
//!   under the process-wide decipher gate is one POST, and the gate's pacing
//!   keeps browsing bursts from throttling the IP.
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
    pub(crate) reach_verdicts: Mutex<HashMap<(String, String), (Instant, ReachVerdict)>>,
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
    /// The one durable store when the shim was built with one: search answers and
    /// per-tile substitutes are written through to it (see `search_now` /
    /// `remember_substitute`) and loaded here at construction, so a restart keeps
    /// the age-gate knowledge instead of re-walking every gated title. `None` is
    /// memory-only (tests, host bin without a store).
    pub(crate) store: Option<Arc<plx_nuvio_store::Store>>,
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

/// How slow a DASH pair's HEAD probe may be before the publish walk tiers it as a crawling
/// edge. A healthy bounded head probe on the set (redirect hops, TLS, init segment,
/// 16 KiB window) lands well under a second; the Shawshank AV1 pair that then held 75 s
/// mid-playback measured multiple seconds even bounded. Slow pairs publish below fast
/// tiers (and below the verified muxed floor when their tail also refused) — inside the
/// press budget, starting beats not starting (owner rule, 2026-12-15).
const TRAILER_PROBE_SLOW_MS: u64 = 3_000;

/// Ranked DASH pairs probed in the publish walk's first wave: the top pair and one
/// alternate beside it. A healthy resolve therefore opens two pairs (the head probe
/// plus the two-track tail reach — a handful of fresh googlevideo dials) instead of
/// all four or five, which on the set was ~20-25 concurrent TLS opens from one press
/// and a 1-3.5 s gate even when the top pair was fine. A slow top pair still demotes
/// to a fast sibling in the same wave; the remaining alternates are probed only when
/// the first wave yields nothing publishable.
pub(crate) const TRAILER_FIRST_WAVE_PAIRS: usize = 2;

/// How many candidates a metadata scan may spend on a whole-mint URL refusal before
/// it treats the refusal as a wave and fails the walk fast. The stable log showed a
/// refused mint rejecting every rendition (403 on every open) while a fresh resolve
/// of the same id seconds later served — reminting the first candidate once inside
/// the press recovers most of those; walking six metadata ids and the title search
/// after that only burned the 10 s press budget on the same refusal.
const TRAILER_URL_REFUSALS: usize = 1;

/// The same bound for a search-fallback scan: one refused searched copy may be
/// followed by the next searched id, because a searched copy is usually not the same
/// mint (the title search is where the working copy sat when the metadata mint was
/// bad, seen on the set).
const TRAILER_SEARCH_URL_REFUSALS: usize = 2;

/// Total wall budget for ONE trailer walk — resolve scan, search fallback and
/// publish gate together, from the press (or the warm thread's start) to a
/// published row. The owner's rule (2026-12-15, revised same day): playback
/// starts within 10 s at ANY codec/resolution — a 65 s spinner reads as broken
/// even when the walk eventually succeeds, but 4.5–6 s starved slow-edge
/// publishes into fail-then-retry (measured twice on the set). Budgets only bind
/// slow edges; a fast publish still lands in 1–3 s. Every leg is deadline-aware
/// against the one `Instant` this budget mints: resolves (their own 4 s cap), the
/// search (3 s), and the publish walk's parallel pair probes (abandoned at the
/// deadline, never waited out). A walk that exhausts it fails fast; the next
/// press re-walks on cached verdicts, which is usually instant.
const TRAILER_PRESS_BUDGET: Duration = Duration::from_secs(10);

/// Minimum window the publish gate itself gets, whatever the earlier legs spent.
/// Measured failure (2026-12-15 device log, twice): resolve+search ate the press
/// budget down to ~0.5–2.3 s, the pair probes were watchdog-aborted inside that
/// remainder and scored as hard failures — and the manual retry then succeeded
/// because cached legs left the publish walk the full budget. A press that plays
/// at ~10 s beats one that fails at the press deadline and plays on re-press, so the leader
/// walk's deadline is floored at walk-start + this budget.
const MIN_PUBLISH_BUDGET: Duration = Duration::from_secs(3);

/// How many decipher attempts the autoplay scan may spend walking past dead
/// candidates (bot-walled `formats=0`, age-gated, deleted ids — each a paced
/// decipher request behind the process-wide gate, protocol refusals
/// negative-cached 60s; transient transport failures are not cached, so a
/// later retry re-asks the id). The scan settles
/// after [`crate::shim_pms::TRAILER_QUALITY_SCAN`]
/// *resolved* candidates — publish-first means that only bites when resolved
/// candidates keep failing the publish gate; this bounds the failures it walks
/// through to get there, so two dead ids at the head of a 30-candidate shelf
/// cannot strand a title whose working trailer sits fifth. Decipher stays sequential — the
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

/// Metadata candidates the autoplay scan walks past before it stops asking the
/// metadata list and goes straight to the title search. Two age-gated refusals in
/// a row (both in the resolver's block map after their try) are the signature of a
/// red-band shelf: the remaining metadata ids are the same trailer's other cuts,
/// also gated, and each first refusal costs a resolve. Two is enough evidence;
/// the search still substitutes a playable copy for the tile. Autoplay only —
/// a pressed tile still resolves its own copy exactly (`row_at`).
const GATED_BAIL: usize = 2;

// Publish-as-you-go has no height floor any more (owner rule 2026-12-15: playback
// within the press budget at ANY resolution beats a taller rung arrived late). The scan publishes
// each resolved candidate the moment it resolves — the first candidate whose pairs
// verify (at any tier the publish walk accepts) is the row; only a candidate with
// no publishable pair demotes the walk to the next id. `TRAILER_PRESS_BUDGET` is
// the outer bound that made this necessary: collecting candidates to compare
// heights spent the press budget on resolves before publishing anything.

/// How long a persisted per-tile substitute lives in the store. Long enough that
/// the titles a household actually reopens keep their copy; the row is forgotten
/// the moment that copy stops playing (`forget_substitute`), TTL or not.
const SUBSTITUTE_STORE_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Store key prefixes inside the trailer cache table (the table is shared by the
/// resolver's blocked rows, which use their own prefix there).
const SEARCH_STORE_KEY_PREFIX: &str = "search:";
const SUBSTITUTE_STORE_KEY_PREFIX: &str = "sub:";

fn trailer_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// A persisted value: 8-byte BE Unix-seconds stamp followed by the payload, so a
/// load can backdate the in-memory `Instant` by the row's true age.
fn stamped_value(payload: &[u8]) -> Vec<u8> {
    let mut value = trailer_unix_secs().to_be_bytes().to_vec();
    value.extend_from_slice(payload);
    value
}

fn parse_stamped(value: &[u8]) -> Option<(u64, &[u8])> {
    let head = value.get(..8)?;
    let secs = u64::from_be_bytes(head.try_into().ok()?);
    Some((secs, &value[8..]))
}

/// Search answers on disk: stamped `<youtubeId>\t<title>` lines (titles have their
/// tabs/newlines flattened to spaces at encode time; an empty answer is the stamp
/// alone, which decodes back to an empty hit list, distinct from a miss).
fn encode_search_hits(hits: &[SearchHit]) -> Vec<u8> {
    let mut payload = String::new();
    for hit in hits {
        let title: String = hit
            .title
            .chars()
            .map(|c| if c == '\t' || c == '\n' || c == '\r' { ' ' } else { c })
            .collect();
        payload.push_str(&hit.youtube_id);
        payload.push('\t');
        payload.push_str(title.trim());
        payload.push('\n');
    }
    stamped_value(payload.as_bytes())
}

fn decode_search_hits(value: &[u8]) -> Option<(u64, Vec<SearchHit>)> {
    let (secs, payload) = parse_stamped(value)?;
    let text = std::str::from_utf8(payload).ok()?;
    let hits = text
        .lines()
        .filter_map(|line| {
            let (id, title) = line.split_once('\t')?;
            let id = id.trim();
            if id.is_empty() {
                return None;
            }
            Some(SearchHit {
                youtube_id: id.to_string(),
                title: title.trim().to_string(),
            })
        })
        .collect();
    Some((secs, hits))
}

/// One pair's tail-reach outcome, split three ways: the publish tiers treat
/// these very differently and a bare bool conflated them (verifier B5).
/// `Served` = both tracks answered their last 64 KiB; `Refused` = a track
/// answered with a hard error (403/prefix-only grants — the file will not
/// serve its end no matter how long we wait); `Timeout` = no answer inside
/// the ask's deadline (crawling edge — the chunked transport may still play
/// it, and the next ask may serve).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReachVerdict {
    Served,
    Timeout,
    Refused,
}

/// What one publish walk decided for a resolved candidate.
#[derive(Debug)]
pub(crate) enum PublishOutcome {
    /// A row verified and was registered on the tile.
    Published(Value),
    /// The opened tracks were judged (undecodable, refused tail, abandoned):
    /// fresh URLs would identify the same or the budget ran out, so the cached
    /// decipher answer stays and the caller may try another candidate.
    Unpublishable,
    /// At least one open failed (e.g. 403 from googlevideo) and nothing
    /// published. The cached decipher answer was evicted there; the caller may
    /// remint the same id once before giving up on it.
    UrlsRefused,
}

impl PublishOutcome {
    /// The published row, if this walk published one.
    pub(crate) fn published(self) -> Option<Value> {
        match self {
            PublishOutcome::Published(row) => Some(row),
            _ => None,
        }
    }
}

/// One scan's verdict: a published row, an ordinary refusal worth walking
/// further (other candidates, then the title search), or a URL-refusal wave
/// that calls for failing the whole walk fast instead of spending the press
/// budget on candidates whose mints will be refused the same way.
enum ScanOutcome {
    Published(Value, usize),
    Refused,
    UrlWave,
}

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
    pub(crate) fn new(store: Option<Arc<plx_nuvio_store::Store>>) -> Self {
        let state = TrailerState {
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
            resolver: Box::new(
                InnertubeResolver::new()
                    .with_store(store.clone())
                    .with_device_limits(),
            ),
            store,
            prime_started: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            trailer_tmdb_fetch: Mutex::new(None),
            #[cfg(test)]
            trailer_prefetch_lens: Mutex::new(Vec::new()),
            #[cfg(test)]
            trailer_publish_count: std::sync::atomic::AtomicUsize::new(0),
        };
        state.load_substitutes();
        state
    }

    /// Reload persisted per-tile substitutes (and the claimed-id lists they imply)
    /// from the store, age-honest like the resolver's blocked load. Best effort:
    /// a missing or malformed row only costs re-choosing that tile's copy.
    fn load_substitutes(&self) {
        let Some(store) = self.store.as_deref() else { return };
        let now_secs = trailer_unix_secs();
        let mut rows: Vec<(u64, RatingKey, usize, String)> = Vec::new();
        for (key, _) in store.list(plx_nuvio_store::Table::TrailerCache) {
            let Some(rest) = key.strip_prefix(SUBSTITUTE_STORE_KEY_PREFIX) else {
                continue;
            };
            let Some((rk, tile)) = rest.split_once(':') else { continue };
            let (Ok(rk), Ok(tile)) = (rk.parse::<i64>(), tile.parse::<usize>()) else {
                continue;
            };
            let Some(value) = store.cache_get(plx_nuvio_store::NuvioCache::Trailers, &key) else {
                continue;
            };
            let Some((at_secs, id_bytes)) = parse_stamped(&value) else { continue };
            let age = now_secs.saturating_sub(at_secs);
            if age >= SUBSTITUTE_STORE_TTL.as_secs() {
                continue;
            }
            let Ok(id) = std::str::from_utf8(id_bytes) else { continue };
            if id.trim().is_empty() {
                continue;
            }
            rows.push((at_secs, RatingKey(rk), tile, id.to_string()));
        }
        rows.sort_by_key(|row| row.0);
        if rows.len() > SUBSTITUTE_ENTRIES {
            rows.drain(..rows.len() - SUBSTITUTE_ENTRIES);
        }
        let mut substitutes = self.substitutes.lock().unwrap_or_else(|e| e.into_inner());
        let mut claimed = self.claimed.lock().unwrap_or_else(|e| e.into_inner());
        for (at_secs, parent, tile, id) in rows {
            let age = now_secs.saturating_sub(at_secs);
            let at = Instant::now()
                .checked_sub(Duration::from_secs(age))
                .unwrap_or_else(Instant::now);
            substitutes.insert((parent, tile), (at, id.clone()));
            let entry = claimed.entry(parent).or_insert_with(|| (at, Vec::new()));
            if !entry.1.contains(&id) {
                entry.1.push(id);
            }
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
        self.tracks_reach_verdict(d, video, audio, deadline, None) == ReachVerdict::Served
    }

    /// [`tracks_reachable_with`](Self::tracks_reachable_with) as a three-way
    /// verdict (see [`ReachVerdict`]): a hard refusal on either track refuses
    /// the pair; anything unanswered at the deadline is a timeout; both tracks
    /// served is `Served`. Only served verdicts cache, for 60 s (asks under
    /// 1 s are not cached at all); refusals and timeouts never cache — a failed
    /// URL must be re-opened or reminted, not read back as a cached failure.
    /// `cancel` lets the publish walk
    /// drop its wait as soon as another pair of the same wave published; the
    /// detached track asks are already abandoned at their deadline and a
    /// cancelled wait is not cached.
    pub(crate) fn tracks_reach_verdict(
        &self,
        d: &TrailerDeps,
        video: &str,
        audio: &str,
        deadline: Duration,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> ReachVerdict {
        if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed)) {
            return ReachVerdict::Timeout;
        }
        let key = (video.to_string(), audio.to_string());
        let ttl = Duration::from_secs(60);
        {
            let mut g = self
                .reach_verdicts
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            g.retain(|_, (at, _)| now.duration_since(*at) < ttl);
            if let Some((_, verdict)) = g.get(&key) {
                return *verdict;
            }
        }
        let reach = self
            .reach
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let Some(reach) = reach else {
            return ReachVerdict::Served;
        };
        let (tx, rx) = std::sync::mpsc::channel::<(&'static str, ReachVerdict)>();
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
                    let verdict =
                        crate::shim_pms::trailer_track_reachable(&reach, label, &owned, deadline);
                    let _ = sender.send((label, verdict));
                });
            if spawned.is_ok() {
                expected += 1;
            }
        }
        drop(tx);
        // A spawn failure leaves a track unasked: unknown, i.e. a timeout.
        let mut verdict = if expected == 2 {
            ReachVerdict::Served
        } else {
            ReachVerdict::Timeout
        };
        let mut answered = 0usize;
        let until = Instant::now() + deadline;
        let mut cancelled = false;
        while answered < expected {
            if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed)) {
                cancelled = true;
                if verdict == ReachVerdict::Served {
                    verdict = ReachVerdict::Timeout;
                }
                break;
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                plx_base::eventlog::log("trailer: dash reach timed out — abandoning stalled track");
                if verdict == ReachVerdict::Served {
                    verdict = ReachVerdict::Timeout;
                }
                break;
            }
            match rx.recv_timeout(left.min(Duration::from_millis(20))) {
                Ok((_, track)) => {
                    answered += 1;
                    match (verdict, track) {
                        (ReachVerdict::Served, t) => verdict = t,
                        (ReachVerdict::Timeout, ReachVerdict::Refused) => {
                            verdict = ReachVerdict::Refused
                        }
                        _ => {}
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    plx_base::eventlog::log("trailer: dash reach timed out — abandoning stalled track");
                    if verdict == ReachVerdict::Served {
                        verdict = ReachVerdict::Timeout;
                    }
                    break;
                }
            }
        }
        if verdict == ReachVerdict::Served {
            plx_base::eventlog::log("trailer: dash pair served to its end");
        }
        // Cache only a served success from an ask that had a real chance; a
        // refusal belongs to this signed URL and must not freeze it, and a
        // timeout is budget-shaped, not pair-shaped.
        if !cancelled && deadline >= Duration::from_secs(1) && verdict == ReachVerdict::Served {
            let mut g = self
                .reach_verdicts
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            g.insert(key, (Instant::now(), verdict));
        }
        verdict
    }

    /// Muxed trailer probe: `mp4`/`mov` + `h264` + decodable `aac`. Hard-gated
    /// (the muxed `Media` is only served on `Ok`); logs the verdict. The
    /// `OpenFailed`/`Refused` split is the publish walk's eviction signal
    /// (see [`ProbeGate::OpenFailed`]).
    /// The muxed gate under a caller
    /// budget (the publish walk's press deadline): an abandoned timed probe
    /// reports `(OpenFailed, abandoned = true)` so the walk neither publishes it
    /// nor evicts the candidate's cached answer for it — the URLs may be fine,
    /// just slow. `None` budget is the unbounded-by-caller head probe.
    fn probe_ok_muxed_verdict(
        &self,
        d: &TrailerDeps,
        url: &str,
        budget: Option<Duration>,
    ) -> (ProbeGate, bool) {
        // The bounded head probe suffices here too (container + stream roster come from the
        // header), and the muxed row is the walk's last resort: a slow head must not spend
        // the movie probe's unbounded window on the autoplay path, and there is no rendition
        // below it to demote to, so the elapsed is logged through the failure line only.
        let probed = match budget {
            Some(b) => d.probes.probe_head_timed(url, b),
            None => d.probes.probe_head(url),
        };
        let Some((res, _ms)) = probed else {
            plx_base::eventlog::log("trailer: muxed probe no prober");
            return (ProbeGate::Refused, false);
        };
        match res {
            Err(e) => {
                let abandoned = e == "probe abandoned at deadline";
                plx_base::eventlog::log(&format!("trailer: muxed probe failed: {e}"));
                (ProbeGate::OpenFailed, abandoned)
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
                (
                    if ok {
                        ProbeGate::Ok
                    } else {
                        ProbeGate::Refused
                    },
                    false,
                )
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
    /// [`TRAILER_PROBE_SLOW_MS`] to arrive — a crawling edge. The publish walk
    /// tiers it below fast pairs (and below the verified muxed floor when its
    /// tail also refused), but still publishes it inside the press budget when
    /// nothing faster verified: starting slow beats not starting.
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
    /// The DASH gate under a caller budget: the
    /// timed probe abandons at `budget` (see `ProbeCache::probe_head_timed`) and
    /// reports `(OpenFailed, abandoned = true)` — the pair is unknown, not dead,
    /// so the walk must not evict the candidate's cached answer for it.
    fn probe_dash_verdict(
        &self,
        d: &TrailerDeps,
        url: &str,
        budget: Option<Duration>,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Option<(ProbeGate, bool)> {
        let probed = match budget {
            Some(b) => d.probes.probe_head_timed_cancellable(url, b, cancel)?,
            None => d.probes.probe_head(url)?,
        };
        let (res, probe_ms) = probed;
        match res {
            Err(e) => {
                let abandoned = e == "probe abandoned at deadline";
                plx_base::eventlog::log(&format!("trailer: dash probe failed ms={probe_ms}: {e}"));
                Some((ProbeGate::OpenFailed, abandoned))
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
                Some((
                    if !ok {
                        ProbeGate::Refused
                    } else if probe_ms > TRAILER_PROBE_SLOW_MS {
                        ProbeGate::Slow
                    } else {
                        ProbeGate::Ok
                    },
                    false,
                ))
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

    /// Resolve the autoplay tile's trailer for `parent`: the FIRST candidate
    /// that resolves and passes the publish gate, at any height/codec (owner
    /// rule 2026-12-15: playback inside [`TRAILER_PRESS_BUDGET`] beats a taller
    /// rendition arrived late — the old quality scan that resolved up to
    /// `TRAILER_QUALITY_SCAN` candidates hunting the tallest is retired; the
    /// constant now only caps how many resolved candidates a scan may spend
    /// before the search fallback). The result is published at index 0, so the
    /// shelf's autoplay tile and `GET /library/metadata/{rk}/trailer` agree.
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
        // One press budget spans the metadata scan AND any search fallback: the
        // walk either publishes inside it or fails fast (see TRAILER_PRESS_BUDGET).
        let press_started = Instant::now();
        let deadline = press_started + TRAILER_PRESS_BUDGET;
        match self.scan(
            d,
            parent,
            0,
            candidates,
            crate::shim_pms::TRAILER_QUALITY_SCAN,
            DECIPHER_TRIES,
            true,
            GATED_BAIL,
            deadline,
        ) {
            ScanOutcome::Published(row, _) => return Some(row),
            // A refused mint would refuse the searched copies too; failing here
            // leaves the tile retryable instead of burning the budget on the
            // title search inside the same wave.
            ScanOutcome::UrlWave => return None,
            ScanOutcome::Refused => {}
        }
        // The fallback exists for ids that were REFUSED; a title that named no
        // trailer at all has nothing to search for.
        if candidates.is_empty() {
            return None;
        }
        // Past the press deadline a search leg cannot finish inside the budget
        // either: fail fast here instead of stacking a search (gate wait + its
        // own 3 s cap) on top of the expired walk.
        if Instant::now() >= deadline {
            return None;
        }
        // Only now is the query worth building: for a synthetic key it costs a
        // meta fetch, which the detail open must not pay for every trailer Part.
        let fallback_started = Instant::now();
        let query = fallback_query();
        match self.publish_fallback(d, parent, 0, &query, candidates, deadline) {
            Some((row, id, _title)) => {
                // The upload title is viewing content (`eventlog::scrub`); the id names the video
                // and the parent key names the item we were asked about.
                plx_base::eventlog::log(&format!(
                    "trailer: search fallback found a playable trailer rk={parent} \
                     ({} metadata candidate(s) refused) — {id} press_ms={} fallback_ms={}",
                    candidates.len(),
                    press_started.elapsed().as_millis(),
                    fallback_started.elapsed().as_millis(),
                ));
                Some(row)
            }
            None => {
                plx_base::eventlog::log(&format!(
                    "trailer: search fallback found nothing playable rk={parent} \
                     press_ms={} fallback_ms={}",
                    press_started.elapsed().as_millis(),
                    fallback_started.elapsed().as_millis(),
                ));
                None
            }
        }
    }

    /// Resolve a candidate list and publish the FIRST row that verifies — at any
    /// height/codec (owner rule 2026-12-15: playback inside the press budget beats a taller rung
    /// arrived late). Each resolved DASH candidate is published the moment it
    /// resolves; only a candidate with no publishable pair demotes the walk to the
    /// next id. The budgets ([`DECIPHER_TRIES`], `TRAILER_QUALITY_SCAN`) are per
    /// call, so a fallback search's ids get a walk of their own, all under the one
    /// press `deadline` ([`TRAILER_PRESS_BUDGET`]) the caller minted.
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
        gated_bail: usize,
        deadline: Instant,
    ) -> ScanOutcome {
        let mut muxed_only: Option<(usize, TrailerResolved)> = None;
        let mut tried = 0usize;
        let mut resolved_count = 0usize;
        let mut gated = 0usize;
        let url_refusal_limit = if gated_bail > 0 {
            TRAILER_URL_REFUSALS
        } else {
            TRAILER_SEARCH_URL_REFUSALS
        };
        let mut url_refusals = 0usize;
        for (index, candidate) in candidates.iter().enumerate() {
            // The press budget is the outer bound: past it the walk fails fast
            // (the next press re-walks on cached verdicts) instead of spinning.
            if Instant::now() >= deadline {
                break;
            }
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
                deadline,
            ) else {
                // Age-gate bail (autoplay scan only, `gated_bail > 0`): after this
                // many candidates land in the resolver's block map, the rest of the
                // metadata list is the same gated trailer's other cuts — stop asking
                // it and let the caller search. Publish-first means nothing
                // resolved is left unpublished by the bail: a resolved candidate
                // either already returned as the row or refused its publish.
                if gated_bail > 0 && self.resolver.blocked(&candidate.youtube_id) {
                    gated += 1;
                    if gated >= gated_bail {
                        break;
                    }
                }
                continue;
            };
            resolved_count += 1;
            match &resolved.dash {
                Some(_) => {
                    // Publish-as-you-go: the first candidate whose pairs verify
                    // (at any tier the publish walk accepts, any height) is the
                    // row. A candidate with no publishable pair demotes the walk
                    // to the next id — that demotion across copies is what keeps
                    // one crawling upload from failing the tile (measured on the
                    // set 2026-12-15). The skip is re-checked here: a concurrent
                    // walk (warm + press) can publish between our resolve and now.
                    if skip_played_by_others
                        && self.played_elsewhere(parent, out_index, &candidate.youtube_id)
                    {
                        continue;
                    }
                    match self.publish_trailer(
                        d,
                        parent,
                        out_index,
                        resolved,
                        candidate,
                        deadline,
                    ) {
                        PublishOutcome::Published(row) => {
                            return ScanOutcome::Published(row, index);
                        }
                        PublishOutcome::Unpublishable => continue,
                        PublishOutcome::UrlsRefused => {
                            url_refusals += 1;
                            if url_refusals >= url_refusal_limit {
                                plx_base::eventlog::log(&format!(
                                    "trailer: url-refusal wave on {url_refusals} candidate(s) rk={parent} — failing fast"
                                ));
                                return ScanOutcome::UrlWave;
                            }
                            continue;
                        }
                    }
                }
                None => {
                    if muxed_only.is_none() {
                        muxed_only = Some((index, resolved));
                    }
                }
            }
        }
        let Some((index, resolved)) = muxed_only else {
            return if url_refusals > 0 {
                ScanOutcome::UrlWave
            } else {
                ScanOutcome::Refused
            };
        };
        if skip_played_by_others
            && self.played_elsewhere(parent, out_index, &candidates[index].youtube_id)
        {
            return if url_refusals > 0 {
                ScanOutcome::UrlWave
            } else {
                ScanOutcome::Refused
            };
        }
        match self.publish_trailer(
            d,
            parent,
            out_index,
            resolved,
            &candidates[index],
            deadline,
        ) {
            PublishOutcome::Published(row) => ScanOutcome::Published(row, index),
            PublishOutcome::Unpublishable if url_refusals > 0 => ScanOutcome::UrlWave,
            PublishOutcome::Unpublishable => ScanOutcome::Refused,
            PublishOutcome::UrlsRefused => ScanOutcome::UrlWave,
        }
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
        deadline: Instant,
    ) -> Option<(Value, String, String)> {
        // Past the deadline nothing below can run (every scan breaks at its
        // loop top): return without searching — and without forgetting a
        // remembered substitute that was never actually tried this press.
        if Instant::now() >= deadline {
            return None;
        }
        let (mut fallback, remembered) = self.fallback_candidates(parent, out_index, query, known);
        // An empty list is not a failure yet: every searched id may already be
        // playing on another tile, and the last-resort pass below may still hand
        // this tile one of them.
        let mut url_wave = false;
        let mut picked: Option<(Value, usize)> = None;
        if !fallback.is_empty() {
            match self.scan(
                d,
                parent,
                out_index,
                &fallback,
                TRAILER_SEARCH_TRIES,
                TRAILER_SEARCH_CANDIDATES,
                true,
                0,
                deadline,
            ) {
                ScanOutcome::Published(row, at) => picked = Some((row, at)),
                ScanOutcome::Refused => {}
                ScanOutcome::UrlWave => url_wave = true,
            }
        }
        if !url_wave && picked.is_none() && remembered && Instant::now() < deadline {
            // The copy this tile was pinned to stopped playing (deleted, walled,
            // gate-refused) — and this press actually TRIED it inside the budget.
            // A scan that broke instantly on an expired deadline proves nothing
            // about the copy, so it must not forget (and un-persist) it. Forgetting
            // a genuinely dead copy beats a tile that 404s on every press.
            self.forget_substitute(parent, out_index);
            fallback = self.search_candidates(parent, query, known);
            if !fallback.is_empty() {
                match self.scan(
                    d,
                    parent,
                    out_index,
                    &fallback,
                    TRAILER_SEARCH_TRIES,
                    TRAILER_SEARCH_CANDIDATES,
                    true,
                    0,
                    deadline,
                ) {
                    ScanOutcome::Published(row, at) => picked = Some((row, at)),
                    ScanOutcome::Refused => {}
                    ScanOutcome::UrlWave => url_wave = true,
                }
            }
        }
        if !url_wave && picked.is_none() {
            // Nothing unclaimed is playable. A copy another chip shows beats a
            // press that does nothing, so the walk is repeated WITHOUT the
            // distinctness filter as a last resort.
            let all = self.all_searched_candidates(query, known, TRAILER_SEARCH_CANDIDATES);
            if !all.is_empty() {
                match self.scan(
                    d,
                    parent,
                    out_index,
                    &all,
                    TRAILER_SEARCH_TRIES,
                    TRAILER_SEARCH_CANDIDATES,
                    false,
                    0,
                    deadline,
                ) {
                    ScanOutcome::Published(row, at) => {
                        picked = Some((row, at));
                        fallback = all;
                    }
                    ScanOutcome::Refused => {}
                    ScanOutcome::UrlWave => url_wave = true,
                }
            }
        }
        // A refused mint is not this copy's verdict: a remembered substitute must
        // keep its pin, and the walk fails fast for the next press to retry.
        if url_wave {
            return None;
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
    /// tile has to take a different one. Written through to the store when one is
    /// attached, so the pin (and the claimed exclusion it implies) survives a restart.
    fn remember_substitute(&self, parent: RatingKey, tile: usize, youtube_id: &str) {
        {
            let mut substitutes = self.substitutes.lock().unwrap_or_else(|e| e.into_inner());
            if substitutes.len() >= SUBSTITUTE_ENTRIES
                && !substitutes.contains_key(&(parent, tile))
            {
                let _ = crate::shim_store::evict_oldest_by_stamp(&mut substitutes, |(at, _)| *at);
            }
            substitutes.insert((parent, tile), (Instant::now(), youtube_id.to_string()));
        }
        if let Some(store) = self.store.as_deref() {
            let _ = store.cache_put(
                plx_nuvio_store::NuvioCache::Trailers,
                &format!("{SUBSTITUTE_STORE_KEY_PREFIX}{}:{}", parent.0, tile),
                SUBSTITUTE_STORE_TTL,
                &stamped_value(youtube_id.as_bytes()),
            );
        }
    }

    /// Drop a tile's remembered copy: the one it was pinned to stopped playing.
    /// The id stays in `claimed`, so the fresh walk cannot hand it straight back.
    fn forget_substitute(&self, parent: RatingKey, tile: usize) {
        self.substitutes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&(parent, tile));
        if let Some(store) = self.store.as_deref() {
            let _ = store.remove(
                plx_nuvio_store::Table::TrailerCache,
                &format!("{SUBSTITUTE_STORE_KEY_PREFIX}{}:{}", parent.0, tile),
            );
        }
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
    /// re-pay the search POST on every press. A memory miss falls through to the
    /// persisted row (when a store is attached), which is promoted back into
    /// memory with its true age, so a restart reuses the search instead of
    /// re-asking it.
    fn cached_search(&self, query: &str) -> Option<Vec<SearchHit>> {
        {
            let searches = self.searches.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((at, hits)) = searches.get(query) {
                let ttl = if hits.is_empty() { SEARCH_EMPTY_TTL } else { SEARCH_TTL };
                if at.elapsed() < ttl {
                    return Some(hits.clone());
                }
            }
        }
        let store = self.store.as_deref()?;
        let key = format!("{SEARCH_STORE_KEY_PREFIX}{query}");
        let value = store.cache_get(plx_nuvio_store::NuvioCache::Trailers, &key)?;
        let (at_secs, hits) = decode_search_hits(&value)?;
        let ttl = if hits.is_empty() { SEARCH_EMPTY_TTL } else { SEARCH_TTL };
        let age = trailer_unix_secs().saturating_sub(at_secs);
        if age >= ttl.as_secs() {
            return None;
        }
        let at = Instant::now()
            .checked_sub(Duration::from_secs(age))
            .unwrap_or_else(Instant::now);
        self.remember_search(query, hits.clone(), at);
        Some(hits)
    }

    /// Insert one search answer into the memory cache, evicting the oldest query
    /// at the cap. Shared by the live search and the persisted-row promotion.
    fn remember_search(&self, query: &str, hits: Vec<SearchHit>, at: Instant) {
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
        searches.insert(query.to_string(), (at, hits));
    }

    /// Ask the resolver and cache the answer (empty included), in memory and —
    /// when a store is attached — persisted with the same TTL split, so the next
    /// process finds it via `cached_search` instead of searching again.
    fn search_now(&self, query: &str) -> Vec<SearchHit> {
        // A transport failure is NOT cached: the next press must be able to ask
        // again (the 60 s empty TTL is for a search that answered and had
        // nothing, not for a cold spawn or a timeout).
        let started = Instant::now();
        let answer = self.resolver.search(query);
        let elapsed_ms = started.elapsed().as_millis();
        let Some(hits) = answer else {
            plx_base::eventlog::log(&format!(
                "trailer: title search failed in {elapsed_ms}ms"
            ));
            return Vec::new();
        };
        let hits: Vec<SearchHit> = hits
            .into_iter()
            .filter(|hit| !hit.youtube_id.is_empty())
            .collect();
        // The query and the uploads are viewing content; only the count and
        // latency are safe to log, and this line is how the age-gate fallback's
        // network leg is timed on the television.
        plx_base::eventlog::log(&format!(
            "trailer: title search answered {} hit(s) in {elapsed_ms}ms",
            hits.len()
        ));
        if let Some(store) = self.store.as_deref() {
            let ttl = if hits.is_empty() { SEARCH_EMPTY_TTL } else { SEARCH_TTL };
            let _ = store.cache_put(
                plx_nuvio_store::NuvioCache::Trailers,
                &format!("{SEARCH_STORE_KEY_PREFIX}{query}"),
                ttl,
                &encode_search_hits(&hits),
            );
        }
        self.remember_search(query, hits.clone(), Instant::now());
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
        // One press budget across the own-copy walk and any substitution search.
        let press_started = Instant::now();
        let deadline = press_started + TRAILER_PRESS_BUDGET;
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
                    deadline,
                ) {
                    match self.publish_trailer(d, parent, index, resolved, candidate, deadline) {
                        PublishOutcome::Published(row) => return Some(row),
                        PublishOutcome::Unpublishable => {
                            // It resolved, but no rendition passed the publish
                            // gate — the crawling signed URLs this whole walk
                            // exists for. The substitution below is exactly what
                            // such a tile needs, so this must not be the end of
                            // the press.
                            own_unpublishable = true;
                        }
                        // A refused mint would refuse the searched copies too;
                        // fail fast so the next press can retry on fresh URLs.
                        PublishOutcome::UrlsRefused => return None,
                    }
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
        let fallback_started = Instant::now();
        let query = fallback_query();
        let (fallback, _) = self.fallback_candidates(parent, index, &query, candidates);
        let search_ms = fallback_started.elapsed().as_millis();
        plx_base::eventlog::log(&format!(
            "trailer: pressed tile {index} rk={parent} — {} — searching for a \
             playable copy ({} unclaimed id(s)) search_ms={search_ms}",
            if duplicate {
                "that copy already plays on another tile"
            } else if own_unpublishable {
                "its own copy would not publish"
            } else {
                "its own copy was refused"
            },
            fallback.len()
        ));
        // The same first-verified walk the autoplay tile uses, inside the same
        // press deadline: this tile plays the first searched copy that verifies.
        let walk_started = Instant::now();
        if let Some((row, id, _title)) =
            self.publish_fallback(d, parent, index, &query, candidates, deadline)
        {
            plx_base::eventlog::log(&format!(
                "trailer: pressed tile {index} rk={parent} — playing the searched \
                 copy {id} press_ms={} fallback_ms={} walk_ms={}",
                press_started.elapsed().as_millis(),
                fallback_started.elapsed().as_millis(),
                walk_started.elapsed().as_millis(),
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
                    deadline,
                ) {
                    return self
                        .publish_trailer(d, parent, index, resolved, candidate, deadline)
                        .published();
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

    /// Probe/tail-gate one resolved candidate and build its clip row, or report
    /// why it did not publish. The candidate's ranked DASH pairs are evaluated
    /// in waves under `deadline` (the press budget): the first wave is the top
    /// pair plus one alternate, and a fast/slow tail-served verdict there
    /// publishes without probing the rest; only a wave with nothing playable
    /// opens the remaining alternates. Tiers order fast+tail-served first, then
    /// slow+tail-served, then the deferred tail-timeout pairs; only when no pair
    /// is decodable does the verified muxed row publish. `index` names the shelf
    /// tile this candidate belongs to, so its clip key and Part ids are that
    /// tile's.
    ///
    /// When the walk fails because its signed URLs refused to open (the 403
    /// wave the stable log shows), the leader remints the SAME YouTube id once
    /// inside the same single-flight turn: the walk evicted the refused answer
    /// already, so the second `resolve_cached` is a fresh player POST, and a
    /// fresh mint of the same id is what served seconds after a refusal on the
    /// set (the refusal belongs to the mint, not the video). The remint only
    /// happens while the press budget has time left; a fresh mint that opens
    /// and is then judged undecodable is `Unpublishable` (the caller may try
    /// another candidate, no second remint). Waiters stay behind the leader's
    /// turn and read the published row when the remint succeeds.
    pub(crate) fn publish_trailer(
        &self,
        d: &TrailerDeps,
        parent: RatingKey,
        index: usize,
        resolved: TrailerResolved,
        candidate: &TrailerCandidate,
        deadline: Instant,
    ) -> PublishOutcome {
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
                // Floor the gate's own window (see MIN_PUBLISH_BUDGET): legs
                // before this walk may have spent the press budget, but the
                // probes must get a fair chance on the first press.
                let deadline = deadline.max(Instant::now() + MIN_PUBLISH_BUDGET);
                let first =
                    self.publish_walk(d, parent, index, resolved, candidate, deadline);
                let PublishOutcome::UrlsRefused = first else {
                    return first;
                };
                if Instant::now() >= deadline {
                    return PublishOutcome::UrlsRefused;
                }
                self.resolver.invalidate_visitor();
                plx_base::eventlog::log(&format!(
                    "trailer: reminting {} rk={parent} after refused opens",
                    candidate.youtube_id
                ));
                let Some(fresh) = resolve_cached(
                    self.resolver.as_ref(),
                    &self.cache,
                    &self.flight,
                    &candidate.youtube_id,
                    deadline,
                ) else {
                    return PublishOutcome::UrlsRefused;
                };
                let outcome =
                    self.publish_walk(d, parent, index, fresh, candidate, deadline);
                if matches!(outcome, PublishOutcome::Published(_)) {
                    plx_base::eventlog::log(&format!(
                        "trailer: remint published {} rk={parent}",
                        candidate.youtube_id
                    ));
                }
                outcome
            }
            None => match self
                .rows
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&clip_rk)
                .cloned()
            {
                Some(row) => PublishOutcome::Published(row),
                // A failed leader releases the cache entry only when the walk
                // failed on open errors (the URL-refusal wave): an identified
                // refusal keeps its positive answer, so the waiter can share
                // the leader's wave verdict instead of starting a search on
                // the same refused edge.
                None if self.cache.get(&candidate.youtube_id).is_none() => {
                    PublishOutcome::UrlsRefused
                }
                None => PublishOutcome::Unpublishable,
            },
        }
    }

    fn publish_walk(
        &self,
        d: &TrailerDeps,
        parent: RatingKey,
        index: usize,
        resolved: TrailerResolved,
        candidate: &TrailerCandidate,
        deadline: Instant,
    ) -> PublishOutcome {
        let youtube_id = candidate.youtube_id.as_str();
        // Ranked DASH pairs, best first: the top pair, then the resolver's
        // alternates. A pair with no prober (`None`) is unverified, exactly as
        // the single-pair gate behaved, so host/tests keep their old behaviour.
        let ranked: Vec<DashInfo> = {
            let mut pairs: Vec<DashInfo> = Vec::new();
            if let Some(top) = &resolved.dash {
                pairs.push(top.clone());
            }
            pairs.extend(resolved.dash_alternates.iter().cloned());
            pairs
        };
        // Any pair whose open failed (not abandoned — see below) marks this
        // candidate's signed URLs as possibly dead; if the walk then publishes
        // nothing, the cached decipher answer is evicted so the next attempt
        // mints fresh URLs instead of re-walking dead ones for 30 min.
        let mut saw_open_failure = false;
        // Best tier-2/3 pair seen (tail timed out) across the waves, held back
        // until the verified muxed row has had its chance: a reliable 360p beats
        // a DASH pair whose tail already failed to answer once. Hard-refused tails
        // never tier at all. Kept as (tier, ranked index).
        let mut deferred_dash: Option<(u8, usize)> = None;
        if !ranked.is_empty() {
            struct PairVerdict {
                gate: Option<ProbeGate>,
                reachable: ReachVerdict,
                abandoned: bool,
            }
            // Tiers, best first: fast+served, slow+served, fast+tail-timeout,
            // slow+tail-timeout. Abandoned verdicts never publish (unknown is
            // not playable), and neither do hard tail refusals. Among verdicts
            // already queued, lower tier then earlier rank wins; the first
            // publishable verdict to arrive publishes (owner rule, starting
            // beats waiting). `gate: None` here means only the
            // legacy no-prober case (host/tests): timed calls always produce a
            // gate (abandoned/spawn-failed probes report OpenFailed+abandoned).
            let tier = |v: &PairVerdict| -> u8 {
                if v.abandoned {
                    return 4;
                }
                match (v.gate, v.reachable) {
                    (Some(ProbeGate::Ok) | None, ReachVerdict::Served) => 0,
                    (Some(ProbeGate::Slow), ReachVerdict::Served) => 1,
                    (Some(ProbeGate::Ok) | None, ReachVerdict::Timeout) => 2,
                    (Some(ProbeGate::Slow), ReachVerdict::Timeout) => 3,
                    _ => 4,
                }
            };
            // Evaluate one wave of pairs in parallel under the one press deadline:
            // each pair's probe (abandoned at the deadline via `probe_head_timed`)
            // and tail reach (abandoned at its own deadline inside
            // `tracks_reachable_with`) run together. The first wave is small (see
            // `TRAILER_FIRST_WAVE_PAIRS`), and the first publishable verdict that
            // lands there publishes at once: the wave's remaining workers are
            // cancelled so a slow sibling does not hold the gate open, and a
            // healthy trailer never opens the remaining alternates at all. The
            // rest are probed only when the wave yields nothing publishable,
            // which is where the original serial-vs-parallel latency argument
            // still holds.
            //
            // Results arrive over a channel: the first tier-0/1 verdict wins by
            // arrival order (starting within the budget beats waiting for a
            // perhaps-better tier, owner rule), except that any verdict already
            // queued beside it is drained first so a tier-0 that landed in the
            // same instant beats a tier-1.
            let mut record = |best_fast: &mut Option<(u8, usize)>,
                          i: usize,
                          verdict: PairVerdict| {
                let dash = &ranked[i];
                match (verdict.gate, verdict.reachable) {
                    (Some(ProbeGate::Ok) | Some(ProbeGate::Slow), ReachVerdict::Refused) => {
                        // Decodable head, hard-refused tail (403/prefix-only):
                        // never publishes (tier 4 below); counts for eviction.
                        saw_open_failure = true;
                        plx_base::eventlog::log(&format!(
                            "trailer: dash pair refused itag={} height={} rk={parent}",
                            dash.video_itag, dash.height
                        ));
                    }
                    (Some(ProbeGate::Slow), _) => {
                        plx_base::eventlog::log(&format!(
                            "trailer: dash pair slow itag={} height={} rk={parent}",
                            dash.video_itag, dash.height
                        ));
                    }
                    (Some(ProbeGate::Refused), _) => {
                        plx_base::eventlog::log(&format!(
                            "trailer: dash pair refused itag={} height={} rk={parent}",
                            dash.video_itag, dash.height
                        ));
                    }
                    (Some(ProbeGate::OpenFailed), _) => {
                        if !verdict.abandoned {
                            saw_open_failure = true;
                        }
                        plx_base::eventlog::log(&format!(
                            "trailer: dash pair open failed itag={} height={} rk={parent} — walking to the next rendition",
                            dash.video_itag, dash.height
                        ));
                    }
                    _ => {}
                }
                let t = tier(&verdict);
                if t <= 1 {
                    match best_fast {
                        None => *best_fast = Some((t, i)),
                        Some((bt, bi)) if (t, i) < (*bt, *bi) => *best_fast = Some((t, i)),
                        _ => {}
                    }
                } else if t < 4 {
                    match deferred_dash {
                        None => deferred_dash = Some((t, i)),
                        Some((bt, bi)) if (t, i) < (bt, bi) => deferred_dash = Some((t, i)),
                        _ => {}
                    }
                }
            };
            let mut next = 0usize;
            let mut first_wave = true;
            let mut publish_at: Option<(u8, usize)> = None;
            while next < ranked.len() && publish_at.is_none() {
                let wave_len = if first_wave {
                    TRAILER_FIRST_WAVE_PAIRS.min(ranked.len() - next)
                } else {
                    ranked.len() - next
                };
                let indices: Vec<usize> = (next..next + wave_len).collect();
                next += wave_len;
                first_wave = false;
                let (tx, rx) = std::sync::mpsc::channel::<(usize, PairVerdict)>();
                let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
                std::thread::scope(|scope| {
                    for &i in &indices {
                        let dash = &ranked[i];
                        let workers = d.workers.clone();
                        let tx = tx.clone();
                        let cancel = cancel.clone();
                        scope.spawn(move || {
                            let _guard = crate::shim_store::WorkerGuard::new(&workers);
                            let left = deadline.saturating_duration_since(Instant::now());
                            if left.is_zero() {
                                let _ = tx.send((
                                    i,
                                    PairVerdict {
                                        gate: None,
                                        reachable: ReachVerdict::Timeout,
                                        abandoned: true,
                                    },
                                ));
                                return;
                            }
                            let (reachable, probed) = std::thread::scope(|inner| {
                                let reach = inner.spawn(|| {
                                    self.tracks_reach_verdict(
                                        d,
                                        &dash.video_url,
                                        &dash.audio_url,
                                        left,
                                        Some(cancel.as_ref()),
                                    )
                                });
                                let probe = self.probe_dash_verdict(
                                    d,
                                    &dash.video_url,
                                    Some(left),
                                    Some(cancel.as_ref()),
                                );
                                (reach.join().unwrap_or(ReachVerdict::Timeout), probe)
                            });
                            let (gate, abandoned) = match probed {
                                Some((gate, abandoned)) => (Some(gate), abandoned),
                                None => (None, false),
                            };
                            let _ = tx.send((
                                i,
                                PairVerdict {
                                    gate,
                                    reachable,
                                    abandoned,
                                },
                            ));
                        });
                    }
                    drop(tx);
                    let mut received = 0usize;
                    let mut best_fast: Option<(u8, usize)> = None;
                    while received < wave_len && publish_at.is_none() {
                        let Ok((i, verdict)) = rx.recv() else {
                            break;
                        };
                        received += 1;
                        record(&mut best_fast, i, verdict);
                        if best_fast.is_some() {
                            while let Ok((j, verdict)) = rx.try_recv() {
                                record(&mut best_fast, j, verdict);
                            }
                            publish_at = best_fast;
                            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                            break;
                        }
                    }
                });
            }
            if let Some((best_tier, bi)) = publish_at {
                let dash = &ranked[bi];
                if best_tier > 0 {
                    plx_base::eventlog::log(&format!(
                        "trailer: dash pair published below fast tier itag={} height={} tier={best_tier} rk={parent} — first playable in budget",
                        dash.video_itag, dash.height
                    ));
                }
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
                return match row {
                    Some(row) => PublishOutcome::Published(row),
                    None => {
                        if saw_open_failure {
                            self.evict_dead_urls(parent, youtube_id);
                            PublishOutcome::UrlsRefused
                        } else {
                            PublishOutcome::Unpublishable
                        }
                    }
                };
            }
            // No tier-0/1 pair: the verified muxed floor gets its chance next,
            // then a deferred tier-2/3 pair, then failure.
        }
        if !ranked.is_empty() {
            // The verified muxed row is the floor under everything except a
            // tail-served DASH pair: autoplay still plays 360p instead of
            // erroring on idx0, and a reliable 360p beats a tail-refused pair.
            // Only a real progressive row may be probed here. Falling back to
            // `resolved.url` on a DASH answer probes the video-ONLY track as if it were
            // muxed: it always fails the AAC check, costs a head probe on a heavy
            // rendition, and hides "there is no 360p floor" behind a generic refusal.
            // YouTube's ANDROID client now answers `formats` empty, so this is the usual
            // shape, not a corner.
            let mut muxed_eviction = saw_open_failure;
            let muxed_row = match resolved.muxed_url.clone() {
                Some(muxed_url) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    let (muxed_gate, muxed_abandoned) = if left.is_zero() {
                        (ProbeGate::Refused, true)
                    } else {
                        self.probe_ok_muxed_verdict(d, &muxed_url, Some(left))
                    };
                    if muxed_gate == ProbeGate::OpenFailed && !muxed_abandoned {
                        muxed_eviction = true;
                    }
                    if muxed_gate != ProbeGate::Ok {
                        plx_base::eventlog::log(&format!(
                            "trailer: muxed probe refusal rk={parent} (dash fallback)"
                        ));
                        None
                    } else {
                        let mut muxed_only = resolved.clone();
                        muxed_only.dash = None;
                        muxed_only.dash_alternates.clear();
                        self.build_trailer_row(
                            parent,
                            index,
                            &muxed_only,
                            youtube_id,
                            &candidate.title,
                        )
                    }
                }
                None => {
                    plx_base::eventlog::log(&format!(
                        "trailer: no muxed row rk={parent} — the decoder has no 360p floor"
                    ));
                    None
                }
            };
            if let Some(row) = muxed_row {
                return PublishOutcome::Published(row);
            }
            // No verified muxed row: a deferred tier-2/3 pair still publishes —
            // first playable in budget beats an error surface.
            if let Some((_, bi)) = deferred_dash {
                let dash = &ranked[bi];
                plx_base::eventlog::log(&format!(
                    "trailer: dash pair published below fast tier itag={} height={} rk={parent} — first playable in budget",
                    dash.video_itag, dash.height
                ));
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
                return match row {
                    Some(row) => PublishOutcome::Published(row),
                    None => {
                        if saw_open_failure {
                            self.evict_dead_urls(parent, youtube_id);
                            PublishOutcome::UrlsRefused
                        } else {
                            PublishOutcome::Unpublishable
                        }
                    }
                };
            }
            if muxed_eviction {
                self.evict_dead_urls(parent, youtube_id);
                return PublishOutcome::UrlsRefused;
            }
            return PublishOutcome::Unpublishable;
        }
        let Some(muxed_url) = resolved.muxed_url.clone() else {
            plx_base::eventlog::log(&format!(
                "trailer: no muxed row rk={parent} — the decoder has no 360p floor"
            ));
            return PublishOutcome::Unpublishable;
        };
        let left = deadline.saturating_duration_since(Instant::now());
        let (muxed_gate, muxed_abandoned) = if left.is_zero() {
            (ProbeGate::Refused, true)
        } else {
            self.probe_ok_muxed_verdict(d, &muxed_url, Some(left))
        };
        if muxed_gate != ProbeGate::Ok {
            plx_base::eventlog::log(&format!("trailer: muxed probe refusal rk={parent}"));
            if muxed_gate == ProbeGate::OpenFailed && !muxed_abandoned {
                self.evict_dead_urls(parent, youtube_id);
                return PublishOutcome::UrlsRefused;
            }
            return PublishOutcome::Unpublishable;
        }
        let row = self.build_trailer_row(
            parent,
            index,
            &resolved,
            youtube_id,
            &candidate.title,
        );
        match row {
            Some(row) => PublishOutcome::Published(row),
            None => {
                if saw_open_failure {
                    self.evict_dead_urls(parent, youtube_id);
                    PublishOutcome::UrlsRefused
                } else {
                    PublishOutcome::Unpublishable
                }
            }
        }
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
    /// `deadline` is the caller's press budget end: a resolve must not start
    /// work it cannot finish inside it (the production resolver bounds its
    /// gate wait and its internal budget by it; test fakes ignore it).
    fn resolve(&self, youtube_id: &str, deadline: Instant) -> ResolveOutcome;

    /// Boot prime: mint the innertube visitor token now, in the background, so
    /// the first trailer click pays neither the probe POST nor the retry a
    /// stale token would cost (issue #5). Default no-op (test fakes,
    /// `NullTrailerResolver`). Any failure is silent: the first real resolve
    /// refreshes exactly as before prime existed. Called once at startup on its
    /// own thread; the process decipher gate serializes it against resolves.
    fn prime(&self) {}

    /// Drop a cached visitor identity so the next resolve mints a fresh one.
    /// The publish gate calls this before reminting the same id after every
    /// rendition's signed URLs refused to open: a mint from a stale visitor
    /// token is a measurable all-403 wave, so the same-press recovery must not
    /// reuse that token. Default no-op (test fakes, `NullTrailerResolver`).
    fn invalidate_visitor(&self) {}

    /// True when this id was refused in a way no retry can fix (YouTube's
    /// anonymous `LOGIN_REQUIRED` age gate). The shim uses it to decide whether
    /// asking TMDB for the title's other trailers is worth a network hop; a
    /// plain transient failure must not trigger one.
    fn blocked(&self, _youtube_id: &str) -> bool {
        false
    }

    /// YouTube's own title search, used only when the metadata candidates were
    /// refused (the anonymous age gate, a bot wall, a deleted id) — or, on the
    /// autoplay tile, when `GATED_BAIL` of them landed in the block map and the
    /// rest of the list was skipped unasked.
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
    /// `0` when unknown. The resolver ranks pairs against it (never offering a
    /// rendition the set cannot decode); the scan itself is publish-first and
    /// does not chase the ceiling any more.
    fn max_height(&self) -> i64 {
        0
    }
}

/// Always `Refused`. The default in tests and on hosts with no resolver.
pub struct NullTrailerResolver;

impl TrailerResolver for NullTrailerResolver {
    fn resolve(&self, _youtube_id: &str, _deadline: Instant) -> ResolveOutcome {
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
    deadline: Instant,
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
        return match resolver.resolve(youtube_id, deadline) {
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
    fn search_answers_and_substitutes_persist_across_instances() {
        struct SearchFake {
            hits: Vec<SearchHit>,
            searches: Arc<std::sync::atomic::AtomicUsize>,
        }
        impl TrailerResolver for SearchFake {
            fn resolve(&self, _youtube_id: &str, _deadline: Instant) -> ResolveOutcome {
                ResolveOutcome::Refused
            }
            fn search(&self, _query: &str) -> Option<Vec<SearchHit>> {
                self.searches.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Some(self.hits.clone())
            }
        }
        let parent = RatingKey(4242);
        let hits = vec![SearchHit {
            youtube_id: "SSSSSSSSSSS".into(),
            title: "Some Film Official Trailer".into(),
        }];
        let dir = std::env::temp_dir().join(format!(
            "plx_pmsshim_searchsub_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("t.redb");
        {
            let store = plx_nuvio_store::Store::open_at(&path).unwrap();
            let mut state = TrailerState::new(Some(store));
            let searches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            state.resolver = Box::new(SearchFake {
                hits: hits.clone(),
                searches: searches.clone(),
            });
            assert_eq!(state.search_now("Some Film 2024 trailer"), hits);
            assert_eq!(searches.load(std::sync::atomic::Ordering::SeqCst), 1);
            state.remember_substitute(parent, 1, "SSSSSSSSSSS");
        }
        {
            let store = plx_nuvio_store::Store::open_at(&path).unwrap();
            let mut state = TrailerState::new(Some(store));
            let searches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            state.resolver = Box::new(SearchFake {
                hits: Vec::new(),
                searches: searches.clone(),
            });
            assert_eq!(
                state.cached_search("Some Film 2024 trailer"),
                Some(hits),
                "the persisted search answer is reused without asking again"
            );
            assert_eq!(searches.load(std::sync::atomic::Ordering::SeqCst), 0);
            assert_eq!(
                state.remembered_substitute(parent, 1).as_deref(),
                Some("SSSSSSSSSSS"),
                "the per-tile substitute survives the restart"
            );
            state.forget_substitute(parent, 1);
        }
        {
            let store = plx_nuvio_store::Store::open_at(&path).unwrap();
            let state = TrailerState::new(Some(store));
            assert_eq!(
                state.remembered_substitute(parent, 1),
                None,
                "a forgotten substitute stays forgotten after a restart"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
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
            fn resolve(&self, _youtube_id: &str, _deadline: Instant) -> ResolveOutcome {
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
                        resolve_cached(resolver, cache, flight, "youtube123", Instant::now() + Duration::from_secs(30)),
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
            fn resolve(&self, _youtube_id: &str, _deadline: Instant) -> ResolveOutcome {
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
        assert_eq!(resolve_cached(&resolver, &cache, &flight, "youtube123", Instant::now() + Duration::from_secs(30)), None);
        assert_eq!(cache.get("youtube123"), None, "a transient caches nothing");
        assert_eq!(
            resolve_cached(&resolver, &cache, &flight, "youtube123", Instant::now() + Duration::from_secs(30)),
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
            fn resolve(&self, _youtube_id: &str, _deadline: Instant) -> ResolveOutcome {
                self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                ResolveOutcome::Refused
            }
        }
        let resolver = RefusingResolver {
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let cache = TrailerCache::new();
        let flight = crate::shim_flight::Flight::default();
        assert_eq!(resolve_cached(&resolver, &cache, &flight, "youtube123", Instant::now() + Duration::from_secs(30)), None);
        assert_eq!(resolve_cached(&resolver, &cache, &flight, "youtube123", Instant::now() + Duration::from_secs(30)), None);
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
            fn resolve(&self, _youtube_id: &str, _deadline: Instant) -> ResolveOutcome {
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
            std::thread::spawn(move || resolve_cached(&*resolver, &cache, &flight, "youtube123", Instant::now() + Duration::from_secs(30)))
        };
        // Wait until the leader is inside resolve(), so the waiter below
        // deterministically joins its flight instead of leading itself.
        while !resolver.entered.load(std::sync::atomic::Ordering::SeqCst) {
            std::thread::yield_now();
        }
        let waiter = {
            let (resolver, cache, flight) = (resolver.clone(), cache.clone(), flight.clone());
            std::thread::spawn(move || resolve_cached(&*resolver, &cache, &flight, "youtube123", Instant::now() + Duration::from_secs(30)))
        };
        assert_eq!(leader.join().expect("leader thread"), None);
        assert_eq!(waiter.join().expect("waiter thread"), None);
        assert_eq!(
            resolver.calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the joined group spent one attempt, not one per caller"
        );
        assert_eq!(
            resolve_cached(&*resolver, &cache, &flight, "youtube123", Instant::now() + Duration::from_secs(30)),
            Some(resolved()),
            "a new caller retries and resolves"
        );
        assert_eq!(resolver.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

}
