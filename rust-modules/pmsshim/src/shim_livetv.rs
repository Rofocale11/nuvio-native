//! Live TV, served from the installed addon catalogs.
//!
//! The front end's Live TV stack is the Plex one (`plx_data::livetv`, `screens::livetv`): it
//! discovers a DVR through `/media/providers`, lists the lineup, reads the guide grid, tunes a
//! channel into a session and plays that session's HLS playlist. This module answers exactly
//! those PMS routes from the Stremio addons the user has installed: every item of a `tv`
//! catalog is one channel, the item on now is its airing, and tuning resolves the item's first
//! playable stream.
//!
//! There is no EPG behind an addon, so each channel carries ONE synthesized airing covering the
//! current hour, titled with the item's own name: the guide is truthful about what is on and
//! says nothing it does not know. Channel numbers follow the catalogs' own order and are
//! reassigned when that order changes, which is why a session id is a hash of the item id and
//! not of the number.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aes::Aes128;
use cbc::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};
use cbc::Decryptor as CbcDecryptor;

#[path = "shim_livetv_sample_aes.rs"]
mod sample_aes;

use plx_stremio::model::Stream;
use serde_json::{json, Value};

use crate::shim_http::{Request, Response};
use crate::shim_pms::{container, Shim};

/// The one EPG provider this shim reports. Plex's shape is
/// `tv.plex.providers.epg.xmltv:<dvr>`, and the numeric suffix is the DVR key the tune path
/// names (`plx_plex::plex::livetv::live_tv_providers` reads exactly that).
pub(crate) const PROVIDER: &str = "tv.plex.providers.epg.nuvio:1";
/// The DVR key: the provider's suffix.
pub(crate) const DVR: &str = "1";
/// How many addon catalogs one lineup read walks. This bounds the work, not the choice of
/// sources: [`MAX_CHANNELS`] is what limits the lineup, so a catalog that happens to sit fifth in
/// the addon order must not become invisible. (At 4, a set with ten other addons in front of the
/// live ones produced an empty lineup: `mapped=0` on the set it was reported against.)
const MAX_SOURCE_CATALOGS: usize = 32;
/// The most channels one lineup holds. A single live catalog can list several hundred (TvVoo's
/// United Kingdom list is 579), and the old 200 cut that list in half in install order. This
/// bounds the response instead of the shape: a lineup of several hundred is one local reply, and
/// the guide reads it the same way.
const MAX_CHANNELS: usize = 800;
/// One airing covers an hour: the guide's window step is half an hour, so the on-now cell is
/// never narrower than two steps.
const AIRING_SECONDS: i64 = 3600;
/// The half hour the guide's window snaps to, repeated from
/// `plx_plex::plex::livetv::window_start` because this crate has no dependency on the client.
const WINDOW_STEP_SECONDS: i64 = 1800;
/// The first channel number. A lineup the shim invents is numbered from 1, the way every guide
/// a viewer has used is; starting at 100 made 1-99 look missing.
const FIRST_VCN: usize = 1;
/// How long a first channel read waits on the addons before answering with what has landed.
const CATALOG_WAIT: Duration = Duration::from_secs(2);
/// The stream resolve's deadline.
const STREAM_DEADLINE: Duration = Duration::from_secs(20);
/// How long a fetched playlist is reused: the decision and the playlist read after it are one
/// look at the live edge, and the player's next reload is seconds later.
const PLAYLIST_REUSE: Duration = Duration::from_secs(30);
/// Segments kept per session: a live window is a few dozen, and the old ones outlive a shift.
const MAX_SEGMENTS: usize = 400;
/// Tuned sessions kept before the stalest is dropped.
const MAX_SESSIONS: usize = 8;
/// Segments kept per session: repeat range reads of one segment, plus prefetched segments
/// awaiting consumption. The count must exceed the demuxer's live cushion depth in
/// segments (18s at 1–2s segments is 9–18 deep) plus the prefetch batch ahead of it — at
/// the previous eight, prefetched segments were evicted before consumption and the
/// demuxer paid full origin latency again anyway.
const PLAINTEXT_CACHE_SEGMENTS: usize = 24;
/// byte ceiling for that cache, so large segments cannot crowd the
/// television's RAM. Sized above the working set — cushion (18s) plus one prefetch batch
/// ahead of it, ~54s at 8 Mbit/s ≈ 54MB — because eviction is
/// oldest-first: a cap below the working set evicts the very segments the demuxer is
/// about to consume (measured: 4MB segments, batch 12 = 48MB working set vs a 32MB cap,
/// and the demuxer missed on nearly every segment after the first hits).
const PLAIN_CACHE_BYTES: usize = 64 * 1024 * 1024;
/// how many of the newest not-yet-cached segments one refresh hands to
/// background prefetches (see `spawn_prefetch` for why newest first). Each settles as
/// its own guarded thread, so a burst of fresh segments lands in parallel instead of
/// one origin latency after another.
const PREFETCH_BATCH: usize = 6;

/// Live TV's open sessions: what the last playlist read named, and the headers its host wants.
/// One entry per tuned session, refreshed as the live edge moves.
#[derive(Default)]
pub(crate) struct LiveSessions {
    map: HashMap<String, LiveSession>,
}

#[derive(Clone, Default)]
struct LiveSession {
    /// The stream's `proxyHeaders.request`, as `Name: value` lines.
    headers: Vec<String>,
    /// The media playlist URL the last successful walk resolved. A live refresh re-reads this
    /// one file; the candidate list behind it is re-walked only when it stops answering.
    base: Option<String>,
    /// The source has no `#EXT-X-ENDLIST`: its window slides, so the shim re-reads it on the
    /// player's own poll cadence instead of serving a 30-second-old copy. A stale copy has
    /// already slid past the sequence the demuxer expects next, and that media-sequence gap
    /// fails the refresh.
    live: bool,
    /// Key URI -> the 16 bytes it answered, fetched once for this session. A CDN's key is
    /// request-scoped but stable for the life of the tuned stream.
    keys: HashMap<String, Vec<u8>>,
    /// Per-segment key URI, IV and method for a playlist whose `#EXT-X-KEY` encrypts it. The
    /// player never sees the key tag: [`segment`] decrypts the bytes it proxies.
    segment_keys: BTreeMap<u64, SegmentKey>,
    /// HLS media sequence -> absolute segment URL, from the last playlist read.
    segments: BTreeMap<u64, String>,
    /// `#EXT-X-MAP` id -> absolute init-segment URL, for CMAF/fMP4 channels.
    maps: BTreeMap<String, String>,
    /// Whether the last rewritten playlist carries an `#EXT-X-MAP` (CMAF/fMP4).
    fmp4: bool,
    /// Media sequence -> the map id in force for that segment.
    segment_maps: BTreeMap<u64, String>,
    /// Init-segment bytes by map id, bounded with the window that references them.
    map_bytes: BTreeMap<String, Arc<Vec<u8>>>,
    /// Segment bytes (decrypted when the segment is encrypted) by media sequence, for the
    /// range reads the demuxer repeats against one segment and for segments prefetched
    /// ahead of need: the origin is fetched once per segment per session, and later reads
    /// answer from here. Bounded to the newest few segments (see
    /// [`PLAINTEXT_CACHE_SEGMENTS`]); a read past that window simply re-fetches.
    plain: BTreeMap<u64, Arc<Vec<u8>>>,
    /// Sequences a background prefetch has claimed (in flight or attempted): a prefetch
    /// marks its target before fetching, and a failed fetch keeps the mark — retrying a
    /// dead segment URL on every refresh would hammer the origin and spam the log, while
    /// the demuxer's own read in `segment` remains the fallback. Pruned with the window.
    prefetching: BTreeSet<u64>,
    /// The playlist as the player reads it: segment URIs point back at this shim.
    playlist: String,
    /// When `playlist` was fetched.
    at: Option<Instant>,
    /// When the last fetch attempt failed: a dead source list must not be re-walked on every
    /// player retry (each walk is seconds of playlist fetches), so failures are cached briefly.
    failed: Option<Instant>,
    /// A background warm (playlist fetch + probe) is running for this session: started by the
    /// tune, because neither fits inside the client's 25 s decision timeout on demand.
    warming: bool,
    /// A background live re-read ([`refresh_live`]) is running for this session: started by a
    /// playlist poll that found the cached copy stale, so the poll itself never waits on the
    /// origin. Cleared when the re-read lands or fails, or if its thread could not spawn.
    refreshing: bool,
}

/// How one segment's bytes are encrypted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyMethod {
    /// Whole-segment AES-128-CBC with PKCS#7 padding.
    Aes128,
    /// Apple SAMPLE-AES (MPEG-2 TS per-sample NAL/audio-frame encryption).
    SampleAes,
}

/// One segment's key material, as the media playlist declared it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SegmentKey {
    /// Absolute key URL, resolved against the playlist that named it.
    uri: String,
    /// The tag's explicit IV, or the segment's media sequence as a 128-bit big-endian number
    /// (RFC 8216 §5.2), which is what [`rewrite_session`] fills in.
    iv: [u8; 16],
    method: KeyMethod,
}

/// How long a failed playlist fetch is remembered before the candidates are walked again.
const FAILED_REUSE: Duration = Duration::from_secs(20);
/// How long a walk rests before retrying a candidate whose failure was the network's.
const RETRY_PAUSE: Duration = Duration::from_millis(600);
/// The most candidates one playlist fetch tries.
const MAX_CANDIDATES: usize = 5;
/// The overall budget of one playlist fetch walk, however many candidates it contains.
const PLAYLIST_BUDGET: Duration = Duration::from_secs(45);

impl LiveSessions {
    /// This session's state, inserted when absent, evicting the stalest session first.
    fn entry(&mut self, session: &str) -> &mut LiveSession {
        if !self.map.contains_key(session) && self.map.len() >= MAX_SESSIONS {
            if let Some(oldest) = self.map.iter().min_by_key(|(_, s)| s.at).map(|(k, _)| k.clone()) {
                self.map.remove(&oldest);
            }
        }
        self.map.entry(session.to_owned()).or_default()
    }

}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// The last half hour at or before `now` (Unix seconds), `plx_plex::plex::livetv::window_start`'s
/// rule.
fn window_start(now: i64) -> i64 {
    now - now.rem_euclid(WINDOW_STEP_SECONDS)
}

/// One channel: one addon catalog item.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
    id: String,
    vcn: String,
    name: String,
    thumb: String,
    /// The addon item's own type (`tv`, `channel`, `sport`, …). The stream resource is fetched
    /// at `/stream/<type>/<id>`, so a catalog this shim treats as channels must carry the type
    /// its addon declared, not the shim's word for it.
    type_: String,
}

impl Entry {
    /// The guide's channel id, which is also the tune's `{channel}` segment: path-safe by
    /// construction because it is derived from the number.
    fn grid_key(&self) -> String {
        format!("nuvio-{}", self.vcn)
    }

    /// The live session id: 16 hex digits of the item id's hash, so it survives a renumbering.
    fn session_id(&self) -> String {
        format!("{:016x}", fnv1a(self.id.as_bytes()))
    }
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// A channel name without the addon's leading badge ("📺 Canal+ 9 Dk" -> "Canal+ 9 Dk").
fn clean_name(raw: &str) -> String {
    let trimmed = raw.trim();
    let stripped = trimmed.trim_start_matches(|c: char| !c.is_alphanumeric()).trim();
    if stripped.is_empty() { trimmed.to_owned() } else { stripped.to_owned() }
}

/// The channels the installed addons offer, in catalog order, deduplicated by item id and
/// numbered from [`FIRST_VCN`]. Catalogs are read through the shim's shared catalog cache
/// (`Shim::catalog_range`), so Home's own fills warm this and a first read waits at most
/// [`CATALOG_WAIT`] TOTAL across every catalog: one shared deadline, each catalog gets
/// what remains of it. (Per-catalog waits let 32 slow catalogs hold a handler thread for
/// ~64 s — past the client's whole loopback budget — on a first guide open.)
///
/// The declarations come from `Shim::catalog_list_raw`, not the backend directly:
/// during a profile-switch hold the backend still describes the OUTGOING profile, and
/// reading its catalogs answered the incoming profile's lineup from the wrong addon
/// set (empty, when the outgoing profile had no TV catalogs — which the client then
/// latched as a definitive empty lineup). The hold-aware raw list serves the incoming
/// profile's snapshot instead, and `catalog_range` below already serves only its
/// durable rows in that window. Raw, not `catalog_list`: the Home catalogue
/// preferences hide a catalogue's Home shelf only, never its channels.
fn entries(shim: &Arc<Shim>) -> Vec<Entry> {
    let deadline = Instant::now() + CATALOG_WAIT;
    let catalogs: Vec<_> = shim
        .catalog_list_raw()
        .into_iter()
        .filter(|c| matches!(c.type_.as_str(), "tv" | "channel" | "sport"))
        .take(MAX_SOURCE_CATALOGS)
        .collect();
    let mut seen = HashSet::new();
    let mut out: Vec<Entry> = Vec::new();
    for catalog in catalogs {
        if out.len() >= MAX_CHANNELS {
            break;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let (rows, _) =
            shim.catalog_range(&catalog.key, None, None, None, 0, MAX_CHANNELS, remaining);
        for meta in rows {
            if out.len() >= MAX_CHANNELS {
                break;
            }
            if !seen.insert(meta.id.clone()) {
                continue;
            }
            out.push(Entry {
                id: meta.id,
                vcn: String::new(),
                name: clean_name(&meta.name),
                thumb: meta.poster.unwrap_or_default(),
                type_: catalog.type_.clone(),
            });
        }
    }
    for (i, entry) in out.iter_mut().enumerate() {
        entry.vcn = (FIRST_VCN + i).to_string();
    }
    out
}

/// How long the shim waits for one HLS playlist or segment. A signed live manifest can take
/// well over eight seconds to answer (measured 7-13 s against the sports addon), so this is a
/// generous bound, not a snappy one.
const PLAYLIST_WAIT_MS: u64 = 20_000;

/// Every playable stream the item's addons answer with, in answer order, deduplicated and
/// capped: a live source list routinely starts with a dead one (a 503 within seconds), and the
/// playlist fetch walks it until one answers with a real playlist.
fn streams_with(shim: &Arc<Shim>, type_: &str, id: &str) -> Vec<(String, Vec<String>)> {
    let mut found: Vec<(String, Vec<String>)> = Vec::new();
    // One catalog permit for the fetch, taken HERE — after every caller has snapshotted
    // the lineup via `entries()` — so addon streams fan-outs from channel surfing stay
    // inside the catalog-permit bound instead of reopening an unbounded hole (a warm
    // thread per session, each fanning out to every addon). Acquiring before `entries()`
    // would starve the very catalog fills it waits on; after it, the wait is only ours.
    let _permit = shim.acquire();
    let _ = shim.addon_backend().streams_fetch(
        type_,
        id,
        STREAM_DEADLINE,
        &mut |batch: &[Stream]| {
            for s in batch {
                if found.len() >= 8 {
                    break;
                }
                let Some(url) = s.url.clone().filter(|u| !u.is_empty()) else { continue };
                if found.iter().any(|(u, _)| u == &url) {
                    continue;
                }
                let headers = crate::shim_pms::proxy_headers_request(
                    s.behavior_hints.proxy_headers.as_ref(),
                );
                found.push((url, headers));
            }
        },
    );
    found
}

/// Why one read of a candidate produced nothing. The split is what a walk acts on, not a detail:
/// `Transport` is the network's answer — a connect or read timeout, a reset, a handshake that
/// never completed — and the same URL usually answers a second later, so the walk retries it.
/// `Refused` is the host's own answer (an error page that arrived as 200, a playlist naming no
/// variant, a segment this transport will not open) and another try only spends the tune's
/// budget.
enum FetchError {
    Transport,
    Refused(String),
}

impl FetchError {
    /// The words the event log prints. `Network` is what `plx_stremio::Error::Network`'s own
    /// `Debug` printed, so an existing log search keeps working.
    fn why(&self) -> &str {
        match self {
            Self::Transport => "Network",
            Self::Refused(why) => why,
        }
    }

    fn transient(&self) -> bool {
        matches!(self, Self::Transport)
    }
}

/// Whether an addon-http error's Debug spelling (`Status(503)`) is a transient HTTP
/// answer (429 or any 5xx) rather than the origin's final refusal.
fn transient_http_status(why: &str) -> bool {
    let Some(code) = why
        .strip_prefix("Status(")
        .and_then(|r| r.strip_suffix(')'))
        .and_then(|n| n.parse::<u32>().ok())
    else {
        return false;
    };
    code == 429 || (500..=599).contains(&code)
}

fn get_text(url: &str, headers: &[String]) -> Result<String, FetchError> {
    get_text_within(url, headers, PLAYLIST_WAIT_MS)
}

/// [`get_text`] with a caller's own deadline. A live refresh runs on the player's poll, so it
/// gets a short budget and leaves the cached window in place rather than holding the poll for
/// the tune's 20 seconds.
fn get_text_within(url: &str, headers: &[String], budget_ms: u64) -> Result<String, FetchError> {
    let bytes = plx_stremio::addon_http::request_raw(
        url,
        "GET",
        headers,
        None,
        plx_stremio::addon_http::within_ms(budget_ms),
    )
    // The class is read from the error's own spelling (`Network` is what the transport failure
    // prints) rather than by naming its type: `pmsshim` may name `stremio`, but the layer checker
    // resolves a bare `Error::…` to the application's error type and refuses the file.
    .map_err(|e| {
        let why = format!("{e:?}");
        // A 429/5xx is the origin asking us to come back, not its final word: classifying
        // it `Refused` latched a whole mirror list dead for FAILED_REUSE on a transient
        // overload. Transport-class (retried once, never latched) like a network failure.
        if why == "Network" || transient_http_status(&why) {
            FetchError::Transport
        } else {
            FetchError::Refused(why)
        }
    })?;
    String::from_utf8(bytes).map_err(|_| FetchError::Refused("not utf8".to_owned()))
}

/// One candidate stream read as a media playlist: follow one master level, then require the
/// `#EXTM3U`/`#EXTINF` shape a media playlist has. Anything else (an error page that arrived
/// as 200, a web player page) is not a playlist whatever its status was.
fn fetch_playlist(url: &str, headers: &[String]) -> Result<(String, String), FetchError> {
    let mut base = url.to_owned();
    let mut text = get_text(&base, headers)?;
    if text.contains("#EXT-X-STREAM-INF") {
        let variant = master_variant(&text)
            .ok_or_else(|| FetchError::Refused("master playlist names no variant".to_owned()))?;
        base = resolve_url(&base, variant)
            .ok_or_else(|| FetchError::Refused("variant does not resolve".to_owned()))?;
        text = get_text(&base, headers)?;
    }
    let trimmed = text.trim_start();
    if !trimmed.starts_with("#EXTM3U") || !text.contains("#EXTINF") {
        return Err(FetchError::Refused("not a media playlist".to_owned()));
    }
    Ok((base, text))
}

/// The variant URI a master playlist should be followed to: the highest `BANDWIDTH`,
/// first on a tie — the same policy the probe and the demuxer apply, so the playlist this
/// walk rewrites is the rendition the decision probes and the player opens. (It followed
/// the FIRST variant until the 2026-12-11 audit: a channel whose first variant was an
/// audio-only or unsupported rendition failed here while its top rendition would play.)
/// A variant with no BANDWIDTH reads as 0, so in an unlabelled master the first wins.
fn master_variant(text: &str) -> Option<&str> {
    let mut best: Option<(u64, &str)> = None;
    let mut pending_bw = 0u64;
    for raw in text.lines() {
        let line = raw.trim();
        if let Some(attrs) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            pending_bw = attributes(attrs)
                .into_iter()
                .find_map(|(name, value)| {
                    name.eq_ignore_ascii_case("BANDWIDTH").then(|| value.parse().ok())
                })
                .flatten()
                .unwrap_or(0);
        } else if !line.is_empty() && !line.starts_with('#') {
            if best.is_none_or(|(bw, _)| pending_bw > bw) {
                best = Some((pending_bw, line));
            }
            pending_bw = 0;
        }
    }
    best.map(|(_, uri)| uri)
}

fn host_of(url: &str) -> &str {
    // Userinfo stripped: this string reaches the event log, and an authority can carry
    // `user:pass@` credentials that have no business there.
    url.split('/').nth(2).unwrap_or("").rsplit('@').next().unwrap_or("")
}

/// The normalized origin key (`scheme://host:port`, scheme-default port filled in,
/// userinfo dropped) two URLs are pinned against each other by.
fn origin_key(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    if host_port.is_empty() {
        return None;
    }
    let writes_port = match host_port.find(']') {
        Some(end) => host_port[end + 1..].starts_with(':'),
        None => host_port.contains(':'),
    };
    let default_port = if scheme.eq_ignore_ascii_case("https") { 443 } else { 80 };
    Some(if writes_port {
        format!("{}://{host_port}", scheme.to_ascii_lowercase())
    } else {
        format!("{}://{host_port}:{default_port}", scheme.to_ascii_lowercase())
    })
}

/// `headers` is the candidate stream's `proxyHeaders` — possibly an Authorization or
/// Cookie the addon meant for ITS host. They are sent only to that same origin (the
/// playlist URL's origin): a segment or key URI on another host gets none, so credentials
/// never ride to a CDN host named only by the playlist, and never cross onto a plaintext
/// downgrade of a different origin.
fn pinned_headers(url: &str, base: &str, headers: &[String]) -> Vec<String> {
    match (origin_key(url), origin_key(base)) {
        (Some(a), Some(b)) if a == b => headers.to_vec(),
        _ => Vec::new(),
    }
}

/// Resolve a URI against the URL it was read from.
fn resolve_url(base: &str, uri: &str) -> Option<String> {
    if uri.starts_with("http://") || uri.starts_with("https://") {
        return Some(uri.to_owned());
    }
    let (scheme, rest) = base.split_once("://")?;
    if let Some(stripped) = uri.strip_prefix("//") {
        return Some(format!("{scheme}://{stripped}"));
    }
    let authority_end = rest.find('/').map_or(base.len(), |i| i + scheme.len() + 3);
    let origin = &base[..authority_end];
    if uri.starts_with('/') {
        Some(format!("{origin}{uri}"))
    } else {
        Some(format!("{}/{uri}", &base[..base.rfind('/')?]))
    }
}

/// Fetch the session's live playlist, rewrite it through this shim and remember it. The probe
/// reads codecs from a shim-served segment, so this runs before the decision. Candidates are
/// tried in answer order until one answers with a media playlist whose segments this shim can
/// actually open; the failure of each is
/// logged, because a silent miss here reads downstream as "no codecs" and nothing more.
fn ensure_playlist(shim: &Arc<Shim>, session: &str) -> Option<()> {
    // A warmup from the tune may already be walking the candidates: wait for it rather than
    // starting a second walk (the player reads the playlist moments after the tune, and two
    // concurrent walks are what stalled its demuxer). Bounds keep the read inside any
    // transport stall budget; after them this call walks on its own behalf.
    let wait_deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let (fresh, warming) = {
            let guard = shim.live_sessions().lock().unwrap_or_else(|e| e.into_inner());
            match guard.map.get(session) {
                Some(s) => (
                    s.at.is_some_and(|t| t.elapsed() < PLAYLIST_REUSE),
                    s.warming,
                ),
                None => (false, false),
            }
        };
        if fresh {
            return Some(());
        }
        if !warming || Instant::now() >= wait_deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    {
        let guard = shim.live_sessions().lock().unwrap_or_else(|e| e.into_inner());
        let state = guard.map.get(session);
        if state.is_some_and(|s| s.at.is_some_and(|t| t.elapsed() < PLAYLIST_REUSE)) {
            return Some(());
        }
        if state.is_some_and(|s| s.failed.is_some_and(|t| t.elapsed() < FAILED_REUSE)) {
            return None;
        }
    }
    let fetched = ensure_playlist_walk(shim, session);
    match fetched {
        WalkOutcome::Ready => Some(()),
        WalkOutcome::Transient => None,
        WalkOutcome::Refused => {
            let mut guard = shim.live_sessions().lock().unwrap_or_else(|e| e.into_inner());
            guard.entry(session).failed = Some(Instant::now());
            None
        }
    }
}

/// One candidate, fetched and test-opened: a playlist is only useful if its segments can
/// actually be opened through the shim's transport. Some live hosts answer a segment with a
/// redirect off TLS onto a plaintext host, which `CurlSource` refuses on purpose; such a
/// candidate can never play here, whatever its playlist answered.
fn try_candidate(
    url: String,
    headers: Vec<String>,
) -> Result<(String, String, Vec<String>), FetchError> {
    let (base, text) = fetch_playlist(&url, &headers)?;
    let first_segment = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'))
        .and_then(|uri| resolve_url(&base, uri));
    let reachable = first_segment.as_deref().is_some_and(|segment| {
        crate::shim_pms::proxy_stream(segment, 0, None, headers.clone(), None).status != 502
    });
    if !reachable {
        return Err(FetchError::Refused("segments unreachable".to_owned()));
    }
    Ok((base, text, headers))
}

/// What one candidate walk came up with. Only `Refused` is remembered ([`FAILED_REUSE`]): the
/// candidates themselves answered that they cannot play here, while a `Transient` miss is the
/// network's word and the player's next poll is allowed to walk again.
enum WalkOutcome {
    Ready,
    Transient,
    Refused,
}

/// Walk order, capped: `.m3u8` URLs first (stable, so addon answer order survives inside
/// each class), then [`MAX_CANDIDATES`] — the cap AFTER the sort, so a real `.m3u8`
/// ranked sixth by the addon is tried ahead of five extensionless redirectors instead of
/// being truncated away unseen.
fn ranked_candidates(
    candidates: Vec<(String, Vec<String>)>,
) -> Vec<(String, Vec<String>)> {
    let mut ranked = candidates;
    ranked.sort_by_key(|(url, _)| !url.split('?').next().unwrap_or(url).contains(".m3u8"));
    ranked.truncate(MAX_CANDIDATES);
    ranked
}

fn ensure_playlist_walk(shim: &Arc<Shim>, session: &str) -> WalkOutcome {
    let Some(entry) = entries(shim).into_iter().find(|e| e.session_id() == session) else {
        return WalkOutcome::Refused;
    };
    let started = Instant::now();
    let candidates = streams_with(shim, &entry.type_, &entry.id);
    plx_base::eventlog::log(&format!(
        "livetv: playlist walk session={session} item={} candidates={}",
        entry.id,
        candidates.len()
    ));
    // Sequential, `.m3u8` URLs first: an extensionless endpoint is usually a redirector
    // whose segments answer off TLS onto plaintext (which `CurlSource` refuses, below),
    // while a real `.m3u8` playlist carries segment URLs that open directly. Trying the
    // redirectors first costs a whole playlist fetch each and is what stalled the demuxer.
    // Concurrent racing is no answer either: the media transport allows one open at a time,
    // so raced segment tests fail on contention, not on the segment.
    let candidates = ranked_candidates(candidates);
    let origin = shim.origin();
    let mut fetched = None;
    let mut tried = false;
    let mut refused = false;
    for (url, headers) in candidates {
        if started.elapsed() > PLAYLIST_BUDGET {
            plx_base::eventlog::log(&format!(
                "livetv: playlist session={session} budget exhausted"
            ));
            break;
        }
        // A transport failure is the set's network, not the candidate's answer: the first
        // connection to a host after the guide's artwork burst is exactly where a connect
        // timeout lands, and the same URL answers a second later. One retry, inside the same
        // budget, before walking on. A refusal is the candidate's own word and is not retried.
        let mut attempt = 0;
        loop {
            attempt += 1;
            tried = true;
            match try_candidate(url.clone(), headers.clone()) {
                Ok((base, text, headers)) => {
                    // The rewrite is part of THIS candidate's test, inside the loop: a
                    // playlist that fetches and opens but cannot be rewritten (an
                    // unsupported key method, an unresolvable segment URI) used to abort
                    // the whole walk and latch FAILED_REUSE while mirrors that would
                    // play were never tried. Refuse this candidate and walk on.
                    match rewrite_session(session, &base, &text, &origin) {
                        Ok(rewritten) => {
                            fetched = Some((base, text, headers, rewritten));
                        }
                        Err(e) => {
                            refused = true;
                            plx_base::eventlog::log(&format!(
                                "livetv: playlist session={session} candidate host={} rewrite failed: {e}",
                                host_of(&url),
                            ));
                        }
                    }
                    break;
                }
                Err(e) => {
                    if !e.transient() {
                        refused = true;
                    }
                    let retrying = e.transient() && attempt == 1;
                    plx_base::eventlog::log(&format!(
                        "livetv: playlist session={session} candidate host={} failed: {}{}",
                        host_of(&url),
                        e.why(),
                        if retrying { " (retrying)" } else { "" },
                    ));
                    if !retrying || started.elapsed() + RETRY_PAUSE > PLAYLIST_BUDGET {
                        break;
                    }
                    std::thread::sleep(RETRY_PAUSE);
                }
            }
        }
        if fetched.is_some() {
            break;
        }
    }
    let Some((base, text, headers, rewritten)) = fetched else {
        return if tried && !refused { WalkOutcome::Transient } else { WalkOutcome::Refused };
    };
    let live = !text.contains("#EXT-X-ENDLIST");
    let mut guard = shim.live_sessions().lock().unwrap_or_else(|e| e.into_inner());
    let state = guard.entry(session);
    state.headers = headers;
    state.base = Some(base);
    state.live = live;
    state.fmp4 = rewritten.fmp4;
    state.playlist = rewritten.playlist;
    state.segments.extend(rewritten.segments);
    state.segment_keys.extend(rewritten.segment_keys);
    state.maps.extend(rewritten.maps);
    state.segment_maps.extend(rewritten.segment_maps);
    if let Some(first) = state.segments.keys().next().copied() {
        state.segments.retain(|seq, _| seq.saturating_add(MAX_SEGMENTS as u64) > first);
        state.segment_keys.retain(|seq, _| seq.saturating_add(MAX_SEGMENTS as u64) > first);
        state.segment_maps.retain(|seq, _| seq.saturating_add(MAX_SEGMENTS as u64) > first);
        state.plain.retain(|seq, _| seq.saturating_add(MAX_SEGMENTS as u64) > first);
        state.prefetching.retain(|seq| seq.saturating_add(MAX_SEGMENTS as u64) > first);
        let used: BTreeSet<String> = state.segment_maps.values().cloned().collect();
        state.maps.retain(|id, _| used.contains(id));
        state.map_bytes.retain(|id, _| used.contains(id));
    }
    state.at = Some(Instant::now());
    state.failed = None;
    plx_base::eventlog::log(&format!(
        "livetv: playlist session={session} segments={}",
        state.segments.len()
    ));
    drop(guard);
    spawn_prefetch(shim, session);
    WalkOutcome::Ready
}

/// Rewrite a media playlist so every segment points back at this shim, and keep the
/// sequence -> source URL map the segment proxy reads. A child is resolved against the
/// playlist that named it: an addon CDN may use absolute, root-relative or bare names. Tag
/// lines are translated at this boundary too: only the tags the demuxer parses are
/// forwarded (see [`forwarded_tag`]).
#[derive(Debug)]
struct RewrittenSession {
    playlist: String,
    segments: BTreeMap<u64, String>,
    segment_keys: BTreeMap<u64, SegmentKey>,
    maps: BTreeMap<String, String>,
    segment_maps: BTreeMap<u64, String>,
    fmp4: bool,
}

fn rewrite_session(
    session: &str,
    base: &str,
    text: &str,
    origin: &str,
) -> Result<RewrittenSession, String> {
    let media_seq: u64 = text
        .lines()
        .find_map(|l| l.trim().strip_prefix("#EXT-X-MEDIA-SEQUENCE:"))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0);
    let mut rewritten = String::with_capacity(text.len());
    let mut segments = BTreeMap::new();
    let mut segment_keys = BTreeMap::new();
    let mut maps = BTreeMap::new();
    let mut segment_maps = BTreeMap::new();
    // The key and CMAF init map in force for the segments that follow, until the playlist
    // names another.
    let mut key: Option<(String, Option<[u8; 16]>, KeyMethod)> = None;
    let mut map_id: Option<String> = None;
    let mut fmp4 = false;
    let mut index = 0u64;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            rewritten.push('\n');
        } else if let Some(attrs) = trimmed.strip_prefix("#EXT-X-KEY:") {
            // Never forwarded: the player is served clear media (or media decrypted per sample),
            // so a `#EXT-X-KEY` it saw would only make its parser refuse an otherwise playable
            // channel.
            key = parse_key(attrs, base)?;
        } else if let Some(attrs) = trimmed.strip_prefix("#EXT-X-MAP:") {
            // CMAF/fMP4: the init segment is proxied through its own shim route and the map tag
            // is rewritten to point there. Byte-range maps are refused by name.
            let mut raw = None;
            for (name, value) in attributes(attrs) {
                match name.to_ascii_uppercase().as_str() {
                    "URI" => raw = Some(value.to_owned()),
                    "BYTERANGE" => {
                        return Err("byte-range HLS segments are not playable here".to_owned())
                    }
                    _ => {}
                }
            }
            let raw = raw.ok_or_else(|| "EXT-X-MAP has no URI".to_owned())?;
            let url = resolve_url(base, &raw)
                .ok_or_else(|| "unresolvable HLS map URI".to_owned())?;
            let id = format!("{:016x}", fnv1a(url.as_bytes()));
            maps.insert(id.clone(), url);
            map_id = Some(id.clone());
            fmp4 = true;
            rewritten.push_str(&format!(
                "#EXT-X-MAP:URI=\"{origin}/livetv/map/{session}/{id}.mp4\"\n"
            ));
        } else if trimmed.starts_with("#EXT-X-BYTERANGE") {
            return Err("byte-range HLS segments are not playable here".to_owned());
        } else if trimmed.starts_with('#') {
            // Only the tags the player's demuxer parses cross into the rewritten playlist:
            // a hint or ad-marker tag a CDN splices into the window (`#EXT-OATCLS-SCTE35`,
            // `#EXT-X-CUE-OUT`, …) would otherwise reach its strict PMS-dialect parser, which
            // rejects the whole playlist for one of them and ends playback minutes in
            // (device log: `media rejected: unsupported HLS tag #EXT-OATCLS-SCTE35`).
            if forwarded_tag(trimmed) {
                rewritten.push_str(line);
                rewritten.push('\n');
            }
        } else {
            let seq = media_seq
                .checked_add(index)
                .ok_or_else(|| "media sequence overflow".to_owned())?;
            index += 1;
            let url = resolve_url(base, trimmed)
                // No raw URI in the error: segment URIs carry signed query strings, and
                // this text reaches the event log.
                .ok_or_else(|| "unresolvable segment URI".to_owned())?;
            segments.insert(seq, url);
            if let Some((uri, iv, method)) = &key {
                segment_keys.insert(
                    seq,
                    SegmentKey {
                        uri: uri.clone(),
                        iv: iv.unwrap_or_else(|| iv_from_sequence(seq)),
                        method: *method,
                    },
                );
            }
            if let Some(id) = &map_id {
                segment_maps.insert(seq, id.clone());
            }
            let extension = if map_id.is_some() { "m4s" } else { "ts" };
            rewritten.push_str(&format!(
                "{origin}/livetv/seg/{session}/{seq}.{extension}\n"
            ));
        }
    }
    if fmp4
        && segment_keys
            .values()
            .any(|key| key.method == KeyMethod::SampleAes)
    {
        return Err("SAMPLE-AES for fMP4 HLS is not supported".to_owned());
    }
    Ok(RewrittenSession {
        playlist: rewritten,
        segments,
        segment_keys,
        maps,
        segment_maps,
        fmp4,
    })
}

/// Whether a playlist tag is forwarded into the rewritten playlist: only the tags the
/// demuxer's parser consumes (`parse_media` in `plx_play_feed`). Everything else a CDN
/// emits — ad markers, cue ranges, discontinuity markers, session data — is dropped here,
/// where the foreign playlist is translated into PMS dialect, instead of failing the whole
/// playlist downstream. `#EXT-X-KEY` never reaches this (the rewrite loop consumes it into
/// the segment-key map), and `#EXT-X-MAP` drops with the hints: an fMP4 init segment is not
/// playable through the TS demuxer either way, and the refusal then names the segment
/// shape instead of a tag.
fn forwarded_tag(line: &str) -> bool {
    const FORWARDED: [&str; 11] = [
        "#EXTM3U",
        "#EXTINF:",
        "#EXT-X-VERSION:",
        "#EXT-X-TARGETDURATION:",
        "#EXT-X-MEDIA-SEQUENCE:",
        "#EXT-X-PLAYLIST-TYPE:",
        "#EXT-X-PROGRAM-DATE-TIME:",
        "#EXT-X-START:",
        "#EXT-X-ALLOW-CACHE:",
        "#EXT-X-INDEPENDENT-SEGMENTS",
        "#EXT-X-ENDLIST",
    ];
    FORWARDED.iter().any(|tag| line.starts_with(tag))
}

/// Read one `#EXT-X-KEY` attribute list. `None` means the following segments are clear (METHOD
/// NONE); AES-128 (whole-segment TS) and clear-key SAMPLE-AES (identity key, per-sample TS) are
/// the encryptions this shim proxies and decrypts. Any other method, a non-identity key format
/// (DRM), or a missing key URL is refused rather than played as garbage.
fn parse_key(
    attrs: &str,
    base: &str,
) -> Result<Option<(String, Option<[u8; 16]>, KeyMethod)>, String> {
    let mut method = None;
    let mut uri = None;
    let mut iv = None;
    let mut key_format = None;
    for (name, value) in attributes(attrs) {
        match name.to_ascii_uppercase().as_str() {
            "METHOD" => method = Some(value.to_owned()),
            "URI" => uri = Some(value.to_owned()),
            "IV" => iv = parse_iv(value),
            "KEYFORMAT" => key_format = Some(value.to_owned()),
            _ => {}
        }
    }
    let method = method.unwrap_or_default();
    if method.eq_ignore_ascii_case("NONE") {
        return Ok(None);
    }
    let kind = if method.eq_ignore_ascii_case("AES-128") {
        KeyMethod::Aes128
    } else if method.eq_ignore_ascii_case("SAMPLE-AES") {
        KeyMethod::SampleAes
    } else {
        return Err(format!("HLS encryption METHOD={method}"));
    };
    if key_format.as_deref().is_some_and(|f| !f.eq_ignore_ascii_case("identity")) {
        return Err("HLS encryption is not identity key format (DRM)".to_owned());
    }
    let raw = uri.ok_or_else(|| format!("{method} key has no URI"))?;
    let url = resolve_url(base, &raw).ok_or_else(|| "unresolvable HLS key URI".to_owned())?;
    Ok(Some((url, iv, kind)))
}

/// Split an attribute list on commas that are not inside a quoted string (`URI` values are
/// URLs and routinely contain them).
fn attributes(text: &str) -> Vec<(&str, &str)> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut quoted = false;
    for (i, b) in text.bytes().enumerate() {
        match b {
            b'"' => quoted = !quoted,
            b',' if !quoted => {
                push_attribute(&text[start..i], &mut out);
                start = i + 1;
            }
            _ => {}
        }
    }
    push_attribute(&text[start..], &mut out);
    out
}

fn push_attribute<'a>(part: &'a str, out: &mut Vec<(&'a str, &'a str)>) {
    if let Some((name, value)) = part.split_once('=') {
        let name = name.trim();
        let value = value.trim().trim_matches('"');
        if !name.is_empty() {
            out.push((name, value));
        }
    }
}

/// `IV=0x…`: exactly 32 hex digits after the prefix. Anything else is left to the sequence
/// default rather than decrypting with a wrong IV.
fn parse_iv(value: &str) -> Option<[u8; 16]> {
    let hex = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))?;
    if hex.len() != 32 {
        return None;
    }
    let mut iv = [0u8; 16];
    for (i, byte) in iv.iter_mut().enumerate() {
        *byte = u8::from_str_radix(hex.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(iv)
}

/// RFC 8216 §5.2: with no explicit IV, the segment's media sequence number is the IV, as a
/// 128-bit big-endian integer.
fn iv_from_sequence(seq: u64) -> [u8; 16] {
    let mut iv = [0u8; 16];
    iv[8..].copy_from_slice(&seq.to_be_bytes());
    iv
}

/// How stale a live window may be before the shim re-reads it. The source slides one segment
/// per target duration; a copy older than that no longer contains the sequence the demuxer
/// expects next, and the tracker rejects the gap rather than silently jumping.
const LIVE_PLAYLIST_REUSE: Duration = Duration::from_secs(1);

/// Re-read a live session's media playlist from the URL the walk resolved, on the player's
/// own poll cadence. A failure leaves the cached copy in place; the 30-second walk behind it
/// re-resolves the candidate list when the source itself has moved.
fn refresh_live(shim: &Arc<Shim>, session: &str) {
    let Some((base, headers)) = ({
        let guard = shim.live_sessions().lock().unwrap_or_else(|e| e.into_inner());
        guard.map.get(session).and_then(|s| {
            (s.live && s.at.map_or(true, |t| t.elapsed() >= LIVE_PLAYLIST_REUSE))
                .then(|| (s.base.clone(), s.headers.clone()))
        })
    }) else {
        return;
    };
    let Some(base) = base else { return };
    // Timed so a slow origin answer is visible in the log (threshold below): a burst of
    // `new=0` polls at the demuxer cannot otherwise be told apart from CDN edge-cache lag
    // (fast answers, unchanged playlist) versus a slow origin (seconds per answer).
    let started = Instant::now();
    let fetched = get_text_within(&base, &headers, 4_000);
    let origin_ms = started.elapsed().as_millis();
    let Ok(text) = fetched else {
        if origin_ms >= 1_000 {
            plx_base::eventlog::log(&format!(
                "livetv: slow origin refresh session={session} ms={origin_ms} failed"
            ));
        }
        return;
    };
    // A glitchy 200 (an HTML error page, a truncated head) must not replace a good cached
    // window: validate the media-playlist shape before swapping anything in.
    let shape = text.trim_start_matches('\u{feff}').trim_start();
    if !shape.starts_with("#EXTM3U") || !text.contains("#EXTINF") {
        return;
    }
    let origin = shim.origin();
    let Ok(rewritten) = rewrite_session(session, &base, &text, &origin) else {
        return;
    };
    let mut guard = shim.live_sessions().lock().unwrap_or_else(|e| e.into_inner());
    let state = guard.entry(session);
    let changed = state.playlist != rewritten.playlist;
    state.fmp4 = rewritten.fmp4;
    state.playlist = rewritten.playlist;
    state.segments.extend(rewritten.segments);
    state.segment_keys.extend(rewritten.segment_keys);
    state.maps.extend(rewritten.maps);
    state.segment_maps.extend(rewritten.segment_maps);
    if let Some(first) = state.segments.keys().next().copied() {
        state.segments.retain(|seq, _| seq.saturating_add(MAX_SEGMENTS as u64) > first);
        state.segment_keys.retain(|seq, _| seq.saturating_add(MAX_SEGMENTS as u64) > first);
        state.segment_maps.retain(|seq, _| seq.saturating_add(MAX_SEGMENTS as u64) > first);
        state.plain.retain(|seq, _| seq.saturating_add(MAX_SEGMENTS as u64) > first);
        state.prefetching.retain(|seq| seq.saturating_add(MAX_SEGMENTS as u64) > first);
        let used: BTreeSet<String> = state.segment_maps.values().cloned().collect();
        state.maps.retain(|id, _| used.contains(id));
        state.map_bytes.retain(|id, _| used.contains(id));
    }
    state.at = Some(Instant::now());
    state.failed = None;
    drop(guard);
    if origin_ms >= 1_000 {
        plx_base::eventlog::log(&format!(
            "livetv: slow origin refresh session={session} ms={origin_ms} changed={changed}"
        ));
    }
    spawn_prefetch(shim, session);
}

/// A query bound by prefix, because the operator is part of the key (`beginsAt%3C=` arrives as
/// `beginsAt<` once decoded) and the exact spelling is the Plex client's business.
fn bound(req: &Request, prefix: &str) -> Option<i64> {
    req.query.iter().find(|(k, _)| k.starts_with(prefix)).and_then(|(_, v)| v.parse().ok())
}

/// `GET /media/providers`.
pub(crate) fn providers() -> Response {
    Response::json(&container(json!({
        "MediaProvider": [{"identifier": PROVIDER, "protocols": "livetv", "title": "Live TV & DVR"}]
    })))
}

/// `GET /livetv/dvrs`.
pub(crate) fn dvrs() -> Response {
    Response::json(&container(json!({
        "Dvr": [{
            "key": DVR,
            "uuid": "nuvio-livetv",
            "language": "en",
            "country": "US",
            "lineup": "lineup://nuvio",
            "epgIdentifier": PROVIDER,
            "Device": [{"key": DVR, "status": "alive", "state": "enabled", "make": "Nuvio", "tuners": "16"}],
        }]
    })))
}

/// `GET /{epg}/lineups/dvr/channels`.
pub(crate) fn channels(shim: &Arc<Shim>) -> Response {
    let rows: Vec<Value> = entries(shim)
        .iter()
        .map(|e| {
            json!({
                "id": e.grid_key(), "gridKey": e.grid_key(), "vcn": e.vcn,
                "thumb": e.thumb, "title": e.name, "callSign": e.name,
            })
        })
        .collect();
    // While a profile-switch hold is up, an empty lineup is NOT this profile's answer: the
    // incoming addons have not landed and its durable rows may not have been filled yet.
    // Answering a successful empty made the client's discovery complete, latching presence
    // Absent for a Live-TV profile until relaunch. Fail the read instead — the client
    // keeps its seeded/unknown presence and retries on its backoff, and the addon install
    // re-asks at once (the app's addon generation). A non-empty snapshot answer stands:
    // those are the incoming profile's own durable channels.
    if rows.is_empty() && shim.switching_profiles() {
        return Response::json_status(503, &json!({"error": "profile switch in flight"}));
    }
    Response::json(&container(json!({ "Channel": rows })))
}

/// `GET /{epg}/grid?beginsAt<=…&endsAt>=…`: one airing per channel, the current one.
pub(crate) fn grid(shim: &Arc<Shim>, req: &Request) -> Response {
    let at = now();
    let start = window_start(at);
    let until = bound(req, "beginsAt").unwrap_or(start + WINDOW_STEP_SECONDS * 3);
    let floor = bound(req, "endsAt").unwrap_or(start);
    let metadata: Vec<Value> = entries(shim)
        .iter()
        .filter_map(|e| {
            let (begins, ends) = (start, start + AIRING_SECONDS);
            (ends >= floor && begins <= until).then(|| {
                json!({
                    "ratingKey": e.id, "type": "movie", "title": e.name,
                    "thumb": e.thumb, "summary": "",
                    "Media": [{
                        "channelVcn": e.vcn, "channelIdentifier": e.grid_key(),
                        "protocol": "livetv", "beginsAt": begins, "endsAt": ends, "onAir": true,
                    }],
                })
            })
        })
        .collect();
    Response::json(&container(json!({ "Metadata": metadata })))
}

/// `POST /livetv/dvrs/{dvr}/channels/{channel}/tune`: the session the decision and the playlist
/// are then read under.
pub(crate) fn tune(shim: &Arc<Shim>, channel: &str) -> Response {
    // While a profile-switch hold is up the lineup can resolve from the incoming snapshot
    // but streams still come from the outgoing backend — refuse rather than walk the wrong
    // profile's streams for this channel (and latch the refusal briefly in the session).
    if shim.switching_profiles() {
        return Response::json_status(503, &json!({"error": "profile switch in flight"}));
    }
    let lineup = entries(shim);
    let Some(entry) = lineup.iter().find(|e| e.grid_key() == channel) else {
        return Response::not_found();
    };
    plx_base::eventlog::log(&format!("livetv: tune channel={channel} vcn={}", entry.vcn));
    // Answer now: resolving the item's streams can take longer than the client's 25 s API
    // timeout, and a tune that arrives late reads as a failed tune. The playlist fetch and
    // probe run in the background ([`warm`]); a channel with no playable stream surfaces
    // there, at the playlist read, not here.
    let session = entry.session_id();
    let fork = Arc::clone(shim);
    let _ = std::thread::Builder::new()
        .name("livetv-warm".into())
        .spawn(move || {
            let _worker = fork.worker_guard();
            warm(fork, session, true)
        });
    Response::json(&container(json!({
        "MediaSubscription": [{
            "id": 1, "type": 4,
            "MediaGrabOperation": [{
                "status": "inprogress",
                "Metadata": {
                    "key": format!("/livetv/sessions/{}", entry.session_id()),
                    "ratingKey": entry.vcn.clone(),
                    "type": "episode", "title": entry.name, "live": "1",
                },
            }],
        }]
    })))
}

/// Fetch the session's playlist and probe its first segment in the background, started by the
/// tune: walking the candidates plus a probe can take well over the client's 25 s decision
/// timeout, so the tune answers at once (membership only) and this fills the session state the
/// decision then reads. A stream that turns out to have none surfaces at the playlist read.
/// Clears a session's `warming` flag on drop — including while unwinding a panic out of
/// the walk. A panic used to leave `warming` latched true forever (the flag was cleared
/// only on the happy path), wedging the session until 8-session pressure evicted it.
struct WarmGuard {
    shim: Arc<Shim>,
    session: String,
}

impl Drop for WarmGuard {
    fn drop(&mut self) {
        let mut guard = self.shim.live_sessions().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = guard.map.get_mut(&self.session) {
            s.warming = false;
        }
    }
}

/// The `refreshing` twin of [`WarmGuard`], for the background live-refresh thread.
struct RefreshGuard {
    shim: Arc<Shim>,
    session: String,
}

impl Drop for RefreshGuard {
    fn drop(&mut self) {
        let mut guard = self.shim.live_sessions().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = guard.map.get_mut(&self.session) {
            s.refreshing = false;
        }
    }
}

fn warm(shim: Arc<Shim>, session: String, probe: bool) {
    {
        let mut guard = shim.live_sessions().lock().unwrap_or_else(|e| e.into_inner());
        let state = guard.entry(&session);
        if state.warming {
            return;
        }
        state.warming = true;
        state.failed = None;
    }
    let _running = WarmGuard { shim: Arc::clone(&shim), session: session.clone() };
    let already_fresh = {
        let guard = shim.live_sessions().lock().unwrap_or_else(|e| e.into_inner());
        guard
            .map
            .get(&session)
            .is_some_and(|s| s.at.is_some_and(|t| t.elapsed() < PLAYLIST_REUSE))
    };
    // The walk directly, not through `ensure_playlist`: that wrapper waits for a warming
    // session, and this thread is the warmer.
    let fetched = if already_fresh {
        WalkOutcome::Ready
    } else {
        ensure_playlist_walk(&shim, &session)
    };
    let fresh = matches!(fetched, WalkOutcome::Ready);
    if matches!(fetched, WalkOutcome::Refused) {
        let mut guard = shim.live_sessions().lock().unwrap_or_else(|e| e.into_inner());
        guard.entry(&session).failed = Some(Instant::now());
    }
    let probe_url = {
        let guard = shim.live_sessions().lock().unwrap_or_else(|e| e.into_inner());
        guard
            .map
            .get(&session)
            .and_then(|s| state_probe_url(s, &shim.origin(), &session))
    };
    if fresh && probe {
        if let Some(url) = &probe_url {
            if shim.probes().has_prober() {
                let _ = shim.probes().probe(url);
            }
        }
    }
    // `warming` clears when `_running` drops at the end of this fn (see `WarmGuard`).
    plx_base::eventlog::log(&format!(
        "livetv: warm session={session} playlist={} probe={}",
        if fresh { "ok" } else { "failed" },
        match (probe, &probe_url) {
            (true, Some(_)) => "attempted",
            (true, None) => "no segment",
            (false, _) => "skipped",
        }
    ));
}

/// `GET /livetv/sessions/{sid}/{playback}/index.m3u8`: the session's playlist, rewritten so its
/// segments point back at this shim ([`segment`]).
pub(crate) fn playlist(shim: &Arc<Shim>, session: &str) -> Response {
    // Stale-while-revalidate once a playlist exists, at both refresh levels. A live window
    // slides one segment per target duration, so the cached copy is re-read on the player's
    // own poll cadence — but never on the poll itself: a signed manifest can take seconds to
    // answer, and the old order (refresh first, serve after) made every poll wait for it,
    // stalling the demuxer mid-playback while a servable copy sat in memory. (Measured with
    // the delay-dial origin in `tests`: a 1.5 s origin answer held the poll for 1.52 s.) The
    // cached copy answers at once; the one-file live re-read runs in the background, deduped
    // by `refreshing`, and the 30-second candidate walk behind it (without re-probing: the
    // probe's segment open would contend with the demuxer's own segment fetch) still
    // re-resolves the list when the source itself has moved.
    let cached = {
        let mut guard = shim.live_sessions().lock().unwrap_or_else(|e| e.into_inner());
        guard.map.get_mut(session).and_then(|s| {
            (!s.playlist.is_empty()).then(|| {
                let refresh = s.live
                    && s.at.is_none_or(|t| t.elapsed() >= LIVE_PLAYLIST_REUSE)
                    && !s.refreshing;
                if refresh {
                    s.refreshing = true;
                }
                (
                    s.playlist.clone(),
                    s.at.is_some_and(|t| t.elapsed() < PLAYLIST_REUSE),
                    s.warming,
                    s.failed.is_some_and(|t| t.elapsed() < FAILED_REUSE),
                    refresh,
                )
            })
        })
    };
    if let Some((text, fresh, warming, failed, refresh)) = cached {
        if refresh {
            let fork = Arc::clone(shim);
            let owned = session.to_owned();
            let spawned = std::thread::Builder::new()
                .name("livetv-live-refresh".into())
                .spawn(move || {
                    let _worker = fork.worker_guard();
                    let _running = RefreshGuard { shim: Arc::clone(&fork), session: owned.clone() };
                    refresh_live(&fork, &owned);
                    // `refreshing` clears when `_running` drops (see `RefreshGuard`).
                });
            if spawned.is_err() {
                let mut guard = shim.live_sessions().lock().unwrap_or_else(|e| e.into_inner());
                if let Some(s) = guard.map.get_mut(session) {
                    s.refreshing = false;
                }
            }
        }
        if !fresh && !warming && !failed {
            let fork = Arc::clone(shim);
            let owned = session.to_owned();
            let _ = std::thread::Builder::new()
                .name("livetv-refresh".into())
                .spawn(move || {
                    let _worker = fork.worker_guard();
                    warm(fork, owned, false)
                });
        }
        return Response::bytes(200, "application/vnd.apple.mpegurl", text.into_bytes());
    }
    // No cached copy: there is nothing to serve stale, so this first read keeps the old
    // synchronous order — one live re-read when the session already knows its base URL, then
    // the bounded candidate walk.
    refresh_live(shim, session);
    if ensure_playlist(shim, session).is_none() {
        plx_base::eventlog::log(&format!("livetv: playlist session={session} unavailable"));
        return Response::not_found();
    }
    let guard = shim.live_sessions().lock().unwrap_or_else(|e| e.into_inner());
    let Some(state) = guard.map.get(session) else { return Response::not_found() };
    Response::bytes(200, "application/vnd.apple.mpegurl", state.playlist.clone().into_bytes())
}

/// `GET /livetv/seg/{sid}/{seq}.ts` (or `.m4s` for CMAF): one segment of the live stream,
/// proxied with the headers its host asked for through the same `CurlSource` transport the
/// shim's `proxyHeaders` parts use. Range requests from the demuxer are forwarded.
pub(crate) fn segment(shim: &Arc<Shim>, req: &Request, session: &str, file: &str) -> Response {
    let (seq, mime, fmp4) = if let Some(seq) = file.strip_suffix(".ts").and_then(|s| s.parse::<u64>().ok()) {
        (seq, "video/mp2t", false)
    } else if let Some(seq) = file.strip_suffix(".m4s").and_then(|s| s.parse::<u64>().ok()) {
        (seq, "video/mp4", true)
    } else {
        return Response::not_found();
    };
    let (url, headers, key, fmp4_state) = {
        let guard = shim.live_sessions().lock().unwrap_or_else(|e| e.into_inner());
        let Some(state) = guard.map.get(session) else { return Response::not_found() };
        let Some(url) = state.segments.get(&seq).cloned() else { return Response::not_found() };
        (
            url.clone(),
            state.base.as_deref().map_or_else(Vec::new, |base| pinned_headers(&url, base, &state.headers)),
            state.segment_keys.get(&seq).cloned(),
            state.segment_maps.contains_key(&seq),
        )
    };
    let range = req.headers.get("range");
    let range_from = range.and_then(|r| crate::shim_pms::range_start(r)).unwrap_or(0);
    let range_end = range.and_then(|r| crate::shim_pms::range_end(r));
    let is_fmp4 = fmp4 || fmp4_state;
    // Plaintext answers from the same session cache as encrypted segments (prefetched on
    // refresh, filled here on a miss): the demuxer-facing open then costs memory, not an
    // origin handshake + transfer per segment. At 2s segments and ~1s origin latency the
    // uncached proxy path's fetch rate barely matched playback and froze on jitter
    // (device log). A miss fetches the whole segment once — a few MB, bounded by the cache
    // cap below — instead of streaming it uncached on every read.
    if let Some(plain) = cached_plain(shim, session, seq) {
        return ranged_media((*plain).clone(), mime, range_from, range_end);
    }
    let Some(plain) = load_segment_plain(shim, session, seq, &url, &headers, key.as_ref(), is_fmp4) else {
        let keyed = key.is_some();
        plx_base::eventlog::log(&format!(
            "livetv: segment session={session} seq={seq} host={} fetch/decrypt failed keyed={keyed}",
            host_of(&url)
        ));
        return Response::bytes(502, "text/plain", b"segment fetch failed".to_vec());
    };
    ranged_media((*plain).clone(), mime, range_from, range_end)
}

/// Fetch one segment once and return its plaintext (decrypting whole-segment AES-128 or
/// SAMPLE-AES when the playlist named a key), cached on the session.
fn load_segment_plain(
    shim: &Arc<Shim>,
    session: &str,
    seq: u64,
    url: &str,
    headers: &[String],
    key: Option<&SegmentKey>,
    fmp4: bool,
) -> Option<Arc<Vec<u8>>> {
    if let Some(plain) = cached_plain(shim, session, seq) {
        return Some(plain);
    }
    let cipher = fetch_bytes(url, headers, 20_000)?;
    let plain = match key {
        Some(key) => {
            let key_bytes = key_bytes(shim, session, &key.uri, headers)?;
            match key.method {
                KeyMethod::Aes128 => decrypt_aes128(&key_bytes, &key.iv, &cipher)?,
                KeyMethod::SampleAes if fmp4 => {
                    plx_base::eventlog::log(&format!(
                        "livetv: segment session={session} seq={seq} SAMPLE-AES fMP4 refused"
                    ));
                    return None;
                }
                KeyMethod::SampleAes => sample_aes::decrypt_ts(&key_bytes, &key.iv, &cipher)?,
            }
        }
        None => cipher,
    };
    let plain = Arc::new(plain);
    insert_plain(shim, session, seq, Arc::clone(&plain));
    Some(plain)
}

/// `GET /livetv/map/{sid}/{id}.mp4`: one CMAF/fMP4 initialization segment, cached per session.
pub(crate) fn map_segment(shim: &Arc<Shim>, req: &Request, session: &str, file: &str) -> Response {
    let Some(id) = file.strip_suffix(".mp4") else { return Response::not_found() };
    let (url, headers) = {
        let guard = shim.live_sessions().lock().unwrap_or_else(|e| e.into_inner());
        let Some(state) = guard.map.get(session) else { return Response::not_found() };
        let Some(url) = state.maps.get(id).cloned() else { return Response::not_found() };
        (
            url.clone(),
            state.base.as_deref().map_or_else(Vec::new, |base| pinned_headers(&url, base, &state.headers)),
        )
    };
    let range = req.headers.get("range");
    let range_from = range.and_then(|r| crate::shim_pms::range_start(r)).unwrap_or(0);
    let range_end = range.and_then(|r| crate::shim_pms::range_end(r));
    if let Some(map) = cached_map(shim, session, id) {
        return ranged_media((*map).clone(), "video/mp4", range_from, range_end);
    }
    let Some(bytes) = fetch_bytes(&url, &headers, 20_000) else {
        plx_base::eventlog::log(&format!(
            "livetv: map session={session} host={} fetch failed",
            host_of(&url)
        ));
        return Response::bytes(502, "text/plain", b"map fetch failed".to_vec());
    };
    let map = Arc::new(bytes);
    insert_map(shim, session, id, Arc::clone(&map));
    ranged_media((*map).clone(), "video/mp4", range_from, range_end)
}

/// `GET /livetv/probe/{sid}/{seq}.mp4`: a CMAF init segment followed by its media segment, as
/// one probe-only file. The real playlist keeps them separate (the demuxer prepends the map);
/// this route lets the decision's MP4 probe open a single URL.
pub(crate) fn probe_segment(shim: &Arc<Shim>, req: &Request, session: &str, file: &str) -> Response {
    let Some(seq) = file.strip_suffix(".mp4").and_then(|s| s.parse::<u64>().ok()) else {
        return Response::not_found();
    };
    let (map_id, map_url, seg_url, headers, key) = {
        let guard = shim.live_sessions().lock().unwrap_or_else(|e| e.into_inner());
        let Some(state) = guard.map.get(session) else { return Response::not_found() };
        let Some(seg_url) = state.segments.get(&seq).cloned() else { return Response::not_found() };
        let Some(map_id) = state.segment_maps.get(&seq).cloned() else { return Response::not_found() };
        let Some(map_url) = state.maps.get(&map_id).cloned() else { return Response::not_found() };
        (
            map_id,
            map_url.clone(),
            seg_url.clone(),
            state.base.as_deref().map_or_else(Vec::new, |base| pinned_headers(&seg_url, base, &state.headers)),
            state.segment_keys.get(&seq).cloned(),
        )
    };
    let Some(init) = cached_map(shim, session, &map_id).or_else(|| {
        let bytes = fetch_bytes(&map_url, &headers, 20_000)?;
        let map = Arc::new(bytes);
        insert_map(shim, session, &map_id, Arc::clone(&map));
        Some(map)
    }) else {
        return Response::bytes(502, "text/plain", b"map fetch failed".to_vec());
    };
    let Some(plain) = load_segment_plain(shim, session, seq, &seg_url, &headers, key.as_ref(), true)
    else {
        return Response::bytes(502, "text/plain", b"segment fetch failed".to_vec());
    };
    let mut joined = Vec::with_capacity(init.len() + plain.len());
    joined.extend_from_slice(&init);
    joined.extend_from_slice(&plain);
    let range = req.headers.get("range");
    let range_from = range.and_then(|r| crate::shim_pms::range_start(r)).unwrap_or(0);
    let range_end = range.and_then(|r| crate::shim_pms::range_end(r));
    ranged_media(joined, "video/mp4", range_from, range_end)
}

/// A segment's cached bytes, when this session already fetched (or prefetched) it.
fn cached_plain(shim: &Arc<Shim>, session: &str, seq: u64) -> Option<Arc<Vec<u8>>> {
    let guard = shim.live_sessions().lock().unwrap_or_else(|e| e.into_inner());
    guard.map.get(session).and_then(|s| s.plain.get(&seq).cloned())
}

fn cached_map(shim: &Arc<Shim>, session: &str, id: &str) -> Option<Arc<Vec<u8>>> {
    let guard = shim.live_sessions().lock().unwrap_or_else(|e| e.into_inner());
    guard.map.get(session).and_then(|s| s.map_bytes.get(id).cloned())
}

fn insert_map(shim: &Arc<Shim>, session: &str, id: &str, map: Arc<Vec<u8>>) {
    let mut guard = shim.live_sessions().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(state) = guard.map.get_mut(session) {
        state.map_bytes.insert(id.to_owned(), map);
    }
}

/// Cache one segment's bytes on its session, keeping only the newest
/// [`PLAINTEXT_CACHE_SEGMENTS`].
fn insert_plain(shim: &Arc<Shim>, session: &str, seq: u64, plain: Arc<Vec<u8>>) {
    let mut guard = shim.live_sessions().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(state) = guard.map.get_mut(session) {
        state.plain.insert(seq, plain);
        // Evict oldest-first until both caps hold (see the constants): the count cap keeps
        // a prefetched segment alive until the demuxer consumes it, the byte cap bounds
        // the RAM large segments can crowd.
        let mut bytes: usize = state.plain.values().map(|v| v.len()).sum();
        while state.plain.len() > PLAINTEXT_CACHE_SEGMENTS || bytes > PLAIN_CACHE_BYTES {
            let Some(oldest) = state.plain.keys().next().copied() else { break };
            if let Some(evicted) = state.plain.remove(&oldest) {
                bytes -= evicted.len();
            }
        }
    }
}

/// Hand this session's newest not-yet-cached segments to background prefetches (see
/// `LiveSession::prefetching`). Called when a refresh lands new segments: each target is
/// marked under the lock first (so concurrent refreshes never double-fetch), then fetched
/// on its own guarded thread in parallel with the others — the origin latency is paid off
/// the demuxer's critical path, behind the cushion, instead of inside its next segment
/// open. At 2s segments the uncached path's fetch rate (~1.9s per open) barely matched
/// playback and froze on jitter; prefetched opens cost memory only.
fn spawn_prefetch(shim: &Arc<Shim>, session: &str) {
    let targets: Vec<u64> = {
        let mut guard = shim.live_sessions().lock().unwrap_or_else(|e| e.into_inner());
        let Some(state) = guard.map.get_mut(session) else { return };
        // Newest first: the demuxer consumes in ascending order from its cushion, so the
        // edge segments have the longest deadline — fetching those first lets the prefetch
        // wavefront (from the edge) and the demuxer wavefront (from the cushion) meet
        // mid-window, after which every read hits. Targeting the demuxer's immediate next
        // segment instead races the demuxer itself for it and loses (measured in the sim:
        // 97% misses vs ~50% here).
        let mut picked = Vec::new();
        for seq in state.segments.keys().rev() {
            if picked.len() >= PREFETCH_BATCH {
                break;
            }
            if !state.plain.contains_key(seq) && !state.prefetching.contains(seq) {
                state.prefetching.insert(*seq);
                picked.push(*seq);
            }
        }
        picked
    };
    for seq in targets {
        let fork = Arc::clone(shim);
        let owned = session.to_owned();
        let spawned = std::thread::Builder::new()
            .name("livetv-prefetch".into())
            .spawn(move || {
                let _worker = fork.worker_guard();
                prefetch_segment(&fork, &owned, seq);
            });
        if spawned.is_err() {
            let mut guard = shim.live_sessions().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(state) = guard.map.get_mut(session) {
                state.prefetching.remove(&seq);
            }
        }
    }
}

/// Fetch one segment (decrypting when the session carries its key) into the session cache.
/// Failures stay silent and keep the prefetch mark: the demuxer's own read is the fallback,
/// and a dead segment URL must not be re-fetched on every refresh.
fn prefetch_segment(shim: &Arc<Shim>, session: &str, seq: u64) {
    let (url, headers, key, fmp4) = {
        let guard = shim.live_sessions().lock().unwrap_or_else(|e| e.into_inner());
        let Some(state) = guard.map.get(session) else { return };
        let Some(url) = state.segments.get(&seq).cloned() else { return };
        (
            url.clone(),
            state.base.as_deref().map_or_else(Vec::new, |base| pinned_headers(&url, base, &state.headers)),
            state.segment_keys.get(&seq).cloned(),
            state.segment_maps.contains_key(&seq),
        )
    };
    let _ = load_segment_plain(shim, session, seq, &url, &headers, key.as_ref(), fmp4);
}

/// One key URL's bytes, fetched once per session. A key is 16 bytes; anything else is refused
/// rather than used as a truncated/padded key.
fn key_bytes(shim: &Arc<Shim>, session: &str, uri: &str, headers: &[String]) -> Option<Vec<u8>> {
    let (cached, base) = {
        let guard = shim.live_sessions().lock().unwrap_or_else(|e| e.into_inner());
        guard
            .map
            .get(session)
            .map_or((None, None), |s| (s.keys.get(uri).cloned(), s.base.clone()))
    };
    if let Some(key) = cached {
        return Some(key);
    }
    // The key URI is playlist-named: candidate headers ride only to the candidate origin.
    let headers = base.as_deref().map_or_else(Vec::new, |b| pinned_headers(uri, b, headers));
    let key = fetch_bytes(uri, &headers, 10_000)?;
    if key.len() != 16 {
        return None;
    }
    let mut guard = shim.live_sessions().lock().unwrap_or_else(|e| e.into_inner());
    guard
        .entry(session)
        .keys
        .insert(uri.to_owned(), key.clone());
    Some(key)
}

fn fetch_bytes(url: &str, headers: &[String], budget_ms: u64) -> Option<Vec<u8>> {
    plx_stremio::addon_http::request_raw(
        url,
        "GET",
        headers,
        None,
        plx_stremio::addon_http::within_ms(budget_ms),
    )
    .ok()
}

/// AES-128-CBC with PKCS#7 stripping, the shape RFC 8216 §4.3.2.4 defines for `METHOD=AES-128`.
fn decrypt_aes128(key: &[u8], iv: &[u8; 16], cipher: &[u8]) -> Option<Vec<u8>> {
    if key.len() != 16 || cipher.is_empty() || cipher.len() % 16 != 0 {
        return None;
    }
    let key: [u8; 16] = key.try_into().ok()?;
    let mut buf = cipher.to_vec();
    let n = CbcDecryptor::<Aes128>::new((&key).into(), iv.into())
        .decrypt_padded_mut::<Pkcs7>(&mut buf)
        .ok()?
        .len();
    buf.truncate(n);
    Some(buf)
}

/// A proxied media object with the request's byte range applied. Whole reads (the common case)
/// are a plain 200.
fn ranged_media(plain: Vec<u8>, mime: &'static str, range_from: i64, range_end: Option<i64>) -> Response {
    if range_from <= 0 && range_end.is_none() {
        return Response::bytes(200, mime, plain);
    }
    let total = plain.len();
    let start = usize::try_from(range_from.max(0)).unwrap_or(0).min(total);
    let last = range_end
        .and_then(|e| usize::try_from(e).ok())
        .unwrap_or(total.saturating_sub(1))
        .min(total.saturating_sub(1));
    if total == 0 || last < start {
        return Response::bytes(416, "text/plain", Vec::new());
    }
    let body = plain[start..=last].to_vec();
    let mut response = Response::bytes(206, mime, body);
    response.headers.push((
        "Content-Range".into(),
        format!("bytes {start}-{last}/{total}"),
    ));
    response.headers.push(("Accept-Ranges".into(), "bytes".into()));
    response
}

#[cfg(test)]
fn ranged_ts(plain: Vec<u8>, range_from: i64, range_end: Option<i64>) -> Response {
    ranged_media(plain, "video/mp2t", range_from, range_end)
}

/// The segment URL the warm/decision probe should open: for CMAF/fMP4 it is the combined
/// init+segment probe route, otherwise the normal proxied TS segment.
fn state_probe_url(state: &LiveSession, origin: &str, session: &str) -> Option<String> {
    let seq = *state.segments.keys().next_back()?;
    if state.segment_maps.contains_key(&seq) {
        Some(format!("{origin}/livetv/probe/{session}/{seq}.mp4"))
    } else {
        Some(format!("{origin}/livetv/seg/{session}/{seq}.ts"))
    }
}

/// The universal decision for a live session, in its two shapes:
///
/// - the conversion ask (`directPlay=0`, the route asking the transcoder for this session):
///   refused at once in the shape every undecodable library stream gets. There is no encoder
///   behind an addon stream, and the refusal is what lets Auto mode fall back to reading the
///   session's own playlist as recorded.
/// - the direct-play ask (`directPlay=1`): the playlist under the session's own key, which
///   `plx_plex::plex::livetv::live_part_of` requires, with the codecs the tune's background
///   warm ([`warm`]) probed from the first segment. The ask waits briefly for that warm; it
///   never fetches on demand, because the client's 25 s timeout is shorter than a candidate
///   walk plus a probe. No probe result yet answers undescribed, and the route's conversion
///   refusal above then reads the playlist as recorded.
pub(crate) fn live_decision(shim: &Arc<Shim>, req: &Request) -> Option<Response> {
    let session = req.q("path")?.trim_end_matches('/').strip_prefix("/livetv/sessions/")?;
    if session.is_empty() || session.contains('/') {
        return None;
    }
    if req.q("directPlay") == Some("0") {
        plx_base::eventlog::log(&format!(
            "livetv: conversion refused session={session} (no encoder behind an addon stream)"
        ));
        return Some(Response::json(&container(json!({
            "generalDecisionCode": 2000,
            "generalDecisionText": "Direct play is not available.",
            "transcodeDecisionCode": 4005,
            "transcodeDecisionText": "Live TV from addons cannot be converted.",
            "mdeDecisionCode": 2000,
            "Metadata": [],
        }))));
    }
    let playback = req.q("session").filter(|s| !s.is_empty())?;
    let lineup = entries(shim);
    let known = lineup.iter().any(|e| e.session_id() == session);
    plx_base::eventlog::log(&format!(
        "livetv: decision request session={session} playback={playback} lineup={} known={known}",
        lineup.len()
    ));
    if !known {
        return None;
    }
    // Brief wait for the tune's warm: the playlist fetch is the slow half, the probe follows
    // it. Both bounds keep this ask inside the client's API timeout with room to spare.
    let warm_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (fresh, warming) = {
            let guard = shim.live_sessions().lock().unwrap_or_else(|e| e.into_inner());
            match guard.map.get(session) {
                Some(s) => (
                    s.at.is_some_and(|t| t.elapsed() < PLAYLIST_REUSE),
                    s.warming,
                ),
                None => (false, false),
            }
        };
        if fresh || !warming || Instant::now() >= warm_deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let probe_url = {
        let guard = shim.live_sessions().lock().unwrap_or_else(|e| e.into_inner());
        guard
            .map
            .get(session)
            // The newest retained segment, not the oldest: a live window slides, and the seat of
            // the window a few minutes ago is often expired at the host, so probing it answers
            // "not a recognised container" about a segment nobody would serve and makes a
            // playable channel's decision look codec-less.
            .and_then(|s| state_probe_url(s, &shim.origin(), session))
    };
    let mut probed = probe_url.as_deref().and_then(|url| shim.probes().cached(url));
    if probed.is_none() && shim.probes().has_prober() {
        let probe_deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < probe_deadline {
            std::thread::sleep(Duration::from_millis(200));
            probed = probe_url.as_deref().and_then(|url| shim.probes().cached(url));
            if probed.is_some() {
                break;
            }
        }
    }
    let facts = match &probed {
        Some(Ok(info)) => {
            let video = info.video.as_ref();
            let audio = info.audio.first();
            let facts = json!({
                "videoCodec": video.map(|v| v.codec.clone()).unwrap_or_default(),
                "audioCodec": audio.map(|a| a.codec.clone()).unwrap_or_default(),
                "width": video.map(|v| v.width).unwrap_or(0),
                "height": video.map(|v| v.height).unwrap_or(0),
                "audioChannels": audio.map(|a| a.channels).unwrap_or(0),
            });
            plx_base::eventlog::log(&format!(
                "livetv: decision session={session} probe ok vcodec={} acodec={} {}x{} {}ch",
                facts["videoCodec"].as_str().unwrap_or(""),
                facts["audioCodec"].as_str().unwrap_or(""),
                facts["width"], facts["height"], facts["audioChannels"],
            ));
            Some(facts)
        }
        other => {
            plx_base::eventlog::log(&format!(
                "livetv: decision session={session} probe {}",
                match other {
                    None => "has no result yet".to_owned(),
                    Some(Err(e)) => format!("failed: {e}"),
                    Some(Ok(_)) => "ok".to_owned(),
                }
            ));
            None
        }
    };
    let mut media = serde_json::Map::new();
    if let Some(facts) = facts {
        for (k, v) in facts.as_object().into_iter().flatten() {
            let empty = v.as_str().is_some_and(str::is_empty) || v.as_i64() == Some(0);
            if !empty {
                media.insert(k.clone(), v.clone());
            }
        }
    }
    media.insert(
        "Part".into(),
        json!([{
            "key": format!("/livetv/sessions/{session}/{playback}/index.m3u8"),
            "decision": "directplay",
        }]),
    );
    Some(Response::json(&container(json!({ "Metadata": [{ "Media": [media] }] }))))
}

impl Shim {
    /// The Live TV routes this shim owns, or `None` for a path that is not one.
    pub(crate) fn livetv_route(self: &Arc<Self>, req: &Request, segs: &[&str]) -> Option<Response> {
        match (req.method.as_str(), segs) {
            (_, ["media", "providers"]) => Some(providers()),
            (_, ["livetv", "dvrs"]) => Some(dvrs()),
            ("POST", ["livetv", "dvrs", _, "channels", channel, "tune"]) => {
                Some(tune(self, channel))
            }
            (_, ["livetv", "sessions", session, _, "index.m3u8"]) => Some(playlist(self, session)),
            (_, ["livetv", "seg", session, file]) => Some(segment(self, req, session, file)),
            (_, ["livetv", "map", session, file]) => Some(map_segment(self, req, session, file)),
            (_, ["livetv", "probe", session, file]) => Some(probe_segment(self, req, session, file)),
            (_, [epg, "lineups", "dvr", "channels"]) if *epg == PROVIDER => Some(channels(self)),
            (_, [epg, "grid"]) if *epg == PROVIDER => Some(grid(self, req)),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::time::Duration;

    use plx_stremio::model::{Meta, MetaPreview, Stream, Subtitle};

    use super::*;
    use crate::shim_backend::CatalogInfo;
    use crate::shim_core::Config;

    /// A controllable local HLS origin for the buffering regressions: a live sliding-window
    /// playlist whose playlist and segment answers can be delayed on a dial, so a stall that
    /// takes minutes to surface against a real CDN (a signed manifest answering in seconds
    /// once in a while) is forced on every request here.
    struct DelayOrigin {
        port: u16,
        playlist_delay_ms: Arc<std::sync::atomic::AtomicU64>,
        segment_delay_ms: Arc<std::sync::atomic::AtomicU64>,
        playlist_hits: Arc<std::sync::atomic::AtomicU64>,
        segment_hits: Arc<std::sync::atomic::AtomicU64>,
        /// The newest published media sequence: the playlist is the sliding window ending
        /// here, so a test can publish one segment per tick like a real encoder.
        published: Arc<std::sync::atomic::AtomicU64>,
        with_key: Arc<std::sync::atomic::AtomicBool>,
    }

    impl DelayOrigin {
        fn start(segment_body: Vec<u8>, key: [u8; 16]) -> DelayOrigin {
            use std::io::{Read, Write};
            use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind the test origin");
            let port = listener.local_addr().expect("origin address").port();
            let playlist_delay_ms = Arc::new(AtomicU64::new(0));
            let segment_delay_ms = Arc::new(AtomicU64::new(0));
            let playlist_hits = Arc::new(AtomicU64::new(0));
            let segment_hits = Arc::new(AtomicU64::new(0));
            let body = Arc::new(segment_body);
            let published = Arc::new(AtomicU64::new(109));
            let with_key = Arc::new(std::sync::atomic::AtomicBool::new(true));
            let pd = Arc::clone(&playlist_delay_ms);
            let sd = Arc::clone(&segment_delay_ms);
            let ph = Arc::clone(&playlist_hits);
            let sh = Arc::clone(&segment_hits);
            let pubd = Arc::clone(&published);
            let wk = Arc::clone(&with_key);
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { continue };
                    let pd = Arc::clone(&pd);
                    let sd = Arc::clone(&sd);
                    let ph = Arc::clone(&ph);
                    let sh = Arc::clone(&sh);
                    let pubd = Arc::clone(&pubd);
                    let wk = Arc::clone(&wk);
                    let body = Arc::clone(&body);
                    std::thread::spawn(move || {
                        let mut buf = [0u8; 4096];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let path = req.split_whitespace().nth(1).unwrap_or("");
                        let (delay, hits) = if path == "/index.m3u8" {
                            (pd.load(AtomicOrdering::SeqCst), &ph)
                        } else if path.starts_with("/seg") {
                            (sd.load(AtomicOrdering::SeqCst), &sh)
                        } else {
                            (0, &ph)
                        };
                        if path == "/index.m3u8" || path.starts_with("/seg") {
                            hits.fetch_add(1, AtomicOrdering::SeqCst);
                        }
                        if delay > 0 {
                            std::thread::sleep(Duration::from_millis(delay));
                        }
                        let (status, payload): (&str, Vec<u8>) = if path == "/index.m3u8" {
                            (
                                "200 OK",
                                Self::playlist_body_at(
                                    pubd.load(AtomicOrdering::SeqCst),
                                    wk.load(AtomicOrdering::SeqCst),
                                )
                                .into_bytes(),
                            )
                        } else if path == "/key.bin" {
                            ("200 OK", key.to_vec())
                        } else if path.starts_with("/seg") {
                            ("200 OK", (*body).clone())
                        } else {
                            ("404 Not Found", Vec::new())
                        };
                        let head = format!(
                            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            payload.len()
                        );
                        let _ = stream.write_all(head.as_bytes());
                        let _ = stream.write_all(&payload);
                    });
                }
            });
            DelayOrigin {
                port,
                playlist_delay_ms,
                segment_delay_ms,
                playlist_hits,
                segment_hits,
                published,
                with_key,
            }
        }

        /// The sliding window ending at `published` (ten segments), with or without the
        /// AES-128 key tag.
        fn playlist_body_at(published: u64, with_key: bool) -> String {
            let first = published.saturating_sub(9);
            let mut body = format!(
                "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:{first}\n"
            );
            if with_key {
                body.push_str("#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n");
            }
            for seq in first..=published {
                body.push_str(&format!("#EXTINF:2.000,\nseg{seq}.ts\n"));
            }
            body
        }

        fn url(&self, path: &str) -> String {
            format!("http://127.0.0.1:{}/{path}", self.port)
        }
    }

    /// A live session as a finished tune leaves it: the window resolved, a cached playlist the
    /// poll can serve, and the fetch stamp backdated past the live re-read interval.
    fn seeded_session(shim: &Arc<Shim>, origin: &DelayOrigin, encrypted: bool) {
        let mut s = LiveSession::default();
        s.live = true;
        s.base = Some(origin.url("index.m3u8"));
        s.playlist =
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.000,\n/livetv/seg/testsession/100.ts\n"
                .to_owned();
        s.at = Some(Instant::now() - Duration::from_secs(2));
        for seq in 100..=102u64 {
            s.segments.insert(seq, origin.url(&format!("seg{seq}.ts")));
            if encrypted {
                let mut iv = [0u8; 16];
                iv[8..].copy_from_slice(&seq.to_be_bytes());
                s.segment_keys.insert(
                    seq,
                    SegmentKey {
                        uri: origin.url("key.bin"),
                        iv,
                        method: KeyMethod::Aes128,
                    },
                );
            }
        }
        let mut guard = shim.live_sessions().lock().unwrap_or_else(|e| e.into_inner());
        guard.map.insert("testsession".to_owned(), s);
    }

    fn encrypt_for_test(key: &[u8; 16], iv: &[u8; 16], plain: &[u8]) -> Vec<u8> {
        use cbc::cipher::{block_padding::Pkcs7, BlockEncryptMut, KeyIvInit};

        let mut buf = plain.to_vec();
        buf.resize(plain.len() + 16, 0);
        let n = cbc::Encryptor::<Aes128>::new(key.into(), iv.into())
            .encrypt_padded_mut::<Pkcs7>(&mut buf, plain.len())
            .expect("encrypt the test segment")
            .len();
        buf.truncate(n);
        buf
    }

    /// The mid-playback buffering report: the player's playlist poll must never wait on the
    /// origin. With the cached copy stale (as every poll finds it, the window having slid) and
    /// the origin answering in 1.5 s, the poll serves the cache at once and the re-read lands
    /// in the background.
    #[test]
    fn a_live_poll_serves_the_cached_playlist_without_waiting_for_the_refresh() {
        use std::sync::atomic::Ordering as AtomicOrdering;

        let origin = DelayOrigin::start(vec![0x47; 4096], [7u8; 16]);
        origin.playlist_delay_ms.store(1_500, AtomicOrdering::SeqCst);
        let shim = Arc::new(Shim::new(Arc::new(LiveAddon), Config::default()));
        seeded_session(&shim, &origin, false);

        let started = Instant::now();
        let answer = playlist(&shim, "testsession");
        let elapsed = started.elapsed();
        assert_eq!(answer.status, 200);
        assert!(
            elapsed < Duration::from_millis(750),
            "the poll waited {elapsed:?} for the origin refresh instead of serving the cached copy"
        );

        // The refresh still happens, behind the answer.
        let deadline = Instant::now() + Duration::from_secs(10);
        let refreshed = loop {
            let fresh = {
                let guard = shim.live_sessions().lock().unwrap_or_else(|e| e.into_inner());
                guard.map["testsession"]
                    .at
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(1))
            };
            if fresh || Instant::now() >= deadline {
                break fresh;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        assert!(
            origin.playlist_hits.load(AtomicOrdering::SeqCst) >= 1,
            "no background refresh ran"
        );
        assert!(refreshed, "the background refresh never landed");
    }

    /// An encrypted segment is fetched whole and decrypted per read today, so the demuxer's
    /// repeat reads of one segment (chunked ranges, a re-request after a stall) each pay the
    /// origin latency and the decrypt again. The plaintext is cached per session instead.
    #[test]
    fn a_repeated_encrypted_segment_read_is_served_from_the_decrypted_cache() {
        use std::sync::atomic::Ordering as AtomicOrdering;

        let key = [9u8; 16];
        let plain: Vec<u8> = (0..8192u32)
            .map(|i| if i % 188 == 0 { 0x47 } else { (i % 251) as u8 })
            .collect();
        let mut iv100 = [0u8; 16];
        iv100[8..].copy_from_slice(&100u64.to_be_bytes());
        let cipher = encrypt_for_test(&key, &iv100, &plain);
        let origin = DelayOrigin::start(cipher, key);
        origin.segment_delay_ms.store(600, AtomicOrdering::SeqCst);
        let shim = Arc::new(Shim::new(Arc::new(LiveAddon), Config::default()));
        seeded_session(&shim, &origin, true);

        let req = request("GET", "/livetv/seg/testsession/100.ts", &[]);
        let first = segment(&shim, &req, "testsession", "100.ts");
        assert_eq!(first.status, 200);
        assert_eq!(first.body, plain);
        let second = segment(&shim, &req, "testsession", "100.ts");
        assert_eq!(second.status, 200);
        assert_eq!(second.body, plain);
        assert_eq!(
            origin.segment_hits.load(AtomicOrdering::SeqCst),
            1,
            "the repeat read re-fetched the ciphertext instead of serving the decrypted cache"
        );
    }

    /// a refresh hands the newest segments to background prefetches, so the
    /// demuxer's opens answer from the session cache instead of paying origin latency
    /// (with its ~1s handshake) per segment — at 2s segments that uncached rate froze
    /// playback on the device log. A segment outside the prefetched batch still fills the
    /// cache on its first read and answers repeats from it.
    #[test]
    fn a_prefetched_segment_answers_without_paying_origin_latency() {
        use std::sync::atomic::Ordering as AtomicOrdering;

        let body = vec![0x47u8; 4096];
        let origin = DelayOrigin::start(body.clone(), [7u8; 16]);
        origin.segment_delay_ms.store(800, AtomicOrdering::SeqCst);
        let shim = Arc::new(Shim::new(Arc::new(LiveAddon), Config::default()));
        seeded_session(&shim, &origin, false);
        spawn_prefetch(&shim, "testsession");

        // The prefetch lands all three seeded segments despite the origin delay.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let done = {
                let guard = shim.live_sessions().lock().unwrap_or_else(|e| e.into_inner());
                guard.map["testsession"].plain.len() >= 3
            };
            if done || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(
            origin.segment_hits.load(AtomicOrdering::SeqCst),
            3,
            "prefetch fetched each seeded segment once"
        );
        let cached_hits = origin.segment_hits.load(AtomicOrdering::SeqCst);
        let req = request("GET", "/livetv/seg/testsession/102.ts", &[]);
        let answer = segment(&shim, &req, "testsession", "102.ts");
        assert_eq!(answer.status, 200);
        assert_eq!(answer.body, body);
        assert_eq!(
            origin.segment_hits.load(AtomicOrdering::SeqCst),
            cached_hits,
            "the read re-fetched instead of answering from the prefetched cache"
        );

        // A segment the batch did not cover fills the cache on its first read.
        {
            let mut guard = shim.live_sessions().lock().unwrap_or_else(|e| e.into_inner());
            guard
                .map
                .get_mut("testsession")
                .expect("session")
                .segments
                .insert(103, origin.url("seg103.ts"));
        }
        let req = request("GET", "/livetv/seg/testsession/103.ts", &[]);
        let first = segment(&shim, &req, "testsession", "103.ts");
        assert_eq!(first.status, 200);
        assert_eq!(first.body, body);
        let hits_after_miss = origin.segment_hits.load(AtomicOrdering::SeqCst);
        let second = segment(&shim, &req, "testsession", "103.ts");
        assert_eq!(second.body, body);
        assert_eq!(
            origin.segment_hits.load(AtomicOrdering::SeqCst),
            hits_after_miss,
            "the repeat read re-fetched instead of answering from the cache its miss filled"
        );
    }

    /// under playback pacing (the television decoder's backpressure holding
    /// the demuxer at cushion depth — the clocksink simulator cannot reproduce this, its
    /// discarded units let the demuxer race the edge), prefetch stays ahead of the
    /// consumer: the origin publishes one 2s segment per 200ms tick (10x compression),
    /// fetches take 300ms, and the consumer reads from 9 segments behind the edge (the
    /// 18s cushion). After warmup every read answers from cache — zero origin hits caused
    /// by demuxer reads — and each consumed segment is fetched exactly once overall.
    #[test]
    fn a_paced_consumer_never_pays_origin_latency_after_warmup() {
        use std::sync::atomic::Ordering as AtomicOrdering;

        let body = vec![0x47u8; 4096];
        let origin = DelayOrigin::start(body.clone(), [7u8; 16]);
        origin.with_key.store(false, AtomicOrdering::SeqCst);
        origin.segment_delay_ms.store(300, AtomicOrdering::SeqCst);
        let shim = Arc::new(Shim::new(Arc::new(LiveAddon), Config::default()));
        seeded_session(&shim, &origin, false);

        for tick in 0..24u64 {
            // The demuxer's poll finds the cached copy stale (2s of playback later) and
            // the background refresh lands the newest window + prefetches.
            {
                let mut guard = shim.live_sessions().lock().unwrap_or_else(|e| e.into_inner());
                guard.map.get_mut("testsession").expect("session").at =
                    Some(Instant::now() - Duration::from_secs(2));
            }
            refresh_live(&shim, "testsession");
            let seq = 100 + tick;
            let hits_before = origin.segment_hits.load(AtomicOrdering::SeqCst);
            let req = request("GET", &format!("/livetv/seg/testsession/{seq}.ts"), &[]);
            let answer = segment(&shim, &req, "testsession", &format!("{seq}.ts"));
            assert_eq!(answer.status, 200, "tick {tick} seq {seq}");
            assert_eq!(answer.body, body, "tick {tick} seq {seq}");
            // Warmup: the first batch covers the edge (newest first), so reads at ticks
            // 0..6 (behind the batch's wavefront) legitimately miss and fill the cache;
            // from tick 6 the consumer reaches prefetched ground and never goes back.
            if tick >= 6 {
                assert_eq!(
                    origin.segment_hits.load(AtomicOrdering::SeqCst),
                    hits_before,
                    "tick {tick}: the paced read at seq {seq} went to the origin instead \
                     of the prefetched cache"
                );
            }
            origin.published.fetch_add(1, AtomicOrdering::SeqCst);
            std::thread::sleep(Duration::from_millis(200));
        }
        std::thread::sleep(Duration::from_millis(500));
        let total = origin.segment_hits.load(AtomicOrdering::SeqCst);
        // Every published segment (100..=132, 33 of them) fetched at most once overall,
        // plus at most the two warmup races (a read landing while its prefetch was still
        // in flight). The steady-state per-read asserts above are the strict check; this
        // bound catches duplicate-fetch leaks the per-read check cannot see.
        assert!(
            total >= 24 && total <= 35,
            "origin segment hits {total} for 24 consumed segments"
        );
    }

    /// the segment cache evicts oldest-first past both caps — the count cap so
    /// a prefetched segment survives until the demuxer consumes it, the byte cap so large
    /// segments cannot crowd the television's RAM.
    #[test]
    fn the_segment_cache_evicts_oldest_past_its_caps() {
        let shim = Arc::new(Shim::new(Arc::new(LiveAddon), Config::default()));
        {
            let mut guard = shim.live_sessions().lock().unwrap_or_else(|e| e.into_inner());
            guard
                .map
                .insert("testsession".to_owned(), LiveSession::default());
        }
        for seq in 0..30u64 {
            insert_plain(&shim, "testsession", seq, Arc::new(vec![0x47u8; 64]));
        }
        {
            let guard = shim.live_sessions().lock().unwrap_or_else(|e| e.into_inner());
            let plain = &guard.map["testsession"].plain;
            assert_eq!(plain.len(), PLAINTEXT_CACHE_SEGMENTS);
            assert!(plain.contains_key(&29) && !plain.contains_key(&0));
        }
        for seq in 100..109u64 {
            insert_plain(
                &shim,
                "testsession",
                seq,
                Arc::new(vec![0x47u8; 8 * 1024 * 1024]),
            );
        }
        let guard = shim.live_sessions().lock().unwrap_or_else(|e| e.into_inner());
        let plain = &guard.map["testsession"].plain;
        let bytes: usize = plain.values().map(|v| v.len()).sum();
        assert!(bytes <= PLAIN_CACHE_BYTES, "cache bytes {bytes} over cap");
        assert!(plain.contains_key(&108) && !plain.contains_key(&100));
    }

    /// One `tv` addon catalog (two items) and one `sport` catalog (one item), all playing the
    /// same HLS stream. A sports addon's channels live under its own type, and the shim must see
    /// them without pretending the type is `tv`.
    struct LiveAddon;

    impl crate::shim_backend::Backend for LiveAddon {
        fn catalogs(&self) -> Vec<CatalogInfo> {
            vec![
                CatalogInfo {
                    key: "a/tv/live".into(),
                    title: "Live".into(),
                    type_: "tv".into(),
                    genres: vec![],
                },
                CatalogInfo {
                    key: "a/sport/live".into(),
                    title: "Sports".into(),
                    type_: "sport".into(),
                    genres: vec![],
                },
            ]
        }
        fn catalog_page(
            &self,
            key: &str,
            _: u32,
            _: Option<&str>,
        ) -> crate::shim_backend::Fetch<MetaPreview> {
            if key == "a/sport/live" {
                return crate::shim_backend::Fetch::ok(
                    vec![MetaPreview {
                        id: "sport-1".into(),
                        type_: "sport".into(),
                        name: "🏟 Sports One".into(),
                        ..Default::default()
                    }],
                    1,
                    1,
                );
            }
            crate::shim_backend::Fetch::ok(
                vec![
                    MetaPreview {
                        id: "evt-1".into(),
                        type_: "tv".into(),
                        name: "📺 Channel One".into(),
                        poster: Some("http://example/1.png".into()),
                        ..Default::default()
                    },
                    MetaPreview {
                        id: "evt-2".into(),
                        type_: "tv".into(),
                        name: "Channel Two".into(),
                        ..Default::default()
                    },
                ],
                1,
                1,
            )
        }
        fn search(&self, _: &str) -> Vec<(CatalogInfo, Vec<MetaPreview>)> {
            Vec::new()
        }
        fn meta(&self, _: &str, _: &str) -> crate::shim_backend::Fetch<Meta> {
            crate::shim_backend::Fetch::ok(Vec::new(), 0, 1)
        }
        fn streams(
            &self,
            _: &str,
            _: &str,
            _: Duration,
            on_batch: &mut dyn FnMut(&[Stream]),
        ) -> Vec<Stream> {
            let row = Stream {
                url: Some("https://cdn.example/live/index.m3u8".into()),
                ..Default::default()
            };
            on_batch(std::slice::from_ref(&row));
            vec![row]
        }
        fn subtitles(&self, _: &str, _: &str) -> Vec<Subtitle> {
            Vec::new()
        }
    }

    /// Six `tv` catalogs whose first four answer nothing: the lineup has to read past them. This
    /// is the shape that produced an empty Live TV page on a set with ten other addons: the live
    /// catalogs sat behind the old four-catalog bound and were never read.
    struct WideAddon;

    impl crate::shim_backend::Backend for WideAddon {
        fn catalogs(&self) -> Vec<CatalogInfo> {
            (0..6)
                .map(|i| CatalogInfo {
                    key: format!("a/tv/{i}"),
                    title: format!("Cat {i}"),
                    type_: "tv".into(),
                    genres: vec![],
                })
                .collect()
        }
        fn catalog_page(
            &self,
            key: &str,
            _: u32,
            _: Option<&str>,
        ) -> crate::shim_backend::Fetch<MetaPreview> {
            match key {
                "a/tv/4" | "a/tv/5" => crate::shim_backend::Fetch::ok(
                    vec![MetaPreview {
                        id: format!("item-{key}"),
                        type_: "tv".into(),
                        name: format!("Channel {key}"),
                        ..Default::default()
                    }],
                    1,
                    1,
                ),
                _ => crate::shim_backend::Fetch::ok(Vec::new(), 1, 1),
            }
        }
        fn search(&self, _: &str) -> Vec<(CatalogInfo, Vec<MetaPreview>)> {
            Vec::new()
        }
        fn meta(&self, _: &str, _: &str) -> crate::shim_backend::Fetch<Meta> {
            crate::shim_backend::Fetch::ok(Vec::new(), 0, 1)
        }
        fn streams(
            &self,
            _: &str,
            _: &str,
            _: Duration,
            _: &mut dyn FnMut(&[Stream]),
        ) -> Vec<Stream> {
            Vec::new()
        }
        fn subtitles(&self, _: &str, _: &str) -> Vec<Subtitle> {
            Vec::new()
        }
    }

    /// A channel catalog past the fourth still reaches the lineup.
    #[test]
    fn a_channel_catalog_past_the_fourth_still_reaches_the_lineup() {
        let shim = Arc::new(Shim::new(Arc::new(WideAddon), Config::default()));
        let path = "/tv.plex.providers.epg.nuvio:1/lineups/dvr/channels";
        let req = request("GET", path, &[]);
        let answer = shim.livetv_route(&req, &segments(path)).expect("the lineup route");
        let body: Value = serde_json::from_slice(&answer.body).unwrap();
        let channels = body["MediaContainer"]["Channel"].as_array().unwrap();
        assert_eq!(channels.len(), 2, "the fifth and sixth catalogs' channels are in the lineup");
        assert_eq!(channels[0]["title"], "Channel a/tv/4");
        assert_eq!(channels[1]["title"], "Channel a/tv/5");
        assert_eq!(channels[0]["vcn"], "1", "the lineup still numbers from one");
    }

    fn shim() -> Arc<Shim> {
        Arc::new(Shim::new(Arc::new(LiveAddon), Config::default()))
    }

    /// While a profile-switch hold is up with no cached snapshot for the incoming profile,
    /// the lineup read must not answer a definitive empty: the incoming addons have not
    /// landed, and a successful empty latched the client's presence Absent until relaunch
    /// (the 2026-12-11 device log: two `mapped=0` discoveries during one switch, over the
    /// incoming profile's correct seed). The error reads as no answer, so discovery stays
    /// incomplete and retries; the seeded presence paints meanwhile.
    #[test]
    fn a_lineup_read_during_a_switch_hold_without_a_snapshot_is_not_a_definitive_empty() {
        let shim = shim();
        shim.invalidate_for_profile_switch("nuvio-profile-2");
        let path = "/tv.plex.providers.epg.nuvio:1/lineups/dvr/channels";
        let req = request("GET", path, &[]);
        let answer = shim.livetv_route(&req, &segments(path)).expect("the lineup route");
        assert_eq!(
            answer.status, 503,
            "a hold-window empty must not read as a complete lineup: {}",
            String::from_utf8_lossy(&answer.body)
        );
    }

    fn request(method: &str, path: &str, query: &[(&str, &str)]) -> Request {
        Request {
            method: method.into(),
            path: path.into(),
            query: query.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect::<HashMap<_, _>>(),
            headers: HashMap::new(),
            body: Vec::new(),
        }
    }

    fn segments(path: &str) -> Vec<&str> {
        path.split('/').filter(|s| !s.is_empty()).collect()
    }

    #[test]
    fn a_tv_addon_catalog_becomes_channels_with_a_current_airing() {
        let shim = shim();
        let path = "/tv.plex.providers.epg.nuvio:1/lineups/dvr/channels";
        let req = request("GET", path, &[]);
        let answer = shim.livetv_route(&req, &segments(path)).expect("the lineup route");
        let body: Value = serde_json::from_slice(&answer.body).unwrap();
        let channels = body["MediaContainer"]["Channel"].as_array().unwrap();
        assert_eq!(channels.len(), 3, "the tv catalog and the sport catalog are both channels");
        assert_eq!(channels[2]["title"], "Sports One", "a sport-typed catalog is a channel source too");
        assert_eq!(channels[0]["vcn"], "1", "the lineup is numbered from one");
        assert_eq!(channels[0]["gridKey"], "nuvio-1");
        assert_eq!(channels[0]["title"], "Channel One", "the badge is stripped");
        assert_eq!(channels[1]["vcn"], "2");

        let path = "/tv.plex.providers.epg.nuvio:1/grid";
        let req = request("GET", path, &[("beginsAt<", "9999999999"), ("endsAt>=", "0")]);
        let answer = shim.livetv_route(&req, &segments(path)).expect("the grid route");
        let body: Value = serde_json::from_slice(&answer.body).unwrap();
        let rows = body["MediaContainer"]["Metadata"].as_array().unwrap();
        assert_eq!(rows.len(), 3, "every channel has an airing on now");
        let media = &rows[0]["Media"][0];
        assert_eq!(media["channelVcn"], "1");
        assert_eq!(media["channelIdentifier"], "nuvio-1");
        assert!(media["endsAt"].as_i64().unwrap() > media["beginsAt"].as_i64().unwrap());
        assert!(media["beginsAt"].as_i64().unwrap() <= now());
    }

    /// A tune during a profile-switch hold refuses instead of walking the outgoing
    /// backend's streams for an incoming snapshot channel.
    #[test]
    fn a_tune_during_a_switch_hold_refuses() {
        let shim = shim();
        shim.invalidate_for_profile_switch("nuvio-profile-2");
        let path = "/livetv/dvrs/1/channels/nuvio-1/tune";
        let req = request("POST", path, &[]);
        let answer = shim.livetv_route(&req, &segments(path)).expect("the tune route");
        assert_eq!(answer.status, 503, "a hold-window tune must refuse, not walk the wrong profile's streams");
    }

    /// Store a fresh playlist read for `session`, as the shim would after fetching one: the
    /// tests must not reach the network, and the reuse window makes this the real state.
    fn seed(shim: &Arc<Shim>, session: &str) {
        let mut guard = shim.live_sessions().lock().unwrap();
        let state = guard.entry(session);
        state.segments.insert(7, "https://cdn.example/live/7.ts".into());
        state.playlist =
            "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\nhttp://127.0.0.1:1/livetv/seg/x/7.ts\n".into();
        state.at = Some(std::time::Instant::now());
    }

    #[test]
    fn a_tune_names_a_session_that_plays_the_addon_stream() {
        let shim = shim();
        let session = entries(&shim)[0].session_id();
        let path = "/livetv/dvrs/1/channels/nuvio-1/tune";
        let req = request("POST", path, &[]);
        let answer = shim.livetv_route(&req, &segments(path)).expect("the tune route");
        let body: Value = serde_json::from_slice(&answer.body).unwrap();
        let key = body["MediaContainer"]["MediaSubscription"][0]["MediaGrabOperation"][0]["Metadata"]["key"]
            .as_str()
            .unwrap();
        assert_eq!(key, format!("/livetv/sessions/{session}"));

        seed(&shim, &session);
        let path = format!("/livetv/sessions/{session}/pb1/index.m3u8");
        let req = request("GET", &path, &[]);
        let answer = shim.livetv_route(&req, &segments(&path)).expect("the playlist route");
        let text = String::from_utf8(answer.body).unwrap();
        assert!(text.starts_with("#EXTM3U"), "{text}");
        assert!(text.contains("/livetv/seg/x/7.ts"), "{text}");

        let req = request(
            "GET",
            "/video/:/transcode/universal/decision",
            &[("path", &format!("/livetv/sessions/{session}")), ("session", "pb1")],
        );
        let answer = live_decision(&shim, &req).expect("the live decision");
        let body: Value = serde_json::from_slice(&answer.body).unwrap();
        assert_eq!(
            body["MediaContainer"]["Metadata"][0]["Media"][0]["Part"][0]["key"],
            format!("/livetv/sessions/{session}/pb1/index.m3u8")
        );
        assert!(live_decision(&shim, &request("GET", "/video/:/transcode/universal/decision", &[("path", "/library/metadata/1")]))
            .is_none());

        // The conversion ask for the same session is refused outright: no encoder backs an
        // addon stream, and that refusal is what lets Auto mode read the playlist as recorded.
        let req = request(
            "GET",
            "/video/:/transcode/universal/decision",
            &[("path", &format!("/livetv/sessions/{session}")), ("session", "pb1"), ("directPlay", "0")],
        );
        let answer = live_decision(&shim, &req).expect("the conversion refusal");
        let body: Value = serde_json::from_slice(&answer.body).unwrap();
        assert_eq!(body["MediaContainer"]["generalDecisionCode"], 2000);
    }

    #[test]
    fn an_unknown_channel_or_session_is_not_found() {
        let shim = shim();
        let path = "/livetv/dvrs/1/channels/nuvio-999/tune";
        let req = request("POST", path, &[]);
        assert_eq!(shim.livetv_route(&req, &segments(path)).unwrap().status, 404);
        let path = "/livetv/sessions/0000000000000000/pb1/index.m3u8";
        let req = request("GET", path, &[]);
        assert_eq!(shim.livetv_route(&req, &segments(path)).unwrap().status, 404);
        assert!(shim.livetv_route(&request("GET", "/library/sections", &[]), &["library", "sections"]).is_none());
    }

    #[test]
    fn a_channel_number_is_path_safe_and_a_session_is_its_item_hash() {
        let entry = Entry { id: "nuvio_sport_cdn_ch_xx_tv-2-sport-dk".into(), vcn: "104".into(), name: "Tv 2 Sport".into(), thumb: String::new(), type_: "tv".into() };
        assert_eq!(entry.grid_key(), "nuvio-104");
        assert!(Entry::session_id(&entry).bytes().all(|b| b.is_ascii_hexdigit()));
        let same = Entry { vcn: "7".into(), ..entry.clone() };
        assert_eq!(entry.session_id(), same.session_id(), "renumbering keeps the session");
    }

    #[test]
    fn the_guide_window_snaps_to_the_half_hour() {
        assert_eq!(window_start(1792522800), 1792522800);
        assert_eq!(window_start(1792524599), 1792522800);
        assert_eq!(window_start(1792524600), 1792524600);
        assert_eq!(window_start(-1), -1800);
    }

    #[test]
    fn the_badge_is_stripped_and_a_blank_name_keeps_the_original() {
        assert_eq!(clean_name("📺 Canal+ 9 Dk"), "Canal+ 9 Dk");
        assert_eq!(clean_name("  🏀 NBA  "), "NBA");
        assert_eq!(clean_name("📺"), "📺");
    }

    #[test]
    fn the_provider_names_the_dvr_the_tune_path_needs() {
        let body: Value = serde_json::from_slice(&providers().body).unwrap();
        let provider = &body["MediaContainer"]["MediaProvider"][0];
        assert_eq!(provider["identifier"], PROVIDER);
        assert_eq!(provider["protocols"], "livetv");
        let dvrs: Value = serde_json::from_slice(&dvrs().body).unwrap();
        assert_eq!(dvrs["MediaContainer"]["Dvr"][0]["epgIdentifier"], PROVIDER);
        assert_eq!(dvrs["MediaContainer"]["Dvr"][0]["key"], DVR);
    }

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// The key/IV/plaintext were produced by `openssl enc -aes-128-cbc` (PKCS#7, 48-byte
    /// ciphertext from a 39-byte payload), so this is the primitive itself, not a round trip.
    #[test]
    fn an_aes128_segment_decrypts_the_openssl_vector() {
        let key = hex("2b7e151628aed2a6abf7158809cf4f3c");
        let iv: [u8; 16] = hex("000102030405060708090a0b0c0d0e0f").try_into().unwrap();
        let cipher = hex(
            "e981648fa93ec5d9a0b7aaef0870871b84fde4898dd4d4cf0bccc37acf49b0f5\
             fdce8fccbba24b680bd478e619f93603",
        );
        let plain = decrypt_aes128(&key, &iv, &cipher).expect("decrypts");
        assert_eq!(plain, b"Nuvio Native HLS AES-128 segment payload");
        assert_eq!(decrypt_aes128(&key, &iv, &cipher[..16]), None, "no full block");
        assert_eq!(decrypt_aes128(&key[..8], &iv, &cipher), None, "wrong key length");
    }

    #[test]
    fn a_key_tag_is_read_and_never_forwarded() {
        let base = "https://cdn.example/live/index.m3u8";
        let rewritten = rewrite_session(
            "s",
            base,
            "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:7\n\
             #EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x00010203040506070809\
0A0B0C0D0E0F\n\
             #EXTINF:4.0,\nseg7.ts\n#EXTINF:4.0,\nseg8.ts\n",
            "http://127.0.0.1:1",
        )
        .unwrap();
        assert!(!rewritten.playlist.contains("EXT-X-KEY"), "the player never sees the key tag");
        assert_eq!(rewritten.segments.len(), 2);
        let key = rewritten.segment_keys.get(&7).expect("one key per segment");
        assert_eq!(key.uri, "https://cdn.example/live/key.bin");
        assert_eq!(
            key.iv,
            [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]
        );
        assert_eq!(rewritten.segment_keys.get(&8).unwrap().iv, key.iv, "the tag covers both segments");
        assert_eq!(key.method, KeyMethod::Aes128);
    }

    /// Ad markers and other hint tags a CDN splices into the live window stay at the shim
    /// boundary: the rewritten playlist is PMS dialect for a strict parser, and one
    /// forwarded `#EXT-OATCLS-SCTE35` ended playback minutes in on the device log.
    #[test]
    fn hint_and_ad_marker_tags_are_not_forwarded() {
        let base = "https://cdn.example/live/index.m3u8";
        let rewritten = rewrite_session(
            "s",
            base,
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:6\n#EXT-X-MEDIA-SEQUENCE:41\n\
             #EXT-OATCLS-SCTE35:/DClAAAAAAAA//wFAAAMAAOP8cA==\n\
             #EXT-X-CUE-OUT:DURATION=30\n#EXTINF:6.0,\nseg41.ts\n\
             #EXT-X-DISCONTINUITY\n#EXTINF:6.0,\nseg42.ts\n#EXT-X-ENDLIST\n",
            "http://127.0.0.1:1",
        )
        .unwrap();
        let text = &rewritten.playlist;
        assert!(!text.contains("OATCLS"), "ad markers stay out: {text}");
        assert!(!text.contains("CUE-OUT"), "cue hints stay out: {text}");
        assert!(!text.contains("DISCONTINUITY"), "unparsed tags stay out: {text}");
        assert!(
            text.contains("#EXT-X-TARGETDURATION:6"),
            "structural tags still forward: {text}"
        );
        assert_eq!(rewritten.segments.len(), 2);
        assert_eq!(rewritten.segments[&42], "https://cdn.example/live/seg42.ts");
    }

    #[test]
    fn an_ivless_aes128_key_takes_its_iv_from_the_media_sequence() {
        let base = "https://cdn.example/live/index.m3u8";
        let rewritten = rewrite_session(
            "s",
            base,
            "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:258\n\
             #EXT-X-KEY:METHOD=AES-128,URI=\"https://keys.example/k\"\n\
             #EXTINF:4.0,\nseg.ts\n",
            "http://127.0.0.1:1",
        )
        .unwrap();
        let mut expected = [0u8; 16];
        expected[14..].copy_from_slice(&258u16.to_be_bytes());
        assert_eq!(rewritten.segment_keys.get(&258).unwrap().iv, expected);
    }

    #[test]
    fn method_none_clears_the_key_and_other_encryption_is_refused() {
        let base = "https://cdn.example/live/index.m3u8";
        let rewritten = rewrite_session(
            "s",
            base,
            "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:1\n\
             #EXT-X-KEY:METHOD=AES-128,URI=\"k\",IV=0x00000000000000000000000000000001\n\
             #EXTINF:4.0,\nseg1.ts\n\
             #EXT-X-KEY:METHOD=NONE\n#EXTINF:4.0,\nseg2.ts\n",
            "http://127.0.0.1:1",
        )
        .unwrap();
        let text = &rewritten.playlist;
        let keys = &rewritten.segment_keys;
        assert!(!text.contains("EXT-X-KEY"));
        assert!(keys.contains_key(&1));
        assert!(!keys.contains_key(&2), "METHOD=NONE serves the segment clear");

        let sample = rewrite_session(
            "s",
            base,
            "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:1\n\
             #EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"k\"\n#EXTINF:4.0,\nseg1.ts\n",
            "http://127.0.0.1:1",
        )
        .unwrap();
        assert_eq!(sample.segment_keys[&1].method, KeyMethod::SampleAes);
        for (tag, why) in [
            ("#EXT-X-KEY:METHOD=SAMPLE-AES-CTR,URI=\"k\"", "SAMPLE-AES-CTR"),
            (
                "#EXT-X-KEY:METHOD=AES-128,URI=\"k\",KEYFORMAT=\"com.apple.streamingkeydelivery\"",
                "DRM",
            ),
            ("#EXT-X-KEY:METHOD=AES-128", "no URI"),
        ] {
            let text = format!(
                "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:1\n{tag}\n\
                 #EXTINF:4.0,\nseg1.ts\n"
            );
            let err = rewrite_session("s", base, &text, "http://127.0.0.1:1").unwrap_err();
            assert!(err.contains(why), "{tag}: {err}");
        }
    }

    #[test]
    fn a_cmaf_playlist_rewrites_its_map_and_media_segments() {
        let base = "https://cdn.example/live/index.m3u8";
        let rewritten = rewrite_session(
            "s",
            base,
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:9\n\
             #EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4.0,\nseg9.m4s\n#EXTINF:4.0,\nseg10.m4s\n",
            "http://127.0.0.1:1",
        )
        .unwrap();
        assert!(rewritten.fmp4);
        assert_eq!(rewritten.maps.len(), 1);
        let (id, url) = rewritten.maps.iter().next().unwrap();
        assert_eq!(url, "https://cdn.example/live/init.mp4");
        assert!(rewritten.playlist.contains(&format!(
            "#EXT-X-MAP:URI=\"http://127.0.0.1:1/livetv/map/s/{id}.mp4\""
        )));
        assert!(rewritten.playlist.contains("/livetv/seg/s/9.m4s"));
        assert_eq!(rewritten.segment_maps.get(&9).map(String::as_str), Some(id.as_str()));
        assert_eq!(rewritten.segment_maps.get(&10).map(String::as_str), Some(id.as_str()));
        let byte_map = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n\
            #EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"720@0\"\n#EXTINF:4.0,\nseg.m4s\n";
        assert!(rewrite_session("s", base, byte_map, "http://127.0.0.1:1")
            .unwrap_err()
            .contains("byte-range"));
        let sample_fmp4 = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n\
            #EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"k\"\n#EXT-X-MAP:URI=\"init.mp4\"\n\
            #EXTINF:4.0,\nseg.m4s\n";
        assert!(rewrite_session("s", base, sample_fmp4, "http://127.0.0.1:1")
            .unwrap_err()
            .contains("SAMPLE-AES"));
    }

    #[test]
    fn a_decrypted_segment_answers_a_byte_range() {
        let plain = b"0123456789".to_vec();
        let whole = ranged_ts(plain.clone(), 0, None);
        assert_eq!(whole.status, 200);
        assert_eq!(whole.body, plain);
        let part = ranged_ts(plain, 3, Some(5));
        assert_eq!(part.status, 206);
        assert_eq!(part.body, b"345");
        assert_eq!(
            part.headers.iter().find(|(k, _)| k == "Content-Range").unwrap().1,
            "bytes 3-5/10"
        );
        assert_eq!(ranged_ts(Vec::new(), 0, None).status, 200);
        assert_eq!(ranged_ts(Vec::new(), 4, None).status, 416);
    }

    #[test]
    fn master_variant_picks_the_highest_bandwidth_first_on_ties() {
        let text = "#EXTM3U\n\
            #EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360\naudio.m3u8\n\
            #EXT-X-STREAM-INF:BANDWIDTH=4000000,RESOLUTION=1280x720\nhd.m3u8\n\
            #EXT-X-STREAM-INF:BANDWIDTH=4000000,RESOLUTION=1920x1080\nhd-alt.m3u8\n\
            #EXT-X-STREAM-INF:BANDWIDTH=900000\nuhd.m3u8\n";
        assert_eq!(master_variant(text), Some("hd.m3u8"), "highest bandwidth, first on the tie");
        let unlabelled = "#EXTM3U\n#EXT-X-STREAM-INF:RESOLUTION=640x360\nfirst.m3u8\n\
            #EXT-X-STREAM-INF:RESOLUTION=1920x1080\nsecond.m3u8\n";
        assert_eq!(master_variant(unlabelled), Some("first.m3u8"), "no BANDWIDTH anywhere: the first wins");
        assert_eq!(master_variant("#EXTM3U\n#EXT-X-TARGETDURATION:4\nseg.ts\n"), Some("seg.ts"));
    }

    #[test]
    fn http_429_and_5xx_are_transient_but_other_statuses_refuse() {
        assert!(transient_http_status("Status(503)"));
        assert!(transient_http_status("Status(500)"));
        assert!(transient_http_status("Status(429)"));
        assert!(!transient_http_status("Status(404)"));
        assert!(!transient_http_status("Status(416)"));
        assert!(!transient_http_status("Network"));
        assert!(!transient_http_status("Status(abc)"));
    }

    #[test]
    fn ranked_candidates_sorts_m3u8_first_before_the_cap() {
        let urls: Vec<(String, Vec<String>)> = (0..6)
            .map(|i| (format!("http://h{i}.example/live"), Vec::new()))
            .chain([("http://real.example/index.m3u8".to_owned(), Vec::new())].into_iter())
            .collect();
        let ranked = ranked_candidates(urls);
        assert_eq!(ranked.len(), MAX_CANDIDATES);
        assert_eq!(ranked[0].0, "http://real.example/index.m3u8",
            "the .m3u8 ranked seventh by the addon survives the cap, first");
        assert!(!ranked.iter().any(|(u, _)| u.contains("h5.example")),
            "the last extensionless redirector is the one truncated away");
    }

    #[test]
    fn a_media_sequence_overflow_refuses_instead_of_wrapping() {
        let text = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n\
            #EXT-X-MEDIA-SEQUENCE:18446744073709551615\n#EXTINF:4.0,\nseg.ts\n#EXTINF:4.0,\nseg2.ts\n";
        let err = rewrite_session("s", "http://127.0.0.1:1/x/index.m3u8", text, "http://127.0.0.1:1")
            .unwrap_err();
        assert!(err.contains("overflow"), "{err}");
    }
}
