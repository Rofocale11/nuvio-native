//! The PMS routes. PMS-shaped rows stay compatible with `plx_plex::plex::models`; unknown values
//! are not invented when a strict PMS consumer needs an honest absence. Nuvio-only controls live on
//! `/nuvio/*`, and documented app-only extensions are additive.

use crate::rating_key::{trailer_key_parts, trailer_part_at, trailer_rk_at, RatingKey, MAX_TRAILERS,
    TMDB_COLLECTION_KEY_BASE, TMDB_FALLBACK_KEY_BASE, TMDB_PERSON_KEY_BASE, TMDB_SHOW_KEY_BASE,};
#[cfg(test)]
use crate::shim_backend::Fetch;
use crate::shim_backend::{Backend,CatalogInfo
};
use crate::shim_core::{Config, MACHINE_ID};
use crate::shim_http::{pct_encode, Request, Response};
use crate::shim_media::{self, Classified, SubRef, PART_STRIDE};
use crate::shim_profiles;
use crate::shim_store::{
    now_secs, EnrichCache, Enrichment, Ident, Keys, LastStream, MetaCache, RelatedSource, Watch,
    WatchOutbox, WatchOutboxKind, WatchOutboxOp, WatchState,
};
use crate::shim_trailer::TrailerCandidate;
// name the image-origin helper through the registered `addons_tmdb` module;
// the layer gate classifies a bare `plx_stremio::` root item as [app], which [pmsshim] may not use.
use plx_stremio::addons_tmdb::{
    tmdb_image_base, TmdbCast, TmdbClient, TmdbCollection, TmdbCredit, TmdbImages, TmdbMovie,
    TmdbMovieDetails, TmdbPerson, TmdbShow, TmdbShowDetails, DETAIL_APPENDS_ENRICH,
};
use plx_stremio::model::{Meta, MetaPreview, Stream, Video};
use serde_json::{json, Map, Value};
use std::cmp::Ordering as CmpOrdering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// How often a *playing* report may mirror to the Nuvio account. A paused or stopped report is a
/// real change and goes at once; the app reports every few seconds, and one API call per report
/// would be a call per ten seconds for the length of a film.
const WATCH_PUSH_INTERVAL: Duration = Duration::from_secs(60);
/// How many pending watch-outbox ops one drain pass may attempt (see
/// `WatchOutbox::drain_due` in `shim_store`). Ops past the batch simply wait for the
/// next drain (a pull, or the next successful timeline push); the bound caps the RPC
/// work one pass adds to its worker thread, never the pending set itself.
const WATCH_OUTBOX_DRAIN_BATCH: usize = 16;
/// Worker threads building account-pull row snapshots in parallel (see the pull worker):
/// the meta fetches are the pull's long pole at ~119 winners, and four bounds the extra
/// concurrent addon/TMDB load the same way the catalog parallelism is bounded.
const PULL_ROW_WORKERS: usize = 4;
/// How long a successful account watch-progress pull stays useful on disk. The pull has no
/// "changed since" signal in the API, so a relaunch inside this window paints from the local redb
/// rows and skips the RPC; a longer gap re-pulls before merging, as before.
const WATCH_PULL_TTL: Duration = Duration::from_secs(15 * 60);
/// How far ahead of this TV's clock an inbound account stamp may sit and still be taken at face
/// value. Account stamps are minted by other clocks (the viewer's phone/web client), and the
/// ahead-clock tests pin stamps a few hours out landing intact — but a stamp days or years out
/// (a corrupt row, a wildly wrong client clock) would floor every later local tombstone above
/// `stamp + 1` and suppress the pull window indefinitely. Inbound pull stamps are clamped to
/// `now + MAX_PULL_STAMP_SKEW_SECS`; 7 days keeps every plausible skew at face value.
const MAX_PULL_STAMP_SKEW_SECS: i64 = 7 * 24 * 60 * 60;

/// The `video_id` Nuvio's own clients write for an episode whose addon id they did not have.
/// The real episode is identified by the row's season/episode, not by this string.
const NUVIO_SYNTHETIC_EPISODE: &str = "__nuvio_episode__:";

/// One resume point of the fake account the sealed `nuviolive` boot starts with.
/// `permille` is the mid-progress position as thousandths of the row's duration —
/// never near the end, so no seeded point reads as watched.
#[derive(Clone, Copy, Debug)]
enum SyntheticContinueWatchingSeed {
    Movie { id: &'static str, permille: i64 },
    Episode { series: &'static str, season: u32, episode: u32, permille: i64 },
}

/// The fake account's watch history, newest first (the seed stamps each entry one hour
/// older than the one before, so Continue Watching's order is stable). Nine resume
/// points paint eight cards: the two Breaking Bad episodes are one series and group to
/// the newest, exactly as real playback would. Ids are the public addons' own IMDb ids;
/// each row's art/title come from that addon's meta at seed time, the same fetch the
/// account pull pays per resume point.
const SYNTHETIC_CONTINUE_WATCHING_SEED: &[SyntheticContinueWatchingSeed] = &[
    SyntheticContinueWatchingSeed::Episode { series: "tt0903747", season: 1, episode: 2, permille: 420 },
    SyntheticContinueWatchingSeed::Episode { series: "tt0903747", season: 1, episode: 1, permille: 610 },
    SyntheticContinueWatchingSeed::Movie { id: "tt0133093", permille: 350 },
    SyntheticContinueWatchingSeed::Episode { series: "tt0944947", season: 1, episode: 1, permille: 280 },
    SyntheticContinueWatchingSeed::Movie { id: "tt0110912", permille: 540 },
    SyntheticContinueWatchingSeed::Episode { series: "tt4574334", season: 1, episode: 1, permille: 460 },
    SyntheticContinueWatchingSeed::Movie { id: "tt0468569", permille: 300 },
    SyntheticContinueWatchingSeed::Episode { series: "tt7366338", season: 1, episode: 1, permille: 510 },
    SyntheticContinueWatchingSeed::Movie { id: "tt0109830", permille: 390 },
];

/// Test instrumentation: expensive `account_watch_key` resolutions (past the bound-key hit).
#[cfg(test)]
static ACCOUNT_WATCH_RESOLVES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

const CATALOG_TTL: Duration = Duration::from_secs(15 * 60);
/// Synthetic-row memo bounds, mirroring the TMDB response cache (`addons_tmdb`) whose
/// 15-minute TTL already bounds the details answer the row is built from.
const SYNTHETIC_ROW_TTL: Duration = Duration::from_secs(15 * 60);
const SYNTHETIC_ROW_MAX: usize = 256;
/// Session-map bounds for the small per-item records below (`tmdb_fallbacks`, `sub_urls`,
/// `resolved`). Each entry is one small string or one TMDB movie record, but a session that
/// never restarts (the app stays resident on the TV) inserted them without limit: a related
/// shelf minted ~10–20 fallback entries per detail open, a subtitle search up to
/// `SUBTITLE_SEARCH_MAX` (60) per ask, and a torrent resolve one per played or probed item.
/// Eviction is oldest-sequence-first (see [`insert_bounded`]): a hit refreshes an entry's
/// sequence, so the record of the item in active use — the playing item's resolved URL and
/// subtitle URLs, just inserted by the `ranked`/`part` read that started playback — is the
/// newest in its map and cannot be evicted from under playback: evicting it would take more
/// newer entries than the player-owning screen can mint (continuous play pre-loads at most
/// one next item's handful). What eviction costs when it does happen is bounded and off the
/// playing path: a fallback row is rebuilt from the TMDB details answer (`tmdb_synthetic_row`,
/// and its ident from `synthetic_ident` — the same recovery a restart already relied on), a
/// subtitle search candidate is re-minted by searching again, and a torrent marker is
/// re-resolved against the engine. Sizes mirror the neighbouring session maps
/// (`watch_pushes` at 512, `synthetic_rows` at 256): 512 fallback movies cover dozens of
/// shelf opens, 1024 subtitle URLs cover ~17 searches or ~25 ranked items' sidecars, and 512
/// resolved URLs cover far more plays/probes than one session makes.
const TMDB_FALLBACK_MAX: usize = 512;
const SUB_URL_MAX: usize = 1024;
const RESOLVED_URL_MAX: usize = 512;
/// A failed catalog fill is not retried before this. A dead addon host must not be asked again on
/// every page read that follows the failure.
const CATALOG_RETRY: Duration = Duration::from_secs(30);
/// How long a profile-switch hold may outlive a refused switch or a failed manifest fetch. Without
/// this the addon sink would never run and Home would stay empty for the rest of the session.
const PROFILE_SWITCH_HOLD_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a `/hubs` read stays in flight while a switch holds and the incoming profile has no
/// cached shelves to paint. The app shows Loading until the answer lands; a successful empty
/// answer instead lands as `HubState::Ready` and shows "Nothing on this server yet". Well inside
/// the app's PMS read budget — the switch RESPONSE is never held, only this hub read.
const HUBS_SWITCH_WAIT: Duration = Duration::from_secs(8);
/// How long `/hubs` waits for catalogs that are not cached yet; late ones land in the cache for the
/// next fetch rather than holding Home up.
const HUBS_BUDGET: Duration = Duration::from_secs(4);
/// Catalog fetches in flight at once (the TV's network and CPU are shared with the UI).
const CATALOG_PARALLEL: usize = 8;
const STREAM_TTL: Duration = Duration::from_secs(30 * 60);
/// A failed fan-out is NOT "this title has no streams". Keep the fault for this long, then let the
/// next read try again — a dead addon host must not be asked on every poll, but it also must not
/// leave the Streams menu empty and un-retryable for the whole stream TTL.
const STREAM_RETRY: Duration = Duration::from_secs(30);
/// A genuine empty answer is real information, but a newly installed addon can change it. Keep it
/// briefly, then re-ask, unlike the long-lived rows that did contain playable streams.
const STREAM_EMPTY_TTL: Duration = Duration::from_secs(5 * 60);
/// Rows a catalog listing reports beyond what it has fetched while the catalog is not exhausted,
/// so a grid keeps asking for the next page.
const MORE_HINT: i64 = 50;
/// The Part index that means "whichever stream leads when this is played".
const BEST_PART: usize = PART_STRIDE as usize - 1;
/// Streams a failing play may try after the leading one, and the wall clock the whole walk gets.
///
/// A live addon picks its own order and its top entry is routinely a format this build cannot
/// demux (fragmented-MP4 CMAF, HEVC, AES-128) or a dead CDN. Upstream PMS answered that by
/// transcoding; the shim has none, so the default play walks to the best stream that opens. Every
/// answer is probe-cached, so only the first play pays for the walk.
const FALLBACK_STREAMS: usize = 16;
const FALLBACK_BUDGET: Duration = Duration::from_secs(10);
const DEFAULT_EPISODE_MS: i64 = 45 * 60_000;
const DEFAULT_MOVIE_MS: i64 = 110 * 60_000;
const SECTION_MOVIES: i64 = 1;
const SECTION_SHOWS: i64 = 2;
/// Where the C torrent engine's loopback serves, and the last-resort "torrents are available"
/// marker when no URL is configured: with the engine loaded the URL is never dialled, but the
/// stream list and the resolve gate both ask `torrent_server()` whether torrents may be offered.
const DEFAULT_P2P_SERVER: &str = "http://127.0.0.1:11470";

/// A synthetic related-movie ratingKey's TMDB id.
/// Whether a cached resolve for `marker` is still usable while the engine's active torrent is
/// `active`. A marker names its torrent (`torrent:<info hash>`), and the engine serves only the
/// torrent it last resolved: any other hash means the cached URL belongs to a torrent `remember`
/// deleted, whose `/stream/<id>` answers 404 for the rest of the session.
fn engine_url_is_current(marker: &str, active: Option<&str>) -> bool {
    let Some(hash) = marker.strip_prefix(shim_media::TORRENT_SCHEME) else {
        return true;
    };
    active.is_some_and(|a| a.eq_ignore_ascii_case(hash))
}

/// Insert into a sequence-stamped session map, evicting oldest-sequence entries first while
/// at `cap` (only for a NEW key: replacing a key refreshes its sequence and needs no room).
/// The sequence is handed in by the caller from the shim's one monotonic counter, so entries
/// order deterministically with no clock ties — an `Instant` stamp could tie on a coarse
/// clock and evict an arbitrary entry instead of the oldest.
fn insert_bounded<K, V>(
    map: &mut HashMap<K, (u64, V)>,
    cap: usize,
    key: K,
    value: V,
    seq: u64,
) where
    K: Eq + std::hash::Hash + Clone,
{
    if !map.contains_key(&key) {
        while map.len() >= cap {
            let Some(oldest) = map.iter().min_by_key(|(_, (seq, _))| *seq).map(|(k, _)| k.clone()) else {
                break;
            };
            map.remove(&oldest);
        }
    }
    map.insert(key, (seq, value));
}






/// How many shelf candidates the AUTOPLAY tile's quality scan may resolve
/// before it settles. Each resolve is a paced Node spawn, so this is a budget,
/// not a full ranking: TMDB commonly lists a 1080p cut first and the 4K
/// rendition second. Every 4K trailer measured on the dev set was the first or
/// second candidate, so two buys the quality without turning the detail open's
/// background warm into a batch job. The scan also stops early on a candidate
/// at the device's own ceiling (`TrailerResolver::max_height`). The budget
/// counts RESOLVED candidates: decipher attempts past dead ids are bounded
/// separately (`DECIPHER_TRIES` in shim_trailer), so a shelf whose head ids
/// are bot-walled still reaches a working trailer behind them.
pub(crate) const TRAILER_QUALITY_SCAN: usize = 2;

/// The rendition rung a trailer raster belongs to — the same thresholds the
/// clip row declares (`4k`/`1080`/`720`/`576`/`sd`). WIDTH counts because a
/// widescreen 4K trailer is 3840x1600: its height is below 2000, but it is
/// still a 4K rendition and must both rank above 1080p and settle the scan.
pub(crate) fn trailer_rung(width: i64, height: i64) -> i64 {
    if height >= 2000 || width >= 3800 {
        2160
    } else if height >= 1000 || width >= 1900 {
        1080
    } else if height >= 700 || width >= 1260 {
        720
    } else if height >= 560 {
        576
    } else {
        480
    }
}


/// The trailer clip key for a parent title's first trailer: `5B + parent`.
#[cfg(test)]
fn trailer_rk(parent: RatingKey) -> RatingKey {
    trailer_rk_at(parent, 0)
}


/// The parent title key behind the FIRST trailer clip key (`5B..10B`), so a
/// parent's own key (up to ~4B synthetic) round-trips and no collection,
/// person or title key can alias into the clip range.
#[cfg(test)]
fn trailer_parent_rk(rk: RatingKey) -> Option<RatingKey> {
    trailer_key_parts(&rk)
        .filter(|(_, index)| *index == 0)
        .map(|(parent, _)| parent)
}


/// Append a candidate unless its id is already listed. An empty title reads as
/// the generic "Official Trailer" rather than a blank tile.
fn push_candidate(rows: &mut Vec<TrailerCandidate>, youtube_id: String, title: &str) {
    if youtube_id.is_empty() || rows.iter().any(|row| row.youtube_id == youtube_id) {
        return;
    }
    let title = title.trim();
    rows.push(TrailerCandidate {
        youtube_id,
        title: if title.is_empty() {
            "Official Trailer".to_string()
        } else {
            title.to_string()
        },
    });
}

/// TMDB's `videos` list as shelf candidates: trailers first, then teasers.
fn video_candidates(videos: Option<&plx_stremio::addons_tmdb::TmdbVideos>) -> Vec<TrailerCandidate> {
    let mut out = Vec::new();
    let Some(videos) = videos else {
        return out;
    };
    for kind in ["trailer", "teaser"] {
        for video in videos.results.iter().filter(|video| {
            video.site.eq_ignore_ascii_case("youtube")
                && video.type_.eq_ignore_ascii_case(kind)
        }) {
            if let Some(yid) = youtube_id(&Value::String(video.key.clone())) {
                push_candidate(&mut out, yid, &video.name);
            }
        }
    }
    out
}

/// The GLOBAL person identity the shim's cast rows carry as `tagKey`. On a real PMS that is
/// plex.tv's person guid and Discover answers the biography and the filmography under it; under
/// Nuvio there is no plex.tv, so the shim — the one metadata provider the app has — names an id it
/// answers itself (`/library/people/{guid}` and `/credits`). The prefix keeps it disjoint from any
/// tagKey a real provider could send.
const PERSON_GUID_PREFIX: &str = "nuvio-person-";

fn person_guid(person_id: u64) -> String {
    format!("{PERSON_GUID_PREFIX}{person_id}")
}

/// Whether a hub JSON is a Continue Watching hub (the whole-server `home.continue` or a
/// per-section `{tv,movie}.inprogress.{id}`), whose rows `continue_rows` already stamped.
fn is_continue_hub(hub: &Value) -> bool {
    let id = hub["hubIdentifier"].as_str().unwrap_or_default();
    id == "home.continue"
        || id.contains(".inprogress.")
        || hub["key"].as_str().is_some_and(|k| k.contains("continueWatching"))
}

fn person_id_of_guid(guid: &str) -> Option<u64> {
    guid.strip_prefix(PERSON_GUID_PREFIX)?
        .parse()
        .ok()
        .filter(|id| *id > 0)
}

/// The orders the shim can compute from a Stremio `MetaPreview` without another fetch. These are
/// the TMDB-facing baseline plus Title; a catalog's own order is the Popularity answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CatalogSort {
    Popularity,
    Rating,
    ReleaseDate,
    Title,
    AddedAt,
}

/// `sort=key[:asc|desc]`. Unknown keys are ignored so a stale saved view cannot empty a page.
fn parse_catalog_sort(raw: Option<&str>) -> Option<(CatalogSort, bool)> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    let (key, direction) = raw.split_once(':').unwrap_or((raw, ""));
    let sort = match key {
        "popularity" => CatalogSort::Popularity,
        "titleSort" | "title" => CatalogSort::Title,
        "rating" | "audienceRating" => CatalogSort::Rating,
        "releaseDate" | "originallyAvailableAt" | "year" => CatalogSort::ReleaseDate,
        "addedAt" => CatalogSort::AddedAt,
        _ => return None,
    };
    Some((sort, direction.eq_ignore_ascii_case("desc")))
}

/// The Sort menu advertised through `includeMeta=1` and `/sorts`. Popularity is the catalog's own
/// order (Cinemeta and Torrentio already rank by it); the other three are computed in memory.
/// Cinemeta only supports Popularity and Rating; other addons (TMDB, custom) also support
/// Release Date and Title.
fn sort_entries_for(addon_id: Option<&str>) -> Value {
    let cinemeta = addon_id == Some("com.linvo.cinemeta");
    if cinemeta {
        json!([
            {"key": "popularity", "defaultDirection": "desc", "title": "Popularity"},
            {"key": "rating", "defaultDirection": "desc", "title": "Rating"}
        ])
    } else {
        json!([
            {"key": "popularity", "defaultDirection": "desc", "title": "Popularity"},
            {"key": "rating", "defaultDirection": "desc", "title": "Rating"},
            {"key": "releaseDate", "defaultDirection": "desc", "title": "Release Date"},
            {"key": "titleSort", "defaultDirection": "asc", "title": "Title"}
        ])
    }
}

/// TMDB's standard movie genres. The shim offers these even when an addon declares no `genre`
/// extra, and filters the fetched rows in memory against the same names.
const TMDB_MOVIE_GENRES: &[&str] = &[
    "Action",
    "Adventure",
    "Animation",
    "Comedy",
    "Crime",
    "Documentary",
    "Drama",
    "Family",
    "Fantasy",
    "History",
    "Horror",
    "Music",
    "Mystery",
    "Romance",
    "Science Fiction",
    "TV Movie",
    "Thriller",
    "War",
    "Western",
];

/// TMDB's standard TV genres (they differ from the movie list in `help`/`format` only).
const TMDB_TV_GENRES: &[&str] = &[
    "Action & Adventure",
    "Animation",
    "Comedy",
    "Crime",
    "Documentary",
    "Drama",
    "Family",
    "Kids",
    "Mystery",
    "News",
    "Reality",
    "Sci-Fi & Fantasy",
    "Soap",
    "Talk",
    "War & Politics",
    "Western",
];

/// The TMDB baseline for a section's content type.
fn tmdb_genres(series: bool) -> &'static [&'static str] {
    if series {
        TMDB_TV_GENRES
    } else {
        TMDB_MOVIE_GENRES
    }
}

/// Fold a genre name to its comparison key: letters and digits only, lower-cased, with the two
/// spellings of science fiction made one. "Sci-Fi" and "Science Fiction" are the same genre.
fn genre_key(name: &str) -> String {
    let key: String = name
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if key == "scifi" {
        "sciencefiction".into()
    } else {
        key
    }
}

/// The `&`/`/` halves of a compound genre (`Action & Adventure`), each folded by [`genre_key`].
fn genre_parts(name: &str) -> Vec<String> {
    name.split(['&', '/'])
        .map(genre_key)
        .filter(|part| !part.is_empty())
        .collect()
}

/// PMS `titleSort` strips leading articles for ordering and A-Z placement, but leaves `title` intact.
fn title_sort_key(title: &str) -> String {
    let title = title.trim().to_lowercase();
    for article in ["the ", "a ", "an "] {
        if let Some(rest) = title.strip_prefix(article) {
            return rest.trim_start().to_string();
        }
    }
    title
}

/// `candidate` names the same genre as `wanted`. A compound TMDB name matches either of its
/// halves, and "Sci-Fi" matches "Science Fiction".
fn genre_matches(candidate: &str, wanted: &str) -> bool {
    let (have, want) = (genre_parts(candidate), genre_parts(wanted));
    !have.is_empty() && have.iter().any(|part| want.contains(part))
}

fn catalog_rating_of(meta: &MetaPreview) -> Option<f64> {
    let parse = |v: &str| v.trim().parse::<f64>().ok().filter(|n| n.is_finite());
    meta.imdb_rating
        .as_deref()
        .and_then(parse)
        .or_else(|| meta.rotten_tomatoes_rating.as_deref().and_then(parse))
}

fn catalog_year_of(meta: &MetaPreview) -> Option<i32> {
    let text = meta.release_info.as_deref()?.trim();
    let year = text.get(..4)?.parse::<i32>().ok()?;
    (1000..=3000).contains(&year).then_some(year)
}

// Kept as the correctness reference the decorated sort is proved against in tests; the
// production paths sort through `sort_catalog_rows` instead.
#[cfg_attr(not(test), allow(dead_code))]
fn compare_catalog(a: &MetaPreview, b: &MetaPreview, sort: CatalogSort, store: Option<&plx_nuvio_store::Store>) -> CmpOrdering {
    match sort {
        // The catalog already arrives in its own popularity order; sorting is a no-op.
        CatalogSort::Popularity => CmpOrdering::Equal,
        CatalogSort::Title => title_sort_key(&a.name).cmp(&title_sort_key(&b.name)),
        CatalogSort::Rating => match (catalog_rating_of(a), catalog_rating_of(b)) {
            (Some(x), Some(y)) => x.total_cmp(&y),
            (Some(_), None) => CmpOrdering::Less,
            (None, Some(_)) => CmpOrdering::Greater,
            (None, None) => CmpOrdering::Equal,
        },
        CatalogSort::ReleaseDate => match (catalog_date_of(a), catalog_date_of(b)) {
            (Some(x), Some(y)) => x.cmp(&y),
            (Some(_), None) => CmpOrdering::Less,
            (None, Some(_)) => CmpOrdering::Greater,
            (None, None) => CmpOrdering::Equal,
        },
        CatalogSort::AddedAt => first_seen_added_at(store, a).cmp(&first_seen_added_at(store, b)),
    }
}

/// One element's sort key, computed ONCE per row by [`sort_catalog_rows`]. Mirrors
/// [`compare_catalog`] exactly, incl. missing rating/date sorting last; computing it per
/// comparison (the old comparator) lowercased titles, allocated date strings and
/// formatted AddedAt keys O(n log n) times per page.
#[derive(Clone, PartialEq)]
enum CatalogSortKey {
    Title(String),
    Rating(Option<f64>),
    ReleaseDate(Option<String>),
    AddedAt(u64),
}

fn catalog_sort_key(meta: &MetaPreview, sort: CatalogSort, store: Option<&plx_nuvio_store::Store>) -> CatalogSortKey {
    match sort {
        CatalogSort::Title => CatalogSortKey::Title(title_sort_key(&meta.name)),
        CatalogSort::Rating => CatalogSortKey::Rating(catalog_rating_of(meta)),
        CatalogSort::ReleaseDate => CatalogSortKey::ReleaseDate(catalog_date_of(meta)),
        CatalogSort::AddedAt => CatalogSortKey::AddedAt(first_seen_added_at(store, meta)),
        // Callers filter Popularity out (it is the catalog's own order); keying it as an
        // equal Title keeps this total if one slips through.
        CatalogSort::Popularity => CatalogSortKey::Title(String::new()),
    }
}

fn cmp_catalog_sort_key(a: &CatalogSortKey, b: &CatalogSortKey) -> CmpOrdering {
    match (a, b) {
        (CatalogSortKey::Title(x), CatalogSortKey::Title(y)) => x.cmp(y),
        (CatalogSortKey::AddedAt(x), CatalogSortKey::AddedAt(y)) => x.cmp(y),
        (CatalogSortKey::Rating(x), CatalogSortKey::Rating(y)) => match (x, y) {
            (Some(u), Some(v)) => u.total_cmp(v),
            (Some(_), None) => CmpOrdering::Less,
            (None, Some(_)) => CmpOrdering::Greater,
            (None, None) => CmpOrdering::Equal,
        },
        (CatalogSortKey::ReleaseDate(x), CatalogSortKey::ReleaseDate(y)) => match (x, y) {
            (Some(u), Some(v)) => u.cmp(v),
            (Some(_), None) => CmpOrdering::Less,
            (None, Some(_)) => CmpOrdering::Greater,
            (None, None) => CmpOrdering::Equal,
        },
        // Keys are built from one `sort` for the whole page, so mismatched variants
        // cannot occur; treat them as equal rather than inventing an order.
        _ => CmpOrdering::Equal,
    }
}

/// Decorate-sort-undecorate: each row's key is computed once, the decorated pairs are
/// STABLY sorted (`Vec::sort_by` is stable — ties keep catalog order, exactly as the old
/// comparator sort did; `sort_unstable_by` would not), then undecorated.
fn sort_catalog_rows<'a>(rows: &[&'a MetaPreview], sort: CatalogSort, store: Option<&plx_nuvio_store::Store>) -> Vec<&'a MetaPreview> {
    let mut decorated: Vec<(CatalogSortKey, &MetaPreview)> =
        rows.iter().map(|m| (catalog_sort_key(m, sort, store), *m)).collect();
    decorated.sort_by(|a, b| cmp_catalog_sort_key(&a.0, &b.0));
    decorated.into_iter().map(|(_, m)| m).collect()
}

/// The comparable release date (`YYYY-MM-DD`, else the year) as a string; missing dates sort last.
fn added_at_key(meta: &MetaPreview) -> String {
    format!("{}:{}", meta.type_, meta.id)
}

fn first_seen_added_at(store: Option<&plx_nuvio_store::Store>, meta: &MetaPreview) -> u64 {
    let key = added_at_key(meta);
    let now = now_secs().max(0) as u64;
    match store {
        Some(store) => plx_nuvio_store::added_at::first_seen(store, &key, now),
        None => now,
    }
}

fn added_at_min_keeps(min_added_at: Option<u64>, added_at: u64) -> bool {
    min_added_at.is_none_or(|min| added_at >= min)
}

fn catalog_date_of(meta: &MetaPreview) -> Option<String> {
    let text = meta.release_info.as_deref()?.trim();
    if text.is_empty() {
        return None;
    }
    if let Some(date) = text.get(..10) {
        if date.as_bytes().get(4) == Some(&b'-') && date.as_bytes().get(7) == Some(&b'-') {
            return Some(date.to_string());
        }
    }
    catalog_year_of(meta).map(|year| format!("{year:04}"))
}

/// Merge a catalog's declared genre options with the TMDB baseline, de-duplicating spellings.
fn merged_genres(declared: &[String], series: bool) -> Vec<String> {
    let mut out: Vec<String> = declared
        .iter()
        .filter(|g| !g.trim().is_empty())
        .cloned()
        .collect();
    for genre in tmdb_genres(series) {
        if !out.iter().any(|have| genre_matches(have, genre)) {
            out.push((*genre).to_string());
        }
    }
    out
}

/// Resolve a request's `genre` value against the merged list: a display name stays as it is, a
/// numeric PMS tag id (what a real client sends) maps back to its name, and an unknown value is
/// kept so the in-memory filter still applies instead of silently listing everything.
fn resolve_genre<'a>(genres: &'a [String], raw: &'a str) -> &'a str {
    genres
        .iter()
        .map(String::as_str)
        .find(|genre| genre_matches(genre, raw) || tag_id(genre).to_string() == raw)
        .unwrap_or(raw)
}

/// Split a Stremio content id from its episode suffix: `tmdb:1396:1:2` → (`tmdb:1396`, `:1:2`).
fn split_content_id(id: &str) -> (&str, &str) {
    let base = plx_stremio::addons::content_level_id(id);
    if base.is_empty() || base == id {
        return (id, "");
    }
    match id.strip_prefix(base.as_str()) {
        Some(suffix) => (&id[..base.len()], suffix),
        None => (id, ""),
    }
}

/// The TMDB number in `tmdb:603`, or `None` for an id an addon already understands (`tt…`, `kitsu…`).
fn tmdb_content_number(id: &str) -> Option<u64> {
    id.strip_prefix("tmdb:")?.parse().ok().filter(|n| *n > 0)
}

/// `tt` followed by digits — the id form IMDb, Stremio addons and Nuvio's account share.
fn is_imdb_id(id: &str) -> bool {
    id.len() > 2 && id.starts_with("tt") && id[2..].bytes().all(|b| b.is_ascii_digit())
}

/// The season and episode an episode id ends in (`tt0944947:1:2`). `None` when it carries no such
/// tail (a bare series or film id).
fn episode_numbers(video_id: &str) -> (Option<i64>, Option<i64>) {
    let mut parts = video_id.rsplit(':');
    let episode = parts.next().and_then(|s| s.parse::<i64>().ok());
    let season = parts.next().and_then(|s| s.parse::<i64>().ok());
    match (season, episode) {
        (Some(s), Some(e)) if s >= 0 && e > 0 => (Some(s), Some(e)),
        _ => (None, None),
    }
}

/// The Stremio id addons know a synthetic related ratingKey by (`tmdb:603`), if it is synthetic.
fn translate_to_stremio_id(rk: RatingKey) -> Option<String> {
    rk.synthetic_show_tmdb_id()
        .or_else(|| rk.synthetic_tmdb_id())
        .map(|tmdb_id| format!("tmdb:{tmdb_id}"))
}

fn resolve_imdb_id(rk: RatingKey, client: &TmdbClient) -> Option<String> {
    if let Some(tmdb_id) = rk.synthetic_show_tmdb_id() {
        return client.tv_external_ids(tmdb_id).ok().flatten();
    }
    rk.synthetic_tmdb_id().and_then(|tmdb_id| client.movie_external_ids(tmdb_id).ok().flatten())
}

/// The addon identity of a synthetic related key, or `None` for a real one. This is the fallback
/// for every route that needs an `Ident`: a synthetic key is never written to `keys.tsv`, so
/// `Keys::ident` cannot resolve it.
fn synthetic_ident(rk: RatingKey) -> Option<Ident> {
    let id = translate_to_stremio_id(rk)?;
    let type_ = if rk.synthetic_show_tmdb_id().is_some() {
        "series"
    } else {
        "movie"
    };
    Some(Ident::Title {
        type_: type_.into(),
        id,
    })
}

/// The catalog-reading state, grouped: the in-memory per-catalog windows, the
/// durable catalog-page cache (keyed by `ns`, which changes with the addon set
/// and manifest declarations so a configuration change can never read a stale
/// row), the Home shelf list, and the full browse list (**every
/// `/hubs/nuvio/{i}` index is an index into `browse`**, so Home and
/// Recommended must both build rows from it). Methods stay on `Shim` this
/// slice (they need its backend/permits/hold); this struct owns only state.
struct CatalogState {
    windows: Mutex<HashMap<(String, Option<String>), Arc<Mutex<CatalogCache>>>>,
    durable: crate::shim_catalog_cache::CatalogCache,
    ns: std::sync::RwLock<String>,
    list: Mutex<Option<(Instant, Vec<CatalogInfo>)>>,
    browse: Mutex<Option<(Instant, Vec<CatalogInfo>)>>,
}

impl CatalogState {
    fn new(store: Option<Arc<plx_nuvio_store::Store>>, initial_ns: String) -> Self {
        CatalogState {
            windows: Mutex::new(HashMap::new()),
            durable: crate::shim_catalog_cache::CatalogCache::open(store),
            ns: std::sync::RwLock::new(initial_ns),
            list: Mutex::new(None),
            browse: Mutex::new(None),
        }
    }
}

/// One catalog window's cache. Readers answer from `rows` under a bounded wait; the network work
/// is done by one [`Shim::fill_catalog`] worker at a time (`filling`), which never holds this lock
/// across a fetch, so a request can always take the rows that have already landed.
struct CatalogCache {
    at: Instant,
    rows: Vec<MetaPreview>,
    exhausted: bool,
    /// One fill at a time; waiters sleep on `cv` and are woken when it ends.
    filling: bool,
    /// a revalidation replaces the rows from page 0 instead of appending to
    /// them. The old rows stay visible until the new ones land, so a stale shelf never blanks
    /// while it refreshes.
    refreshing: bool,
    /// A failed fill is not retried before this instant.
    retry_at: Option<Instant>,
    /// Wakes the readers waiting for this fill. Behind an `Arc` so a waiter can hold it while it
    /// hands its guard to `wait_timeout` (the same guard cannot also carry the borrow).
    cv: Arc<Condvar>,
}

/// RAII turn of the catalog-fill parallelism permits ([`Shim::acquire`]): dropping it — normally
/// at the fill's publish point, or by unwinding out of a panicking backend fetch — returns the
/// permit, exactly as `shim_flight::Flight::Claim` releases its key on drop. Without the guard a
/// backend panic leaked one of the eight permits; eight panics wedged every later fill.
pub(crate) struct CatalogPermit<'a> {
    shim: &'a Shim,
}

impl Drop for CatalogPermit<'_> {
    fn drop(&mut self) {
        self.shim.release();
    }
}

/// Rows a subtitle search may return. The page's language filter usually leaves far fewer; the
/// cap keeps one answer from minting thousands of `/library/streams/{id}` keys.
const SUBTITLE_SEARCH_MAX: usize = 60;
/// Installs remembered per item, and items remembered, so a long session cannot grow either map
/// without bound. The newest install is the one a later play starts with.
const INSTALLED_SUBS_PER_ITEM: usize = 20;
const INSTALLED_SUB_ITEMS: usize = 128;

/// One candidate the Search page returned, remembered by the id its key names: the install `PUT`
/// carries only `/library/streams/{id}`, so this is how it learns what it is attaching.
#[derive(Clone, Debug)]
struct SearchSub {
    id: i64,
    lang: String,
    title: String,
}

/// Everything `shim_media::rank`'s output depends on besides the slot's raw
/// streams. A cached ranking is reused only on an exact match of all of it:
/// `generation`/`len` cover the raw list (see [`SlotState::land_batch`]), and
/// the rest are the per-call rank parameters. `engine_available` matters
/// because `playable_url` turns a file-indexed torrent into a `torrent:` marker
/// only when the engine will serve it; the engine latches via `OnceLock`, so
/// this is stable after first use, but keying it costs nothing.
#[derive(Clone, PartialEq)]
struct RankKey {
    generation: u64,
    len: usize,
    runtime_secs: Option<u32>,
    torrent_server: Option<String>,
    engine_available: bool,
    audio_ok: Vec<String>,
}

/// The ranked result for one [`RankKey`]. Promotions (selected / remembered
/// source) are applied by `ranked` AFTER this, per call, so they never enter
/// or mutate the cache; a hit clones these entries (at most `MAX_STREAMS`,
/// versus classifying up to ~999 raw streams plus the old O(n²) index
/// recovery), which is still far below a re-rank.
struct RankCache {
    key: RankKey,
    ranked: Vec<Classified>,
}

#[derive(Default)]
struct SlotState {
    /// Arrival order — a Part id names a stream by its position HERE, which never changes while the
    /// slot lives, however the ranking moves as later addons answer.
    streams: Vec<Stream>,
    /// Bumped only when a batch actually lands in `streams` (see `land_batch`);
    /// the sole writer paths are the stream thread's batch callback and its
    /// end-of-fetch fallback, both through `land_batch`. Subs, `selected`,
    /// `done` and fault flags never touch it — none of them changes the raw
    /// list the ranking is computed from.
    generation: u64,
    /// The last ranking computed for this slot, keyed by [`RankKey`].
    rank_cache: Option<RankCache>,
    /// How many rankings this slot has computed (cache misses that stored).
    #[cfg(test)]
    rank_computes: usize,
    done: bool,
    /// A stream (arrival index) the user picked; it leads `Media[]`.
    selected: Option<usize>,
    subs: Vec<SubRef>,
    /// Subtitle addons have reported (possibly empty). `ranked` may wait on this so a play does not
    /// start before the sidecars it must auto-enable have arrived.
    subs_done: bool,
    /// A subtitle provider fault: the sidecars present may be partial, and the player should not
    /// read "no subtitles" from it.
    subs_faulted: bool,
    /// At least one stream addon failed to answer. Rows that did arrive are still shown, but the
    /// answer is partial, never presented as the final word on what is available.
    faulted: bool,
    answered: usize,
    asked: usize,
    /// When this slot may be re-asked. `Some` for a fault (short backoff) and for a genuine empty
    /// answer (short TTL); `None` for rows that are kept for the full [`STREAM_TTL`].
    retry_at: Option<Instant>,
    /// When the streams thread actually STARTED its fetch — after the permit gate, not at
    /// slot creation. The slot's `started` (creation) still governs TTL freshness, but a
    /// fetch that queued behind catalog permits for most of its deadline window once made
    /// decision reads refuse "still discovering" until the queued fetch finally ran: the
    /// wait in `ranked` is anchored here, so queue time is not charged to the fetch.
    fetch_started: Option<Instant>,
}

impl SlotState {
    /// Land one fetched batch in arrival order, capped at the Part-id space.
    /// The generation bumps only when at least one stream actually lands: an
    /// empty batch (or a full slot) leaves the raw list — and any cached
    /// ranking of it — valid.
    fn land_batch(&mut self, batch: impl IntoIterator<Item = Stream>) {
        let room = (PART_STRIDE as usize - 1).saturating_sub(self.streams.len());
        let before = self.streams.len();
        self.streams.extend(batch.into_iter().take(room));
        if self.streams.len() != before {
            self.generation += 1;
        }
    }
}

/// What a ranked read tells the caller beyond the rows themselves. Faults are a first-class
/// answer so the picker can offer an explicit retry instead of showing a blank menu.
struct Ranked {
    streams: Vec<(usize, Classified)>,
    subs: Vec<SubRef>,
    done: bool,
    subs_done: bool,
    subs_faulted: bool,
    faulted: bool,
    /// A fault with no rows at all: the provider failed, the title was not proven to have none.
    failed: bool,
    retry_after_ms: u32,
}

/// Stream/subtitle session state, grouped: the per-title stream slots, the
/// bounded subtitle-URL and resolved-marker maps (sequence-stamped, hits
/// refresh so the playing item is never the eviction victim), the Search
/// page's handed-out candidates and installed sidecar subtitles, and the
/// subtitle id counter. Session-scoped by design — nothing here persists.
/// Methods stay on `Shim` this slice; this struct owns only state.
struct StreamState {
    streams: Mutex<HashMap<RatingKey, Arc<StreamSlot>>>,
    /// Subtitle stream id -> download URL, bounded à [`SUB_URL_MAX`].
    sub_urls: Mutex<HashMap<i64, (u64, String)>>,
    /// The candidates the Search page has handed out, by the id their key names.
    search_subs: Mutex<HashMap<i64, SearchSub>>,
    /// Subtitles the viewer installed from the Search page, by rating key.
    installed_subs: Mutex<HashMap<RatingKey, Vec<SearchSub>>>,
    /// Torrent markers resolved on a streaming server (`/create`), by marker +
    /// ratingKey, bounded à [`RESOLVED_URL_MAX`].
    resolved: Mutex<HashMap<(RatingKey, String), (u64, String)>>,
    next_sub: AtomicI64,
}

impl StreamState {
    fn new() -> Self {
        StreamState {
            streams: Mutex::new(HashMap::new()),
            sub_urls: Mutex::new(HashMap::new()),
            search_subs: Mutex::new(HashMap::new()),
            installed_subs: Mutex::new(HashMap::new()),
            resolved: Mutex::new(HashMap::new()),
            next_sub: AtomicI64::new(900_000_000),
        }
    }
}

struct StreamSlot {
    started: Instant,
    state: Mutex<SlotState>,
    cv: Condvar,
}

/// The catalog declarations and namespace installed for one Nuvio profile. Written to the one redb
/// store when a profile's addon set lands, so a later switch can paint that profile's durable rows
/// without asking the still-live backend (which describes the outgoing profile until the new set
/// lands). `home` is the shelf list; `browse` is the full numbered list `/hubs/nuvio/{i}` indexes.
// reused from the durable store instead of wiping every profile's catalog rows on
// an addon change — the old fork re-fetched every shelf after each profile pick.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
struct ProfileCatalogs {
    namespace: String,
    home: Vec<CatalogInfo>,
    browse: Vec<CatalogInfo>,
}

/// The profile-switch/sign-in hold's one locked state: whether it is up, the target profile slot
/// it serves, its cached catalog override, and the two generations that identify it. Readers take
/// one [`HoldSnapshot`] under this lock instead of reading a flag and then a profile/override —
/// the old flag-then-profile reads could pair a live flag with the NEXT hold's target (or a
/// just-cleared zero) when a release and re-raise landed between the two loads.
///
/// `hold_gen` is the hold's own identity: bumped only when a hold is raised, it is what the
/// watchdog, the armed watch-pull release, and `finish_hold_pull` compare. It is deliberately
/// separate from `catalog_gen`, which keeps its client-visibility meaning (every fill landing
/// moves it, hold or not): a fill landing mid-hold must never stale an armed pull or let an old
/// watchdog release a newer hold. `pull_gen` is the `hold_gen` whose deferred release the
/// account watch pull still owes (`u64::MAX` = none pending).
struct HoldState {
    in_flight: bool,
    profile: u32,
    override_catalogs: Option<ProfileCatalogs>,
    hold_gen: u64,
    pull_gen: u64,
}

/// One locked copy of [`HoldState`] (the override cloned so no lock is held across the durable
/// reads or row builds that consume it).
#[derive(Clone, Default)]
struct HoldSnapshot {
    in_flight: bool,
    profile: u32,
    override_catalogs: Option<ProfileCatalogs>,
    /// Carried for completeness (the armed pull's generation is `pull_gen`); read by tests.
    #[allow(dead_code)]
    hold_gen: u64,
    /// The armed pull's generation; read by tests (production reads `HoldState` directly).
    #[allow(dead_code)]
    pull_gen: u64,
}

impl Default for HoldState {
    fn default() -> Self {
        HoldState {
            in_flight: false,
            profile: 0,
            override_catalogs: None,
            hold_gen: 0,
            pull_gen: u64::MAX,
        }
    }
}

impl HoldState {
    fn snapshot(&self) -> HoldSnapshot {
        HoldSnapshot {
            in_flight: self.in_flight,
            profile: self.profile,
            override_catalogs: self.override_catalogs.clone(),
            hold_gen: self.hold_gen,
            pull_gen: self.pull_gen,
        }
    }

    /// End the hold in place: no target, no override, no pull owed. The generation is left
    /// untouched — the next raise moves it, which is what makes a stale watchdog inert.
    fn clear(&mut self) {
        self.in_flight = false;
        self.profile = 0;
        self.override_catalogs = None;
        self.pull_gen = u64::MAX;
    }
}

/// One account pull's key-table snapshot + canonicalisation memo (see
/// `Shim::pull_key_scan`): idents cloned once per pull instead of once per
/// unbound row, each distinct id canonicalised at most once per pull, and
/// keys interned mid-pull registered so later rows in the other id form
/// still find them. Single-threaded by construction (the pull worker owns
/// it); the RefCells are borrow discipline, not synchronization.
struct PullKeyScan {
    idents: std::cell::RefCell<Vec<(RatingKey, Ident)>>,
    title_canon: std::cell::RefCell<HashMap<(String, String), Option<String>>>,
    video_canon: std::cell::RefCell<HashMap<String, String>>,
}

impl PullKeyScan {
    fn new(idents: Vec<(RatingKey, Ident)>) -> Self {
        PullKeyScan {
            idents: std::cell::RefCell::new(idents),
            title_canon: std::cell::RefCell::new(HashMap::new()),
            video_canon: std::cell::RefCell::new(HashMap::new()),
        }
    }

    fn note_interned(&self, key: RatingKey, ident: Ident) {
        self.idents.borrow_mut().push((key, ident));
    }

    fn with_idents<R>(&self, f: impl FnOnce(&[(RatingKey, Ident)]) -> R) -> R {
        f(&self.idents.borrow())
    }

    fn title_canon(&self, shim: &Shim, type_: &str, id: &str) -> Option<String> {
        let memo_key = (type_.to_string(), id.to_string());
        if let Some(hit) = self.title_canon.borrow().get(&memo_key) {
            return hit.clone();
        }
        let value = shim.canonical_account_id(type_, id);
        self.title_canon.borrow_mut().insert(memo_key, value.clone());
        value
    }

    fn video_canon(&self, shim: &Shim, video: &str) -> String {
        if let Some(hit) = self.video_canon.borrow().get(video) {
            return hit.clone();
        }
        let value = shim.canonical_video_id(video);
        self.video_canon.borrow_mut().insert(video.to_string(), value.clone());
        value
    }
}

/// A PlayQueue the shim handed out, kept so `GET /playQueues/{id}` can answer the windowed
/// predecessor read the player makes when a queue starts at the selected row. Rows already carry
/// their `playQueueItemID`; the selected id is kept beside them so the GET can echo the same queue
/// identity the POST published.
#[derive(Clone)]
struct StoredPlayQueue {
    rows: Vec<Value>,
    selected_item_id: i64,
}

/// Shim-built rows and maps handed out by one request for a following
/// request to re-read cheaply, grouped: the last card built per ratingKey
/// (a listing read re-asks for it instead of resolving addon `meta` + TMDB
/// per card), the last play queues a POST published (the windowed GET
/// echoes the same queue identity), the rows of the last filmography
/// served (the batched caption read follows it), and the proxy-poster ->
/// original fallbacks `/photo` reads (written beside the cards in the
/// preview path). All bounded session memos — a cleared or evicted entry
/// is simply re-resolved the old way. Methods stay on `Shim` this slice;
/// this struct owns only state.
struct HandoffState {
    cards: Mutex<HashMap<RatingKey, Value>>,
    play_queues: Mutex<HashMap<i64, StoredPlayQueue>>,
    credit_rows: Mutex<Vec<Value>>,
    poster_fallbacks: Mutex<HashMap<String, String>>,
}

impl HandoffState {
    fn new() -> Self {
        HandoffState {
            cards: Mutex::new(HashMap::new()),
            play_queues: Mutex::new(HashMap::new()),
            credit_rows: Mutex::new(Vec::new()),
            poster_fallbacks: Mutex::new(HashMap::new()),
        }
    }
}

/// TMDB-sourced session caches, grouped: TMDB recommendation movies kept
/// under their synthetic fallback keys (sequence-bounded; a hit refreshes
/// the entry's sequence via the shared `map_seq`, an evicted entry is
/// rebuilt by `tmdb_synthetic_row` on its next ask), the memoized rebuilds
/// of synthetic TMDB rows (15-minute TTL, 256 entries, failures never
/// memoized) and its test seam, the TMDB franchises a detail page showed
/// a collection shelf for (its page's three routes read from here), and
/// the settled `tmdb:` -> IMDb-id answers (`None` is a settled miss).
/// Methods stay on `Shim` this slice; this struct owns only state.
struct TmdbState {
    tmdb_fallbacks: Mutex<HashMap<RatingKey, (u64, TmdbMovie)>>,
    synthetic_rows: Mutex<HashMap<RatingKey, (Instant, Value)>>,
    /// Test seam for the synthetic-row fetch: counts fetches and answers a
    /// fixed row instead of calling TMDB, so a `/photo` test can prove the
    /// memo (one fetch per ratingKey, however many `/photo` requests).
    #[cfg(test)]
    synthetic_tmdb_seam: Mutex<Option<(Arc<std::sync::atomic::AtomicUsize>, Value)>>,
    collections: Mutex<HashMap<u64, TmdbCollection>>,
    imdb_ids: Mutex<HashMap<(String, String), Option<String>>>,
}

impl TmdbState {
    fn new() -> Self {
        TmdbState {
            tmdb_fallbacks: Mutex::new(HashMap::new()),
            synthetic_rows: Mutex::new(HashMap::new()),
            #[cfg(test)]
            synthetic_tmdb_seam: Mutex::new(None),
            collections: Mutex::new(HashMap::new()),
            imdb_ids: Mutex::new(HashMap::new()),
        }
    }
}

/// Test-only remembered-torrent warm state: the spawn counter the warm
/// tests pin. Production keeps no dedup state (see
/// `warm_remembered_torrent`): every warm call spawns, as in v0.1.2.
struct TorrentWarmState {
    /// `p2p-warm` threads spawned in tests (production never reads it).
    #[cfg(test)]
    torrent_warm_spawns: std::sync::atomic::AtomicUsize,
}

impl TorrentWarmState {
    fn new() -> Self {
        TorrentWarmState {
            #[cfg(test)]
            torrent_warm_spawns: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}

pub struct Shim {
    backend: Arc<dyn Backend>,
    cfg: Config,
    /// Live TV sessions opened through the addon-backed guide (`shim_livetv`): the stream's
    /// request headers and the segments its last playlist named.
    live: Mutex<crate::shim_livetv::LiveSessions>,
    keys: Keys,
    /// The account-watch mirror state: watch rows, push throttle, durable
    /// outbox and the timeline queue (see `WatchSync`).
    pub(crate) watch_sync: WatchSync,
    /// Live count of this shim's detached worker threads (pulls, fills, hubs,
    /// warms, the timeline and facts workers), drained bounded by
    /// [`Shim::shutdown_workers`] at `Handle::shutdown`.
    workers: Arc<crate::shim_store::WorkerCount>,
    /// The addon metas this session has fetched, with the last few hours persisted beside the key
    /// table so a restart does not make the first detail open cold.
    metas: Arc<MetaCache>,
    /// Everything the detail page takes from TMDB — the cast and trailer `enrich_row` writes and
    /// the `More Like This`/franchise data `related_hub` builds — persisted so a restart does not
    /// pay for it again.
    enrich: Arc<EnrichCache>,
    /// Last play-read TMDB attempt per title (`fill_play_roles`'s network leg):
    /// a failing TMDB is retried at most once a minute per title, never per play.
    role_fill_attempts: Mutex<HashMap<(String, String), Instant>>,
    /// This shim's own facts-fill handle (see `shim_facts::FactsFill`): card rows ask it for
    /// a missing runtime/rating off the request path, and `addons_changed` resets its seen
    /// set. Owned per shim — there is no process-global worker — and under `cfg(test)` a
    /// disabled handle, so no test shim spawns a thread or calls a backend from the fill.
    facts: Arc<crate::shim_facts::FactsFill>,
    /// subtitle candidates, cached in the one store. Faults stay in memory so a
    /// provider outage is never persisted as "no subtitles for this title".
    subtitle_cache: Arc<crate::shim_subtitle_cache::SubtitleCache>,
    /// the provider roles the shim saw at construction. The boot path re-applies the
    /// same set and calls `addons_changed()` before the first read; clearing there threw away the
    /// meta rows the durable cache had just loaded. Only a real change may drop the caches, and
    /// only the cache a moved role owns.
    addons_fp: Mutex<Option<crate::shim_backend::AddonRoles>>,
    /// One addon-meta fetch per `(type, id)` at a time: the focus prefetch and the detail click
    /// it was warming would otherwise each ask the addon for the same title.
    meta_flight: crate::shim_flight::Flight,
    /// Catalog windows, durable pages, namespace and browse/shelf lists
    /// (see `CatalogState`).
    catalog_state: CatalogState,
    /// Cards, play queues, filmography rows and poster fallbacks handed out
    /// by one request for the next to re-read (see `HandoffState`).
    handoff_state: HandoffState,
    /// Stream slots, subtitle URLs/candidates and resolved torrent markers
    /// (see `StreamState`).
    stream_state: StreamState,
    /// TMDB-sourced session caches (see `TmdbState`).
    tmdb_state: TmdbState,
    /// One monotonic counter stamping every bounded session map's entries (`sub_urls`,
    /// `tmdb_fallbacks`, `resolved`): each map only orders its OWN entries, so one shared
    /// sequence suffices and no per-map counter can drift. It stays on `Shim` because it
    /// stamps maps in both `StreamState` and `TmdbState`; either owner would make the
    /// other group's inserts reach across.
    map_seq: AtomicU64,
    permits: (Mutex<usize>, Condvar),
    /// Real stream metadata from the app's FFmpeg (installed at boot; absent on the host bin).
    pub probes: crate::shim_probe::ProbeCache,
    /// All trailer publish/resolve state (reach, parts, rows, dash manifests,
    /// caches, resolver). See `shim_trailer::TrailerState` for the per-field
    /// rationale that used to live here.
    trailers: crate::shim_trailer::TrailerState,
    /// Test-only torrent-warm spawn counter (see `TorrentWarmState`).
    #[cfg_attr(not(test), allow(dead_code))]
    torrent_warm_state: TorrentWarmState,
    /// SkipDB outro timestamps, warmed off the metadata path and cached for the
    /// process. A chapter from the file always wins; this is the fallback for chapter-less rips.
    skipdb: crate::shim_credits::CreditsCache,
    /// IntroDB intro/recap/outro segments, warmed off the metadata path and cached for the
    /// process. It supplies the kinds a file's chapter names did not; a named chapter still wins.
    introdb: crate::shim_introdb::SegmentsCache,
    torrent_server: std::sync::RwLock<Option<String>>,
    /// Whether peer-to-peer streams may be offered at all (see [`Config::p2p_enabled`]). Read by
    /// [`Shim::torrent_server`], so every stream list, pick and resolve that goes through a
    /// streaming server is gated by this one switch.
    p2p_enabled: AtomicBool,
    /// Audio codecs this TV decodes (`devcaps`); empty = unknown, rank on video alone.
    audio_codecs: std::sync::RwLock<Vec<String>>,
    /// A monotonic count of changes the client should re-read: the addon set was replaced, a
    /// profile's resume points merged, or a boot warm filled the catalog caches. The app polls
    /// this once a frame (a worker may not touch the dispatcher) and refetches Home when it moves.
    /// Unlike a boolean it cannot lose a change that lands between two frames.
    content_gen: Arc<AtomicU64>,
    /// A monotonic count of catalog fills that landed rows after a section listing answered with a
    /// partial window. Separate from [`Shim::content_gen`]: Home re-reads on that one, and a fill
    /// for the library must not repaint every Home shelf. The app re-lists a holed section when
    /// this moves ([`Shim::catalog_generation`]).
    catalog_gen: AtomicU64,
    /// A monotonic count of REAL addon-set changes (the roles fingerprint in
    /// `addons_changed` actually moved: a profile switch installing its set, a Settings
    /// toggle). Separate from `content_gen`, which also moves on watch merges and boot
    /// warms: the Live TV lineup is built from the catalogs, so its re-discovery rides this
    /// one and only this one ([`Shim::addon_generation`]).
    addon_gen: AtomicU64,
    /// Catalog hub threads spawned by `catalog_hubs` (counted so a test can prove a
    /// fully-cached repaint spawns none; one relaxed increment per spawn).
    catalog_spawns: AtomicU64,
    /// The profile-switch/sign-in hold as one locked state (see [`HoldState`]): raised at a
    /// switch/sign-in request and cleared only when the incoming addon set lands. While up,
    /// catalog/hub reads may only use the incoming profile's cached data — the live backend
    /// still describes the outgoing profile. The hold's `hold_gen` is its own identity for the
    /// watchdog and the deferred watch-pull release; `catalog_gen` above keeps its separate
    /// client-visibility meaning. The target profile's catalog view inside the state is
    /// captured from redb at the switch request (`None` = nothing cached: hub reads then wait
    /// for the hold to clear, see [`Shim::await_switch_hold_for_hubs`], instead of answering a
    /// successful empty page). Profile-scoped reads during the hold use the state's target
    /// slot instead of the still-outgoing active watch state: resume rows come from
    /// `WatchState::in_progress_for`, My List from the profile's durable row. Zero means "no
    /// target" and keeps every hold read empty. Cleared with the hold itself.
    hold_state: Mutex<HoldState>,
    /// Paired with the hold state so a `/hubs` reader can sleep until the hold clears
    /// without polling. [`Shim::release_switch_hold`] is the one place that signals it.
    switch_hold_gate: (Mutex<()>, Condvar),
    /// Set by [`Shim::bind_self`]: background work started from a `&self` method.
    me: std::sync::OnceLock<std::sync::Weak<Shim>>,
    /// plex.tv's account surface, answered by the Nuvio account (`account.rs`).
    pub account: crate::shim_account::Account,
}

/// One My List title, as the shim can state it: the account's metadata plus the numeric key the
/// shim's key table gives the title. This is the Nuvio backend's counterpart of a discover
/// watchlist row (`/library/sections/watchlist/all`), and the reason the Watchlist does not need a
/// plex.tv credential.
#[derive(Clone, Debug, PartialEq)]
pub struct MyListEntry {
    // Deliberately the bare integer, not `RatingKey`: this row is the shim's
    // public DTO to the app (`watchlist_io` feeds it to
    // `plx_plex::hex_of_rating_key(i64)`), so the newtype stops at this
    // boundary and `my_list_entry` unwraps into it.
    pub rating_key: i64,
    /// Stremio's content type: `movie` or `series`.
    pub type_: String,
    pub id: String,
    pub title: String,
    pub year: Option<i32>,
    /// The addon's `releaseInfo`, used as the title's release date.
    pub release: Option<String>,
    pub rating: Option<f32>,
    /// The shim's poster proxy URL.
    pub thumb: String,
}

pub(crate) fn container(fields: Value) -> Value {
    let mut mc = Map::new();
    mc.insert("size".into(), json!(0));
    mc.insert("allowSync".into(), json!(false));
    mc.insert("identifier".into(), json!("com.plexapp.plugins.library"));
    if let Value::Object(f) = fields {
        for (k, v) in f {
            mc.insert(k, v);
        }
    }
    // `size` is the number of rows in THIS answer. PMS uses it for every list container; in
    // particular `/library/search` wraps hits in `SearchResult`, not `Metadata`.
    for k in ["Metadata", "Directory", "Hub", "SearchResult", "CreditGroup", "Stream"] {
        if let Some(n) = mc.get(k).and_then(Value::as_array).map(Vec::len) {
            mc.insert("size".into(), json!(n));
        }
    }
    json!({ "MediaContainer": Value::Object(mc) })
}

fn ok_empty() -> Response {
    Response::json(&container(json!({})))
}

/// A small stable id for a tag (genre/person) name: PMS tag ids are integers.
fn tag_id(s: &str) -> i64 {
    let mut h: u32 = 0x811c9dc5;
    for b in s.bytes() {
        h ^= u32::from(b);
        h = h.wrapping_mul(0x01000193);
    }
    i64::from(h & 0x7fff_ffff)
}

fn tags(v: &[String], role: bool) -> Value {
    Value::Array(
        v.iter()
            .filter(|s| !s.is_empty())
            .take(20)
            .map(|s| {
                if role {
                    json!({
                        "tag": s, "id": tag_id(s), "role": "",
                        // PMS carries a ready-made filter for a person tag as well as its id.
                        "filter": format!("actor={}", tag_id(s)),
                    })
                } else {
                    json!({"tag": s, "id": tag_id(s)})
                }
            })
            .collect(),
    )
}

fn year_of(s: Option<&str>) -> Option<i64> {
    let s = s?;
    let digits: String = s
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take(4)
        .collect();
    (digits.len() == 4).then(|| digits.parse().ok()).flatten()
}

/// `"142 min"`, `"2h 22min"`, `"45"` → ms.
fn runtime_ms(s: Option<&str>) -> Option<i64> {
    let s = s?.to_lowercase();
    let mut total = 0i64;
    let mut num = String::new();
    let mut any = false;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() {
            num.push(c);
            continue;
        }
        if !num.is_empty() {
            let n: i64 = num.parse().unwrap_or(0);
            num.clear();
            if c == 'h' {
                total += n * 60;
            } else {
                total += n;
            }
            any = true;
        }
    }
    if !num.is_empty() {
        total += num.parse::<i64>().unwrap_or(0);
        any = true;
    }
    (any && total > 0).then_some(total * 60_000)
}

fn date_of(s: Option<&str>) -> Option<String> {
    let s = s?;
    // `get` keeps a multi-byte release string from panicking on a non-char boundary.
    s.get(..10)
        .filter(|date| date.as_bytes().get(4) == Some(&b'-'))
        .map(str::to_string)
}

fn rating_of(s: Option<&str>) -> Option<f64> {
    s?.trim().parse::<f64>().ok().filter(|r| *r > 0.0)
}

fn is_series(type_: &str) -> bool {
    type_ == "series"
}

/// Whether a report is worth an account call: a paused or stopped one always (it is a real
/// change), a playing one at most once per [`WATCH_PUSH_INTERVAL`] — the app reports every few
/// seconds and one call per report would be one per ten seconds for the length of a film.
fn watch_push_due(last: Option<Instant>, settled: bool, now: Instant) -> bool {
    settled || last.is_none_or(|at| now.duration_since(at) >= WATCH_PUSH_INTERVAL)
}

/// One playback timeline report waiting for the timeline worker.
#[derive(Clone)]
struct TimelineReport {
    rk: RatingKey,
    offset_ms: i64,
    duration_ms: i64,
    state: String,
    seq: u64,
    /// The watch state's scrobble generation when this report was submitted.
    /// A scrobble/removal between submit and processing bumps it, and the
    /// worker then drops this report instead of resurrecting the position
    /// the viewer just ended.
    gen: u64,
}

struct TimelineQueueState {
    /// Latest report per ratingKey; a newer report replaces a queued older
    /// one for the same item (the older position is superseded, never lost
    /// in any way a viewer could observe: the newest value is what local
    /// state and the account mirror end at).
    pending: HashMap<RatingKey, TimelineReport>,
    next_seq: u64,
    processing: bool,
    worker_started: bool,
    shutdown: bool,
    // Counters are the instrumentation the coalescing tests assert on; they exist
    // only in test builds (fields and increments alike).
    #[cfg(test)]
    submitted: u64,
    #[cfg(test)]
    coalesced: u64,
    #[cfg(test)]
    processed: u64,
    #[cfg(test)]
    workers_spawned: u64,
}

/// The account-watch mirror's working state, grouped: the local watch state
/// (switched per profile by the watch sink before pulling), the per-item
/// last-mirrored throttle stamps (taken only on a SUCCESSFUL mirror — a
/// failed push queues in the outbox instead), the durable outbox of failed
/// pushes (best-effort convergence; the `remote_stamps` tombstone floor in
/// the watch state stays the correctness backstop), and the single timeline
/// worker's queue (latest-wins coalescing per ratingKey).
pub(crate) struct WatchSync {
    pub(crate) watch: WatchState,
    pushes: Mutex<HashMap<RatingKey, Instant>>,
    outbox: WatchOutbox,
    timeline: Arc<TimelineQueue>,
}

/// Beside-own-state dependencies the watch-mirror path on `WatchSync` needs
/// from the `Shim`: the account it mirrors to (`active_index` feeds every
/// outbox op, the account calls themselves ride on it), whether this boot
/// is synthetic (the synthetic/signed-out refusal every push and drain
/// re-checks), and the content generation a merged pull bumps.
/// Identity resolution (`Shim::nuvio_watch_identity`) stays on the Shim:
/// the wrappers for `push_watched_state`/`delete_account_progress` resolve
/// it past that same refusal and pass it in, so no `&Shim` reaches this
/// state. `push_watch_progress` stays on the Shim for the same reason in
/// mirror image: its identity call sits behind the WatchSync throttle
/// check, so supplying it eagerly would re-run identity resolution (a
/// possible TMDB lookup) on every throttled report, and lazily would
/// duplicate that throttle in the wrapper.
pub(crate) struct WatchSyncDeps<'a> {
    pub account: &'a crate::shim_account::Account,
    pub synthetic: bool,
    pub content_gen: &'a AtomicU64,
}

impl WatchSync {
    fn new(store: Option<Arc<plx_nuvio_store::Store>>, dir: Option<&std::path::Path>) -> Self {
        WatchSync {
            watch: WatchState::open_with_store(store.clone(), dir),
            pushes: Mutex::new(HashMap::new()),
            outbox: WatchOutbox::open_with_store(store),
            timeline: Arc::new(TimelineQueue::default()),
        }
    }
}

impl WatchSync {
    /// Stamp the playing-report throttle for one item (the 512-entry wholesale clear
    /// is unchanged). Called only once a mirror has LANDED — see the field note on
    /// `watch_pushes` — plus the one no-identity branch in `push_watch_progress`,
    /// where there is no RPC to fail and no payload to queue, only an identity
    /// resolution (possibly a TMDB lookup) that must not repeat every few seconds.
    fn stamp_watch_push(&self, rk: RatingKey) {
        let mut pushes = self.pushes.lock().unwrap_or_else(|e| e.into_inner());
        if pushes.len() >= 512 {
            pushes.clear();
        }
        pushes.insert(rk, Instant::now());
    }

    fn outbox_now_ms() -> i64 {
        now_secs().saturating_mul(1000)
    }

    /// Queue a failed progress upsert for a later outbox drain, captured from the
    /// exact entry the immediate push already validated and tried to send.
    fn enqueue_outbox_progress(&self, d: &WatchSyncDeps, entry: &plx_stremio::nuvio::WatchProgress) {
        self.outbox.enqueue(WatchOutboxOp::progress_upsert(
            d.account.active_index(),
            entry.content_id.clone(),
            entry.content_type.clone(),
            entry.video_id.clone(),
            entry.season,
            entry.episode,
            entry.position,
            entry.duration,
            entry.last_watched,
            self.watch.scrobble_generation(),
            Self::outbox_now_ms(),
        ));
    }

    fn enqueue_outbox_progress_delete(
        &self,
        d: &WatchSyncDeps,
        content_id: &str,
        season: Option<i64>,
        episode: Option<i64>,
    ) {
        self.outbox.enqueue(WatchOutboxOp::progress_delete(
            d.account.active_index(),
            content_id.to_string(),
            season,
            episode,
            self.watch.scrobble_generation(),
            Self::outbox_now_ms(),
        ));
    }

    fn enqueue_outbox_watched_push(&self, d: &WatchSyncDeps, item: &plx_stremio::nuvio::WatchedItem) {
        self.outbox.enqueue(WatchOutboxOp::watched_push(
            d.account.active_index(),
            item.content_id.clone(),
            item.content_type.clone(),
            item.title.clone(),
            item.season,
            item.episode,
            item.watched_at,
            self.watch.scrobble_generation(),
            Self::outbox_now_ms(),
        ));
    }

    fn enqueue_outbox_watched_delete(&self, d: &WatchSyncDeps, key: &plx_stremio::nuvio::WatchedKey) {
        self.outbox.enqueue(WatchOutboxOp::watched_delete(
            d.account.active_index(),
            key.content_id.clone(),
            key.season,
            key.episode,
            self.watch.scrobble_generation(),
            Self::outbox_now_ms(),
        ));
    }

    /// Replay a bounded batch of pending outbox ops through the same account calls
    /// the immediate pushes make, with the same synthetic/signed-out refusal. Runs
    /// only on worker threads (the pull's `pmsshim-watch` thread and the timeline
    /// worker after a landed push) — never on an HTTP or frame thread; the drain
    /// itself holds no locks across the RPCs (see `WatchOutbox::drain_due`). Delivery
    /// is best-effort convergence: the `remote_stamps` tombstone floor stays the
    /// backstop for anything dropped past the outbox bounds.
    fn drain_watch_outbox(&self, d: &WatchSyncDeps) {
        // Same synthetic/signed-out refusal as every immediate push: a synthetic boot
        // never writes the household's viewing record, signed out there is no account.
        if d.synthetic || !d.account.signed_in() {
            return;
        }
        let profile = d.account.active_index();
        let gen = self.watch.scrobble_generation();
        let account = d.account;
        let mut apply = |op: &WatchOutboxOp| -> Result<(), ()> {
            let result = match op.kind {
                WatchOutboxKind::ProgressUpsert => {
                    account.push_watch_progress(&[plx_stremio::nuvio::WatchProgress {
                        content_id: op.content_id.clone(),
                        content_type: op.content_type.clone(),
                        video_id: op.video_id.clone(),
                        season: op.season,
                        episode: op.episode,
                        position: op.position_ms,
                        duration: op.duration_ms,
                        last_watched: op.last_watched_ms,
                    }])
                }
                WatchOutboxKind::ProgressDelete =>
                    account.delete_watch_progress(&[op.key.clone()]),
                WatchOutboxKind::WatchedPush => {
                    account.push_watched_items(&[plx_stremio::nuvio::WatchedItem {
                        content_id: op.content_id.clone(),
                        content_type: op.content_type.clone(),
                        title: op.title.clone(),
                        season: op.season,
                        episode: op.episode,
                        watched_at: op.watched_at_ms,
                    }])
                }
                WatchOutboxKind::WatchedDelete => {
                    account.delete_watched_items(&[plx_stremio::nuvio::WatchedKey {
                        content_id: op.content_id.clone(),
                        season: op.season,
                        episode: op.episode,
                    }])
                }
            };
            match result {
                Ok(()) => Ok(()),
                Err(error) => {
                    let status = match error {
                        plx_stremio::model::Error::Status(s) => s,
                        _ => 0,
                    };
                    plx_stremio::nuvio::log_account_event(&format!(
                        "nuvio account: watch outbox {:?} replay failed status={status}",
                        op.kind
                    ));
                    Err(())
                }
            }
        };
        let report = self.outbox.drain_due(
            Self::outbox_now_ms(),
            profile,
            gen,
            WATCH_OUTBOX_DRAIN_BATCH,
            &mut apply,
        );
        if report.delivered > 0 {
            plx_stremio::nuvio::log_account_event(&format!(
                "nuvio account: watch outbox delivered {} op(s) ({} attempted, {} failed, {} dropped)",
                report.delivered, report.attempted, report.failed, report.dropped
            ));
        }
    }

    /// Mirror a manual scrobble to the account's watched history: mark-watched
    /// pushes `sync_push_watched_items`, mark-unwatched deletes them. Built
    /// from exactly the identity the progress push binds
    /// (`nuvio_watch_identity`), so a title is never sent in a raw local id
    /// form when its IMDb id resolves — and the same account-key bind lands,
    /// so a later pull in either id form finds this key first. The local
    /// scrobble has already landed when this runs; a failure queues in the
    /// watch outbox for a later drain, like the progress push. A whole
    /// series/season scrobble arrives as its leaf episode keys and pushes
    /// one item per episode.
    ///
    /// Either mark also deletes the account's resume row for the leaf: the
    /// local scrobble clears the resume point (`offset_ms == 0`) in both
    /// directions, and leaving the server row in place made the next pull
    /// its only defence — a stamp comparison across clocks that a skewed
    /// stamp lost, resurrecting the card (mark-watched) or the resume point
    /// (mark-unwatched) after relaunch. The delete is arrival-ordered on the
    /// server, so only a genuinely later push from another device recreates
    /// the row. A failed delete queues in the outbox; the local tombstone floor
    /// (`remote_stamps`) still beats the pre-mark row's stamp meanwhile.
    /// `keys` and `identities` are aligned: the Shim wrapper resolves each
    /// key's identity (past the same synthetic/signed-out refusal re-checked
    /// here) and passes it in, so identity resolution stays on the Shim.
    fn push_watched_state(
        &self,
        d: &WatchSyncDeps,
        keys: &[RatingKey],
        identities: Vec<Option<AccountIdentity>>,
        watched: bool,
    ) {
        // Same synthetic/signed-out refusal as the progress push: a synthetic
        // boot never writes the household's viewing record.
        if d.synthetic || !d.account.signed_in() {
            return;
        }
        let mut items: Vec<plx_stremio::nuvio::WatchedItem> = Vec::new();
        let mut delete_keys: Vec<plx_stremio::nuvio::WatchedKey> = Vec::new();
        let mut progress_keys: Vec<String> = Vec::new();
        // The (content_id, season, episode) behind each progress key, so a failed
        // batch delete can queue one outbox op per leaf with its full identity.
        let mut progress_identities: Vec<(String, Option<i64>, Option<i64>)> = Vec::new();
        let mut binds: Vec<(String, String, RatingKey)> = Vec::new();
        for (rk, identity) in keys.iter().copied().zip(identities) {
            let Some(identity) = identity else {
                continue;
            };
            binds.push((identity.content_id.clone(), identity.video_id.clone(), rk));
            progress_keys.push(plx_stremio::nuvio::watch_progress_key(
                &identity.content_id,
                identity.season,
                identity.episode,
            ));
            progress_identities.push((identity.content_id.clone(), identity.season, identity.episode));
            if watched {
                items.push(plx_stremio::nuvio::WatchedItem {
                    content_id: identity.content_id,
                    content_type: identity.content_type.into(),
                    title: None,
                    season: identity.season,
                    episode: identity.episode,
                    watched_at: now_secs() * 1000,
                });
            } else {
                delete_keys.push(plx_stremio::nuvio::WatchedKey {
                    content_id: identity.content_id,
                    season: identity.season,
                    episode: identity.episode,
                });
            }
        }
        if binds.is_empty() {
            return;
        }
        self.watch.bind_account_keys(&binds);
        let profile = d.account.active_index();
        let (result, what) = if watched {
            (d.account.push_watched_items(&items), "watched push")
        } else {
            (d.account.delete_watched_items(&delete_keys), "watched delete")
        };
        match result {
            Ok(()) => {
                // Landed: any queued watched op for these leaves is superseded.
                if watched {
                    for item in &items {
                        let key = plx_stremio::nuvio::watch_progress_key(
                            &item.content_id,
                            item.season,
                            item.episode,
                        );
                        self.outbox.remove_watched(profile, &key);
                    }
                } else {
                    for key in &delete_keys {
                        let watched_key = plx_stremio::nuvio::watch_progress_key(
                            &key.content_id,
                            key.season,
                            key.episode,
                        );
                        self.outbox.remove_watched(profile, &watched_key);
                    }
                }
            }
            Err(error) => {
                let status = match error {
                    plx_stremio::model::Error::Status(s) => s,
                    _ => 0,
                };
                plx_stremio::nuvio::log_account_event(&format!(
                    "nuvio account: {what} failed status={status}"
                ));
                if watched {
                    for item in &items {
                        self.enqueue_outbox_watched_push(d, item);
                    }
                } else {
                    for key in &delete_keys {
                        self.enqueue_outbox_watched_delete(d, key);
                    }
                }
            }
        }
        // End the account resume rows too (see the fn doc): one delete per leaf
        // key, chunked by the account call, queued in the outbox on failure.
        match d.account.delete_watch_progress(&progress_keys) {
            Ok(()) => {
                for progress_key in &progress_keys {
                    self.outbox.remove_progress(profile, progress_key);
                }
            }
            Err(error) => {
                let status = match error {
                    plx_stremio::model::Error::Status(s) => s,
                    _ => 0,
                };
                plx_stremio::nuvio::log_account_event(&format!(
                    "nuvio account: scrobble progress delete failed status={status}"
                ));
                for (content_id, season, episode) in &progress_identities {
                    self.enqueue_outbox_progress_delete(d, content_id, *season, *episode);
                }
            }
        }
    }

    /// Delete one resume point from the account (Continue Watching removal).
    /// The local clear and its tombstone stamp have already landed and stand
    /// regardless of this call's outcome; a failure queues in the watch outbox
    /// for a later drain, and the tombstone still stops the stale pull row
    /// meanwhile. The progress key is built from the same identity the push used.
    fn delete_account_progress(
        &self,
        d: &WatchSyncDeps,
        identity: Option<AccountIdentity>,
    ) {
        if d.synthetic || !d.account.signed_in() {
            return;
        }
        let Some(identity) = identity else {
            return;
        };
        let progress_key = plx_stremio::nuvio::watch_progress_key(
            &identity.content_id,
            identity.season,
            identity.episode,
        );
        let profile = d.account.active_index();
        match d.account.delete_watch_progress(&[progress_key.clone()]) {
            Ok(()) => {
                self.outbox.remove_progress(profile, &progress_key);
            }
            Err(error) => {
                let status = match error {
                    plx_stremio::model::Error::Status(s) => s,
                    _ => 0,
                };
                plx_stremio::nuvio::log_account_event(&format!(
                    "nuvio account: progress delete failed status={status}"
                ));
                self.enqueue_outbox_progress_delete(
                    d,
                    &identity.content_id,
                    identity.season,
                    identity.episode,
                );
            }
        }
    }

    /// The end of an account pull: a real merge changes what Continue Watching should show, and
    /// the client's first hub read may already have landed with the empty row. A pull that
    /// changed nothing says nothing, so a steady-state boot does not make Home read twice.
    fn account_watch_merged(&self, d: &WatchSyncDeps, merged: usize) {
        if merged == 0 {
            return;
        }
        d.content_gen.fetch_add(1, Ordering::Relaxed);
        plx_stremio::nuvio::log_account_event(&format!(
            "nuvio account: merged {merged} resume point(s)"
        ));
    }

    fn watch_fields(&self, row: &mut Value, rk: RatingKey) {
        let w: Watch = self.watch.get(rk);
        if w.offset_ms > 0 {
            row["viewOffset"] = json!(w.offset_ms);
        }
        if w.view_count > 0 {
            row["viewCount"] = json!(w.view_count);
        }
        if w.last_viewed_at > 0 {
            row["lastViewedAt"] = json!(w.last_viewed_at);
        }
    }
}

/// The single timeline worker's queue. One worker thread per `Shim`, spawned
/// lazily on the first report and holding only a `Weak<Shim>` plus this queue,
/// so a dropped shim cannot be kept alive by its own reports. `Shim`'s
/// `Drop` sets `shutdown`; the worker then exits instead of parking forever.
struct TimelineQueue {
    state: Mutex<TimelineQueueState>,
    cond: Condvar,
}

impl Default for TimelineQueue {
    fn default() -> Self {
        TimelineQueue {
            state: Mutex::new(TimelineQueueState {
                pending: HashMap::new(),
                next_seq: 0,
                processing: false,
                worker_started: false,
                shutdown: false,
                #[cfg(test)]
                submitted: 0,
                #[cfg(test)]
                coalesced: 0,
                #[cfg(test)]
                processed: 0,
                #[cfg(test)]
                workers_spawned: 0,
            }),
            cond: Condvar::new(),
        }
    }
}

impl TimelineQueue {
    fn lock_state(&self) -> std::sync::MutexGuard<'_, TimelineQueueState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Queue one report, returning whether the caller must spawn the worker
    /// (first report ever, or a retry after a failed spawn). Never waits on
    /// the worker: the timeline route answers immediately, as before.
    fn enqueue(&self, rk: RatingKey, offset_ms: i64, duration_ms: i64, state: String, gen: u64) -> bool {
        let spawn = {
            let mut st = self.lock_state();
            if st.shutdown {
                return false;
            }
            #[cfg(test)]
            {
                st.submitted += 1;
            }
            st.next_seq += 1;
            let seq = st.next_seq;
            if st
                .pending
                .insert(rk, TimelineReport { rk, offset_ms, duration_ms, state, seq, gen })
                .is_some()
            {
                #[cfg(test)]
                {
                    st.coalesced += 1;
                }
            }
            let spawn = !st.worker_started;
            if spawn {
                st.worker_started = true;
            }
            spawn
        };
        self.cond.notify_all();
        spawn
    }

    #[cfg(test)]
    fn pending_len(&self) -> usize {
        self.lock_state().pending.len()
    }

    #[cfg(test)]
    fn stats(&self) -> (u64, u64, u64, u64) {
        let st = self.lock_state();
        (st.submitted, st.coalesced, st.processed, st.workers_spawned)
    }
}

/// Marks one timeline report in flight for exactly its processing turn: dropping it — normally
/// after the report lands, or by unwinding out of a panicking row build — clears `processing`,
/// counts the report processed, and wakes any drain waiter. Without the guard a panic in the
/// report body killed the one worker with `processing` still set, wedging every later report
/// behind a queue nobody drains.
struct TimelineProcessingGuard {
    queue: Arc<TimelineQueue>,
}

impl Drop for TimelineProcessingGuard {
    fn drop(&mut self) {
        {
            let mut st = self.queue.lock_state();
            st.processing = false;
            #[cfg(test)]
            {
                st.processed += 1;
            }
        }
        self.queue.cond.notify_all();
    }
}

/// The one timeline worker thread: takes queued reports oldest-first, one at
/// a time, and applies exactly what the old thread-per-report did — build the
/// row snapshot, record local progress, then mirror to the account under the
/// unchanged 60 s playing throttle. Serializing reports on one thread also
/// removes the old race where two report threads could record out of order.
fn timeline_worker_loop(queue: Arc<TimelineQueue>, weak: std::sync::Weak<Shim>) {
    loop {
        let report = {
            let mut st = queue.lock_state();
            loop {
                if st.shutdown {
                    return;
                }
                let next = st
                    .pending
                    .values()
                    .min_by_key(|r| r.seq)
                    .map(|r| r.rk)
                    .and_then(|rk| st.pending.remove(&rk));
                if let Some(report) = next {
                    st.processing = true;
                    break report;
                }
                st = match queue.cond.wait(st) {
                    Ok(g) => g,
                    Err(e) => e.into_inner(),
                };
            }
        };
        // The guard clears `processing` even if the body below panics; the catch keeps that
        // panic to this one report so the worker survives and keeps draining the queue.
        let _processing = TimelineProcessingGuard { queue: Arc::clone(&queue) };
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if let Some(me) = weak.upgrade() {
                // A scrobble/removal landed after this report was queued: its
                // position predates the viewer's decision, so neither the local
                // resume point nor the account mirror may take it. The next
                // playing report (submitted after the scrobble) applies normally.
                if report.gen == me.watch_sync.watch.scrobble_generation() {
                    let row = me.row(report.rk);
                    me.watch_sync.watch.progress(report.rk, report.offset_ms, report.duration_ms, row);
                    let pushed = me.push_watch_progress(
                        report.rk,
                        report.offset_ms,
                        report.duration_ms,
                        &report.state,
                    );
                    // A landed mirror proves the account is reachable right now, on this
                    // worker thread: opportunistically replay a bounded batch of the
                    // outbox (its own failures queue again with backoff, so this cannot
                    // storm). Throttled/failed reports never trigger a drain.
                    if pushed {
                        me.drain_watch_outbox();
                    }
                }
            }
        }))
        .is_err();
        if panicked {
            plx_base::eventlog::log(&format!(
                "pmsshim timeline: report for ratingKey {} panicked — worker continues with the next report",
                report.rk
            ));
        }
        drop(_processing);
    }
}

impl Shim {
    /// Stop the timeline worker; it exits at its next loop check. Any report
    /// it is mid-processing holds an `Arc<Shim>` upgrade, so Shim `Drop`
    /// cannot run until that report has been applied. Called by `Drop` and by
    /// [`Shim::shutdown_workers`].
    fn stop_timeline(&self) {
        {
            let mut st = self.watch_sync.timeline.lock_state();
            st.shutdown = true;
        }
        self.watch_sync.timeline.cond.notify_all();
    }

    /// A guard holding one live-worker count for a thread the shim is about
    /// to spawn (see `WorkerCount`).
    pub(crate) fn worker_guard(&self) -> crate::shim_store::WorkerGuard {
        crate::shim_store::WorkerGuard::new(&self.workers)
    }

    /// Drain this shim's detached workers, bounded: stop the timeline worker,
    /// close the facts fill's queue, then wait (up to 5 s in total) for every
    /// guarded thread — pulls, fills, hub builds, warms, and the account's
    /// profile/library workers — to finish. Called by `Handle::shutdown`
    /// after the HTTP server has drained, so no new work can be spawned
    /// through routes. A worker still live at the deadline is logged, not
    /// blocked on: its `Arc<Shim>` keeps the shim alive until it does finish.
    pub fn shutdown_workers(&self) {
        self.stop_timeline();
        self.facts.close();
        let deadline = Instant::now() + Duration::from_secs(5);
        let shim_drained = self.workers.wait_drained(deadline);
        let account_drained = self.account.workers().wait_drained(deadline);
        if !shim_drained || !account_drained {
            plx_base::eventlog::log(&format!(
                "pmsshim: worker drain timed out after 5s (shim_drained={shim_drained} account_drained={account_drained})"
            ));
        }
    }
}

impl Drop for Shim {
    fn drop(&mut self) {
        self.stop_timeline();
    }
}

/// The TMDB id behind an addon id. A `tmdb:` or numeric id needs no lookup at all; an IMDb one is
/// resolved through TMDB, which needs the key and the network — so an install without a TMDB key
/// syncs only the ids that already are TMDB.
fn tmdb_id(id: &str, series: bool) -> Option<u64> {
    let id = plx_stremio::addons::content_level_id(id);
    let bare = id
        .strip_prefix("tmdb:")
        .or_else(|| id.strip_prefix("TMDB:"))
        .or_else(|| id.strip_prefix("tmdb"))
        .unwrap_or(&id);
    if let Ok(n) = bare.trim_start_matches(':').parse::<u64>() {
        return (n > 0).then_some(n);
    }
    let client = TmdbClient::from_env()?;
    if series {
        client.series_id(&id).ok().flatten()
    } else {
        client.movie_id(&id).ok().flatten()
    }
}

/// The series an episode id belongs to: `tt0944947:1:2` → `tt0944947`. Falls back to the entry's
/// content id when the id carries no season/episode numbers.
fn episode_series_id<'a>(video_id: &'a str, content_id: &'a str) -> &'a str {
    video_id
        .rsplit_once(':')
        .and_then(|(rest, _)| rest.rsplit_once(':'))
        .map(|(series, _)| series)
        .unwrap_or(content_id)
}

fn season_title(n: u32) -> String {
    if n == 0 {
        "Specials".into()
    } else {
        format!("Season {n}")
    }
}

/// Episodes in a stable (season, episode) order; season-less videos fold into season 1.
fn episodes_of(meta: &Meta) -> Vec<(u32, u32, &Video)> {
    let mut v: Vec<(u32, u32, &Video)> = meta
        .videos
        .iter()
        .enumerate()
        .map(|(i, x)| (x.season.unwrap_or(1), x.episode.unwrap_or(i as u32 + 1), x))
        .collect();
    // Specials (season 0) after the regular seasons, as Stremio lists them.
    v.sort_by_key(|(s, e, _)| (if *s == 0 { u32::MAX } else { *s }, *e));
    v
}

/// Season numbers in sorted-episode order, deduped consecutively — identical to the
/// former `seasons_of` (which re-sorted via `episodes_of`), minus the second sort when
/// the caller already holds the sorted episode references.
fn seasons_of_eps(eps: &[(u32, u32, &Video)]) -> Vec<u32> {
    let mut s: Vec<u32> = eps.iter().map(|(s, _, _)| *s).collect();
    s.dedup();
    s
}

fn page_params(req: &Request) -> (usize, Option<usize>) {
    let start = req
        .q_or_header("X-Plex-Container-Start")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let size = req
        .q_or_header("X-Plex-Container-Size")
        .and_then(|v| v.parse().ok())
        .or_else(|| req.q("count").and_then(|v| v.parse().ok()));
    (start, size)
}

// TMDB image URLs follow TMDB_IMAGE_BASE so sealed host runs never
// dial the real image CDN; the default stays byte-identical to upstream's ladder.
fn tmdb_image(path: Option<&str>) -> Option<String> {
    path.filter(|path| path.starts_with('/'))
        .map(|path| format!("{}/w300{path}", tmdb_image_base()))
}

/// TMDB's `images.logos` as the row's `clearLogo`: the English logotype when TMDB has one, else
/// the first logo it lists (a wordmark in another language still beats the text fallback).
///
/// `None` when the response carried no logo, and the row is then sent with no `clearLogo` at all —
/// which is exactly what a real server sends for an item that has none, so the hero falls back to
/// the text title through its ordinary absent-logo path rather than through a second rule here.
fn tmdb_logo(images: Option<&TmdbImages>) -> Option<String> {
    let logos = &images?.logos;
    let pick = logos
        .iter()
        .find(|logo| logo.iso_639_1.as_deref() == Some("en") && logo.file_path.is_some())
        .or_else(|| logos.iter().find(|logo| logo.file_path.is_some()))?;
    pick.file_path
        .as_deref()
        .map(|path| format!("{}/w500{path}", tmdb_image_base()))
}

/// Fill the fields this title's addon left **empty** from the TMDB answer the same read already
/// paid for, and report what was filled so the caller can keep it in the meta cache.
///
/// Only blanks are filled: the addon's own copy stays the page's source of truth. This is the
/// other half of the append rule — `images` is requested precisely when `logo` is blank, so a thin
/// meta stops producing a synopsis-less, art-less page. `poster`/`backdrop`/`overview` ride in the
/// base details response, so those fills cost no extra leg.
fn tmdb_fill(
    row: &mut Value,
    overview: Option<&str>,
    poster: Option<&str>,
    backdrop: Option<&str>,
    images: Option<&TmdbImages>,
) -> Vec<(&'static str, String)> {
    let blank = |row: &Value, key: &str| {
        row.get(key)
            .and_then(Value::as_str)
            .is_none_or(|value| value.trim().is_empty())
    };
    let mut out = Vec::new();
    if blank(row, "summary") {
        if let Some(text) = overview.filter(|text| !text.trim().is_empty()) {
            row["summary"] = json!(text);
            out.push(("summary", text.to_string()));
        }
    }
    if blank(row, "thumb") {
        if let Some(url) = tmdb_image(poster) {
            row["thumb"] = json!(url);
            out.push(("thumb", url.clone()));
        }
    }
    if blank(row, "art") {
        if let Some(path) = backdrop.filter(|path| path.starts_with('/')) {
            let url = format!("{}/w1280{path}", tmdb_image_base());
            row["art"] = json!(url);
            out.push(("art", url.clone()));
        }
    }
    if blank(row, "clearLogo") {
        if let Some(logo) = tmdb_logo(images) {
            row["clearLogo"] = json!(logo);
            out.push(("clearLogo", logo.clone()));
        }
    }
    out
}

fn tmdb_role(cast: &TmdbCast) -> Option<Value> {
    if cast.name.trim().is_empty() {
        return None;
    }
    let mut role = json!({"tag": cast.name, "role": cast.character});
    if let Some(thumb) = tmdb_image(cast.profile_path.as_deref()) {
        role["thumb"] = json!(thumb);
    }
    // `Role[].id` is the `personId` a headshot opens (`/library/people/{id}/media`), so a TMDB
    // person gets a synthetic one and the app's cast row follows it with no TMDB knowledge at all.
    // `tagKey` is the person page's GLOBAL identity — the biography and filmography are read from
    // `discover()` under it, and under Nuvio that base is this shim, which answers the two routes.
    if cast.id > 0 && cast.id < (i64::MAX - TMDB_PERSON_KEY_BASE.0) as u64 {
        role["id"] = json!(TMDB_PERSON_KEY_BASE.0 + cast.id as i64);
        role["tagKey"] = json!(person_guid(cast.id));
        role["filter"] = json!(format!("actor={}", TMDB_PERSON_KEY_BASE.0 + cast.id as i64));
    }
    Some(role)
}

/// The Plex `Role` array for a TMDB cast list; left off the row when TMDB named nobody.
fn set_roles(row: &mut Value, cast: &[TmdbCast]) {
    let roles: Vec<Value> = cast.iter().filter_map(tmdb_role).take(10).collect();
    if !roles.is_empty() {
        row["Role"] = Value::Array(roles);
    }
}

/// A TMDB crew department as a filmography tab's `(type, title)`. The three departments a viewer
/// most often knows an actor for take Plex's own group names ("Director", "Writer", "Producer");
/// every other department keeps TMDB's display name, with a slug `type` for the page's fallback.
fn person_department_group(department: &str) -> Option<(String, String)> {
    let name = department.trim();
    if name.is_empty() {
        return None;
    }
    match name.to_ascii_lowercase().as_str() {
        "directing" => return Some(("director".into(), "Director".into())),
        "writing" => return Some(("writer".into(), "Writer".into())),
        "production" => return Some(("producer".into(), "Producer".into())),
        // TMDB's catch-all bucket ("Creator", "Thanks", stunts, …). Plex files this under "Other"
        // too, and it is not a role anyone would name in a header's roles line.
        "crew" => return Some(("other".into(), "Other".into())),
        _ => {}
    }
    let slug: String = name
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_ascii_lowercase)
        .collect::<Vec<_>>()
        .join("-");
    (!slug.is_empty()).then(|| (slug, name.to_string()))
}

/// One credit inside a filmography department, as the person page's Discover shape spells it.
///
/// `ratingKey` is the availability join key: the page compares it against the TAIL of a library
/// row's guid, and every shim row's guid ends in the same `tmdb:<id>` (`nuvio://movie/tmdb:603`).
fn person_credit_item(credit: &TmdbCredit, role: &str) -> Option<Value> {
    if credit.id == 0 {
        return None;
    }
    let (kind, year, title, poster) = match credit.media_type.as_str() {
        "movie" => (
            "movie",
            year_of(credit.release_date.as_deref()).unwrap_or(0),
            credit.title.trim(),
            credit.poster_path.as_deref(),
        ),
        "tv" => (
            "show",
            year_of(credit.first_air_date.as_deref()).unwrap_or(0),
            credit.name.trim(),
            credit.poster_path.as_deref(),
        ),
        // Neither a film nor a show: the page has two kinds and neither would draw it.
        _ => return None,
    };
    if title.is_empty() {
        return None;
    }
    Some(json!({
        "role": role,
        "Metadata": {
            "type": kind,
            "title": title,
            "year": year,
            "thumb": tmdb_image(poster).unwrap_or_default(),
            "ratingKey": format!("tmdb:{}", credit.id),
        }
    }))
}

/// One `CreditGroup` object: a department, its own count, and its rows in billing order.
fn person_credit_group(kind: &str, title: &str, mut rows: Vec<Value>) -> Value {
    for (order, row) in rows.iter_mut().enumerate() {
        row["order"] = json!(order as i64);
    }
    json!({
        "type": kind,
        "title": title,
        "size": rows.len() as i64,
        "Credit": rows,
    })
}

fn related_hub_json(kind: &str, rows: Vec<Value>) -> Value {
    json!({
        "title": "More Like This", "type": kind, "hubIdentifier": format!("{kind}.related"),
        "key": "", "size": rows.len(), "more": false, "Metadata": rows
    })
}

fn youtube_id(value: &Value) -> Option<String> {
    let raw = value.as_str().or_else(|| {
        ["ytId", "youtubeId", "source", "url", "link"]
            .iter()
            .find_map(|key| value.get(key).and_then(Value::as_str))
    })?;
    let raw = raw.trim();
    let id = if raw.contains("youtu.be/") {
        raw.split_once("youtu.be/")?
            .1
            .split(['?', '&', '/'])
            .next()?
    } else if raw.contains("youtube.com/watch?") {
        raw.split_once('?')?
            .1
            .split('&')
            .find_map(|part| part.strip_prefix("v="))?
    } else if let Some((_, rest)) = raw.split_once("youtube.com/") {
        rest.split('/').find_map(|part| {
            (part == "embed" || part == "shorts" || part == "live")
                .then(|| {
                    rest.split_once(&format!("{part}/"))
                        .map(|(_, tail)| tail.split(['?', '&', '/']).next().unwrap_or(""))
                })
                .flatten()
        })?
    } else {
        raw
    };
    ((6..=64).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'))
    .then(|| id.to_string())
}

fn trailer_extras(rk: RatingKey, candidates: &[TrailerCandidate]) -> Value {
    let videos: Vec<Value> = candidates
        .iter()
        .enumerate()
        .map(|(index, candidate)| {
            let clip_rk = trailer_rk_at(rk, index);
            json!({
                "ratingKey": clip_rk.to_string(),
                "key": format!("/library/metadata/{clip_rk}"),
                "type": "clip",
                "subtype": "trailer",
                "extraType": 1,
                "title": candidate.title,
                "thumb": format!(
                    "https://img.youtube.com/vi/{}/hqdefault.jpg",
                    candidate.youtube_id
                )
            })
        })
        .collect();
    // PMS nests extras as `Extras.Metadata[]`, the same clip rows returned by `/extras`.
    // `Video` is kept as an additive Nuvio compatibility alias; PMS consumers read `Metadata`.
    json!({"size": videos.len(), "Metadata": videos.clone(), "Video": videos})
}

/// Escape the five XML characters for `dash_manifest` BaseURLs.
fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

/// Static SegmentBase MPD for a trailer DASH pair, in the exact shape
/// `media/src/dash.rs` parses: two AdaptationSets (video then audio), each
/// with one `SegmentBase` (init + index ranges) and one `Representation`
/// whose `BaseURL` is the signed googlevideo URL itself (`video_url`/`audio_url`
/// overrides exist for tests). The shared HTTPS Range transport fetches the
/// byte ranges; the manifest itself needs no rewriting.
///
/// Played by the Rust DASH engine (`media/src/dash.rs` + `ff.rs dash_demux`),
/// which opens each track's BaseURL as a seekable progressive fMP4 source
/// through the bundled `mov` demuxer — no FFmpeg `dash` demuxer (it is not
/// in the build), no new C library.
pub(crate) fn dash_manifest(
    d: &crate::shim_trailer::DashInfo,
    video_url: Option<&str>,
    audio_url: Option<&str>,
) -> String {
    fn split_mime(mime: &str) -> (&str, Option<String>) {
        let (m, rest) = match mime.split_once(';') {
            Some((m, r)) => (m.trim(), Some(r.to_string())),
            None => (mime.trim(), None),
        };
        let codecs = rest.and_then(|r| {
            let r = r.trim();
            let r = r.strip_prefix("codecs=")?.trim();
            let quote = r.chars().next()?;
            if quote != '"' && quote != '\'' {
                return None;
            }
            r.strip_prefix(quote)?
                .split_once(quote)
                .map(|(c, _)| c.to_string())
        });
        (if m.is_empty() { "video/mp4" } else { m }, codecs)
    }
    let (video_mime, video_codecs) = split_mime(&d.video_mime);
    let (audio_mime, audio_codecs) = split_mime(&d.audio_mime);
    // Empty mimes fall back to the mp4 shape the parser accepts.
    let (video_mime, audio_mime) = if video_mime.is_empty() && audio_mime.is_empty() {
        ("video/mp4", "audio/mp4")
    } else if video_mime.is_empty() {
        ("video/mp4", audio_mime)
    } else if audio_mime.is_empty() {
        (video_mime, "audio/mp4")
    } else {
        (video_mime, audio_mime)
    };
    let duration = format!("PT{}S", ((d.duration_ms.max(0) + 999) / 1000).max(0));
    let v_codecs_attr = video_codecs
        .as_deref()
        .map(|c| format!(" codecs=\"{}\"", xml_escape(c)))
        .unwrap_or_default();
    let a_codecs_attr = audio_codecs
        .as_deref()
        .map(|c| format!(" codecs=\"{}\"", xml_escape(c)))
        .unwrap_or_default();
    let frame_attr = if d.fps > 0 {
        format!(" frameRate=\"{}\"", d.fps)
    } else {
        String::new()
    };
    let video_url = video_url.unwrap_or(&d.video_url);
    let audio_url = audio_url.unwrap_or(&d.audio_url);
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<MPD xmlns=\"urn:mpeg:dash:schema:mpd:2011\" type=\"static\" mediaPresentationDuration=\"{duration}\" minBufferTime=\"PT1.5S\">\n<Period>\n<AdaptationSet mimeType=\"{video_mime}\"{v_codecs_attr} width=\"{}\" height=\"{}\"{} segmentAlignment=\"true\">\n<SegmentBase timescale=\"1000\" indexRange=\"{}-{}\"><Initialization range=\"{}-{}\"/></SegmentBase>\n<Representation id=\"{}\" bandwidth=\"{}\">\n<BaseURL>{}</BaseURL>\n</Representation>\n</AdaptationSet>\n<AdaptationSet mimeType=\"{audio_mime}\"{a_codecs_attr} segmentAlignment=\"true\">\n<SegmentBase timescale=\"1000\" indexRange=\"{}-{}\"><Initialization range=\"{}-{}\"/></SegmentBase>\n<Representation id=\"{}\" bandwidth=\"{}\">\n<BaseURL>{}</BaseURL>\n</Representation>\n</AdaptationSet>\n</Period>\n</MPD>\n",
        d.width,
        d.height,
        frame_attr,
        d.video_index.0,
        d.video_index.1,
        d.video_init.0,
        d.video_init.1,
        d.video_itag,
        d.video_bitrate,
        xml_escape(video_url),
        d.audio_index.0,
        d.audio_index.1,
        d.audio_init.0,
        d.audio_init.1,
        d.audio_itag,
        d.audio_bitrate,
        xml_escape(audio_url)
    )
}

fn preview_from_meta(meta: &Meta, id: &str) -> MetaPreview {
    MetaPreview {
        id: id.to_string(),
        type_: meta.type_.clone(),
        name: meta.name.clone(),
        poster: meta.poster.clone(),
        background: meta.background.clone(),
        logo: meta.logo.clone(),
        description: meta.description.clone(),
        release_info: meta.release_info.clone(),
        imdb_rating: meta.imdb_rating.clone(),
        ratings: meta.ratings.clone(),
        mdb_list_ratings: meta.mdb_list_ratings.clone(),
        rotten_tomatoes_rating: meta.rotten_tomatoes_rating.clone(),
        genres: meta.genres.clone(),
        runtime: meta.runtime.clone(),
        certification: meta.certification.clone(),
    }
}

/// The TMDB id lookups the resolvers need, so a test can prove an id that the meta already
/// carries never reaches the network.
// `pub(crate)` so the fork's permanent-id wrapper can implement this seam from its
// own file instead of growing the upstream shim with a cache that never expires.
pub(crate) trait TmdbIdLookup {
    fn movie_id(&self, id: &str) -> plx_stremio::model::Result<Option<u64>>;
    fn series_id(&self, id: &str) -> plx_stremio::model::Result<Option<u64>>;
}

impl TmdbIdLookup for TmdbClient {
    fn movie_id(&self, id: &str) -> plx_stremio::model::Result<Option<u64>> {
        TmdbClient::movie_id(self, id)
    }
    fn series_id(&self, id: &str) -> plx_stremio::model::Result<Option<u64>> {
        TmdbClient::series_id(self, id)
    }
}

fn resolve_tmdb_movie_id(
    client: &impl TmdbIdLookup,
    id: &str,
    imdb_id: Option<&str>,
    moviedb_id: Option<u64>,
) -> plx_stremio::model::Result<Option<u64>> {
    // Cinemeta names the TMDB id; `/find` is the fallback, not the default.
    if let Some(tmdb_id) = moviedb_id.filter(|id| *id > 0) {
        return Ok(Some(tmdb_id));
    }
    let tmdb_id = client.movie_id(id)?;
    if let Some(tmdb_id) = tmdb_id {
        return Ok(Some(tmdb_id));
    }
    match imdb_id.filter(|imdb| *imdb != id) {
        Some(imdb_id) => client.movie_id(imdb_id),
        None => Ok(None),
    }
}

fn resolve_tmdb_series_id(
    client: &impl TmdbIdLookup,
    id: &str,
    imdb_id: Option<&str>,
    moviedb_id: Option<u64>,
) -> plx_stremio::model::Result<Option<u64>> {
    if let Some(tmdb_id) = moviedb_id.filter(|id| *id > 0) {
        return Ok(Some(tmdb_id));
    }
    let tmdb_id = client.series_id(id)?;
    if let Some(tmdb_id) = tmdb_id {
        return Ok(Some(tmdb_id));
    }
    match imdb_id.filter(|imdb| *imdb != id) {
        Some(imdb_id) => client.series_id(imdb_id),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tmdb_metadata_tests {
    use super::*;

    /// A catalog row is the only place a poster's Length and Age rating can come from before the
    /// title is opened: the Under posters details line words them from the row's `duration` and
    /// `contentRating` (`plx_data::pms::parse_item`), and the addon's own catalog entry is the only
    /// source at listing time. Both must survive the parse.
    #[test]
    fn a_catalog_row_carries_the_runtime_and_content_rating_it_was_sent() {
        let shim = Shim::new(Arc::new(TmdbMetaBackend), Config::default());
        let p: MetaPreview = serde_json::from_value(json!({
            "id": "tt0133093", "type": "movie", "name": "The Matrix",
            "releaseInfo": "1999", "runtime": "136 min", "certification": "R"
        }))
        .unwrap();
        let row = shim.preview_row(&p);
        assert_eq!(row["duration"], 136 * 60_000);
        assert_eq!(row["contentRating"], "R");

        // Nuvio's TMDB catalogs spell the rating `ageRating` and word runtime as `136m`.
        let p: MetaPreview = serde_json::from_value(json!({
            "id": "tt1", "type": "movie", "name": "M", "runtime": "2h 5m", "ageRating": "PG-13"
        }))
        .unwrap();
        let row = shim.preview_row(&p);
        assert_eq!(row["duration"], 125 * 60_000);
        assert_eq!(row["contentRating"], "PG-13");

        // An addon that sent neither leaves both absent: the caption falls back to the year
        // rather than drawing a zero-length line.
        let p: MetaPreview =
            serde_json::from_value(json!({"id": "tt2", "type": "movie", "name": "M"})).unwrap();
        let row = shim.preview_row(&p);
        assert_eq!(row.get("duration"), None);
        assert_eq!(row.get("contentRating"), None);
    }

    #[test]
    fn a_meta_that_names_its_tmdb_id_skips_the_find_lookup() {
        let meta: Meta = serde_json::from_value(json!({
            "id": "tt0133093", "type": "movie", "name": "The Matrix", "moviedb_id": 603
        }))
        .unwrap();
        assert_eq!(meta.moviedb_id, Some(603));
        assert_eq!(
            resolve_tmdb_movie_id(&PanicLookup, &meta.id, None, meta.moviedb_id).unwrap(),
            Some(603),
            "Cinemeta's id answers without asking /find"
        );
        // Some addons spell numbers as strings; the lenient decoder takes both.
        let lenient: Meta = serde_json::from_value(json!({
            "id": "x", "type": "movie", "moviedb_id": "603"
        }))
        .unwrap();
        assert_eq!(lenient.moviedb_id, Some(603));
        // A meta without it still resolves through the lookup (the /find fallback).
        let without: Meta = serde_json::from_value(json!({
            "id": "tt0133093", "type": "movie"
        }))
        .unwrap();
        assert_eq!(without.moviedb_id, None);
        assert_eq!(
            resolve_tmdb_movie_id(&StubLookup, &without.id, None, without.moviedb_id).unwrap(),
            Some(603)
        );
        assert_eq!(
            resolve_tmdb_series_id(&PanicLookup, "tt0944947", None, Some(1399)).unwrap(),
            Some(1399)
        );
        assert_eq!(
            resolve_tmdb_series_id(&StubLookup, "tt0944947", None, None).unwrap(),
            Some(1399)
        );
    }

    /// Any lookup is a failure: the meta's own id must answer first.
    struct PanicLookup;

    impl TmdbIdLookup for PanicLookup {
        fn movie_id(&self, _id: &str) -> plx_stremio::model::Result<Option<u64>> {
            panic!("the meta's TMDB id must not be looked up")
        }
        fn series_id(&self, _id: &str) -> plx_stremio::model::Result<Option<u64>> {
            panic!("the meta's TMDB id must not be looked up")
        }
    }

    struct StubLookup;

    impl TmdbIdLookup for StubLookup {
        fn movie_id(&self, id: &str) -> plx_stremio::model::Result<Option<u64>> {
            Ok((id == "tt0133093").then_some(603))
        }
        fn series_id(&self, id: &str) -> plx_stremio::model::Result<Option<u64>> {
            Ok((id == "tt0944947").then_some(1399))
        }
    }

    struct TmdbMetaBackend;

    impl Backend for TmdbMetaBackend {
        fn catalogs(&self) -> Vec<CatalogInfo> {
            Vec::new()
        }

        fn catalog_page(
            &self,
            _key: &str,
            _skip: u32,
            _genre: Option<&str>,
        ) -> Fetch<MetaPreview> {
            crate::shim_backend::Fetch::ok(Vec::new(), 1, 1)
        }

        fn search(&self, _query: &str) -> Vec<(CatalogInfo, Vec<MetaPreview>)> {
            Vec::new()
        }

        fn meta(&self, type_: &str, id: &str) -> Fetch<Meta> {
            if type_ == "movie" && id == "tmdb:603" {
                Fetch::ok(vec![Meta {
                    id: id.into(),
                    type_: type_.into(),
                    name: "The Matrix".into(),
                    poster: Some("https://image.tmdb.org/t/p/w300/matrix.jpg".into()),
                    ..Default::default()
                }], 1, 1)
            } else {
                Fetch::ok(Vec::new(), 0, 1)
            }
        }

        fn streams(
            &self,
            _type_: &str,
            _id: &str,
            _deadline: Duration,
            _on_batch: &mut dyn FnMut(&[Stream]),
        ) -> Vec<Stream> {
            Vec::new()
        }

        fn subtitles(&self, _type_: &str, _id: &str) -> Vec<plx_stremio::model::Subtitle> {
            Vec::new()
        }
    }

    #[test]
    fn tmdb_cast_and_trailer_shapes_use_plex_fields() {
        let cast = TmdbCast {
            id: 638,
            name: "Actor Name".into(),
            character: "Character Name".into(),
            profile_path: Some("/actor.jpg".into()),
        };
        assert_eq!(
            tmdb_role(&cast).unwrap(),
            json!({
                // the synthetic `personId` a headshot opens — `/library/people/3000000638/media`
                "id": 3_000_000_638i64,
                // …and the global identity its biography/filmography reads are addressed to
                "tagKey": "nuvio-person-638",
                // PMS also carries a ready-made tag filter.
                "filter": "actor=3000000638",
                "tag": "Actor Name",
                "role": "Character Name",
                "thumb": "https://image.tmdb.org/t/p/w300/actor.jpg"
            })
        );
        // A cast row TMDB sent no person id for opens nothing, rather than the bare base key.
        let anonymous = TmdbCast {
            name: "Nobody".into(),
            ..Default::default()
        };
        assert!(tmdb_role(&anonymous).unwrap().get("id").is_none());
        let clip = trailer_rk(RatingKey(42));
        assert_eq!(
            trailer_extras(RatingKey(42),
                &[TrailerCandidate {
                    youtube_id: "youtube123".into(),
                    title: "Official Trailer".into(),
                }]
            ),
            json!({
                "size": 1,
                // PMS `Extras.Metadata[]`; `Video` remains an additive Nuvio alias.
                "Metadata": [{
                    "ratingKey": clip.to_string(),
                    "key": format!("/library/metadata/{clip}"),
                    "type": "clip",
                    "subtype": "trailer",
                    "extraType": 1,
                    "title": "Official Trailer",
                    "thumb": "https://img.youtube.com/vi/youtube123/hqdefault.jpg"
                }],
                "Video": [{
                    "ratingKey": clip.to_string(),
                    "key": format!("/library/metadata/{clip}"),
                    "type": "clip",
                    "subtype": "trailer",
                    "extraType": 1,
                    "title": "Official Trailer",
                    "thumb": "https://img.youtube.com/vi/youtube123/hqdefault.jpg"
                }]
            })
        );
    }

    #[test]
    fn youtube_ids_are_extracted_from_cinemeta_shapes() {
        assert_eq!(
            youtube_id(&json!({"ytId": "youtube123"})).as_deref(),
            Some("youtube123")
        );
        assert_eq!(
            youtube_id(&json!("https://youtu.be/youtube123?feature=share")).as_deref(),
            Some("youtube123")
        );
        assert_eq!(
            youtube_id(&json!("https://www.youtube.com/watch?v=youtube123&t=3")).as_deref(),
            Some("youtube123")
        );
        assert_eq!(youtube_id(&json!("not a youtube id")), None);
    }

    #[test]
    fn related_movie_preview_uses_stremio_id_and_metadata() {
        let metadata = Meta {
            id: "stale-id".into(),
            type_: "movie".into(),
            name: "Spider-Man: No Way Home".into(),
            poster: Some("https://images.example/poster.jpg".into()),
            background: Some("https://images.example/backdrop.jpg".into()),
            release_info: Some("2021-12-15".into()),
            ..Default::default()
        };
        let preview = preview_from_meta(&metadata, "tmdb:634649");
        assert_eq!(preview.id, "tmdb:634649");
        assert_eq!(preview.name, "Spider-Man: No Way Home");
        assert_eq!(
            preview.poster.as_deref(),
            Some("https://images.example/poster.jpg")
        );
        assert_eq!(
            preview.background.as_deref(),
            Some("https://images.example/backdrop.jpg")
        );
        assert_eq!(preview.release_info.as_deref(), Some("2021-12-15"));
    }

    /// The switch gates the engine, not just the Settings row: `torrent_server` is what
    /// `shim_media::rank`/`playable_url` consult, so `None` is what drops every torrent stream.
    #[test]
    fn p2p_off_hides_the_streaming_server_and_clearing_the_url_takes_effect() {
        let shim = Shim::new(
            Arc::new(TmdbMetaBackend),
            Config {
                torrent_server: Some("http://127.0.0.1:2710".into()),
                ..Config::default()
            },
        );
        assert_eq!(
            shim.torrent_server(),
            None,
            "P2P is off until Settings says otherwise"
        );
        shim.set_p2p(true, None);
        assert_eq!(
            shim.torrent_server(),
            None,
            "no URL configured: the app probes the default ports"
        );
        shim.set_p2p(true, Some("  http://192.168.1.9:2710  ".into()));
        assert_eq!(
            shim.torrent_server().as_deref(),
            Some("http://192.168.1.9:2710")
        );
        shim.set_p2p(true, None);
        assert_eq!(
            shim.torrent_server(),
            None,
            "clearing the field is not ignored"
        );
        shim.set_p2p(false, Some("http://192.168.1.9:2710".into()));
        assert_eq!(
            shim.torrent_server(),
            None,
            "the switch outranks a configured URL"
        );
    }

    /// The P2P switch must run BEFORE the C-engine branch in `open_url`: a torrent marker with the
    /// switch off resolves to nothing even when `libsbengine.so` loaded (regression guard — the
    /// engine path used to be tried first and would have played with P2P disabled).
    #[test]
    fn p2p_off_does_not_resolve_a_torrent_through_the_engine() {
        let shim = Shim::new(
            Arc::new(TmdbMetaBackend),
            Config {
                torrent_server: Some("http://127.0.0.1:2710".into()),
                ..Config::default()
            },
        );
        let stream = Stream {
            info_hash: Some("0123456789abcdef0123456789abcdef01234567".into()),
            ..Default::default()
        };
        let marker = format!(
            "{}{}",
            shim_media::TORRENT_SCHEME,
            "0123456789abcdef0123456789abcdef01234567"
        );
        assert_eq!(
            shim.open_url(RatingKey(1), &stream, &marker),
            None,
            "P2P off must drop every torrent"
        );
    }

    /// The append set follows what the addon already gave the row — except `videos`, which is the
    /// one leg a supplied value does NOT replace: an addon names one trailer, TMDB names a set, and
    /// the shelf is built from both. `/related` computes the same set from the same cached meta, so
    /// the two halves of a detail read keep sharing one request.
    #[test]
    fn the_enrich_appends_ask_videos_always_and_images_only_without_a_wordmark() {
        let shim = Shim::new(Arc::new(TmdbMetaBackend), Config::default());
        let meta = |id: &str, trailers: bool, logo: bool| Meta {
            id: id.into(),
            type_: "movie".into(),
            name: id.into(),
            trailers: if trailers {
                vec![json!({"source": "FVI84Dfx2-I", "type": "Trailer"})]
            } else {
                Vec::new()
            },
            logo: logo.then(|| "https://image.tmdb.org/t/p/w500/logo.png".to_string()),
            ..Default::default()
        };

        shim.metas.insert("movie", "tt9900001", Arc::new(meta("tt9900001", false, false)));
        assert_eq!(
            shim.enrich_appends("movie", "tt9900001"),
            "credits,recommendations,videos,images",
            "a meta with no trailer and no wordmark still needs both TMDB legs"
        );

        shim.metas.insert("movie", "tt9900002", Arc::new(meta("tt9900002", true, false)));
        assert_eq!(
            shim.enrich_appends("movie", "tt9900002"),
            "credits,recommendations,videos,images",
            "one addon trailer does not fill TMDB's set; the wordmark is still missing"
        );

        shim.metas.insert("movie", "tt9900003", Arc::new(meta("tt9900003", true, true)));
        assert_eq!(
            shim.enrich_appends("movie", "tt9900003"),
            "credits,recommendations,videos",
            "a supplied wordmark is never asked for again; the trailer set still is"
        );

        // A synthetic key has no addon meta behind it, so nothing is already supplied.
        assert_eq!(
            shim.enrich_appends("series", "tmdb:1399"),
            "credits,recommendations,videos,images"
        );
    }

    /// The other half of the same rule: TMDB fills only what the addon left blank, and never
    /// overwrites a field the addon supplied. The returned list is what goes back into the meta
    /// cache, so a later open costs no TMDB call for it.
    #[test]
    fn tmdb_fills_only_the_fields_the_addon_left_blank() {
        let images = plx_stremio::addons_tmdb::TmdbImages {
            logos: vec![plx_stremio::addons_tmdb::TmdbLogo {
                file_path: Some("/logo.png".into()),
                iso_639_1: Some("en".into()),
            }],
        };
        let mut thin = json!({"title": "A", "summary": "", "thumb": "", "art": ""});
        let fills = tmdb_fill(
            &mut thin,
            Some("TMDB overview"),
            Some("/poster.jpg"),
            Some("/backdrop.jpg"),
            Some(&images),
        );
        assert_eq!(thin["summary"], "TMDB overview");
        assert!(thin["thumb"].as_str().unwrap().ends_with("/w300/poster.jpg"));
        assert!(thin["art"].as_str().unwrap().ends_with("/w1280/backdrop.jpg"));
        assert!(thin["clearLogo"].as_str().unwrap().ends_with("/w500/logo.png"));
        assert_eq!(fills.len(), 4, "{fills:?}");

        let mut full = json!({
            "summary": "The addon's own",
            "thumb": "https://addon.example/p.jpg",
            "art": "https://addon.example/b.jpg",
            "clearLogo": "https://addon.example/l.png",
        });
        let fills = tmdb_fill(
            &mut full,
            Some("TMDB overview"),
            Some("/poster.jpg"),
            Some("/backdrop.jpg"),
            Some(&images),
        );
        assert!(fills.is_empty(), "nothing is overwritten: {fills:?}");
        assert_eq!(full["summary"], "The addon's own");
        assert_eq!(full["thumb"], "https://addon.example/p.jpg");
    }

    /// A Related card is rendered from TMDB alone — no addon is asked for its `tmdb:` meta. An
    /// addon that serves `tmdb:` ids (PenguPlay does; Cinemeta declares only `tt`) turned a cold
    /// related shelf into ten sequential round trips, measured at 15-23 s, and the detail page
    /// waited out its own deadline for it.
    #[test]
    fn a_related_card_is_built_from_tmdb_without_asking_an_addon() {
        let shim = Arc::new(Shim::new(Arc::new(TmdbMetaBackend), Config::default()));
        let movie = plx_stremio::addons_tmdb::TmdbMovie {
            id: 603,
            title: "The Matrix".into(),
            poster_path: Some("/matrix.jpg".into()),
            ..Default::default()
        };
        let related = shim.tmdb_recommendation_row(&movie);
        assert_eq!(related["ratingKey"], "1000000603", "the TMDB fallback key");
        assert_eq!(related["key"], "/library/metadata/1000000603");
        assert_eq!(related["title"], "The Matrix");
        assert_eq!(related["thumb"], "https://image.tmdb.org/t/p/w300/matrix.jpg");
        assert!(
            shim.metas.get("movie", "tmdb:603").is_none(),
            "the card asked no addon for metadata"
        );
        // The card still opens its own page: that key is the synthetic TMDB detail.
        assert_eq!(RatingKey(1_000_000_603).synthetic_tmdb_id(), Some(603));

        let fallback = shim.tmdb_recommendation_row(&plx_stremio::addons_tmdb::TmdbMovie {
            id: 999,
            title: "Fallback Movie".into(),
            ..Default::default()
        });
        assert!(fallback["ratingKey"]
            .as_str()
            .unwrap()
            .parse::<i64>()
            .is_ok());
        assert_eq!(fallback["ratingKey"], "1000000999");

        let details = TmdbMovieDetails {
            movie: TmdbMovie {
                id: 999,
                title: "Fallback Movie".into(),
                overview: Some("TMDB summary".into()),
                backdrop_path: Some("/backdrop.jpg".into()),
                release_date: Some("2020-06-15".into()),
                runtime: Some(123),
                genres: vec![plx_stremio::addons_tmdb::TmdbGenre {
                    id: 18,
                    name: "Drama".into(),
                }],
                ..Default::default()
            },
            credits: plx_stremio::addons_tmdb::TmdbCredits {
                cast: vec![TmdbCast {
                    id: 638,
                    name: "Actor Name".into(),
                    character: "Character Name".into(),
                    profile_path: Some("/actor.jpg".into()),
                }],
                crew: vec![],
            },
            ..Default::default()
        };
        let row = shim.tmdb_details_row(&details, RatingKey(1_000_000_999));
        assert_eq!(row["ratingKey"], "1000000999");
        assert_eq!(row["Role"][0]["tag"], "Actor Name");
        assert_eq!(row["Role"][0]["role"], "Character Name");
        assert_eq!(row["Role"][0]["id"], 3_000_000_638i64);
        assert_eq!(row["Genre"][0]["tag"], "Drama");
        assert_eq!(row["art"], "https://image.tmdb.org/t/p/w300/backdrop.jpg");
        assert_eq!(row["duration"], 7_380_000);
        assert_eq!(row["summary"], "TMDB summary");
        assert_eq!(row["year"], 2020);
        assert_eq!(row["originallyAvailableAt"], "2020-06-15");
    }

    #[test]
    fn synthetic_related_rating_keys_decode_to_tmdb_ids() {
        assert_eq!(RatingKey(1_000_000_603).synthetic_tmdb_id(), Some(603));
        assert_eq!(RatingKey(999_999_999).synthetic_tmdb_id(), None);
        // A show key must never decode as a movie id, or the two bases collide.
        assert_eq!(RatingKey(2_000_000_603).synthetic_tmdb_id(), None);
        assert_eq!(RatingKey(2_000_000_603).synthetic_show_tmdb_id(), Some(603));
        assert_eq!(RatingKey(1_999_999_999).synthetic_show_tmdb_id(), None);
        assert_eq!(
            translate_to_stremio_id(RatingKey(1_000_000_603)).as_deref(),
            Some("tmdb:603")
        );
        assert_eq!(
            translate_to_stremio_id(RatingKey(2_000_000_603)).as_deref(),
            Some("tmdb:603")
        );
        assert_eq!(translate_to_stremio_id(RatingKey(12_345)), None);
        // A six-figure TMDB movie id stays inside the movie range (it used to cross the show base).
        assert_eq!(RatingKey(1_000_141_052).synthetic_tmdb_id(), Some(141_052));
        assert_eq!(RatingKey(1_000_141_052).synthetic_show_tmdb_id(), None);
    }

    /// The three synthetic ranges are disjoint, and a person key decodes as NOTHING but a person —
    /// otherwise a headshot would open a title a billion ids away.
    #[test]
    fn synthetic_person_keys_decode_only_as_people() {
        assert_eq!(RatingKey(3_000_000_638).synthetic_person_id(), Some(638));
        assert_eq!(RatingKey(2_999_999_999).synthetic_person_id(), None);
        assert_eq!(RatingKey(3_000_000_638).synthetic_show_tmdb_id(), None);
        assert_eq!(RatingKey(3_000_000_638).synthetic_tmdb_id(), None);
        assert_eq!(translate_to_stremio_id(RatingKey(3_000_000_638)), None);
        // A collection key is above the person base, and decodes as neither.
        assert_eq!(RatingKey(4_000_000_234).synthetic_collection_id(), Some(234));
        assert_eq!(RatingKey(4_000_000_234).synthetic_person_id(), None);
        assert_eq!(RatingKey(3_000_000_638).synthetic_collection_id(), None);
    }

    /// A member film's franchise shelf: headed by the franchise's name, carrying the OTHER films as
    /// ordinary recommendation keys (so they open and play), and naming the collection by `tagId`
    /// in the shape the app splits a collection shelf out of `/related` by.
    #[test]
    fn a_member_film_gets_a_collection_hub_of_the_other_films() {
        let shim = Arc::new(Shim::new(Arc::new(TmdbMetaBackend), Config::default()));
        let parts = plx_stremio::addons_tmdb::TmdbCollection {
            id: 234,
            name: "The Dark Knight Collection".into(),
            overview: Some("A franchise.".into()),
            parts: vec![
                TmdbMovie {
                    id: 155,
                    title: "The Dark Knight".into(),
                    ..Default::default()
                },
                TmdbMovie {
                    id: 272,
                    title: "Batman Begins".into(),
                    ..Default::default()
                },
                TmdbMovie {
                    id: 49026,
                    title: "The Dark Knight Rises".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let hub = shim
            .collection_hub_json(&parts, 272, "Named by the member row")
            .expect("a franchise with other films gets a shelf");
        assert_eq!(hub["title"], "The Dark Knight Collection");
        assert_eq!(hub["hubIdentifier"], "collection.related.1.1");
        assert_eq!(hub["key"], "/library/sections/1/all?type=1&tagId=234");
        assert_eq!(hub["totalSize"], 3);
        let rows = hub["Metadata"].as_array().unwrap();
        assert_eq!(rows.len(), 2, "the page's own film is not in its own shelf");
        assert_eq!(rows[0]["title"], "The Dark Knight");
        assert_eq!(rows[1]["title"], "The Dark Knight Rises");
        for row in rows {
            let rk: RatingKey = row["ratingKey"].as_str().unwrap().parse().unwrap();
            assert_eq!(row["key"], format!("/library/metadata/{rk}"));
            // A playable key: the movie's TMDB id behind the synthetic base.
            assert!(rk.synthetic_tmdb_id().is_some());
        }

        // A film that is the franchise's only member has no shelf: one poster is not a shelf.
        let alone = plx_stremio::addons_tmdb::TmdbCollection {
            parts: vec![TmdbMovie {
                id: 272,
                title: "Batman Begins".into(),
                ..Default::default()
            }],
            ..parts.clone()
        };
        assert!(shim.collection_hub_json(&alone, 272, "Solo").is_none());
    }

    /// The franchise's own page: the section listing resolves the member's `tagId`, the header
    /// answers its synthetic key, and the children are its films.
    #[test]
    fn a_collection_page_resolves_from_the_section_listing_to_its_films() {
        let shim = Arc::new(Shim::new(Arc::new(TmdbMetaBackend), Config::default()));
        shim.remember_collection(&plx_stremio::addons_tmdb::TmdbCollection {
            id: 234,
            name: "The Dark Knight Collection".into(),
            parts: vec![
                TmdbMovie {
                    id: 155,
                    title: "The Dark Knight".into(),
                    ..Default::default()
                },
                TmdbMovie {
                    id: 272,
                    title: "Batman Begins".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        });
        let get = |path: &str| {
            let body: Value = serde_json::from_slice(
                &shim
                    .handle(&Request {
                        method: "GET".into(),
                        path: path.into(),
                        query: HashMap::new(),
                        headers: HashMap::new(),
                        body: Vec::new(),
                    })
                    .body,
            )
            .unwrap();
            body["MediaContainer"].clone()
        };
        let listing = get("/library/sections/1/collections");
        assert_eq!(listing["Metadata"][0]["index"], 234);
        assert_eq!(
            listing["Metadata"][0]["title"],
            "The Dark Knight Collection"
        );

        let header = get("/library/metadata/4000000234");
        assert_eq!(header["Metadata"][0]["title"], "The Dark Knight Collection");
        assert_eq!(header["Metadata"][0]["childCount"], 2);

        let children = get("/library/collections/4000000234/children");
        assert_eq!(children["totalSize"], 2);
        assert_eq!(children["Metadata"][0]["title"], "The Dark Knight");
        assert_eq!(children["Metadata"][1]["title"], "Batman Begins");
    }

    /// A headshot's filmography: the kind is read per ROW (`combined_credits` merges both), the
    /// person key is stamped onto each so the page can caption the tile, and it is newest first.
    #[test]
    fn person_credits_split_by_each_rows_own_kind() {
        let shim = Arc::new(Shim::new(Arc::new(TmdbMetaBackend), Config::default()));
        let credits = vec![
            TmdbCredit {
                id: 603,
                media_type: "movie".into(),
                title: "The Matrix".into(),
                release_date: Some("1999-03-31".into()),
                character: "Neo".into(),
                poster_path: Some("/matrix.jpg".into()),
                ..Default::default()
            },
            TmdbCredit {
                id: 1396,
                media_type: "tv".into(),
                name: "Breaking Bad".into(),
                first_air_date: Some("2008-01-20".into()),
                character: "Walter White".into(),
                ..Default::default()
            },
            // Neither a film nor a show: no shelf would draw it, so it is dropped.
            TmdbCredit {
                id: 5,
                media_type: "person".into(),
                ..Default::default()
            },
        ];
        let rows = shim.person_credit_rows(638, &credits);
        assert_eq!(rows.len(), 2);
        // Newest first, so the 2008 show leads the 1999 film.
        assert_eq!(rows[0]["ratingKey"], "2000001396");
        assert_eq!(rows[0]["type"], "show");
        assert_eq!(rows[0]["title"], "Breaking Bad");
        assert_eq!(rows[1]["ratingKey"], "1000000603");
        assert_eq!(rows[1]["type"], "movie");
        // The character rides on the CREDIT, keyed by the person the headshot opened.
        assert_eq!(rows[0]["Role"][0]["id"], 3_000_000_638i64);
        assert_eq!(rows[0]["Role"][0]["role"], "Walter White");
        assert_eq!(rows[1]["Role"][0]["role"], "Neo");
    }

    /// A person id the shim does not know is an EMPTY container, not an error: the person page must
    /// settle on "nothing here" rather than retry a fetch that can never succeed.
    #[test]
    fn an_unknown_person_id_answers_an_empty_container() {
        let shim = Arc::new(Shim::new(Arc::new(TmdbMetaBackend), Config::default()));
        for id in ["123", "2999999999", "not-a-number"] {
            let response = shim.handle(&Request {
                method: "GET".into(),
                path: format!("/library/people/{id}/media"),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: Vec::new(),
            });
            assert_eq!(response.status, 200, "id {id}");
            let body: Value = serde_json::from_slice(&response.body).unwrap();
            assert_eq!(body["MediaContainer"]["Metadata"], json!([]), "id {id}");
        }
    }

    /// Every headshot carries the GLOBAL person identity as `tagKey` — the id the person page's
    /// biography and filmography reads are addressed to, and one this shim answers itself.
    #[test]
    fn a_headshot_carries_the_shim_person_guid() {
        let role = tmdb_role(&TmdbCast {
            id: 638,
            name: "Hugh Jackman".into(),
            character: "Logan".into(),
            profile_path: None,
        })
        .expect("a named headshot");
        assert_eq!(role["id"], 3_000_000_638i64);
        assert_eq!(role["tagKey"], "nuvio-person-638");
        assert_eq!(person_id_of_guid("nuvio-person-638"), Some(638));
        // A real plex.tv tagKey (and a truncated synthetic one) is not ours: the routes answer it
        // with an empty container rather than guessing a person.
        assert_eq!(person_id_of_guid("nuvio-person-"), None);
        assert_eq!(person_id_of_guid("5d77682aeb5d26001f1de4b0"), None);
    }

    /// The filmography's departments: cast leads as "Actor", each crew row carries its job under
    /// its own department, and every row's `ratingKey` is the `tmdb:<id>` a library row's
    /// `nuvio://…/tmdb:<id>` guid ends in — the availability join.
    #[test]
    fn a_persons_career_is_grouped_by_department() {
        let shim = Arc::new(Shim::new(Arc::new(TmdbMetaBackend), Config::default()));
        let cast = vec![TmdbCredit {
            id: 603,
            media_type: "movie".into(),
            title: "The Matrix".into(),
            release_date: Some("1999-03-31".into()),
            character: "Neo".into(),
            poster_path: Some("/matrix.jpg".into()),
            ..Default::default()
        }];
        let crew = vec![
            TmdbCredit {
                id: 155,
                media_type: "movie".into(),
                title: "The Dark Knight".into(),
                release_date: Some("2008-07-16".into()),
                department: "Directing".into(),
                job: "Director".into(),
                ..Default::default()
            },
            TmdbCredit {
                id: 1396,
                media_type: "tv".into(),
                name: "Breaking Bad".into(),
                first_air_date: Some("2008-01-20".into()),
                department: "Writing".into(),
                job: "Writer".into(),
                ..Default::default()
            },
            // TMDB's catch-all bucket is Plex's "Other", not a tab called "Crew".
            TmdbCredit {
                id: 27205,
                media_type: "movie".into(),
                title: "Inception".into(),
                department: "Crew".into(),
                job: "Thanks".into(),
                ..Default::default()
            },
        ];
        let groups = shim.person_credit_groups(&cast, &crew);
        assert_eq!(groups.len(), 4, "Actor, then one group per crew department");
        assert_eq!(groups[0]["type"], "actor");
        assert_eq!(groups[0]["title"], "Actor");
        assert_eq!(groups[0]["size"], 1);
        assert_eq!(groups[0]["Credit"][0]["role"], "Neo");
        assert_eq!(groups[0]["Credit"][0]["order"], 0);
        assert_eq!(groups[0]["Credit"][0]["Metadata"]["ratingKey"], "tmdb:603");
        assert_eq!(groups[0]["Credit"][0]["Metadata"]["type"], "movie");
        assert_eq!(groups[0]["Credit"][0]["Metadata"]["year"], 1999);
        let directing = groups
            .iter()
            .find(|g| g["type"] == "director")
            .expect("the directing tab");
        assert_eq!(directing["title"], "Director");
        assert_eq!(directing["Credit"][0]["role"], "Director");
        // Renaming a department to Plex's name does not lose the item kind: a show stays a show.
        let writing = groups
            .iter()
            .find(|g| g["type"] == "writer")
            .expect("the writing tab");
        assert_eq!(writing["Credit"][0]["Metadata"]["type"], "show");
        assert_eq!(writing["Credit"][0]["Metadata"]["title"], "Breaking Bad");
        let other = groups
            .iter()
            .find(|g| g["type"] == "other")
            .expect("the Other tab");
        assert_eq!(other["title"], "Other");
        assert_eq!(other["Credit"][0]["role"], "Thanks");
    }

    /// The header record is TMDB's person record in Discover's spelling, including the department
    /// counts the roles line and the Filmography pill read.
    #[test]
    fn a_person_header_states_their_facts_and_departments() {
        let shim = Arc::new(Shim::new(Arc::new(TmdbMetaBackend), Config::default()));
        let person = TmdbPerson {
            id: 638,
            name: "Hugh Jackman".into(),
            biography: "An Australian actor.".into(),
            birthday: Some("1968-10-12".into()),
            deathday: None,
            place_of_birth: Some("Sydney, Australia".into()),
            known_for_department: Some("Acting".into()),
            profile_path: Some("/portrait.jpg".into()),
        };
        let cast = vec![TmdbCredit {
            id: 603,
            media_type: "movie".into(),
            title: "The Matrix".into(),
            character: "Neo".into(),
            ..Default::default()
        }];
        let crew = vec![
            TmdbCredit {
                id: 155,
                media_type: "movie".into(),
                title: "The Dark Knight".into(),
                department: "Directing".into(),
                job: "Director".into(),
                ..Default::default()
            },
            TmdbCredit {
                id: 27205,
                media_type: "movie".into(),
                title: "Inception".into(),
                department: "Crew".into(),
                job: "Thanks".into(),
                ..Default::default()
            },
        ];
        let row = shim.person_profile_row(&person, &cast, &crew);
        assert_eq!(row["title"], "Hugh Jackman");
        assert_eq!(row["summary"], "An Australian actor.");
        assert_eq!(row["bornAt"], "1968-10-12");
        assert_eq!(row["diedAt"], "");
        assert_eq!(row["birthPlace"], "Sydney, Australia");
        assert_eq!(row["knownFor"], "Acting");
        assert_eq!(row["thumb"], "https://image.tmdb.org/t/p/w300/portrait.jpg");
        assert_eq!(
            row["CreditType"][0],
            json!({"type": "actor", "title": "Actor"})
        );
        assert_eq!(
            row["CreditType"][1],
            json!({"type": "director", "title": "Director"})
        );
        assert_eq!(
            row["CreditType"].as_array().unwrap().len(),
            2,
            "Crew is a tab, not a role"
        );
    }

    /// A guid this shim never handed out is an EMPTY container on both routes — the answer a real
    /// provider gives for someone it has never heard of, so the page settles instead of retrying.
    #[test]
    fn an_unknown_person_guid_answers_empty_containers() {
        let shim = Arc::new(Shim::new(Arc::new(TmdbMetaBackend), Config::default()));
        for (path, key) in [
            ("/library/people/nuvio-person-", "Metadata"),
            ("/library/people/somebody-else", "Metadata"),
            ("/library/people/somebody-else/credits", "CreditGroup"),
        ] {
            let response = shim.handle(&Request {
                method: "GET".into(),
                path: path.into(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: Vec::new(),
            });
            assert_eq!(response.status, 200, "{path}");
            let body: Value = serde_json::from_slice(&response.body).unwrap();
            assert_eq!(body["MediaContainer"][key], json!([]), "{path}");
        }
    }

    #[test]
    fn tmdb_show_rows_use_plex_show_fields() {
        let shim = Arc::new(Shim::new(Arc::new(TmdbMetaBackend), Config::default()));
        let show = TmdbShow {
            id: 1396,
            name: "Breaking Bad".into(),
            poster_path: Some("/poster.jpg".into()),
            first_air_date: Some("2008-01-20".into()),
            ..Default::default()
        };
        let fallback = shim.tmdb_show_recommendation_row(&show);
        assert_eq!(fallback["ratingKey"], "2000001396");
        assert_eq!(fallback["type"], "show");
        assert_eq!(fallback["title"], "Breaking Bad");
        assert_eq!(fallback["year"], 2008);
        assert_eq!(
            fallback["thumb"],
            "https://image.tmdb.org/t/p/w300/poster.jpg"
        );

        let details = TmdbShowDetails {
            show: TmdbShow {
                overview: Some("TMDB summary".into()),
                backdrop_path: Some("/backdrop.jpg".into()),
                genres: vec![plx_stremio::addons_tmdb::TmdbGenre {
                    id: 18,
                    name: "Drama".into(),
                }],
                ..show
            },
            credits: plx_stremio::addons_tmdb::TmdbCredits {
                cast: vec![TmdbCast {
                    id: 638,
                    name: "Actor Name".into(),
                    character: "Character Name".into(),
                    profile_path: Some("/actor.jpg".into()),
                }],
                crew: vec![],
            },
            ..Default::default()
        };
        let row = shim.tmdb_show_details_row(&details, RatingKey(2_000_001_396));
        assert_eq!(row["ratingKey"], "2000001396");
        assert_eq!(row["key"], "/library/metadata/2000001396");
        assert_eq!(row["type"], "show");
        assert_eq!(row["Role"][0]["tag"], "Actor Name");
        assert_eq!(row["Role"][0]["role"], "Character Name");
        assert_eq!(row["Genre"][0]["tag"], "Drama");
        assert_eq!(row["duration"], 2_700_000);
        assert_eq!(row["summary"], "TMDB summary");
        assert_eq!(row["originallyAvailableAt"], "2008-01-20");
        assert_eq!(row["art"], "https://image.tmdb.org/t/p/w300/backdrop.jpg");
    }

    #[derive(Default)]
    struct RecordingBackend {
        streams: Mutex<Vec<(String, String)>>,
        subtitles: Mutex<Vec<(String, String)>>,
    }

    impl Backend for RecordingBackend {
        fn catalogs(&self) -> Vec<CatalogInfo> {
            Vec::new()
        }
        fn all_catalogs(&self) -> Vec<CatalogInfo> {
            Vec::new()
        }
        fn catalog_page(
            &self,
            _key: &str,
            _skip: u32,
            _genre: Option<&str>,
        ) -> Fetch<MetaPreview> {
            crate::shim_backend::Fetch::ok(Vec::new(), 1, 1)
        }
        fn search(&self, _query: &str) -> Vec<(CatalogInfo, Vec<MetaPreview>)> {
            Vec::new()
        }
        fn meta(&self, _type_: &str, _id_: &str) -> Fetch<Meta> {
            Fetch::ok(Vec::new(), 0, 1)
        }
        fn streams(
            &self,
            type_: &str,
            id: &str,
            _deadline: Duration,
            _on_batch: &mut dyn FnMut(&[Stream]),
        ) -> Vec<Stream> {
            self.streams
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push((type_.into(), id.into()));
            Vec::new()
        }
        fn subtitles(&self, type_: &str, id: &str) -> Vec<plx_stremio::model::Subtitle> {
            self.subtitles
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push((type_.into(), id.into()));
            Vec::new()
        }
    }

    /// Regression: Movies / TV Shows Recommended must show the full browse list (all_catalogs),
    /// not just home_catalogs(). A backend returning 1 home + 1 hidden catalog makes /hubs
    /// contain 1 hub but /hubs/sections/1 contain 2.
    #[derive(Default)]
    struct TwoCatalogBackend {
        // 1 movie home catalog, 1 movie hidden catalog
        m_home: Mutex<Vec<CatalogInfo>>,
        m_hidden: Mutex<Vec<CatalogInfo>>,
        /// How many times the addon's `meta` was asked: a card the shim already built must not
        /// cost one.
        meta_reads: std::sync::atomic::AtomicUsize,
    }

    impl TwoCatalogBackend {
        fn meta_reads(&self) -> usize {
            self.meta_reads.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl TwoCatalogBackend {
        fn new() -> Self {
            Self {
                meta_reads: std::sync::atomic::AtomicUsize::new(0),
                m_home: std::sync::Mutex::new(vec![CatalogInfo {
                    key: "a/movie/top".into(),
                    title: "Top Movies".into(),
                    type_: "movie".into(),
                    genres: vec![],
                }]),
                m_hidden: std::sync::Mutex::new(vec![CatalogInfo {
                    key: "b/movie/hidden".into(),
                    title: "Hidden Movies".into(),
                    type_: "movie".into(),
                    genres: vec![],
                }]),
            }
        }
    }

    impl Backend for TwoCatalogBackend {
        fn catalogs(&self) -> Vec<CatalogInfo> {
            self.m_home.lock().unwrap().clone()
        }
        fn all_catalogs(&self) -> Vec<CatalogInfo> {
            let home = self.m_home.lock().unwrap().clone();
            let hidden = self.m_hidden.lock().unwrap().clone();
            home.into_iter().chain(hidden).collect()
        }
        fn catalog_page(
            &self,
            key: &str,
            skip: u32,
            _genre: Option<&str>,
        ) -> Fetch<MetaPreview> {
            if skip == 0 {
                Fetch::ok(vec![MetaPreview {
                    id: format!("tt{key}"),
                    type_: "movie".into(),
                    name: format!("Movie for {key}"),
                    poster: None,
                    background: None,
                    logo: None,
                    description: None,
                    release_info: None,
                    imdb_rating: None,
                    ratings: serde_json::Value::Null,
                    mdb_list_ratings: serde_json::Value::Null,
                    rotten_tomatoes_rating: None,
                    genres: vec![],
                    runtime: None,
                    certification: None,
                }], 1, 1)
            } else {
                crate::shim_backend::Fetch::ok(Vec::new(), 1, 1)
            }
        }
        fn search(&self, _query: &str) -> Vec<(CatalogInfo, Vec<MetaPreview>)> {
            Vec::new()
        }
        fn meta(&self, _type_: &str, _id: &str) -> Fetch<Meta> {
            self.meta_reads
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Fetch::ok(Vec::new(), 0, 1)
        }
        fn streams(
            &self,
            _type_: &str,
            _id: &str,
            _deadline: Duration,
            _on_batch: &mut dyn FnMut(&[Stream]),
        ) -> Vec<Stream> {
            Vec::new()
        }
        fn subtitles(&self, _type_: &str, _id: &str) -> Vec<plx_stremio::model::Subtitle> {
            Vec::new()
        }
    }

    #[test]
    fn recommended_rows_show_the_full_browse_list_not_only_home_catalogs() {
        let shim = Arc::new(Shim::new(
            Arc::new(TwoCatalogBackend::new()),
            Config::default(),
        ));
        // /hubs (Home) must stay gated on showInHome: only 1 movie hub (plus Continue Watching).
        let home = serde_json::from_slice::<Value>(
            &shim
                .handle(&Request {
                    method: "GET".into(),
                    path: "/hubs".into(),
                    query: HashMap::new(),
                    headers: HashMap::new(),
                    body: Vec::new(),
                })
                .body,
        )
        .unwrap();
        let home_hubs = home["MediaContainer"]["Hub"].as_array().unwrap();
        let home_movie_hubs = home_hubs.iter().filter(|h| h["type"] == "movie").count();
        assert_eq!(
            home_movie_hubs, 1,
            "Home stays gated on showInHome: {home_hubs:?}"
        );

        // /hubs/sections/1 (Movies Recommended) must show BOTH catalogs, including the hidden one.
        let rec = serde_json::from_slice::<Value>(
            &shim
                .handle(&Request {
                    method: "GET".into(),
                    path: "/hubs/sections/1".into(),
                    query: HashMap::new(),
                    headers: HashMap::new(),
                    body: Vec::new(),
                })
                .body,
        )
        .unwrap();
        let rec_hubs = rec["MediaContainer"]["Hub"].as_array().unwrap();
        let rec_movie_hubs = rec_hubs.iter().filter(|h| h["type"] == "movie").count();
        assert_eq!(
            rec_movie_hubs, 2,
            "Recommended must show all browseable movie catalogs: {rec_hubs:?}"
        );
        let titles: Vec<&str> = rec_hubs
            .iter()
            .filter(|h| h["type"] == "movie")
            .filter_map(|h| h["title"].as_str())
            .collect();
        assert!(titles.contains(&"Top Movies"), "home catalog present");
        assert!(
            titles.contains(&"Hidden Movies"),
            "hidden catalog must appear in Recommended"
        );

        // A row's `key` is read back for its cards. It must page the SAME catalog the row previewed,
        // whatever list the section was built from (Home's list is shorter than the browse list).
        for hub in rec_hubs.iter().filter(|h| h["type"] == "movie") {
            let key = hub["key"].as_str().unwrap();
            let body = serde_json::from_slice::<Value>(
                &shim
                    .handle(&Request {
                        method: "GET".into(),
                        path: key.into(),
                        query: HashMap::new(),
                        headers: HashMap::new(),
                        body: Vec::new(),
                    })
                    .body,
            )
            .unwrap();
            let rows = body["MediaContainer"]["Metadata"].as_array().unwrap();
            assert_eq!(rows.len(), 1, "{key} must page its catalog: {body:?}");
            assert_eq!(
                rows[0]["title"], hub["Metadata"][0]["title"],
                "{key} paged a different catalog than the row previewed"
            );
        }
    }

    /// The hub list pages BY HUB: a window must fetch only that window and report the whole list's
    /// size. A shim that ignored the window re-ran every catalog on every window the client read,
    /// which is what made a Recommended page take a minute to fill in.
    #[test]
    fn a_hub_window_fetches_only_its_rows_and_reports_the_total() {
        let backend = Arc::new(TwoCatalogBackend::new());
        let shim = Arc::new(Shim::new(backend.clone(), Config::default()));
        let get = |path: &str, query: HashMap<String, String>| -> Value {
            serde_json::from_slice(
                &shim
                    .handle(&Request {
                        method: "GET".into(),
                        path: path.into(),
                        query,
                        headers: HashMap::new(),
                        body: Vec::new(),
                    })
                    .body,
            )
            .unwrap()
        };
        let page = |start: usize, size: usize| {
            HashMap::from([
                ("X-Plex-Container-Start".to_string(), start.to_string()),
                ("X-Plex-Container-Size".to_string(), size.to_string()),
            ])
        };
        // Row 0 is Continue Watching; the two movie catalogs follow it.
        let first = get("/hubs/sections/1", page(0, 2));
        let hubs = first["MediaContainer"]["Hub"].as_array().unwrap();
        assert_eq!(hubs.len(), 2, "{first:?}");
        assert_eq!(first["MediaContainer"]["offset"], 0);
        assert_eq!(first["MediaContainer"]["totalSize"], 3, "1 CW + 2 catalogs");

        let second = get("/hubs/sections/1", page(2, 2));
        let hubs = second["MediaContainer"]["Hub"].as_array().unwrap();
        assert_eq!(
            hubs.len(),
            1,
            "the window is the tail of the list: {second:?}"
        );
        assert_eq!(hubs[0]["title"], "Hidden Movies");
        assert_eq!(
            hubs[0]["key"], "/hubs/nuvio/1",
            "the index is the row's place in the list"
        );
        assert_eq!(second["MediaContainer"]["offset"], 2);
        assert_eq!(second["MediaContainer"]["totalSize"], 3);
    }

    /// A LISTING read (`/library/metadata/{rk1},{rk2},…`) must be answered from the cards the shim
    /// already built, not by resolving each one through the addon's `meta` again. Measured on the
    /// sim, a 12-card listing cost 9.2 s that way (addon meta + TMDB per title, serially) and the
    /// page reads its rows one at a time — a Recommended page filled in a row a minute.
    #[test]
    fn a_listing_read_answers_from_cards_already_built() {
        let backend = Arc::new(TwoCatalogBackend::new());
        let shim = Arc::new(Shim::new(backend.clone(), Config::default()));
        let get = |path: &str| -> Value {
            serde_json::from_slice(
                &shim
                    .handle(&Request {
                        method: "GET".into(),
                        path: path.into(),
                        query: HashMap::new(),
                        headers: HashMap::new(),
                        body: Vec::new(),
                    })
                    .body,
            )
            .unwrap()
        };
        // Build the row, which is what remembers its cards.
        let hub = get("/hubs/sections/1");
        let rows = hub["MediaContainer"]["Hub"][1]["Metadata"]
            .as_array()
            .unwrap()
            .clone();
        let key = rows[0]["ratingKey"].as_str().unwrap().to_string();
        assert_eq!(
            backend.meta_reads(),
            0,
            "a preview row must not need the addon"
        );

        let csv = get(&format!("/library/metadata/{key},{key}"));
        let listed = csv["MediaContainer"]["Metadata"].as_array().unwrap();
        assert_eq!(listed.len(), 2, "{csv:?}");
        assert_eq!(listed[0]["title"], rows[0]["title"]);
        assert_eq!(
            backend.meta_reads(),
            0,
            "a listing must not resolve the addon again: {csv:?}"
        );
    }

    /// A synthetic movie's detail open starts the addon stream fetch in the background:
    /// the same `StreamSlot` the Streams picker polled lazily now starts at the metadata
    /// route (`warm_synthetic_streams`), so clicking a Related movie no longer waits for
    /// Streams to be opened. A synthetic show has no stream id until an episode is chosen,
    /// so it stays slotless; a collection/person never reaches the movie branch. This is
    /// the click-time counterpart of Home's focus prefetch — it fires on the detail open
    /// itself, not on focus, and the picker reuses the slot rather than starting a second
    /// fetch.
    #[test]
    fn synthetic_movie_detail_open_starts_stream_fetch() {
        let backend = Arc::new(RecordingBackend::default());
        let shim = Arc::new(Shim::new(backend.clone(), Config::default()));
        // 1_000_000_603 = TMDB_FALLBACK_KEY_BASE + 603 (The Matrix).
        shim.warm_synthetic_streams(RatingKey(1_000_000_603));
        // The slot spawns its stream/subtitle workers as threads: wait for them to report.
        for _ in 0..100 {
            if !backend.streams.lock().unwrap().is_empty()
                && !backend.subtitles.lock().unwrap().is_empty()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let asked = backend.streams.lock().unwrap().clone();
        assert_eq!(asked.len(), 1, "{asked:?}");
        assert_eq!(asked[0].0, "movie");
        assert!(
            matches!(asked[0].1.as_str(), "tmdb:603" | "tt0133093"),
            "the addon was asked for {:?}, which is not the Matrix",
            asked[0].1
        );
        assert_eq!(
            backend.subtitles.lock().unwrap().clone(),
            asked,
            "streams and subtitles ask for the same title id"
        );
        // The slot exists in the shim's map: `/nuvio/streams` now polls a running fetch
        // instead of creating one.
        assert!(shim.stream_state.streams.lock().unwrap().contains_key(&RatingKey(1_000_000_603)));
        // A repeat detail open reuses the slot — no second worker pair.
        shim.warm_synthetic_streams(RatingKey(1_000_000_603));
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(
            backend.streams.lock().unwrap().len(),
            1,
            "a second open must reuse the slot, not spawn again"
        );
        // Synthetic shows and collections never get a slot: no stream id exists for them.
        shim.warm_synthetic_streams(RatingKey(2_000_000_603)); // show base
        shim.warm_synthetic_streams(RatingKey(4_000_000_234)); // collection base
        shim.warm_synthetic_streams(RatingKey(3_000_000_638)); // person base
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(
            backend.streams.lock().unwrap().len(),
            1,
            "shows/collections/persons must not start a stream fetch: {:?}",
            backend.streams.lock().unwrap()
        );
    }

    /// A provider outage must look like an outage, not like a title with no streams. The old slot
    /// cached the empty vector for 30 minutes and the picker stopped polling at `complete`, so a
    /// transient failure left an empty, un-retryable Streams menu.
    #[derive(Default)]
    struct FaultStreamBackend {
        calls: std::sync::atomic::AtomicUsize,
    }

    impl Backend for FaultStreamBackend {
        fn catalogs(&self) -> Vec<CatalogInfo> { Vec::new() }
        fn catalog_page(&self, _: &str, _: u32, _: Option<&str>) -> Fetch<MetaPreview> { crate::shim_backend::Fetch::ok(Vec::new(), 1, 1) }
        fn search(&self, _: &str) -> Vec<(CatalogInfo, Vec<MetaPreview>)> { Vec::new() }
        fn meta(&self, _: &str, _: &str) -> Fetch<Meta> { crate::shim_backend::Fetch::ok(Vec::new(), 0, 1) }
        fn streams(&self, _: &str, _: &str, _: Duration, _: &mut dyn FnMut(&[Stream])) -> Vec<Stream> { Vec::new() }
        fn subtitles(&self, _: &str, _: &str) -> Vec<plx_stremio::model::Subtitle> { Vec::new() }
        fn streams_fetch(
            &self,
            _: &str,
            _: &str,
            _: Duration,
            _: &mut dyn FnMut(&[Stream]),
        ) -> crate::shim_backend::Fetch<Stream> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            crate::shim_backend::Fetch::with_fault(Vec::new(), 0, 1)
        }
    }

    #[test]
    fn a_stream_fault_is_reported_and_an_explicit_retry_refetches() {
        let backend = Arc::new(FaultStreamBackend::default());
        let shim = Arc::new(Shim::new(backend.clone(), Config::default()));
        let rk = RatingKey(1_000_000_603);
        shim.warm_synthetic_streams(rk);
        for _ in 0..200 {
            let done = shim.stream_state.streams.lock().unwrap().get(&rk)
                .is_some_and(|s| s.state.lock().unwrap().done);
            if done { break; }
            std::thread::sleep(Duration::from_millis(5));
        }
        let request = |retry: bool| {
            let mut query = HashMap::from([("ratingKey".into(), rk.to_string())]);
            if retry { query.insert("retry".into(), "1".into()); }
            Request { method: "GET".into(), path: "/nuvio/streams".into(), query,
                headers: HashMap::new(), body: Vec::new() }
        };
        let response = shim.handle(&request(false));
        let answer: Value = serde_json::from_slice(&response.body).unwrap();
        assert_eq!(answer["failed"], true, "a dead addon is not an empty library");
        assert_eq!(answer["faulted"], true);
        assert_eq!(answer["complete"], true, "the picker must stop polling a settled fault");
        assert_eq!(answer["streams"].as_array().unwrap().len(), 0);
        let calls = backend.calls.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(calls, 1);
        // Ordinary polls during the backoff must not hammer a dead host.
        let _ = shim.handle(&request(false));
        let _ = shim.handle(&request(false));
        assert_eq!(backend.calls.load(std::sync::atomic::Ordering::SeqCst), calls);
        // The viewer's Retry bypasses the backoff and starts a fresh fan-out.
        let _ = shim.handle(&request(true));
        for _ in 0..200 {
            let done = shim.stream_state.streams.lock().unwrap().get(&rk)
                .is_some_and(|s| s.state.lock().unwrap().done);
            if done { break; }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(backend.calls.load(std::sync::atomic::Ordering::SeqCst), calls + 1);
    }

    /// Counts streams/subtitle fetches instead of touching a network, for the
    /// slot-warm pins below.
    #[derive(Default)]
    struct CountingStreamBackend {
        calls: std::sync::atomic::AtomicUsize,
        subs_calls: std::sync::atomic::AtomicUsize,
    }

    impl Backend for CountingStreamBackend {
        fn catalogs(&self) -> Vec<CatalogInfo> { Vec::new() }
        fn catalog_page(&self, _: &str, _: u32, _: Option<&str>) -> Fetch<MetaPreview> { crate::shim_backend::Fetch::ok(Vec::new(), 0, 1) }
        fn search(&self, _: &str) -> Vec<(CatalogInfo, Vec<MetaPreview>)> { Vec::new() }
        fn meta(&self, type_: &str, id: &str) -> Fetch<Meta> {
            crate::shim_backend::Fetch::ok(vec![Meta {
                id: id.into(), type_: type_.into(), name: "T".into(),
                runtime: Some("90 min".into()), ..Default::default()
            }], 1, 1)
        }
        fn streams(&self, _: &str, _: &str, _: Duration, _: &mut dyn FnMut(&[Stream])) -> Vec<Stream> { Vec::new() }
        fn subtitles(&self, _: &str, _: &str) -> Vec<plx_stremio::model::Subtitle> {
            self.subs_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Vec::new()
        }
        fn streams_fetch(
            &self,
            _: &str,
            _: &str,
            _: Duration,
            _: &mut dyn FnMut(&[Stream]),
        ) -> crate::shim_backend::Fetch<Stream> {
            use std::sync::atomic::Ordering::SeqCst;
            self.calls.fetch_add(1, SeqCst);
            std::thread::sleep(Duration::from_millis(60));
            crate::shim_backend::Fetch::ok(Vec::new(), 0, 1)
        }
    }

    /// A listing read (`warm=false`: a CSV caption batch over a shelf's titles) builds the
    /// row only — it must not spawn the streams/subs slot at all. That warm-per-title
    /// cascade is what turned one show-detail open into hundreds of addon requests
    /// (2026-12-10). The control read (`warm=true`, a detail open) fetches exactly once.
    #[test]
    fn a_listing_read_warms_no_streams_or_subs() {
        use std::sync::atomic::Ordering::SeqCst;
        let backend = Arc::new(CountingStreamBackend::default());
        let shim = Arc::new(Shim::new(backend.clone(), Config::default()));
        shim.bind_self();
        let ident = Ident::Title { type_: "movie".into(), id: "tt7654321".into() };
        let rk = shim.keys.key_of(&ident);

        let row = shim.item_probed_warm(rk, None, false).expect("a listing row");
        assert_eq!(row.0["Media"].as_array().map(Vec::len), Some(0), "listing rows carry no Media: {}", row.0);
        assert_eq!(backend.calls.load(SeqCst), 0, "a listing read must not fetch streams");
        assert_eq!(backend.subs_calls.load(SeqCst), 0, "a listing read must not fetch subs");

        shim.item_probed_warm(rk, None, true).expect("a warm row");
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let done = shim.stream_state.streams.lock().unwrap_or_else(|e| e.into_inner())
                .get(&rk).is_some_and(|s| {
                    let st = s.state.lock().unwrap();
                    st.done && st.subs_done
                });
            if done { break; }
            assert!(Instant::now() < deadline, "the warm fetch must complete");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(backend.calls.load(SeqCst), 1, "a detail read fetches streams exactly once");
        assert_eq!(backend.subs_calls.load(SeqCst), 1, "and its subs sweep exactly once");
    }

    /// A relaunch starts with an empty in-memory catalog map. If the durable window holds the
    /// rows, Home must be answered from redb without asking the addon at all.
    #[derive(Default)]
    struct CountingCatalogBackend {
        calls: std::sync::atomic::AtomicUsize,
    }

    impl Backend for CountingCatalogBackend {
        fn catalogs(&self) -> Vec<CatalogInfo> {
            vec![CatalogInfo {
                key: "a/movie/top".into(), title: "Top Movies".into(),
                type_: "movie".into(), genres: vec![],
            }]
        }
        fn catalog_page(&self, _: &str, _: u32, _: Option<&str>) -> Fetch<MetaPreview> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Fetch::ok(vec![MetaPreview { id: "tt-fresh".into(), type_: "movie".into(), name: "Fresh".into(), ..Default::default() }], 1, 1)
        }
        fn search(&self, _: &str) -> Vec<(CatalogInfo, Vec<MetaPreview>)> { Vec::new() }
        fn meta(&self, _: &str, _: &str) -> Fetch<Meta> { crate::shim_backend::Fetch::ok(Vec::new(), 0, 1) }
        fn streams(&self, _: &str, _: &str, _: Duration, _: &mut dyn FnMut(&[Stream])) -> Vec<Stream> { Vec::new() }
        fn subtitles(&self, _: &str, _: &str) -> Vec<plx_stremio::model::Subtitle> { Vec::new() }
    }

    #[test]
    fn a_relaunch_reads_catalog_pages_from_the_durable_window() {
        let backend = Arc::new(CountingCatalogBackend::default());
        let shim = Arc::new(Shim::new(
            backend.clone(),
            Config { store: Some(temp_test_store()), ..Config::default() },
        ));
        let ns = shim.catalog_state.ns.read().unwrap_or_else(|e| e.into_inner()).clone();
        let key = crate::shim_catalog_cache::CatalogCache::key(&ns, "a/movie/top", None);
        shim.catalog_state.durable.put(&key, vec![MetaPreview {
            id: "tt-cached".into(), type_: "movie".into(), name: "Cached".into(), ..Default::default()
        }], true);
        // Simulate the process restart: the in-memory map is empty, the durable row is not.
        shim.catalog_state.windows.lock().unwrap_or_else(|e| e.into_inner()).clear();
        let (rows, _) = shim.catalog_range("a/movie/top", None, None, None, 0, 10, Duration::ZERO);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "tt-cached");
        assert_eq!(backend.calls.load(std::sync::atomic::Ordering::SeqCst), 0,
            "a fresh durable window must not touch the addon");
    }

    /// a stale shelf is served from local rows but revalidated in the background,
    /// replacing those rows from page 0 rather than appending to them. The caller never waits on
    /// the addon, so a long gap between launches cannot make Home slow.
    #[test]
    fn a_stale_catalog_is_revalidated_from_page_zero() {
        let backend = Arc::new(CountingCatalogBackend::default());
        let shim = Arc::new(Shim::new(backend.clone(), Config::default()));
        let k = ("a/movie/top".to_string(), None);
        let entry = Arc::new(Mutex::new(CatalogCache {
            at: Instant::now() - CATALOG_TTL - Duration::from_secs(1),
            rows: vec![MetaPreview {
                id: "tt-stale".into(),
                type_: "movie".into(),
                name: "Stale".into(),
                ..Default::default()
            }],
            exhausted: true,
            filling: false,
            refreshing: false,
            retry_at: None,
            cv: Arc::new(Condvar::new()),
        }));
        shim.catalog_state.windows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(k.clone(), Arc::clone(&entry));

        shim.ensure_catalog_fill(&k, &entry, None, None, 10);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let rows = entry.lock().unwrap_or_else(|e| e.into_inner()).rows.clone();
            if rows.len() == 1 && rows[0].id == "tt-fresh" {
                break;
            }
            assert!(Instant::now() < deadline, "the stale entry was never revalidated");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(backend.calls.load(Ordering::SeqCst) >= 1);
        assert!(entry.lock().unwrap_or_else(|e| e.into_inner()).at.elapsed() < CATALOG_TTL);
    }

    #[test]
    fn synthetic_rating_keys_reach_addons_as_tmdb_ids() {
        let backend = Arc::new(RecordingBackend::default());
        let shim = Arc::new(Shim::new(backend.clone(), Config::default()));
        let get = || Request {
            method: "GET".into(),
            path: "/nuvio/streams".into(),
            query: HashMap::from([("ratingKey".into(), "1000000603".into())]),
            headers: HashMap::new(),
            body: Vec::new(),
        };
        let body = |r: &Response| serde_json::from_slice::<Value>(&r.body).unwrap();
        assert_eq!(shim.handle(&get()).status, 200);
        // The slot starts its stream and subtitle workers as threads: wait for them to report.
        for _ in 0..100 {
            if !backend.streams.lock().unwrap().is_empty()
                && !backend.subtitles.lock().unwrap().is_empty()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        // WHICH spelling reaches the addon is a build fact, not this test's subject: `addon_id_for`
        // turns `tmdb:603` into its IMDb id when a TMDB key is compiled in AND the lookup answers (an
        // addon indexes better by `tt`), and passes `tmdb:603` through otherwise — so a checkout built
        // with `nuvio.local.env` asks for `tt0133093` and a CI build without the secret asks for
        // `tmdb:603`. Both name the Matrix, and a failed lookup falls back to the tmdb id, so this
        // holds offline too. What the route promises, and what this pins, is that a synthetic
        // ratingKey reaches the addon as THAT title — not as the key's decimal digits.
        let asked = backend.streams.lock().unwrap().clone();
        assert_eq!(asked.len(), 1, "{asked:?}");
        assert_eq!(asked[0].0, "movie");
        assert!(
            matches!(asked[0].1.as_str(), "tmdb:603" | "tt0133093"),
            "the addon was asked for {:?}, which is not the Matrix",
            asked[0].1
        );
        let subtitle_ids = backend.subtitles.lock().unwrap().clone();
        assert_eq!(
            subtitle_ids, asked,
            "streams and subtitles ask for the same title id"
        );
        // A movie has no streams from this backend, but the list is finished: the picker must stop
        // asking rather than poll to its retry limit.
        assert_eq!(body(&shim.handle(&get()))["complete"], true);
    }

    /// **The sidecars ride the poll.** A play planned before the subtitle addons answered (the
    /// deck's straight-to-player press) has only the tracks `/decision` already had; the same
    /// `/nuvio/streams` answer carries the ranked sidecars so the player's track list can gain the
    /// late ones. Ids are the ones the shim serves at `/library/streams/{id}`.
    #[test]
    fn nuvio_streams_carries_the_ranked_sidecars() {
        struct OneSidecarBackend;
        impl Backend for OneSidecarBackend {
            fn catalogs(&self) -> Vec<CatalogInfo> { Vec::new() }
            fn all_catalogs(&self) -> Vec<CatalogInfo> { Vec::new() }
            fn catalog_page(&self, _: &str, _: u32, _: Option<&str>) -> Fetch<MetaPreview> {
                crate::shim_backend::Fetch::ok(Vec::new(), 1, 1)
            }
            fn search(&self, _: &str) -> Vec<(CatalogInfo, Vec<MetaPreview>)> { Vec::new() }
            fn meta(&self, _: &str, _: &str) -> Fetch<Meta> { crate::shim_backend::Fetch::ok(Vec::new(), 0, 1) }
            fn streams(
                &self,
                _: &str,
                _: &str,
                _: Duration,
                _: &mut dyn FnMut(&[Stream]),
            ) -> Vec<Stream> {
                vec![Stream { url: Some("https://example.invalid/movie.mkv".into()), ..Default::default() }]
            }
            fn subtitles(&self, _: &str, _: &str) -> Vec<plx_stremio::model::Subtitle> {
                // The real ordering: the sub addons answer after the last stream. The play must
                // not wait for them, and the poll must not stop when the streams do.
                std::thread::sleep(Duration::from_millis(30));
                vec![plx_stremio::model::Subtitle {
                    url: "https://example.invalid/sub-en.srt".into(),
                    lang: "en".into(),
                    movie_release_name: Some("A Release".into()),
                    ..Default::default()
                }]
            }
        }
        let shim = Arc::new(Shim::new(Arc::new(OneSidecarBackend), Config::default()));
        let get = || Request {
            method: "GET".into(),
            path: "/nuvio/streams".into(),
            query: HashMap::from([("ratingKey".into(), "1000000603".into())]),
            headers: HashMap::new(),
            body: Vec::new(),
        };
        // Streams complete first and the play-start poll may stop only when BOTH flags say done.
        let mut last = Value::Null;
        for _ in 0..200 {
            last = serde_json::from_slice(&shim.handle(&get()).body).unwrap();
            if last["complete"] == true {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(last["complete"], true, "{last}");
        assert_eq!(last["subtitlesComplete"], false, "the streams finish before the sidecars: {last}");
        // The slot's stream and subtitle workers are threads: poll like the player's picker does.
        for _ in 0..200 {
            last = serde_json::from_slice(&shim.handle(&get()).body).unwrap();
            if last["subtitlesComplete"] == true {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(last["subtitlesComplete"], true, "{last}");
        let subs = last["subtitles"].as_array().expect("the answer carries a subtitles list");
        assert_eq!(subs.len(), 1, "{last}");
        assert_eq!(subs[0]["lang"], "en", "{last}");
        assert!(subs[0]["id"].as_i64().is_some_and(|id| id > 0), "a sidecar without an id names no /library/streams key: {last}");
        assert!(!last["streams"].as_array().unwrap().is_empty(), "{last}");
    }

    /// The Audio tab's Boost dialog / Normalize loudness toggles exist because a real PMS analyzes
    /// the track and does the DSP (`serverinfo::Subscription` gates the offer on Plex Pass). This
    /// shim never will, so it must not claim to be a Plex Pass server: saying yes drew both rows
    /// and then "your Plex server needs to scan its sound first" for the whole session.
    #[test]
    fn the_shim_is_not_a_plex_pass_server() {
        let shim = Arc::new(Shim::new(Arc::new(RecordingBackend::default()), Config::default()));
        let body: Value = serde_json::from_slice(
            &shim
                .handle(&Request {
                    method: "GET".into(),
                    path: "/".into(),
                    query: HashMap::new(),
                    headers: HashMap::new(),
                    body: Vec::new(),
                })
                .body,
        )
        .unwrap();
        assert_eq!(body["MediaContainer"]["myPlexSubscription"], false, "{body}");
    }

    /// The swarm warm's gate: a key with no resume point, or no remembered torrent, is inert —
    /// nothing was played there, so no swarm may be dialed. A remembered torrent behind a resume
    /// point admits the warm (the engine call is best effort on its own thread; no engine is
    /// bound under test, and a refused open must still answer 200 rather than break the caller).
    #[test]
    fn nuvio_warm_is_inert_without_a_remembered_torrent() {
        let backend = Arc::new(RecordingBackend::default());
        let shim = Arc::new(Shim::new(backend, Config::default()));
        let get = |rk: &str| Request {
            method: "GET".into(),
            path: "/nuvio/warm".into(),
            query: HashMap::from([("ratingKey".into(), rk.into())]),
            headers: HashMap::new(),
            body: Vec::new(),
        };
        let ok = |r: &Response| {
            serde_json::from_slice::<Value>(&r.body).unwrap()["ok"].as_bool().unwrap_or(true)
        };
        let response = shim.handle(&get("7"));
        assert_eq!(response.status, 200);
        assert!(!ok(&response), "P2P off warms nothing");
        shim.set_p2p(true, None);
        assert!(!ok(&shim.handle(&get("7"))), "a key with no resume point warms nothing");

        shim.watch_sync.watch.progress(RatingKey(7), 60_000, 7_200_000, None);
        assert!(!ok(&shim.handle(&get("7"))), "a resume point with no remembered source warms nothing");

        shim.watch_sync.watch.set_last_stream(
            RatingKey(7),
            crate::shim_store::LastStream {
                info_hash: Some("0123456789abcdef0123456789abcdef01234567".into()),
                ..Default::default()
            },
        );
        assert!(ok(&shim.handle(&get("7"))), "the remembered torrent behind the resume point is admitted");
    }

    #[test]
    fn a_related_show_answers_complete_without_waiting_for_a_stream() {
        let backend = Arc::new(RecordingBackend::default());
        let shim = Arc::new(Shim::new(backend.clone(), Config::default()));
        let response = shim.handle(&Request {
            method: "GET".into(),
            path: "/nuvio/streams".into(),
            query: HashMap::from([("ratingKey".into(), "2000001396".into())]),
            headers: HashMap::new(),
            body: Vec::new(),
        });
        assert_eq!(response.status, 200);
        let body: Value = serde_json::from_slice(&response.body).unwrap();
        // A series has no stream id until an episode is chosen: the answer is an empty FINISHED
        // list, not `complete: false` forever (which made the Source Picker spin).
        assert_eq!(body["complete"], true);
        assert_eq!(body["streams"], json!([]));
        assert!(backend.streams.lock().unwrap().is_empty());
    }
}

/// `.../library/metadata/123` or `123` → 123.
fn trailing_key(s: &str) -> Option<RatingKey> {
    s.trim_end_matches('/').rsplit('/').next()?.parse().ok()
}

/// One local item's identity as Nuvio's account stores it. `content_type` is `"movie"` or
/// `"series"`, and a series row names its episodes, not itself.
struct AccountIdentity {
    content_id: String,
    content_type: &'static str,
    video_id: String,
    season: Option<i64>,
    episode: Option<i64>,
}

/// the addon-set fingerprint comes from the `Backend` seam, so the real
/// `AddonBackend` can report its transport urls and `disabled` flags (catalog keys alone miss a
/// catalog-less addon such as OpenSubtitles) while test backends fall back to their catalogs.
/// Captured at `Shim::new` so the first `addons_changed()` after boot sees no change.
/// the namespace for durable catalog pages. It changes when the addon set changes
/// (Settings or account) OR when an installed manifest adds/renames a catalog or changes its genre
/// options, so a stale row from a different configuration can never be read. A catalog's CONTENT
/// changing is not observable without asking the addon; the 15-minute TTL bounds that instead.
fn catalog_namespace(backend: &dyn Backend) -> String {
    let mut decls: Vec<(String, String, String, Vec<String>)> = backend
        .all_catalogs()
        .into_iter()
        .map(|c| (c.key, c.title, c.type_, c.genres))
        .collect();
    decls.sort();
    // Only the CATALOG role belongs in this namespace: a stream or subtitle toggle must not make a
    // durable catalog page unreachable (it used to, through the whole-set fingerprint).
    format!("{:?}|{:?}", backend.addon_roles().catalog, decls)
}

// per-profile catalog snapshots go in the one redb file's `InstallPrefs` table, through the
// Shim's injected store (see `Shim::profile_pref_get`). A missing key is an ordinary cache miss
// — an older install simply has no snapshot for that profile until its addon set lands again.
fn profile_ns_key(profile: u32) -> String {
    format!("profile_ns:{profile}")
}

fn profile_catalogs_key(profile: u32) -> String {
    format!("profile_catalogs:{profile}")
}

/// One track's tail-reach check: head open for the total size, then the last
/// 64 KiB. `deadline` is passed to the reacher (the production one aborts at
/// it); the caller also bounds its wait by it (see
/// `TrailerState::tracks_reachable_with`).
pub(crate) fn trailer_track_reachable(
    reach: &crate::shim_probe::Reacher,
    label: &str,
    url: &str,
    deadline: Duration,
) -> bool {
    let size = match reach(url, 0, deadline) {
        Ok(size) => size,
        Err(e) => {
            plx_base::eventlog::log(&format!("trailer: dash {label} open failed: {e}"));
            return false;
        }
    };
    if size <= 0 {
        return true;
    }
    let tail = (size - 65_536).max(0);
    if let Err(e) = reach(url, tail, deadline) {
        plx_base::eventlog::log(&format!(
            "trailer: dash {label} throttled — refuses {} of {size}: {e}",
            tail
        ));
        return false;
    }
    true
}

impl Shim {
    pub fn new(backend: Arc<dyn Backend>, cfg: Config) -> Shim {
        let dir = cfg.data_dir.clone();
        let cfg_ts = cfg.torrent_server.clone();
        let cfg_p2p = cfg.p2p_enabled;
        let cfg_token = cfg.token.clone();
        // captured with the other Config fields before `cfg` moves into the Shim.
        let cfg_synthetic = cfg.synthetic;
        // the injected store every durable component below owns a clone of; `cfg` itself
        // (kept on the Shim) owns the Arc the components were opened with.
        let store = cfg.store.clone();
        let initial_fp = backend.addon_roles();
        let initial_ns = catalog_namespace(backend.as_ref());
        // A card with no runtime asks the title's own meta for it once; the answer lands in
        // the same `MetaCache` `preview_row` reads and Home is told to repaint. The fill is
        // this shim's own handle, spawned here with this shim's backend, metas and content
        // generation — never a process-global whose worker a second shim would silently
        // inherit. Host tests carry a disabled handle instead (and build the worker directly in
        // `shim_facts::tests`), so no test ever shares this thread or backend.
        let metas = MetaCache::open_with_store(store.clone(), dir.as_deref());
        let content_gen = Arc::new(AtomicU64::new(0));
        let workers = crate::shim_store::WorkerCount::new();
        #[cfg(not(test))]
        let facts = crate::shim_facts::FactsFill::spawn(
            Arc::clone(&backend),
            Arc::clone(&metas),
            Arc::clone(&content_gen),
            Some(Arc::clone(&workers)),
        );
        #[cfg(test)]
        let facts = crate::shim_facts::FactsFill::disabled();
        let shim = Shim {
            backend,
            keys: Keys::open_with_store(store.clone(), dir.as_deref()),
            watch_sync: WatchSync::new(store.clone(), dir.as_deref()),
            workers,
            cfg,
            live: Mutex::new(crate::shim_livetv::LiveSessions::default()),
            metas,
            enrich: EnrichCache::open_with_store(store.clone(), dir.as_deref()),
            role_fill_attempts: Mutex::new(HashMap::new()),
            facts,
            subtitle_cache: crate::shim_subtitle_cache::SubtitleCache::open(store.clone()),
            addons_fp: Mutex::new(Some(initial_fp)),
            meta_flight: crate::shim_flight::Flight::default(),
            catalog_state: CatalogState::new(store.clone(), initial_ns),
            handoff_state: HandoffState::new(),
            stream_state: StreamState::new(),
            tmdb_state: TmdbState::new(),
            map_seq: AtomicU64::new(0),
            permits: (Mutex::new(CATALOG_PARALLEL), Condvar::new()),
            probes: crate::shim_probe::ProbeCache::default(),
            trailers: crate::shim_trailer::TrailerState::new(),
            torrent_warm_state: TorrentWarmState::new(),
            skipdb: crate::shim_credits::CreditsCache::default(),
            introdb: crate::shim_introdb::SegmentsCache::default(),
            torrent_server: std::sync::RwLock::new(cfg_ts),
            p2p_enabled: AtomicBool::new(cfg_p2p),
            audio_codecs: std::sync::RwLock::new(Vec::new()),
            content_gen,
            catalog_gen: AtomicU64::new(0),
            addon_gen: AtomicU64::new(0),
            catalog_spawns: AtomicU64::new(0),
            hold_state: Mutex::new(HoldState::default()),
            switch_hold_gate: (Mutex::new(()), Condvar::new()),
            me: std::sync::OnceLock::new(),
            // synthetic boots must not load a stored account session from redb;
            // they have no account at all. `new_synthetic` keeps the same routes but starts signed out.
            account: if cfg_synthetic {
                crate::shim_account::Account::new_synthetic(store.clone(), &cfg_token)
            } else {
                crate::shim_account::Account::new(store.clone(), dir.as_deref(), &cfg_token)
            },
        };
        shim
    }

    pub fn bind_self(self: &Arc<Self>) {
        let _ = self.me.set(Arc::downgrade(self));
    }

    /// The injected store this shim was opened with (`cfg.store`, resolved at the boot
    /// boundary in `shim_core::start_on` or passed by the app); `None` only for a directly
    /// built shim with no store, whose components are memory-only. Public so the app's
    /// boot-adjacent seams (P2P persistence, addon-sync fingerprint) read through the same
    /// injected handle instead of the process-global store.
    pub fn store(&self) -> Option<&plx_nuvio_store::Store> {
        self.cfg.store.as_deref()
    }

    fn store_arc(&self) -> Option<Arc<plx_nuvio_store::Store>> {
        self.cfg.store.clone()
    }

    fn profile_pref_get(&self, key: &str) -> Option<Vec<u8>> {
        self.store()?.get(plx_nuvio_store::Table::InstallPrefs, key)
    }

    fn profile_pref_put(&self, key: &str, value: &[u8]) {
        if let Some(store) = self.store() {
            let _ = store.put(plx_nuvio_store::Table::InstallPrefs, key, value);
        }
    }

    /// Record what this profile's addon set installed. Both keys are written on every real
    /// addon-set change, so the namespace and the declarations can never come from different
    /// installs.
    fn store_profile_catalogs(&self, profile: u32, snapshot: &ProfileCatalogs) {
        self.profile_pref_put(&profile_ns_key(profile), snapshot.namespace.as_bytes());
        if let Ok(bytes) = serde_json::to_vec(snapshot) {
            self.profile_pref_put(&profile_catalogs_key(profile), &bytes);
        }
    }

    /// The target profile's cached view at a switch. An install that only has the namespace
    /// key (or neither) still reads as a miss for declarations, never as an error.
    fn load_profile_catalogs(&self, profile: u32) -> Option<ProfileCatalogs> {
        if let Some(bytes) = self.profile_pref_get(&profile_catalogs_key(profile)) {
            if let Some(snapshot) = serde_json::from_slice::<ProfileCatalogs>(&bytes).ok() {
                return Some(snapshot);
            }
        }
        let namespace = String::from_utf8(self.profile_pref_get(&profile_ns_key(profile))?).ok()?;
        Some(ProfileCatalogs {
            namespace,
            home: Vec::new(),
            browse: Vec::new(),
        })
    }

    // ---- account watch progress ------------------------------------------------------------

    /// The identity Nuvio keys a resume point by, for a local ratingKey. **Nuvio names a title by
    /// its IMDb id** (`tt0133093`), not by TMDB: its own apps match Continue Watching on that form,
    /// and a `tmdb:` row they cannot match is as good as missing. `content_id` is the film's or the
    /// series' IMDb id, `video_id` the film's own id or the episode's addon id, and an episode
    /// carries the season/episode pair the account's `progress_key` is built from. `None` for an
    /// item that has no single position to report — a season, a whole series, or a title neither
    /// IMDb nor TMDB can name.
    fn nuvio_watch_identity(&self, rk: RatingKey) -> Option<AccountIdentity> {
        let ident = self.keys.ident(rk).or_else(|| synthetic_ident(rk))?;
        match ident {
            // A series row has no position of its own; its episodes do.
            Ident::Title { type_, .. } if is_series(&type_) => None,
            Ident::Title { type_, id } => {
                let base = split_content_id(&id).0;
                // A local catalog id is usually IMDb already; a Nuvio catalog's `tmdb:<n>` is
                // resolved through TMDB. Falling back to `tmdb:` keeps the old behaviour for an
                // id TMDB has no IMDb counterpart for.
                let content_id = match self.imdb_base(&type_, base) {
                    Some(imdb) => imdb,
                    None => format!("tmdb:{}", tmdb_id(&id, false)?),
                };
                Some(AccountIdentity {
                    video_id: content_id.clone(),
                    content_id,
                    content_type: "movie",
                    season: None,
                    episode: None,
                })
            }
            Ident::Episode { series, video } => {
                // `series` is the addon's series id; the account wants that series' IMDb id.
                let content_id = self
                    .imdb_base("series", &series)
                    .or_else(|| tmdb_id(&series, true).map(|n| format!("tmdb:{n}")))?;
                let (video_base, _) = split_content_id(&video);
                let video_id = self
                    .imdb_base("series", video_base)
                    .map(|base| format!("{base}{}", &video[video_base.len()..]))
                    .unwrap_or_else(|| video.clone());
                let mut numbers = episode_numbers(&video_id);
                if numbers.0.is_none() {
                    // An addon that ids an episode without a `:S:E` tail still has the numbers in
                    // its meta. Without them the account would key every episode of the series to
                    // one row.
                    if let Some((_, meta)) = self.series_of(&series) {
                        if let Some((s, e, _)) =
                            episodes_of(&meta).into_iter().find(|(_, _, v)| v.id == video)
                        {
                            numbers = (Some(i64::from(s)), Some(i64::from(e)));
                        }
                    }
                }
                let (season, episode) = numbers;
                Some(AccountIdentity {
                    content_id,
                    content_type: "series",
                    video_id,
                    season,
                    episode,
                })
            }
            Ident::Season { .. } => None,
        }
    }

    /// Queue one timeline report for the single timeline worker. The route
    /// answers immediately without waiting for the row build or the account
    /// push, exactly as the old thread-per-report spawn did; a report queued
    /// behind a busy worker replaces the older queued report for the same
    /// ratingKey (latest wins), so a slow meta fetch can never pile up
    /// threads or replay stale positions after newer ones.
    fn submit_timeline(self: &Arc<Self>, rk: RatingKey, offset_ms: i64, duration_ms: i64, state: String) {
        if self.watch_sync.timeline.enqueue(rk, offset_ms, duration_ms, state, self.watch_sync.watch.scrobble_generation()) {
            self.spawn_timeline_worker();
        }
    }

    fn spawn_timeline_worker(self: &Arc<Self>) {
        let queue = Arc::clone(&self.watch_sync.timeline);
        let weak = Arc::downgrade(self);
        let guard = self.worker_guard();
        match std::thread::Builder::new().name("pmsshim-timeline".into()).spawn(move || {
            let _guard = guard;
            timeline_worker_loop(queue, weak)
        }) {
            Ok(_) => {
                #[cfg(test)]
                {
                    self.watch_sync.timeline.lock_state().workers_spawned += 1;
                }
            }
            Err(_) => {
                // Leave worker_started clear so the next report retries the
                // spawn instead of queueing into a queue nobody drains.
                let mut st = self.watch_sync.timeline.lock_state();
                st.worker_started = false;
                drop(st);
                self.watch_sync.timeline.cond.notify_all();
            }
        }
    }

    /// Test latch: wait until the queue is empty and the worker is idle.
    #[cfg(test)]
    fn timeline_drain(&self) {
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut st = self.watch_sync.timeline.lock_state();
        while !(st.pending.is_empty() && !st.processing) {
            assert!(Instant::now() < deadline, "timeline worker did not drain");
            let remaining = deadline - Instant::now();
            st = match self.watch_sync.timeline.cond.wait_timeout(st, remaining) {
                Ok((g, _)) => g,
                Err(e) => e.into_inner().0,
            };
        }
    }

    /// The beside-state deps the watch-mirror path on `WatchSync` needs
    /// from this shim: its account, its synthetic flag and its content
    /// generation counter.
    fn watch_sync_deps(&self) -> WatchSyncDeps<'_> {
        WatchSyncDeps {
            account: &self.account,
            synthetic: self.cfg.synthetic,
            content_gen: &*self.content_gen,
        }
    }

    /// Shim wrapper delegating to `WatchSync::stamp_watch_push` (see there).
    fn stamp_watch_push(&self, rk: RatingKey) {
        self.watch_sync.stamp_watch_push(rk);
    }

    /// Next sequence stamp for a bounded session map (see `map_seq`).
    fn next_map_seq(&self) -> u64 {
        self.map_seq.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Record a TMDB fallback movie (see `tmdb_fallbacks`), evicting the oldest-sequence
    /// entry at [`TMDB_FALLBACK_MAX`].
    fn insert_tmdb_fallback(&self, key: RatingKey, movie: TmdbMovie) {
        let seq = self.next_map_seq();
        let mut fallbacks = self.tmdb_state.tmdb_fallbacks.lock().unwrap_or_else(|e| e.into_inner());
        insert_bounded(&mut fallbacks, TMDB_FALLBACK_MAX, key, movie, seq);
    }

    /// The URL behind a subtitle stream id (see `sub_urls`), refreshing its sequence so a
    /// subtitle the player is serving stays newest in the map.
    fn sub_url(&self, sid: i64) -> Option<String> {
        let mut urls = self.stream_state.sub_urls.lock().unwrap_or_else(|e| e.into_inner());
        let url = urls.get(&sid).map(|(_, url)| url.clone())?;
        let seq = self.next_map_seq();
        urls.insert(sid, (seq, url.clone()));
        Some(url)
    }

    /// Record a subtitle stream id's URL (see `sub_urls`), evicting oldest-first at
    /// [`SUB_URL_MAX`].
    fn insert_sub_url(&self, sid: i64, url: String) {
        let seq = self.next_map_seq();
        let mut urls = self.stream_state.sub_urls.lock().unwrap_or_else(|e| e.into_inner());
        insert_bounded(&mut urls, SUB_URL_MAX, sid, url, seq);
    }

    /// Record a torrent marker's resolved URL (see `resolved`), evicting oldest-first at
    /// [`RESOLVED_URL_MAX`].
    fn insert_resolved(&self, key: (RatingKey, String), url: String) {
        let seq = self.next_map_seq();
        let mut resolved = self.stream_state.resolved.lock().unwrap_or_else(|e| e.into_inner());
        insert_bounded(&mut resolved, RESOLVED_URL_MAX, key, url, seq);
    }

    /// Shim wrapper delegating to `WatchSync::enqueue_outbox_progress` (see there).
    fn enqueue_outbox_progress(&self, entry: &plx_stremio::nuvio::WatchProgress) {
        self.watch_sync
            .enqueue_outbox_progress(&self.watch_sync_deps(), entry);
    }

    fn enqueue_outbox_progress_delete(
        &self,
        content_id: &str,
        season: Option<i64>,
        episode: Option<i64>,
    ) {
        self.watch_sync.enqueue_outbox_progress_delete(
            &self.watch_sync_deps(),
            content_id,
            season,
            episode,
        );
    }

    /// Shim wrapper delegating to `WatchSync::enqueue_outbox_watched_push` (see there).
    #[allow(dead_code)] // kept as the Shim-surface name; push_watched_state calls the impl directly
    fn enqueue_outbox_watched_push(&self, item: &plx_stremio::nuvio::WatchedItem) {
        self.watch_sync
            .enqueue_outbox_watched_push(&self.watch_sync_deps(), item);
    }

    /// Shim wrapper delegating to `WatchSync::enqueue_outbox_watched_delete` (see there).
    #[allow(dead_code)] // kept as the Shim-surface name; push_watched_state calls the impl directly
    fn enqueue_outbox_watched_delete(&self, key: &plx_stremio::nuvio::WatchedKey) {
        self.watch_sync
            .enqueue_outbox_watched_delete(&self.watch_sync_deps(), key);
    }

    /// Shim wrapper delegating to `WatchSync::drain_watch_outbox` (see there).
    fn drain_watch_outbox(&self) {
        self.watch_sync.drain_watch_outbox(&self.watch_sync_deps());
    }

    /// Mirror one item's resume point to the account. A paused or stopped report is a real change
    /// and goes at once; a playing one at most once per [`WATCH_PUSH_INTERVAL`]. Returns whether
    /// the immediate mirror landed (the timeline worker drains the outbox after a landing).
    /// A failed mirror queues in the outbox and does NOT stamp the throttle, so the next
    /// report may retry sooner — bounded by the outbox drain's own backoff, not by a full
    /// throttle window, but never a per-report storm either: reports arrive one per few
    /// seconds on the single timeline worker, and each failure coalesces into the same
    /// pending row. A landed mirror clears any pending progress op for the key, since
    /// replaying the older queued payload afterwards would regress the account row.
    fn push_watch_progress(&self, rk: RatingKey, offset_ms: i64, duration_ms: i64, state: &str) -> bool {
        // a synthetic boot never writes the household's viewing record, even if
        // an account session was left in the one store by an earlier real sign-in.
        if self.cfg.synthetic || !self.account.signed_in() {
            return false;
        }
        let settled = matches!(state, "paused" | "stopped");
        {
            let pushes = self.watch_sync.pushes.lock().unwrap_or_else(|e| e.into_inner());
            if !watch_push_due(pushes.get(&rk).copied(), settled, Instant::now()) {
                return false;
            }
        }
        let Some(identity) = self.nuvio_watch_identity(rk) else {
            // Nothing to push and nothing enqueueable (no account identity exists);
            // stamp as the old stamp-before-identity code did, so a playing report for
            // an unnameable title does not re-run identity resolution every few seconds.
            self.stamp_watch_push(rk);
            return false;
        };
        self.watch_sync.watch
            .bind_account_key(&identity.content_id, &identity.video_id, rk);
        let profile = self.account.active_index();
        // A report at or past the ≥90% watched rule finishes the title locally
        // (`WatchState::progress` clears its resume point). Mirroring it as a
        // progress push would leave a live resume row on the account whose
        // stamp ties or beats the local finish stamp, and the next pull would
        // land it straight back in Continue Watching. Delete the account row
        // instead, as a manual mark-watched does; the local tombstone floor
        // covers a delete that fails or has not landed when the pull runs, and
        // the outbox replays it on a later drain.
        if duration_ms > 0 && offset_ms * 10 >= duration_ms * 9 {
            let progress_key = plx_stremio::nuvio::watch_progress_key(
                &identity.content_id,
                identity.season,
                identity.episode,
            );
            return match self.account.delete_watch_progress(&[progress_key.clone()]) {
                Ok(()) => {
                    self.stamp_watch_push(rk);
                    self.watch_sync.outbox.remove_progress(profile, &progress_key);
                    true
                }
                Err(error) => {
                    let status = match error {
                        plx_stremio::model::Error::Status(s) => s,
                        _ => 0,
                    };
                    plx_stremio::nuvio::log_account_event(&format!(
                        "nuvio account: finished-title progress delete failed status={status}"
                    ));
                    self.enqueue_outbox_progress_delete(
                        &identity.content_id,
                        identity.season,
                        identity.episode,
                    );
                    false
                }
            };
        }
        let entry = plx_stremio::nuvio::WatchProgress {
            content_id: identity.content_id,
            content_type: identity.content_type.into(),
            video_id: identity.video_id,
            season: identity.season,
            episode: identity.episode,
            position: offset_ms.max(0),
            duration: duration_ms,
            last_watched: now_secs() * 1000,
        };
        // The key this entry pushes under, captured before the entry moves.
        let progress_key = entry.progress_key();
        match self.account.push_watch_progress(&[entry.clone()]) {
            Ok(()) => {
                self.stamp_watch_push(rk);
                self.watch_sync.outbox.remove_progress(profile, &progress_key);
                true
            }
            Err(error) => {
                let status = match error {
                    plx_stremio::model::Error::Status(s) => s,
                    _ => 0,
                };
                plx_stremio::nuvio::log_account_event(&format!(
                    "nuvio account: progress push failed status={status}"
                ));
                self.enqueue_outbox_progress(&entry);
                false
            }
        }
    }

    /// Shim wrapper delegating to `WatchSync::push_watched_state` (see there):
    /// resolves the identities the moved body needs, past the same
    /// synthetic/signed-out refusal the body re-checks.
    fn push_watched_state(&self, keys: &[RatingKey], watched: bool) {
        if self.cfg.synthetic || !self.account.signed_in() {
            return;
        }
        let identities = keys.iter().map(|rk| self.nuvio_watch_identity(*rk)).collect();
        self.watch_sync
            .push_watched_state(&self.watch_sync_deps(), keys, identities, watched);
    }

    /// Shim wrapper delegating to `WatchSync::delete_account_progress` (see
    /// there): resolves the identity the moved body needs, past the same
    /// synthetic/signed-out refusal the body re-checks.
    fn delete_account_progress(&self, rk: RatingKey) {
        if self.cfg.synthetic || !self.account.signed_in() {
            return;
        }
        let identity = self.nuvio_watch_identity(rk);
        self.watch_sync
            .delete_account_progress(&self.watch_sync_deps(), identity);
    }

    /// Whether a profile's account pull is due. Pure so the boot window policy can be pinned
    /// without a live account: a missing or corrupt stamp is always due, and so is a FUTURE
    /// stamp — a stamp ahead of this TV's clock (written by a clock that was ahead when it
    /// stamped a successful pull, or a corrupt row) would otherwise suppress every pull until
    /// this TV's clock catches up to it, however far out it sits.
    fn watch_pull_due(now: i64, last: Option<i64>, ttl_secs: i64) -> bool {
        last.is_none_or(|at| at > now || now.saturating_sub(at) >= ttl_secs)
    }

    /// Clamp one inbound account stamp to `now + MAX_PULL_STAMP_SKEW_SECS` (see the constant):
    /// plausible ahead-clock stamps pass through untouched, absurd ones stop flooring local
    /// tombstones years into the future. Pure, like [`watch_pull_due`](Self::watch_pull_due).
    fn clamp_pull_stamp(stamp: i64, now: i64) -> i64 {
        stamp.min(now.saturating_add(MAX_PULL_STAMP_SKEW_SECS))
    }

    fn watch_pull_stamp_key(profile: u32) -> String {
        format!("account_watch_pulled_at:{profile}")
    }

    /// Pull the account's resume points and merge them into the local watch state, so Continue
    /// Watching draws what another device played. Runs off the caller's thread.
    pub fn pull_account_watch(&self) {
        // The generation whose deferred hold release this pull owes (armed before the
        // addon sink installed): every exit below finishes it, so the hold cannot
        // outlive the pull. `u64::MAX` when nothing armed it (the boot pull), and
        // finishing that is a no-op.
        let hold_gen = self.armed_hold_pull_gen();
        // defense in depth for the synthetic mode — the boot path already skips
        // the watch sink, but a profile route must not be able to start a pull either.
        if self.cfg.synthetic {
            self.finish_hold_pull(hold_gen);
            return;
        }
        let Some(me) = self.me.get().and_then(|w| w.upgrade()) else {
            self.finish_hold_pull(hold_gen);
            return;
        };
        // The local watch rows are already durable; a relaunch inside the pull window paints them
        // without another account RPC. A fault leaves the stamp untouched so the next launch
        // retries rather than treating a failed pull as a successful one.
        let profile = self.account.active_index();
        let stamp_key = Self::watch_pull_stamp_key(profile);
        let last = self.store()
            .and_then(|s| s.get(plx_nuvio_store::Table::InstallPrefs, &stamp_key))
            .and_then(|b| String::from_utf8(b).ok())
            .and_then(|s| s.parse::<i64>().ok());
        if !Self::watch_pull_due(now_secs(), last, WATCH_PULL_TTL.as_secs() as i64) {
            self.finish_hold_pull(hold_gen);
            return;
        }
        let me_finish = me.clone();
        let spawned = std::thread::Builder::new()
            .name("pmsshim-watch".into())
            .spawn(move || {
                let _guard = me.worker_guard();
                // Replay pending failed pushes first, on this worker thread: a drain
                // that lands before the pulls below converges with the rows about to
                // be merged (the merge's stamp checks treat the echo exactly like a
                // push that landed during playback), and a drain failure — backed
                // off by the outbox — gates neither pull, mirroring their own
                // independence. The synthetic/signed-out refusal is the drain's own.
                me.drain_watch_outbox();
                // Identity resolution for both loops below shares one key-table snapshot
                // and one canonicalisation memo (see `PullKeyScan`): the old per-row
                // clone-and-scan was O(rows × keys) with a possible TMDB lookup per
                // ident per row, all serial on this thread.
                let scan = me.pull_key_scan();
                // Watched history pulls first, on its own: its failure must not
                // gate the resume points below, and theirs must not gate it.
                // Each merge re-checks stamps under the watch lock, so the
                // order cannot resurrect anything either side means to end.
                if let Ok(watched_entries) = me.account.pull_watched_items() {
                    let mut batch = Vec::new();
                    let now = now_secs();
                    for w in &watched_entries {
                        let stamp = Shim::clamp_pull_stamp(w.watched_at / 1000, now);
                        if let Some((rk, video_id)) = me.watched_row_key(profile, w, stamp, &scan) {
                            batch.push(crate::shim_store::RemoteWatchedMerge {
                                key: rk,
                                last_viewed_at: stamp,
                                content_id: w.content_id.clone(),
                                video_id,
                            });
                        }
                    }
                    // For the profile captured at spawn only: a switch mid-flight must not
                    // land this viewer's watched rows in the incoming viewer's file.
                    let applied = me.watch_sync.watch.merge_watched_remotes_for(profile, &batch);
                    if applied > 0 {
                        me.bump_content();
                        plx_stremio::nuvio::log_account_event(&format!(
                            "nuvio account: merged {applied} watched row(s)"
                        ));
                    }
                }
                let Ok(entries) = me.account.pull_watch_progress() else {
                    me.finish_hold_pull(hold_gen);
                    return;
                };
                // The viewer may have switched while the RPC was out. Merging this
                // profile's points into the incoming viewer's file carries one person's
                // progress into another's shelf (seen on device: the primary's whole
                // Continue Watching under a child profile after a fast switch), and
                // stamping would then suppress the correct pull. Drop both; the next
                // switch or boot re-pulls for the then-current profile.
                if me.watch_sync.watch.profile_index() != profile {
                    me.finish_hold_pull(hold_gen);
                    return;
                }
                // The pull-window stamp is written only after the merge below lands
                // (see the end of this worker): stamping before the row snapshots are
                // collected meant a kill in that window left the stamp claiming a
                // pull whose rows never landed, and Continue Watching stayed missing
                // until the window expired.
                // Collect the winners first (row snapshots are the expensive
                // part), then land them all in ONE watch write: the old loop
                // paid a whole-file merge save plus a separate bind save per
                // merged row. The stamp is re-checked under the watch lock
                // in the batch, so a local report racing the pull still wins.
                // Resolution stays serial on this thread (the scan is single-threaded by
                // design and key interning is order-sensitive); only the row snapshots —
                // the expensive meta fetches — fan out below.
                let mut winners: Vec<(RatingKey, i64, i64, i64, String, String)> = Vec::new();
                let now = now_secs();
                for e in entries {
                    // Cheap rejection first: the row snapshot is a meta fetch, so never pay for an
                    // entry the local state already beats.
                    if e.position <= 0 {
                        continue;
                    }
                    let stamp = Shim::clamp_pull_stamp(e.last_watched / 1000, now);
                    let Some(rk) = me.pull_row_key(profile, &e, stamp, &scan) else {
                        continue;
                    };
                    winners.push((rk, e.position, e.duration, stamp, e.content_id, e.video_id));
                }
                // Build the winners' row snapshots in parallel (bounded): `row()` is a meta
                // fetch over thread-safe caches and the single-flight gate, and a pull can
                // carry ~119 winners. A worker that panics rebuilds its chunk serially
                // here, so alignment with `winners` can never shift.
                let rows: Vec<Option<serde_json::Value>> = if winners.len() <= 1 {
                    winners.iter().map(|w| me.row(w.0)).collect()
                } else {
                    let workers = PULL_ROW_WORKERS.min(winners.len());
                    let chunk = winners.len().div_ceil(workers);
                    let parts: Vec<Vec<Option<serde_json::Value>>> = std::thread::scope(|scope| {
                        winners
                            .chunks(chunk)
                            .map(|chunk| {
                                let handle = scope.spawn(||{ chunk.iter().map(|w| me.row(w.0)).collect::<Vec<_>>()});
                                match handle.join() {
                                    Ok(rows) => rows,
                                    Err(_) => chunk.iter().map(|w| me.row(w.0)).collect(),
                                }
                            })
                            .collect()
                    });
                    parts.into_iter().flatten().collect()
                };
                let mut batch = Vec::with_capacity(winners.len());
                for ((rk, offset_ms, duration_ms, stamp, content_id, video_id), row) in
                    winners.into_iter().zip(rows)
                {
                    batch.push(crate::shim_store::RemoteWatchMerge {
                        key: rk,
                        offset_ms,
                        duration_ms,
                        last_viewed_at: stamp,
                        row,
                        content_id,
                        video_id,
                    });
                }
                let merged = me.watch_sync.watch.merge_remotes_and_bind_for(profile, &batch);
                me.account_watch_merged(merged);
                if me.watch_sync.watch.profile_index() == profile {
                    if let Some(store) = me.store() {
                        let _ = store.put(
                            plx_nuvio_store::Table::InstallPrefs,
                            &stamp_key,
                            now_secs().to_string().as_bytes(),
                        );
                    }
                }
                me.finish_hold_pull(hold_gen);
            });
        if spawned.is_err() {
            me_finish.finish_hold_pull(hold_gen);
        }
    }

    /// Shim wrapper delegating to `WatchSync::account_watch_merged` (see there).
    fn account_watch_merged(&self, merged: usize) {
        self.watch_sync
            .account_watch_merged(&self.watch_sync_deps(), merged);
    }

    /// Seed the sealed profile's private store with a fake account's resume points, so a
    /// `nuviolive` agent session boots with a testable Continue Watching shelf (8 cards
    /// from 9 resume points: two episodes of one series group to its newest). This is the
    /// account-pull merge path with synthetic rows instead of RPC rows — same `row()`
    /// snapshots the timeline worker stores, same one-batch durable `WatchState` write,
    /// same content-generation bump — minus the account: no session record is created
    /// (nothing on the local Continue Watching read consults one), nothing is pushed or
    /// pulled, and `push_watch_progress`/`pull_account_watch` stay refused in synthetic
    /// mode, so the fake identity can never reach the network.
    ///
    /// Runs only when the boot armed it (`Config::seed_synthetic_continue_watching` on a
    /// synthetic config — the `nuviolive` Live path alone sets it) AND the active watch
    /// state holds no resume point yet. The second condition is the idempotence and
    /// no-clobber guard in one: a second call this boot, or any boot over a store an
    /// agent already made progress in, seeds nothing.
    pub fn seed_synthetic_continue_watching(&self) -> usize {
        if !self.cfg.synthetic || !self.cfg.seed_synthetic_continue_watching {
            return 0;
        }
        if self.watch_sync.watch.has_resume_points() {
            plx_base::eventlog::log(
                "nuvio: synthetic Continue Watching seed skipped — resume points already present",
            );
            return 0;
        }
        let base = now_secs();
        let mut batch: Vec<crate::shim_store::RemoteWatchMerge> = Vec::new();
        for (index, entry) in SYNTHETIC_CONTINUE_WATCHING_SEED.iter().enumerate() {
            let stamp = base - (index as i64) * 3600;
            let resolved = match entry {
                SyntheticContinueWatchingSeed::Movie { id, .. } => {
                    let rk = self.keys.key_of(&Ident::Title {
                        type_: "movie".into(),
                        id: (*id).into(),
                    });
                    self.row(rk)
                        .map(|row| (rk, (*id).to_string(), (*id).to_string(), row))
                }
                SyntheticContinueWatchingSeed::Episode { series, season, episode, .. } => {
                    let meta = self.meta("series", series);
                    meta.and_then(|m| {
                        episodes_of(&m)
                            .into_iter()
                            .find(|(s, e, _)| s == season && e == episode)
                            .map(|(_, _, v)| v.id.clone())
                    })
                    .and_then(|video_id| {
                        let rk = self.episode_key(series, &video_id);
                        self.row(rk)
                            .map(|row| (rk, (*series).to_string(), video_id, row))
                    })
                }
            };
            let Some((rk, content_id, video_id, row)) = resolved else {
                plx_base::eventlog::log(&format!(
                    "nuvio: synthetic Continue Watching seed skipped {entry:?} — no meta/row",
                ));
                continue;
            };
            let duration_ms = row["duration"]
                .as_i64()
                .filter(|d| *d > 0)
                .unwrap_or(DEFAULT_MOVIE_MS);
            let permille = match entry {
                SyntheticContinueWatchingSeed::Movie { permille, .. } => *permille,
                SyntheticContinueWatchingSeed::Episode { permille, .. } => *permille,
            };
            batch.push(crate::shim_store::RemoteWatchMerge {
                key: rk,
                offset_ms: (duration_ms * permille / 1000).max(1),
                duration_ms,
                last_viewed_at: stamp,
                row: Some(row),
                content_id,
                video_id,
            });
        }
        let applied = self.watch_sync.watch.merge_remotes_and_bind(&batch);
        if applied > 0 {
            self.bump_content();
            plx_base::eventlog::log(&format!(
                "nuvio: SYNTHETIC fake account — seeded {applied} resume point(s) into the private store (no account session, no account network call)",
            ));
        }
        applied
    }

    /// One pull's view of the key table for identity resolution: the ident
    /// snapshot cloned ONCE per pull (the helpers used to clone the whole
    /// table per unbound row — O(rows × keys) clones plus a fresh
    /// canonicalisation, with its possible TMDB lookup, per ident per row),
    /// with canonicalisation memoized per distinct id for the pull's life.
    /// Keys interned mid-pull register themselves via `note_interned`, so a
    /// later row in the other id form still finds them. Pull-scoped and
    /// single-threaded by construction; the RefCells are borrow discipline,
    /// not synchronization.
    fn pull_key_scan(&self) -> PullKeyScan {
        PullKeyScan::new(self.keys.existing_idents())
    }

    /// The account-canonical form of a content id: its IMDb id when one
    /// resolves (the form `nuvio_watch_identity` pushes), else its `tmdb:<n>`
    /// form when it carries a TMDB number, else `None`. Two local idents that
    /// canonicalise alike are the same title in two id forms (`tmdb:550` from
    /// a catalog, `tt0133093` from the account) — the equivalence the pull
    /// dedup below relies on. Without a TMDB resolution neither form proves
    /// the other, and dedup simply finds nothing.
    fn canonical_account_id(&self, type_: &str, id: &str) -> Option<String> {
        let base = split_content_id(id).0;
        if let Some(imdb) = self.imdb_base(type_, base) {
            return Some(imdb);
        }
        tmdb_id(id, is_series(type_)).map(|n| format!("tmdb:{n}"))
    }

    /// The account-canonical form of an episode video id: its series base in
    /// IMDb form (when resolvable) with the `:S:E` tail kept, else the id as-is.
    fn canonical_video_id(&self, video: &str) -> String {
        let (video_base, _) = split_content_id(video);
        match self.imdb_base("series", video_base) {
            Some(base) => format!("{base}{}", &video[video_base.len()..]),
            None => video.to_string(),
        }
    }

    /// The already-interned local key for a title whose account-canonical id
    /// is `canonical_id`, in whichever id form it was first interned under —
    /// or `None` when no local key represents it yet. Reusing this key (and
    /// its local stamp) is what stops an account row in the other id form
    /// from interning a duplicate key with a stamp of 0 that bypasses the
    /// scrobbled key's tombstone. The scan runs only on a canonical miss and
    /// only canonicalises the snapshot it took, never under the Keys lock.
    /// Stored Keys rows are never rewritten: this only declines to intern.
    fn existing_title_key(&self, scan: &PullKeyScan, type_: &str, canonical_id: &str) -> Option<RatingKey> {
        if let Some(k) = self.keys.existing_key_of(&Ident::Title {
            type_: type_.into(),
            id: canonical_id.into(),
        }) {
            return Some(k);
        }
        scan.with_idents(|idents| {
            for (key, ident) in idents {
                if let Ident::Title { type_: t, id } = ident {
                    if is_series(t) == is_series(type_)
                        && scan.title_canon(self, t, id).as_deref() == Some(canonical_id)
                    {
                        return Some(*key);
                    }
                }
            }
            None
        })
    }

    /// The local key an account title row belongs to: the canonical-equivalent
    /// key already interned, else a fresh key under the canonical id (the
    /// pre-existing behaviour for a title this device has never seen).
    fn title_key_for_account_row(&self, scan: &PullKeyScan, type_: &str, content_id: &str) -> RatingKey {
        let candidate = self
            .imdb_base(type_, split_content_id(content_id).0)
            .unwrap_or_else(|| content_id.to_string());
        if let Some(k) = self.existing_title_key(scan, type_, &candidate) {
            return k;
        }
        let ident = Ident::Title {
            type_: type_.into(),
            id: candidate,
        };
        let key = self.keys.key_of(&ident);
        scan.note_interned(key, ident);
        key
    }

    /// The episode form of [`title_key_for_account_row`](Self::title_key_for_account_row):
    /// an existing episode key matches when its series canonicalises to the
    /// same account series id and it names the same episode — by `:S:E` tail
    /// when both ids carry one, else by canonical video id.
    fn episode_key_for_account_row(&self, scan: &PullKeyScan, series: &str, video: &str) -> RatingKey {
        let candidate = Ident::Episode {
            series: series.into(),
            video: video.into(),
        };
        if let Some(k) = self.keys.existing_key_of(&candidate) {
            return k;
        }
        let numbers = episode_numbers(video);
        let found = scan.with_idents(|idents| {
            for (key, ident) in idents {
                if let Ident::Episode { series: s2, video: v2 } = ident {
                    if scan.title_canon(self, "series", s2).as_deref() != Some(series) {
                        continue;
                    }
                    let same = if numbers.0.is_some() {
                        episode_numbers(v2) == numbers
                    } else {
                        scan.video_canon(self, v2) == video
                    };
                    if same {
                        return Some(*key);
                    }
                }
            }
            None
        });
        if let Some(k) = found {
            return k;
        }
        let key = self.keys.key_of(&candidate);
        scan.note_interned(key, candidate);
        key
    }

    /// The local key a pulled watched-history row belongs to, plus the video
    /// id to bind it under — or `None` when the local stamp already beats the
    /// row (the watched merge requires a STRICTLY newer remote stamp, so a
    /// tie loses here too). Films resolve by canonical title key; an episode
    /// by its season/episode through the series meta (a watched row carries
    /// no video id), exactly as a synthetic progress row is placed. A
    /// whole-series watched row names no leaf and is skipped.
    fn watched_row_key(
        &self,
        profile: u32,
        w: &plx_stremio::nuvio::WatchedItem,
        stamp: i64,
        scan: &PullKeyScan,
    ) -> Option<(RatingKey, String)> {
        if w.content_type != "series" {
            if let Some(bound) = self.watch_sync.watch.account_key(&w.content_id, &w.content_id) {
                if self.watch_sync.watch.get(bound).last_viewed_at >= stamp {
                    // Seen, if rejected: floors a later local tombstone (see
                    // `WatchFile::remote_stamps`). For the pull's captured profile only:
                    // a switch mid-loop must not floor the incoming viewer's file.
                    self.watch_sync.watch.note_remote_stamp_for(profile, bound, stamp);
                    return None;
                }
            }
            let rk = self.title_key_for_account_row(scan, "movie", &w.content_id);
            if self.watch_sync.watch.get(rk).last_viewed_at >= stamp {
                self.watch_sync.watch.note_remote_stamp_for(profile, rk, stamp);
                return None;
            }
            return Some((rk, w.content_id.clone()));
        }
        let (season, episode) = (w.season?, w.episode?);
        let content_id = self
            .imdb_base("series", &w.content_id)
            .unwrap_or_else(|| w.content_id.clone());
        let (_, meta) = self.series_of(&content_id)?;
        let (_, _, video) = episodes_of(&meta)
            .into_iter()
            .find(|(s, n, _)| i64::from(*s) == season && i64::from(*n) == episode)?;
        let rk = self.episode_key_for_account_row(scan, &content_id, &video.id);
        if self.watch_sync.watch.get(rk).last_viewed_at >= stamp {
            self.watch_sync.watch.note_remote_stamp_for(profile, rk, stamp);
            return None;
        }
        Some((rk, video.id.clone()))
    }

    /// The pull loop's per-row gate, cheap-stamp-first: when this row identity already has a
    /// bound local key (one map lookup, no identity resolution), a row the local stamp
    /// already beats (`last_viewed_at > stamp`, strictly — ties still merge, as the batch
    /// recheck does) is dropped BEFORE any TMDB/meta/key-intern work. Unbound rows resolve
    /// identity as before and take the same stamp check after resolution. Winner selection
    /// is unchanged: exactly the rows passing `stamp >= local` here reach the batch lock.
    fn pull_row_key(&self, profile: u32, e: &plx_stremio::nuvio::WatchProgress, stamp: i64, scan: &PullKeyScan) -> Option<RatingKey> {
        if let Some(bound) = self.watch_sync.watch.account_key(&e.content_id, &e.video_id) {
            if self.watch_sync.watch.get(bound).last_viewed_at > stamp {
                // Seen, if rejected: floors a later local tombstone (see
                // `WatchFile::remote_stamps`) even though this row never reaches
                // the batch merge that would record it. For the pull's captured
                // profile only, like the watched loop's notes.
                self.watch_sync.watch.note_remote_stamp_for(profile, bound, stamp);
                return None;
            }
        }
        let rk = self.account_watch_key(e, scan)?;
        if self.watch_sync.watch.get(rk).last_viewed_at > stamp {
            self.watch_sync.watch.note_remote_stamp_for(profile, rk, stamp);
            return None;
        }
        Some(rk)
    }

    /// The local ratingKey an account resume point belongs to: what this device pushed that item
    /// under, else the key its identity names. Does not bind on a miss — a pull that loses to the
    /// local state must not grow the map.
    fn account_watch_key(&self, e: &plx_stremio::nuvio::WatchProgress, scan: &PullKeyScan) -> Option<RatingKey> {
        if let Some(key) = self.watch_sync.watch.account_key(&e.content_id, &e.video_id) {
            return Some(key);
        }
        #[cfg(test)]
        ACCOUNT_WATCH_RESOLVES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        // Nuvio names a title by its IMDb id; canonicalise a legacy `tmdb:` row the same way the
        // push does, so a title written once as `tmdb:N` and once as `tt…` is ONE local item (one
        // Continue Watching card) instead of two.
        if e.content_type != "series" {
            // Reuse the key this title already has locally (in either id form)
            // before interning the canonical form as a duplicate.
            return Some(self.title_key_for_account_row(scan, "movie", &e.content_id));
        }
        let content_id = self
            .imdb_base("series", &e.content_id)
            .unwrap_or_else(|| e.content_id.clone());
        // Nuvio's own clients name an episode synthetically (`__nuvio_episode__:S:E`) when the
        // playback did not carry the addon's episode id, and a row may even come back with no
        // video id. Both are placed through the series meta's season/episode instead: interning
        // the synthetic string would name an episode no addon can answer, and the merge would
        // store a resume point whose row never exists.
        let synthetic = e.video_id.is_empty()
            || e.video_id.starts_with(NUVIO_SYNTHETIC_EPISODE)
            || e.video_id == e.content_id;
        if synthetic {
            let (season, episode) = e.season.zip(e.episode)?;
            let (_, meta) = self.series_of(&content_id)?;
            let (_, _, video) = episodes_of(&meta)
                .into_iter()
                .find(|(s, n, _)| i64::from(*s) == season && i64::from(*n) == episode)?;
            return Some(self.episode_key_for_account_row(scan, &content_id, &video.id));
        }
        let raw_series = episode_series_id(&e.video_id, &e.content_id);
        let series = self
            .imdb_base("series", raw_series)
            .unwrap_or_else(|| raw_series.to_string());
        let video = scan.video_canon(self, &e.video_id);
        Some(self.episode_key_for_account_row(scan, &series, &video))
    }

    /// The Stremio-compatible streaming server torrents play through, if any. `None` whenever P2P
    /// is off, which is what makes [`shim_media::rank`] and `playable_url` drop every torrent and
    /// magnet stream: an unplayable pick is not offered.
    ///
    /// With the in-process C engine loaded, the address is not dialled at all — the engine serves
    /// its own loopback URL — but it is still the marker that torrents are available, so an empty
    /// Settings field falls back to the default address instead of hiding every torrent.
    pub fn torrent_server(&self) -> Option<String> {
        if !self.p2p_enabled() {
            return None;
        }
        let configured = self
            .torrent_server
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if configured.is_some() {
            return configured;
        }
        // The URL field is optional now: the engine needs no server, and an absent URL must not
        // silently remove torrents from every list. There is no Node streaming fallback;
        // when the engine is unavailable the URL stays absent and torrents are not offered.
        if plx_stremio::sbengine::available() {
            return Some(DEFAULT_P2P_SERVER.to_string());
        }
        None
    }

    /// Is peer-to-peer streaming on (Settings > Playback > P2P Streaming)?
    pub fn p2p_enabled(&self) -> bool {
        self.p2p_enabled.load(Ordering::Relaxed)
    }

    /// Apply the session's P2P preference: the switch, and the engine's base URL (`None` = probe
    /// the default local ports). The URL is assigned, not merged, so clearing the field in
    /// Settings takes effect without a relaunch.
    pub fn set_p2p(&self, enabled: bool, server: Option<String>) {
        self.p2p_enabled.store(enabled, Ordering::Relaxed);
        *self
            .torrent_server
            .write()
            .unwrap_or_else(|e| e.into_inner()) = server
            .map(|u| u.trim().to_owned())
            .filter(|u| !u.is_empty());
        // The lists that were ranked under the old policy no longer answer it.
        self.stream_state.streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// The audio codecs this TV decodes: a stream whose label names another ranks after the
    /// playable ones of the same resolution.
    pub fn set_audio_codecs(&self, codecs: Vec<String>) {
        *self.audio_codecs.write().unwrap_or_else(|e| e.into_inner()) = codecs;
    }

    pub fn set_torrent_server(&self, server: Option<String>) {
        *self
            .torrent_server
            .write()
            .unwrap_or_else(|e| e.into_inner()) = server;
        self.stream_state.streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// **The count a client polls to learn that account content arrived.** A sign-in loads its
    /// addons on a worker and its watch history on another, so Home's first hub read can land
    /// before either; the app re-reads the hubs when this moves. Monotonic, and only ever bumped
    /// by real changes (see [`Shim::bump_content`]'s callers).
    pub fn content_generation(&self) -> u64 {
        self.content_gen.load(Ordering::Relaxed)
    }

    /// The count of real addon-set changes (`addons_changed` with moved roles). The app
    /// hands it to the Live TV store each frame; a move owes a fresh lineup discovery
    /// there, because the catalogs a lineup is built from just changed under it.
    pub fn addon_generation(&self) -> u64 {
        self.addon_gen.load(Ordering::Relaxed)
    }

    /// Record that the content behind Home changed. Cheap enough for a worker thread.
    fn bump_content(&self) {
        self.content_gen.fetch_add(1, Ordering::Relaxed);
    }

    /// **The count a library page polls to learn that a catalog it answered short has filled.**
    /// A section listing answers within [`Config::catalog_wait`] even when the addon is still
    /// fetching, so the grid can hold a partial first page; the fill bumps this when it lands and
    /// the app re-lists a section whose first page still has holes.
    pub fn catalog_generation(&self) -> u64 {
        self.catalog_gen.load(Ordering::Relaxed)
    }

    /// One locked copy of the hold state. Every hold reader that needs more than the flag —
    /// the target profile, the catalog override, either generation — takes this snapshot so the
    /// pieces always describe the same hold.
    fn hold_snapshot(&self) -> HoldSnapshot {
        self.hold_state.lock().unwrap_or_else(|e| e.into_inner()).snapshot()
    }

    fn lock_hold(&self) -> std::sync::MutexGuard<'_, HoldState> {
        self.hold_state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// True between a profile-switch request and the incoming addon set landing. Catalog and hub
    /// reads may only use the incoming profile's cached data in that window: the backend still
    /// describes the outgoing profile.
    // pub(crate): the Live TV lineup read (`shim_livetv`) must refuse a definitive answer
    // while a switch hold is up, the same window every other hold-aware read serves.
    pub(crate) fn switching_profiles(&self) -> bool {
        self.lock_hold().in_flight
    }

    /// The one place a switch hold ends. Both the addon sink and the watchdog call it, so they can
    /// never diverge on what "hold cleared" means: drop the target-profile override, clear the
    /// flag, and wake every `/hubs` reader that went to sleep waiting for the switch. The gate
    /// serialises the flag change with a waiter's check, so no wakeup is lost.
    fn release_switch_hold(&self) {
        let (gate, cv) = &self.switch_hold_gate;
        let guard = gate.lock().unwrap_or_else(|e| e.into_inner());
        // One locked clear: a reader either sees the whole hold (target and override included)
        // or none of it and uses the live state — never a half-cleared hold.
        self.lock_hold().clear();
        drop(guard);
        cv.notify_all();
    }

    /// Whether the watch pull armed for the current hold generation is still outstanding:
    /// `/hubs` reads then wait for it (bounded per read by [`HUBS_SWITCH_WAIT`]) instead of
    /// answering from paintable-but-unmerged durable rows.
    fn hold_pull_pending(&self) -> bool {
        let st = self.lock_hold();
        st.pull_gen != u64::MAX && st.pull_gen == st.hold_gen
    }

    /// The hold generation whose watch pull is currently armed (`u64::MAX` = none). The value
    /// `pull_account_watch` captures at entry and hands back to [`finish_hold_pull`].
    fn armed_hold_pull_gen(&self) -> u64 {
        self.lock_hold().pull_gen
    }

    /// Arm the deferred hold release for the current hold generation. Called by the
    /// profile-load worker (through the account's hold-arm hook) immediately before the
    /// addon sink installs, so the release `addons_changed` is about to make is deferred
    /// until that worker's watch pull finishes (see [`finish_hold_pull`]).
    pub(crate) fn arm_hold_pull(&self) {
        let mut st = self.lock_hold();
        st.pull_gen = st.hold_gen;
    }

    /// [`release_switch_hold`] unless a watch pull for this generation is still pending —
    /// that pull's finish releases instead (see [`finish_hold_pull`]).
    fn release_hold_unless_pull_pending(&self) {
        if self.lock_hold().pull_gen != u64::MAX {
            return;
        }
        self.release_switch_hold();
    }

    /// The watch pull armed for `gen` finished (every exit of `pull_account_watch` calls
    /// this): disarm and release that generation's hold if it is still current. A newer
    /// switch owns a newer hold generation and is untouched; matching the arm under the one
    /// hold lock means a stale pull can never disarm a newer hold's pending release.
    fn finish_hold_pull(&self, gen: u64) {
        if gen == u64::MAX {
            return;
        }
        let release = {
            let mut st = self.lock_hold();
            if st.pull_gen != gen {
                return;
            }
            st.pull_gen = u64::MAX;
            st.in_flight && st.hold_gen == gen
        };
        if release {
            self.release_switch_hold();
        }
    }

    /// Release the switch hold only if it is still the one raised for `expected_gen` (a hold
    /// generation, see [`HoldState`]). Both the timeout watchdog and the test use this: a newer
    /// switch bumps the hold generation, so a watchdog armed for an older one can never release
    /// the newer switch's hold — and a catalog fill landing mid-hold, which moves only
    /// `catalog_gen`, cannot stale this identity either. Returns whether it fired.
    fn clear_switch_hold_if_current(&self, expected_gen: u64) -> bool {
        let (gate, cv) = &self.switch_hold_gate;
        let guard = gate.lock().unwrap_or_else(|e| e.into_inner());
        let fired = {
            let mut st = self.lock_hold();
            if !st.in_flight || st.hold_gen != expected_gen {
                false
            } else {
                // Releasing this generation settles its pending-pull release too (the watchdog
                // path): a late pull finish must not find a stale arm to release a newer hold
                // with. The clear runs under the same lock that checked the generation, so a
                // switch landing between check and release is impossible. `clear` resets
                // `pull_gen` only because the generation matched — a newer hold's arm (a
                // different generation) is never touched: that path returned false above.
                st.clear();
                true
            }
        };
        drop(guard);
        if fired {
            cv.notify_all();
        }
        fired
    }

    /// Whether the incoming profile has at least one cached shelf that can actually paint rows.
    /// Declarations alone are not enough: a hub with no rows is dropped, so answering here would
    /// still show the empty state. The read is from durable rows only — no backend is consulted.
    fn hold_has_paintable_shelves(&self) -> bool {
        // Snapshot the hold (and drop its lock) BEFORE the durable catalog reads: the
        // cache get is redb IO, and holding the hold lock across it blocked the
        // switch installing/clearing the override behind a hub repaint.
        let snapshot = self.hold_snapshot().override_catalogs;
        let Some(snapshot) = snapshot.as_ref() else { return false; };
        snapshot.home.iter().any(|c| {
            let key =
                crate::shim_catalog_cache::CatalogCache::key(&snapshot.namespace, &c.key, None);
            self.catalog_state.durable
                .get(&key)
                .is_some_and(|answer| !answer.rows.is_empty())
        })
    }

    /// Keep a `/hubs` request in flight while a switch holds and the incoming profile has no
    /// shelves to paint. A successful empty answer would land as `HubState::Ready` and show
    /// "Nothing on this server yet"; an unanswered request leaves the app in `Loading`. The
    /// switch RESPONSE itself is never delayed — only this read waits, and only up to
    /// [`HUBS_SWITCH_WAIT`]. If the bound expires the route answers normally (empty).
    fn await_switch_hold_for_hubs(&self) {
        // A pending watch pull also holds the read in flight — even with paintable
        // shelves — so the first paint of a sign-in/switch waits for the merged
        // Continue Watching instead of painting durable rows and repainting when
        // the merge lands. The wait stays bounded by [`HUBS_SWITCH_WAIT`] per read
        // (well inside the client's read budget); a pull that outlasts it answers
        // from durable rows and the merge's content bump re-reads, as before.
        if !self.switching_profiles()
            || (!self.hold_pull_pending() && self.hold_has_paintable_shelves())
        {
            return;
        }
        let (gate, cv) = &self.switch_hold_gate;
        let deadline = Instant::now() + HUBS_SWITCH_WAIT;
        let mut guard = gate.lock().unwrap_or_else(|e| e.into_inner());
        while self.switching_profiles() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let (next, _) = cv.wait_timeout(guard, left).unwrap_or_else(|e| e.into_inner());
            guard = next;
        }
    }

    /// Drop the caches a change to the addon set actually invalidates.
    ///
    /// The set is described by four **roles** (meta, catalog, streams, subtitles). Each cache is
    /// cleared only when its own role moved, and `enrich` is never cleared here: TMDB enrichment is
    /// keyed by the content, not by the addon that named it, so no addon toggle can make it wrong.
    /// Meta rows are dropped per **provider** ([`Meta::provider`]): a row whose addon is still
    /// reachable — installed and enabled, or a baked provider the shim always answers from — stays
    /// warm. That is the difference between "a real change may clear" and "any change clears all".
    ///
    /// Durable catalog pages are deliberately NOT deleted: they are keyed by the catalog namespace,
    /// so a different configuration simply misses them (they are served stale and revalidated when
    /// that namespace comes round again).
    pub fn addons_changed(&self) {
        // the boot path applies the session's addon set and calls this before the
        // first request. With unchanged roles that call must NOT clear the meta rows just loaded
        // from the durable cache — that was the cold-open regression of DETAIL-LATENCY 2A.
        let roles = self.backend.addon_roles();
        let Some(previous) = ({
            let mut seen = self.addons_fp.lock().unwrap_or_else(|e| e.into_inner());
            if seen.as_ref() == Some(&roles) {
                None
            } else {
                Some(seen.replace(roles.clone()).unwrap_or_else(|| roles.clone()))
            }
        }) else {
            // A switch to a profile with the SAME addon set still has to end, and that profile
            // still needs its own snapshot for the next switch away from it.
            let ns = self.catalog_state.ns.read().unwrap_or_else(|e| e.into_inner()).clone();
            self.record_active_profile_catalogs(ns);
            self.release_hold_unless_pull_pending();
            return;
        };

        if previous.meta != roles.meta {
            // The titles those rows cover may now be answered by a different provider, and the
            // facts fill may need to re-ask one that left (the addon that supplied a rating, for
            // one). Rows from a provider that is still reachable keep their place.
            let dropped = self.metas.retain_providers(&roles.reachable_meta());
            if dropped > 0 {
                plx_base::eventlog::log(&format!(
                    "addons: dropped {dropped} cached metadata rows whose provider left"
                ));
            }
            self.facts.reset();
        }
        if previous.subtitles != roles.subtitles {
            // a provider that was down under the old set must be asked at once under the new one.
            self.subtitle_cache.clear();
        }
        if previous.catalog != roles.catalog {
            self.catalog_state.windows
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            // a new catalog role (Settings OR the Nuvio account) gets a new namespace. The durable
            // rows are keyed by it, so no row from the old configuration can be read — but every
            // other profile's rows stay in the one store instead of being wiped on every change.
            let ns = catalog_namespace(self.backend.as_ref());
            *self.catalog_state.ns.write().unwrap_or_else(|e| e.into_inner()) = ns;
            *self.catalog_state.list.lock().unwrap_or_else(|e| e.into_inner()) = None;
            *self.catalog_state.browse.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
        if previous.stream != roles.stream {
            self.stream_state.streams
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
        }
        // Artwork choices are memory-only and depend on whichever addon supplied the art, so they
        // go on any set change; the image cache on disk is keyed by URL and is untouched.
        self.handoff_state.poster_fallbacks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();

        // LAST, not first: a client that sees the new generation must never read a cache this
        // call has not cleared yet.
        self.bump_content();
        // The roles moved (this branch): count the set change itself, apart from the
        // content generation above which also moves on watch merges — Live TV re-discovers
        // its lineup when this one moves, and only then.
        self.addon_gen.fetch_add(1, Ordering::Relaxed);
        // The new set is fully applied: only now may catalog/hub reads touch the backend again.
        let ns = self.catalog_state.ns.read().unwrap_or_else(|e| e.into_inner()).clone();
        self.record_active_profile_catalogs(ns);
        self.release_hold_unless_pull_pending();
    }

    /// Persist the catalog view the just-installed addon set gave the ACTIVE profile. The account
    /// worker seats that profile before it calls the addon sink, so `active_index()` is already the
    /// incoming one here. Reads from the backend are safe: the hold is still up until the caller
    /// releases it, and this is the set that has just landed.
    fn record_active_profile_catalogs(&self, namespace: String) {
        let profile = self.account.active_index();
        self.store_profile_catalogs(profile, &ProfileCatalogs {
            namespace,
            home: self.backend.catalogs(),
            browse: self.backend.all_catalogs(),
        });
    }

    /// The shared half of a hold: drop every in-memory, profile-scoped catalog row before the
    /// incoming profile's addon manifests land, install its durable view as the hold override,
    /// raise the hold, and move the generation LAST so a client polling it cannot re-read the
    /// still-old backend into the freshly emptied caches. [`Shim::addons_changed`] is the normal
    /// release; the watchdog from [`Shim::arm_switch_hold_watchdog`] is the bound.
    // factored out so sign-in and a profile pick cannot drift on hold semantics.
    fn raise_switch_hold(&self, profile: u32, snapshot: Option<ProfileCatalogs>, log_line: &str) -> u64 {
        self.catalog_state.windows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        *self.catalog_state.list.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *self.catalog_state.browse.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.stream_state.streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        // Install the override, the target slot and the raised hold in one locked state, BEFORE
        // the client-visible generation moves: a client must never see the hold with its cached
        // declarations or its profile-scoped rows missing, nor a window in which it can re-read
        // the still-old backend into the empty caches. The hold's own generation moves here too
        // (it is the identity the watchdog and the armed pull release compare against); a stale
        // arm from a previous hold is disarmed so it can never release this one.
        let gen = {
            let mut st = self.lock_hold();
            st.override_catalogs = snapshot;
            st.profile = profile;
            st.in_flight = true;
            st.hold_gen = st.hold_gen.wrapping_add(1);
            st.pull_gen = u64::MAX;
            st.hold_gen
        };
        self.catalog_gen.fetch_add(1, Ordering::Relaxed);
        plx_stremio::nuvio::log_account_event(log_line);
        gen
    }

    /// A refused switch, a missing sink or a failed manifest fetch never fires `addons_changed`.
    /// Bound the hold so Home cannot stay empty forever. The captured generation keeps an older
    /// watchdog from releasing a hold raised after it was armed.
    // the sign-in hold and the switch hold share this one generation-stamped bound.
    fn arm_switch_hold_watchdog(self: &Arc<Self>, gen: u64) {
        let me = Arc::clone(self);
        let _ = plx_base::task::spawn("pmsshim-switch-hold", move || {
            let _guard = me.worker_guard();
            std::thread::sleep(PROFILE_SWITCH_HOLD_TIMEOUT);
            if me.clear_switch_hold_if_current(gen) {
                plx_stremio::nuvio::log_account_event(
                    "nuvio: profile switch hold timed out — releasing catalogs",
                );
            }
        });
    }

    /// Drop the in-memory, profile-scoped catalog rows at the profile-switch boundary, before the
    /// account worker has fetched the incoming profile's addon manifests. Capture its durable
    /// catalog view as a switch-time override so the hold can paint that profile's own shelves
    /// instead of the outgoing profile's (or an empty page). The durable table and the live
    /// namespace are deliberately left alone; [`Shim::addons_changed`] owns those when the new set
    /// lands.
    pub fn invalidate_for_profile_switch(self: &Arc<Self>, uuid: &str) {
        let profile = shim_profiles::index_of(uuid).or_else(|| (uuid == "nuvio").then_some(1));
        let snapshot = profile.and_then(|p| self.load_profile_catalogs(p));
        let gen = self.raise_switch_hold(
            profile.unwrap_or(0), snapshot, "nuvio: profile switch — stale catalogs dropped");
        self.arm_switch_hold_watchdog(gen);
    }

    /// The sign-in twin of [`Shim::invalidate_for_profile_switch`], raised by the account's gate
    /// on QR approval. The slot comes from the account, not a switch uuid: for a fresh account the
    /// target has no durable rows, so `/hubs` stays in flight (Loading) until the addon sink lands
    /// and `addons_changed()` releases this hold. The existing release path is reused verbatim.
    // sign-in must not paint the local addon set before the account data lands.
    pub(crate) fn begin_sign_in_hold(&self, profile: u32) {
        let gen = self.raise_switch_hold(
            profile,
            self.load_profile_catalogs(profile),
            "nuvio: sign-in — holding Home until account data lands");
        // `start_on` binds the Arc before the gate can fire. A unit shim that never bound itself
        // simply skips the watchdog — there is no HTTP client waiting on Home in that case.
        if let Some(me) = self.me.get().and_then(|w| w.upgrade()) {
            me.arm_switch_hold_watchdog(gen);
        }
    }

    // ---- data access ------------------------------------------------------------------------

    // pub(crate): the Live TV lineup's catalog declarations come from here, so a switch
    // hold serves the incoming profile's snapshot instead of the outgoing backend's.
    pub(crate) fn catalog_list(&self) -> Vec<CatalogInfo> {
        // A profile switch reseated identity but the backend still lists the OLD profile's
        // catalogs. Serve the INCOMING profile's cached declarations instead; only when it has none
        // do we answer empty (and let `/hubs` hold the request so Home shows Loading).
        let hold = self.hold_snapshot();
        if hold.in_flight {
            return hold
                .override_catalogs
                .as_ref()
                .map(|s| s.home.clone())
                .unwrap_or_default();
        }
        let mut g = self.catalog_state.list.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, v)) = g.as_ref() {
            if at.elapsed() < CATALOG_TTL {
                return v.clone();
            }
        }
        let v = self.backend.catalogs();
        *g = Some((Instant::now(), v.clone()));
        v
    }

    fn first_catalog(&self, section: i64) -> Option<CatalogInfo> {
        self.catalog_list().into_iter().find(|c| {
            if section == SECTION_SHOWS {
                is_series(&c.type_)
            } else {
                c.type_ == "movie"
            }
        })
    }

    /// Every browseable catalog belonging to this section's content type, in addon order.
    fn section_catalogs(&self, section: i64) -> Vec<CatalogInfo> {
        self.all_catalogs()
            .into_iter()
            .filter(|c| {
                if section == SECTION_SHOWS {
                    is_series(&c.type_)
                } else {
                    c.type_ == "movie"
                }
            })
            .collect()
    }

    /// The full browse list, cached like [`Self::catalog_list`]. `/hubs/nuvio/{i}` indexes THIS
    /// list, so every row builder (Home and Recommended) must hand it to [`Self::catalog_hubs`].
    fn all_catalogs(&self) -> Vec<CatalogInfo> {
        let hold = self.hold_snapshot();
        if hold.in_flight {
            return hold
                .override_catalogs
                .as_ref()
                .map(|s| s.browse.clone())
                .unwrap_or_default();
        }
        let mut g = self.catalog_state.browse.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, v)) = g.as_ref() {
            if at.elapsed() < CATALOG_TTL {
                return v.clone();
            }
        }
        let v = self.backend.all_catalogs();
        *g = Some((Instant::now(), v.clone()));
        v
    }

    /// The catalog the request asked for, or the section's first catalog.
    fn section_catalog(&self, req: &Request, section: i64) -> Option<CatalogInfo> {
        let cats = self.section_catalogs(section);
        req.q("catalog")
            .and_then(|key| cats.iter().find(|c| c.key == key).cloned())
            .or_else(|| self.first_catalog(section))
            .or_else(|| cats.into_iter().next())
    }

    /// Rows `[start, start+size)` of a catalog and the total to report. `fetch_genre` is what the
    /// addon is asked for (only when it declares the genre); `match_genre` is applied in memory
    /// to the fetched rows when it does not.
    ///
    /// **The network is never on this path longer than `wait`.** The rows the cache already holds
    /// are the answer; a window it does not cover starts (or joins) one background fill, and the
    /// caller takes what has landed by the deadline. So the copy Home already warmed is served
    /// immediately, and a slow addon costs a partial first page rather than holding the HTTP
    /// response for its own 30 s budget — which is what made the app's 15 s loopback read report
    /// "Can't reach Nuvio". The fill continues after the answer and bumps
    /// [`Shim::catalog_generation`]; the library re-lists a page that still has holes.
    pub(crate) fn catalog_range(
        self: &Arc<Self>,
        key: &str,
        fetch_genre: Option<&str>,
        match_genre: Option<&str>,
        sort: Option<(CatalogSort, bool)>,
        start: usize,
        size: usize,
        wait: Duration,
    ) -> (Vec<MetaPreview>, i64) {
        let hold = self.hold_snapshot();
        if hold.in_flight {
            // Only the incoming profile's durable namespace may be read here. The live backend
            // still describes the outgoing profile, so no fill may start from it.
            return hold
                .override_catalogs
                .map(|s|{ self.catalog_range_from_durable(key, &s.namespace, match_genre.or(fetch_genre), sort, start, size)})
                .unwrap_or((Vec::new(), 0));
        }
        let k = (key.to_string(), match_genre.or(fetch_genre).map(genre_key));
        let ns = self.catalog_state.ns.read().unwrap_or_else(|e| e.into_inner()).clone();
        let durable_key = crate::shim_catalog_cache::CatalogCache::key(&ns, &k.0, k.1.as_deref());
        let entry = {
            let mut g = self.catalog_state.windows.lock().unwrap_or_else(|e| e.into_inner());
            let fresh = g.get(&k).is_some_and(|c| {
                c.lock().unwrap_or_else(|e| e.into_inner()).at.elapsed() < CATALOG_TTL
            });
            if !fresh {
                // seed from the one durable window before starting any fetch. A
                // relaunch with unchanged addons then answers Home from redb, not from the addons.
                // A stale row still seeds the entry. Its real `at` is preserved so the caller
                // revalidates in the background while the shelf paints from local data.
                let seeded = self.catalog_state.durable.get(&durable_key).map(|answer| {
                    let age = Duration::from_secs(now_secs().saturating_sub(answer.at) as u64);
                    CatalogCache {
                        at: Instant::now().checked_sub(age).unwrap_or_else(Instant::now),
                        rows: answer.rows,
                        exhausted: answer.exhausted,
                        filling: false,
                        refreshing: false,
                        retry_at: None,
                        cv: Arc::new(Condvar::new()),
                    }
                });
                g.insert(
                    k.clone(),
                    Arc::new(Mutex::new(seeded.unwrap_or_else(|| CatalogCache {
                        at: Instant::now(),
                        rows: Vec::new(),
                        exhausted: false,
                        filling: false,
                        refreshing: false,
                        retry_at: None,
                        cv: Arc::new(Condvar::new()),
                    }))),
                );
            }
            g[&k].clone()
        };
        // Popularity IS the catalog's own order, so it needs no full read; the other keys do.
        let sorted = sort.is_some_and(|(kind, _)| kind != CatalogSort::Popularity);
        // A sorted or genre-filtered listing needs the WHOLE catalog before it can answer a page
        // correctly; an unsorted one needs only the requested window.
        let want = if sorted || match_genre.is_some() {
            usize::MAX
        } else {
            start.saturating_add(size)
        };
        self.ensure_catalog_fill(&k, &entry, fetch_genre, match_genre, want);
        let deadline = Instant::now() + wait;
        let mut c = entry.lock().unwrap_or_else(|e| e.into_inner());
        while c.filling && !c.exhausted && c.rows.len() < want {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let cv = Arc::clone(&c.cv);
            let (guard, timed) = cv.wait_timeout(c, left).unwrap_or_else(|e| e.into_inner());
            c = guard;
            if timed.timed_out() {
                break;
            }
        }
        let mut ordered: Vec<&MetaPreview> = c.rows.iter().collect();
        if let Some((sort, desc)) = sort.filter(|(kind, _)| *kind != CatalogSort::Popularity) {
            // Sorting must never take the shim down: a non-total comparator (bad data) is
            // caught here and the catalog keeps its original order instead.
            let sort_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                ordered = sort_catalog_rows(&ordered, sort, self.store());
            }));
            if sort_result.is_err() {
                ordered = c.rows.iter().collect();
            }
            if desc && sort_result.is_ok() {
                ordered.reverse();
            }
        }
        let rows = ordered
            .into_iter()
            .skip(start)
            .take(size)
            .cloned()
            .collect();
        let total = c.rows.len() as i64 + if c.exhausted { 0 } else { MORE_HINT };
        (rows, total)
    }

    /// Serve one window straight from the INCOMING profile's durable rows while the switch hold is
    /// up. [`Self::ensure_catalog_fill`] is deliberately not called: the live backend still
    /// describes the outgoing profile, so filling from it would repaint stale shelves. The durable
    /// row is marked stale rather than dropped, so the first normal read after the hold clears
    /// seeds it and revalidates in the background (stale-while-revalidate). No in-memory entry is
    /// created here either — that keeps a concurrent fill from ever claiming this key.
    fn catalog_range_from_durable(
        &self,
        key: &str,
        namespace: &str,
        genre: Option<&str>,
        sort: Option<(CatalogSort, bool)>,
        start: usize,
        size: usize,
    ) -> (Vec<MetaPreview>, i64) {
        let genre = genre.map(genre_key);
        let durable_key =
            crate::shim_catalog_cache::CatalogCache::key(namespace, key, genre.as_deref());
        let Some(answer) = self.catalog_state.durable.get(&durable_key) else {
            return (Vec::new(), 0);
        };
        self.catalog_state.durable.mark_stale(&durable_key);
        let mut ordered: Vec<&MetaPreview> = answer.rows.iter().collect();
        if let Some((kind, desc)) = sort.filter(|(kind, _)| *kind != CatalogSort::Popularity) {
            let sorted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                ordered = sort_catalog_rows(&ordered, kind, self.store());
            }));
            if sorted.is_err() {
                ordered = answer.rows.iter().collect();
            } else if desc {
                ordered.reverse();
            }
        }
        let rows = ordered.into_iter().skip(start).take(size).cloned().collect();
        let total = answer.rows.len() as i64 + if answer.exhausted { 0 } else { MORE_HINT };
        (rows, total)
    }

    /// Start the one fill for `entry` that would cover `want`, unless it is covered, exhausted, in
    /// flight, or backing off after a failure. Never blocks on the network.
    fn ensure_catalog_fill(
        self: &Arc<Self>,
        k: &(String, Option<String>),
        entry: &Arc<Mutex<CatalogCache>>,
        fetch_genre: Option<&str>,
        match_genre: Option<&str>,
        want: usize,
    ) {
        {
            let mut c = entry.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            let stale = c.at.elapsed() >= CATALOG_TTL;
            if c.filling
                || (!stale && (c.exhausted || c.rows.len() >= want))
                || c.retry_at.is_some_and(|at| now < at)
            {
                return;
            }
            // a stale entry with rows is REVALIDATED — they were served to the
            // reader already, now refresh them from page 0 in the background. `at` moves to now
            // so only one fill is started, and `refreshing` tells it to replace, not append.
            c.refreshing = stale && !c.rows.is_empty();
            if c.refreshing {
                c.exhausted = false;
            }
            c.at = now;
            c.filling = true;
        }
        let (me, filling, clear, claim, k) = (
            Arc::clone(self),
            Arc::clone(entry),
            Arc::clone(entry),
            Arc::clone(entry),
            k.clone(),
        );
        let (fetch_genre, match_genre) =
            (fetch_genre.map(str::to_string), match_genre.map(str::to_string));
        let spawned = std::thread::Builder::new()
            .name("pmsshim-catalog-fill".into())
            .spawn(move || {
                let _guard = me.worker_guard();
                // A backend that panics must not leave the catalog claimed: the waiter would then
                // sit out every budget, and no later read could ever fill it.
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    me.fill_catalog(filling, k, fetch_genre, match_genre, want);
                }));
                let mut c = clear.lock().unwrap_or_else(|e| e.into_inner());
                if c.filling {
                    c.filling = false;
                    c.cv.notify_all();
                }
            });
        if spawned.is_err() {
            let mut c = claim.lock().unwrap_or_else(|e| e.into_inner());
            c.filling = false;
            c.cv.notify_all();
        }
    }

    /// Is `entry` still the map's cache for `k`? `addons_changed` clears the map and a TTL expiry
    /// replaces the entry, and a fill must not keep fetching into an orphan (nor report it to the
    /// client as news).
    fn catalog_entry_is_current(
        &self,
        k: &(String, Option<String>),
        entry: &Arc<Mutex<CatalogCache>>,
    ) -> bool {
        self.catalog_state.windows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(k)
            .is_some_and(|current| Arc::ptr_eq(current, entry))
    }

    /// Fetch pages into the cache until `want` rows are held (or the catalog is exhausted, or the
    /// page cap is reached). The lock is taken per page, never across a fetch, so readers answer
    /// from what has landed. On success the generation moves: a listing that answered short is
    /// re-read by the library.
    fn fill_catalog(
        self: &Arc<Self>,
        entry: Arc<Mutex<CatalogCache>>,
        k: (String, Option<String>),
        fetch_genre: Option<String>,
        match_genre: Option<String>,
        want: usize,
    ) {
        // Held for the fetch loop and dropped at the publish point below — or by unwinding if
        // the backend panics, so a panicking fill can never leak its permit.
        let permit = self.acquire();
        // a revalidation fetches from page 0 into a separate vector and publishes
        // each page to the entry, so the old rows stay visible until the fresh ones replace them.
        let refreshing = entry.lock().unwrap_or_else(|e| e.into_inner()).refreshing;
        // First-wins dedup by id in O(1) per item (was a linear scan of every held row
        // per fetched item). Refreshing tracks only the fresh rows' ids; a plain fill
        // seeds the set from the rows already held, once, here.
        let mut seen: HashSet<String> = if refreshing {
            HashSet::new()
        } else {
            entry
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .rows
                .iter()
                .map(|r| r.id.clone())
                .collect()
        };
        // Refreshing publishes progressively, as before, but without cloning the whole
        // fresh vector into the entry per page: the first successful page clears the
        // stale rows under the lock and every page then appends into `c.rows` itself.
        // A fetch failure before that first page leaves the stale rows untouched; after
        // it, readers see the fresh-so-far rows, exactly what the per-page clone showed.
        // The lock is held only for that page's append, never across a fetch.
        let mut fresh_len = 0usize;
        let mut published = false;
        let mut failed = false;
        let mut added = false;
        let mut stale = false;
        let mut pages = 0;
        while pages < 20 {
            if !self.catalog_entry_is_current(&k, &entry) {
                stale = true;
                break;
            }
            let (skip, done) = {
                let c = entry.lock().unwrap_or_else(|e| e.into_inner());
                if refreshing {
                    (fresh_len as u32, c.exhausted || fresh_len >= want)
                } else {
                    (c.rows.len() as u32, c.exhausted || c.rows.len() >= want)
                }
            };
            if done {
                break;
            }
            pages += 1;
            let fetch = self.backend.catalog_page(&k.0, skip, fetch_genre.as_deref());
            match fetch.faulted {
                false => {
                    let page = fetch.rows;
                    // Genre-filter and dedup outside the entry lock.
                    let mut incoming: Vec<MetaPreview> = Vec::new();
                    for p in page {
                        if match_genre
                            .as_deref()
                            .is_some_and(|g| !p.genres.iter().any(|x| genre_matches(x, g)))
                        {
                            continue;
                        }
                        if seen.insert(p.id.clone()) {
                            incoming.push(p);
                        }
                    }
                    let gained = !incoming.is_empty();
                    let mut c = entry.lock().unwrap_or_else(|e| e.into_inner());
                    if refreshing {
                        if !published {
                            c.rows.clear();
                            published = true;
                        }
                        fresh_len += incoming.len();
                    }
                    let before = c.rows.len();
                    c.rows.extend(incoming);
                    if c.rows.len() == before {
                        c.exhausted = true;
                    }
                    added |= gained;
                }
                true => {
                    failed = true;
                    break;
                }
            }
        }
        {
            let mut c = entry.lock().unwrap_or_else(|e| e.into_inner());
            c.refreshing = false;
            // A failure is NOT an empty catalog. Expire the entry so a later read retries, and
            // back the retry off: a dead addon must not be asked on every page read that follows.
            if failed && c.rows.is_empty() {
                c.at = Instant::now() - CATALOG_TTL;
            }
            if failed {
                c.retry_at = Some(Instant::now() + CATALOG_RETRY);
            }
            c.filling = false;
            c.cv.notify_all();
        }
        drop(permit);
        if !stale && (!failed || added) {
            if !failed {
                // a SUCCESSFUL fill is durable for one 15-minute window, so the
                // next TV launch answers from redb. A failed fill is never written, and a fill
                // that outlived an addon change (`stale`) must not publish old rows.
                let (rows, exhausted) = {
                    let c = entry.lock().unwrap_or_else(|e| e.into_inner());
                    (c.rows.clone(), c.exhausted)
                };
                let ns = self.catalog_state.ns.read().unwrap_or_else(|e| e.into_inner()).clone();
                let durable_key = crate::shim_catalog_cache::CatalogCache::key(&ns, &k.0, k.1.as_deref());
                self.catalog_state.durable.put(&durable_key, rows, exhausted);
            }
            self.catalog_gen.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn meta(&self, type_: &str, id: &str) -> Option<Arc<Meta>> {
        let gate = format!("{type_}\u{0}{id}");
        loop {
            if let Some(m) = self.metas.get(type_, id) {
                return Some(m);
            }
            // The focus prefetch and the click that follows it miss together; the second caller
            // waits here for the first fetch and then finds it in the cache. A refused read
            // (`None` below) releases the key, so the waiter asks again rather than reading the
            // refusal as the title not existing.
            let Some(_turn) = self.meta_flight.claim(&gate) else {
                continue;
            };
            let m = Arc::new(self.backend.meta(type_, id).rows.into_iter().next()?);
            self.metas.insert(type_, id, Arc::clone(&m));
            return Some(m);
        }
    }

    /// A stable source identity for one ranked stream — exactly the fields
    /// `shim_store::LastStream` carries, built from the classified stream. The
    /// signed URL is never included: a debrid link expires, and a torrent digest
    /// is the file the engine selects by `file_idx` anyway.
    fn last_stream_of(c: &Classified) -> LastStream {
        LastStream {
            addon: c.stream.addon_name.clone(),
            info_hash: plx_stremio::torrent::info_hash(&c.stream),
            file_idx: c.stream.file_idx,
            filename: c.info.filename.clone(),
            size_bytes: c.info.size_bytes,
            height: c.info.height,
            label: c.info.label.clone(),
        }
    }

    /// Does candidate `c` answer the remembered source? Express release identity
    /// outranks profile identity: a torrent hash (+ its file index) names one
    /// file in one swarm, while addon + size + filename + height is the direct/
    /// debrid fallback, since a signed URL expires with every re-resolution.
    fn matches_last(c: &Classified, last: &LastStream) -> bool {
        if let Some(ch) = plx_stremio::torrent::info_hash(&c.stream) {
            return last.info_hash.as_deref() == Some(ch.as_str())
                && (last.file_idx.is_none() || c.stream.file_idx == last.file_idx);
        }
        if last.info_hash.is_some() {
            return false;
        }
        let same_addon = !last.addon.is_empty() && c.stream.addon_name == last.addon;
        let same_name = match (&last.filename, &c.info.filename) {
            (Some(a), Some(b)) => a == b,
            (None, None) => true,
            _ => false,
        };
        let same_size = match (last.size_bytes, c.info.size_bytes) {
            (Some(a), Some(b)) => a == b,
            (None, None) => true,
            _ => false,
        };
        let same_height = match (last.height, c.info.height) {
            (Some(a), Some(b)) => a == b,
            (None, None) => true,
            _ => false,
        };
        same_addon && same_name && same_size && same_height
    }

    /// resolve a Part id's arrival index into a playable `Stream`. The id is
    /// minted at detail time as `rk.0 * PART_STRIDE + arrival_index`; a resume after a restart
    /// rebuilds the slot, and a different addon arrival order can leave that index out of range —
    /// which answered 502 "stream no longer available" on an otherwise valid resume. The slot's own
    /// stream at that index still wins when present (it honours an explicit in-session pick); only
    /// when that index is absent do we resolve the remembered source from the FRESH ranking by its
    /// stable identity, which survives re-signed debrid URLs and reordered torrent arrivals.
    fn part_stream(ranked: &[(usize, Classified)], by_index: Option<Stream>, last: Option<&LastStream>) -> Option<Stream> {
        if by_index.is_some() {
            return by_index;
        }
        last.and_then(|last| ranked.iter().find(|(_, c)| Self::matches_last(c, last)))
            .map(|(_, c)| c.stream.clone())
    }

    /// Re-order a fresh ranking, promoting the remembered source ahead of the
    /// best-ranked stream — unless the viewer already picked inside the slot.
    fn promote_last_stream(
        out: &mut Vec<(usize, Classified)>,
        last: Option<&LastStream>,
        already_selected: bool,
    ) {
        if already_selected {
            return;
        }
        let Some(last) = last else { return };
        if let Some(p) = out.iter().position(|(_, c)| Self::matches_last(c, last)) {
            let x = out.remove(p);
            out.insert(0, x);
        }
    }

    /// The (type, id) an item's streams are asked for, and its runtime.
    fn stream_target(&self, ident: &Ident) -> Option<(String, String)> {
        match ident {
            Ident::Title { type_, id } if !is_series(type_) => Some((type_.clone(), id.clone())),
            Ident::Episode { video, .. } => Some(("series".into(), video.clone())),
            _ => None,
        }
    }

    /// The id an addon should be asked for: the catalog's own id, upgraded to the IMDb id TMDB
    /// names when it is a `tmdb:<id>`. Episodes keep their `:S:E` tail. A miss (no TMDB key, or no
    /// external id) leaves the original id, because an empty Source Picker is worse than one an
    /// addon may still resolve.
    fn addon_id_for(&self, type_: &str, id: &str) -> String {
        let (base, suffix) = split_content_id(id);
        match self.imdb_base(type_, base) {
            Some(imdb) => format!("{imdb}{suffix}"),
            None => id.to_string(),
        }
    }

    /// The IMDb id behind a content id, resolved through TMDB when it is a `tmdb:<id>` (`type_`
    /// decides movie vs. series). An `tt…` id is already the answer; anything else (kitsu, …) has
    /// none. Cached with `tmdb_state.imdb_ids`, whose negative answers are cached too: a title TMDB
    /// has no IMDb id for is not retried on every request.
    fn imdb_base(&self, type_: &str, base: &str) -> Option<String> {
        if is_imdb_id(base) {
            return Some(base.to_string());
        }
        let tmdb_id = tmdb_content_number(base)?;
        let key = (type_.to_string(), base.to_string());
        if let Some(hit) = self.tmdb_state
            .imdb_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .cloned()
        {
            return hit;
        }
        let imdb = TmdbClient::from_env()
            .and_then(|client| {
                if is_series(type_) {
                    client.tv_external_ids(tmdb_id).ok().flatten()
                } else {
                    client.movie_external_ids(tmdb_id).ok().flatten()
                }
            })
            .filter(|imdb| is_imdb_id(imdb));
        let mut g = self.tmdb_state.imdb_ids.lock().unwrap_or_else(|e| e.into_inner());
        if g.len() > 512 {
            g.clear();
        }
        g.insert(key, imdb.clone());
        imdb
    }

    /// the SkipDB key for a title, when it has one. A Stremio episode id is
    /// `tt…:season:episode`; a movie is keyed by its IMDb id alone. A title without an IMDb id is
    /// simply not looked up — there is no reliable join key and guessing one would be worse.
    fn skipdb_key(&self, ident: &Ident) -> Option<(String, Option<u32>, Option<u32>)> {
        match ident {
            Ident::Title { type_, id } => {
                let base = id.split(':').next().unwrap_or(id);
                self.imdb_base(type_, base).map(|imdb| (imdb, None, None))
            }
            Ident::Episode { series, video } => {
                let mut parts = video.rsplitn(3, ':');
                let ep = parts.next()?.parse::<u32>().ok()?;
                let se = parts.next()?.parse::<u32>().ok()?;
                let tail = parts.next().unwrap_or("");
                // Stremio conventionally writes `tt<series>:S:E`, but prefer an IMDb id on the
                // series row when there is one: an addon that puts an EPISODE's own IMDb id in
                // the video prefix would otherwise key every lookup on an id IntroDB never
                // uses for TV.
                let imdb = if is_imdb_id(series) {
                    Some(series.to_string())
                } else if is_imdb_id(tail) {
                    Some(tail.to_string())
                } else {
                    self.imdb_base("series", series)
                }?;
                Some((imdb, Some(se), Some(ep)))
            }
            Ident::Season { .. } => None,
        }
    }

    /// SkipDB's outro from the cache, or — on the play read only — one bounded
    /// synchronous lookup under the caller's remaining marker deadline. The deadline is
    /// SHARED with IntroDB (3 s wall total, owned by the caller) but the two lookups run
    /// IN PARALLEL (see the play-read marker block below): each gets the full remaining
    /// budget as its own ceiling, and the read pays the slower of the two, not the sum.
    /// A spent budget skips the fetch entirely WITHOUT caching a miss it did not earn
    /// (the next play gets a fresh budget). A fetch that times out or fails in transport
    /// likewise caches nothing — only a definitive HTTP 200 settles (see
    /// `CreditsCache::warm_sync_bounded`).
    /// (The old async warm answered after the player had read its markers, losing the
    /// credits button for that whole playback; sync-under-budget publishes it this read.)
    fn skipdb_credits(
        &self,
        ident: &Ident,
        duration_ms: i64,
        budget_ms: u64,
    ) -> Option<(i64, i64)> {
        let (key, url) = self.skipdb_target(ident, duration_ms)?;
        crate::shim_credits::lookup(&self.skipdb, key, url, duration_ms, budget_ms)
    }

    /// The owned `(cache key, url)` pair for `ident`'s SkipDB lookup, or `None` when
    /// there is nothing to look up (no duration, no IMDb join key). Owned so the play
    /// read's detached parallel warm thread can carry them without borrowing `self`.
    fn skipdb_target(&self, ident: &Ident, duration_ms: i64) -> Option<(String, String)> {
        if duration_ms <= 0 {
            return None;
        }
        let (imdb, season, episode) = self.skipdb_key(ident)?;
        let key = format!("{imdb}|{season:?}|{episode:?}");
        let url = crate::shim_credits::url(&imdb, season, episode, duration_ms);
        Some((key, url))
    }

    /// The owned `(cache key, url)` pair for `ident`'s IntroDB lookup, or `None` when
    /// there is nothing to look up (no duration, a series row, no IMDb join key).
    /// `skipdb_key` is the shared IMDb join key: a title without one is simply not
    /// looked up, because guessing an IMDb id would be worse than no answer.
    fn introdb_target(&self, ident: &Ident, duration_ms: i64) -> Option<(String, String)> {
        if duration_ms <= 0 {
            return None;
        }
        // A show row is not playable and carries no markers; only its episodes (and films) do.
        // Without this, a show detail would burn a movie-mode lookup on the series' IMDb id.
        if matches!(ident, Ident::Title { type_, .. } if is_series(type_)) {
            return None;
        }
        let (imdb, season, episode) = self.skipdb_key(ident)?;
        let key = format!("{imdb}|{season:?}|{episode:?}");
        let url = crate::shim_introdb::url(&imdb, season, episode);
        Some((key, url))
    }

    /// IntroDB answer from cache, or start ONE lookup for the kinds the file's chapters
    /// did not supply.
    ///
    /// The play-path rule: the caller is a decision/play read
    /// (`probe_index.is_some()`), which blocks once on the bounded GET so THIS read
    /// already carries the marker (recap/intro/outro) — a playing item's markers are
    /// read once, and the async ordering once left them empty. `budget_ms` is the
    /// caller's remaining share of the shared 3 s marker WALL deadline (SkipDB runs in
    /// parallel against the same deadline — see the play-read marker block below); zero
    /// skips the fetch without caching a miss. A background warm may already lead this
    /// key (movie detail open / episode click — see
    /// [`warm_markers_background`](Self::warm_markers_background)): the bounded fetch
    /// then JOINS that flight inside the same budget instead of duplicating the GET.
    /// Cache hits and key-less titles log nothing: the per-call lines were pure volume
    /// on a step that runs per detail open. The one cold-key `warming` line and
    /// `fetch`'s own outcome line remain.
    fn introdb_segments(
        &self,
        ident: &Ident,
        duration_ms: i64,
        budget_ms: u64,
    ) -> Option<crate::shim_introdb::Segments> {
        let (key, url) = self.introdb_target(ident, duration_ms)?;
        if let Some(hit) = self.introdb.get(&key) {
            return hit;
        }
        if budget_ms == 0 {
            return None;
        }
        plx_base::eventlog::log(&format!("introdb: {key} warming {url}"));
        // synchronous-first-read under the shared marker deadline (see the doc comment).
        self.introdb.warm_sync_bounded(key, url, duration_ms, budget_ms)
    }

    /// Start the background IntroDB+SkipDB warm for one playable item — detached, so
    /// the read that triggers it (a movie detail open, or the episode click that
    /// opens the source picker) never waits on the network and never blocks paint.
    /// The play read later finds the settled hit, or joins the in-flight fetch
    /// inside its marker deadline (see `warm_bounded_with` in the marker caches);
    /// a play with no prior warm (Continue Watching straight to the player on a
    /// cold process) still sync-fetches under that same deadline.
    ///
    /// No-ops when both answers are already settled or already in flight (the
    /// picker polls repeatedly). The warm parses under the caller's duration —
    /// guessed for an episode (show runtime) — so it only ever STORES hits; a
    /// definitive empty stays cold for the play read to settle with the probed
    /// file's real duration.
    fn warm_markers_background(&self, ident: &Ident, duration_ms: i64) {
        if duration_ms <= 0 || matches!(ident, Ident::Title { type_, .. } if is_series(type_)) {
            return;
        }
        let intro = self
            .introdb_target(ident, duration_ms)
            .filter(|(key, _)| self.introdb.get(key).is_none() && !self.introdb.is_claimed(key));
        let skip = self
            .skipdb_target(ident, duration_ms)
            .filter(|(key, _)| self.skipdb.get(key).is_none() && !self.skipdb.is_claimed(key));
        if intro.is_none() && skip.is_none() {
            return;
        }
        let introdb = self.introdb.clone();
        let credits = self.skipdb.clone();
        let guard = self.worker_guard();
        if std::thread::Builder::new()
            .name("pmsshim-marker-warm".into())
            .spawn(move || {
                let _guard = guard;
                // Each leg gets its own 3 s ceiling, sequentially on this detached
                // thread; the play read joins whichever leg it needs inside its own
                // shared deadline.
                if let Some((key, url)) = intro {
                    introdb.warm_background_bounded(key, url, duration_ms, 3_000);
                }
                if let Some((key, url)) = skip {
                    credits.warm_background_bounded(key, url, duration_ms, 3_000);
                }
            })
            .is_err()
        {
            plx_base::eventlog::log("marker-warm: spawn refused; play read fetches cold");
        }
    }

    /// Whether IntroDB's CACHED answer already carries an outro — no network leg, no
    /// key guessing beyond the guards `introdb_segments` applies. The play-read marker
    /// block spawns its parallel SkipDB thread only when this is false: a cached
    /// IntroDB outro settles the credits question without spending a second lookup.
    fn introdb_cached_outro(&self, ident: &Ident, duration_ms: i64) -> bool {
        if duration_ms <= 0 {
            return false;
        }
        if matches!(ident, Ident::Title { type_, .. } if is_series(type_)) {
            return false;
        }
        let Some((imdb, season, episode)) = self.skipdb_key(ident) else {
            return false;
        };
        let key = format!("{imdb}|{season:?}|{episode:?}");
        self.introdb
            .get(&key)
            .is_some_and(|hit| hit.is_some_and(|s| s.outro.is_some()))
    }

    fn slot(&self, rk: RatingKey, ident: &Ident) -> Option<Arc<StreamSlot>> {
        let (type_, id) = self.stream_target(ident)?;
        // Synthetic related keys have no `Ident` in the table; they name the title as `tmdb:<id>`
        // to addons. Both that and a real catalog item whose id IS a `tmdb:` id go through the
        // same translation, so Torrentio and the subtitle addons get the IMDb id they index by.
        let addon_id = translate_to_stremio_id(rk).unwrap_or(id);
        let translated_id = self.addon_id_for(&type_, &addon_id);
        let mut g = self.stream_state.streams.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = g.get(&rk) {
            let st = s.state.lock().unwrap_or_else(|e| e.into_inner());
            // A slot still filling is shared, never duplicated. A failed or genuinely empty slot
            // is kept through its short backoff so the picker can see the fault and offer Retry;
            // only after that, or after the full TTL for real rows, is a fresh fetch started.
            if !st.done {
                return Some(s.clone());
            }
            if st.retry_at.is_some_and(|at| Instant::now() < at) {
                return Some(s.clone());
            }
            let ttl = if st.streams.is_empty() { STREAM_EMPTY_TTL } else { STREAM_TTL };
            if s.started.elapsed() < ttl {
                return Some(s.clone());
            }
        }
        if g.len() > 200 {
            g.retain(|_, s| s.started.elapsed() < STREAM_TTL);
        }
        let slot = Arc::new(StreamSlot {
            started: Instant::now(),
            state: Mutex::new(SlotState::default()),
            cv: Condvar::new(),
        });
        g.insert(rk, slot.clone());
        drop(g);
        let (backend, s2, deadline) =
            (self.backend.clone(), slot.clone(), self.cfg.stream_deadline);
        let subs_backend = self.backend.clone();
        let sub_cache = self.subtitle_cache.clone();
        let (st, sid) = (type_.clone(), translated_id.clone());
        // Subtitles ride beside the streams, never in front of them.
        let slot_subs = slot.clone();
        // Slot fetches are deliberately NOT bounded by the catalog permits: the permit
        // gate (no timeout, no priority) queued a playing title's fetch behind up to
        // eight catalog fills and other titles' sweeps, eating the slot's own 60 s
        // deadline. Concurrency is bounded structurally instead — only a detail open,
        // an episode click (the picker poll) or a play ever spawns a slot (listing
        // reads warm nothing, see `item_probed_warm`), so at most a couple of titles'
        // fetches overlap in normal navigation. The fd cascade the permits were added
        // for (2026-12-10 EMFILE abort) came from listing reads warming every title on
        // a page; that warm is gone, and the permits remain for catalog fills.
        let guard = self.worker_guard();
        let started = std::thread::Builder::new()
            .name("pmsshim-streams".into())
            .spawn(move || {
                let _guard = guard;
                // Anchor the fetch deadline HERE (see `SlotState::fetch_started`).
                s2.state.lock().unwrap_or_else(|e| e.into_inner()).fetch_started = Some(Instant::now());
                let mut on_batch = |b: &[Stream]| {
                    let mut st = s2.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.land_batch(b.iter().cloned());
                    s2.cv.notify_all();
                };
                let fetched = backend.streams_fetch(&type_, &translated_id, deadline, &mut on_batch);
                let mut st = s2.state.lock().unwrap_or_else(|e| e.into_inner());
                // A backend that only returns at the end (no batches) still lands here.
                if st.streams.is_empty() && !fetched.rows.is_empty() {
                    st.land_batch(fetched.rows);
                }
                st.faulted = fetched.faulted;
                st.answered = fetched.answered;
                st.asked = fetched.asked;
                st.done = true;
                if st.streams.is_empty() {
                    // A fault is NOT an empty catalog: a short backoff and a retry affordance,
                    // not half an hour of "nothing here".
                    st.retry_at = Some(Instant::now() + if fetched.faulted { STREAM_RETRY } else { STREAM_EMPTY_TTL });
                }
                s2.cv.notify_all();
            })
            .is_ok();
        // A slot whose thread never started is a fault, not an empty answer: report `done` so the
        // picker does not poll forever, but mark the fault so it can offer a retry.
        if !started {
            let mut st = slot.state.lock().unwrap_or_else(|e| e.into_inner());
            st.faulted = true;
            st.asked = 1;
            st.done = true;
            st.retry_at = Some(Instant::now() + STREAM_RETRY);
            slot.cv.notify_all();
        }
        let guard = self.worker_guard();
        let subs_spawned = std::thread::Builder::new()
            .name("pmsshim-subs".into())
            .spawn(move || {
                let _guard = guard;
                let key = crate::shim_subtitle_cache::SubtitleCache::key(&st, &sid);
                // A cache hit (or a fault still in its backoff) is answered locally on
                // its way to the slot; only a real miss fetches (through
                // `fetch_cached`'s single-flight claim, so concurrent readers of the
                // same title share one subtitle sweep).
                let subs = if let Some(rows) = sub_cache.get(&key) {
                    crate::shim_backend::Fetch::ok((*rows).clone(), 1, 1)
                } else if sub_cache.faulted(&key) {
                    crate::shim_backend::Fetch::with_fault(Vec::new(), 0, 1)
                } else {
                    crate::shim_subtitle_cache::fetch_cached(
                        &sub_cache, &key, ||{ subs_backend.subtitles_fetch(&st, &sid)}
                    )
                };
                let subs_faulted = subs.faulted;
                let mut g = slot_subs.state.lock().unwrap_or_else(|e| e.into_inner());
                // Ids are assigned by the shim on first read (see `ranked`), so only stash here.
                g.subs = subs.rows
                    .into_iter()
                    .take(40)
                    .map(|s| {
                        let title = s.release_title();
                        SubRef {
                            id: 0,
                            lang: format!("{}\u{0}{}", s.lang, s.url),
                            title,
                            selected: false,
                        }
                    })
                    .collect();
                g.subs_faulted = subs_faulted;
                g.subs_done = true;
                drop(g);
                slot_subs.cv.notify_all();
            })
            .is_ok();
        if !subs_spawned {
            let mut g = slot.state.lock().unwrap_or_else(|e| e.into_inner());
            g.subs_done = true;
            drop(g);
            slot.cv.notify_all();
        }
        Some(slot)
    }

    /// Drop the item's slot and start a fresh fan-out now, bypassing the fault backoff. An
    /// explicit viewer Retry must not wait out a short cache window; the old slot's waiters are
    /// woken by `ranked` on the next read, which sees the replacement slot.
    pub fn retry_streams(&self, rk: RatingKey) -> bool {
        let Some(ident) = self.keys.ident(rk).or_else(|| synthetic_ident(rk)) else { return false; };
        self.stream_state.streams.lock().unwrap_or_else(|e| e.into_inner()).remove(&rk);
        self.slot(rk, &ident).is_some()
    }

    /// The ranked playable streams of an item (waiting per the deadline/grace rules) and the
    /// subtitles known so far. Each entry carries its arrival index. The last bool says whether
    /// the sub-addon thread has finished: streams usually complete first (a play must not wait
    /// for subtitles), so a caller that wants the late sidecars has to keep asking.
    ///
    /// **`chosen` ends the wait once a stream has been picked.** `/nuvio/select` records the
    /// viewer's file, and from that moment no addon still answering can change which one plays —
    /// so the resolve that follows a pick must not sit out the grace window (nor, for a picked
    /// stream the local playable test does not recognise, the whole deadline) waiting for a list
    /// it will not use. That wait is what made a pick made during progressive loading look like it
    /// had to wait for every addon to finish. The DETAIL page's own fetch passes `false`: its list
    /// keeps filling, and the picker polls it until the addons are done.
    fn ranked(
        &self,
        rk: RatingKey,
        ident: &Ident,
        runtime_secs: Option<u32>,
        max_wait: Duration,
        chosen: bool,
    ) -> Ranked {
        self.ranked_inner(rk, ident, runtime_secs, max_wait, chosen, true)
    }

    /// [`ranked`](Self::ranked) with the subtitle grace switchable. The Part
    /// serve ([`part`](Self::part)) passes `honor_subs=false`: the decision
    /// read already waited out (or skipped) the grace to auto-pick a
    /// subtitle, and the player opening the file must not pay a second,
    /// fresh grace — measured at a constant ~2.5 s of `ff: open` on every
    /// play whose subtitle addons were still pending. Every other caller
    /// keeps the grace exactly as before.
    #[allow(clippy::too_many_arguments)]
    fn ranked_inner(
        &self,
        rk: RatingKey,
        ident: &Ident,
        runtime_secs: Option<u32>,
        max_wait: Duration,
        chosen: bool,
        honor_subs: bool,
    ) -> Ranked {
        let Some(slot) = self.slot(rk, ident) else {
            return Ranked { streams: Vec::new(), subs: Vec::new(), done: true, subs_done: true,
                subs_faulted: false, faulted: true, failed: true, retry_after_ms: 0 };
        };
        let mut st = slot.state.lock().unwrap_or_else(|e| e.into_inner());
        let ts_owned = self.torrent_server();
        let ts = ts_owned.as_deref();
        // Only block playback on subtitle addons when the viewer has auto-selection on AND a
        // language to rank against; otherwise there is nothing to auto-enable, so return streams
        // at once. Manual mode (0) never waits for subtitles.
        let mode = self.account.subtitle_auto_mode();
        let lang = self.account.subtitle_language();
        let wait_for_subs = honor_subs && mode != 0 && lang.is_some();
        let mut first_playable: Option<Instant> = None;
        loop {
            if st.done && (!wait_for_subs || st.subs_done) {
                break;
            }
            if chosen
                && st.selected.is_some_and(|i| i < st.streams.len())
                && (!wait_for_subs || st.subs_done)
            {
                break;
            }
            // The deadline is anchored at the fetch's actual start, recomputed each
            // pass so a fetch that starts mid-wait re-anchors the window instead of
            // expiring on thread-start time. While the fetch has not started yet (the
            // worker thread is not scheduled), the wait may run one full fetch window:
            // creation + max_wait + stream_deadline. A zero max_wait (a detail read that
            // must not block) keeps its immediate return in both branches.
            let deadline_at = match st.fetch_started {
                Some(fetch_start) => {
                    fetch_start
                        + self
                            .cfg
                            .stream_deadline
                            .min(fetch_start.elapsed() + max_wait)
                }
                None if max_wait.is_zero() => slot.started,
                None => slot.started + max_wait + self.cfg.stream_deadline,
            };
            // `now` after the computation: with max_wait=0 the fetch-anchored deadline
            // lands AT the computation instant, and a now captured before it would miss
            // the break by microseconds every pass and spin until the fetch lands.
            let now = Instant::now();
            if now >= deadline_at {
                break;
            }
            if first_playable.is_none()
                && st
                    .streams
                    .iter()
                    .any(|s| shim_media::playable_url(s, ts).is_some())
            {
                first_playable = Some(Instant::now());
            }
            // The Part serve (`honor_subs=false`) must not re-burn this grace: a
            // playable stream in hand is enough to open the file, so it breaks the
            // moment one is seen (the done/selected breaks above handle the settled
            // cases). Gating only `wait_for_subs` left this block armed for a
            // still-filling slot with no recorded pick — a second fresh grace after
            // the decision read already paid one. Callers honoring subtitles keep
            // the strict cap: a slow subtitle addon never blocks playback past it.
            if first_playable.is_some() && !honor_subs {
                break;
            }
            let mut wait = deadline_at.duration_since(now);
            if let Some(t) = first_playable {
                let g = self.cfg.stream_grace.saturating_sub(t.elapsed());
                if g.is_zero() {
                    break;
                }
                wait = wait.min(g);
            }
            st = slot
                .cv
                .wait_timeout(st, wait.min(Duration::from_millis(250)))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        // Assign subtitle ids once, registering their URLs for `/library/streams/{id}`.
        for s in st.subs.iter_mut().filter(|s| s.id == 0) {
            let id = self.stream_state.next_sub.fetch_add(1, Ordering::Relaxed);
            if let Some((lang, url)) = s.lang.split_once('\u{0}') {
                self.insert_sub_url(id, url.to_string());
                s.lang = lang.to_string();
            }
            s.id = id;
        }
        // Subtitles the viewer installed from the Search page ride beside the addons' own. They
        // outlive the slot, so they come from the shim, not from the addon threads that filled
        // it. The auto rank against the stream that plays happens below; an install still
        // overrides that pick.
        let installed = self
            .stream_state.installed_subs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&rk)
            .cloned()
            .unwrap_or_default();
        for s in &installed {
            if !st.subs.iter().any(|x| x.id == s.id) {
                st.subs.push(SubRef {
                    id: s.id,
                    lang: s.lang.clone(),
                    title: s.title.clone(),
                    selected: false,
                });
            }
        }
        let subs: Vec<SubRef> = st
            .subs
            .iter()
            .map(|s| SubRef {
                id: s.id,
                lang: s.lang.clone(),
                title: s.title.clone(),
                selected: false,
            })
            .collect();
        // The ranking cache: `rank` classifies every raw stream (the expensive
        // part) and used to run on every detail/decision/Part/picker read even
        // though the raw list is frozen between batches. A hit clones the
        // cached entries — `Classified` now carries its arrival index, so no
        // equality-scan recovery runs either. Reading `audio_codecs` under the
        // slot lock is safe: its writers take only that RwLock. An incomplete
        // slot caches its partial ranking under its CURRENT generation: when
        // the next batch lands the generation bumps and the next read
        // re-ranks, and `done`/`subs_done`/fault flags below are still read
        // fresh per call, so the cache can never make a filling slot look
        // complete. Alternating rank params (e.g. two runtimes) evict each
        // other and simply re-rank, exactly as before.
        let audio = self
            .audio_codecs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let key = RankKey {
            generation: st.generation,
            len: st.streams.len(),
            runtime_secs,
            torrent_server: ts_owned.clone(),
            engine_available: plx_stremio::sbengine::available(),
            audio_ok: audio.clone(),
        };
        let cached = st.rank_cache.as_ref().filter(|e| e.key == key).map(|e| e.ranked.clone());
        let selected = st.selected;
        let done = st.done;
        let subs_done = st.subs_done;
        let subs_faulted = st.subs_faulted;
        let faulted = st.faulted;
        let retry_at = st.retry_at;
        let raw = if cached.is_none() { Some(st.streams.clone()) } else { None };
        drop(st);
        let ranked_vec: Vec<Classified> = match cached {
            Some(c) => c,
            None => {
                let computed = shim_media::rank(raw.as_deref().unwrap_or(&[]), runtime_secs, ts, &audio);
                // A batch may have landed while ranking the snapshot; only
                // store when the slot still holds that exact generation, so a
                // stale ranking can never be served for newer raw streams.
                let mut st2 = slot.state.lock().unwrap_or_else(|e| e.into_inner());
                if st2.generation == key.generation && st2.streams.len() == key.len {
                    #[cfg(test)]
                    {
                        st2.rank_computes += 1;
                    }
                    st2.rank_cache = Some(RankCache { key, ranked: computed.clone() });
                }
                computed
            }
        };
        // Arrival indices ride on `Classified` (see `shim_media::rank`); the
        // tuple is what `/nuvio/select` and the picker's `addon_name` groups
        // address, unchanged in shape.
        let mut out: Vec<(usize, Classified)> = ranked_vec.into_iter().map(|c| (c.index, c)).collect();
        if let Some(sel) = selected {
            if let Some(p) = out.iter().position(|(i, _)| *i == sel) {
                let x = out.remove(p);
                out.insert(0, x);
            }
        }
        if selected.is_none() {
            let last = self.watch_sync.watch.get(rk).last_stream;
            Self::promote_last_stream(&mut out, last.as_ref(), false);
            // a Next handoff lands on a NEW ratingKey, so the per-item memory
            // above cannot help. Promote the source played for another episode of this series,
            // matching by release hash / binge group / addon instead of the expiring URL.
            if let Ident::Episode { series, .. } = ident {
                crate::shim_source_memory::promote(&mut out, series);
            }
        }
        // The auto pick is ranked against the stream that actually plays (`out[0]` after
        // rank/pick/promote): a `movie1.1080.bluray.mkv` video prefers the
        // `movie1.1080.bluray.*.srt` sidecar over a bare one. The slot's own list is re-marked
        // (and cloned into every Media), so detail rows, `/decision` and `/nuvio/streams` agree.
        // No streams yet → no video, language-only rank (file order).
        let mut subs = subs;
        {
            let video = out.first().map(|(_, c)| &c.info);
            shim_media::apply_subtitle_preference_mode(&mut subs, lang.as_deref(), video, mode);
        }
        // Search-page installs still override the auto pick: the newest install IS the pick.
        if let Some(newest) = installed.last() {
            let newest_id = newest.id;
            for s in subs.iter_mut() {
                s.selected = s.id == newest_id;
            }
        }
        let failed = faulted && out.is_empty();
        let retry_after_ms = retry_at
            .map(|at|{ at.saturating_duration_since(Instant::now()).as_millis().min(u32::MAX as u128) as u32})
            .unwrap_or(0);
        Ranked { streams: out, subs, done, subs_done, subs_faulted, faulted, failed, retry_after_ms }
    }

    // ---- rows -------------------------------------------------------------------------------

    /// Shim wrapper delegating to `WatchSync::watch_fields` (see there).
    fn watch_fields(&self, row: &mut Value, rk: RatingKey) {
        self.watch_sync.watch_fields(row, rk);
    }

    fn preview_row(&self, p: &MetaPreview) -> Value {
        self.preview_row_card(p, true)
    }

    /// Build a catalog row. `remember` controls the card cache a later CSV listing read
    /// answers from: callers whose returned row carries a DIFFERENT ratingKey than the
    /// preview's (the synthetic TMDB rows, which overwrite `ratingKey`/`key` after the
    /// call) pass `false` — the card the old code stored under the preview's key was
    /// never the row handed out, so skipping it changes no answer.
    fn preview_row_card(&self, p: &MetaPreview, remember: bool) -> Value {
        let rk = self.keys.key_of(&Ident::Title {
            type_: p.type_.clone(),
            id: p.id.clone(),
        });
        let series = is_series(&p.type_);
        let section = if series {
            SECTION_SHOWS
        } else {
            SECTION_MOVIES
        };
        let poster = self.poster_url(&p.id, p.poster.as_deref());
        // A catalog entry is thin: Cinemeta's `metas` carry a runtime, Nuvio's carry neither it nor
        // a rating. The title's own `meta` (asked when its detail page opened in this run) has
        // both, so a thin entry borrows them rather than leaving the card's Length and Age rating
        // blank. This is a cache read only — a card never starts a network call.
        let detail_meta = (p.runtime.is_none() || p.certification.is_none())
            .then(|| self.metas.get(&p.type_, &p.id))
            .flatten();
        let runtime = p
            .runtime
            .as_deref()
            .or_else(|| detail_meta.as_deref().and_then(|m| m.runtime.as_deref()));
        let certification = p
            .certification
            .as_deref()
            .or_else(||{ detail_meta.as_deref().and_then(|m| m.certification.as_deref())});
        // A real PMS knows every film's duration and rating because it stores the file and its
        // metadata. Here both live in the title's own addon `meta`, which a catalog entry may not
        // carry (Nuvio's TMDB catalogs send neither; Cinemeta sends a runtime but no certificate).
        // Ask for what is missing once, off the request path; the next paint reads the answer.
        if runtime.is_none() || certification.is_none() {
            self.facts.want(&p.type_, &p.id);
        }
        let mut row = json!({
            "ratingKey": rk.to_string(),
            // PMS show keys address `/children`; leaves address `/library/metadata/{rk}`.
            "key": format!("/library/metadata/{rk}{}", if series { "/children" } else { "" }),
            "guid": format!("nuvio://{}/{}", p.type_, p.id),
            "type": if series { "show" } else { "movie" },
            "title": p.name, "titleSort": title_sort_key(&p.name),
            "librarySectionID": section, "librarySectionTitle": if series { "TV Shows" } else { "Movies" },
            "librarySectionKey": format!("/library/sections/{section}"),
            "summary": p.description.clone().unwrap_or_default(),
            "thumb": poster,
            "art": p.background.clone().unwrap_or_default(),
            // Addons carry no reliable addedAt; persist local first-seen time in nuvio.redb.
            "addedAt": first_seen_added_at(self.store(), p), "updatedAt": 0,
            "Genre": tags(&p.genres, false),
            "UltraBlurColors": blur_colors(&poster),
        });
        // The addon's title logo is PMS's `clearLogo`; `/photo/…?url=…/clearLogo` resolves it back
        // out of this row, so the heroes get real title art instead of the text fallback.
        if let Some(logo) = p.logo.as_deref().filter(|logo| !logo.is_empty()) {
            row["clearLogo"] = json!(logo);
        }
        if let Some(y) = year_of(p.release_info.as_deref()) {
            row["year"] = json!(y);
        }
        // The Under posters details line reads these as `duration` / `contentRating`, and a
        // catalog row is the only place it can get them: without the addon's own runtime a poster
        // has no Length, and with no certification no Age rating. Both are optional on the wire
        // and absent on most catalogs, so each is emitted only when the addon supplied it.
        if let Some(ms) = runtime_ms(runtime) {
            row["duration"] = json!(ms);
        }
        if let Some(rating) = certification.map(str::trim).filter(|r| !r.is_empty()) {
            row["contentRating"] = json!(rating);
        }
        if let Some(r) = rating_of(p.imdb_rating.as_deref()) {
            row["audienceRating"] = json!(r);
            row["audienceRatingImage"] = json!("imdb://image.rating");
        }
        // Rotten Tomatoes as the addon supplied it: the critic score keeps its flat pair, and
        // the audience (popcorn) score rides `Rating[]` beside it — never instead of the
        // array, which the converter prefers wholesale (replacing it would drop IMDb). An
        // audience-only meta still gets the array (popcorn + IMDb), with no critic flat pair.
        // The upright/spilled state is the one place a threshold is chosen here: a bare
        // percent carries no bucket state (a real PMS names the state itself — upstream's
        // fixtures carry a spilled bucket at 8.5), so the shim mirrors its own critic cutoff
        // (>= 60 percent reads as the standing bucket) rather than inventing a second rule.
        let critic = tomato_score(p);
        let audience = audience_score(p);
        if critic.is_some() || audience.is_some() {
            let mut ratings = Vec::new();
            if let Some(score) = critic {
                let image = if score >= 60.0 {
                    "rottentomatoes://image.rating.ripe"
                } else {
                    "rottentomatoes://image.rating.rotten"
                };
                row["rating"] = json!(score / 10.0);
                row["ratingImage"] = json!(image);
                ratings.push(json!({"type": "critic", "value": score / 10.0, "image": image}));
            }
            if let Some(score) = audience {
                let image = if score >= 60.0 {
                    "rottentomatoes://image.rating.upright"
                } else {
                    "rottentomatoes://image.rating.spilled"
                };
                ratings.push(json!({"type": "audience", "value": score / 10.0, "image": image}));
            }
            if let Some(imdb) = rating_of(p.imdb_rating.as_deref()) {
                ratings.push(
                    json!({"type": "audience", "value": imdb, "image": "imdb://image.rating"}),
                );
            }
            row["Rating"] = json!(ratings);
        }
        if !series {
            self.watch_fields(&mut row, rk);
        }
        if remember {
            self.remember_card(rk, &row);
        }
        row
    }

    /// Keep the card a listing read will ask for again, so that read costs no addon `meta` and no
    /// TMDB. Bounded: a huge library clears rather than grows without limit, and a cleared card is
    /// simply re-resolved the old way.
    fn remember_card(&self, rk: RatingKey, row: &Value) {
        let mut cards = self.handoff_state.cards.lock().unwrap_or_else(|e| e.into_inner());
        // A repaint rebuilds the identical row for every card on the shelf; cloning and
        // re-inserting it per row per repaint is pure churn. Only an absent or changed
        // card is stored — the stored content is the same either way.
        if cards.get(&rk) == Some(row) {
            return;
        }
        if cards.len() > 8192 {
            cards.clear();
        }
        cards.insert(rk, row.clone());
    }

    fn meta_row(&self, rk: RatingKey, m: &Meta) -> Value {
        let p = preview_from_meta(m, &m.id);
        let mut row = self.preview_row(&p);
        row["ratingKey"] = json!(rk.to_string());
        row["key"] = json!(format!("/library/metadata/{rk}{}", if is_series(&m.type_) { "/children" } else { "" }));
        if let Some(d) = date_of(m.released.as_deref()) {
            row["originallyAvailableAt"] = json!(d);
        }
        if row.get("year").is_none() {
            if let Some(y) = year_of(m.released.as_deref()) {
                row["year"] = json!(y);
            }
        }
        row["Role"] = tags(&m.cast, true);
        row["Director"] = tags(&m.director, false);
        row["Writer"] = tags(&m.writer, false);
        if let Some(c) = &m.country {
            row["Country"] = tags(&[c.clone()], false);
        }
        let series = is_series(&m.type_);
        row["duration"] = json!(runtime_ms(m.runtime.as_deref()).unwrap_or(if series {
            DEFAULT_EPISODE_MS
        } else {
            DEFAULT_MOVIE_MS
        }));
        if series {
            // One sorted pass + one batched watch read for the whole row (was: a sort
            // for `eps`, a second sort inside `seasons_of`, and a locked `get` per episode).
            let eps = episodes_of(m);
            let ep_keys: Vec<RatingKey> = eps.iter().map(|(_, _, v)| self.episode_key(&m.id, &v.id)).collect();
            let watched = self.watch_sync.watch.get_many(&ep_keys);
            let viewed = ep_keys
                .iter()
                .filter(|k| watched.get(k).is_some_and(|w| w.view_count > 0))
                .count();
            row["childCount"] = json!(seasons_of_eps(&eps).len());
            row["leafCount"] = json!(eps.len());
            row["viewedLeafCount"] = json!(viewed);
        }
        row
    }

    /// The `append_to_response` set this title still needs, read from what its addon `meta`
    /// already supplied: ask for what is missing, and nothing else.
    ///
    /// - `credits` and `recommendations` always: no addon names a TMDB person id (the cast
    ///   shelf's click-through and its filmography) or a recommendation list (the Related shelf's
    ///   only source).
    /// - `videos` only when the meta named no trailer — [`Self::trailer_candidates`] builds the
    ///   shelf from the meta's ids otherwise.
    /// - `images` only when the meta has no wordmark. It is roughly half the answer (≈76 KB of
    ///   ≈154 KB on `movie/603`), so a title whose addon supplied a logo never pays for it, while
    ///   a thin addon gets a real logo instead of the text fallback (`tmdb_fill`).
    ///
    /// A cache read only. The item route has just loaded this meta, and `/related` resolves its
    /// TMDB id through the same `meta`, so both halves of a detail read agree on the URL and share
    /// one request.
    /// The TMDB `append_to_response` set for one title, built from the addon's own meta.
    ///
    /// `credits` and `recommendations` are always asked: no addon in the protocol carries a TMDB
    /// person id or a recommendation list.
    ///
    /// `videos` is always asked too. An addon meta may name one trailer (Cinemeta and Nuvio's
    /// catalogs often name exactly one), but TMDB's `videos` is a SET — the shelf drew a single
    /// tile where the title has several — and the leg costs ~7 KB on a request that is paid for
    /// anyway. The addon's own ids still come first (`trailer_candidates`), so this widens the
    /// shelf without reordering it.
    ///
    /// `images` is asked only when the meta supplied no wordmark: it is roughly half the answer
    /// (measured 154 KB against 78 KB on `movie/603`), and an addon-backed row's logo is the
    /// addon's own `meta.logo`.
    fn enrich_appends(&self, type_: &str, id: &str) -> String {
        let meta = self.metas.get(type_, id);
        let blank = |value: Option<&str>| value.is_none_or(|value| value.trim().is_empty());
        let mut legs = vec!["credits", "recommendations", "videos"];
        if meta.as_ref().is_none_or(|meta| blank(meta.logo.as_deref())) {
            legs.push("images");
        }
        legs.join(",")
    }/// Sync-fill TMDB `Role[]` (thumbs + characters) onto a PLAY row whose leaf
    /// carries addon names only (or no cast at all), through the one enrichment
    /// path a detail row takes ([`Self::enrich_row`]) — so the roles land in the
    /// same cache a detail open would have warmed, and this title never pays
    /// twice. Episodes enrich under their SHOW's key, the key the episode leaf's
    /// cast describes. A leaf whose roles already carry thumbs is left untouched:
    /// no TMDB exchange is spent re-proving what is on the row.
    fn fill_play_roles(&self, rk: RatingKey, ident: &Ident, row: &mut Value, budget_ms: u64) {
        let thumbs_missing = match row.get("Role").and_then(Value::as_array) {
            Some(roles) => roles.iter().any(|r| {
                r.get("thumb")
                    .and_then(Value::as_str)
                    .is_none_or(|t| t.trim().is_empty())
            }),
            None => true,
        };
        if !thumbs_missing {
            return;
        }
        let (title_rk, type_, id) = match ident {
            Ident::Title { type_, id } => (rk, type_.clone(), id.clone()),
            Ident::Episode { series, .. } | Ident::Season { series, .. } => {
                match self.keys.existing_key_of(&Ident::Title {
                    type_: "series".into(),
                    id: series.clone(),
                }) {
                    Some(key) => (key, "series".into(), series.clone()),
                    None => return,
                }
            }
        };
        // The network leg is budgeted and throttled: a complete cached enrichment
        // applies for free, but a miss may pay TMDB only inside the play read's
        // remaining budget and at most once a minute per title — a failing TMDB
        // must not tax every play attempt (and every fallback candidate) in full.
        let cached = self.enrich.get(&type_, &id).is_some_and(|e| e.is_complete());
        if !cached {
            if budget_ms < 400 {
                return;
            }
            let key = (type_, id);
            let mut attempts = self.role_fill_attempts.lock().unwrap_or_else(|e| e.into_inner());
            if attempts.get(&key).is_some_and(|at| at.elapsed() < Duration::from_secs(60)) {
                return;
            }
            attempts.insert(key, Instant::now());
            drop(attempts);
        }
        // Roles only: enrichment also stamps trailers and a TMDB rating (under the
        // SHOW's key for an episode) — neither belongs on a play row.
        let extras = row.get("Extras").cloned();
        let rating = row.get("Rating").cloned();
        self.enrich_row(title_rk, row);
        match extras {
            Some(v) => row["Extras"] = v,
            None => {
                if let Some(o) = row.as_object_mut() {
                    o.remove("Extras");
                }
            }
        }
        match rating {
            Some(v) => row["Rating"] = v,
            None => {
                if let Some(o) = row.as_object_mut() {
                    o.remove("Rating");
                }
            }
        }
    }

    /// TMDB cast on a detail row (a movie also gets its TMDB trailer). One request per title:
    /// `movie_details` / `tv_details` already append `credits` (and `recommendations`).
    ///
    /// The result is cached under `(type, id)`, so a title opened before costs nothing after a
    /// restart. Only a complete TMDB exchange is cached: no key, an unresolved id or a failed call
    /// falls back to the Cinemeta trailer and is retried next time, rather than freezing a
    /// transient failure for a month.
    fn enrich_row(&self, rk: RatingKey, row: &mut Value) {
        let Some(Ident::Title { type_, id }) = self.keys.ident(rk) else {
            return;
        };
        if let Some(cached) = self.enrich.get(&type_, &id) {
            // A row written before the related shelf was kept has no recommendations in it: treat
            // it as incomplete and refresh it, so an upgraded install converges after one open.
            // a row written before the raw `videos` were kept is incomplete too —
            // refresh it once so the trailer shelf stops paying TMDB again on every later open.
            // a row written before the TMDB vote was kept has `score_fetched` false and is
            // incomplete the same way; a fetched-without-vote row is complete (see
            // `Enrichment::is_complete`), so the refresh happens once, never per open.
            if cached.is_complete() {
                cached.apply(row);
                return;
            }
        }
        let series = is_series(&type_);
        let Some(meta) = self.meta(&type_, &id) else {
            return;
        };
        let Some(client) = TmdbClient::from_env() else {
            let candidates = self.trailer_candidates(rk, false);
            if !candidates.is_empty() {
                row["Extras"] = trailer_extras(rk, &candidates);
            }
            return;
        };
        // an IMDb id maps to one TMDB id forever; persist any `/find` answer so a
        // later open (or a restart) never pays that call again. The moviedb_id fast path and the
        // fallback order inside the resolvers are unchanged.
        let persistent = crate::shim_tmdb_ids::PersistentIdLookup::new(&client, self.store_arc());
        let tmdb_id = match if series {
            resolve_tmdb_series_id(&persistent, &id, meta.imdb_id.as_deref(), meta.moviedb_id)
        } else {
            resolve_tmdb_movie_id(&persistent, &id, meta.imdb_id.as_deref(), meta.moviedb_id)
        } {
            Ok(id) => id,
            Err(_) => None,
        };
        let Some(tmdb_id) = tmdb_id else {
            let candidates = self.trailer_candidates(rk, false);
            if !candidates.is_empty() {
                row["Extras"] = trailer_extras(rk, &candidates);
            }
            return;
        };

        let mut learned = Enrichment {
            tmdb_id,
            ..Default::default()
        };
        let mut complete = true;
        // One request now carries the cast, the related shelf, the logo AND
        // every trailer/teaser (`append_to_response=…,videos`). The old split
        // spent a second call per movie on `/movie/{id}/videos` just to pick
        // the first one; the shelf needs them all anyway.
        let appends = self.enrich_appends(&type_, &id);
        let mut fills: Vec<(&'static str, String)> = Vec::new();
        let videos = if series {
            match client.tv_details_with(tmdb_id, &appends) {
                Ok(details) => {
                    set_roles(row, &details.credits.cast);
                    fills = tmdb_fill(
                        row,
                        details.show.overview.as_deref(),
                        details.show.poster_path.as_deref(),
                        details.show.backdrop_path.as_deref(),
                        details.images.as_ref(),
                    );
                    learned.roles = row.get("Role").cloned();
                    learned.related = Some(RelatedSource::Shows(details.recommendations.results));
                    learned.score = details.show.vote_average;
                    learned.score_fetched = true;
                    details.videos
                }
                Err(_) => {
                    complete = false;
                    None
                }
            }
        } else {
            match client.movie_details_with(tmdb_id, &appends) {
                Ok(details) => {
                    set_roles(row, &details.credits.cast);
                    fills = tmdb_fill(
                        row,
                        details.movie.overview.as_deref(),
                        details.movie.poster_path.as_deref(),
                        details.movie.backdrop_path.as_deref(),
                        details.images.as_ref(),
                    );
                    learned.roles = row.get("Role").cloned();
                    learned.related = Some(RelatedSource::Movies(details.recommendations.results));
                    learned.score = details.movie.vote_average;
                    learned.score_fetched = true;
                    learned.collection_ref = details.movie.belongs_to_collection;
                    details.videos
                }
                Err(_) => {
                    complete = false;
                    None
                }
            }
        };
        // Put the filled fields back into the meta cache: a later open (and every listing card
        // built from that meta) carries them without another TMDB request. The addon's own values
        // are never overwritten — only the blanks are.
        if !fills.is_empty() {
            let mut patched = (*meta).clone();
            for (key, value) in &fills {
                match *key {
                    "summary" => patched.description = Some(value.clone()),
                    "thumb" => patched.poster = Some(value.clone()),
                    "art" => patched.background = Some(value.clone()),
                    "clearLogo" => patched.logo = Some(value.clone()),
                    _ => {}
                }
            }
            self.metas.insert(&type_, &id, Arc::new(patched));
        }
        // keep the raw videos beside the rendered Extras. The `/extras` route
        // and the play-time picker ask for trailer ids again on every detail open; without this
        // they re-fetch the SAME TMDB details the enrichment already paid for.
        // Seed the dedicated TMDB-candidates cache from the answer already in
        // hand: when `complete` is false the enrichment row below is not
        // stored, and without this the next trailer ask would pay the same
        // details call again on its own thread.
        if let Some(v) = &videos {
            self.store_tmdb_candidates(&type_, &id, video_candidates(Some(v)));
        }
        let candidates = self.trailer_candidates_from_videos(rk, videos.as_ref());
        if !candidates.is_empty() {
            row["Extras"] = trailer_extras(rk, &candidates);
            // `row` keeps its Extras for the reply and `learned` keeps a copy for the
            // cache: both live after this call, so this one clone cannot be a move.
            learned.extras = row.get("Extras").cloned();
        }
        // Move (not clone) the videos into the cache row: every reader above borrowed
        // them, and `videos` is dead after this point.
        learned.videos = videos;
        // The vote rides the same completed answer: publish it beside the IMDb/RT entries
        // `preview_row` already put on this row (a no-vote answer emits nothing).
        crate::shim_store::merge_tmdb_rating(row, learned.score);
        if complete {
            self.enrich.insert(&type_, &id, learned);
        }
    }

    /// Cached TMDB-derived trailer candidates for `(type, id)`, if a settled
    /// answer is still inside its TTL (30 min non-empty / 60 s empty, the
    /// [`TrailerCache`](crate::shim_trailer::TrailerCache) split).
    fn cached_tmdb_candidates(&self, type_: &str, id: &str) -> Option<Vec<TrailerCandidate>> {
        let key = (type_.to_string(), id.to_string());
        let g = self
            .trailers.tmdb_candidates
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (at, candidates) = g.get(&key)?;
        let ttl = if candidates.is_empty() {
            Duration::from_secs(60)
        } else {
            Duration::from_secs(30 * 60)
        };
        (at.elapsed() < ttl).then(|| candidates.clone())
    }

    /// Store a settled TMDB-videos answer (see
    /// [`cached_tmdb_candidates`](Self::cached_tmdb_candidates)). Expired
    /// rows go first, then the oldest, one at a time — never a full clear.
    fn store_tmdb_candidates(&self, type_: &str, id: &str, candidates: Vec<TrailerCandidate>) {
        let key = (type_.to_string(), id.to_string());
        let mut g = self
            .trailers.tmdb_candidates
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        g.retain(|_, (at, rows)| {
            at.elapsed()
                < if rows.is_empty() {
                    Duration::from_secs(60)
                } else {
                    Duration::from_secs(30 * 60)
                }
        });
        if !g.contains_key(&key) && g.len() >= 256 {
            if let Some(oldest) = g.iter().min_by_key(|(_, (at, _))| *at).map(|(k, _)| k.clone()) {
                g.remove(&oldest);
            }
        }
        g.insert(key, (now, candidates));
    }

    /// The live TMDB `videos` fallback for one title: `Some(videos)` for a
    /// settled details answer (`videos` is the reply's own block, possibly
    /// `None`), `None` when there is no settled answer to cache — no client,
    /// no resolvable TMDB id, a failed call, or (host tests) no seam
    /// installed. Production is the `DETAIL_APPENDS_ENRICH` details call the
    /// enrichment row would have paid for; tests swap in a counting fake.
    fn fetch_tmdb_videos(
        &self,
        type_: &str,
        id: &str,
        rk: RatingKey,
        series: bool,
    ) -> Option<Option<plx_stremio::addons_tmdb::TmdbVideos>> {
        #[cfg(test)]
        {
            let seam = self
                .trailers
                .trailer_tmdb_fetch
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(seam) = seam {
                return seam(type_, id, rk, series);
            }
            return None;
        }
        #[cfg(not(test))]
        {
            let _ = (type_, id);
            let client = TmdbClient::from_env()?;
            let tmdb_id = self
                .enrich
                .get(type_, id)
                .map(|enrich| enrich.tmdb_id)
                .or_else(|| self.meta(type_, id).and_then(|m| m.moviedb_id))
                .or_else(|| rk.synthetic_show_tmdb_id())
                .or_else(|| rk.synthetic_tmdb_id())
                .or_else(|| tmdb_id(id, series))?;
            if series {
                client
                    .tv_details_with(tmdb_id, DETAIL_APPENDS_ENRICH)
                    .ok()
                    .map(|d| d.videos)
            } else {
                client
                    .movie_details_with(tmdb_id, DETAIL_APPENDS_ENRICH)
                    .ok()
                    .map(|d| d.videos)
            }
        }
    }

    /// Every trailer this title could answer with, most-preferred first.
    ///
    /// Deduped by YouTube id, so the same video listed by both sources appears once. Within
    /// TMDB's own list, trailers come before teasers.
    ///
    /// Which source leads depends on the caller. A detail open (`with_alternates` false) seeds the
    /// list with the ids the addon's meta names — those are the ones the page already promised —
    /// and lets TMDB's set widen it behind them. The shelf/play-time call (`with_alternates` true)
    /// asks TMDB first and appends the meta ids, which is the order a shelf is browsed in.
    ///
    /// Either way the TMDB half is a cache read: the enrichment appends `videos` for every title,
    /// so the details call it would need has already been paid for by the page open. The live
    /// fallback below is only for a title whose meta names no trailer and has no enrichment row.
    fn trailer_candidates(&self, rk: RatingKey, with_alternates: bool) -> Vec<TrailerCandidate> {
        let real_ident = self.keys.ident(rk);
        let Some(Ident::Title { type_, id }) =
            real_ident.clone().or_else(|| synthetic_ident(rk))
        else {
            plx_base::eventlog::log(&format!("trailer: youtube id miss rk={rk} no title"));
            return Vec::new();
        };
        let series = is_series(&type_);
        let mut out = Vec::new();
        let mut meta_loaded = false;
        // Cheap pass first: the ids the title's cached meta already names.
        if !with_alternates {
            out = self.meta_candidates(&type_, &id);
            meta_loaded = true;
        }
        // The enrichment now appends `videos` for EVERY title, so its answer is merged in even
        // when the meta named a trailer of its own: the addon's ids stay in front, TMDB's set
        // widens the shelf behind them. What is still gated on the meta naming NOTHING is the
        // live network fallback below — a title whose shelf already has an id must not pay a
        // second details call here, and a synthetic key has no meta worth a live `tmdb:` miss.
        let meta_named = if with_alternates {
            real_ident.is_some() && !self.meta_candidates(&type_, &id).is_empty()
        } else {
            !out.is_empty()
        };
        // TMDB `videos` for movies AND shows. A show's Cinemeta meta often names
        // no trailer at all, and a synthetic related-show key has no meta worth
        // a live miss (its `tmdb:` id is TMDB's own) — this is the source that
        // gives those a shelf. Host tests never reach YouTube/TMDB here; the
        // in-hand `trailer_candidates_from_videos` is what they exercise.
        {
            // the enrichment row already holds the TMDB `videos` answer that
            // `enrich_row` fetched and paid for. Use it before any network call — the shelf and the
            // play-time picker both ask for trailer ids on every detail open, and re-fetching the
            // whole details object twice was the main cost of a warm open. This read is local, so
            // unlike the network fallback it runs under test too.
            // Borrow the cached videos out of the shared `Arc<Enrichment>` instead of
            // cloning the whole TMDB videos answer per trailer ask.
            let cached_enrich = self.enrich.get(&type_, &id);
            // The TMDB-derived candidates, from (in order) the enrichment
            // row, the dedicated candidates cache, or one live fetch whose
            // settled answer is stored in that cache — so the shelf build,
            // the prefetch emptiness check, the warm thread and the decision
            // read do not each pay a full details call for the same title.
            // A cache read runs even when the meta named a trailer (the
            // enrichment read always did); only the live fetch stays gated.
            let from_tmdb = if let Some(videos) = cached_enrich.as_deref().and_then(|e| e.videos.as_ref()) {
                Some(video_candidates(Some(videos)))
            } else if let Some(cached) = self.cached_tmdb_candidates(&type_, &id) {
                Some(cached)
            } else if meta_named {
                None
            } else {
                self.fetch_tmdb_videos(&type_, &id, rk, series).map(|videos| {
                    let candidates = video_candidates(videos.as_ref());
                    self.store_tmdb_candidates(&type_, &id, candidates.clone());
                    candidates
                })
            };
            if let Some(mut from_tmdb) = from_tmdb {
                if !from_tmdb.is_empty() {
                    plx_base::eventlog::log(&format!(
                        "trailer: youtube ids from tmdb videos rk={rk} ({})",
                        from_tmdb.len()
                    ));
                    for candidate in from_tmdb.drain(..) {
                        push_candidate(&mut out, candidate.youtube_id, &candidate.title);
                    }
                }
            }
        }
        // Meta: always for a real key (Cinemeta can list a trailer TMDB does
        // not); for a synthetic key only when TMDB named none, so a related
        // show does not pay a live `tmdb:` meta miss on every Part request.
        if !meta_loaded && (real_ident.is_some() || out.is_empty()) {
            for candidate in self.meta_candidates(&type_, &id) {
                push_candidate(&mut out, candidate.youtube_id, &candidate.title);
            }
            if !out.is_empty() {
                plx_base::eventlog::log(&format!("trailer: youtube id from meta rk={rk}"));
            }
        }
        // Cinemeta IMDb fallback: `tmdb:` metas often carry no trailer while
        // the same title under its `tt…` id does.
        if out.is_empty() {
            if let Some(m) = self.meta(&type_, &id) {
                if let Some(imdb) = m
                    .imdb_id
                    .as_deref()
                    .filter(|s| s.starts_with("tt") && *s != id)
                {
                    plx_base::eventlog::log(&format!(
                        "trailer: youtube id imdb fallback rk={rk}"
                    ));
                    if let Some(imdb_meta) = self.meta(&type_, imdb) {
                        for yid in imdb_meta
                            .trailer_streams
                            .iter()
                            .chain(&imdb_meta.trailers)
                            .filter_map(youtube_id)
                        {
                            push_candidate(&mut out, yid, "Official Trailer");
                        }
                    }
                }
            }
        }
        if out.is_empty() {
            plx_base::eventlog::log(&format!(
                "trailer: youtube id miss rk={rk} type={type_} id={id}"
            ));
        }
        out
    }

    /// The ids one meta row names, with their labels.
    fn meta_candidates(&self, type_: &str, id: &str) -> Vec<TrailerCandidate> {
        let mut out = Vec::new();
        if let Some(meta) = self.meta(type_, id) {
            for value in meta.trailer_streams.iter().chain(&meta.trailers) {
                let Some(yid) = youtube_id(value) else { continue; };
                let label = value
                    .get("name")
                    .or_else(|| value.get("title"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                push_candidate(&mut out, yid, label);
            }
        }
        out
    }

    /// The same candidates, built from a `details.videos` answer already in
    /// hand plus the title's Cinemeta meta. No TMDB round trip: the row builder
    /// that has just parsed the details must not ask TMDB the same question
    /// again (and a host test must stay offline).
    fn trailer_candidates_from_videos(
        &self,
        rk: RatingKey,
        videos: Option<&plx_stremio::addons_tmdb::TmdbVideos>,
    ) -> Vec<TrailerCandidate> {
        let mut out = video_candidates(videos);
        // A synthetic key is never in `metas`, so its `meta()` is a live addon
        // miss. TMDB already named the trailers; do not pay that hop too.
        if !out.is_empty() && self.keys.ident(rk).is_none() {
            return out;
        }
        let Some(Ident::Title { type_, id }) = self.keys.ident(rk).or_else(|| synthetic_ident(rk))
        else {
            return out;
        };
        if let Some(meta) = self.meta(&type_, &id) {
            for value in meta.trailer_streams.iter().chain(&meta.trailers) {
                let Some(yid) = youtube_id(value) else { continue; };
                let label = value
                    .get("name")
                    .or_else(|| value.get("title"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                push_candidate(&mut out, yid, label);
            }
        }
        out
    }

    /// The candidates the shelf may show: YouTube's anonymous age gate
    /// (`LOGIN_REQUIRED`) is permanent for an id, so a blocked one is dropped
    /// rather than offered as a tile that fails on OK.
    fn playable_candidates(&self, parent: RatingKey) -> Vec<TrailerCandidate> {
        self.trailer_candidates(parent, true)
            .into_iter()
            .filter(|candidate| !self.trailers.resolver.blocked(&candidate.youtube_id))
            .take(MAX_TRAILERS)
            .collect()
    }

    /// The beside-state deps the trailer publish path on `TrailerState`
    /// needs from this shim: its probe cache and its worker count.
    fn trailer_deps(&self) -> crate::shim_trailer::TrailerDeps<'_> {
        crate::shim_trailer::TrailerDeps {
            probes: &self.probes,
            workers: &self.workers,
        }
    }

    /// Install the byte-offset reach used to gate DASH on its whole file (boot does this).
    pub fn set_trailer_reacher(&self, r: crate::shim_probe::Reacher) {
        self.trailers.set_reacher(r);
    }

    /// Start resolving the first trailer in the background as soon as the
    /// detail shelf is served. The screen commits its fetch at `COMMIT_S` (0.3 s), and
    /// the resolve is the slow half (Node spawn, visitor fetch, player call,
    /// tail checks); doing it here means the player's first Part request finds
    /// the MPD already in `trailer_dash` instead of waiting for it.
    ///
    /// Only the autoplay tile is warmed — though it may resolve several
    /// candidates to find the tallest (see `trailer_row`) — and the rest
    /// resolve on the click that asks for them (`trailer_row_at`). A no-op
    /// under test so call counts stay
    /// deterministic, and a cheap check of the published maps keeps a cached
    /// page from spawning a thread per open.
    fn prefetch_trailer(self: &Arc<Self>, parent: RatingKey, candidates: &[TrailerCandidate]) {
        #[cfg(test)]
        {
            let _ = parent;
            self.trailers.trailer_prefetch_lens
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(candidates.len());
            return;
        }
        #[cfg(not(test))]
        {
            // The shelf build already paid for this list on the same
            // request; re-asking here was a second full candidate pass
            // (and, before the TMDB-candidates cache, a second live fetch).
            if candidates.is_empty() {
                return;
            }
            let dash_pid = trailer_rk_at(parent, 0).0 * 1000 + 998;
            let muxed_pid = trailer_rk_at(parent, 0).0 * 1000 + 999;
            let already = self
                .trailers.dash
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(&dash_pid)
                || self
                    .trailers.parts
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .contains_key(&muxed_pid);
            if already {
                return;
            }
            {
                let mut warm = self.trailers.warm.lock().unwrap_or_else(|e| e.into_inner());
                if !warm.insert(parent) {
                    return;
                }
                if warm.len() > 64 {
                    warm.clear();
                    warm.insert(parent);
                }
            }
            let me = Arc::clone(self);
            let spawned = std::thread::Builder::new()
                .name("trailer-warm".into())
                .spawn(move || {
                    let _guard = me.worker_guard();
                    let _ = me.trailer_row_at(parent, 0);
                    me.trailers.warm
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&parent);
                });
            if spawned.is_err() {
                self.trailers.warm
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&parent);
            }
        }
    }

    /// Shim wrapper delegating to `TrailerState::tracks_reachable` (see
    /// there for the full gate contract).
    #[allow(dead_code)] // kept as the Shim-surface name; the publish path calls the impl directly
    fn trailer_tracks_reachable(&self, video: &str, audio: &str) -> bool {
        self.trailers
            .tracks_reachable(&self.trailer_deps(), video, audio)
    }

    /// Shim wrapper delegating to `TrailerState::tracks_reachable_with`
    /// (see there); kept for the explicit-deadline seam the tests drive.
    #[cfg_attr(not(test), allow(dead_code))]
    fn trailer_tracks_reachable_with(&self, video: &str, audio: &str, deadline: Duration) -> bool {
        self.trailers
            .tracks_reachable_with(&self.trailer_deps(), video, audio, deadline)
    }

    /// Shim wrapper delegating to `TrailerState::published_row` (see there).
    fn published_trailer_row(&self, parent: RatingKey, index: usize) -> Option<Value> {
        self.trailers.published_row(parent, index)
    }

    /// Shim wrapper delegating to `TrailerState::best_row` with this
    /// shim's playable candidates (see there for the scan contract).
    fn trailer_row(&self, parent: RatingKey) -> Option<Value> {
        let candidates = self.playable_candidates(parent);
        self.trailers
            .best_row(&self.trailer_deps(), parent, &candidates)
    }

    /// Shim wrapper delegating to `TrailerState::row_at` with this shim's
    /// playable candidates (see there).
    fn trailer_row_at(&self, parent: RatingKey, index: usize) -> Option<Value> {
        let candidates = self.playable_candidates(parent);
        self.trailers
            .row_at(&self.trailer_deps(), parent, index, &candidates)
    }

    /// Shim wrapper delegating to `TrailerState::publish_trailer` (see there).
    #[allow(dead_code)] // kept as the Shim-surface name; best_row/row_at call the impl directly
    fn publish_trailer(
        &self,
        parent: RatingKey,
        index: usize,
        resolved: crate::shim_trailer::TrailerResolved,
        candidate: &TrailerCandidate,
    ) -> Option<Value> {
        self.trailers.publish_trailer(
            &self.trailer_deps(),
            parent,
            index,
            resolved,
            candidate,
        )
    }

    /// Every trailer's shelf row, built **without** a YouTube resolve.
    ///
    /// `/extras` is on the detail page's critical path, and resolving there
    /// spawned a Node child for every title touched: measured as a 3–5 s detail
    /// open against a 1 s baseline, serialized by the decipher gate. Each clip's
    /// DASH Part key is deterministic, so the shelf advertises all of them
    /// immediately and the player resolves the one it asked for.
    #[cfg(test)]
    fn trailer_shelf_rows(&self, parent: RatingKey) -> Vec<Value> {
        self.trailer_shelf_rows_counted(parent).0
    }

    /// Shelf rows plus the candidate list they were built from, so the
    /// `/extras` caller can hand that list to
    /// [`prefetch_trailer`](Self::prefetch_trailer) instead of asking
    /// `playable_candidates` a second time on the same request.
    fn trailer_shelf_rows_counted(&self, parent: RatingKey) -> (Vec<Value>, Vec<TrailerCandidate>) {
        let candidates = self.playable_candidates(parent);
        let rows = candidates
            .iter()
            .enumerate()
            .map(|(index, candidate)| self.trailers.shelf_row_at(parent, index, candidate))
            .collect();
        (rows, candidates)
    }

    /// `GET /library/metadata/{rk}/extras` (the shelf: every trailer, no
    /// resolve) and `GET /library/metadata/{rk}/trailer` (the single resolved
    /// clip row the bridge reads).
    fn trailer_single_response(
        &self,
        rk: &str,
        shelf: bool,
    ) -> (Response, Option<Vec<TrailerCandidate>>) {
        let Ok(parent) = rk.parse::<RatingKey>() else {
            return (Response::json(&container(json!({"Metadata": []}))), None);
        };
        let (rows, candidates) = if shelf {
            let (rows, candidates) = self.trailer_shelf_rows_counted(parent);
            (rows, Some(candidates))
        } else {
            (self.trailer_row(parent).into_iter().collect(), None)
        };
        (Response::json(&container(json!({"Metadata": rows}))), candidates)
    }

    fn related_hub(&self, rk: RatingKey) -> Response {
        // A synthetic key or a title ident decides the kind; anything else has no hub.
        let series = rk.synthetic_show_tmdb_id().is_some()
            || matches!(
                self.keys.ident(rk),
                Some(Ident::Title { type_, .. }) if is_series(&type_)
            );
        if !series
            && rk.synthetic_tmdb_id().is_none()
            && !matches!(
                self.keys.ident(rk),
                Some(Ident::Title { type_, .. }) if type_ == "movie"
            )
        {
            return Response::json(&container(
                json!({"Hub": [related_hub_json("movie", Vec::new())]}),
            ));
        }
        let kind = if series { "show" } else { "movie" };
        let empty_hub = || related_hub_json(kind, Vec::new());
        // A title this shim enriched before answers its shelf from the persisted enrichment — no
        // TMDB call, and no key needed. The rows are still rebuilt through the normal builders,
        // because building one is what registers the fallback key a click on that card needs.
        if let Some(Ident::Title { type_, id }) = self.keys.ident(rk) {
            if let Some(cached) = self.enrich.get(&type_, &id) {
                if let Some(source) = &cached.related {
                    let (kind, rows): (&str, Vec<Value>) = match source {
                        RelatedSource::Movies(movies) => (
                            "movie",
                            movies
                                .iter()
                                .filter(|movie| {
                                    movie.id > 0
                                        && movie.id
                                            <= i64::MAX as u64 - TMDB_FALLBACK_KEY_BASE.0 as u64
                                })
                                .take(10)
                                .map(|movie| self.tmdb_recommendation_row(movie))
                                .collect(),
                        ),
                        RelatedSource::Shows(shows) => (
                            "show",
                            shows
                                .iter()
                                .filter(|show| {
                                    show.id > 0
                                        && show.id <= i64::MAX as u64 - TMDB_SHOW_KEY_BASE.0 as u64
                                })
                                .take(10)
                                .map(|show| self.tmdb_show_recommendation_row(show))
                                .collect(),
                        ),
                    };
                    let mut hubs = vec![related_hub_json(kind, rows)];
                    // The franchise shelf. Its films are attached by the fresh path below (and
                    // reattached here when an older entry only kept the reference), so the next
                    // open builds it from disk too.
                    if let Some(parts) = cached.collection.as_ref() {
                        self.remember_collection(parts);
                        hubs.extend(self.collection_hub_json(parts, cached.tmdb_id, &parts.name));
                    } else if let Some(collection) = &cached.collection_ref {
                        if let Some(parts) = self.tmdb_collection(collection.id) {
                            self.remember_collection(&parts);
                            hubs.extend(self.collection_hub_json(
                                &parts,
                                cached.tmdb_id,
                                &collection.name,
                            ));
                            self.enrich.remember_collection(&type_, &id, &parts);
                        }
                    }
                    return Response::json(&container(json!({"Hub": hubs})));
                }
            }
        }
        let Some(client) = TmdbClient::from_env() else {
            return Response::json_status(
                503,
                &container(json!({
                    "Hub": [empty_hub()], "error": "TMDB_API_KEY is not configured"
                })),
            );
        };
        let tmdb_id = match if series {
            self.related_show_tmdb_id(rk, &client)
        } else {
            self.related_tmdb_id(rk, &client)
        } {
            Ok(Some(id)) => id,
            Ok(None) => {
                return Response::json(&container(json!({"Hub": [empty_hub()]})));
            }
            Err(error) => {
                return Response::json_status(
                    503,
                    &container(json!({
                        "Hub": [empty_hub()], "error": format!("TMDB ID lookup failed: {error}")
                    })),
                );
            }
        };
        // The same append rule as `enrich_row`, from the same cached meta: identical URLs mean the
        // item read and this shelf share ONE TMDB request, whether or not the enrichment landed
        // first. A synthetic key has no addon meta and asks for the whole enrich set.
        let appends = match self.keys.ident(rk) {
            Some(Ident::Title { type_, id }) => self.enrich_appends(&type_, &id),
            _ => DETAIL_APPENDS_ENRICH.to_string(),
        };
        let (rows, collection_hub): (Vec<Value>, Option<Value>) = if series {
            let details = match client.tv_details_with(tmdb_id, &appends) {
                Ok(details) => details,
                Err(error) => {
                    return Response::json_status(
                        503,
                        &container(json!({
                            "Hub": [empty_hub()], "error": format!("TMDB TV details lookup failed: {error}")
                        })),
                    );
                }
            };
            let rows = details
                .recommendations
                .results
                .iter()
                .filter(|show| {
                    show.id > 0 && show.id <= i64::MAX as u64 - TMDB_SHOW_KEY_BASE.0 as u64
                })
                .take(10)
                .map(|show| self.tmdb_show_recommendation_row(show))
                .collect();
            (rows, None)
        } else {
            let details = match client.movie_details_with(tmdb_id, &appends) {
                Ok(details) => details,
                Err(error) => {
                    return Response::json_status(
                        503,
                        &container(json!({
                            "Hub": [empty_hub()], "error": format!("TMDB movie details lookup failed: {error}")
                        })),
                    );
                }
            };
            let rows = details
                .recommendations
                .results
                .iter()
                .filter(|movie| {
                    movie.id > 0 && movie.id <= i64::MAX as u64 - TMDB_FALLBACK_KEY_BASE.0 as u64
                })
                .take(10)
                .map(|movie| self.tmdb_recommendation_row(movie))
                .collect();
            let hub = self.collection_hub(rk, &details, &client);
            (rows, hub)
        };
        let mut hubs = vec![related_hub_json(kind, rows)];
        hubs.extend(collection_hub);
        Response::json(&container(json!({"Hub": hubs})))
    }

    /// A member film's franchise, in the shape PMS uses for the same shelf: a
    /// `collection.related.*` hub, so the Detail page draws it as the collection shelf under the
    /// collection's own name rather than folding the films into Related. The rows are the OTHER
    /// films — this page's own title is the page — built by the same row builder as a
    /// recommendation, so each one is a clickable, playable key.
    ///
    /// The hub's `key` names the collection by `tagId` (its TMDB id), which is the identity the
    /// app's collection store resolves; the franchise itself is kept in `tmdb_state.collections` so
    /// the heading's page (`/library/sections/{s}/collections` → header → children) answers
    /// without a second TMDB round trip.
    fn collection_hub(
        &self,
        rk: RatingKey,
        details: &TmdbMovieDetails,
        client: &TmdbClient,
    ) -> Option<Value> {
        let collection = details
            .movie
            .belongs_to_collection
            .as_ref()
            .filter(|collection| collection.id > 0)?;
        let parts = client.collection_details(collection.id).ok()?;
        self.remember_collection(&parts);
        // Attach the films to the persisted enrichment, so the next open builds this shelf from
        // disk instead of asking TMDB again.
        if let Some(Ident::Title { type_, id }) = self.keys.ident(rk) {
            self.enrich.remember_collection(&type_, &id, &parts);
        }
        let hub = self.collection_hub_json(&parts, details.movie.id, &collection.name)?;
        Some(hub)
    }

    /// The shelf itself, from the franchise TMDB returned: **PURE**, so the two things that can be
    /// wrong here are host-testable — the page's own film is left out, and the heading is the
    /// franchise's name rather than the one the member row named it by.
    fn collection_hub_json(
        &self,
        parts: &TmdbCollection,
        own_id: u64,
        fallback_title: &str,
    ) -> Option<Value> {
        let rows: Vec<Value> = parts
            .parts
            .iter()
            .filter(|movie| {
                movie.id > 0
                    && movie.id != own_id
                    && movie.id <= i64::MAX as u64 - TMDB_FALLBACK_KEY_BASE.0 as u64
            })
            .map(|movie| self.tmdb_recommendation_row(movie))
            .collect();
        if rows.is_empty() {
            return None;
        }
        let title = if parts.name.trim().is_empty() {
            fallback_title
        } else {
            parts.name.as_str()
        };
        Some(json!({
            "title": title, "type": "movie",
            "hubIdentifier": format!("collection.related.{SECTION_MOVIES}.1"),
            "key": format!("/library/sections/{SECTION_MOVIES}/all?type=1&tagId={}", parts.id),
            "size": rows.len(), "totalSize": parts.parts.len(), "more": false,
            "Metadata": rows,
        }))
    }

    /// Keep a franchise the shim has served, so its own page answers without another TMDB read.
    /// Bounded like every other in-memory cache here; an evicted franchise is simply fetched again.
    fn remember_collection(&self, collection: &TmdbCollection) {
        let mut map = self.tmdb_state
            .collections
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if map.len() >= 256 {
            map.clear();
        }
        map.insert(collection.id, collection.clone());
    }

    /// A franchise by TMDB id: the one a detail page just showed, else one cached TMDB request.
    fn tmdb_collection(&self, id: u64) -> Option<TmdbCollection> {
        if let Some(collection) = self.tmdb_state
            .collections
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&id)
        {
            return Some(collection.clone());
        }
        let collection = TmdbClient::from_env()?.collection_details(id).ok()?;
        self.remember_collection(&collection);
        Some(collection)
    }

    /// A franchise as a PMS collection row — the header the collection page draws, and the row a
    /// member's `tagId` resolves against in the section's collection listing (`index`).
    fn collection_row(&self, collection: &TmdbCollection) -> Value {
        let rk = RatingKey(TMDB_COLLECTION_KEY_BASE.0 + collection.id as i64);
        let poster = tmdb_image(collection.poster_path.as_deref())
            .or_else(|| {
                collection
                    .parts
                    .iter()
                    .find_map(|part| tmdb_image(part.poster_path.as_deref()))
            })
            .unwrap_or_default();
        json!({
            "ratingKey": rk.to_string(), "key": format!("/library/collections/{rk}/children"),
            "guid": format!("nuvio://collection/{}", collection.id),
            "type": "collection", "title": collection.name, "titleSort": collection.name,
            "index": collection.id,
            "librarySectionID": SECTION_MOVIES, "librarySectionTitle": "Movies",
            "librarySectionKey": format!("/library/sections/{SECTION_MOVIES}"),
            "summary": collection.overview.clone().unwrap_or_default(),
            "thumb": poster, "childCount": collection.parts.len(),
            "UltraBlurColors": blur_colors(&poster),
            // TMDB lists a franchise in release order, which is PMS's own default here.
            "collectionSort": 0, "addedAt": 0, "updatedAt": 0,
        })
    }

    /// A franchise's films as collection children, in TMDB's release order and paged like any
    /// other collection listing.
    fn collection_children(&self, collection: &TmdbCollection, start: usize, size: usize) -> Value {
        let rows: Vec<Value> = collection
            .parts
            .iter()
            .filter(|movie| {
                movie.id > 0 && movie.id <= i64::MAX as u64 - TMDB_FALLBACK_KEY_BASE.0 as u64
            })
            .skip(start)
            .take(size)
            .map(|movie| self.tmdb_recommendation_row(movie))
            .collect();
        let mut out = container(json!({"Metadata": rows}));
        out["MediaContainer"]["totalSize"] = json!(collection.parts.len());
        out
    }

    fn related_tmdb_id(
        &self,
        rk: RatingKey,
        client: &TmdbClient,
    ) -> plx_stremio::model::Result<Option<u64>> {
        if let Some(tmdb_id) = rk.synthetic_tmdb_id() {
            return Ok(Some(tmdb_id));
        }
        let Some(Ident::Title { id, .. }) = self
            .keys
            .ident(rk)
            .filter(|ident| matches!(ident, Ident::Title { type_, .. } if type_ == "movie"))
        else {
            return Ok(None);
        };
        let meta = self.meta("movie", &id);
        let imdb_id = meta.as_ref().and_then(|meta| meta.imdb_id.clone());
        let moviedb_id = meta.as_ref().and_then(|meta| meta.moviedb_id);
        // the related shelf follows the same permanent mapping as enrich_row.
        let persistent = crate::shim_tmdb_ids::PersistentIdLookup::new(client, self.store_arc());
        resolve_tmdb_movie_id(&persistent, &id, imdb_id.as_deref(), moviedb_id)
    }

    fn related_show_tmdb_id(
        &self,
        rk: RatingKey,
        client: &TmdbClient,
    ) -> plx_stremio::model::Result<Option<u64>> {
        if let Some(tmdb_id) = rk.synthetic_show_tmdb_id() {
            return Ok(Some(tmdb_id));
        }
        let Some(Ident::Title { id, .. }) = self
            .keys
            .ident(rk)
            .filter(|ident| matches!(ident, Ident::Title { type_, .. } if is_series(type_)))
        else {
            return Ok(None);
        };
        let meta = self.meta("series", &id);
        let imdb_id = meta.as_ref().and_then(|meta| meta.imdb_id.clone());
        let moviedb_id = meta.as_ref().and_then(|meta| meta.moviedb_id);
        // the related shelf follows the same permanent mapping as enrich_row.
        let persistent = crate::shim_tmdb_ids::PersistentIdLookup::new(client, self.store_arc());
        resolve_tmdb_series_id(&persistent, &id, imdb_id.as_deref(), moviedb_id)
    }

    /// One Related / franchise-shelf card, rendered from **TMDB alone**.
    ///
    /// It used to prefer an addon's `meta` for the card's `tmdb:<id>`. That id is served by
    /// whichever addon declares `tmdb:` prefixes — PenguPlay does, Cinemeta declares only `tt` — so
    /// with such an addon installed a cold related shelf became ten sequential addon round trips:
    /// measured on the set at 15–23 s for `GET /library/metadata/{rk}/related`, past the app's own
    /// deadline, so the shelf came back empty and the page waited out a timeout. The TMDB answer the
    /// route already holds is the shelf's own source of truth, and the same rule `person_credit_rows`
    /// already applies for the same reason; a click opens the card's detail, which fetches the full
    /// meta then.
    fn tmdb_recommendation_row(&self, movie: &TmdbMovie) -> Value {
        let fallback_key = RatingKey(TMDB_FALLBACK_KEY_BASE.0 + movie.id as i64);
        self.insert_tmdb_fallback(fallback_key, movie.clone());
        self.tmdb_fallback_row(movie, fallback_key)
    }

    fn tmdb_fallback_row(&self, movie: &TmdbMovie, fallback_key: RatingKey) -> Value {
        let poster = movie.poster_path.as_deref().and_then(|path| {
            path.starts_with('/')
                .then(|| format!("{}/w300{path}", tmdb_image_base()))
        });
        let preview = MetaPreview {
            id: format!("tmdb:{}", movie.id),
            type_: "movie".into(),
            name: movie.title.clone(),
            poster: poster.clone(),
            background: movie
                .backdrop_path
                .as_deref()
                .map(|path| format!("{}/w300{path}", tmdb_image_base())),
            description: movie.overview.clone(),
            release_info: movie.release_date.clone(),
            ..MetaPreview::default()
        };
        let mut row = self.preview_row_card(&preview, false);
        row["ratingKey"] = json!(fallback_key.to_string());
        row["key"] = json!(format!("/library/metadata/{fallback_key}"));
        if let Some(poster) = poster {
            row["thumb"] = json!(poster);
        }
        row
    }

    fn tmdb_fallback_movie(&self, rk: RatingKey) -> Option<TmdbMovie> {
        let mut fallbacks = self.tmdb_state.tmdb_fallbacks.lock().unwrap_or_else(|e| e.into_inner());
        let movie = fallbacks.get(&rk).map(|(_, movie)| movie.clone())?;
        // A hit is a detail/part read of this very title: refresh its sequence so the
        // bounded map evicts stale shelves before the one being opened.
        let seq = self.next_map_seq();
        fallbacks.insert(rk, (seq, movie.clone()));
        Some(movie)
    }

    /// The row of a synthetic related key that the in-memory fallback map no longer holds (a
    /// restart, or a key reached from Continue Watching). One cached TMDB request, as the route
    /// itself makes; `None` when TMDB is unconfigured or the title is gone.
    ///
    /// Memoized per ratingKey (see `synthetic_rows`): `/photo` asks for one art field
    /// of this row repeatedly, and rebuilding it re-parsed the whole details answer
    /// each time even though the TMDB response cache already held the bytes.
    fn tmdb_synthetic_row(&self, rk: RatingKey) -> Option<Value> {
        {
            let rows = self.tmdb_state.synthetic_rows.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((at, row)) = rows.get(&rk) {
                if at.elapsed() < SYNTHETIC_ROW_TTL {
                    return Some(row.clone());
                }
            }
        }
        let row = self.build_tmdb_synthetic_row(rk)?;
        let mut rows = self.tmdb_state.synthetic_rows.lock().unwrap_or_else(|e| e.into_inner());
        if rows.len() >= SYNTHETIC_ROW_MAX {
            rows.retain(|_, (at, _)| at.elapsed() < SYNTHETIC_ROW_TTL);
            if rows.len() >= SYNTHETIC_ROW_MAX {
                rows.clear();
            }
        }
        rows.insert(rk, (Instant::now(), row.clone()));
        Some(row)
    }

    fn build_tmdb_synthetic_row(&self, rk: RatingKey) -> Option<Value> {
        #[cfg(test)]
        if let Some((calls, row)) = self.tmdb_state
            .synthetic_tmdb_seam
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            return Some(row);
        }
        let client = TmdbClient::from_env()?;
        if let Some(tmdb_id) = rk.synthetic_show_tmdb_id() {
            let details = client.tv_details(tmdb_id).ok()?;
            return Some(self.tmdb_show_details_row(&details, rk));
        }
        let details = client.movie_details(rk.synthetic_tmdb_id()?).ok()?;
        Some(self.tmdb_details_row(&details, rk))
    }

    /// Auto-fetch addon streams for a synthetic movie when its detail page opens.
    ///
    /// The synthetic movie branch in the metadata route used to return a bare TMDB row:
    /// no `Media`, no stream slot, no addon fetch. Streams only started when the viewer
    /// opened the Streams picker (`/nuvio/streams`, which does `synthetic_ident` + `ranked`
    /// + `slot`). Clicking a Related movie therefore paid a cold addon fetch at picker time,
    /// unlike a real library item whose detail read goes through `item_probed` and spawns
    /// the slot in the background while the page paints.
    ///
    /// This routes a synthetic movie through the same slot the picker uses, so the fetch
    /// starts on detail open and the picker finds it in the `StreamSlot` (dedup + `STREAM_TTL`
    /// already apply — a second call returns the live slot, never a second worker). Only
    /// movies: a series has no stream id until an episode is chosen (`stream_target` is
    /// `None` for series), and collections/persons have no ident at all, so those branches
    /// never reach here. The row itself is unchanged — streams are not embedded; `/nuvio/streams`
    /// and `item_probed` read the same slot afterwards.
    fn warm_synthetic_streams(&self, rk: RatingKey) {
        if rk.synthetic_tmdb_id().is_none() {
            return;
        }
        let Some(ident) = synthetic_ident(rk) else { return; };
        // `slot()` spawns the background addon workers and caches the `StreamSlot`;
        // `ranked` with zero wait is avoided — no blocking here, just start the fetch.
        let _ = self.slot(rk, &ident);
    }

    /// [`Self::tmdb_recommendation_row`] for a show card: TMDB alone, never an addon `meta` lookup.
    fn tmdb_show_recommendation_row(&self, show: &TmdbShow) -> Value {
        self.tmdb_show_fallback_row(show, RatingKey(TMDB_SHOW_KEY_BASE.0 + show.id as i64))
    }

    fn tmdb_show_fallback_row(&self, show: &TmdbShow, fallback_key: RatingKey) -> Value {
        let preview = MetaPreview {
            id: format!("tmdb:{}", show.id),
            type_: "series".into(),
            name: show.name.clone(),
            poster: tmdb_image(show.poster_path.as_deref()),
            background: tmdb_image(show.backdrop_path.as_deref()),
            description: show.overview.clone(),
            release_info: show.first_air_date.clone(),
            ..MetaPreview::default()
        };
        let mut row = self.preview_row_card(&preview, false);
        row["ratingKey"] = json!(fallback_key.to_string());
        row["key"] = json!(format!("/library/metadata/{fallback_key}"));
        if let Some(poster) = preview.poster {
            row["thumb"] = json!(poster);
        }
        row
    }

    fn tmdb_show_details_row(&self, details: &TmdbShowDetails, rk: RatingKey) -> Value {
        let show = &details.show;
        let preview = MetaPreview {
            id: format!("tmdb:{}", show.id),
            type_: "series".into(),
            name: show.name.clone(),
            poster: tmdb_image(show.poster_path.as_deref()),
            background: tmdb_image(show.backdrop_path.as_deref()),
            description: show.overview.clone(),
            release_info: show.first_air_date.clone(),
            genres: show.genres.iter().map(|genre| genre.name.clone()).collect(),
            ..MetaPreview::default()
        };
        let mut row = self.preview_row_card(&preview, false);
        row["ratingKey"] = json!(rk.to_string());
        row["key"] = json!(format!("/library/metadata/{rk}"));
        set_roles(&mut row, &details.credits.cast);
        row["Genre"] = tags(&preview.genres, false);
        row["duration"] = json!(DEFAULT_EPISODE_MS);
        if let Some(date) = date_of(show.first_air_date.as_deref()) {
            row["originallyAvailableAt"] = json!(date);
        }
        if let Some(backdrop) = preview.background {
            row["art"] = json!(backdrop);
        }
        if let Some(logo) = tmdb_logo(details.images.as_ref()) {
            row["clearLogo"] = json!(logo);
        }
        // A synthetic row has no addon meta behind it, so TMDB's own vote is its audience score.
        crate::shim_store::merge_tmdb_rating(&mut row, show.vote_average);
        // Synthetic keys never reach `enrich_row` (no `Ident`), so their
        // trailer `Extras` come from the details just parsed — TMDB `videos`
        // is the only source a related show has.
        let candidates = self.trailer_candidates_from_videos(rk, details.videos.as_ref());
        if !candidates.is_empty() {
            row["Extras"] = trailer_extras(rk, &candidates);
        }
        row
    }

    fn tmdb_details_row(&self, details: &TmdbMovieDetails, rk: RatingKey) -> Value {
        let movie = &details.movie;
        let image_url = |path: Option<&str>| {
            path.filter(|path| path.starts_with('/'))
                .map(|path| format!("{}/w300{path}", tmdb_image_base()))
        };
        let preview = MetaPreview {
            id: format!("tmdb:{}", movie.id),
            type_: "movie".into(),
            name: movie.title.clone(),
            poster: image_url(movie.poster_path.as_deref()),
            background: image_url(movie.backdrop_path.as_deref()),
            description: movie.overview.clone(),
            release_info: movie.release_date.clone(),
            genres: details
                .movie
                .genres
                .iter()
                .map(|genre| genre.name.clone())
                .collect(),
            ..MetaPreview::default()
        };
        let mut row = self.preview_row_card(&preview, false);
        row["ratingKey"] = json!(rk.to_string());
        row["key"] = json!(format!("/library/metadata/{rk}"));
        row["Role"] = Value::Array(
            details
                .credits
                .cast
                .iter()
                .filter_map(tmdb_role)
                .take(10)
                .collect(),
        );
        row["Genre"] = tags(&preview.genres, false);
        row["duration"] = json!(movie
            .runtime
            .filter(|minutes| *minutes > 0)
            .map(|minutes| i64::from(minutes) * 60_000)
            .unwrap_or(DEFAULT_MOVIE_MS));
        if let Some(date) = date_of(movie.release_date.as_deref()) {
            row["originallyAvailableAt"] = json!(date);
        }
        if let Some(backdrop) = preview.background {
            row["art"] = json!(backdrop);
        }
        if let Some(logo) = tmdb_logo(details.images.as_ref()) {
            row["clearLogo"] = json!(logo);
        }
        // A synthetic row has no addon meta behind it, so TMDB's own vote is its audience score.
        crate::shim_store::merge_tmdb_rating(&mut row, movie.vote_average);
        let candidates = self.trailer_candidates_from_videos(rk, details.videos.as_ref());
        if !candidates.is_empty() {
            row["Extras"] = trailer_extras(rk, &candidates);
        }
        row
    }

    fn episode_key(&self, series: &str, video: &str) -> RatingKey {
        self.keys.key_of(&Ident::Episode {
            series: series.into(),
            video: video.into(),
        })
    }

    /// `/library/people/{guid}` — the person page's header (name, biography, life facts, roles).
    ///
    /// `guid` is the synthetic [`person_guid`] a cast row carried as `tagKey`. Anything else is an
    /// EMPTY container, the same answer a real Discover provider gives for a person it has never
    /// heard of: the page settles on portrait + name rather than retrying forever.
    fn person_profile_page(&self, guid: &str) -> Response {
        let Some(person_id) = person_id_of_guid(guid) else {
            return Response::json(&container(json!({"Metadata": []})));
        };
        let Some(client) = TmdbClient::from_env() else {
            return Response::json_status(
                503,
                &container(json!({"Metadata": [], "error": "TMDB_API_KEY is not configured"})),
            );
        };
        let details = match client.person_details(person_id) {
            Ok(details) => details,
            Err(error) => {
                return Response::json_status(
                    503,
                    &container(json!({
                        "Metadata": [],
                        "error": format!("TMDB person lookup failed: {error}")
                    })),
                )
            }
        };
        // The roles line and the filmography tabs are department COUNTS. They are derived from the
        // same combined-credits answer the `/credits` route reads, and TMDB's response cache makes
        // the second request free; a failure here still leaves a page worth drawing.
        let credits = client.person_career(person_id).unwrap_or_default();
        Response::json(&container(json!({
            "Metadata": [self.person_profile_row(&details, &credits.cast, &credits.crew)]
        })))
    }

    /// `/library/people/{guid}/credits` — the person page's filmography, one `CreditGroup` per
    /// department. Cast leads, then the crew departments by size; each group's rows carry the
    /// character (cast) or the job (crew) and the `tmdb:<id>` identity the library join speaks.
    fn person_career_page(&self, guid: &str) -> Response {
        let Some(person_id) = person_id_of_guid(guid) else {
            return Response::json(&container(json!({"CreditGroup": []})));
        };
        let Some(client) = TmdbClient::from_env() else {
            return Response::json_status(
                503,
                &container(json!({"error": "TMDB_API_KEY is not configured"})),
            );
        };
        match client.person_career(person_id) {
            Ok(credits) => Response::json(&container(json!({
                "CreditGroup": self.person_credit_groups(&credits.cast, &credits.crew)
            }))),
            Err(error) => Response::json_status(
                503,
                &container(json!({"error": format!("TMDB person credits lookup failed: {error}")})),
            ),
        }
    }

    /// The header record of [`Self::person_profile_page`], from TMDB's person record and the
    /// department counts of the same career answer.
    fn person_profile_row(
        &self,
        details: &TmdbPerson,
        cast: &[TmdbCredit],
        crew: &[TmdbCredit],
    ) -> Value {
        let mut departments: Vec<(usize, String, String)> = Vec::new();
        let acted = cast
            .iter()
            .filter(|credit| person_credit_item(credit, &credit.character).is_some())
            .count();
        if acted > 0 {
            departments.push((acted, "actor".to_string(), "Actor".to_string()));
        }
        let mut crew_departments: HashMap<String, (usize, String, String)> = HashMap::new();
        for credit in crew {
            let Some((kind, title)) = person_department_group(&credit.department) else {
                continue;
            };
            // The catch-all bucket is a tab, never a role: a header reading "Actor · Producer ·
            // Other" says less than the two departments the viewer came to know them by.
            if kind == "other" || person_credit_item(credit, &credit.job).is_none() {
                continue;
            }
            let entry = crew_departments
                .entry(kind.clone())
                .or_insert((0, kind, title));
            entry.0 += 1;
        }
        departments.extend(crew_departments.into_values());
        // Most credits first, exactly the order the provider's own roles line uses.
        departments.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let credit_types: Vec<Value> = departments
            .into_iter()
            .map(|(_, kind, title)| json!({"type": kind, "title": title}))
            .collect();
        json!({
            "title": details.name,
            "summary": details.biography,
            "bornAt": details.birthday.clone().unwrap_or_default(),
            "diedAt": details.deathday.clone().unwrap_or_default(),
            "birthPlace": details.place_of_birth.clone().unwrap_or_default(),
            "knownFor": details.known_for_department.clone().unwrap_or_default(),
            "thumb": tmdb_image(details.profile_path.as_deref()).unwrap_or_default(),
            "CreditType": credit_types,
        })
    }

    /// [`Self::person_career_page`]'s `CreditGroup[]`, without a request: the mapping, the group
    /// order and each row's identity, host-testable without TMDB.
    fn person_credit_groups(&self, cast: &[TmdbCredit], crew: &[TmdbCredit]) -> Vec<Value> {
        let mut groups: Vec<Value> = Vec::new();
        let acted: Vec<Value> = cast
            .iter()
            .filter_map(|credit| person_credit_item(credit, &credit.character))
            .collect();
        if !acted.is_empty() {
            groups.push(person_credit_group("actor", "Actor", acted));
        }
        let mut by_department: Vec<(String, String, Vec<Value>)> = Vec::new();
        for credit in crew {
            let Some((kind, title)) = person_department_group(&credit.department) else {
                continue;
            };
            let Some(row) = person_credit_item(credit, &credit.job) else {
                continue;
            };
            match by_department
                .iter_mut()
                .find(|(known, _, _)| *known == kind)
            {
                Some((_, _, rows)) => rows.push(row),
                None => by_department.push((kind, title, vec![row])),
            }
        }
        // Most credits first, then the department's own name, so the tab strip is stable.
        by_department.sort_by(|a, b| b.2.len().cmp(&a.2.len()).then_with(|| a.1.cmp(&b.1)));
        for (kind, title, rows) in by_department {
            groups.push(person_credit_group(&kind, &title, rows));
        }
        groups
    }

    /// The filmography of a Cast & Crew headshot, as the rows `/library/people/{person key}/media`
    /// answers with — the route the app's person page reads its two shelves from.
    ///
    /// `combined_credits` merges films and shows into ONE array and states the kind per row
    /// (`media_type`), so each row is built by the builder for its own kind — the same rule
    /// `split_by_type` applies to a real server's listing. Pure, so the mapping, the person key and
    /// the order are host-testable without TMDB (the route does the request).
    ///
    /// Both builders render from TMDB alone, deliberately: the credits are already in hand, where
    /// `tmdb_recommendation_row`'s addon `meta()` would cost one HTTP request per credit (a
    /// prolific actor has 60).
    fn person_credit_rows(&self, person_id: u64, credits: &[TmdbCredit]) -> Vec<Value> {
        let key = RatingKey(TMDB_PERSON_KEY_BASE.0 + person_id as i64);
        let mut rows: Vec<(i64, Value)> = credits
            .iter()
            .filter(|credit|{ credit.id > 0 && credit.id < (i64::MAX - TMDB_PERSON_KEY_BASE.0) as u64})
            .filter_map(|credit| {
                let (year, mut row) = match credit.media_type.as_str() {
                    "movie" => (
                        year_of(credit.release_date.as_deref()).unwrap_or(0),
                        self.tmdb_fallback_row(
                            &credit.movie(),
                            RatingKey(TMDB_FALLBACK_KEY_BASE.0 + credit.id as i64),
                        ),
                    ),
                    "tv" => (
                        year_of(credit.first_air_date.as_deref()).unwrap_or(0),
                        self.tmdb_show_fallback_row(
                            &credit.show(),
                            RatingKey(TMDB_SHOW_KEY_BASE.0 + credit.id as i64),
                        ),
                    ),
                    // Neither a film nor a show. The page has exactly two shelves, and filing an
                    // unknown kind under either would be a guess.
                    _ => return None,
                };
                // What they played IN THIS CREDIT — a fact about the credit, not about the title.
                // The person page captions each tile from `Role[]` (`person::roles_from`, which
                // joins on this same key), and a credit with no character just leaves it blank.
                if !credit.character.trim().is_empty() {
                    row["Role"] = json!([{"id": key.0, "tag": "", "role": credit.character}]);
                }
                Some((year, row))
            })
            .collect();
        // Newest first, undated last — `person::filmography` orders its own list the same way.
        rows.sort_by_key(|(year, _)| -year);
        let rows: Vec<Value> = rows.into_iter().map(|(_, row)| row).collect();
        // The page's next request is a batched `/library/metadata/{csv}` for the captions, whose
        // keys are exactly these rows'. Holding them keeps that request free — the whole list is
        // replaced rather than merged, because the same film has a different part per person.
        *self.handoff_state.credit_rows.lock().unwrap_or_else(|e| e.into_inner()) = rows.clone();
        rows
    }

    /// A filmography row the person page already has, so its batched caption read costs nothing.
    ///
    /// The fallback is [`Shim::tmdb_synthetic_row`] rather than a miss: a credit key IS a title key
    /// (the movie or show base plus its TMDB id), and that row's own `Role[]` carries this person's
    /// character under the same synthetic id — so the caption is still right, at one cached request.
    /// Answering nothing would leave the batch 404ing and the store retrying it forever.
    fn person_row(&self, rk: RatingKey) -> Option<Value> {
        let cached = self.handoff_state
            .credit_rows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|row| {
                row["ratingKey"]
                    .as_str()
                    .and_then(|v| v.parse::<RatingKey>().ok())
                    == Some(rk)
            })
            .cloned();
        cached.or_else(|| self.tmdb_synthetic_row(rk))
    }

    /// `credit_rows` indexed by parsed ratingKey, built ONCE for a batched caption read
    /// (was: a linear scan re-parsing every row's `ratingKey` string per key). First row
    /// wins per key, exactly like `person_row`'s `find`.
    fn person_rows_index(&self) -> std::collections::HashMap<RatingKey, Value> {
        let rows = self.handoff_state.credit_rows.lock().unwrap_or_else(|e| e.into_inner());
        let mut index: std::collections::HashMap<RatingKey, Value> = std::collections::HashMap::with_capacity(rows.len());
        for row in rows.iter() {
            if let Some(k) = row["ratingKey"].as_str().and_then(|v| v.parse::<RatingKey>().ok()) {
                index.entry(k).or_insert_with(|| row.clone());
            }
        }
        index
    }

    /// The URL to open for a ranked stream: itself, or — for a torrent marker — a URL the streaming
    /// engine serves (season/episode let it pick the file in a season pack). The in-process C engine
    /// (`libsbengine.so`) is the only streaming engine; there is no Node `server.js` fallback.
    fn open_url(&self, rk: RatingKey, stream: &Stream, url: &str) -> Option<String> {
        if !url.starts_with(shim_media::TORRENT_SCHEME) {
            return Some(url.to_string());
        }
        if let Some(u) = self.cached_open_url(rk, url) {
            return Some(u);
        }
        let (season, episode) = match self.keys.ident(rk) {
            Some(Ident::Episode { video, .. }) => {
                let mut it = video.rsplit(':').filter_map(|x| x.parse::<u32>().ok());
                let e = it.next();
                (it.next(), e)
            }
            _ => (None, None),
        };
        let key = (rk, url.to_string());
        // P2P off drops every torrent before any resolve: `torrent_server()` is `None` then, and
        // that gate must run BEFORE the C-engine branch or a disabled switch would still play.
        let server = self.torrent_server()?;
        let server = server.as_str();
        // The C engine serves its own 127.0.0.1 Range URLs so no server prefix is required;
        // there is no Node fallback to dial when it cannot load.
        if let Some(u) = self.resolve_with_sbengine(stream, season, episode) {
            self.insert_resolved(key, u.clone());
            return Some(u);
        }
        let u = plx_stremio::torrent::resolve(server, stream, season, episode).ok()?;
        self.insert_resolved(key, u.clone());
        Some(u)
    }

    /// The cached resolve for a torrent marker, if it is still usable. An engine URL names one of
    /// the engine's streams; switching sources calls `sbengine::remember`, which deletes the
    /// previous torrent and with it that stream, and the engine then answers `/stream/<id>` with
    /// 404 for the rest of the session (the player retried it forever: `ff: http_open FAILED
    /// status=404`, `playback retry: resolving item again`, never recovering). Reuse a cached URL
    /// only while its torrent is still the engine's active one; a stale entry is dropped so the
    /// caller resolves again. Node URLs never move, so nothing is checked without the engine.
    fn cached_open_url(&self, rk: RatingKey, marker: &str) -> Option<String> {
        let key = (rk, marker.to_string());
        let cached = self
            .stream_state.resolved
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .map(|(_, url)| url.clone())?;
        if plx_stremio::sbengine::available()
            && !engine_url_is_current(marker, plx_stremio::sbengine::active_hash().as_deref())
        {
            self.stream_state.resolved
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&key);
            return None;
        }
        // A usable hit is a read of the title being opened or played: refresh its
        // sequence so the bounded map evicts stale resolves before the live one.
        {
            let mut resolved = self.stream_state.resolved.lock().unwrap_or_else(|e| e.into_inner());
            if resolved.get(&key).is_some_and(|(_, url)| *url == cached) {
                let seq = self.next_map_seq();
                resolved.insert(key, (seq, cached.clone()));
            }
        }
        Some(cached)
    }

    /// Try the in-process C engine (`libsbengine.so`). `libsbengine.so` links OpenSSL statically
    /// (graded OK on every webOS release in fwcompat's inventory). Where `available()`
    /// is false torrents are unavailable on that install — deliberately; there is no Node
    /// fallback path.
    fn resolve_with_sbengine(
        &self,
        stream: &Stream,
        season: Option<u32>,
        episode: Option<u32>,
    ) -> Option<String> {
        use plx_stremio::torrent;
        if !plx_stremio::sbengine::available() {
            return None;
        }
        let hash = torrent::info_hash(stream)?;
        // The engine takes a magnet URI. Prefer the stream's own magnet; when the
        // stream only carries `infoHash`, synthesize one from peer_sources
        // trackers (tracker:/dht: prefixes stripped to bare `tr=` params).
        let magnet = stream
            .url
            .as_deref()
            .filter(|u| u.trim().to_ascii_lowercase().starts_with("magnet:"))
            .map(str::to_owned)
            .or_else(|| {
                let sources = torrent::peer_sources(stream, &hash);
                if sources.is_empty() {
                    // No tracker info: a hash alone still lets the engine try
                    // DHT. Fall back to a bare hash-magnet.
                    return Some(format!("magnet:?xt=urn:btih:{hash}"));
                }
                let mut m = format!("magnet:?xt=urn:btih:{hash}");
                for s in &sources {
                    let bare = s
                        .strip_prefix("tracker:")
                        .or_else(|| s.strip_prefix("dht:"))
                        .unwrap_or(s);
                    // dht: entries are not trackers; skip them as `tr=` params.
                    if s.starts_with("dht:") {
                        continue;
                    }
                    m.push_str(&format!(
                        "&tr={}",
                        plx_stremio::addon_http::encode_component(bare)
                    ));
                }
                Some(m)
            })?;
        // `torrent::info_hash` gives us the engine's lowercased hash; `open`
        // keys on it, so pass it verbatim.
        let preferred = stream.file_idx;
        let marker = format!("{}{hash}", shim_media::TORRENT_SCHEME);
        // A durable content-keyed probe hit already proves the container is readable; skip only
        // the short engine prebuffer wait. Metadata/readiness and the real probe still gate play.
        let skip_prebuffer = self
            .probes
            .cached_for(&marker, preferred, &magnet)
            .is_some_and(|r| r.is_ok());
        // Season/episode now reach the engine pick too: with no preferred
        // index it matches the episode filename, falling back to the
        // largest file only when no name matches (see sbengine::pick_file).
        // a consecutive season-pack file switch can hit a transient engine
        // EAGAIN while the previous file's stream is still winding down. Re-opening the torrent
        // resets the wrapper's error entry and re-activates the handle; one bounded retry has
        // resolved it on the stable set. Explicit engine resets before/inside the switch did not.
        let started = Instant::now();
        let mut last_error = String::new();
        for attempt in 0..2 {
            let remaining = 30_000u64
                .saturating_sub(started.elapsed().as_millis() as u64)
                .max(1);
            match plx_stremio::sbengine::resolve_stream_with_season(
                &magnet,
                &hash,
                preferred,
                season.map(i64::from),
                episode.map(i64::from),
                remaining,
                skip_prebuffer,
            ) {
                Ok(u) => {
                    // One line per opened stream: the log then says which engine served it, which
                    // is the only evidence on a TV that the C engine (rather than Node) is in play.
                    plx_base::eventlog::log(&format!(
                        "sbengine: serving {} via engine (file {})",
                        &hash[..hash.len().min(12)],
                        preferred.map_or("auto".to_string(), |i| i.to_string())
                    ));
                    return Some(u);
                }
                Err(e) => {
                    last_error = e;
                    if attempt == 0 {
                        let _ = plx_stremio::sbengine::open(&magnet, &hash);
                        std::thread::sleep(Duration::from_millis(700));
                        continue;
                    }
                }
            }
        }
        plx_base::eventlog::log(&format!(
            "sbengine: resolve failed, torrents unavailable ({last_error})"
        ));
        None
    }

    fn season_row(&self, show_rk: RatingKey, m: &Meta, n: u32) -> Value {
        let eps: Vec<_> = episodes_of(m)
            .into_iter()
            .filter(|(s, _, _)| *s == n)
            .collect();
        let ep_keys: Vec<RatingKey> = eps.iter().map(|(_, _, v)| self.episode_key(&m.id, &v.id)).collect();
        let watched = self.watch_sync.watch.get_many(&ep_keys);
        self.season_row_eps(show_rk, m, n, &eps, &ep_keys, &watched)
    }

    /// A season row from already-sorted episode references and an already-fetched watch
    /// batch: no re-sort and no per-episode watch lock. Output identical to `season_row`.
    fn season_row_eps(
        &self,
        show_rk: RatingKey,
        m: &Meta,
        n: u32,
        eps: &[(u32, u32, &Video)],
        ep_keys: &[RatingKey],
        watched: &std::collections::HashMap<RatingKey, Watch>,
    ) -> Value {
        let rk = self.keys.key_of(&Ident::Season {
            series: m.id.clone(),
            n,
        });
        let viewed = ep_keys
            .iter()
            .filter(|k| watched.get(*k).is_some_and(|w| w.view_count > 0))
            .count();
        json!({
            "ratingKey": rk.to_string(), "key": format!("/library/metadata/{rk}/children"),
            "guid": format!("nuvio://season/{}/{n}", m.id),
            "type": "season", "title": season_title(n), "titleSort": season_title(n), "index": n,
            "parentRatingKey": show_rk.to_string(), "parentKey": format!("/library/metadata/{show_rk}"),
            // The fork's `catalog_hex_of_item` encodes a `nuvio://show/…` guid plus the show's
            // ratingKey into the same 12 bytes a Plex `plex://show/<hex>` id would occupy. Without
            // this field the show identity is None, so episodes stop grouping in Continue Watching
            // and lose their show cover key.
            "parentGuid": format!("nuvio://show/{}", m.id),
            "parentTitle": m.name, "parentThumb": m.poster.clone().unwrap_or_default(),
            "thumb": m.poster.clone().unwrap_or_default(), "art": m.background.clone().unwrap_or_default(),
            "UltraBlurColors": blur_colors(&m.poster.clone().unwrap_or_default()),
            "librarySectionID": SECTION_SHOWS, "librarySectionTitle": "TV Shows",
            "librarySectionKey": format!("/library/sections/{SECTION_SHOWS}"),
            "summary": m.description.clone().unwrap_or_default(),
            "leafCount": eps.len(), "viewedLeafCount": viewed,
            "addedAt": 0, "updatedAt": 0,
        })
    }

    fn episode_row(&self, show_rk: RatingKey, m: &Meta, season: u32, ep: u32, v: &Video) -> Value {
        let rk = self.episode_key(&m.id, &v.id);
        let w = self.watch_sync.watch.get(rk);
        self.episode_row_watch(show_rk, m, season, ep, v, rk, &w)
    }

    /// An episode row with its ratingKey and watch record already resolved (the batch
    /// paths compute both once per request). Output identical to `episode_row`.
    fn episode_row_watch(
        &self,
        show_rk: RatingKey,
        m: &Meta,
        season: u32,
        ep: u32,
        v: &Video,
        rk: RatingKey,
        w: &Watch,
    ) -> Value {
        let season_rk = self.keys.key_of(&Ident::Season {
            series: m.id.clone(),
            n: season,
        });
        let title = v
            .title
            .clone()
            .or_else(|| v.name.clone())
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| format!("Episode {ep}"));
        let mut row = json!({
            "ratingKey": rk.to_string(), "key": format!("/library/metadata/{rk}"),
            "guid": format!("nuvio://episode/{}", v.id),
            "type": "episode", "title": title, "titleSort": title, "index": ep, "parentIndex": season,
            "parentRatingKey": season_rk.to_string(), "parentKey": format!("/library/metadata/{season_rk}"),
            "parentTitle": season_title(season),
            "grandparentRatingKey": show_rk.to_string(), "grandparentKey": format!("/library/metadata/{show_rk}"),
            // See `season_row`: this is the show identity the client reads for deck grouping,
            // episode cover art and the Watchlist's "Show" face. It is an internal `nuvio://`
            // guid, never a fabricated `plex://` id.
            "grandparentGuid": format!("nuvio://show/{}", m.id),
            "grandparentTitle": m.name, "grandparentThumb": m.poster.clone().unwrap_or_default(),
            "grandparentArt": m.background.clone().unwrap_or_default(),
            "thumb": v
                .thumbnail
                .clone()
                .map(|thumb| canonical_episode_thumb(&thumb))
                .or_else(|| m.background.clone())
                .unwrap_or_default(),
            "art": m.background.clone().unwrap_or_default(),
            "UltraBlurColors": blur_colors(m.background.as_deref().unwrap_or_default()),
            "summary": v.overview.clone().unwrap_or_default(),
            "librarySectionID": SECTION_SHOWS, "librarySectionTitle": "TV Shows",
            "librarySectionKey": format!("/library/sections/{SECTION_SHOWS}"),
            "duration": runtime_ms(m.runtime.as_deref()).unwrap_or(DEFAULT_EPISODE_MS),
            "addedAt": 0, "updatedAt": 0,
        });// The show's cast rides the episode leaf (as it does a movie leaf via
        // meta_row's Role): the in-player Cast panel reads the PLAYING leaf, and
        // an episode leaf without Role[] would show nobody on a cold resume.
        row["Role"] = tags(&m.cast, true);
        // The show's logo rides the episode snapshot: this row is stored whole as the
        // Continue Watching card, and a deck card's title art is baked from the show's
        // clearLogo (see `continue_rows`), so a snapshot without it could never grow one.
        if let Some(logo) = m.logo.as_deref().filter(|logo| !logo.is_empty()) {
            row["clearLogo"] = json!(logo);
        }
        if let Some(d) = date_of(v.released.as_deref()) {
            row["year"] = json!(year_of(Some(&d)));
            row["originallyAvailableAt"] = json!(d);
        }
        if w.offset_ms > 0 {
            row["viewOffset"] = json!(w.offset_ms);
        }
        if w.view_count > 0 {
            row["viewCount"] = json!(w.view_count);
        }
        if w.last_viewed_at > 0 {
            row["lastViewedAt"] = json!(w.last_viewed_at);
        }
        row
    }

    /// The `OnDeck.Metadata` row for a show detail read. The episode list and the watch table are
    /// already in memory, so this never waits on addons or TMDB; the client re-reads the chosen
    /// episode later for its `Media`/versions, so no stream slot is touched here either.
    fn on_deck_row(&self, show_rk: RatingKey, m: &Meta) -> Option<Value> {
        let candidates: Vec<crate::shim_on_deck::Candidate<'_>> = episodes_of(m)
            .into_iter()
            .map(|(season, episode, video)| crate::shim_on_deck::Candidate {
                season,
                episode,
                rating_key: self.episode_key(&m.id, &video.id),
                video,
            })
            .collect();
        let (season, ep, video) = crate::shim_on_deck::pick(&candidates, &self.watch_sync.watch)?;
        Some(self.episode_row(show_rk, m, season, ep, video))
    }

    /// The series meta behind a season/episode ident, with the show's ratingKey.
    fn series_of(&self, series: &str) -> Option<(RatingKey, Arc<Meta>)> {
        let m = self.meta("series", series)?;
        let rk = self.keys.key_of(&Ident::Title {
            type_: "series".into(),
            id: series.into(),
        });
        Some((rk, m))
    }

    /// `/photo`'s cheap hit: the one art field `kind` names, read straight from the
    /// cached addon `meta` — no `preview_row` (no `remember_card`, no facts `want`, no
    /// watch fields) and, for a series, no `episodes_of` sort or per-episode watch
    /// reads. The field values are exactly the ones `meta_row`/`season_row`/
    /// `episode_row` stamp, including the asymmetries: a title's `thumb` goes through
    /// `poster_url` (registration of the provider fallback included, as the row build
    /// did), a season's `thumb` is the raw poster, and only titles/episodes carry a
    /// `clearLogo`.
    ///
    /// Outer `None` = no cached meta for this key (or this episode is not in the cached
    /// meta): the caller falls back to the legacy `row()` build, fetch included, so a
    /// cold cache answers exactly as before. Outer `Some(None)` = the row exists but
    /// has no such art — the same empty field the row build would have produced.
    fn photo_art_cheap(&self, rk: RatingKey, kind: &str) -> Option<Option<String>> {
        let field = |value: Option<String>| value.filter(|v| !v.is_empty());
        match self.keys.ident(rk)? {
            Ident::Title { type_, id } => {
                let m = self.metas.get(&type_, &id)?;
                Some(match kind {
                    "thumb" => field(Some(self.poster_url(&m.id, m.poster.as_deref()))),
                    "art" => field(Some(m.background.clone().unwrap_or_default())),
                    "clearLogo" => field(m.logo.clone()),
                    _ => None,
                })
            }
            Ident::Season { series, .. } => {
                let m = self.metas.get("series", &series)?;
                Some(match kind {
                    "thumb" => field(Some(m.poster.clone().unwrap_or_default())),
                    "art" => field(Some(m.background.clone().unwrap_or_default())),
                    _ => None,
                })
            }
            Ident::Episode { series, video } => {
                let m = self.metas.get("series", &series)?;
                // The same video `row()`'s sorted `episodes_of` find lands on — first in
                // (season, episode) order, specials last — without sorting the series.
                let v = m
                    .videos
                    .iter()
                    .enumerate()
                    .filter(|(_, v)| v.id == video)
                    .min_by_key(|(i, v)| {
                        let s = v.season.unwrap_or(1);
                        (if s == 0 { u32::MAX } else { s }, v.episode.unwrap_or(*i as u32 + 1))
                    })
                    .map(|(_, v)| v)?;
                Some(match kind {
                    "thumb" => field(Some(
                        v.thumbnail
                            .clone()
                            .map(|thumb| canonical_episode_thumb(&thumb))
                            .or_else(|| m.background.clone())
                            .unwrap_or_default(),
                    )),
                    "art" => field(Some(m.background.clone().unwrap_or_default())),
                    "clearLogo" => field(m.logo.clone()),
                    _ => None,
                })
            }
        }
    }

    /// A list row (no Media) for any ratingKey; `None` when its source is gone.
    fn row(&self, rk: RatingKey) -> Option<Value> {
        match self.keys.ident(rk)? {
            Ident::Title { type_, id } => {
                let m = self.meta(&type_, &id)?;
                Some(self.meta_row(rk, &m))
            }
            Ident::Season { series, n } => {
                let (show, m) = self.series_of(&series)?;
                Some(self.season_row(show, &m, n))
            }
            Ident::Episode { series, video } => {
                let (show, m) = self.series_of(&series)?;
                let (s, e, v) = episodes_of(&m)
                    .into_iter()
                    .find(|(_, _, v)| v.id == video)?;
                Some(self.episode_row(show, &m, s, e, v))
            }
        }
    }

    /// Spawn the one background pre-probe thread for a stream, if nobody has
    /// claimed its probe slot yet (see `ProbeCache::claim_for`). `true` when
    /// this call claimed and spawned; `false` when a probe is already
    /// running/claimed, or the spawn failed (claim released for a retry).
    fn spawn_preprobe(self: &Arc<Self>, marker: String, idx: Option<u32>, url: String) -> bool {
        if !self.probes.claim_for(&marker, idx, &url) {
            return false;
        }
        let me = Arc::clone(self);
        let claim_marker = marker.clone();
        let claim_url = url.clone();
        let spawned = std::thread::Builder::new()
            .name("pmsshim-preprobe".into())
            .spawn(move || {
                let _guard = me.worker_guard();
                let _ = me.probes.probe_for(&marker, idx, &url);
            });
        match spawned {
            Ok(_) => true,
            Err(_) => {
                self.probes.release_claim_for(&claim_marker, idx, &claim_url);
                false
            }
        }
    }

    /// The full item: the row plus, for a playable leaf, its `Media[]`. Media whose stream was
    /// probed already carry the real fields; `probe_index` probes that Media now (the decision
    /// path) and returns the verdict beside the row.
    ///
    /// The third element is the time spent waiting on the stream slot, so the metadata route can
    /// say what the detail read actually spent and what it spent it on (Stage 0's split).
    fn item_probed(
        &self,
        rk: RatingKey,
        probe_index: Option<usize>,
    ) -> Option<(
        Value,
        Option<Result<crate::shim_probe::ProbeInfo, String>>,
        Duration,
    )> {
        self.item_probed_warm(rk, probe_index, true)
    }

    /// [`item_probed`](Self::item_probed) with the warming decision explicit. `warm=false`
    /// is a listing read (a CSV caption batch over a shelf's titles): it builds the row
    /// only — no streams/subs slot, no IntroDB/SkipDB warm — because opening one show
    /// detail used to probe every related/episode item read and fan out a full addon
    /// sweep per title, hundreds of hanging TLS connections until the fd limit killed
    /// the app (2026-12-10). Warming belongs to the main item read and the play path.
    fn item_probed_warm(
        &self,
        rk: RatingKey,
        probe_index: Option<usize>,
        warm: bool,
    ) -> Option<(
        Value,
        Option<Result<crate::shim_probe::ProbeInfo, String>>,
        Duration,
    )> {
        // Trailer clip keys are their own row: own Media/Parts, probe-gated at
        // resolve time. Returning the clip Media directly (with a synthetic
        // `Ok` verdict) makes `/decision` direct-play the trailer Part;
        // falling through to the film's ranked streams is the "clicking the
        // trailer played the debrid movie" bug.
        if let Some((parent, index)) = trailer_key_parts(&rk) {
            let _ = probe_index;
            // Publish-once: a clip the warm thread or an earlier read already
            // published (its Part entries are in the maps, as `part_req`
            // checks) reuses that exact row; only a map miss resolves and
            // publishes again. Re-publishing paid a fresh probe/tail gate
            // whenever the reach verdict's 60 s had lapsed.
            let row = self
                .published_trailer_row(parent, index)
                .or_else(|| self.trailer_row_at(parent, index))?;
            let media0 = row["Media"][0].clone();
            let container = media0["container"].as_str().unwrap_or("mp4").to_string();
            let vcodec = media0["videoCodec"].as_str().unwrap_or("h264").to_string();
            let width = media0["width"].as_i64().unwrap_or(0) as i32;
            let height = media0["height"].as_i64().unwrap_or(0) as i32;
            let duration_ms = media0["duration"].as_i64().unwrap_or(0);
            let probe = crate::shim_probe::ProbeInfo {
                container,
                duration_ms,
                size: 0,
                video_decodable: true,
                video: Some(crate::shim_probe::Video {
                    codec: vcodec,
                    width,
                    height,
                    fps: 24.0,
                    bit_depth: 8,
                    profile: 0,
                    color_trc: 0,
                    color_primaries: 0,
                    color_space: 0,
                    dovi: None,
                }),
                audio: vec![crate::shim_probe::Audio {
                    codec: "aac".into(),
                    profile: 0,
                    channels: 2,
                    sample_rate: 0,
                    language: "en".into(),
                    title: String::new(),
                    default: true,
                    decodable: true,
                }],
                subtitles: Vec::new(),
                chapters: Vec::new(),
            };
            return Some((row, Some(Ok(probe)), Duration::ZERO));
        }
        // the detail page is where a viewer resumes from. Open the remembered
        // torrent here, before the Play press, so its kept swarm is already dialling when the
        // stream is requested. Best-effort and silent for a non-torrent source or a title with no
        // resume point; the engine call is on its own thread (see `warm_remembered_torrent`).
        let _ = self.warm_remembered_torrent(rk);
        let ident = self.keys.ident(rk);
        let fallback = if ident.is_none() {
            self.tmdb_fallback_movie(rk)
        } else {
            None
        };
        let ident = ident
            .or_else(|| {
                fallback.as_ref().map(|movie| Ident::Title {
                    type_: "movie".into(),
                    id: format!("tmdb:{}", movie.id),
                })
            })
            // The fallback map is in-memory only: after a restart a synthetic key still has to
            // resolve, or a title the user can see refuses to play.
            .or_else(|| synthetic_ident(rk))?;
        let mut row = match fallback {
            Some(movie) => self.tmdb_fallback_row(&movie, rk),
            None => match self.row(rk) {
                Some(row) => row,
                None => self.tmdb_synthetic_row(rk)?,
            },
        };
        let mut verdict = None;
        let mut streams_wait = Duration::ZERO;
        // The play read's shared sync budget (markers first, then the role fill):
        // reset where the marker fills arm it, below.
        let mut fill_deadline = Instant::now() + Duration::from_secs(3);
        if self.stream_target(&ident).is_some() {
            let dur = row["duration"].as_i64().unwrap_or(0);
            // A detail read paints without Media: the placeholder Part below stands in while the
            // slot's background fetch keeps answering, and a play waits the full deadline at
            // `/decision` instead. Blocking the page on addons was the 800 ms in the click.
            let wait = if probe_index.is_some() {
                self.cfg.stream_deadline
            } else {
                Duration::ZERO
            };
            let ranked_at = Instant::now();
            // A listing read never touches `ranked`: no slot is spawned, so no streams or
            // subs fan-out starts for a title nobody opened (see `item_probed_warm`).
            let ranked_all = if warm {
                self.ranked(
                    rk,
                    &ident,
                    u32::try_from(dur / 1000).ok(),
                    wait,
                    probe_index.is_some(),
                )
            } else {
                Ranked {
                    streams: Vec::new(),
                    subs: Vec::new(),
                    done: true,
                    subs_done: true,
                    subs_faulted: false,
                    faulted: false,
                    failed: false,
                    retry_after_ms: 0,
                }
            };
            let Ranked { streams: ranked, subs, done, .. } = ranked_all;
            streams_wait = ranked_at.elapsed();
            let mut media = Vec::with_capacity(ranked.len().max(1));
            // One item can carry both a front boundary and an ending. The file's named chapters
            // are filled first; the crowd-sourced readers only supply what is left.
            let mut markers: Vec<Value> = Vec::new();
            let mut has_intro = false;
            let mut has_recap = false;
            let mut has_credits = false;
            // Pre-probe the leading stream once the list is complete, off this request: the play that
            // usually follows a detail page then finds real fields (and a warmed source) waiting.
            // The claim inside `spawn_preprobe` also covers the in-flight
            // window (up to the 45 s probe deadline): concurrent detail
            // reads used to each spawn a thread that queued on the gate.
            if probe_index.is_none() && done && self.probes.has_prober() {
                if let Some((_, c)) = ranked.first() {
                    let url = self
                        .cached_open_url(rk, &c.url)
                        .unwrap_or_else(|| c.url.clone());
                    if !url.starts_with(shim_media::TORRENT_SCHEME)
                        && self.probes.cached_for(&c.url, c.stream.file_idx, &url).is_none()
                        && !self.probes.inflight_for(&c.url, c.stream.file_idx, &url)
                    {
                        let marker = c.url.clone();
                        let idx = c.stream.file_idx;
                        if let Some(me) = self.me.get().and_then(std::sync::Weak::upgrade) {
                            let _ = me.spawn_preprobe(marker, idx, url);
                        }
                    }
                }
            }
            for (n, (i, c)) in ranked.iter().enumerate() {
                let mut m = shim_media::media_json(rk, *i, c, dur, &subs);
                let probed = if probe_index == Some(n) {
                    let r = match self.open_url(rk, &c.stream, &c.url) {
                        Some(u) => self.probes.probe_for(&c.url, c.stream.file_idx, &u),
                        None => Some(Err(
                            "the streaming server could not open this torrent".into()
                        )),
                    };
                    verdict = r.clone();
                    // Remember the source the viewer actually plays, so a
                    // resume re-selects it while it is still offered.
                    if let Some(Ok(_)) = r.clone() {
                        self.watch_sync.watch.set_last_stream(rk, Self::last_stream_of(c));
                        // remember this source for the SERIES too, so the next
                        // episode keeps the season-pack torrent instead of re-ranking into a
                        // direct/debrid URL that may already be expired.
                        if let Ident::Episode { series, .. } = &ident {
                            crate::shim_source_memory::remember(series, c);
                        }
                    }
                    r
                } else {
                    self.cached_open_url(rk, &c.url)
                        .or_else(|| Some(c.url.clone()))
                        .and_then(|u| self.probes.cached_for(&c.url, c.stream.file_idx, &u))
                };
                if let Some(Ok(p)) = &probed {
                    crate::shim_probe::apply_with(&mut m, p, &self.account.audio_language());
                    // a Nuvio addon has no marker API, but the FILE may. Named
                    // intro and final-credits chapters are published as ordinary PMS Markers so
                    // the app's Skip Intro / Up Next / Skip Credits chain needs no fork-specific
                    // branch. This is per ITEM, so episodes get them exactly as movies do.
                    if let Some(m) = crate::shim_probe::credits_marker(p) {
                        has_credits = true;
                        markers.push(m);
                    }
                    if let Some(m) = crate::shim_probe::intro_marker(p) {
                        has_intro = true;
                        markers.push(m);
                    }
                    // a named recap / "previously on" chapter is its own Skip Recap.
                    if let Some(m) = crate::shim_probe::recap_marker(p) {
                        has_recap = true;
                        markers.push(m);
                    }
                    // publish the whole chapter list too. The app already parses
                    // PMS `Chapter[]` into its Chapters strip; the shim simply never had any rows
                    // to give it before the probe started reading them. The thumb is the
                    // item's own landscape still (a movie's backdrop `art`, an episode's
                    // still `thumb` — see `chapter_thumb`): asked at the strip's still
                    // size, a cold direct play pays one small rung fetch, not a
                    // hero-size decode. A title whose meta carries no art stamps ""
                    // here; enrichment fills it after this read, so the next read's
                    // chapters carry the still.
                    if row.get("Chapter").is_none() {
                        let thumb = crate::shim_probe::chapter_thumb(
                            row["art"].as_str().unwrap_or(""),
                            row["thumb"].as_str().unwrap_or(""),
                            matches!(ident, Ident::Episode { .. }),
                        )
                        .to_string();
                        if let Some(chapters) = crate::shim_probe::chapters_json(p, &thumb) {
                            row["Chapter"] = chapters;
                        }
                    }
                }
                media.push(m);
            }
            if media.is_empty() && !done {
                // Addons still answering: a Part that plays whichever stream leads at play time, so
                // the page is never held up and its Play button always has something to start.
                let pending = shim_media::Classified {
                    stream: Stream::default(),
                    info: plx_stremio::classify::StreamInfo {
                        label: "Finding streams…".into(),
                        ..Default::default()
                    },
                    url: String::new(),
                    index: 0,
                };
                media.push(shim_media::media_json(rk, BEST_PART, &pending, dur, &subs));
            }
            if let Some(d) = media
                .first()
                .and_then(|m| m["duration"].as_i64())
                .filter(|d| *d > 0)
            {
                row["duration"] = json!(d);
            }
            row["Media"] = Value::Array(media);
            // Fill whatever the file did not name. IntroDB/SkipDB markers are consumed only
            // by the player, but they are WARMED in the background earlier — a movie at
            // detail open (the `else if` below), an episode when its source picker opens
            // (`/nuvio/streams`) — so the play read usually finds the settled hit and
            // never waits on the network. A cold play read still sync-fetches under the
            // shared deadline. They publish the same PMS Marker shape as a chapter.
            let duration = row["duration"].as_i64().unwrap_or(0);
            // One shared 3 s WALL deadline for the play read's crowd-sourced markers:
            // IntroDB and SkipDB are independent lookups, so they run IN PARALLEL
            // against the same deadline (SkipDB on a detached worker beside IntroDB,
            // joined below only while its answer is still owed) and the read pays the
            // slower of the two, not the sum. Sequential leftover budgeting starved
            // SkipDB of whatever IntroDB had already spent — on a title with no data
            // anywhere, the read burned the full budget in series for two fast nulls.
            // Preference order is unchanged: chapters first, IntroDB's outro over
            // SkipDB's, SkipDB only fills a still-missing ending. A leg that times out
            // inside the deadline caches nothing (see `warm_sync_bounded`); playback
            // never waits past the deadline.
            fill_deadline = Instant::now() + Duration::from_secs(3);
            let marker_remaining_ms = || {
                fill_deadline.saturating_duration_since(Instant::now()).as_millis() as u64
            };
            if warm && probe_index.is_some() && (!has_intro || !has_recap || !has_credits) {
                // SkipDB fills only a still-missing credits outro. A CACHED IntroDB
                // outro settles that without any network leg, so the parallel thread
                // spawns only when the cache cannot already answer. A cold IntroDB
                // fetch may still produce the outro; then the SkipDB answer (fetched
                // in parallel and cached) is simply not used for the marker.
                // Parallel only where the TLS layer can actually overlap: on
                // serial-TLS firmware the two legs would queue on the fallback
                // lock and each leg's timeout clock starts only after the other
                // releases it, doubling the 3 s cap — there the sequential
                // leftover budgeting below is the bound (the old code's shape).
                let spawn_skipdb = !has_credits
                    && !self.introdb_cached_outro(&ident, duration)
                    && plx_net::net::threaded_tls_ready();
                // A detached, named worker — this file's slot-thread pattern,
                // worker-guarded so shutdown drains it. `task::beside` cannot
                // express this shape: its scope joins the sibling on every
                // exit, but here the join is owed only while IntroDB leaves
                // the credits marker missing. When IntroDB wins, the handle
                // drops and the lookup finishes as a background cache warm
                // (its own ≤ deadline budget) instead of holding the play
                // read for a discarded answer. A refused spawn falls back to
                // the inline sequential lookup below.
                let skip_handle = if spawn_skipdb {
                    self.skipdb_target(&ident, duration).and_then(|(key, url)| {
                        let budget_ms = marker_remaining_ms();
                        let cache = self.skipdb.clone();
                        let guard = self.worker_guard();
                        match std::thread::Builder::new()
                            .name("pmsshim-skipdb-markers".into())
                            .spawn(move || {
                                let _guard = guard;
                                let _ = crate::shim_credits::lookup(
                                    &cache, key, url, duration, budget_ms,
                                );
                            }) {
                            Ok(h) => Some(h),
                            Err(e) => {
                                plx_base::eventlog::log(&format!(
                                    "skipdb-markers: spawn refused ({e}); lookup runs after IntroDB"
                                ));
                                None
                            }
                        }
                    })
                } else {
                    None
                };
                let intro_seg = self.introdb_segments(&ident, duration, marker_remaining_ms());
                if let Some(seg) = intro_seg {
                    // Nuvio offers a distinct "Skip Recap" for the "previously
                    // on" segment. Publish the recap as its own marker rather than folding it into
                    // the intro: `intro.or(recap)` used to DROP the recap on every episode that
                    // had both (most of them), and mislabeled the ones it did show as "Skip Intro".
                    // Recap and intro are both front-of-file segments the player skips forward
                    // through, so they coexist and share the intro's skip policy.
                    if !has_recap {
                        if let Some((start, end)) = seg.recap {
                            markers.push(json!({
                                "id": 0, "type": "recap",
                                "startTimeOffset": start,
                                "endTimeOffset": end,
                                "final": false,
                                "Attributes": {"id": 0, "version": 1}
                            }));
                        }
                    }
                    if !has_intro {
                        if let Some((start, end)) = seg.intro {
                            markers.push(json!({
                                "id": 0, "type": "intro",
                                "startTimeOffset": start,
                                "endTimeOffset": end,
                                "final": false,
                                "Attributes": {"id": 0, "version": 1}
                            }));
                        }
                    }
                    if !has_credits {
                        if let Some((start, end)) = seg.outro {
                            has_credits = true;
                            markers.push(json!({
                                "id": 0, "type": "credits",
                                "startTimeOffset": start,
                                "endTimeOffset": end,
                                "final": true,
                                "Attributes": {"id": 0, "version": 1}
                            }));
                        }
                    }
                }
                // SkipDB's outro is the last crowd-sourced fallback (it can grade a cut that
                // differs in duration, which IntroDB cannot); it fills only a still-missing
                // ending. Join the parallel worker only while that answer is owed —
                // joining also settles its cache insert, so the budget-0 read after it
                // is a pure cache hit. No worker (spawn refused, serial TLS, or no
                // lookup target reachable here) runs the lookup inline under whatever
                // of the deadline is left.
                if !has_credits {
                    let skip_outro = match skip_handle {
                        Some(h) => {
                            if h.join().is_err() {
                                plx_base::eventlog::log(
                                    "skipdb-markers: detached lookup panicked; no credits marker",
                                );
                            }
                            self.skipdb_credits(&ident, duration, 0)
                        }
                        None => self.skipdb_credits(&ident, duration, marker_remaining_ms()),
                    };
                    if let Some((start, end)) = skip_outro {
                        markers.push(json!({
                            "id": 0, "type": "credits",
                            "startTimeOffset": start,
                            "endTimeOffset": end,
                            "final": true,
                            "Attributes": {"id": 0, "version": 1}
                        }));
                    }
                }
            } else if warm
                && probe_index.is_none()
                && (!has_intro || !has_recap || !has_credits)
                && matches!(ident, Ident::Title { ref type_, .. } if !is_series(type_))
            {
                // A movie detail open: warm the crowd markers in the background so a
                // later play reads hits instead of fetching cold on the decision read.
                // Detached — this read publishes nothing and never waits. Episodes are
                // deliberately not warmed here: which episode plays is decided at the
                // episode click (the picker poll warms that one), and a show detail
                // reading every episode's markers is the fd cascade of 2026-12-10.
                self.warm_markers_background(&ident, duration);
            }
            if !markers.is_empty() {
                row["Marker"] = json!(markers);
            }
        }
        // The play read sync-fills TMDB roles when the leaf carries none: a leaf is
        // built from the addon meta (names only), and the detail read that enriches
        // it runs AFTER this row on a detail open — but a cold resume or direct play
        // never opens detail, so the in-player Cast panel read names with blank
        // headshots. `fill_play_roles` shares the marker fills' budget above: a
        // complete cache hit is free, a network leg runs only inside what is left
        // of it and at most once a minute per title.
        if probe_index.is_some() {
            let budget_ms = fill_deadline.saturating_duration_since(Instant::now()).as_millis() as u64;
            self.fill_play_roles(rk, &ident, &mut row, budget_ms);
        }
        Some((row, verdict, streams_wait))
    }

    fn item(&self, rk: RatingKey) -> Option<Value> {
        self.item_probed(rk, None).map(|(row, _, _)| row)
    }

    fn decision(self: &Arc<Self>, req: &Request) -> Response {
        if let Some(answer) = crate::shim_livetv::live_decision(self, req) {
            return answer;
        }
        let path_key = req.q("path").and_then(trailing_key);
        let rk = path_key.unwrap_or(RatingKey(-1));
        let rk = if rk.0 < 0 {
            req.q("path")
                .and_then(|path| path.trim_end_matches('/').rsplit('/').next())
                .and_then(|id| id.strip_prefix("tmdb:"))
                .and_then(|id| id.parse::<u64>().ok())
                .and_then(|tmdb_id| {
                    self.account.saved_library(false).ok()?.into_iter()
                        .find(|item| item.id == format!("tmdb:{tmdb_id}"))
                        .map(|item|{ RatingKey((if is_series(&item.type_) { TMDB_SHOW_KEY_BASE } else { TMDB_FALLBACK_KEY_BASE }).0 + tmdb_id as i64)})
                })
                .unwrap_or(RatingKey(-1))
        } else {
            rk
        };
        let index: usize = req
            .q("mediaIndex")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let refuse = |why: String| {
            Response::json(&container(
                json!({"generalDecisionCode": 2000, "generalDecisionText": "Direct play is not available.",
                "transcodeDecisionCode": 4005, "transcodeDecisionText": why, "mdeDecisionCode": 2000, "Metadata": []}),
            ))
        };
        let Some((mut row, verdict, _)) = self.item_probed(rk, Some(index)) else {
            return refuse("This title is no longer available from your addons.".into());
        };
        if row["Media"].as_array().is_some_and(Vec::is_empty) {
            return refuse("No playable stream was found for this title.".into());
        }
        // The Media position the answer is about. A failing leading stream may be replaced below,
        // and the response moves THAT Media to the front the app plays.
        let mut chosen = index;
        match verdict {
            Some(Err(e)) => {
                // A viewer pressing Play on a channel is asking for the channel, not for that one
                // rendition; when the leading stream cannot be opened at all, play the best one
                // that can (see `playable_fallback`).
                let Some((position, fallback)) = self.playable_fallback(rk, index) else {
                    return refuse(format!(
                        "This stream could not be opened ({e}). Pick another stream."
                    ));
                };
                plx_base::eventlog::log(&format!(
                    "nuvio: the selected stream could not be opened ({e}); playing stream {position} instead"
                ));
                row = fallback;
                chosen = position;
            }
            Some(Ok(p)) => {
                if let Some(why) = crate::shim_probe::refusal(&p) {
                    // The probe OPENED this stream but the TV cannot decode it — the
                    // leading rendition is a format this build refuses, which is exactly
                    // what the fallback exists for (it only fired on probe errors, so a
                    // decodable-probe-but-unplayable leader refused the whole title).
                    // `playable_fallback` still honours a viewer's explicit pick.
                    let Some((position, fallback)) = self.playable_fallback(rk, index) else {
                        return refuse(why);
                    };
                    plx_base::eventlog::log(&format!(
                        "nuvio: the selected stream cannot be played here ({why}); playing stream {position} instead"
                    ));
                    row = fallback;
                    chosen = position;
                }
            }
            None if self.probes.has_prober() => {
                return refuse(
                    "Streams are still being discovered. Try again or choose another stream."
                        .into(),
                )
            }
            None => {}
        }
        // Return the chosen Media first: the native route consumes this response as the
        // authoritative codec/track description, including an explicit non-leading choice.
        if let Some(ms) = row["Media"].as_array_mut() {
            if chosen >= ms.len() {
                return refuse("This stream is no longer available. Choose another stream.".into());
            }
            ms.swap(0, chosen);
        }
        if let Some(ms) = row["Media"].as_array_mut() {
            for m in ms.iter_mut() {
                if let Some(parts) = m["Part"].as_array_mut() {
                    for part in parts {
                        part["decision"] = json!("directplay");
                        if let Some(ss) = part["Stream"].as_array_mut() {
                            for s in ss {
                                s["decision"] = json!("copy");
                            }
                        }
                    }
                }
            }
        }
        Response::json(&container(
            json!({"generalDecisionCode": 1000, "generalDecisionText": "Direct play OK", "mdeDecisionCode": 1000, "Metadata": [row]}),
        ))
    }

    /// The stream index the viewer picked in the Streams menu, if they picked one. `/nuvio/select`
    /// records it, and a pick that cannot be opened is the viewer's to see rather than something
    /// to replace silently.
    fn selected_stream(&self, rk: RatingKey) -> Option<usize> {
        let slot = self
            .stream_state
            .streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&rk)
            .cloned()?;
        let selected = slot.state.lock().unwrap_or_else(|e| e.into_inner()).selected;
        selected
    }

    /// The best-ranked stream after `failed` that the player can actually open, with the row the
    /// decision should answer with.
    ///
    /// `Ok` from the prober is not enough: the segmented-HLS demuxer reads MPEG-TS only, so an HLS
    /// candidate must satisfy the demuxer's own codec contract
    /// (`plx_playback_contract::demux::hls_accepts_codecs`). A progressive stream keeps the rule it
    /// always had (`refusal` decides). Probe answers are cached per URL, so a walk over dead or
    /// unparseable candidates is free after the first play.
    ///
    /// **A live channel stays live.** The addon mirrors a channel with many URLs and some of them
    /// are short files — a two-minute highlight served beside the feed — so the first stream that
    /// merely opens can be a clip. A channel is played as the channel: an open-ended playlist
    /// (the probe's HLS `duration_ms` is `0`) is preferred, and a finite candidate is only used
    /// when no live one opens.
    fn playable_fallback(&self, rk: RatingKey, failed: usize) -> Option<(usize, Value)> {
        if self.selected_stream(rk) == Some(failed) {
            return None;
        }
        let started = Instant::now();
        let mut tried = 0usize;
        let mut position = 0usize;
        let mut finite: Option<(usize, Value)> = None;
        while tried < FALLBACK_STREAMS && started.elapsed() < FALLBACK_BUDGET {
            let here = position;
            position += 1;
            if here == failed {
                continue;
            }
            let Some((row, verdict, _)) = self.item_probed(rk, Some(here)) else { break; };
            let len = row["Media"].as_array().map_or(0, Vec::len);
            if here >= len {
                break;
            }
            tried += 1;
            let Some(Ok(probe)) = verdict else { continue };
            if crate::shim_probe::refusal(&probe).is_some() {
                continue;
            }
            // The HLS demuxer's contract, called rather than copied: the local h264+aac
            // spelling silently rejected every HEVC/AC-3/E-AC-3 live candidate the demuxer
            // accepts, so the walk skipped the channel for a finite clip or a refusal.
            if probe.container == "hls" {
                let video = probe.video.as_ref().map_or("", |v| v.codec.as_str());
                let audio = probe.audio.first().map(|a| a.codec.as_str());
                if !plx_playback_contract::demux::hls_accepts_codecs(video, audio) {
                    continue;
                }
                // No `#EXT-X-ENDLIST`: the probe reports no duration for an open-ended window.
                if probe.duration_ms <= 0 {
                    return Some((here, row));
                }
            }
            if finite.is_none() {
                finite = Some((here, row));
            }
        }
        finite
    }

    // ---- hubs ------------------------------------------------------------------------------

    fn poster_url(&self, id: &str, original: Option<&str>) -> String {
        let poster = self.backend.poster(id, original).unwrap_or_default();
        if let Some(original) = original.filter(|u| *u != poster) {
            let mut fallbacks = self.handoff_state
                .poster_fallbacks
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            // The common tt-row case re-derives the same fallback on every repaint;
            // only an absent or CHANGED mapping pays for the two fresh Strings (and the
            // at-capacity clear only ever preceded a real insert, as here).
            if fallbacks.get(poster.as_str()).is_some_and(|v| v.as_str() == original) {
                return poster;
            }
            if fallbacks.len() >= 4096 {
                fallbacks.clear();
            }
            fallbacks.insert(poster.clone(), original.to_string());
        }
        poster
    }

    fn continue_rows(&self, section: Option<i64>) -> Vec<Value> {
        // `WatchState::set_profile` only runs in the watch sink, after the new
        // addon set has landed. Until then the active state is still the OUTGOING profile's, so
        // neither the preview hub nor the paged listing may paint its resume rows on the incoming
        // Home. Watch state is already durable per profile, so read the INCOMING slot's own row
        // straight from redb — never the outgoing state. With no durable row, answer empty and let
        // the normal watch sink fill it after the hold.
        let hold = self.hold_snapshot();
        let in_progress = if hold.in_flight {
            self.watch_sync.watch.in_progress_for(hold.profile)
        } else {
            self.watch_sync.watch.in_progress()
        };
        // A real PMS hub lists ONE episode per show. The client's cross-server grouping
        // (`stores::deck_group`) is a no-op with the shim's single server, so collapse here instead:
        // `in_progress()` is already sorted newest-first, so the first episode of a show wins and
        // a movie is never grouped. Without this, two half-watched episodes of one series take two
        // Continue Watching cards, which is what a viewer sees on Home.
        let mut shows = HashSet::new();
        in_progress
            .into_iter()
            .filter_map(|(rk, w, mut row)| {
                if section.is_some_and(|s| row["librarySectionID"].as_i64() != Some(s)) {
                    return None;
                }
                let ident = self.keys.ident(rk);
                if let Some(Ident::Episode { series, .. }) = ident.as_ref() {
                    if !shows.insert(series.clone()) {
                        return None;
                    }
                }
                row["viewOffset"] = json!(w.offset_ms);
                row["lastViewedAt"] = json!(w.last_viewed_at);
                if w.duration_ms > 0 {
                    row["duration"] = json!(w.duration_ms);
                }
                if let Some(ident) = &ident {
                    let id = match ident {
                        Ident::Title { id, .. } => id,
                        Ident::Season { series, .. } | Ident::Episode { series, .. } => series,
                    };
                    row["thumb"] = json!(self.poster_url(&id, row["thumb"].as_str()));
                }
                // Speak PMS for the deck's baked card: the app derives the card's composite key
                // (`/plx/card/…`) only from a server-relative `art` and a stamped clearLogo in
                // `Image[]`, and it names the SAME art/logo on the item's detail row (see
                // `speak_pms_art`), so the picture does not change identity when the page lands.
                self.speak_pms_art(&mut row, rk);

                if row.get("UltraBlurColors").is_none() {
                    row["UltraBlurColors"] = blur_colors(row["thumb"].as_str().unwrap_or_default());
                }
                Some(row)
            })
            .collect()
    }

    /// **Speak PMS dialect for artwork**: name a row's background and clearLogo by the STAMPED,
    /// server-relative paths a real PMS issues, instead of the addon's absolute CDN URLs.
    ///
    /// One identity per picture is the whole point. `/photo` resolves a local
    /// `/library/metadata/{title}/art/{stamp}` by reading the row's CURRENT absolute value, while an
    /// absolute URL is fetched exactly as it stands; so a row that carries one shape and a row that
    /// carries the other are two identities for one picture. Continue Watching's deck cards need
    /// the local shape (`artwork::card_path`); the item's own detail row used to answer with the
    /// absolute one, so opening a card from Home painted the card's picture, then re-keyed the
    /// backdrop and the clear logo when the detail landed — the owner's "blink", and a different
    /// picture whenever the two sources disagreed.
    ///
    /// The hash is taken from the CURRENT in-memory meta URL on every surface (a resume read must
    /// never fetch), falling back to the row's own URL, so both surfaces name the same key for the
    /// same title. Applied to a RESPONSE COPY only: `/photo` must keep resolving the row's absolute
    /// values, which this never rewrites in place.
    fn speak_pms_art(&self, row: &mut Value, rk: RatingKey) {
        let ident = self.keys.ident(rk);
        // The title is the show for a season/episode, the item itself otherwise: that is the key
        // the app's `clear_logo()` looks a logo up under, and the one the deck stamped.
        let title_rk = match &ident {
            Some(Ident::Episode { .. }) => row["grandparentRatingKey"]
                .as_str()
                .and_then(|rk| rk.parse::<RatingKey>().ok())
                .or_else(|| match &ident {
                    Some(Ident::Episode { series, .. }) => Some(self.keys.key_of(
                        &Ident::Title { type_: "series".into(), id: series.clone(),}
                    )),
                    _ => None,
                }),
            Some(Ident::Season { .. }) => row["parentRatingKey"]
                .as_str()
                .and_then(|rk| rk.parse::<RatingKey>().ok())
                .or_else(|| match &ident {
                    Some(Ident::Season { series, .. }) => Some(self.keys.key_of(
                        &Ident::Title { type_: "series".into(), id: series.clone(),}
                    )),
                    _ => None,
                }),
            _ => Some(rk),
        };
        let Some(title_rk) = title_rk else { return };
        // In-memory only: a detail or resume read must never fetch to name a picture.
        let meta = match &ident {
            Some(Ident::Episode { series, .. }) | Some(Ident::Season { series, .. }) => {
                self.metas.get("series", series)
            }
            Some(Ident::Title { type_, id }) => self.metas.get(type_, id),
            None => None,
        };
        let source = |on_row: &str, on_meta: Option<&str>| {
            on_meta
                .filter(|url| !url.is_empty())
                .or(Some(on_row).filter(|url| !url.is_empty()))
                .filter(|url| url.starts_with("http"))
                .map(str::to_string)
        };
        let art = source(
            row["art"].as_str().unwrap_or_default(),
            meta.as_ref().and_then(|m| m.background.as_deref()),
        );
        let logo = source(
            row["clearLogo"].as_str().unwrap_or_default(),
            meta.as_ref().and_then(|m| m.logo.as_deref()),
        );
        if art.is_none() && logo.is_none() {
            return;
        }
        let mut images = Vec::new();
        if let Some(art) = &art {
            let path = format!("/library/metadata/{title_rk}/art/{}", fnv1a(art));
            images.push(json!({"type": "background", "url": path}));
            row["art"] = json!(path);
        }
        if let Some(logo) = &logo {
            let path = format!("/library/metadata/{title_rk}/clearLogo/{}", fnv1a(logo));
            images.push(json!({"type": "clearLogo", "url": path}));
            row["clearLogo"] = json!(path);
        }
        row["Image"] = json!(images);
    }

    /// Stamp every item row nested anywhere in `value` — a hub list, a children list, a detail read
    /// with its `OnDeck` — through [`speak_pms_art`]. One idiom for every surface the app paints a
    /// card or a hero from, so a card and the item's own read name one picture (and Home's dwell
    /// probe warms the key the detail page will draw, instead of fetching the same backdrop twice).
    /// Stamp a `/hubs` body ONCE: Continue Watching rows were already stamped at
    /// row-build time (`continue_rows` → `speak_pms_art`), and `speak_pms_art` is
    /// idempotent (the stamp-twice test pins that), so re-walking those hubs changed
    /// no byte — it only re-derived every art/logo path. Skip CW hubs here and stamp
    /// the catalog hubs, whose rows are not stamped at build time.
    fn stamp_hubs_body(&self, body: &mut Value) {
        let Some(hubs) = body.get_mut("Hub").and_then(Value::as_array_mut) else {
            self.stamp_pms_rows(body);
            return;
        };
        for hub in hubs.iter_mut() {
            if is_continue_hub(hub) {
                continue;
            }
            self.stamp_pms_rows(hub);
        }
    }

    fn stamp_pms_rows(&self, value: &mut Value) {
        if let Some(rk) = value.get("ratingKey").and_then(Value::as_str).and_then(|rk| rk.parse::<RatingKey>().ok()) {
            self.speak_pms_art(value, rk);
        }
        match value {
            Value::Array(items) => {
                for item in items {
                    self.stamp_pms_rows(item);
                }
            }
            Value::Object(map) => {
                for child in map.values_mut() {
                    self.stamp_pms_rows(child);
                }
            }
            _ => {}
        }
    }

    fn continue_hub(&self, count: usize, section: Option<i64>) -> Value {
        let all = self.continue_rows(section);
        let total = all.len();
        let rows: Vec<Value> = all.into_iter().take(count).collect();
        // A per-section hub carries the per-section identity a real PMS gives it
        // (`tv.inprogress.{id}` / `movie.inprogress.{id}` with the section items key,
        // docs/pms-api.md §3a), NOT the whole-server `home.continue`: the client
        // recognises a section's deck by that id/key alone, and without it the
        // Recommended page drew the shelf as an ordinary episode row — no deck art
        // walk (plain backdrop plus live text) and no deck edits applied to it.
        let (hub_id, key) = match section {
            Some(s) if s == SECTION_SHOWS => (
                format!("tv.inprogress.{s}"),
                format!("/hubs/sections/{s}/continueWatching/items"),
            ),
            Some(s) => (
                format!("movie.inprogress.{s}"),
                format!("/hubs/sections/{s}/continueWatching/items"),
            ),
            None => (
                "home.continue".to_string(),
                "/hubs/continueWatching".to_string(),
            ),
        };
        json!({"title": "Continue Watching", "type": "mixed", "hubIdentifier": hub_id,
               "key": key, "size": rows.len(), "more": total > rows.len(),
               "totalSize": total, "Metadata": rows})
    }

    /// The listing behind the Continue Watching hub: the same rows the preview shows, paged.
    /// `data`'s deck reads this (one window per server) and requires the echoed `offset` to equal
    /// the requested start; `totalSize` is the whole listing, not a page cap.
    fn continue_watching_items(&self, start: usize, size: usize, section: Option<i64>) -> Response {
        let rows = self.continue_rows(section);
        let total = rows.len();
        let page: Vec<Value> = rows.into_iter().skip(start).take(size.min(200)).collect();
        Response::json(&container(json!({
            "Metadata": page,
            "offset": start,
            "totalSize": total,
        })))
    }
    /// The account's My List, keyed by the shim's numeric ratingKeys. `refresh` forces a network
    /// pull on the first page; the account caches the answer for a minute otherwise.
    ///
    /// This is the one read the Nuvio Watchlist is built from. Upstream's page asks
    /// `discover.provider.plex.tv` for a plex.tv Watchlist, which this fork has no credential for;
    /// the fork's list is the account's saved library, and the shim is where that boundary lives.
    /// One account row to a Watchlist entry: the same mapping for the live pull and for the
    /// profile's durable mirror, so a switch hold paints exactly the rows the normal read would.
    fn my_list_entry(&self, p: &MetaPreview) -> MyListEntry {
        MyListEntry {
            rating_key: self
                .keys
                .key_of(&Ident::Title {
                    type_: p.type_.clone(),
                    id: p.id.clone(),
                })
                .0,
            type_: p.type_.to_string(),
            id: p.id.clone(),
            title: p.name.clone(),
            year: year_of(p.release_info.as_deref()).and_then(|y| i32::try_from(y).ok()),
            release: p.release_info.clone(),
            rating: rating_of(p.imdb_rating.as_deref()).map(|r| r as f32),
            thumb: self.poster_url(&p.id, p.poster.as_deref()),
        }
    }

    pub fn my_list_entries(&self, refresh: bool) -> plx_stremio::model::Result<Vec<MyListEntry>> {
        // the account's saved library is profile-scoped and its in-memory cache was
        // cleared at the switch boundary. Returning the outgoing profile's keys here made the
        // Watchlist ask `/library/metadata/{id}` for rows the new addon set no longer serves. Read
        // only the INCOMING profile's durable mirror; with none stored, answer empty and let the
        // normal read pull fresh after the hold. The durable row is marked stale as it is served so
        // that next read revalidates; `library.cached` is deliberately left alone.
        let hold = self.hold_snapshot();
        if hold.in_flight {
            let pid = hold.profile.to_string();
            let rows = crate::shim_account::load_durable_library(self.store(), &pid);
            crate::shim_account::mark_durable_library_stale(self.store(), &pid);
            return Ok(rows.iter().map(|p| self.my_list_entry(p)).collect());
        }
        let items = self.account.saved_library(refresh)?;
        Ok(items.iter().map(|p| self.my_list_entry(p)).collect())
    }

    /// Set one title's My List membership by the shim's numeric key (the Write half of
    /// [`my_list_entries`](Self::my_list_entries)). The parameter stays the
    /// bare integer `watchlist_io` decodes from a catalog hex
    /// (`rating_key_of_hex -> i64`); the typed key starts at
    /// [`save_my_list_title`](Self::save_my_list_title).
    pub fn set_my_list_saved(
        &self,
        rating_key: i64,
        saved: bool,
    ) -> plx_stremio::model::Result<()> {
        if !self.account.signed_in() {
            return Err(plx_stremio::model::Error::Status(401));
        }
        self.save_my_list_title(RatingKey(rating_key), saved)
    }

    /// The one save/remove path: resolve the key to the account's own id, resolve the metadata the
    /// addon needs, and let the account confirm the new list.
    fn save_my_list_title(&self, rk: RatingKey, saved: bool) -> plx_stremio::model::Result<()> {
        let Some(Ident::Title { type_, id }) = self.keys.ident(rk).or_else(|| synthetic_ident(rk))
        else {
            return Err(plx_stremio::model::Error::Status(404));
        };
        let (saved_type, saved_id) = translate_to_stremio_id(rk)
            .map(|id| {
                (
                    if rk.synthetic_show_tmdb_id().is_some() {
                        "series"
                    } else {
                        "movie"
                    }
                    .to_owned(),
                    id,
                )
            })
            .unwrap_or_else(|| (type_.clone(), id.clone()));
        let client = TmdbClient::from_env();
        let tmdb_id = if saved_type == "series" {
            rk.synthetic_show_tmdb_id()
        } else {
            rk.synthetic_tmdb_id()
        };
        let imdb_id = tmdb_id.and_then(|tmdb_id| {
            client.as_ref().and_then(|client| {
                if saved_type == "series" {
                    client.tv_external_ids(tmdb_id).ok().flatten()
                } else {
                    client.movie_external_ids(tmdb_id).ok().flatten()
                }
            })
        });
        let save_id = imdb_id.as_deref().unwrap_or(&saved_id);
        // A removal needs only the account's own `(type, id)`. It must NOT wait on the add-on
        // metadata cache: that cache is in memory with a six-hour TTL, and the Add that warmed it
        // may be hours old. Requiring a full `Meta` here made a Remove fail with a 404 once the
        // cache had forgotten the title, while the Add (made from the page that had just loaded
        // it) still worked.
        let meta =
            match Self::write_meta(self.meta(&saved_type, save_id), &saved_type, save_id, saved) {
                Some(meta) => meta,
                None => {
                    let (name, poster_path, description, release_info) = if saved_type == "series" {
                        let tmdb_id = rk.synthetic_show_tmdb_id()
                            .ok_or(plx_stremio::model::Error::Status(404))?;
                        let client = client
                            .as_ref()
                            .ok_or(plx_stremio::model::Error::Status(404))?;
                        let details = client.tv_details(tmdb_id)?;
                        (
                            details.show.name,
                            details.show.poster_path,
                            details.show.overview,
                            details.show.first_air_date,
                        )
                    } else {
                        let tmdb_id =
                            rk.synthetic_tmdb_id().ok_or(plx_stremio::model::Error::Status(404))?;
                        let client = client
                            .as_ref()
                            .ok_or(plx_stremio::model::Error::Status(404))?;
                        let details = client.movie_details(tmdb_id)?;
                        (
                            details.movie.title,
                            details.movie.poster_path,
                            details.movie.overview,
                            details.movie.release_date,
                        )
                    };
                    Arc::new(Meta {
                        id: save_id.to_owned(),
                        type_: saved_type.clone(),
                        name,
                        poster: tmdb_image(poster_path.as_deref()),
                        description,
                        release_info: year_of(release_info.as_deref()).map(|year| year.to_string()),
                        ..Meta::default()
                    })
                }
            };
        self.account.set_saved(&meta, saved)
    }

    /// The metadata one My List write hands the account. A removal needs only the account's own
    /// `(type, id)`; the name, poster and description exist to CREATE the row, not to delete it.
    /// An add therefore still requires the cache (or the TMDB fallback), while a removal may go
    /// ahead without it.
    fn write_meta(
        cached: Option<Arc<Meta>>,
        saved_type: &str,
        save_id: &str,
        saved: bool,
    ) -> Option<Arc<Meta>> {
        cached.or_else(|| {
            (!saved).then(|| {
                Arc::new(Meta {
                    id: save_id.to_owned(),
                    type_: saved_type.to_owned(),
                    ..Meta::default()
                })
            })
        })
    }

    #[allow(dead_code)]
    fn saved_hub(&self, count: usize) -> Option<Value> {
        // My List is profile-scoped; keep it empty until the switch hold clears.
        if self.switching_profiles() {
            return None;
        }
        let items = self.account.saved_library(false).ok()?;
        let rows: Vec<_> = items
            .iter()
            .take(count)
            .map(|p| {
                let mut row = self.preview_row(p);
                row["librarySectionTitle"] = json!("");
                row
            })
            .collect();
        if rows.is_empty() {
            return None;
        }
        Some(
            json!({"title":"My List","type":"mixed","hubIdentifier":"movie.recentlyadded.nuvio-list",
            "key":"/hubs/nuvio/list","size":rows.len(),"totalSize":items.len(),"more":items.len()>rows.len(),"Metadata":rows}),
        )
    }

    fn saved_item(&self, req: &Request) -> Response {
        let Some(rk) = req.q("ratingKey").and_then(|v| v.parse().ok()) else {
            return Response::json_status(400, &json!({"error":"invalid title"}));
        };
        let Some(Ident::Title { type_, id }) = self.keys.ident(rk).or_else(|| synthetic_ident(rk))
        else {
            return Response::json_status(400, &json!({"error":"invalid title"}));
        };
        if !self.account.signed_in() {
            return Response::json(&json!({"signedIn":false,"saved":false}));
        }
        let result = (|| {
            if req.method == "POST" {
                let saved = match req.q("saved") {
                    Some("1") => true,
                    Some("0") => false,
                    _ => return Err(plx_stremio::model::Error::Status(400)),
                };
                self.save_my_list_title(rk, saved)?;
            }
            let items = self.account.saved_library(req.method != "POST")?;
            let translated_id = translate_to_stremio_id(rk);
            let imdb_id = if let Some(tmdb_id) = rk.synthetic_show_tmdb_id() {
                TmdbClient::from_env()
                    .and_then(|client| client.tv_external_ids(tmdb_id).ok().flatten())
            } else if let Some(tmdb_id) = rk.synthetic_tmdb_id() {
                TmdbClient::from_env()
                    .and_then(|client| client.movie_external_ids(tmdb_id).ok().flatten())
            } else {
                None
            };
            Ok(items.iter().any(|item| {
                item.type_ == type_
                    && (item.id == id
                        || translated_id
                            .as_ref()
                            .is_some_and(|translated| item.id == *translated)
                        || imdb_id.as_ref().is_some_and(|imdb| item.id == *imdb))
            }))
        })();
        match result {
            Ok(saved) => Response::json(&json!({"signedIn":true,"saved":saved})),
            Err(plx_stremio::model::Error::Status(400)) => {
                Response::json_status(400, &json!({"error":"invalid request"}))
            }
            Err(_) => {
                Response::json_status(503, &json!({"error":"My List could not sync. Try again."}))
            }
        }
    }

    /// `pageable`: Home's hubs use the per-library "recently added" identifier family, the only
    /// one `plx_data::pms` pages past the first window, with an empty `librarySectionTitle` on the
    /// rows so the app keeps the catalog's own title (`hub_title::localized_hub_title` falls back to
    /// it). A section's own hubs must not: there that family is retitled "Recently Added".
    fn catalog_hub(
        self: &Arc<Self>,
        i: usize,
        c: &CatalogInfo,
        count: usize,
        pageable: bool,
        wait: Duration,
    ) -> Value {
        let (rows, total) = self.catalog_range(&c.key, None, None, None, 0, count, wait);
        let series = is_series(&c.type_);
        let rows: Vec<Value> = rows
            .iter()
            .map(|p| {
                let mut r = self.preview_row(p);
                if pageable {
                    r["librarySectionTitle"] = json!("");
                }
                r
            })
            .collect();
        let id = if pageable {
            format!(
                "{}.recentlyadded.nuvio-{i}",
                if series { "show" } else { "movie" }
            )
        } else {
            format!("nuvio.catalog.{i}")
        };
        json!({"title": c.title, "type": if series { "show" } else { "movie" },
               "hubIdentifier": id, "key": format!("/hubs/nuvio/{i}"),
               "more": total > rows.len() as i64, "size": rows.len(), "totalSize": total, "Metadata": rows})
    }

    /// Whether `catalog_hub` for this catalog can answer from cache IMMEDIATELY —
    /// `catalog_range` would not wait on a fill. Conservative: covering this hub's
    /// `count`, or exhausted-and-fresh, in memory; the same in the durable window; or
    /// any switch-hold read (which serves durable rows without ever filling). A stale
    /// partial row is NOT complete: the fill worker it would wait on is the spawn's job.
    fn catalog_hub_cached_complete(&self, c: &CatalogInfo, count: usize) -> bool {
        if self.switching_profiles() {
            return true;
        }
        let entry = {
            let g = self.catalog_state.windows.lock().unwrap_or_else(|e| e.into_inner());
            g.get(&(c.key.clone(), None)).cloned()
        };
        if let Some(entry) = entry {
            let cache = entry.lock().unwrap_or_else(|e| e.into_inner());
            if cache.rows.len() >= count {
                return true;
            }
            if cache.exhausted && !cache.filling && cache.at.elapsed() < CATALOG_TTL {
                return true;
            }
        }
        let ns = self.catalog_state.ns.read().unwrap_or_else(|e| e.into_inner()).clone();
        let durable_key = crate::shim_catalog_cache::CatalogCache::key(&ns, &c.key, None);
        self.catalog_state.durable.get(&durable_key).is_some_and(|answer| {
            answer.rows.len() >= count
                || (answer.exhausted
                    && now_secs().saturating_sub(answer.at) < CATALOG_TTL.as_secs() as i64)
        })
    }

    /// The installed addon set, for the fork-owned shim modules outside this file.
    pub(crate) fn addon_backend(&self) -> &dyn Backend {
        &*self.backend
    }

    /// The probe cache, for the fork-owned shim modules outside this file.
    pub(crate) fn probes(&self) -> &crate::shim_probe::ProbeCache {
        &self.probes
    }

    /// Live TV's open sessions, for the fork-owned shim modules outside this file.
    pub(crate) fn live_sessions(&self) -> &Mutex<crate::shim_livetv::LiveSessions> {
        &self.live
    }

    /// This server's own origin (`http://127.0.0.1:{port}`): a live playlist is rewritten to
    /// point back here, so the player asks this shim for its segments.
    pub(crate) fn origin(&self) -> String {
        format!("http://127.0.0.1:{}", self.cfg.port)
    }

    pub(crate) fn acquire(&self) -> CatalogPermit<'_> {
        let (m, cv) = &self.permits;
        let mut n = m.lock().unwrap_or_else(|e| e.into_inner());
        while *n == 0 {
            n = cv.wait(n).unwrap_or_else(|e| e.into_inner());
        }
        *n -= 1;
        CatalogPermit { shim: self }
    }

    fn release(&self) {
        let (m, cv) = &self.permits;
        *m.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        cv.notify_one();
    }

    /// Catalog hubs in catalog order, fetched with bounded parallelism. Whatever has not answered
    /// within `budget` is left out of THIS answer and keeps fetching into the cache; a hub that
    /// answered with zero rows is dropped, so a shelf that failed to load shows no heading rather
    /// than a bare one (its failure is not cached, so the row returns on the next read).
    ///
    /// `window` is the hub window the client asked for, over the FILTERED list (the list pages by
    /// HUB, `docs/pms-api.md`): only that slice is fetched, and `i` stays the row's position in the
    /// whole filtered list, because that index is what `/hubs/nuvio/{i}` resolves. Ignoring the
    /// window is what made a Recommended page take a minute: the client reads it a window at a
    /// time, and every window used to re-fetch every catalog.
    fn catalog_hubs(
        self: &Arc<Self>,
        list: &[CatalogInfo],
        filter: impl Fn(&CatalogInfo) -> bool,
        count: usize,
        pageable: bool,
        budget: Duration,
        window: Option<(usize, usize)>,
    ) -> (Vec<Value>, usize) {
        let hold = self.hold_snapshot();
        if hold.in_flight && hold.override_catalogs.is_none() {
            // Nothing cached for the incoming profile: building shelves here would either touch
            // the outgoing backend or draw empty headings. `/hubs` holds the request in this case.
            return (Vec::new(), 0);
        }
        let all: Vec<(usize, CatalogInfo)> = list
            .iter()
            .cloned()
            .enumerate()
            .filter(|(_, c)| filter(c))
            .collect();
        let total = all.len();
        let cats: Vec<(usize, CatalogInfo)> = match window {
            Some((start, size)) => all.into_iter().skip(start).take(size).collect(),
            None => all,
        };
        let (tx, rx) = std::sync::mpsc::channel::<(usize, Value)>();
        let mut got: Vec<Option<Value>> = vec![None; cats.len()];
        let mut spawned = 0usize;
        for (pos, (i, c)) in cats.iter().cloned().enumerate() {
            // A catalog whose answer is already complete (in-memory or durable window
            // covering this hub's count, or the switch-hold durable path which never
            // waits) is built inline: the spawned thread would only call the same
            // `catalog_hub` and return at once. Anything else keeps the parallel spawn
            // and the shared budget deadline.
            if self.catalog_hub_cached_complete(&c, count) {
                let wait = budget.saturating_sub(Duration::from_millis(100));
                got[pos] = Some(self.catalog_hub(i, &c, count, pageable, wait));
                continue;
            }
            spawned += 1;
            self.catalog_spawns.fetch_add(1, Ordering::Relaxed);
            let (me, tx) = (self.clone(), tx.clone());
            let _ = std::thread::Builder::new()
                .name("pmsshim-catalog".into())
                .spawn(move || {
                    let _guard = me.worker_guard();
                    // The fill worker takes the parallelism permit; holding one here while the
                    // hub waits on the cache would only starve the fill that has to answer it.
                    // A hair under the receiver's deadline, which still has to build and send.
                    let wait = budget.saturating_sub(Duration::from_millis(100));
                    let hub = me.catalog_hub(i, &c, count, pageable, wait);
                    let _ = tx.send((pos, hub));
                });
        }
        drop(tx);
        let deadline = Instant::now() + budget;
        let mut n = 0;
        while n < spawned {
            let left = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left) {
                Ok((pos, hub)) => {
                    got[pos] = Some(hub);
                    n += 1;
                }
                Err(_) => break,
            }
        }
        // A hub with no rows is a heading over nothing: drop it rather than draw the heading. The
        // failure that produced it is not cached (see `catalog_range`), so the row returns on the
        // next window read instead of blanking a shelf for the catalog's whole TTL.
        (
            got.into_iter()
                .flatten()
                .filter(|h| h["size"].as_u64().unwrap_or(0) > 0)
                .collect(),
            total,
        )
    }

    /// Fill the catalog list and every catalog's first page in the background (boot, or after the
    /// addon set changed), so the first `/hubs` is mostly cache hits.
    pub fn warm(self: &Arc<Self>) {
        let me = self.clone();
        let _ = std::thread::Builder::new()
            .name("pmsshim-warm".into())
            .spawn(move || {
                let _guard = me.worker_guard();
                // speculative addon fan-out. Let the frame thread win the cores
                // whenever they contend — this runs at boot and after every addon toggle.
                plx_base::task::yield_to_frame_thread();
                let _ = me.account.saved_library(false);
                let list = me.catalog_list();
                let _ = me.catalog_hubs(&list, |_| true, 12, true, Duration::from_secs(60), None);
                // `/hubs` gives each catalog 4 s and leaves the late ones out of that answer.
                // A client that already asked may be holding one of those partial answers, so a
                // finished warm is itself a content change worth re-reading.
                me.bump_content();
            });
    }

    /// explicit refresh (Settings ▸ Addons ▸ Sync Addons, unchanged-account path).
    /// Revalidate every catalog from the addons without an addon-set change or a cache wipe of
    /// detail/enrich rows.
    /// The rows the viewer can currently see are put back with an old `at`, so shelves stay painted
    /// while the background fills replace them; catalogs not yet on screen start cold.
    pub fn refresh_catalogs(self: &Arc<Self>) {
        let ns = self.catalog_state.ns.read().unwrap_or_else(|e| e.into_inner()).clone();
        let mut keys: Vec<String> = self
            .catalog_state.windows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .map(|k| crate::shim_catalog_cache::CatalogCache::key(&ns, &k.0, k.1.as_deref()))
            .collect();
        for c in self.catalog_list() {
            keys.push(crate::shim_catalog_cache::CatalogCache::key(&ns, &c.key, None));
        }
        keys.sort();
        keys.dedup();
        for key in keys {
            self.catalog_state.durable.mark_stale(&key);
        }
        // The in-memory entries must also look stale, or `catalog_range` keeps answering from
        // them and never re-seeds (and therefore never revalidates) the marked durable rows.
        for entry in self.catalog_state.windows.lock().unwrap_or_else(|e| e.into_inner()).values() {
            let mut c = entry.lock().unwrap_or_else(|e| e.into_inner());
            c.at = Instant::now() - CATALOG_TTL - Duration::from_secs(1);
            c.retry_at = None;
        }
        self.warm();
    }

    // ---- routing ---------------------------------------------------------------------------

    pub fn handle(self: &Arc<Self>, req: &Request) -> Response {
        // Paths only: a query can carry the token, and part redirects carry credentialed URLs.
        static TRACE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *TRACE.get_or_init(|| std::env::var_os("PMSSHIM_TRACE").is_some()) {
            let t = Instant::now();
            let r = self.route(req);
            eprintln!(
                "pmsshim: {} {} -> {} ({} ms)",
                req.method,
                req.path,
                r.status,
                t.elapsed().as_millis()
            );
            return r;
        }
        self.route(req)
    }

    /// Fork-owned profile management. The Settings screen calls these over the same loopback
    /// server; every account write is a full-roster or full-blob operation, so the pure helpers
    /// validate the payload before any request leaves the box.
    fn nuvio_profiles_route(&self, req: &Request, segs: &[&str]) -> Response {
        match (req.method.as_str(), segs) {
            ("GET", ["nuvio", "profiles"]) => {
                let Some(session) = self.account.session() else {
                    return Response::json_status(503, &json!({"error": "not signed in"}));
                };
                match plx_stremio::nuvio::profiles(&session) {
                    Ok(profiles) => {
                        let catalog = plx_stremio::nuvio::avatar_catalog().unwrap_or_default();
                        let base = plx_stremio::nuvio::config().backend_url;
                        let rows: Vec<Value> = profiles.iter().map(|p|{ json!({
                            "profile_index": p.index,
                            "name": p.name,
                            "uses_primary_addons": p.uses_primary_addons,
                            "avatar_id": p.avatar_id,
                            "avatar_url": shim_profiles::avatar_url(&base, p, &catalog),
                            "avatar_color_hex": p.avatar_color_hex,
                            "pin_enabled": p.pin_enabled,
                            "tv_locked": self.account.pin_locked(p.index),
                        })}).collect();
                        Response::json(&json!({"profiles": rows}))
                    },
                    Err(e) => { crate::shim_account::log_failure("roster", &e);
                        Response::json_status(503, &json!({"error": "Nuvio roster unavailable"})) },
                }
            },
            ("POST", ["nuvio", "profiles"]) => {
                let Some(session) = self.account.session() else {
                    return Response::json_status(503, &json!({"error": "not signed in"}));
                };
                // The body is the documented form; the query form lets the narrow Plex client
                // (whose request API has no body) reach the same validated route.
                let payload: Value = req.q("roster").and_then(|s| serde_json::from_str(s).ok())
                    .unwrap_or_else(|| serde_json::from_slice(&req.body).unwrap_or(Value::Null));
                let Some(edits) = shim_profiles::profile_edits_from_json(&payload) else {
                    return Response::json_status(400, &json!({"error": "invalid profile roster"}));
                };
                match plx_stremio::nuvio::push_profiles(&session, &edits) {
                    Ok(()) => Response::json(&json!({"saved": edits.len()})),
                    Err(e) => { crate::shim_account::log_failure("profile save", &e);
                        Response::json_status(503, &json!({"error": "profiles not saved"})) },
                }
            },
            ("POST", ["nuvio", "profiles", index, "delete"]) => {
                let Some(session) = self.account.session() else {
                    return Response::json_status(503, &json!({"error": "not signed in"}));
                };
                let Some(index) = index.parse::<u32>().ok() else {
                    return Response::json_status(400, &json!({"error": "invalid profile index"}));
                };
                // The seated profile cannot be deleted out from under the session: the shim
                // could reseat its own library context, but the app's session owner would go
                // on answering as the deleted uuid until restart. The Settings page disables
                // the row for the seated slot; this is the same rule at the route, for any
                // other caller.
                if self.account.active_index() == index {
                    return Response::json_status(400, &json!({"error": "cannot delete the profile in use"}));
                }
                match plx_stremio::nuvio::delete_profile(&session, index) {
                    Ok(()) => {
                        let _ = self.account.set_pin(index, None);
                        // Slot-keyed local rows die with the profile: the durable My List
                        // mirror and the local watch rows would otherwise be inherited by
                        // the next occupant of the slot.
                        crate::shim_account::remove_durable_library(self.store(), &index.to_string());
                        self.watch_sync.watch.purge_slot(index);
                        Response::json(&json!({"deleted": index}))
                    },
                    Err(e) => { crate::shim_account::log_failure("profile delete", &e);
                        Response::json_status(400, &json!({"error": "profile not deleted"})) },
                }
            },
            ("GET", ["nuvio", "avatars"]) =>
                match plx_stremio::nuvio::avatar_catalog() {
                    Ok(catalog) => Response::json(&json!({"avatars": catalog.iter().map(|a| json!({
                        "id": a.id, "display_name": a.display_name,
                        "url": plx_stremio::nuvio::avatar_image_url(&plx_stremio::nuvio::config().backend_url, &a.storage_path),
                        "bg_color": a.bg_color, "is_active": a.is_active,
                    })).collect::<Vec<_>>()})),
                    Err(e) => { crate::shim_account::log_failure("avatars", &e);
                        Response::json_status(503, &json!({"error": "avatar catalog unavailable"})) }
            },
            ("GET", ["nuvio", "profile-pin"]) => {
                let index = req.q("index").and_then(|s| s.parse::<u32>().ok()).unwrap_or_else(|| self.account.active_index());
                Response::json(&json!({
                    "index": index,
                    "locked": self.account.pin_locked(index),
                    // A supplied PIN is checked against the verifier we actually hold. The
                    // account's read-only flag is never the authority here.
                    "ok": req.q("pin").is_none_or(|pin| self.account.pin_allows(index, Some(pin))),
                }))
            },
            ("POST", ["nuvio", "profile-pin", "forgot"]) => {
                let index = req.q("index").and_then(|s| s.parse::<u32>().ok()).unwrap_or_else(|| self.account.active_index());
                match self.account.arm_pin_reset(index) {
                    Ok(()) => Response::json(&json!({"armed": index})),
                    Err(e) => Response::json_status(400, &json!({"error": e})),
                }
            },
            ("POST", ["nuvio", "profile-pin"]) => {
                let index = req.q("index").and_then(|s| s.parse::<u32>().ok()).unwrap_or_else(|| self.account.active_index());
                let clear = req.q("clear").is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
                // Changing or removing an existing lock requires the current PIN. Setting the
                // FIRST one is unguarded by design: the parent does it before handing over the
                // remote, and the public API has no PIN to check against.
                if self.account.pin_locked(index) && !self.account.pin_allows(index, req.q("current")) {
                    return Response::json_status(401, &json!({"error": "wrong PIN"}));
                }
                match self.account.set_pin(index, if clear { None } else { req.q("pin") }) {
                    Ok(()) => {
                        // Never log the digits: only which slot changed, so the device log can
                        // prove the clear actually landed.
                        plx_stremio::nuvio::log_account_event(&format!(
                            "nuvio: TV PIN {} for profile {index}", if clear { "cleared" } else { "set" }));
                        Response::json(&json!({"index": index, "locked": self.account.pin_locked(index)}))
                    },
                    Err(e) => Response::json_status(400, &json!({"error": e})),
                }
            },
            _ => Response::json_status(404, &json!({"error": "not available"})),
        }
    }

    fn route(self: &Arc<Self>, req: &Request) -> Response {
        let segs: Vec<&str> = req.path.split('/').filter(|s| !s.is_empty()).collect();
        if let Some(answer) = self.livetv_route(req, &segs) {
            return answer;
        }
        let p = req.path.as_str();
        let tmdb_rating_key = |raw: &str| {
            let tmdb_id = raw.strip_prefix("tmdb:")?.parse::<u64>().ok()?;
            let saved_id = format!("tmdb:{tmdb_id}");
            let type_ = self
                .account
                .saved_library(false)
                .ok()?
                .into_iter()
                .find(|item| item.id == saved_id)?
                .type_;
            Some(RatingKey(
                (if is_series(&type_) {
                    TMDB_SHOW_KEY_BASE
                } else {
                    TMDB_FALLBACK_KEY_BASE
                })
                .0
                + tmdb_id as i64,
            ))
        };
        match (req.method.as_str(), segs.as_slice()) {
            (_, []) | (_, ["identity"]) => Response::json(&container(json!({
                "machineIdentifier": MACHINE_ID, "friendlyName": "Nuvio", "version": "1.41.0.0000-nuvio",
                // No Plex Pass, truthfully: the one Pass-gated surface is the audio DSP
                // (Boost dialog / Normalize loudness), which needs a scanned track this shim
                // never produces. Claiming it drew both rows and "your server needs to scan
                // its sound first" forever.
                "platform": "webOS", "myPlex": false, "myPlexSubscription": false,
            }))),
            // plex.tv: the app's plex.tv base points here; sign-in maps onto the Nuvio account.
            (_, ["api", "v2", rest @ ..]) => {
                // A switch reseats identity before the new addon manifests land. Drop the
                // outgoing profile's cached catalog rows here so Home cannot repaint them in
                // the fetch window; `addons_changed()` still does the full invalidation later.
                if req.method == "POST" && matches!(rest, ["home", "users", _, "switch"]) {
                    self.invalidate_for_profile_switch(rest[2]);
                }
                self.account.handle(req, rest)
            },
            (_, ["api", ..]) => Response::json_status(404, &json!({"error": "no plex.tv here"})),

            (_, ["library", "sections"]) => Response::json(&container(json!({"Directory": [
                {"key": "1", "type": "movie", "title": "Movies", "agent": "tv.plex.agents.movie", "scanner": "Plex Movie", "language": "en-US", "refreshing": false, "allowSync": false},
                {"key": "2", "type": "show", "title": "TV Shows", "agent": "tv.plex.agents.series", "scanner": "Plex TV Series", "language": "en-US", "refreshing": false, "allowSync": false},
            ]}))),
            (_, ["library", "sections", k, rest @ ..]) => {
                self.section(req, k.parse().unwrap_or(0), rest)
            }
            (_, ["library", "metadata", rk]) => {
                if let Some(key) = tmdb_rating_key(rk) {
                    if let Some(row) = self.item(key) {
                        return Response::json(&container(json!({"Metadata": [row]})));
                    }
                }
                if let Ok(key) = rk.parse::<RatingKey>() {
                    if let Some(collection_id) = key.synthetic_collection_id() {
                        let Some(collection) = self.tmdb_collection(collection_id) else {
                            return Response::json_status(
                                503,
                                &container(json!({
                                    "Metadata": [], "error": "This collection is not available."
                                })),
                            );
                        };
                        return Response::json(&container(json!({
                            "Metadata": [self.collection_row(&collection)]
                        })));
                    }
                    if let Some(tmdb_id) = key.synthetic_show_tmdb_id() {
                        let Some(client) = TmdbClient::from_env() else {
                            return Response::json_status(
                                503,
                                &container(json!({
                                    "Metadata": [], "error": "TMDB_API_KEY is not configured"
                                })),
                            );
                        };
                        return match client.tv_details(tmdb_id) {
                            Ok(details) => Response::json(&container(json!({
                                "Metadata": [self.tmdb_show_details_row(&details, key)]
                            }))),
                            Err(error) => Response::json_status(
                                503,
                                &container(json!({
                                    "Metadata": [],
                                    "error": format!("TMDB TV details lookup failed: {error}")
                                })),
                            ),
                        };
                    }
                    if let Some(tmdb_id) = key.synthetic_tmdb_id() {
                        let Some(client) = TmdbClient::from_env() else {
                            return Response::json_status(
                                503,
                                &container(json!({
                                    "Metadata": [], "error": "TMDB_API_KEY is not configured"
                                })),
                            );
                        };
                        return match client.movie_details(tmdb_id) {
                            Ok(details) => {
                                // Clicking a Related (or any synthetic) movie opens this
                                // branch: start the addon stream fetch now, in the background,
                                // so the Streams picker finds it already running — the same
                                // slot `/nuvio/streams` polls and `item_probed` fills `Media`
                                // from. Non-blocking (`slot()` never waits on addons), and
                                // deduped by the slot map + `STREAM_TTL`.
                                self.warm_synthetic_streams(key);
                                let row = self.tmdb_details_row(&details, key);
                                // Same background marker warm as an addon movie's
                                // detail open (see `item_probed_warm`): this branch
                                // never reaches it, and a Related-movie play would
                                // otherwise fetch IntroDB/SkipDB cold at play time.
                                if let Some(ident) = synthetic_ident(key) {
                                    let duration_ms =
                                        row["duration"].as_i64().unwrap_or(0);
                                    self.warm_markers_background(&ident, duration_ms);
                                }
                                Response::json(&container(json!({
                                    "Metadata": [row]
                                })))
                            }
                            Err(error) => Response::json_status(
                                503,
                                &container(json!({
                                    "Metadata": [],
                                    "error": format!("TMDB movie details lookup failed: {error}")
                                })),
                            ),
                        };
                    }
                }
                let rows_at = Instant::now();
                let mut streams_wait = Duration::ZERO;
                // A CSV is a LISTING: the cards the shim handed out for a row the page released.
                // Answer it from the cards already built; only a key the shim has never shown falls
                // back to the addon. Resolving all 12 through addon `meta` + TMDB took ~9 s per row,
                // and the page reads rows one at a time.
                let listing = rk.contains(',');
                // A CSV caption batch indexes the credit rows once instead of scanning
                // them per key; a single-key read keeps `person_row`'s direct path.
                let person_index = if listing { self.person_rows_index() } else { std::collections::HashMap::new() };
                let mut rows: Vec<Value> = rk
                    .split(',')
                    .filter_map(|x| x.parse::<RatingKey>().ok())
                    .filter_map(|k| {
                        if listing {
                            if let Some(card) = self.handoff_state
                                .cards
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .get(&k)
                                .cloned()
                            {
                                return Some(card);
                            }
                        }
                        match person_index.get(&k).cloned().or_else(|| self.person_row(k)) {
                            Some(row) => Some(row),
                            // A CSV listing batch (`listing`) is captions for a shelf, not
                            // thirty detail opens: it must not warm streams/subs/IntroDB
                            // per title. A single-key read is a detail open and warms.
                            None => self.item_probed_warm(k, None, !listing).map(|(row, _, wait)| {
                                streams_wait += wait;
                                row
                            }),
                        }
                    })
                    .collect();
                if rows.is_empty() {
                    return Response::json_status(404, &container(json!({"Metadata": []})));
                }
                let meta_elapsed = rows_at.elapsed();
                let enrich_at = Instant::now();
                // A listing's cards are drawn as they are; the TMDB enrichment is for a DETAIL page,
                // and paying it per card is the other half of the same minute.
                if !listing {
                    for row in &mut rows {
                        if let Some(key) = row["ratingKey"]
                            .as_str()
                            .and_then(|value| value.parse().ok())
                        {
                            self.enrich_row(key, row);
                        }
                    }
                }
                let tmdb_elapsed = enrich_at.elapsed();
                // A show's detail GET asks `includeOnDeck=1`. Publish the episode the watch table
                // says is next, so the page opens on its season instead of always season 1. Only a
                // single-key read of a known show: a CSV is a listing and a synthetic TMDB show has
                // no addon episodes to nominate.
                if !listing && rows.len() == 1 {
                    if let Ok(key) = rk.parse::<RatingKey>() {
                        if let Some(Ident::Title { type_, id }) = self.keys.ident(key) {
                            if is_series(&type_) {
                                if let Some(m) = self.meta(&type_, &id) {
                                    if let Some(deck) = self.on_deck_row(key, &m) {
                                        rows[0]["OnDeck"] = json!({"Metadata": deck});
                                    }
                                }
                            }
                        }
                    }
                }
                // One identity for the picture the card showed: the app paints the row it was
                // opened from first and the item's own row when the read lands, so both must name
                // the picture the same way (a stamped PMS path, not the addon's absolute URL).
                if !listing {
                    for row in &mut rows {
                        self.stamp_pms_rows(row);
                    }
                }
                // Stage 0's split, on the shim's side of the loopback: the app's own `detail:`
                // line times the whole GET it made, which cannot say whether the shim spent it
                // fetching addon meta, waiting on a stream slot, or enriching from TMDB. One key
                // in the URL is a detail read; a CSV is a listing and has no single split.
                if let Ok(key) = rk.parse::<RatingKey>() {
                    plx_base::eventlog::log(&format!(
                        "detail: shim rk={key} meta_ms={} streams_ms={} tmdb_ms={} total_ms={}",
                        meta_elapsed.saturating_sub(streams_wait).as_millis(),
                        streams_wait.as_millis(),
                        tmdb_elapsed.as_millis(),
                        (meta_elapsed + tmdb_elapsed).as_millis(),
                    ));
                }
                Response::json(&container(json!({"Metadata": rows})))
            }
            (_, ["library", "metadata", rk, "children"]) => {
                let key = rk.parse().ok().or_else(|| tmdb_rating_key(rk)).unwrap_or(RatingKey(0));
                let mut body = json!({"Metadata": self.children(key)});
                self.stamp_pms_rows(&mut body);
                Response::json(&container(body))
            }
            (_, ["library", "metadata", rk, "allLeaves"]) => {
                let mut body = json!({"Metadata": self.leaves(rk.parse().unwrap_or(RatingKey(0)))});
                self.stamp_pms_rows(&mut body);
                Response::json(&container(body))
            }
            (_, ["library", "metadata", rk, "related"]) => {
                let key = rk
                    .parse()
                    .ok()
                    .or_else(|| tmdb_rating_key(rk))
                    .unwrap_or(RatingKey(-1));
                self.related_hub(key)
            }
            (_, ["library", "metadata", rk, "trailer"]) =>{ self.trailer_single_response(rk, false).0}
            (_, ["library", "metadata", rk, "extras"]) => {
                let (response, candidates) = self.trailer_single_response(rk, true);
                // The screen autoplays the first tile after its dwell; resolve
                // it while the page paints instead of on the click. The
                // candidate list is the one the shelf above was built from.
                if let (Ok(parent), Some(candidates)) = (rk.parse::<RatingKey>(), &candidates) {
                    self.prefetch_trailer(parent, candidates);
                }
                response
            }
            // The player's Subtitles → Search page (`docs/pms-api.md` §8): candidates from the
            // builtin OpenSubtitles v3 addon, and the install that makes one a sidecar.
            ("GET", ["library", "metadata", rk, "subtitles"]) => self.subtitle_search(rk, req),
            ("PUT", ["library", "metadata", rk, "subtitles"]) => self.subtitle_install(rk, req),
            (_, ["library", "metadata", _, ..]) => ok_empty(),
            ("PUT", ["library", "parts", pid, ..]) => self.select_part(pid.parse().unwrap_or(-1)),
            (_, ["library", "parts", pid, ..]) =>{ self.part_req(pid.parse().unwrap_or(-1), Some(req))}
            (_, ["library", "streams", sid]) => {
                self.subtitle(sid.split('.').next().unwrap_or("").parse().unwrap_or(-1))
            }
            // A Cast & Crew headshot's person page reads its two shelves from
            // `/library/people/{personId}/media`. A TMDB person is addressed by a synthetic key and
            // the filmography is the answer; any other id is a library person this shim has never
            // had, which is an empty container — an answer, not an error.
            (_, ["library", "people", id, "media"]) => {
                let rows = id
                    .parse()
                    .ok()
                    .and_then(|rk: RatingKey| rk.synthetic_person_id())
                    .and_then(|person_id| {
                        let credits = TmdbClient::from_env()?.person_credits(person_id).ok()?;
                        Some(self.person_credit_rows(person_id, &credits))
                    })
                    .unwrap_or_default();
                Response::json(&container(json!({"Metadata": rows})))
            }
            // The person page's two GLOBAL reads. On a real PMS they are plex.tv Discover calls
            // keyed by the cast row's `tagKey`; under Nuvio the app's Discover base IS this shim
            // (`account::discover` follows the installed local server), so the shim answers them
            // from TMDB under the synthetic `nuvio-person-<id>` guid it stamped on every headshot.
            (_, ["library", "people", guid, "credits"]) => self.person_career_page(guid),
            (_, ["library", "people", guid]) => self.person_profile_page(guid),
            (_, ["library", "collections", rk, "children"]) => {
                let collection = rk
                    .parse()
                    .ok()
                    .and_then(|rk: RatingKey| rk.synthetic_collection_id())
                    .and_then(|id| self.tmdb_collection(id));
                let Some(collection) = collection else {
                    return Response::json_status(
                        404,
                        &container(
                            json!({"Metadata": [], "error": "This collection is not available."}),
                        ),
                    );
                };
                let (start, size) = page_params(req);
                Response::json(&self.collection_children(&collection, start, size.unwrap_or(60)))
            }
            (_, ["library", "collections", ..]) | (_, ["library", "people", ..]) => {
                Response::json(&container(json!({"Metadata": []})))
            }

            (_, ["hubs"]) | (_, ["hubs", "promoted"]) => {
                // with no cached shelves for the incoming profile, staying in
                // flight keeps Home in Loading instead of landing a successful empty answer as
                // "Nothing on this server yet". The switch response itself is already sent.
                self.await_switch_hold_for_hubs();
                let count = req
                    .q("count")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(12usize)
                    .clamp(1, 50);
                // The list pages BY HUB, so the window has to be honoured here too (see
                // `catalog_hubs`); Continue Watching is the list's first hub, as on a real PMS.
                let (start, size) = page_params(req);
                let size = size.unwrap_or(usize::MAX).max(1);
                let skip_cw = req.q("excludeContinueWatching") == Some("1");
                let mut hubs = Vec::new();
                if start == 0 && !skip_cw {
                    hubs.push(self.continue_hub(count, None));
                }
                // Home rows come from the same numbered list `/hubs/nuvio/{i}` pages, filtered to
                // the Home-eligible catalogs: a row's index must name the catalog it previewed.
                let home = self.catalog_list();
                let browse = self.all_catalogs();
                let lead = usize::from(!skip_cw);
                let (rows, total) = self.catalog_hubs(
                    &browse,
                    |c| home.iter().any(|h| h.key == c.key),
                    count,
                    true,
                    HUBS_BUDGET,
                    Some((start.saturating_sub(lead), size.saturating_sub(hubs.len()))),
                );
                hubs.extend(rows);
                let mut body = json!({
                    "Hub": hubs, "offset": start, "totalSize": total + lead,
                });
                self.stamp_hubs_body(&mut body);
                Response::json(&container(body))
            }
            (_, ["hubs", "continueWatching"]) => {
                let count = req
                    .q("count")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(12usize);
                let mut body = json!({"Hub": [self.continue_hub(count, None)]});
                self.stamp_hubs_body(&mut body);
                Response::json(&container(body))
            }
            (_, ["hubs", "continueWatching", "items"]) => {
                let (start, size) = page_params(req);
                self.continue_watching_items(start, size.unwrap_or(12), None)
            }
            // The per-section deck's own listing key (see `continue_hub`): the
            // Recommended page pages a section's Continue Watching shelf through it.
            (_, ["hubs", "sections", k, "continueWatching", "items"]) => {
                let section: i64 = k.parse().unwrap_or(0);
                let (start, size) = page_params(req);
                self.continue_watching_items(start, size.unwrap_or(12), Some(section))
            }
            (_, ["hubs", "home", "recentlyAdded"]) => {
                let section = if req.q("type") == Some("2") || req.q("type") == Some("4") {
                    SECTION_SHOWS
                } else {
                    SECTION_MOVIES
                };
                let (start, size) = page_params(req);
                self.catalog_listing(
                    self.first_catalog(section),
                    None,
                    None,
                    start,
                    size.unwrap_or(12),
                    None,
                )
            }
            (_, ["hubs", "sections", k]) => {
                let section: i64 = k.parse().unwrap_or(0);
                let count = req
                    .q("count")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(12usize)
                    .clamp(1, 50);
                // Pages BY HUB (docs/pms-api.md): a window here is a window of rows, and ignoring
                // it made every window re-fetch every catalog — a minute on a Recommended page.
                let (start, size) = page_params(req);
                let size = size.unwrap_or(usize::MAX).max(1);
                let mut hubs = Vec::new();
                if start == 0 {
                    hubs.push(self.continue_hub(count, Some(section)));
                }
                // Recommended rows use the full browse list (the Library selector already shows
                // them under catalogKey) — not home_catalogs(), which hides showInHome:false.
                let browse_list = self.all_catalogs();
                let (rows, total) = self.catalog_hubs(
                    &browse_list,
                    |c| (section == SECTION_SHOWS) == is_series(&c.type_),
                    count,
                    false,
                    HUBS_BUDGET,
                    Some((start.saturating_sub(1), size.saturating_sub(hubs.len()))),
                );
                hubs.extend(rows);
                let mut body = json!({
                    "Hub": hubs, "offset": start, "totalSize": total + 1,
                });
                self.stamp_hubs_body(&mut body);
                Response::json(&container(body))
            }
            (_, ["hubs", "nuvio", "list"]) => {
                let (start, size) = page_params(req);
                // this is the paged My List route the Watchlist reads directly, so
                // it needs the same profile-switch gate as `my_list_entries()`. Paint the incoming
                // profile's durable rows only; with none stored, answer empty so the normal read
                // pulls fresh after the hold. The row is marked stale as it is served.
                let hold = self.hold_snapshot();
                if hold.in_flight {
                    let pid = hold.profile.to_string();
                    let items = crate::shim_account::load_durable_library(self.store(), &pid);
                    crate::shim_account::mark_durable_library_stale(self.store(), &pid);
                    let rows: Vec<_> = items
                        .iter()
                        .skip(start)
                        .take(size.unwrap_or(50))
                        .map(|p| self.preview_row(p))
                        .collect();
                    return Response::json(&container(
                        json!({"Metadata": rows, "totalSize": items.len(), "offset": start}),
                    ));
                }
                // A read only paints the list; it must not re-pull the account before Home can
                // paint. `saved_library(false)` serves the durable mirror and revalidates on a
                // worker, and a confirmed add/remove has already refreshed the in-memory rows.
                match self.account.saved_library(false) {
                    Ok(items) => {
                        let rows: Vec<_> = items
                            .iter()
                            .skip(start)
                            .take(size.unwrap_or(50))
                            .map(|p| self.preview_row(p))
                            .collect();
                        Response::json(&container(
                            json!({"Metadata":rows,"totalSize":items.len(),"offset":start}),
                        ))
                    }
                    Err(_) => Response::json_status(
                        503,
                        &container(json!({"error":"My List is unavailable"})),
                    ),
                }
            }
            ("GET" | "POST", ["nuvio", "library"]) => self.saved_item(req),
            // Expose checked sign-out; session sign-out in plx_session remains separate.
            ("POST", ["nuvio", "sign-out"]) => match self.account.sign_out() {
                Ok(()) => Response::json(&json!({"ok": true})),
                Err(error) => Response::json_status(500, &json!({"ok": false, "error": error})),
            },
            // Fork-owned profile management (Settings). Kept beside the other /nuvio routes.
            (_, ["nuvio", "profiles"]) => self.nuvio_profiles_route(req, &["nuvio", "profiles"]),
            (_, ["nuvio", "profiles", i, "delete"]) =>{
                self.nuvio_profiles_route(req, &["nuvio", "profiles", i, "delete"])}
            (_, ["nuvio", "avatars"]) => self.nuvio_profiles_route(req, &["nuvio", "avatars"]),
            (_, ["nuvio", "profile-pin", "forgot"]) =>{
                self.nuvio_profiles_route(req, &["nuvio", "profile-pin", "forgot"])}
            (_, ["nuvio", "profile-pin"]) =>{ self.nuvio_profiles_route(req, &["nuvio", "profile-pin"])}
            (_, ["hubs", "nuvio", i]) => {
                let (start, size) = page_params(req);
                let cat = i
                    .parse::<usize>()
                    .ok()
                    .and_then(|i| self.all_catalogs().into_iter().nth(i));
                self.catalog_listing(cat, None, None, start, size.unwrap_or(50), None)
            }
            (_, ["hubs", "search"]) => self.search(
                req.q("query").unwrap_or(""),
                req.q("limit").and_then(|v| v.parse().ok()).unwrap_or(10),
            ),
            // Search's "see more" tail pages THIS route because a hub's window pages hubs, not
            // rows. It checks the echoed offset, so an empty container without one fails forever.
            (_, ["library", "search"]) => self.typed_search(req),

            (_, ["photo", ":", "transcode"]) => self.photo(req),
            // A real PMS pushes library/playback changes over SSE. The shim has no live session
            // table or streaming transport; a 4xx lets the client park the feed instead of
            // reconnecting forever against an empty 200.
            (_, [":", "eventsource", "notifications"]) => Response::json_status(
                404,
                &json!({"error": "notifications are not available on this server"}),
            ),

            (_, [":", "timeline"]) | (_, [":", "progress"]) => {
                let rk = req
                    .q("ratingKey")
                    .and_then(|v| v.parse().ok())
                    .or_else(|| req.q("key").and_then(trailing_key));
                let time: Option<i64> = req.q("time").and_then(|v| v.parse().ok());
                if let (Some(rk), Some(t)) = (rk, time) {
                    let dur = req.q("duration").and_then(|v| v.parse().ok()).unwrap_or(0);
                    let state = req.q("state").unwrap_or("playing").to_string();
                    if t > 0 && state != "stopped" || state == "stopped" && t > 0 {
                        // The row snapshot may need a meta fetch: never on the reporting
                        // request. One worker, latest-wins per ratingKey — and this
                        // response still does not wait for the work, as before.
                        self.submit_timeline(rk, t, dur, state);
                    }
                }
                ok_empty()
            }
            (_, [":", "scrobble"]) | (_, [":", "unscrobble"]) => {
                if let Some(rk) = req
                    .q("key")
                    .and_then(trailing_key)
                    .or_else(|| req.q("ratingKey").and_then(|v| v.parse().ok()))
                {
                    // Collect every key first, then scrobble in ONE locked
                    // pass with ONE durable write: marking a show/season
                    // watched used to rewrite the whole watch file once per
                    // episode.
                    let mut keys = vec![rk];
                    if let Some(Ident::Title { type_, id }) = self
                        .keys
                        .ident(rk)
                        .filter(|i| matches!(i, Ident::Title { type_, .. } if is_series(type_)))
                    {
                        // Marking a show watched marks every episode.
                        if let Some(m) = self.meta(&type_, &id) {
                            for (_, _, v) in episodes_of(&m) {
                                keys.push(self.episode_key(&id, &v.id));
                            }
                        }
                    }
                    if let Some(Ident::Season { series, n }) = self.keys.ident(rk) {
                        if let Some((_, m)) = self.series_of(&series) {
                            for (_, _, v) in episodes_of(&m).into_iter().filter(|(s, _, _)| *s == n)
                            {
                                keys.push(self.episode_key(&series, &v.id));
                            }
                        }
                    }
                    let watched = p == "/:/scrobble";
                    self.watch_sync.watch.scrobble_many(&keys, watched);
                    // Mirror the manual mark to the account's watched history
                    // (per leaf key, from the identity the progress push binds).
                    // The local scrobble already landed; a failed mirror queues
                    // in the watch outbox for a later drain.
                    self.push_watched_state(&keys, watched);
                }
                ok_empty()
            }
            (_, ["actions", "removeFromContinueWatching"]) => {
                if let Some(rk) = req.q("ratingKey").and_then(|v| v.parse().ok()) {
                    self.watch_sync.watch.clear_progress(rk);
                    // Delete the account's resume point outright. The local
                    // clear and its tombstone stamp stand regardless of the
                    // outcome (a failed delete queues in the watch outbox), and
                    // the tombstone beats the pre-removal push if it did not land.
                    self.delete_account_progress(rk);
                }
                ok_empty()
            }
            (_, ["playQueues"]) => self.play_queue(req),
            // The player reads this window only when the created queue opened ON the selected row:
            // answering it from the queue the POST just built is what gives Previous its rows.
            (_, ["playQueues", id]) => self.play_queue_window(req, id),
            (_, ["video", ":", "transcode", "universal", "decision"]) => self.decision(req),
            (_, ["video", ":", "transcode", "universal", "start", ..])
            | (_, ["video", ":", "transcode", "universal", "start.m3u8"]) => Response::bytes(
                404,
                "text/plain",
                b"no transcoder: streams play direct".to_vec(),
            ),
            (_, ["video", ..]) | (_, ["status", ..]) => ok_empty(),

            (_, ["nuvio", "streams"]) => {
                let rk = req
                    .q("ratingKey")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(RatingKey(-1));
                // A synthetic related key has no ident of its own: addons know the title as
                // `tmdb:<id>`, which is also the id the subtitles are asked for.
                let Some(ident) = self.keys.ident(rk).or_else(|| synthetic_ident(rk)) else {
                    return Response::not_found();
                };
                // An episode click reaches this poll when the source picker opens:
                // warm that episode's crowd markers in the background NOW, so the
                // play that follows the pick reads settled hits (or joins the flight
                // inside its marker deadline) instead of fetching cold at play time.
                // Deduped inside `warm_markers_background` (settled or already in
                // flight), so the repeat polls are no-ops after the first.
                if matches!(ident, Ident::Episode { .. }) {
                    let duration_ms =
                        self.row(rk).and_then(|r| r["duration"].as_i64()).unwrap_or(0);
                    self.warm_markers_background(&ident, duration_ms);
                }
                // `done` from `ranked` is authoritative: it is true when there is nothing to ask an
                // addon for (a related show has no episode yet, or no slot could be started). The
                // slot map cannot answer that — an absent slot must NOT read as "still loading".
                // The picker polls this route while addon workers report batches. Never wait here:
                // return the streams cached so far and let the next poll observe later addons.
                // An explicit Retry drops the slot and starts a fresh fan-out now, bypassing the
                // fault backoff. It is a viewer action, never an automatic poll behaviour.
                if req.q("retry").is_some_and(|v| v == "1") {
                    self.retry_streams(rk);
                }
                let Ranked { streams: ranked, subs, done, subs_done, subs_faulted, faulted, failed, retry_after_ms } =
                    self.ranked(rk, &ident, None, Duration::ZERO, false);
                // The sidecars ride the same answer: a play that starts before the subtitle addons
                // finish (the deck's straight-to-player press) gets the late ones from the poll
                // that reads this route instead of never seeing them. `complete` speaks only for
                // the streams — the play-start poll stops on BOTH flags, because subtitle addons
                // routinely answer seconds after the last stream. A fault is reported separately:
                // an empty list from a dead addon is NOT the same as a title with no streams.
                Response::json(&json!({"ratingKey": rk.0, "complete": done,
                    "subtitlesComplete": subs_done, "subtitlesFaulted": subs_faulted,
                    "faulted": faulted, "failed": failed, "retryAfterMs": retry_after_ms,
                    "streams": ranked.iter().map(|(i, c)| shim_media::summary_json(*i, c)).collect::<Vec<_>>(),
                    "subtitles": subs.iter().map(|s| json!({
                        "id": s.id, "lang": s.lang, "title": s.title, "selected": s.selected
                    })).collect::<Vec<_>>()}))
            }
            (_, ["nuvio", "select"]) => {
                let rk = req
                    .q("ratingKey")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(RatingKey(-1));
                let idx: Option<usize> = req.q("index").and_then(|v| v.parse().ok());
                match (
                    self.stream_state.streams
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(&rk),
                    idx,
                ) {
                    (Some(slot), Some(i)) => {
                        let mut state = slot.state.lock().unwrap_or_else(|e| e.into_inner());
                        if i >= state.streams.len() {
                            return Response::json_status(404, &json!({"ok": false}));
                        }
                        state.selected = Some(i);
                        Response::json(&json!({"ok": true}))
                    }
                    _ => Response::json_status(404, &json!({"ok": false})),
                }
            }
            (_, ["nuvio", "warm"]) => self.warm_torrent(req),
            _ => {
                // An unmatched PMS route is not a successful empty PMS answer.
                // Known intentionally-empty routes remain explicit above; never let a typo or an
                // upstream feature this shim doesn't implement masquerade as "no data".
                plx_base::eventlog::log(&format!("pmsshim: unhandled {} {}", req.method, req.path));
                Response::not_found()
            }
        }
    }

    /// Open the remembered torrent for `ratingKey` now, so the engine restores its
    /// kept swarm (metadata + saved peers) and dials them BEFORE the viewer presses
    /// Play. No stream, no file priorities, no payload: the win is the connection
    /// set, which is what a cold resume spends its first seconds on.
    ///
    /// Silent (200, `ok: false`) for a title with no resume point, no remembered
    /// source, or a non-torrent source — a debrid link has no swarm to warm. The
    /// engine call runs on its own thread: `open` takes the engine mutex, and the
    /// shim's request thread must never wait behind the event loop.
    fn warm_torrent(&self, req: &Request) -> Response {
        let rk = req
            .q("ratingKey")
            .and_then(|v| v.parse().ok())
            .unwrap_or(RatingKey(-1));
        Response::json(&json!({"ok": self.warm_remembered_torrent(rk)}))
    }

    /// best-effort open of the torrent remembered for a resume point, so the
    /// engine restores its kept swarm (metadata + saved peers) and starts dialling BEFORE Play.
    /// Shared by the `/nuvio/warm` endpoint and the detail read, which is the page a viewer
    /// resumes from. Silent for a title with no resume point, no remembered torrent, or a
    /// non-torrent source; the engine call runs on its own thread because `open` takes the engine
    /// mutex and neither the shim's request thread nor the loop may wait behind it.
    fn warm_remembered_torrent(&self, rk: RatingKey) -> bool {
        if rk.0 < 0 || !self.p2p_enabled() {
            return false;
        }
        let watch = self.watch_sync.watch.get(rk);
        if watch.offset_ms <= 0 {
            return false;
        }
        let Some(hash) = watch.last_stream.and_then(|last| last.info_hash) else {
            return false;
        };
        if hash.len() != 40 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return false;
        }
        let ih = hash.to_ascii_lowercase();
        let tag = ih[..12].to_string();
        // Every call spawns — the v0.1.2 behaviour, restored. The Dec 9
        // once-per-process dedup claim broke cold resume: player exit stops
        // the engine and removes every torrent (`stop_background`), so the
        // claim outlived its swarm and every later detail read skipped the
        // spawn over a closed engine, reopening the torrent only at click
        // time with peers still dialling (dev-set log: one `sbengine: warm`
        // line against three `engine stopped` lines). An engine `open` on
        // an already-warming swarm is a cheap no-op; the spawn per read is
        // the price of the swarm being dialled before Play.
        #[cfg(test)]
        self.torrent_warm_state.torrent_warm_spawns
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let guard = self.worker_guard();
        let spawned = std::thread::Builder::new()
            .name("p2p-warm".into())
            .spawn(move || {
                let _guard = guard;
                // speculative swarm warm has no deadline; the presenting frame
                // does. Same policy as the shim's request and poster workers.
                plx_base::task::yield_to_frame_thread();
                let ok = plx_stremio::sbengine::warm(&ih);
                plx_base::eventlog::log(&format!(
                    "sbengine: warm {tag} — {}",
                    if ok {
                        "swarm opened (no stream, no payload)"
                    } else {
                        "engine refused"
                    }
                ));
            });
        spawned.is_ok()
    }

    fn catalog_listing(
        self: &Arc<Self>,
        cat: Option<CatalogInfo>,
        genre: Option<&str>,
        sort: Option<(CatalogSort, bool)>,
        start: usize,
        size: usize,
        added_at_min: Option<u64>,
    ) -> Response {
        let Some(cat) = cat else {
            return Response::json(&container(
                json!({"Metadata": [], "totalSize": 0, "offset": start}),
            ));
        };
        // The Filter menu offers the catalog's own genres plus TMDB's; a value the addon does not
        // declare is filtered in memory from the fetched rows, so a TMDB baseline genre works even
        // when the catalog has no `genre` extra at all.
        let all = merged_genres(&cat.genres, is_series(&cat.type_));
        let wanted = genre
            .map(|g| resolve_genre(&all, g))
            .filter(|g| !g.is_empty());
        // A declared genre is forwarded under the addon's OWN spelling; anything else (the TMDB
        // baseline included) is matched against the fetched rows here.
        let native = wanted.and_then(|g| cat.genres.iter().find(|have| genre_matches(have, g)));
        let (fetch_genre, match_genre) = match native {
            Some(name) => (Some(name.as_str()), None),
            None => (None, wanted),
        };
        let page_size = if size == usize::MAX { usize::MAX } else { size.min(200) };
        let (rows, total) = if let Some(min_added_at) = added_at_min {
            // Date-band probes need `addedAt>=...` filtering before paging; filtering a page
            // would undercount `totalSize` and hide trusted bands.
            let (all_rows, _) = self.catalog_range(
                &cat.key,
                fetch_genre,
                match_genre,
                sort,
                0,
                usize::MAX,
                self.cfg.catalog_wait,
            );
            let filtered: Vec<MetaPreview> = all_rows
                .into_iter()
                .filter(|p|{ added_at_min_keeps(Some(min_added_at), first_seen_added_at(self.store(), p))})
                .collect();
            let total = filtered.len() as i64;
            let rows = filtered
                .into_iter()
                .skip(start)
                .take(page_size)
                .collect::<Vec<_>>();
            (rows, total)
        } else {
            self.catalog_range(
                &cat.key,
                fetch_genre,
                match_genre,
                sort,
                start,
                page_size,
                self.cfg.catalog_wait,
            )
        };
        let rows: Vec<Value> = rows.iter().map(|p| self.preview_row(p)).collect();
        Response::json(&container(
            json!({"Metadata": rows, "totalSize": total, "offset": start}),
        ))
    }

    fn section(self: &Arc<Self>, req: &Request, k: i64, rest: &[&str]) -> Response {
        if k != SECTION_MOVIES && k != SECTION_SHOWS {
            return Response::json_status(404, &container(json!({})));
        }
        match rest {
            ["all"] | ["recentlyAdded"] | ["newest"] => {
                let (start, size) = page_params(req);
                let genre = req.q("genre").filter(|g| !g.is_empty());
                let sort = parse_catalog_sort(req.q("sort"));
                // A request that NAMED a catalog gets that catalog: the choice IS the order, and
                // the Sort menu only reorders within it (Popularity is the catalog's own order).
                // Rewriting the catalog from the sort here is what made every page past the first
                // one revert to Popular Movies: the client sends `?catalog=<key>&sort=popularity`
                // on the pages it fetches after the landing taught it the menu.
                //
                // Without a named catalog (a listing the selector never reached), Cinemeta does
                // not honour `?sort=`; instead it exposes dedicated catalogs for each ordering
                // ("top" = Popular, "imdbRating" = Top Rated). Map the Sort dropdown to those
                // catalogs so the addon's own ranking is used, and never forward `sort` to the
                // addon URL (catalog_page does not send it). "Release Date" has no clean catalog
                // mapping without a concrete year, so it keeps the "top" catalog and is sorted in
                // memory by the panic-free comparator above.
                let named_catalog = req.q("catalog").filter(|key| !key.is_empty());
                let (cat, sort) = if named_catalog.is_some() {
                    (self.section_catalog(req, k), sort)
                } else if let Some((kind, _)) = sort {
                    let target_id = match kind {
                        CatalogSort::Popularity => Some("top"),
                        CatalogSort::Rating => Some("imdbRating"),
                        _ => None,
                    };
                    if let Some(id) = target_id {
                        if let Some(c) = self
                            .section_catalogs(k)
                            .into_iter()
                            .find(|c| c.key.split('/').last() == Some(id))
                        {
                            (Some(c), None)
                        } else {
                            (self.section_catalog(req, k), Some((kind, true)))
                        }
                    } else {
                        (self.section_catalog(req, k), sort)
                    }
                } else {
                    (self.section_catalog(req, k), sort)
                };
                // Preserve the original requested direction when we fell back to in-memory sorting.
                let sort = match (sort, parse_catalog_sort(req.q("sort"))) {
                    (Some((k, _)), Some((_, desc))) => Some((k, desc)),
                    (other, _) => other,
                };
                let unwatched = req.q("unwatched").as_deref() == Some("1");
                // PMS's show filter is distinct from `unwatched`: `unwatchedLeaves=1`
                // means at least one episode remains, not that the show itself was never opened.
                let unwatched_leaves = req.q("unwatchedLeaves").as_deref() == Some("1");
                let filtering_unwatched = unwatched || unwatched_leaves;
                // Library date bands probe `addedAt>=...`; apply it before paging so `totalSize`
                // describes the filtered listing. `addedAt` is local first-seen, not source addedAt.
                let added_at_min = req.q("addedAt>=").or_else(|| req.q("addedAt>>=")).and_then(|v| v.parse::<u64>().ok());
                // The filter the shim itself advertises must actually narrow the grid. Fetch a
                // wider window from the start, drop watched rows, then hand back the requested page
                // with a total that describes what is left.
                let (fetch_start, fetch_size) = if filtering_unwatched {
                    // Filter before paging and compute `totalSize` over the whole filtered listing,
                    // not merely the first 200 rows.
                    (0usize, usize::MAX)
                } else {
                    (start, size.unwrap_or(60))
                };
                let mut resp = self.catalog_listing(
                    cat.clone(),
                    genre,
                    sort,
                    fetch_start,
                    fetch_size,
                    added_at_min,
                );
                if req.q("includeMeta") == Some("1") {
                    if let Ok(mut v) = serde_json::from_slice::<Value>(&resp.body) {
                        let catalogs = self.section_catalogs(k);
                        let active = cat.as_ref().map(|c| c.key.as_str());
                        let types: Vec<Value> = if catalogs.is_empty() {
                            let kind = if k == SECTION_SHOWS { "show" } else { "movie" };
                            vec![json!({"key": format!("/library/sections/{k}/all"),
                                "type": kind, "title": kind, "active": true,
                                "Sort": sort_entries_for(None)})]
                        } else {
                            catalogs
                                .iter()
                                .map(|c| {
                                    let listing = format!(
                                        "/library/sections/{k}/all?catalog={}",
                                        pct_encode(&c.key)
                                    );
                                    json!({
                                        "key": listing,
                                        "type": if k == SECTION_SHOWS { "show" } else { "movie" },
                                        "catalogKey": c.key,
                                        "title": c.title,
                                        "active": active == Some(c.key.as_str()),
                                        "Sort": sort_entries_for(c.key.split('/').next())
                                    })
                                })
                                .collect()
                        };
                        v["MediaContainer"]["Meta"] = json!({"Type": types});
                        resp = Response::json(&v);
                    }
                }
                if filtering_unwatched {
                    if let Ok(mut v) = serde_json::from_slice::<Value>(&resp.body) {
                        let filtered = v["MediaContainer"]["Metadata"].as_array_mut().map(|rows| {
                            rows.retain(|row| {
                                let unwatched_ok = !unwatched || row["viewCount"].as_i64().unwrap_or(0) == 0;
                                let leaves_ok = !unwatched_leaves || match row["type"].as_str() {
                                    Some("show" | "season") => {
                                        let viewed = row["viewedLeafCount"].as_i64().unwrap_or(0);
                                        let total = row["leafCount"].as_i64().unwrap_or(0);
                                        total > viewed
                                    }
                                    _ => row["viewCount"].as_i64().unwrap_or(0) == 0,
                                };
                                unwatched_ok && leaves_ok
                            });
                            let total = rows.len();
                            let page: Vec<Value> = rows
                                .iter()
                                .skip(start)
                                .take(size.unwrap_or(60))
                                .cloned()
                                .collect();
                            (total, page)
                        });
                        if let Some((total, page)) = filtered {
                            v["MediaContainer"]["size"] = json!(page.len());
                            v["MediaContainer"]["Metadata"] = json!(page);
                            v["MediaContainer"]["totalSize"] = json!(total);
                            v["MediaContainer"]["offset"] = json!(start);
                            resp = Response::json(&v);
                        }
                    }
                }
                resp
            }
            ["genre"] => {
                // The genre list belongs to the SELECTED catalog, so the filter menu matches the
                // grid's current catalog rather than the section's first one. Its own declared
                // genres come first; the TMDB baseline fills the rest so the Filter menu is never
                // empty, even for a catalog that declares no `genre` extra.
                let cat = self.section_catalog(req, k);
                let series = cat
                    .as_ref()
                    .map_or(k == SECTION_SHOWS, |c| is_series(&c.type_));
                let genres = merged_genres(
                    cat.as_ref()
                        .map(|c| c.genres.as_slice())
                        .unwrap_or_default(),
                    series,
                );
                let dirs: Vec<Value> = genres
                    .iter()
                    .map(|g| json!({"key": g, "title": g, "fastKey": format!("/library/sections/{k}/all?genre={}", pct_encode(g))}))
                    .collect();
                Response::json(&container(json!({"Directory": dirs})))
            }
            ["sorts"] => {
                let addon_id = self
                    .section_catalog(req, k)
                    .and_then(|c| c.key.split('/').next().map(str::to_string));
                Response::json(&container(
                    json!({"Sort": sort_entries_for(addon_id.as_deref())}),
                ))
            }
            ["filters"] => Response::json(&container(json!({"Filter": [
                {"filter": "genre", "filterType": "string",
                 "key": format!("/library/sections/{k}/genre"), "title": "Genre"},
                {"filter": "unwatched", "filterType": "boolean",
                 "key": format!("/library/sections/{k}/all?unwatched=1"), "title": "Unwatched"},
                {"filter": "unwatchedLeaves", "filterType": "boolean",
                 "key": format!("/library/sections/{k}/all?unwatchedLeaves=1"), "title": "Unwatched Leaves"}
            ]}))),
            ["firstCharacter"] => {
                // PMS `firstCharacter` is a filtered, title-sorted directory. `key` uses a
                // prefix-summed `X-Plex-Container-Start`, NOT `firstCharacter=X` on `/all`
                // (real PMS silently ignores that query parameter).
                let cat = self.section_catalog(req, k);
                let genre = req.q("genre").filter(|g| !g.is_empty());
                let all = merged_genres(
                    cat.as_ref().map(|c| c.genres.as_slice()).unwrap_or_default(),
                    k == SECTION_SHOWS,
                );
                let wanted = genre.map(|g| resolve_genre(&all, g)).filter(|g| !g.is_empty());
                let native = wanted.and_then(|g|{ cat.as_ref()?.genres.iter().find(|have| genre_matches(have, g))});
                let (fetch_genre, match_genre) = match native {
                    Some(name) => (Some(name.clone()), None),
                    None => (None, wanted.map(str::to_string)),
                };
                let added_at_min = req.q("addedAt>=").or_else(|| req.q("addedAt>>=")).and_then(|v| v.parse::<u64>().ok());
                let unwatched = req.q("unwatched").as_deref() == Some("1");
                let unwatched_leaves = req.q("unwatchedLeaves").as_deref() == Some("1");
                let mut counts: BTreeMap<String, usize> = BTreeMap::new();
                let mut key_filters: Vec<String> = Vec::new();
                if let Some(c) = req.q("catalog").filter(|v| !v.is_empty()) {
                    key_filters.push(format!("catalog={}", pct_encode(c)));
                }
                if let Some(g) = genre {
                    key_filters.push(format!("genre={}", pct_encode(g)));
                }
                if unwatched {
                    key_filters.push("unwatched=1".into());
                }
                if unwatched_leaves {
                    key_filters.push("unwatchedLeaves=1".into());
                }
                if let Some(min) = added_at_min {
                    key_filters.push(format!("addedAt%3E%3D={min}"));
                }
                let base = if key_filters.is_empty() {
                    format!("/library/sections/{k}/all?sort=titleSort")
                } else {
                    format!("/library/sections/{k}/all?{}&sort=titleSort", key_filters.join("&"))
                };
                if let Some(c) = &cat {
                    let (rows, _) = self.catalog_range(
                        &c.key,
                        fetch_genre.as_deref(),
                        match_genre.as_deref(),
                        Some((CatalogSort::Title, false)),
                        0,
                        usize::MAX,
                        self.cfg.catalog_wait,
                    );
                    // `catalog_range` already filtered genres; `addedAt` and watch state are PMS terms.
                    let mut rows: Vec<Value> = rows
                        .into_iter()
                        .filter(|p|{ added_at_min_keeps(added_at_min, first_seen_added_at(self.store(), p))})
                        .map(|p| self.preview_row(&p))
                        .collect();
                    rows.retain(|row| {
                        let unwatched_ok = !unwatched || row["viewCount"].as_i64().unwrap_or(0) == 0;
                        let leaves_ok = !unwatched_leaves || match row["type"].as_str() {
                            Some("show" | "season") => {
                                row["viewedLeafCount"].as_i64().unwrap_or(0)
                                    < row["leafCount"].as_i64().unwrap_or(0)
                            }
                            _ => row["viewCount"].as_i64().unwrap_or(0) == 0,
                        };
                        unwatched_ok && leaves_ok
                    });
                    for row in rows {
                        let Some(letter) = row["titleSort"]
                            .as_str()
                            .or_else(|| row["title"].as_str())
                            .unwrap_or_default()
                            .trim_start_matches(|c: char| !c.is_alphanumeric())
                            .chars()
                            .find(|c| c.is_alphabetic())
                            .map(|c| c.to_uppercase().to_string())
                        else {
                            continue;
                        };
                        *counts.entry(letter).or_default() += 1;
                    }
                }
                let mut offset = 0usize;
                let dirs: Vec<Value> = counts
                    .into_iter()
                    .map(|(letter, size)| {
                        let key = format!("{base}{}X-Plex-Container-Start={offset}", if base.contains('?') { "&" } else { "?" });
                        offset += size;
                        json!({"key": key, "title": letter, "size": size})
                    })
                    .collect();
                Response::json(&container(json!({"Directory": dirs})))
            }
            // The section's collection listing: what a member's `collection.related` hub (a TMDB
            // franchise shelf) resolves its `tagId` against. Only the franchises this shim has
            // served are known — there is no library scan to list from — which always includes the
            // one whose heading was just pressed, since its shelf came from this same process.
            // Ordered by id so a page's `start` means the same rows twice.
            ["collections"] => {
                let (start, size) = page_params(req);
                let mut known: Vec<TmdbCollection> = self.tmdb_state
                    .collections
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .values()
                    .cloned()
                    .collect();
                known.sort_by_key(|collection| collection.id);
                let rows: Vec<Value> = known
                    .iter()
                    .skip(start)
                    .take(size.unwrap_or(60))
                    .map(|collection| self.collection_row(collection))
                    .collect();
                let mut out = container(json!({"Metadata": rows}));
                out["MediaContainer"]["totalSize"] = json!(known.len());
                Response::json(&out)
            }
            _ => Response::json(&container(json!({"Directory": []}))),
        }
    }

    fn children(&self, rk: RatingKey) -> Vec<Value> {
        if let Some(tmdb_id) = rk.synthetic_show_tmdb_id() {
            let client = TmdbClient::from_env();
            let mut meta = client
                .as_ref()
                .and_then(|client| client.tv_external_ids(tmdb_id).ok().flatten())
                .and_then(|imdb_id| self.meta("series", &imdb_id));
            if meta.is_none() {
                meta = self.meta("series", &format!("tmdb:{tmdb_id}"));
            }
            let Some(m) = meta else { return Vec::new() };
            return self.season_rows(rk, &m);
        }
        match self.keys.ident(rk) {
            Some(Ident::Title { type_, id }) if is_series(&type_) => {
                let Some(m) = self.meta(&type_, &id) else {
                    return Vec::new();
                };
                self.season_rows(rk, &m)
            }
            Some(Ident::Season { series, n }) => {
                let Some((show, m)) = self.series_of(&series) else {
                    return Vec::new();
                };
                let eps: Vec<_> = episodes_of(&m)
                    .into_iter()
                    .filter(|(s, _, _)| *s == n)
                    .collect();
                let ep_keys: Vec<RatingKey> = eps.iter().map(|(_, _, v)| self.episode_key(&m.id, &v.id)).collect();
                let watched = self.watch_sync.watch.get_many(&ep_keys);
                eps.iter()
                    .zip(&ep_keys)
                    .map(|((s, e, v), k)| {
                        let w = watched.get(k).cloned().unwrap_or_default();
                        self.episode_row_watch(show, &m, *s, *e, v, *k, &w)
                    })
                    .collect()
            }
            _ => Vec::new(),
        }
    }

    /// All season rows for a show from ONE sorted episode pass and ONE watch batch
    /// (was: a full `episodes_of` sort plus a locked watch `get` per episode, per season).
    fn season_rows(&self, rk: RatingKey, m: &Meta) -> Vec<Value> {
        let eps = episodes_of(m);
        let ep_keys: Vec<RatingKey> = eps.iter().map(|(_, _, v)| self.episode_key(&m.id, &v.id)).collect();
        let watched = self.watch_sync.watch.get_many(&ep_keys);
        seasons_of_eps(&eps)
            .into_iter()
            .map(|n| {
                let season_eps: Vec<_> = eps.iter().copied().filter(|(s, _, _)| *s == n).collect();
                let season_keys: Vec<RatingKey> = eps
                    .iter()
                    .zip(&ep_keys)
                    .filter(|((s, _, _), _)| *s == n)
                    .map(|(_, k)| *k)
                    .collect();
                self.season_row_eps(rk, m, n, &season_eps, &season_keys, &watched)
            })
            .collect()
    }

    /// Episode rows for a sorted episode list with ONE batched watch read (the keys are
    /// interned once here and reused by every row).
    fn episode_rows(&self, rk: RatingKey, m: &Meta, eps: Vec<(u32, u32, &Video)>) -> Vec<Value> {
        let ep_keys: Vec<RatingKey> = eps.iter().map(|(_, _, v)| self.episode_key(&m.id, &v.id)).collect();
        let watched = self.watch_sync.watch.get_many(&ep_keys);
        eps.iter()
            .zip(&ep_keys)
            .map(|((s, e, v), k)| {
                let w = watched.get(k).cloned().unwrap_or_default();
                self.episode_row_watch(rk, m, *s, *e, v, *k, &w)
            })
            .collect()
    }

    fn leaves(&self, rk: RatingKey) -> Vec<Value> {
        if let Some(tmdb_id) = rk.synthetic_show_tmdb_id() {
            let client = TmdbClient::from_env();
            let mut meta = client
                .as_ref()
                .and_then(|client| client.tv_external_ids(tmdb_id).ok().flatten())
                .and_then(|imdb_id| self.meta("series", &imdb_id));
            if meta.is_none() {
                meta = self.meta("series", &format!("tmdb:{tmdb_id}"));
            }
            let Some(m) = meta else { return Vec::new() };
            return self.episode_rows(rk, &m, episodes_of(&m));
        }
        match self.keys.ident(rk) {
            Some(Ident::Title { type_, id }) if is_series(&type_) => {
                let Some(m) = self.meta(&type_, &id) else {
                    return Vec::new();
                };
                self.episode_rows(rk, &m, episodes_of(&m))
            }
            Some(Ident::Season { .. }) => self.children(rk),
            _ => Vec::new(),
        }
    }

    fn search(self: &Arc<Self>, query: &str, limit: usize) -> Response {
        let q = query.trim();
        let mut movies: Vec<Value> = Vec::new();
        let mut shows: Vec<Value> = Vec::new();
        if !q.is_empty() {
            // Count per type DURING dedup and build preview rows only up to the limit:
            // the old code built every hit (keys/addedAt/cards/facts side effects and
            // all) and truncated afterwards, so discarded hits paid for rows nobody saw.
            // The kept rows are the first `limit` deduped of each type — the same rows
            // the build-then-truncate produced.
            let limit = limit.max(1);
            let mut seen = std::collections::HashSet::new();
            'hits: for (_, rows) in self.backend.search(q) {
                for p in rows {
                    if !seen.insert((p.type_.clone(), p.id.clone())) {
                        continue;
                    }
                    if is_series(&p.type_) {
                        if shows.len() >= limit {
                            if movies.len() >= limit {
                                break 'hits;
                            }
                            continue;
                        }
                        shows.push(self.preview_row(&p));
                    } else {
                        if movies.len() >= limit {
                            if shows.len() >= limit {
                                break 'hits;
                            }
                            continue;
                        }
                        movies.push(self.preview_row(&p));
                    }
                }
            }
        }
        let limit = limit.max(1);
        movies.truncate(limit);
        shows.truncate(limit);
        let hub = |kind: &str, key: &str, rows: Vec<Value>|{ json!({
            "title": kind, "type": kind, "hubIdentifier": kind,
            "key": key, "size": rows.len(), "more": false, "Metadata": rows
        })};
        Response::json(&container(
            json!({"Hub": [
                hub("movie", "/library/sections/1/all?type=1", movies),
                hub("show", "/library/sections/2/all?type=2", shows),
                hub("episode", "/library/sections/2/all?type=4", Vec::new())
            ]}),
        ))
    }

    /// `/library/search` — the flat, paged sibling of `/hubs/search`. It answers `SearchResult[]`
    /// (one wrapped card per hit) and MUST echo the requested offset; the client's tail reader
    /// rejects an answer whose offset differs and otherwise retries it forever. Addons are the only
    /// source: people have no addon catalog here, so that kind answers an empty page with an honest
    /// offset, which the reader treats as "unsupported kind" rather than "end of results".
    fn typed_search(&self, req: &Request) -> Response {
        let q = req.q("query").unwrap_or("").trim().to_owned();
        let kind = req.q("searchTypes").unwrap_or("movies");
        let (start, size) = page_params(req);
        let limit = req
            .q("limit")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(500)
            .min(500);
        let mut rows: Vec<Value> = Vec::new();
        if !q.is_empty() {
            // As in `search`: stop building preview rows once `limit` wanted hits are
            // kept. The kept page is the first `limit` deduped wanted hits — byte-for-byte
            // the old build-everything-then-truncate output, `totalSize` included.
            let mut seen = HashSet::new();
            'hits: for (_, previews) in self.backend.search(&q) {
                for p in previews {
                    if rows.len() >= limit {
                        break 'hits;
                    }
                    if !seen.insert((p.type_.clone(), p.id.clone())) {
                        continue;
                    }
                    // PMS accepts a comma-separated `searchTypes` list. Unknown kinds simply
                    // contribute no rows; they are not an error.
                    let wanted = kind.split(',').any(|kind| match kind.trim() {
                        "tv" => is_series(&p.type_),
                        "movies" => !is_series(&p.type_),
                        _ => false,
                    });
                    if wanted {
                        rows.push(json!({"Metadata": self.preview_row(&p)}));
                    }
                }
            }
        }
        rows.truncate(limit);
        let total = rows.len();
        let page: Vec<Value> = rows
            .into_iter()
            .skip(start)
            .take(size.unwrap_or(50).min(200))
            .collect();
        Response::json(&container(json!({
            "SearchResult": page, "offset": start, "totalSize": total,
        })))
    }

    fn remember_play_queue(&self, rows: Vec<Value>, selected_item_id: i64) {
        let mut queues = self.handoff_state.play_queues.lock().unwrap_or_else(|e| e.into_inner());
        if queues.len() > 16 {
            queues.clear();
        }
        queues.insert(1, StoredPlayQueue { rows, selected_item_id });
    }

    /// `GET /playQueues/{id}?center=<item>&window=<n>` — the predecessor window. The rows are the
    /// ones the POST built, so the id and the selected row the client checks always agree.
    fn play_queue_window(&self, req: &Request, id: &str) -> Response {
        let Ok(id) = id.parse::<i64>() else { return ok_empty(); };
        let Some(queue) = self.handoff_state
            .play_queues
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .cloned()
        else {
            return ok_empty();
        };
        let center = req
            .q("center")
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(queue.selected_item_id);
        let window = req
            .q("window")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(50)
            .clamp(1, 200);
        let at = queue
            .rows
            .iter()
            .position(|r| r["playQueueItemID"].as_i64() == Some(center))
            .unwrap_or(0);
        let start = at.saturating_sub(window / 2);
        let rows: Vec<Value> = queue.rows.iter().skip(start).take(window).cloned().collect();
        Response::json(&container(json!({
            "Metadata": rows, "playQueueID": id,
            "playQueueSelectedItemID": queue.selected_item_id,
            "playQueueSelectedItemOffset": at, "playQueueTotalCount": queue.rows.len(),
        })))
    }

    fn play_queue(&self, req: &Request) -> Response {
        let uri_key = req.q("uri").and_then(trailing_key);
        let key_key = req.q("key").and_then(trailing_key);
        // A show-keyed queue carries BOTH: `uri` names the show and `key` names the episode to
        // start at. Upstream only trusts the answer when the selected row really is that episode,
        // so honour `key` instead of the old `uri`-first reading that returned the show itself.
        let show = uri_key.and_then(|k| self.keys.ident(k)).filter(|i|
            matches!(i, Ident::Title { type_, .. } if is_series(type_)));
        let episode = key_key.and_then(|k| self.keys.ident(k));
        if let (Some(Ident::Title { id: show_id, .. }), Some(Ident::Episode { series, video })) =
            (show, episode)
        {
            if series == show_id {
                if let Some((show_rk, m)) = self.series_of(&series) {
                    let eps = episodes_of(&m);
                    if let Some(at) = eps.iter().position(|(_, _, v)| v.id == video) {
                        let selected = (at + 1) as i64;
                        let mut rows: Vec<Value> = eps
                            .iter()
                            .enumerate()
                            .map(|(n, (s, e, v))| {
                                let mut row = self.episode_row(show_rk, &m, *s, *e, v);
                                row["playQueueItemID"] = json!(n + 1);
                                row
                            })
                            .collect();
                        // Only the selected row is about to play: it gets the probed Media/Part,
                        // so playback starts without a second resolve. The others are Up Next
                        // cards and are re-read when they are actually played.
                        if let Some((mut probed, _, _)) =
                            self.item_probed(self.episode_key(&series, &video), Some(0))
                        {
                            probed["playQueueItemID"] = json!(selected);
                            rows[at] = probed;
                        }
                        self.remember_play_queue(rows.clone(), selected);
                        return Response::json(&container(json!({
                            "Metadata": rows, "playQueueID": 1,
                            "playQueueSelectedItemID": selected,
                            "playQueueSelectedItemOffset": at,
                            "playQueueTotalCount": rows.len(), "playQueueVersion": 1,
                        })));
                    }
                }
            }
        }

        let rk = uri_key.or(key_key).unwrap_or(RatingKey(-1));
        // The play is about to start: wait for the streams and probe the lead, so the queue's row
        // carries the real fields rather than the detail page's early guesses.
        let Some((first, _, _)) = self.item_probed(rk, Some(0)) else {
            return Response::json(&container(json!({"Metadata": [], "playQueueID": 1})));
        };
        let mut rows = vec![first];
        if req.q("continuous") == Some("1") {
            if let Some(Ident::Episode { series, video }) = self.keys.ident(rk) {
                if let Some((show, m)) = self.series_of(&series) {
                    let eps = episodes_of(&m);
                    if let Some(at) = eps.iter().position(|(_, _, v)| v.id == video) {
                        rows.extend(
                            eps[at + 1..]
                                .iter()
                                .filter(|(s, _, _)| *s != 0)
                                .take(20)
                                .map(|(s, e, v)| self.episode_row(show, &m, *s, *e, v)),
                        );
                    }
                }
            }
        }
        let rows: Vec<Value> = rows
            .into_iter()
            .enumerate()
            .map(|(n, mut r)| {
                r["playQueueItemID"] = json!(n + 1);
                r
            })
            .collect();
        let total = rows.len();
        self.remember_play_queue(rows.clone(), 1);
        Response::json(&container(
            json!({"Metadata": rows, "playQueueID": 1, "playQueueSelectedItemID": 1,
            "playQueueSelectedItemOffset": 0, "playQueueTotalCount": total, "playQueueVersion": 1}),
        ))
    }

    /// The player's server-side track write-back. A Part id is `ratingKey * PART_STRIDE + arrival
    /// index`, so the path already names the file the viewer chose: commit the same slot selection
    /// `/nuvio/select` records instead of answering 200 and forgetting it. Without this the next
    /// episode's fresh ranking reverted a pick that had been made through the standard PMS route.
    // Nuvio's shim keeps the selection in a stream slot; upstream's no-op 200
    // could not express it, and the fork-owned /nuvio/select was the only route that did.
    fn select_part(&self, pid: i64) -> Response {
        // Trailer Parts are separate CDN targets, not entries in a stream slot; keep their
        // previously harmless 200 while leaving the pick alone.
        if pid < 0 || trailer_part_at(pid).is_some() {
            return ok_empty();
        }
        let (rk, idx) = (RatingKey(pid / PART_STRIDE), (pid % PART_STRIDE) as usize);
        let Some(slot) = self.stream_state.streams.lock().unwrap_or_else(|e| e.into_inner()).get(&rk).cloned() else {
            return Response::json_status(404, &json!({"ok": false}));
        };
        let mut state = slot.state.lock().unwrap_or_else(|e| e.into_inner());
        if idx >= state.streams.len() {
            return Response::json_status(404, &json!({"ok": false}));
        }
        state.selected = Some(idx);
        ok_empty()
    }

    #[cfg(test)]
    fn part(&self, pid: i64) -> Response {
        self.part_req(pid, None)
    }

    fn part_req(&self, pid: i64, req: Option<&Request>) -> Response {
        if pid < 0 {
            return Response::not_found();
        }
        // A trailer Part can be asked for before anything resolved it: the
        // shelf rows (`trailer_shelf_rows`) state their keys without paying the
        // YouTube round-trip that used to run on every detail open. Resolve
        // here — on the player's own thread — then fall through to the tables.
        if let Some((parent, index)) = trailer_part_at(pid) {
            if !self
                .trailers.dash
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(&pid)
                && !self
                    .trailers.parts
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .contains_key(&pid)
            {
                let _ = self.trailer_row_at(parent, index);
            }
        }
        // Trailer Parts answer before any stream ranking: DASH manifests
        // 200, muxed trailers 302.
        if let Some(mpd) = self
            .trailers.dash
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&pid)
            .cloned()
        {
            return Response::bytes(200, "application/dash+xml", mpd.into_bytes());
        }
        if let Some(url) = self
            .trailers.parts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&pid)
            .cloned()
        {
            return Response::redirect(&url);
        }
        let (rk, idx) = (RatingKey(pid / PART_STRIDE), (pid % PART_STRIDE) as usize);
        let Some(ident) = self.keys.ident(rk).or_else(|| {
            let client = TmdbClient::from_env()?;
            resolve_imdb_id(rk, &client).map(|id| Ident::Title {
                type_: if rk.synthetic_show_tmdb_id().is_some() {
                    "series".into()
                } else {
                    "movie".into()
                },
                id,
            })
        }) else {
            return Response::not_found();
        };
        // Make sure the slot exists (a resume after a restart lands here first) and has waited.
        // A pick already made ends that wait: the player is opening THAT file, and no addon still
        // answering can change it. Subtitles are not honoured here (`honor_subs=false`): this
        // serve discards them, and re-entering `ranked` must not burn a second subtitle grace
        // after the decision read already paid (or skipped) the first.
        let Ranked { streams: ranked, .. } =
            self.ranked_inner(rk, &ident, None, self.cfg.stream_deadline, true, false);
        let stream = if idx == BEST_PART {
            ranked.first().map(|(_, c)| c.stream.clone())
        } else {
            let slot = self
                .stream_state.streams
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&rk)
                .cloned();
            let by_index = slot.and_then(|s| {
                s.state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .streams
                    .get(idx)
                    .cloned()
            });
            // a Part index minted before a restart can be stale when this slot
            // is rebuilt in a different arrival order. Fall back to the remembered source's
            // stable identity in the fresh ranking rather than answering 502 on a valid resume.
            Self::part_stream(&ranked, by_index, self.watch_sync.watch.get(rk).last_stream.as_ref())
        };
        // A Part id is a stream's arrival index: the player asks for the
        // Media it was given. Preferring the remembered stream here would
        // serve a different file from the one the viewer picked in the
        // picker, so it is not done on this path.
        let url = stream.as_ref().and_then(|s| {
            let u = shim_media::playable_url(s, self.torrent_server().as_deref())?;
            self.open_url(rk, s, &u)
        });
        match url {
            Some(url) => {
                // `proxyHeaders` needs a real byte proxy, not a redirect. Reuse the shared
                // `CurlSource` streaming transport; no second HTTP stack.
                if let (Some(req), Some(stream)) = (req, stream.as_ref()) {
                    let proxy_headers = stream.behavior_hints.proxy_headers.as_ref();
                    let request_headers = proxy_headers_request(proxy_headers);
                    let response_headers = proxy_headers_response(proxy_headers);
                    if !request_headers.is_empty() || response_headers.is_some() {
                        let range = req.headers.get("range");
                        let range_from = range.and_then(|r| range_start(r)).unwrap_or(0);
                        let range_end = range.and_then(|r| range_end(r));
                        return proxy_stream(&url, range_from, range_end, request_headers, response_headers);
                    }
                }
                Response::redirect(&url)
            }
            None => Response::bytes(502, "text/plain", b"stream no longer available".to_vec()),
        }
    }

    /// `GET /library/metadata/{rk}/subtitles` — the player's Subtitles → Search page. Candidates
    /// come from the builtin OpenSubtitles v3 addon (independent of the user's installed set) and
    /// from the user's own subtitle addons, are filtered to the 2-letter language the page asked
    /// for, and each is handed a `/library/streams/{id}` key with its URL registered — so the
    /// install that follows names exactly what the search showed.
    fn subtitle_search(&self, rk: &str, req: &Request) -> Response {
        let Some(key) = rk.parse::<RatingKey>().ok() else {
            return ok_empty();
        };
        let Some(ident) = self.keys.ident(key).or_else(|| synthetic_ident(key)) else {
            return ok_empty();
        };
        let Some((type_, id)) = self.stream_target(&ident) else {
            return ok_empty();
        };
        let addon_id = translate_to_stremio_id(key).unwrap_or(id);
        let id = self.addon_id_for(&type_, &addon_id);
        // The builtin provider AND the viewer's own subtitle addons — the same set that feeds the
        // item's "Other languages" rows — answer CONCURRENTLY: a language the page is asked for
        // may only be in one of the two, and neither read may push the other past the request's
        // budget.
        let cache = self.subtitle_cache.clone();
        let sub_key = crate::shim_subtitle_cache::SubtitleCache::key(&type_, &id);
        let (own, builtin) = std::thread::scope(|scope| {
            let own = scope.spawn(||{ crate::shim_subtitle_cache::fetch_cached(
                &cache, &sub_key, ||{ self.backend.subtitles_fetch(&type_, &id)}
            )});
            (own.join().unwrap_or_else(|_| plx_stremio::model::Fetch::with_fault(Vec::new(), 0, 1)),
             self.backend.search_subtitles(&type_, &id))
        });
        // A provider fault is still a fault even when another provider answered a few rows. Only
        // a genuinely empty answer from every provider means "no subtitles for this language".
        if builtin.is_none() && (own.rows.is_empty() || own.faulted) {
            // A fault, not an empty answer: the page draws a retry for this one only.
            return Response::json_status(
                502,
                &container(json!({"Stream": [], "error": "subtitle search failed"})),
            );
        }
        let want = req.q("language").unwrap_or("").trim().to_ascii_lowercase();
        let mut hits = builtin.unwrap_or_default();
        let mut seen: HashSet<String> = hits.iter().map(|s| s.url.clone()).collect();
        for sub in own.rows {
            if seen.insert(sub.url.clone()) {
                hits.push(sub);
            }
        }
        let total = hits.len() as i64;
        let mut streams = Vec::new();
        for (i, sub) in hits.into_iter().enumerate() {
            if !want.is_empty() && shim_media::lang_key(&sub.lang) != want {
                continue;
            }
            if streams.len() >= SUBTITLE_SEARCH_MAX {
                break;
            }
            let sid = self.stream_state.next_sub.fetch_add(1, Ordering::Relaxed);
            let title = sub.release_title();
            let provider = sub.provider.clone().unwrap_or_else(|| "Subtitles".into());
            self.insert_sub_url(sid, sub.url);
            let mut known = self.stream_state.search_subs.lock().unwrap_or_else(|e| e.into_inner());
            if known.len() > 4096 {
                known.clear();
            }
            known.insert(sid, SearchSub { id: sid, lang: sub.lang.clone(), title: title.clone() });
            drop(known);
            // `score` is a STRING on the wire (`"2301"`), the field's type is lenient; the value
            // only has to be descending so `hits_of`'s stable sort keeps the addon's own order.
            streams.push(json!({
                "id": sid,
                "key": format!("/library/streams/{sid}.srt"),
                "streamType": 3, "codec": "srt", "format": "srt",
                "language": sub.lang.as_str(), "languageCode": sub.lang.as_str(),
                "languageTag": sub.lang.as_str(),
                "providerTitle": provider.as_str(),
                "title": title.as_str(), "displayTitle": title.as_str(),
                "extendedDisplayTitle": title.as_str(),
                "score": (total - i as i64).to_string(),
                "hearingImpaired": 0, "forced": 0,
            }));
        }
        Response::json(&container(json!({"size": streams.len(), "Stream": streams})))
    }

    /// `PUT /library/metadata/{rk}/subtitles?key=/library/streams/{id}.srt` — make a searched
    /// candidate a sidecar of the item. The answer is 200 with an empty body: the created stream
    /// is not named, and the app finds it by re-reading the item (`docs/pms-api.md` §8). An
    /// unknown id is accepted and does nothing, the way a stale candidate key behaves on a real
    /// PMS.
    fn subtitle_install(&self, rk: &str, req: &Request) -> Response {
        let (Some(key), Some(candidate)) = (rk.parse::<RatingKey>().ok(), req.q("key")) else {
            return ok_empty();
        };
        let Some(sid) = candidate
            .strip_prefix("/library/streams/")
            .and_then(|tail| tail.split('.').next())
            .and_then(|n| n.parse::<i64>().ok())
        else {
            return ok_empty();
        };
        let known = self
            .stream_state.search_subs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&sid)
            .cloned();
        let Some(sub) = known else { return ok_empty() };
        let mut installed = self.stream_state.installed_subs.lock().unwrap_or_else(|e| e.into_inner());
        if installed.len() > INSTALLED_SUB_ITEMS {
            installed.clear();
        }
        let list = installed.entry(key).or_default();
        if !list.iter().any(|s| s.id == sub.id) {
            if list.len() >= INSTALLED_SUBS_PER_ITEM {
                list.remove(0);
            }
            list.push(sub);
        }
        drop(installed);
        ok_empty()
    }

    fn subtitle(&self, sid: i64) -> Response {
        let Some(url) = self.sub_url(sid) else {
            return Response::not_found();
        };
        match plx_net::net::request(
            &url,
            &[],
            "GET",
            None,
            plx_net::net::API,
            true,
            Some(4 << 20),
            None,
        ) {
            Some(r) if r.ok() => Response::bytes(
                200,
                "text/plain; charset=utf-8",
                crate::shim_subs::to_utf8_text(r.body),
            ),
            _ => Response::bytes(502, "text/plain", b"subtitle fetch failed".to_vec()),
        }
    }

    fn photo(&self, req: &Request) -> Response {
        let Some(source) = req.q("url") else {
            return Response::not_found();
        };
        // PMS artwork callers may send an absolute CDN URL or the item's local art path,
        // stamped (`…/art/{stamp}`) or bare — `metadata_art` reads both.
        let local = source.split('?').next().unwrap_or(source);
        let resolved = match metadata_art(local) {
            Some((rk, kind)) => {
                // Cheap hit first: a cached meta answers the one field asked for without
                // building the whole row (`photo_art_cheap`). A cache miss — including a
                // synthetic key, which has no cached meta — keeps the legacy build below,
                // addon meta fetch included, so cold-cache answers are unchanged.
                let cheap = rk.parse::<RatingKey>().ok().and_then(|n| self.photo_art_cheap(n, kind));
                match cheap {
                    Some(field) => field,
                    None => {
                        // A synthetic related key has no `Ident` in the key table, so `row` alone answers
                        // `None` — and its clearLogo is the one piece of art the app asks for BY PATH
                        // (`logo_key` in `app/adapters/poster.rs` always builds `/library/metadata/{rk}/
                        // clearLogo`), which is why a Related title drew text where a catalog one drew its
                        // logotype. The row is rebuilt from TMDB exactly as `/library/metadata/{rk}` does
                        // (one cached request, memoized), and its `clearLogo` URL then takes the proxy path below.
                        let row = rk
                            .parse()
                            .ok()
                            .and_then(|rk| self.row(rk).or_else(|| self.tmdb_synthetic_row(rk)));
                        let Some(row) = row else {
                            // The metadata row is not ready yet (or its TMDB rebuild answered nothing).
                            // That is a WAIT, not a missing asset: a 404 here latches in the poster store
                            // as final, so the tile stays blank even after the row lands. 5xx is the
                            // store's retryable class; a row that EXISTS with no art still falls through
                            // to the 404 below.
                            return Response::bytes(503, "text/plain", Vec::new());
                        };
                        row[kind]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                    }
                }
            }
            None => None,
        };
        let url = resolved.as_deref().unwrap_or(source);
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Response::not_found();
        }
        // Logos are served exactly as they came: the app sizes and windows the mark by
        // its ink box (found on its poster worker, `Derive::INK` + `hero_logo::fit_ink`),
        // so there is no crop, re-encode or baked crop cache on this route any more.
        let width: u32 = req.q("width").and_then(|v| v.parse().ok()).unwrap_or(0);
        let height: u32 = req.q("height").and_then(|v| v.parse().ok()).unwrap_or(0);
        let box_width = width.max(height.saturating_mul(2) / 3);
        let sized = sized_image_url(url, box_width);
        let fallback = self.handoff_state
            .poster_fallbacks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(url)
            .cloned();
        let urls = photo_candidates(sized, url, fallback, box_width);
        let mut status = 502;
        for url in urls {
            if let Some(r) = plx_net::net::request(
                &url,
                &[],
                "GET",
                None,
                plx_net::net::API,
                true,
                Some(12 << 20),
                None,
            ) {
                if r.ok() && !r.body.is_empty() {
                    let content_type = sniff_image(&r.body);
                    return Response::bytes(200, content_type, r.body);
                }
                status = r.status.max(400);
            }
        }
        Response::bytes(status, "text/plain", Vec::new())
    }
}

/// `(ratingKey, kind)` when `local` is a bare PMS art path —
/// `/library/metadata/{rk}/{thumb|art|clearLogo}` with an optional trailing version
/// stamp segment (`…/art/{stamp}`, as a real PMS issues and as `continue_rows` now
/// stamps its deck art). Anything else (an absolute CDN URL, a host-prefixed path)
/// is not a local art path and the caller fetches it as the URL it is.
fn metadata_art(local: &str) -> Option<(&str, &str)> {
    let pieces: Vec<&str> = local.trim_matches('/').split('/').collect();
    let stamped = pieces.len() == 5
        && pieces.get(4).is_some_and(|stamp| !stamp.is_empty() && stamp.bytes().all(|b| b.is_ascii_digit()));
    match pieces.as_slice() {
        ["library", "metadata", rk, kind @ ("thumb" | "art" | "clearLogo")] => Some((rk, kind)),
        ["library", "metadata", rk, kind @ ("thumb" | "art" | "clearLogo"), _] if stamped => {
            Some((rk, kind))
        }
        _ => None,
    }
}

fn sniff_image(b: &[u8]) -> &'static str {
    if b.starts_with(&[0x89, b'P', b'N', b'G']) {
        "image/png"
    } else if b.len() > 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        "image/webp"
    } else {
        "image/jpeg"
    }
}

/// Ask the image CDNs addons use for a size near what the app draws, instead of the original
/// (a 2000x3000 TMDB poster costs the TV a lot to decode for a 250px card).
/// Every URL the photo route tries for one request, in order: the copy sized for the caller's
/// box, the source itself, then the provider fallback `poster_url` registered (also sized).
///
/// The source stays in the list because the `w1920` tier this route asks for is REAL on TMDB's
/// image CDN — `image.tmdb.org/t/p/w1920/<path>` answers a 1920×1080 backdrop — but it is NOT one
/// of the `backdrop_sizes` TMDB publishes (`w300/w780/w1280/original`). An unpublished tier that
/// disappears must cost one full-size download, never a blank tile. Deduplicated, so a request
/// that was not re-written is fetched once.
fn photo_candidates(sized: String, source: &str, fallback: Option<String>, width: u32) -> Vec<String> {
    let mut urls = vec![sized];
    if urls[0].as_str() != source {
        urls.push(source.to_string());
    }
    if let Some(original) = fallback {
        let candidate = sized_image_url(&original, width);
        if !urls.contains(&candidate) {
            urls.push(candidate);
        }
    }
    urls
}

pub fn sized_image_url(url: &str, width: u32) -> String {
    if let Some(i) = url.find("image.tmdb.org/t/p/") {
        let head = &url[..i + "image.tmdb.org/t/p/".len()];
        let rest = &url[head.len()..];
        if let Some((_, tail)) = rest.split_once('/') {
            let size = match width {
                0 => "w780",
                w if w <= 185 => "w185",
                w if w <= 342 => "w342",
                w if w <= 500 => "w500",
                w if w <= 780 => "w780",
                w if w <= 1280 => "w1280",
                // The hero and the detail backdrop are 1920×1080 boxes, and TMDB serves exactly
                // that at `w1920` (verified: 1920×1080, 310–664 KB against 823 KB–3.1 MB for
                // `original`). The old mapping had no rung between `w1280` and `original`, so a
                // 1920 box paid for a 3840×2160 picture: four times the pixels to decode, and the
                // cache stored the 3840 so EVERY later open re-decoded it. Nothing above 1920 is
                // drawn on this panel; `original` remains for the simulator's supersampled boxes.
                w if w <= 1920 => "w1920",
                _ => "original",
            };
            return format!("{head}{size}/{tail}");
        }
    }
    if url.contains("images.metahub.space/") {
        for kind in ["poster", "background", "logo"] {
            for from in ["small", "medium", "large"] {
                let pat = format!("/{kind}/{from}/");
                if url.contains(&pat) {
                    // MetaHub's ladder is `small` 300×450, `medium` 500×750, `large` 780×1170.
                    // A card draws 250×375 (`widgets::POSTER_RES`), so `medium` is a 1.5 MB RGBA
                    // upload — over `tex::RESIDENCY_BYTES` (1 MiB), which makes every poster a
                    // solo `Residency` take and owns the frame. `small` is 540 KB and lands as an
                    // ordinary `Poster` take; asking for `medium` here measured as fps 44–54 with
                    // `budget …/solo:residency` during a fast Home scroll (2026-11-02).
                    let to = match (kind, width) {
                        ("poster", w) if w > 0 && w <= 300 => "small",
                        ("poster", w) if w > 0 && w <= 500 => "medium",
                        ("poster", _) => "large",
                        ("background", w) if w > 0 && w <= 1280 => "medium",
                        ("background", _) => "large",
                        _ => "medium",
                    };
                    return url.replacen(&pat, &format!("/{kind}/{to}/"), 1);
                }
            }
        }
    }
    if url.contains("episodes.metahub.space/") {
        // Cinemeta episode stills carry their size as the trailing segment
        // (`…/w780.jpg`); the full TMDB ladder exists behind it. Ask for the size
        // the request actually needs. A backdrop-width ask gets the ORIGINAL:
        // TMDB episode-still originals are 1920x1080, exactly the hero/detail
        // backdrop box, whereas a native w1280 encode (1280x720) would be
        // stretched 1.5x over the panel and read soft. (`cap_dims` on the poster
        // worker still downscales any source that arrives larger than its box;
        // at the matched 1920 box it correctly does nothing.) Card-sized asks
        // take their rung down the ladder.
        let size = match width {
            0 => "w780",
            w if w <= 185 => "w185",
            w if w <= 342 => "w342",
            w if w <= 500 => "w500",
            w if w <= 780 => "w780",
            w if w < 1280 => "w1280",
            _ => "original",
        };
        if let Some(i) = url.rfind('/') {
            if url[i + 1..].ends_with(".jpg") {
                return format!("{}/{size}.jpg", &url[..i]);
            }
        }
    }
    url.to_string()
}

/// The canonical form of an addon episode still: a fixed size segment, `w1280`.
///
/// The segment itself is never fetched as-is — `sized_image_url` replaces it per
/// request (cards downscale, backdrops get the original). What it is FOR is the
/// app's art-cache key, which names the URL it was handed: changing the serving
/// size policy without changing this segment would leave devices serving the
/// old bytes from cache until they age out. Bump it when the policy changes.
/// Non-MetaHub thumbnails pass through untouched.
fn canonical_episode_thumb(url: &str) -> String {
    if url.contains("episodes.metahub.space/") {
        if let Some(i) = url.rfind('/') {
            if url[i + 1..].ends_with(".jpg") {
                return format!("{}/w1280.jpg", &url[..i]);
            }
        }
    }
    url.to_string()
}

#[cfg(test)]
mod meta_flight_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Barrier;

    /// Counts the addon reads for one title and answers them slowly, so two callers released
    /// together really are in flight at once.
    struct SlowMetaBackend {
        calls: AtomicUsize,
    }

    impl Backend for SlowMetaBackend {
        fn catalogs(&self) -> Vec<CatalogInfo> {
            Vec::new()
        }
        fn catalog_page(
            &self,
            _key: &str,
            _skip: u32,
            _genre: Option<&str>,
        ) -> Fetch<MetaPreview> {
            crate::shim_backend::Fetch::ok(Vec::new(), 1, 1)
        }
        fn search(&self, _query: &str) -> Vec<(CatalogInfo, Vec<MetaPreview>)> {
            Vec::new()
        }
        fn meta(&self, type_: &str, id: &str) -> Fetch<Meta> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(150));
            Fetch::ok(vec![Meta {
                id: id.into(),
                type_: type_.into(),
                name: "Slow Meta".into(),
                ..Default::default()
            }], 1, 1)
        }
        fn streams(
            &self,
            _type_: &str,
            _id: &str,
            _deadline: Duration,
            _on_batch: &mut dyn FnMut(&[Stream]),
        ) -> Vec<Stream> {
            Vec::new()
        }
        fn subtitles(&self, _type_: &str, _id: &str) -> Vec<plx_stremio::model::Subtitle> {
            Vec::new()
        }
    }

    /// The focus prefetch and the click it was warming ask for the same title at the same time;
    /// the addon must see one read, and both callers must get the answered meta.
    #[test]
    fn a_prefetch_and_a_detail_read_share_one_addon_meta_fetch() {
        let backend = Arc::new(SlowMetaBackend {
            calls: AtomicUsize::new(0),
        });
        let shim = Arc::new(Shim::new(backend.clone(), Config::default()));
        let started = Barrier::new(2);
        std::thread::scope(|scope| {
            for _ in 0..2 {
                let (shim, started) = (Arc::clone(&shim), &started);
                scope.spawn(move || {
                    started.wait();
                    let meta = shim.meta("movie", "slow-meta").expect("the addon answered");
                    assert_eq!(meta.name, "Slow Meta");
                });
            }
        });
        assert_eq!(
            backend.calls.load(Ordering::SeqCst),
            1,
            "the second caller reused the fetch in flight"
        );
    }
}

#[cfg(test)]
mod enrich_cache_tests {
    use super::*;

    /// Answers no metas: the test seeds the caches directly, so it exercises only the enrichment
    /// decision (a cache hit must not depend on the addon or on TMDB).
    struct NoBackend;

    impl Backend for NoBackend {
        fn catalogs(&self) -> Vec<CatalogInfo> {
            Vec::new()
        }
        fn catalog_page(
            &self,
            _key: &str,
            _skip: u32,
            _genre: Option<&str>,
        ) -> Fetch<MetaPreview> {
            crate::shim_backend::Fetch::ok(Vec::new(), 1, 1)
        }
        fn search(&self, _query: &str) -> Vec<(CatalogInfo, Vec<MetaPreview>)> {
            Vec::new()
        }
        fn meta(&self, _type_: &str, _id: &str) -> Fetch<Meta> {
            Fetch::ok(Vec::new(), 0, 1)
        }
        fn streams(
            &self,
            _type_: &str,
            _id: &str,
            _deadline: Duration,
            _on_batch: &mut dyn FnMut(&[Stream]),
        ) -> Vec<Stream> {
            Vec::new()
        }
        fn subtitles(&self, _type_: &str, _id: &str) -> Vec<plx_stremio::model::Subtitle> {
            Vec::new()
        }
    }

    /// A cached enrichment is the whole answer. The test binary has no TMDB key and the meta has
    /// no trailer, so nothing on the fresh path could produce these two fields: if the cache were
    /// not consulted first, the row would keep neither.
    #[test]
    fn a_cached_enrichment_is_applied_without_asking_tmdb() {
        let shim = Arc::new(Shim::new(Arc::new(NoBackend), Config::default()));
        let rk = shim.keys.key_of(&Ident::Title {
            type_: "movie".into(),
            id: "tt1".into(),
        });
        shim.metas.insert(
            "movie",
            "tt1",
            Arc::new(Meta {
                id: "tt1".into(),
                type_: "movie".into(),
                name: "Title".into(),
                ..Default::default()
            }),
        );
        shim.enrich.insert(
            "movie",
            "tt1",
            Enrichment {
                roles: Some(json!([{"name": "Cached Actor"}])),
                extras: Some(json!({"Video": [{"title": "Cached Trailer"}]})),
                related: Some(RelatedSource::Movies(Vec::new())),
                // raw videos are part of a complete row now — the trailer shelf
                // reads them instead of re-fetching TMDB on every detail open.
                videos: Some(plx_stremio::addons_tmdb::TmdbVideos::default()),
                // the vote was asked for and kept too: a complete row, score included.
                score: Some(8.4),
                score_fetched: true,
                ..Default::default()
            },
        );
        let mut row = json!({"ratingKey": rk.0});
        shim.enrich_row(rk, &mut row);
        assert_eq!(row["Role"][0]["name"], "Cached Actor");
        assert_eq!(row["Extras"]["Video"][0]["title"], "Cached Trailer");
        assert_eq!(row["Rating"][0]["image"], "themoviedb://image.rating");
        assert_eq!(row["Rating"][0]["value"], 8.4);
    }

    /// The PLAY read (`probe_index.is_some()`) sync-fills the cached TMDB
    /// roles onto a leaf built from addon names only, so the in-player Cast panel
    /// never reads blank headshots on a cold resume that never opened detail. The
    /// complete cached enrichment answers without a TMDB exchange.
    #[test]
    fn the_play_read_sync_fills_tmdb_roles_onto_a_names_only_leaf() {
        let shim = Arc::new(Shim::new(Arc::new(NoBackend), Config::default()));
        let rk = shim.keys.key_of(&Ident::Title {
            type_: "movie".into(),
            id: "tt9".into(),
        });
        shim.metas.insert(
            "movie",
            "tt9",
            Arc::new(Meta {
                id: "tt9".into(),
                type_: "movie".into(),
                name: "Title".into(),
                cast: vec!["Actor One".into()],
                ..Default::default()
            }),
        );
        shim.enrich.insert(
            "movie",
            "tt9",
            Enrichment {
                roles: Some(json!([{
                    "tag": "Actor One",
                    "role": "Hero",
                    "thumb": "https://image.tmdb.org/t/p/w185/actor1.jpg"
                }])),
                related: Some(RelatedSource::Movies(Vec::new())),
                videos: Some(plx_stremio::addons_tmdb::TmdbVideos::default()),
                score_fetched: true,
                ..Default::default()
            },
        );
        // The leaf the play read builds carries the addon name only, no thumb.
        let (row, _, _) = shim.item_probed(rk, Some(0)).expect("the movie leaf");
        assert_eq!(row["Role"][0]["tag"], "Actor One");
        assert_eq!(
            row["Role"][0]["thumb"], "https://image.tmdb.org/t/p/w185/actor1.jpg",
            "the play read sync-filled the TMDB headshot"
        );
        assert_eq!(row["Role"][0]["role"], "Hero");
        // A plain detail-style read (`probe_index` none) is NOT filled here: the
        // metadata route enriches it itself, and listings must stay cheap.
        let (plain, _, _) = shim.item_probed(rk, None).expect("the movie leaf");
        assert!(
            plain["Role"][0].get("thumb").is_none(),
            "only the play read sync-fills"
        );
    }

    /// The play-read fill survives with `Role[]` only: enrichment's trailers and TMDB
    /// rating (stamped under the title's key) are restored away, whatever the cache held.
    #[test]
    fn the_play_fill_keeps_only_the_roles() {
        let shim = Arc::new(Shim::new(Arc::new(NoBackend), Config::default()));
        let rk = shim.keys.key_of(&Ident::Title {
            type_: "movie".into(),
            id: "tt10".into(),
        });
        shim.metas.insert(
            "movie",
            "tt10",
            Arc::new(Meta {
                id: "tt10".into(),
                type_: "movie".into(),
                name: "Title".into(),
                cast: vec!["Actor One".into()],
                ..Default::default()
            }),
        );
        shim.enrich.insert(
            "movie",
            "tt10",
            Enrichment {
                roles: Some(json!([{
                    "tag": "Actor One",
                    "role": "Hero",
                    "thumb": "https://image.tmdb.org/t/p/w185/actor1.jpg"
                }])),
                extras: Some(json!({"Video": [{"title": "Cached Trailer"}]})),
                related: Some(RelatedSource::Movies(Vec::new())),
                videos: Some(plx_stremio::addons_tmdb::TmdbVideos::default()),
                score: Some(8.4),
                score_fetched: true,
                ..Default::default()
            },
        );
        let (row, _, _) = shim.item_probed(rk, Some(0)).expect("the movie leaf");
        assert_eq!(row["Role"][0]["thumb"], "https://image.tmdb.org/t/p/w185/actor1.jpg");
        assert!(row.get("Extras").is_none(), "enrichment trailers do not ride the play row");
        assert!(row.get("Rating").is_none(), "the TMDB vote does not ride the play row");
    }

    /// A row written before the related shelf was kept is treated as incomplete: applying it and
    /// returning would leave that title with a live TMDB call on every shelf for a month.
    #[test]
    fn an_enrichment_without_the_shelf_is_refreshed() {
        let shim = Arc::new(Shim::new(Arc::new(NoBackend), Config::default()));
        let rk = shim.keys.key_of(&Ident::Title {
            type_: "movie".into(),
            id: "tt3".into(),
        });
        shim.metas.insert(
            "movie",
            "tt3",
            Arc::new(Meta {
                id: "tt3".into(),
                type_: "movie".into(),
                name: "Title".into(),
                ..Default::default()
            }),
        );
        shim.enrich.insert("movie", "tt3", Enrichment::default());
        let mut row = json!({"ratingKey": rk.0});
        shim.enrich_row(rk, &mut row);
        assert!(
            row.get("Role").is_none(),
            "the old-shape entry was not taken as the answer"
        );
    }

    /// A row written before the TMDB vote was kept (`score_fetched` false, the serde default
    /// for every pre-existing stored row) is incomplete even when its shelf and videos are
    /// present: it is refreshed once so the vote lands, not applied as the final answer.
    #[test]
    fn an_enrichment_written_before_the_vote_was_kept_is_refreshed() {
        let shim = Arc::new(Shim::new(Arc::new(NoBackend), Config::default()));
        let rk = shim.keys.key_of(&Ident::Title { type_: "movie".into(), id: "tt4".into() });
        shim.metas.insert(
            "movie",
            "tt4",
            Arc::new(Meta { id: "tt4".into(), type_: "movie".into(), name: "Title".into(), ..Default::default() }),
        );
        shim.enrich.insert(
            "movie",
            "tt4",
            Enrichment {
                roles: Some(json!([{"name": "Legacy Actor"}])),
                related: Some(RelatedSource::Movies(Vec::new())),
                videos: Some(plx_stremio::addons_tmdb::TmdbVideos::default()),
                ..Default::default()
            },
        );
        let mut row = json!({"ratingKey": rk.0});
        shim.enrich_row(rk, &mut row);
        assert!(row.get("Role").is_none(), "the pre-vote row was refreshed, not applied");
    }

    /// A completed fetch that found no TMDB vote (`score_fetched`, no score) is complete: it
    /// is applied as cached and must not refetch on every detail open.
    #[test]
    fn a_fetched_enrichment_without_a_vote_is_complete_and_not_refetched() {
        let shim = Arc::new(Shim::new(Arc::new(NoBackend), Config::default()));
        let rk = shim.keys.key_of(&Ident::Title { type_: "movie".into(), id: "tt5".into() });
        shim.metas.insert(
            "movie",
            "tt5",
            Arc::new(Meta { id: "tt5".into(), type_: "movie".into(), name: "Title".into(), ..Default::default() }),
        );
        shim.enrich.insert(
            "movie",
            "tt5",
            Enrichment {
                roles: Some(json!([{"name": "Voteless Actor"}])),
                related: Some(RelatedSource::Movies(Vec::new())),
                videos: Some(plx_stremio::addons_tmdb::TmdbVideos::default()),
                score_fetched: true,
                ..Default::default()
            },
        );
        let mut row = json!({"ratingKey": rk.0});
        shim.enrich_row(rk, &mut row);
        assert_eq!(row["Role"][0]["name"], "Voteless Actor", "the cached row answered");
        assert!(row.get("Rating").is_none(), "no vote, no TMDB entry");
    }

    /// The `More Like This` shelf comes from the same persisted entry: a fresh fetch would need
    /// the TMDB key this binary does not have, so a 200 with the row proves the cache answered.
    #[test]
    fn a_cached_enrichment_answers_the_related_shelf_without_tmdb() {
        let shim = Arc::new(Shim::new(Arc::new(NoBackend), Config::default()));
        let rk = shim.keys.key_of(&Ident::Title {
            type_: "movie".into(),
            id: "tt2".into(),
        });
        shim.enrich.insert(
            "movie",
            "tt2",
            Enrichment {
                tmdb_id: 999,
                related: Some(RelatedSource::Movies(vec![TmdbMovie {
                    id: 603,
                    title: "Recommended".into(),
                    ..Default::default()
                }])),
                ..Default::default()
            },
        );
        let response = shim.related_hub(rk);
        assert_eq!(response.status, 200);
        let body: Value = serde_json::from_slice(&response.body).unwrap();
        let hub = &body["MediaContainer"]["Hub"][0];
        assert_eq!(hub["title"], "More Like This");
        assert_eq!(hub["Metadata"][0]["title"], "Recommended");
    }
}

#[cfg(test)]
mod playback_regressions {
    use super::*;

    /// A movie whose stream addon answers late: the detail read must not wait for it.
    struct SlowStreamBackend;

    impl Backend for SlowStreamBackend {
        fn catalogs(&self) -> Vec<CatalogInfo> {
            Vec::new()
        }
        fn catalog_page(
            &self,
            _key: &str,
            _skip: u32,
            _genre: Option<&str>,
        ) -> Fetch<MetaPreview> {
            crate::shim_backend::Fetch::ok(Vec::new(), 1, 1)
        }
        fn search(&self, _query: &str) -> Vec<(CatalogInfo, Vec<MetaPreview>)> {
            Vec::new()
        }
        fn meta(&self, type_: &str, id: &str) -> Fetch<Meta> {
            if type_ == "movie" && id == "slow-movie" {
                Fetch::ok(vec![Meta {
                    id: id.into(),
                    type_: type_.into(),
                    name: "Slow Movie".into(),
                    runtime: Some("2 h".into()),
                    ..Default::default()
                }], 1, 1)
            } else {
                Fetch::ok(Vec::new(), 0, 1)
            }
        }
        fn streams(
            &self,
            _type_: &str,
            _id: &str,
            _deadline: Duration,
            _on_batch: &mut dyn FnMut(&[Stream]),
        ) -> Vec<Stream> {
            std::thread::sleep(Duration::from_millis(400));
            vec![Stream {
                url: Some("https://example.invalid/slow.mkv".into()),
                name: Some("Slow\n1080p".into()),
                addon_name: "Slow".into(),
                addon_id: "slow".into(),
                ..Default::default()
            }]
        }
        fn subtitles(&self, _type_: &str, _id: &str) -> Vec<plx_stremio::model::Subtitle> {
            Vec::new()
        }
    }

    #[test]
    fn a_detail_read_does_not_wait_for_a_slow_stream_addon() {
        let shim = Arc::new(Shim::new(Arc::new(SlowStreamBackend), Config::default()));
        let rk = shim.keys.key_of(&Ident::Title {
            type_: "movie".into(),
            id: "slow-movie".into(),
        });
        let get = || Request {
            method: "GET".into(),
            path: format!("/library/metadata/{rk}"),
            query: HashMap::new(),
            headers: HashMap::new(),
            body: Vec::new(),
        };
        let started = Instant::now();
        let response = shim.handle(&get());
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(100),
            "a detail read waited {elapsed:?} for streams"
        );
        let body: Value = serde_json::from_slice(&response.body).unwrap();
        let media = body["MediaContainer"]["Metadata"][0]["Media"]
            .as_array()
            .unwrap();
        assert_eq!(media.len(), 1, "the placeholder Part stands in");
        assert_eq!(media[0]["title"], "Finding streams…");
        assert_eq!(media[0]["addon_name"], "", "the placeholder names no addon");

        // The slot's background fetch keeps running; once it lands, the same read has the real
        // Media instead of the placeholder.
        for _ in 0..100 {
            let body: Value = serde_json::from_slice(&shim.handle(&get()).body).unwrap();
            let media = body["MediaContainer"]["Metadata"][0]["Media"]
                .as_array()
                .unwrap();
            if media[0]["addon_name"] == "Slow" {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("the background stream fetch never reached the detail row");
    }

    /// the whole fork path in one test — the probe finds a named final credits
    /// chapter, the shim publishes it as a PMS Marker on the item, and the app's existing
    /// `convert_markers` can therefore arm Up Next without a new screen or machine.
    #[test]
    fn a_named_credits_chapter_reaches_the_item_as_a_pms_marker() {
        let shim = Arc::new(Shim::new(
            Arc::new(crate::shim_fake::FakeBackend),
            Config::default(),
        ));
        let rk = shim.keys.key_of(&Ident::Title {
            type_: "movie".into(),
            id: "tt1254207".into(),
        });
        shim.probes.set_prober(Arc::new(|_, _| {
            Ok(crate::shim_probe::ProbeInfo {
                container: "mkv".into(),
                duration_ms: 9_654_048,
                video_decodable: true,
                chapters: vec![
                    crate::shim_probe::Chapter {
                        start_ms: 0,
                        end_ms: 90_000,
                        title: "Opening Titles".into(),
                    },
                    crate::shim_probe::Chapter {
                        start_ms: 9_057_631,
                        end_ms: 9_654_048,
                        title: "End Credits".into(),
                    },
                ],
                ..Default::default()
            })
        }));
        let (row, verdict, _) = shim.item_probed(rk, Some(0)).expect("a probed item");
        assert!(matches!(verdict, Some(Ok(_))), "the prober answered");
        let markers = row["Marker"].as_array().expect("markers on the item");
        assert_eq!(markers.len(), 2);
        assert_eq!(markers[0]["type"], "credits");
        assert_eq!(markers[0]["startTimeOffset"], 9_057_631);
        assert_eq!(markers[0]["final"], true);
        assert_eq!(markers[1]["type"], "intro");
        assert_eq!(markers[1]["endTimeOffset"], 90_000);
        assert_eq!(markers[1]["final"], false);
        let chapters = row["Chapter"].as_array().expect("the file's chapter list");
        assert_eq!(chapters.len(), 2);
        assert_eq!(chapters[0]["tag"], "Opening Titles");
        assert_eq!(chapters[1]["startTimeOffset"], 9_057_631);
        assert_eq!(chapters[1]["tag"], "End Credits");
        // No per-chapter stills exist in a container: each chapter carries the
        // item's backdrop, which the strip asks for at still size.
        assert_eq!(chapters[0]["thumb"], row["art"]);
        assert_eq!(chapters[1]["thumb"], row["art"]);
    }

    /// An episode's chapters carry the EPISODE's still (`thumb`), not the show
    /// backdrop (`art`) every episode shares — the publish site's episode branch,
    /// end to end. The fake series keeps the two pictures distinct per episode.
    #[test]
    fn an_episodes_chapters_carry_the_episode_still_not_the_show_backdrop() {
        let shim = Arc::new(Shim::new(
            Arc::new(crate::shim_fake::FakeBackend),
            Config::default(),
        ));
        let rk = shim.episode_key(crate::shim_fake::FAKE_SERIES_ID, "fake:series:1:1:1");
        shim.probes.set_prober(Arc::new(|_, _| {
            Ok(crate::shim_probe::ProbeInfo {
                container: "mkv".into(),
                duration_ms: 600_000,
                video_decodable: true,
                chapters: vec![
                    crate::shim_probe::Chapter {
                        start_ms: 0,
                        end_ms: 300_000,
                        title: "Chapter 01".into(),
                    },
                    crate::shim_probe::Chapter {
                        start_ms: 300_000,
                        end_ms: 600_000,
                        title: "Chapter 02".into(),
                    },
                ],
                ..Default::default()
            })
        }));
        let (row, verdict, _) = shim.item_probed(rk, Some(0)).expect("a probed episode");
        assert!(matches!(verdict, Some(Ok(_))), "the prober answered");
        assert_ne!(row["thumb"], row["art"], "fixture premise: still and show backdrop differ");// The leaf carries the show's cast as Role[] (the fake series meta casts
        // "Blender Studio"), so the playing item's Cast panel has data on a cold
        // episode resume, not only after a show-detail visit.
        assert_eq!(row["Role"][0]["tag"], "Blender Studio");
        let chapters = row["Chapter"].as_array().expect("the episode's chapter list");
        assert_eq!(chapters.len(), 2);
        assert_eq!(chapters[0]["thumb"], row["thumb"], "the episode's own still");
        assert_eq!(chapters[1]["thumb"], row["thumb"]);
        assert_ne!(chapters[0]["thumb"], row["art"], "not the shared show backdrop");
    }

    /// a chapter-less file still gets a credits boundary from a warmed SkipDB
    /// answer. The answer is injected as the SAME PMS Marker shape, so the app never learns which
    /// source supplied it.
    #[test]
    fn a_warmed_skipdb_outro_reaches_the_item_as_a_pms_marker() {
        let shim = Arc::new(Shim::new(
            Arc::new(crate::shim_fake::FakeBackend),
            Config::default(),
        ));
        let rk = shim.keys.key_of(&Ident::Title {
            type_: "movie".into(),
            id: "tt1254207".into(),
        });
        shim.skipdb.put_for_test(
            "tt1254207|None|None".into(),
            Some((1_200_000, 1_260_000)),
        );
        shim.probes.set_prober(Arc::new(|_, _| {
            Ok(crate::shim_probe::ProbeInfo {
                container: "mkv".into(),
                duration_ms: 1_260_000,
                video_decodable: true,
                ..Default::default()
            })
        }));
        let (row, _, _) = shim.item_probed(rk, Some(0)).expect("a probed item");
        let markers = row["Marker"].as_array().expect("a credits marker");
        assert_eq!(markers[0]["type"], "credits");
        assert_eq!(markers[0]["startTimeOffset"], 1_200_000);
    }

    /// Preference and suppression, pinned together: a seeded IntroDB outro wins
    /// over a seeded SkipDB outro — and, with SkipDB COLD, a cached IntroDB outro
    /// spawns no SkipDB lookup at all (its cache stays cold after the read).
    #[test]
    fn an_introdb_outro_wins_over_skipdb_and_suppresses_its_lookup() {
        let probe = |shim: &Shim| {
            shim.probes.set_prober(Arc::new(|_, _| {
                Ok(crate::shim_probe::ProbeInfo {
                    container: "mkv".into(),
                    duration_ms: 1_260_000,
                    video_decodable: true,
                    ..Default::default()
                })
            }));
        };
        let seeded_intro_outro = |shim: &Shim| {
            shim.introdb.put_for_test(
                "tt1254207|None|None".into(),
                Some(crate::shim_introdb::Segments {
                    intro: None,
                    recap: None,
                    outro: Some((1_100_000, 1_260_000)),
                }),
            );
        };
        // Preference: both seeded, IntroDB's boundary is the published one.
        let shim = Arc::new(Shim::new(
            Arc::new(crate::shim_fake::FakeBackend),
            Config::default(),
        ));
        let rk = shim.keys.key_of(&Ident::Title {
            type_: "movie".into(),
            id: "tt1254207".into(),
        });
        seeded_intro_outro(&shim);
        shim.skipdb.put_for_test(
            "tt1254207|None|None".into(),
            Some((1_200_000, 1_260_000)),
        );
        probe(&shim);
        let (row, _, _) = shim.item_probed(rk, Some(0)).expect("a probed item");
        let markers = row["Marker"].as_array().expect("a credits marker");
        let credits = markers
            .iter()
            .find(|m| m["type"] == "credits")
            .expect("credits");
        assert_eq!(credits["startTimeOffset"], 1_100_000, "IntroDB's outro wins");

        // Suppression: SkipDB cold, IntroDB outro cached — no lookup settles.
        let shim = Arc::new(Shim::new(
            Arc::new(crate::shim_fake::FakeBackend),
            Config::default(),
        ));
        let rk = shim.keys.key_of(&Ident::Title {
            type_: "movie".into(),
            id: "tt1254207".into(),
        });
        seeded_intro_outro(&shim);
        probe(&shim);
        let _ = shim.item_probed(rk, Some(0)).expect("a probed item");
        assert!(
            shim.skipdb.get("tt1254207|None|None").is_none(),
            "a cached IntroDB outro spawns no SkipDB lookup"
        );
    }

    /// The parallel fallback at read level: IntroDB definitively empty (seeded
    /// miss) leaves the credits ending to the seeded SkipDB answer, whether the
    /// lookup ran on the detached worker or inline (serial-TLS firmware).
    #[test]
    fn a_seeded_skipdb_outro_fills_when_introdb_is_definitively_empty() {
        let shim = Arc::new(Shim::new(
            Arc::new(crate::shim_fake::FakeBackend),
            Config::default(),
        ));
        let rk = shim.keys.key_of(&Ident::Title {
            type_: "movie".into(),
            id: "tt1254207".into(),
        });
        shim.introdb.put_for_test("tt1254207|None|None".into(), None);
        shim.skipdb.put_for_test(
            "tt1254207|None|None".into(),
            Some((1_200_000, 1_260_000)),
        );
        shim.probes.set_prober(Arc::new(|_, _| {
            Ok(crate::shim_probe::ProbeInfo {
                container: "mkv".into(),
                duration_ms: 1_260_000,
                video_decodable: true,
                ..Default::default()
            })
        }));
        let (row, _, _) = shim.item_probed(rk, Some(0)).expect("a probed item");
        let markers = row["Marker"].as_array().expect("a credits marker");
        let credits = markers
            .iter()
            .find(|m| m["type"] == "credits")
            .expect("credits");
        assert_eq!(credits["startTimeOffset"], 1_200_000);
    }

    /// A generic-chapter title gets BOTH boundaries from a warmed IntroDB answer. Neither
    /// chapter is named, so without the crowd-sourced answer there would be no markers at all.
    #[test]
    fn warmed_introdb_segments_reach_the_item_as_pms_markers() {
        let shim = Arc::new(Shim::new(
            Arc::new(crate::shim_fake::FakeBackend),
            Config::default(),
        ));
        let rk = shim.keys.key_of(&Ident::Title {
            type_: "movie".into(),
            id: "tt1254207".into(),
        });
        shim.introdb.put_for_test(
            "tt1254207|None|None".into(),
            Some(crate::shim_introdb::Segments {
                intro: Some((2_500, 58_000)),
                recap: None,
                outro: Some((1_200_000, 1_260_000)),
            }),
        );
        shim.probes.set_prober(Arc::new(|_, _| {
            Ok(crate::shim_probe::ProbeInfo {
                container: "mkv".into(),
                duration_ms: 1_260_000,
                video_decodable: true,
                chapters: vec![
                    crate::shim_probe::Chapter { title: "Chapter 1".into(), start_ms: 0, end_ms: 120_000 },
                    crate::shim_probe::Chapter { title: "Chapter 2".into(), start_ms: 120_000, end_ms: 1_260_000 },
                ],
                ..Default::default()
            })
        }));
        let (row, _, _) = shim.item_probed(rk, Some(0)).expect("a probed item");
        let markers = row["Marker"].as_array().expect("markers on the item");
        assert_eq!(markers.len(), 2, "a front boundary and an ending");
        let intro = markers.iter().find(|m| m["type"] == "intro").expect("intro");
        assert_eq!(intro["startTimeOffset"], 2_500);
        assert_eq!(intro["endTimeOffset"], 58_000);
        let credits = markers.iter().find(|m| m["type"] == "credits").expect("credits");
        assert_eq!(credits["startTimeOffset"], 1_200_000);
        assert_eq!(credits["final"], true);
    }

    /// Nuvio shows a distinct Skip Recap for the "previously on" segment. A
    /// warmed IntroDB answer that has BOTH a recap and an intro must publish both markers: the old
    /// `intro.or(recap)` shipped only the intro and dropped the recap on nearly every episode.
    #[test]
    fn warmed_recap_and_intro_are_both_published_as_distinct_markers() {
        let shim = Arc::new(Shim::new(
            Arc::new(crate::shim_fake::FakeBackend),
            Config::default(),
        ));
        let rk = shim.keys.key_of(&Ident::Title {
            type_: "movie".into(),
            id: "tt1254207".into(),
        });
        shim.introdb.put_for_test(
            "tt1254207|None|None".into(),
            Some(crate::shim_introdb::Segments {
                intro: Some((95_000, 150_000)),
                recap: Some((0, 90_000)),
                outro: None,
            }),
        );
        shim.probes.set_prober(Arc::new(|_, _| {
            Ok(crate::shim_probe::ProbeInfo {
                container: "mkv".into(),
                duration_ms: 1_260_000,
                video_decodable: true,
                chapters: vec![
                    crate::shim_probe::Chapter { title: "Chapter 1".into(), start_ms: 0, end_ms: 1_260_000,}
                ],
                ..Default::default()
            })
        }));
        let (row, _, _) = shim.item_probed(rk, Some(0)).expect("a probed item");
        let markers = row["Marker"].as_array().expect("markers on the item");
        assert_eq!(markers.len(), 2, "both front-of-file segments are offered");
        let recap = markers.iter().find(|m| m["type"] == "recap").expect("a recap marker");
        assert_eq!(recap["startTimeOffset"], 0);
        assert_eq!(recap["endTimeOffset"], 90_000);
        let intro = markers.iter().find(|m| m["type"] == "intro").expect("an intro marker");
        assert_eq!(intro["startTimeOffset"], 95_000);
        assert_eq!(intro["endTimeOffset"], 150_000);
    }

    /// IntroDB keys TV by the SERIES IMDb id + S/E, not by an episode's own IMDb id. Prefer the
    /// series row when it carries one, even if an addon wrote an episode id into the video prefix.
    #[test]
    fn an_episode_lookup_uses_the_series_imdb_id_not_an_episode_id() {
        let shim = Arc::new(Shim::new(
            Arc::new(crate::shim_fake::FakeBackend),
            Config::default(),
        ));
        let rk = shim.episode_key("tt0944947", "tt0600225:1:2");
        let ident = shim.keys.ident(rk).expect("an episode ident");
        assert_eq!(
            shim.skipdb_key(&ident),
            Some(("tt0944947".into(), Some(1), Some(2)))
        );
        // A show row is not playable and must not burn a movie-mode lookup.
        let show = Ident::Title { type_: "series".into(), id: "tt0944947".into() };
        assert_eq!(shim.introdb_segments(&show, 1_000_000, 3_000), None);
    }

    #[test]
    fn an_inflight_stream_list_cannot_direct_play_a_placeholder() {
        let shim = Arc::new(Shim::new(
            Arc::new(crate::shim_fake::FakeBackend),
            Config::default(),
        ));
        let rk = shim.keys.key_of(&Ident::Title {
            type_: "movie".into(),
            id: "tt1254207".into(),
        });
        shim.stream_state.streams.lock().unwrap().insert(
            rk,
            Arc::new(StreamSlot {
                started: Instant::now() - Duration::from_secs(90),
                state: Mutex::new(SlotState::default()),
                cv: Condvar::new(),
            }),
        );
        shim.probes
            .set_prober(Arc::new(|_, _| panic!("no stream exists to probe")));
        let request = Request {
            method: "GET".into(),
            path: "/video/:/transcode/universal/decision".into(),
            query: HashMap::from([("path".into(), format!("/library/metadata/{rk}"))]),
            headers: HashMap::new(),
            body: Vec::new(),
        };
        let response = shim.handle(&request);
        let body: Value = serde_json::from_slice(&response.body).unwrap();
        assert_eq!(body["MediaContainer"]["generalDecisionCode"], 2000);
    }

    // the standard PMS track write-back must land in the same slot the
    // fork-owned picker uses, or a pick made through the player silently reverts.
    #[test]
    fn a_put_to_a_part_commits_the_same_pick_as_nuvio_select() {
        let shim = Arc::new(Shim::new(
            Arc::new(crate::shim_fake::FakeBackend),
            Config::default(),
        ));
        let rk = shim.keys.key_of(&Ident::Title {
            type_: "movie".into(),
            id: "tt1254207".into(),
        });
        shim.stream_state.streams.lock().unwrap().insert(
            rk,
            Arc::new(StreamSlot {
                started: Instant::now(),
                state: Mutex::new(SlotState {
                    streams: vec![
                        Stream { url: Some("https://example.invalid/a.mkv".into()), ..Default::default() },
                        Stream { url: Some("https://example.invalid/b.mkv".into()), ..Default::default() },
                    ],
                    done: true,
                    ..Default::default()
                }),
                cv: Condvar::new(),
            }),
        );
        let chosen = rk.0 * PART_STRIDE + 1;
        let put = Request {
            method: "PUT".into(),
            path: format!("/library/parts/{chosen}/0/file.mkv"),
            query: HashMap::from([("allParts".into(), "1".into())]),
            headers: HashMap::new(),
            body: Vec::new(),
        };
        assert_eq!(shim.handle(&put).status, 200);
        let slot = shim.stream_state.streams.lock().unwrap().get(&rk).unwrap().clone();
        assert_eq!(slot.state.lock().unwrap().selected, Some(1), "the PUT must commit the pick");

        // The fork-owned route addresses the same slot by ratingKey and arrival index.
        let select = Request {
            method: "POST".into(),
            path: "/nuvio/select".into(),
            query: HashMap::from([
                ("ratingKey".into(), rk.to_string()),
                ("index".into(), "0".into()),
            ]),
            headers: HashMap::new(),
            body: Vec::new(),
        };
        assert_eq!(shim.handle(&select).status, 200);
        assert_eq!(slot.state.lock().unwrap().selected, Some(0), "both routes share one pick");
    }

    #[test]
    fn decision_carries_probed_hevc_dovi_tracks_and_refuses_missing_selection() {
        let shim = Arc::new(Shim::new(
            Arc::new(crate::shim_fake::FakeBackend),
            Config::default(),
        ));
        let rk = shim.keys.key_of(&Ident::Title {
            type_: "movie".into(),
            id: "tt1254207".into(),
        });
        shim.stream_state.streams.lock().unwrap().insert(
            rk,
            Arc::new(StreamSlot {
                started: Instant::now(),
                state: Mutex::new(SlotState {
                    streams: vec![Stream {
                        url: Some("https://example.invalid/media.mkv".into()),
                        ..Default::default()
                    }],
                    done: true,
                    ..Default::default()
                }),
                cv: Condvar::new(),
            }),
        );
        shim.probes.set_prober(Arc::new(|_, _| {
            Ok(crate::shim_probe::ProbeInfo {
                container: "mkv".into(),
                duration_ms: 90000,
                size: 1000,
                video_decodable: true,
                video: Some(crate::shim_probe::Video {
                    codec: "hevc".into(),
                    width: 3840,
                    height: 2160,
                    fps: 23.976,
                    dovi: Some(crate::shim_probe::Dovi {
                        profile: 8,
                        level: 6,
                        bl_compat: 1,
                        rpu: true,
                        bl: true,
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                audio: vec![crate::shim_probe::Audio {
                    codec: "eac3".into(),
                    channels: 6,
                    decodable: true,
                    ..Default::default()
                }],
                subtitles: vec![crate::shim_probe::Sub {
                    codec: "subrip".into(),
                    language: "eng".into(),
                    ..Default::default()
                }],
                chapters: Vec::new(),
            })
        }));
        let mut request = Request {
            method: "GET".into(),
            path: "/video/:/transcode/universal/decision".into(),
            query: HashMap::from([("path".into(), format!("/library/metadata/{rk}"))]),
            headers: HashMap::new(),
            body: vec![],
        };
        let response = shim.handle(&request);
        let body: Value = serde_json::from_slice(&response.body).unwrap();
        let media = &body["MediaContainer"]["Metadata"][0]["Media"][0];
        assert_eq!(media["videoCodec"], "hevc");
        assert_eq!(media["audioCodec"], "eac3");
        assert_eq!(media["Part"][0]["Stream"][0]["DOVIProfile"], 8);
        assert_eq!(media["Part"][0]["Stream"].as_array().unwrap().len(), 3);
        request.query.insert("mediaIndex".into(), "99".into());
        let response = shim.handle(&request);
        let body: Value = serde_json::from_slice(&response.body).unwrap();
        assert_eq!(body["MediaContainer"]["generalDecisionCode"], 2000);
    }

    /// The reported failure (USA TV Next, issue #1): the ranked-leading stream is a CMAF
    /// (fragmented-MP4) manifest the probe refuses, and the whole channel refused to play. A
    /// failing leading stream must not take the channel down with it: the decision answers with
    /// the best stream after it that the HLS demuxer can open, and its probed fields are the ones
    /// published for the Part the player will request.
    #[test]
    fn a_failing_leading_stream_falls_back_to_one_that_opens() {
        let shim = Arc::new(Shim::new(
            Arc::new(crate::shim_fake::FakeBackend),
            Config::default(),
        ));
        let rk = shim.keys.key_of(&Ident::Title {
            type_: "movie".into(),
            id: "tt1254207".into(),
        });
        shim.stream_state.streams.lock().unwrap().insert(
            rk,
            Arc::new(StreamSlot {
                started: Instant::now(),
                state: Mutex::new(SlotState {
                    streams: vec![
                        Stream {
                            url: Some("https://cdn.invalid/fhd/index.m3u8".into()),
                            name: Some("FHD".into()),
                            ..Default::default()
                        },
                        Stream {
                            url: Some("https://cdn.invalid/sd/index.m3u8".into()),
                            name: Some("SD".into()),
                            ..Default::default()
                        },
                    ],
                    done: true,
                    ..Default::default()
                }),
                cv: Condvar::new(),
            }),
        );
        shim.probes.set_prober(Arc::new(|url: &str, _| {
            if url.contains("/fhd/") {
                Err("fragmented-MP4 HLS is not supported".into())
            } else {
                Ok(crate::shim_probe::ProbeInfo {
                    container: "hls".into(),
                    video_decodable: true,
                    video: Some(crate::shim_probe::Video {
                        codec: "h264".into(),
                        width: 1280,
                        height: 720,
                        ..Default::default()
                    }),
                    audio: vec![crate::shim_probe::Audio {
                        codec: "aac".into(),
                        decodable: true,
                        ..Default::default()
                    }],
                    ..Default::default()
                })
            }
        }));
        let request = Request {
            method: "GET".into(),
            path: "/video/:/transcode/universal/decision".into(),
            query: HashMap::from([
                ("path".into(), format!("/library/metadata/{rk}")),
                ("mediaIndex".into(), "0".into()),
            ]),
            headers: HashMap::new(),
            body: vec![],
        };
        let response = shim.handle(&request);
        let body: Value = serde_json::from_slice(&response.body).unwrap();
        let container = &body["MediaContainer"];
        assert_eq!(container["generalDecisionCode"], 1000, "{body}");
        let media = &container["Metadata"][0]["Media"][0];
        assert_eq!(
            media["videoCodec"], "h264",
            "the fallback's probed fields must be published, not the failed stream's: {body}"
        );
        let part = media["Part"][0]["key"].as_str().unwrap();
        assert!(
            part.contains(&format!("/library/parts/{}/", rk.0 * PART_STRIDE + 1)),
            "the Part must address the stream that was probed: {part}"
        );
    }

    /// A leading stream that probes OK but that this TV cannot decode (an undecodable
    /// codec) must not refuse the title either: the decision walks this same fallback
    /// before refusing. The next stream here is HEVC+E-AC-3 HLS — a rendition the walk's
    /// old local h264+aac gate skipped even though the demuxer accepts it.
    #[test]
    fn a_refused_leading_stream_falls_back_to_an_hevc_live_candidate() {
        let shim = Arc::new(Shim::new(
            Arc::new(crate::shim_fake::FakeBackend),
            Config::default(),
        ));
        let rk = shim.keys.key_of(&Ident::Title {
            type_: "movie".into(),
            id: "tt1254207".into(),
        });
        shim.stream_state.streams.lock().unwrap().insert(
            rk,
            Arc::new(StreamSlot {
                started: Instant::now(),
                state: Mutex::new(SlotState {
                    streams: vec![
                        Stream {
                            url: Some("https://cdn.invalid/fhd/index.m3u8".into()),
                            name: Some("FHD".into()),
                            ..Default::default()
                        },
                        Stream {
                            url: Some("https://cdn.invalid/sd/index.m3u8".into()),
                            name: Some("SD".into()),
                            ..Default::default()
                        },
                    ],
                    done: true,
                    ..Default::default()
                }),
                cv: Condvar::new(),
            }),
        );
        let hls = |codec: &str, audio: &str, decodable_video: bool|
            crate::shim_probe::ProbeInfo {
                container: "hls".into(),
                video_decodable: decodable_video,
                video: Some(crate::shim_probe::Video {
                    codec: codec.into(),
                    width: 1280,
                    height: 720,
                    ..Default::default()
                }),
                audio: vec![crate::shim_probe::Audio {
                    codec: audio.into(),
                    decodable: true,
                    ..Default::default()
                }],
                ..Default::default()
            };
        shim.probes.set_prober(Arc::new(move |url: &str, _| {
            if url.contains("/fhd/") {
                // Opens fine, but this TV cannot decode VP9 video: refusal, not an error.
                Ok(hls("vp9", "aac", false))
            } else {
                Ok(hls("hevc", "eac3", true))
            }
        }));
        let request = Request {
            method: "GET".into(),
            path: "/video/:/transcode/universal/decision".into(),
            query: HashMap::from([
                ("path".into(), format!("/library/metadata/{rk}")),
                ("mediaIndex".into(), "0".into()),
            ]),
            headers: HashMap::new(),
            body: vec![],
        };
        let response = shim.handle(&request);
        let body: Value = serde_json::from_slice(&response.body).unwrap();
        let container = &body["MediaContainer"];
        assert_eq!(container["generalDecisionCode"], 1000, "{body}");
        let media = &container["Metadata"][0]["Media"][0];
        assert_eq!(media["videoCodec"], "hevc", "the fallback's probed fields are published: {body}");
        let part = media["Part"][0]["key"].as_str().unwrap();
        assert!(
            part.contains(&format!("/library/parts/{}/", rk.0 * PART_STRIDE + 1)),
            "the Part must address the fallback stream: {part}"
        );
    }

    /// A channel is a live feed, not the first mirror that happens to open. The addon serves a
    /// short highlight file beside the feed, and substituting that played a 1:29 clip on a live
    /// channel; the fallback must keep looking for an open-ended playlist.
    #[test]
    fn the_fallback_prefers_a_live_playlist_to_a_short_clip() {
        let shim = Arc::new(Shim::new(
            Arc::new(crate::shim_fake::FakeBackend),
            Config::default(),
        ));
        let rk = shim.keys.key_of(&Ident::Title {
            type_: "movie".into(),
            id: "tt1254207".into(),
        });
        let stream = |url: &str, name: &str| Stream {
            url: Some(url.into()),
            name: Some(name.into()),
            ..Default::default()
        };
        shim.stream_state.streams.lock().unwrap().insert(
            rk,
            Arc::new(StreamSlot {
                started: Instant::now(),
                state: Mutex::new(SlotState {
                    streams: vec![
                        stream("https://cdn.invalid/fhd/index.m3u8", "FHD"),
                        stream("https://cdn.invalid/hd/highlight.mp4", "HD"),
                        stream("https://cdn.invalid/sd/index.m3u8", "SD"),
                    ],
                    done: true,
                    ..Default::default()
                }),
                cv: Condvar::new(),
            }),
        );
        let video = |codec: &str| {
            Some(crate::shim_probe::Video {
                codec: codec.into(),
                width: 1280,
                height: 720,
                ..Default::default()
            })
        };
        let audio = vec![crate::shim_probe::Audio {
            codec: "aac".into(),
            decodable: true,
            ..Default::default()
        }];
        shim.probes.set_prober(Arc::new(move |url: &str, _| {
            if url.contains("/fhd/") {
                Err("fragmented-MP4 HLS is not supported".into())
            } else if url.ends_with(".mp4") {
                // A finite file: the probe reports the clip's own length.
                Ok(crate::shim_probe::ProbeInfo {
                    container: "mp4".into(),
                    duration_ms: 99_000,
                    video_decodable: true,
                    video: video("h264"),
                    audio: audio.clone(),
                    ..Default::default()
                })
            } else {
                // Open-ended: no `#EXT-X-ENDLIST`, so the probe reports no duration.
                Ok(crate::shim_probe::ProbeInfo {
                    container: "hls".into(),
                    duration_ms: 0,
                    video_decodable: true,
                    video: video("h264"),
                    audio: audio.clone(),
                    ..Default::default()
                })
            }
        }));
        let request = Request {
            method: "GET".into(),
            path: "/video/:/transcode/universal/decision".into(),
            query: HashMap::from([
                ("path".into(), format!("/library/metadata/{rk}")),
                ("mediaIndex".into(), "0".into()),
            ]),
            headers: HashMap::new(),
            body: vec![],
        };
        let response = shim.handle(&request);
        let body: Value = serde_json::from_slice(&response.body).unwrap();
        let container = &body["MediaContainer"];
        assert_eq!(container["generalDecisionCode"], 1000, "{body}");
        let media = &container["Metadata"][0]["Media"][0];
        assert_eq!(media["container"], "hls", "the live feed, not the clip: {body}");
        let part = media["Part"][0]["key"].as_str().unwrap();
        assert!(
            part.contains(&format!("/library/parts/{}/", rk.0 * PART_STRIDE + 2)),
            "the Part must address the open-ended playlist: {part}"
        );
    }

    #[test]
    fn photo_endpoint_passes_through_source_image_bytes() {
        use std::io::{Read, Write};
        plx_net::net::global_init();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let image = b"\x89PNG\r\n\x1a\nfixture";
        let worker = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut buffer = [0; 4096];
            let _ = stream.read(&mut buffer).unwrap();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                image.len()
            )
            .unwrap();
            stream.write_all(image).unwrap();
        });
        let shim = Shim::new(Arc::new(crate::shim_fake::FakeBackend), Config::default());
        let request = Request {
            method: "GET".into(),
            path: "/photo/:/transcode".into(),
            query: HashMap::from([
                ("url".into(), format!("http://{addr}/poster.png")),
                ("height".into(), u32::MAX.to_string()),
            ]),
            headers: HashMap::new(),
            body: vec![],
        };
        let response = shim.photo(&request);
        assert_eq!(response.status, 200);
        assert_eq!(response.content_type, "image/png");
        assert_eq!(response.body, image);
        worker.join().unwrap();
    }

    /// A blank `w`×`h` RGBA PNG whose pixel `(x, y)` is `ink(x, y)`, else transparent.
    fn encode_rgba(w: u32, h: u32, ink: impl Fn(u32, u32) -> Option<[u8; 4]>) -> Vec<u8> {
        let mut buf = image::RgbaImage::new(w, h);
        for (x, y, px) in buf.enumerate_pixels_mut() {
            *px = image::Rgba(ink(x, y).unwrap_or([0, 0, 0, 0]));
        }
        let mut out = Vec::new();
        image::DynamicImage::ImageRgba8(buf)
            .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    /// **The `photo` route serves a clearLogo exactly as it came** — the app never asks
    /// for a logo by CDN URL, it asks for `/library/metadata/{rk}/clearLogo`, and that is
    /// the path this route sees. The ink sizing/windowing happens app-side on the poster
    /// worker (`Derive::INK` + `hero_logo::fit_ink`); no crop or re-encode happens here.
    #[test]
    fn the_photo_route_serves_a_clear_logo_as_it_came() {
        use std::io::{Read, Write};
        plx_net::net::global_init();
        let padded = encode_rgba(64, 32, |x, y| {
            ((16..48).contains(&x) && (8..24).contains(&y)).then_some([255, 255, 255, 255])
        });
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let served = padded.clone();
        let worker = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut buffer = [0; 4096];
                let _ = stream.read(&mut buffer).unwrap();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    served.len()
                )
                .unwrap();
                stream.write_all(&served).unwrap();
            }
        });
        let shim = Shim::new(Arc::new(crate::shim_fake::FakeBackend), Config::default());
        let art = |kind: &str| Request {
            method: "GET".into(),
            path: "/photo/:/transcode".into(),
            query: HashMap::from([
                (
                    "url".into(),
                    format!("http://{addr}/library/metadata/4242/{kind}"),
                ),
                ("width".into(), "600".into()),
                ("height".into(), "240".into()),
            ]),
            headers: HashMap::new(),
            body: vec![],
        };
        // A clearLogo path is served byte-for-byte, padding and all, exactly like a poster.
        let logo = shim.photo(&art("clearLogo"));
        assert_eq!(logo.status, 200);
        assert_eq!(logo.content_type, "image/png");
        assert_eq!(
            logo.body, padded,
            "a clearLogo must be served as it came (no crop/re-encode on this route)"
        );
        let poster = shim.photo(&art("thumb"));
        assert_eq!(
            poster.body, padded,
            "an ordinary poster must be served as it came"
        );
        worker.join().unwrap();
    }

    /// The deck's composite asks for its sources by the stamped PMS paths a real
    /// server issues (`…/art/{stamp}`, `…/clearLogo/{stamp}`); the photo route must
    /// read those exactly as the bare paths it always read.
    #[test]
    fn stamped_art_paths_read_as_the_bare_paths() {
        assert_eq!(
            metadata_art("/library/metadata/42/art"),
            Some(("42", "art"))
        );
        assert_eq!(
            metadata_art("/library/metadata/42/art/1700000000"),
            Some(("42", "art"))
        );
        assert_eq!(
            metadata_art("/library/metadata/42/clearLogo/1700000000"),
            Some(("42", "clearLogo"))
        );
        assert_eq!(
            metadata_art("/library/metadata/42/thumb/9"),
            Some(("42", "thumb"))
        );
        assert_eq!(
            metadata_art("/library/metadata/42/art/soon"),
            None,
            "a non-numeric stamp is not a stamp"
        );
        assert_eq!(
            metadata_art("https://example.invalid/library/metadata/42/art/1"),
            None
        );
    }

    /// Counts addon `meta` reads and rewrites `tt…` posters (BetterPosters shape), so a
    /// test can tell a title `thumb` (poster_url) from a season `thumb` (raw poster).
    struct CountingMetaBackend {
        calls: std::sync::atomic::AtomicUsize,
        meta: Meta,
    }

    impl Backend for CountingMetaBackend {
        fn catalogs(&self) -> Vec<CatalogInfo> {
            Vec::new()
        }
        fn catalog_page(&self, _key: &str, _skip: u32, _genre: Option<&str>) -> Fetch<MetaPreview> {
            crate::shim_backend::Fetch::ok(Vec::new(), 1, 1)
        }
        fn search(&self, _query: &str) -> Vec<(CatalogInfo, Vec<MetaPreview>)> {
            Vec::new()
        }
        fn meta(&self, _type_: &str, _id_: &str) -> Fetch<Meta> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Fetch::ok(vec![self.meta.clone()], 1, 1)
        }
        fn poster(&self, id: &str, original: Option<&str>) -> Option<String> {
            if id.starts_with("tt") {
                Some(format!("https://rewritten.example/{id}.jpg"))
            } else {
                original.map(str::to_string)
            }
        }
        fn streams(&self, _type_: &str, _id: &str, _deadline: Duration, _on_batch: &mut dyn FnMut(&[Stream])) -> Vec<Stream> {
            Vec::new()
        }
        fn subtitles(&self, _type_: &str, _id: &str) -> Vec<plx_stremio::model::Subtitle> {
            Vec::new()
        }
    }

    /// A loopback image server that counts accepts and serves `bytes` to each, up to
    /// `max_accepts` (or a deadline, for the zero-download assertion).
    fn counting_image_server(
        bytes: Vec<u8>,
        max_accepts: usize,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        plx_net::net::global_init();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let accepts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&accepts);
        let worker = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(6);
            while counter.load(std::sync::atomic::Ordering::SeqCst) < max_accepts && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                        let mut buffer = [0; 4096];
                        let _ = stream.read(&mut buffer);
                        let _ = write!(
                            stream,
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            bytes.len()
                        );
                        let _ = stream.write_all(&bytes);
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        (format!("http://{addr}"), accepts, worker)
    }

    #[test]
    fn photo_cheap_hit_matches_row_art_without_building_the_row() {
        let image = b"\x89PNG\r\n\x1a\nfixture".to_vec();
        let (base, _accepts, server) = counting_image_server(image.clone(), 1);
        let meta = Meta {
            id: "tt-cheap".into(),
            type_: "movie".into(),
            name: "Cheap".into(),
            poster: Some(format!("{base}/poster.png")),
            background: Some(format!("{base}/art.png")),
            logo: Some(format!("{base}/logo.png")),
            ..Default::default()
        };
        let backend = Arc::new(CountingMetaBackend {
            calls: std::sync::atomic::AtomicUsize::new(0),
            meta: meta.clone(),
        });
        let shim = Arc::new(Shim::new(backend.clone(), Config::default()));
        let rk = shim.keys.key_of(&Ident::Title {
            type_: "movie".into(),
            id: "tt-cheap".into(),
        });
        shim.metas.insert("movie", "tt-cheap", Arc::new(meta));

        for kind in ["thumb", "art", "clearLogo"] {
            let cheap = shim
                .photo_art_cheap(rk, kind)
                .expect("a cached meta is a cheap hit")
                .expect("the fixture carries every art field");
            let row = shim.row(rk).expect("the legacy row");
            assert_eq!(cheap, row[kind].as_str().unwrap(), "{kind} must match the row build");
        }
        assert_eq!(backend.calls.load(std::sync::atomic::Ordering::SeqCst), 0, "no addon fetch on a hit");

        // End-to-end: `/photo` on the local path serves the cached meta's art URL.
        let shim2_backend = Arc::new(CountingMetaBackend {
            calls: std::sync::atomic::AtomicUsize::new(0),
            meta: Meta::default(),
        });
        let shim2 = Arc::new(Shim::new(shim2_backend.clone(), Config::default()));
        let rk2 = shim2.keys.key_of(&Ident::Title {
            type_: "movie".into(),
            id: "tt-cheap".into(),
        });
        shim2.metas.insert("movie", "tt-cheap", Arc::new(Meta {
            id: "tt-cheap".into(),
            type_: "movie".into(),
            name: "Cheap".into(),
            background: Some(format!("{base}/art.png")),
            ..Default::default()
        }));
        let response = shim2.photo(&Request {
            method: "GET".into(),
            path: "/photo/:/transcode".into(),
            query: HashMap::from([("url".into(), format!("/library/metadata/{rk2}/art"))]),
            headers: HashMap::new(),
            body: vec![],
        });
        assert_eq!(response.status, 200);
        assert_eq!(response.body, image);
        assert_eq!(shim2_backend.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(shim2.handoff_state.cards.lock().unwrap().is_empty(), "the cheap path must not remember a card");
        server.join().unwrap();
    }

    #[test]
    fn photo_cheap_hit_series_thumb_and_season_raw_poster_match_the_rows() {
        let video = |id: &str, season: u32, episode: u32, thumb: &str| plx_stremio::model::Video {
            id: id.into(),
            season: Some(season),
            episode: Some(episode),
            thumbnail: Some(thumb.into()),
            ..Default::default()
        };
        let meta = Meta {
            id: "tt-show".into(),
            type_: "series".into(),
            name: "Show".into(),
            poster: Some("https://cdn.example/poster.jpg".into()),
            background: Some("https://cdn.example/backdrop.jpg".into()),
            logo: Some("https://cdn.example/logo.png".into()),
            // Deliberately out of order: the cheap find must land on episode 1.
            videos: vec![
                video("tt-show:1:2", 1, 2, "https://cdn.example/ep2.jpg"),
                video("tt-show:1:1", 1, 1, "https://cdn.example/ep1.jpg"),
            ],
            ..Default::default()
        };
        let backend = Arc::new(CountingMetaBackend {
            calls: std::sync::atomic::AtomicUsize::new(0),
            meta: meta.clone(),
        });
        let shim = Arc::new(Shim::new(backend.clone(), Config::default()));
        shim.metas.insert("series", "tt-show", Arc::new(meta));

        let ep_rk = shim.keys.key_of(&Ident::Episode {
            series: "tt-show".into(),
            video: "tt-show:1:1".into(),
        });
        let cheap = shim.photo_art_cheap(ep_rk, "thumb").unwrap().unwrap();
        assert_eq!(cheap, "https://cdn.example/ep1.jpg");
        assert_eq!(cheap, shim.row(ep_rk).unwrap()["thumb"].as_str().unwrap());
        assert_eq!(
            shim.photo_art_cheap(ep_rk, "clearLogo").unwrap(),
            Some("https://cdn.example/logo.png".into())
        );

        let season_rk = shim.keys.key_of(&Ident::Season {
            series: "tt-show".into(),
            n: 1,
        });
        let cheap_season = shim.photo_art_cheap(season_rk, "thumb").unwrap().unwrap();
        assert_eq!(cheap_season, "https://cdn.example/poster.jpg", "a season thumb is the raw poster, no poster_url rewrite");
        assert_eq!(cheap_season, shim.row(season_rk).unwrap()["thumb"].as_str().unwrap());
        assert_eq!(shim.photo_art_cheap(season_rk, "clearLogo"), Some(None), "a season row carries no clearLogo");
        assert_eq!(backend.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn photo_cache_miss_keeps_the_legacy_row_build() {
        let image = b"\x89PNG\r\n\x1a\nfixture".to_vec();
        let (base, _accepts, server) = counting_image_server(image.clone(), 1);
        let meta = Meta {
            id: "tt-cold".into(),
            type_: "movie".into(),
            name: "Cold".into(),
            background: Some(format!("{base}/art.png")),
            ..Default::default()
        };
        let backend = Arc::new(CountingMetaBackend {
            calls: std::sync::atomic::AtomicUsize::new(0),
            meta,
        });
        let shim = Arc::new(Shim::new(backend.clone(), Config::default()));
        let rk = shim.keys.key_of(&Ident::Title {
            type_: "movie".into(),
            id: "tt-cold".into(),
        });
        // No seeded meta cache: the cheap path misses and `row()` fetches as before.
        assert!(shim.photo_art_cheap(rk, "art").is_none(), "a cold cache is not a cheap hit");
        let response = shim.photo(&Request {
            method: "GET".into(),
            path: "/photo/:/transcode".into(),
            query: HashMap::from([("url".into(), format!("/library/metadata/{rk}/art"))]),
            headers: HashMap::new(),
            body: vec![],
        });
        assert_eq!(response.status, 200);
        assert_eq!(response.body, image);
        assert_eq!(backend.calls.load(std::sync::atomic::Ordering::SeqCst), 1, "the legacy fetch ran once");
        server.join().unwrap();
    }

    #[test]
    fn synthetic_photo_memoizes_the_tmdb_row_per_rating_key() {
        let image = b"\x89PNG\r\n\x1a\nfixture".to_vec();
        let (base, _accepts, server) = counting_image_server(image.clone(), 3);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let shim = Arc::new(Shim::new(
            Arc::new(CountingMetaBackend {
                calls: std::sync::atomic::AtomicUsize::new(0),
                meta: Meta::default(),
            }),
            Config::default(),
        ));
        *shim.tmdb_state.synthetic_tmdb_seam.lock().unwrap() = Some((
            Arc::clone(&calls),
            json!({"art": format!("{base}/art.png"), "thumb": format!("{base}/art.png")}),
        ));
        let photo = |rk: RatingKey| {
            shim.photo(&Request {
                method: "GET".into(),
                path: "/photo/:/transcode".into(),
                query: HashMap::from([("url".into(), format!("/library/metadata/{rk}/art"))]),
                headers: HashMap::new(),
                body: vec![],
            })
        };
        assert_eq!(photo(RatingKey(1_000_000_603)).status, 200);
        assert_eq!(photo(RatingKey(1_000_000_603)).body, image);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1, "the second /photo must hit the memo");
        assert_eq!(photo(RatingKey(1_000_000_604)).status, 200);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2, "a different key fetches again");
        server.join().unwrap();
    }

    /// Pages with cross-page duplicates, for the fill dedup/refresh pins.
    struct DupPageBackend;

    impl Backend for DupPageBackend {
        fn catalogs(&self) -> Vec<CatalogInfo> {
            vec![CatalogInfo {
                key: "dup/movie/all".into(),
                title: "Dup Movies".into(),
                type_: "movie".into(),
                genres: Vec::new(),
            }]
        }
        fn catalog_page(&self, _key: &str, skip: u32, _genre: Option<&str>) -> Fetch<MetaPreview> {
            let row = |id: &str, name: &str| MetaPreview {
                id: id.into(),
                type_: "movie".into(),
                name: name.into(),
                ..Default::default()
            };
            // Keyed by the fill's skip, which counts held rows: a plain fill with one
            // held row asks at 1 then 3; a refreshing fill asks at 0 then 2.
            Fetch::ok(match skip {
                0 | 1 => vec![row("tt-a", "A"), row("tt-b", "B"), row("tt-a", "A dup")],
                2 | 3 => vec![row("tt-b", "B dup"), row("tt-c", "C")],
                _ => Vec::new(),
            }, 1, 1)
        }
        fn search(&self, _query: &str) -> Vec<(CatalogInfo, Vec<MetaPreview>)> {
            Vec::new()
        }
        fn meta(&self, _type_: &str, _id_: &str) -> Fetch<Meta> {
            Fetch::ok(Vec::new(), 0, 1)
        }
        fn streams(&self, _type_: &str, _id: &str, _deadline: Duration, _on_batch: &mut dyn FnMut(&[Stream])) -> Vec<Stream> {
            Vec::new()
        }
        fn subtitles(&self, _type_: &str, _id: &str) -> Vec<plx_stremio::model::Subtitle> {
            Vec::new()
        }
    }

    fn dup_fill_entry(rows: Vec<MetaPreview>, refreshing: bool) -> Arc<Mutex<CatalogCache>> {
        Arc::new(Mutex::new(CatalogCache {
            at: Instant::now(),
            rows,
            exhausted: false,
            filling: true,
            refreshing,
            retry_at: None,
            cv: Arc::new(Condvar::new()),
        }))
    }

    /// Fill dedup is first-wins in arrival order, across pages and against rows a plain
    /// fill already held — the HashSet must not reorder or drop differently than the
    /// old linear scan did.
    #[test]
    fn catalog_fill_dedup_keeps_first_wins_order() {
        let shim = Arc::new(Shim::new(Arc::new(DupPageBackend), Config::default()));
        let k = ("dup/movie/all".to_string(), None);
        let held = MetaPreview { id: "tt-held".into(), type_: "movie".into(), name: "Held".into(), ..Default::default() };
        let entry = dup_fill_entry(vec![held], false);
        shim.catalog_state.windows.lock().unwrap().insert(k.clone(), Arc::clone(&entry));
        shim.fill_catalog(Arc::clone(&entry), k, None, None, 10);
        let c = entry.lock().unwrap();
        let ids: Vec<(&str, &str)> = c.rows.iter().map(|r| (r.id.as_str(), r.name.as_str())).collect();
        assert_eq!(ids, vec![("tt-held", "Held"), ("tt-a", "A"), ("tt-b", "B"), ("tt-c", "C")]);
        assert!(c.exhausted);
    }

    /// A refreshing fill replaces the held rows from page zero — after the first page
    /// lands the stale row is gone, and duplicates within/across fresh pages lose.
    #[test]
    fn a_refreshing_fill_replaces_held_rows_without_duplicates() {
        let shim = Arc::new(Shim::new(Arc::new(DupPageBackend), Config::default()));
        let k = ("dup/movie/all".to_string(), None);
        let stale = MetaPreview { id: "tt-stale".into(), type_: "movie".into(), name: "Stale".into(), ..Default::default() };
        let entry = dup_fill_entry(vec![stale], true);
        shim.catalog_state.windows.lock().unwrap().insert(k.clone(), Arc::clone(&entry));
        shim.fill_catalog(Arc::clone(&entry), k, None, None, 10);
        let c = entry.lock().unwrap();
        let ids: Vec<(&str, &str)> = c.rows.iter().map(|r| (r.id.as_str(), r.name.as_str())).collect();
        assert_eq!(ids, vec![("tt-a", "A"), ("tt-b", "B"), ("tt-c", "C")]);
        assert!(!c.refreshing, "the fill clears its refreshing flag");
    }

    /// A backend whose every page fetch panics, for the permit-leak pin.
    struct PanicPageBackend;

    impl Backend for PanicPageBackend {
        fn catalogs(&self) -> Vec<CatalogInfo> {
            vec![CatalogInfo { key: "panic/movie/all".into(), title: "Panic".into(), type_: "movie".into(), genres: Vec::new() }]
        }
        fn catalog_page(&self, _key: &str, _skip: u32, _genre: Option<&str>) -> Fetch<MetaPreview> {
            panic!("addon exploded mid-fill");
        }
        fn search(&self, _query: &str) -> Vec<(CatalogInfo, Vec<MetaPreview>)> { Vec::new() }
        fn meta(&self, _type_: &str, _id_: &str) -> Fetch<Meta> { crate::shim_backend::Fetch::ok(Vec::new(), 0, 1) }
        fn streams(&self, _type_: &str, _id: &str, _deadline: Duration, _on_batch: &mut dyn FnMut(&[Stream])) -> Vec<Stream> { Vec::new() }
        fn subtitles(&self, _type_: &str, _id: &str) -> Vec<plx_stremio::model::Subtitle> { Vec::new() }
    }

    /// The fill's parallelism permit is RAII: a backend panic unwinding out of `fill_catalog`
    /// must return it (the spawned path's catch then clears `filling`), or eight panics would
    /// wedge every later fill behind `acquire` forever.
    #[test]
    fn a_panicking_catalog_fill_releases_its_permit() {
        let shim = Arc::new(Shim::new(Arc::new(PanicPageBackend), Config::default()));
        let permits_before = *shim.permits.0.lock().unwrap_or_else(|e| e.into_inner());
        let entry = dup_fill_entry(Vec::new(), false);
        let k = ("panic/movie/all".to_string(), None);
        shim.catalog_state.windows.lock().unwrap_or_else(|e| e.into_inner()).insert(k.clone(), Arc::clone(&entry));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            shim.fill_catalog(Arc::clone(&entry), k, None, None, 10);
        }));
        assert!(result.is_err(), "the backend panic must propagate out of the fill");
        assert_eq!(
            *shim.permits.0.lock().unwrap_or_else(|e| e.into_inner()),
            permits_before,
            "a panicking fill leaked its catalog permit"
        );
    }

    #[test]
    fn a_failed_poster_provider_falls_back_to_the_original_artwork() {
        use std::io::{Read, Write};

        plx_net::net::global_init();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let image = b"\x89PNG\r\n\x1a\noriginal";
        let worker = std::thread::spawn(move || {
            for status in [503, 200] {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut buffer = [0; 4096];
                let _ = stream.read(&mut buffer).unwrap();
                let body: &[u8] = if status == 200 { image } else { b"" };
                write!(
                    stream,
                    "HTTP/1.1 {status} Result\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .unwrap();
                stream.write_all(body).unwrap();
            }
        });
        let shim = Shim::new(Arc::new(crate::shim_fake::FakeBackend), Config::default());
        let provider = format!("http://{addr}/provider");
        shim.handoff_state.poster_fallbacks
            .lock()
            .unwrap()
            .insert(provider.clone(), format!("http://{addr}/original"));
        let response = shim.photo(&Request {
            method: "GET".into(),
            path: "/photo/:/transcode".into(),
            query: HashMap::from([("url".into(), provider)]),
            headers: HashMap::new(),
            body: vec![],
        });
        assert_eq!(response.status, 200);
        assert_eq!(response.body, image);
        worker.join().unwrap();
    }
}

/// A provider percent score: a JSON number, or a `"NN%"` (or bare numeric) string, validated
/// to the 0–100 range the provider publishes. Shared by the critic and audience readers so
/// both containers validate a value exactly the same way. Preserve the source's percent scale,
/// and reject missing/invalid scores.
fn percent_score(v: &Value) -> Option<f64> {
    let score = v
        .as_f64()
        .or_else(|| v.as_str()?.trim().trim_end_matches('%').parse().ok())?;
    (score.is_finite() && (0.0..=100.0).contains(&score)).then_some(score)
}

/// The critic score aliases the MDBList-client shapes use for the tomatoes entry. An entry
/// typed `audience` behind one of these sources is the crowd score, not the critic one —
/// `tomato_score` skips it and `audience_score` takes it, so neither reader double-counts
/// the other's entry.
const CRITIC_RATING_SOURCES: [&str; 3] = ["tomatoes", "rottentomatoes", "rotten tomatoes"];

/// The audience aliases: the recorded MDBList-client spellings (`popcorn`,
/// `tomatoesaudience`) plus the spaced forms built the same way as the critic aliases above
/// (`tomatoes audience`, `rotten tomatoes audience`, `rottentomatoes audience`). A bare
/// `audience` source is deliberately NOT one of them — it names no provider, and an audience
/// score behind any provider (IMDb included) would otherwise be misread as Rotten Tomatoes'.
const AUDIENCE_RATING_SOURCES: [&str; 5] = [
    "popcorn",
    "tomatoesaudience",
    "tomatoes audience",
    "rottentomatoes audience",
    "rotten tomatoes audience",
];

fn rating_entry_type(r: &Value) -> Option<String> {
    r["type"].as_str().map(|t| t.trim().to_ascii_lowercase())
}

fn tomato_score(meta: &MetaPreview) -> Option<f64> {
    meta.rotten_tomatoes_rating
        .as_deref()
        .and_then(|v| percent_score(&json!(v)))
        .or_else(|| percent_score(&meta.mdb_list_ratings["tomatoes"]))
        .or_else(|| {
            meta.ratings.as_array()?.iter().find_map(|r| {
                if rating_entry_type(r).as_deref() == Some("audience") {
                    return None; // the crowd entry: `audience_score`'s, never the critic's
                }
                let source = r["source"].as_str()?.trim().to_ascii_lowercase();
                CRITIC_RATING_SOURCES
                    .contains(&source.as_str())
                    .then(|| percent_score(&r["value"]))
                    .flatten()
            })
        })
}

/// The Rotten Tomatoes **audience** (popcorn) score an addon supplied, in percent, read from
/// the same two containers the critic score uses — `mdbListRatings["popcorn"]` /
/// `["tomatoesaudience"]`, then `ratings[]` entries with an audience alias (or typed
/// `audience` behind a critic alias). No new top-level Meta field mirrors
/// `rottenTomatoesRating`: no addon shape in evidence sends the audience score that way,
/// while both containers already ride `Meta`/`MetaPreview` whole and are lent whole by the
/// facts fill, so a new field would add model surface for no recorded wire shape.
///
/// A zero percent is rejected here (the critic reader lets 0 through to the converter, which
/// drops it): an audience entry is only ever emitted from this reader, so "no entry" is the
/// honest shape for a non-positive score.
fn audience_score(meta: &MetaPreview) -> Option<f64> {
    let positive = |score: f64| (score > 0.0).then_some(score);
    percent_score(&meta.mdb_list_ratings["popcorn"])
        .and_then(positive)
        .or_else(|| percent_score(&meta.mdb_list_ratings["tomatoesaudience"]).and_then(positive))
        .or_else(|| {
            meta.ratings.as_array()?.iter().find_map(|r| {
                let ty = rating_entry_type(r);
                if ty.as_deref() == Some("critic") {
                    return None; // a critic-typed entry is never the crowd score
                }
                let source = r["source"].as_str()?.trim().to_ascii_lowercase();
                let is_audience = AUDIENCE_RATING_SOURCES.contains(&source.as_str())
                    || (ty.as_deref() == Some("audience")
                        && CRITIC_RATING_SOURCES.contains(&source.as_str()));
                is_audience
                    .then(|| percent_score(&r["value"]).and_then(positive))
                    .flatten()
            })
        })
}

#[cfg(test)]
mod rating_tests {
    use super::*;
    #[test]
    fn metadata_provider_tomato_scores_keep_percent_units() {
        let m: MetaPreview =
            serde_json::from_value(json!({"ratings":[{"source":"tomatoes","value":94}]})).unwrap();
        assert_eq!(tomato_score(&m), Some(94.0));
        let m: MetaPreview =
            serde_json::from_value(json!({"mdbListRatings":{"tomatoes":"63%"}})).unwrap();
        assert_eq!(tomato_score(&m), Some(63.0));
        assert_eq!(tomato_score(&MetaPreview::default()), None);
        let m: MetaPreview = serde_json::from_value(json!({"rottenTomatoesRating":101})).unwrap();
        assert_eq!(tomato_score(&m), None);
    }

    /// The TMDB vote merges into the `Rating[]` `preview_row` already built (RT critic first,
    /// IMDb audience behind it) without clobbering either: all three providers ride one row.
    #[test]
    fn the_tmdb_vote_merges_beside_rt_and_imdb_without_clobbering() {
        let mut row = json!({
            "rating": 9.4, "ratingImage": "rottentomatoes://image.rating.ripe",
            "audienceRating": 8.7, "audienceRatingImage": "imdb://image.rating",
            "Rating": [
                {"type": "critic", "value": 9.4, "image": "rottentomatoes://image.rating.ripe"},
                {"type": "audience", "value": 8.7, "image": "imdb://image.rating"},
            ],
        });
        crate::shim_store::merge_tmdb_rating(&mut row, Some(8.4));
        let images: Vec<&str> = row["Rating"].as_array().unwrap().iter()
            .map(|r| r["image"].as_str().unwrap()).collect();
        assert_eq!(images, vec![
            "rottentomatoes://image.rating.ripe", "imdb://image.rating", "themoviedb://image.rating",
        ]);
        assert_eq!(row["Rating"][2]["type"], "audience");
        assert_eq!(row["Rating"][2]["value"], 8.4);
        // Idempotent: merging again replaces the TMDB entry instead of duplicating it.
        crate::shim_store::merge_tmdb_rating(&mut row, Some(8.5));
        assert_eq!(row["Rating"].as_array().unwrap().len(), 3);
        assert_eq!(row["Rating"][2]["value"], 8.5);
    }

    /// With no `Rating[]` yet (the flat IMDb-only row), the flat pair is promoted first, so
    /// creating the array for TMDB cannot drop the IMDb score the converter would have read.
    #[test]
    fn the_tmdb_vote_promotes_the_flat_imdb_pair_instead_of_dropping_it() {
        let mut row = json!({"audienceRating": 8.7, "audienceRatingImage": "imdb://image.rating"});
        crate::shim_store::merge_tmdb_rating(&mut row, Some(8.4));
        let images: Vec<&str> = row["Rating"].as_array().unwrap().iter()
            .map(|r| r["image"].as_str().unwrap()).collect();
        assert_eq!(images, vec!["imdb://image.rating", "themoviedb://image.rating"]);
        assert_eq!(row["Rating"][0]["value"], 8.7);
    }

    /// No vote (or a non-positive one) emits no TMDB entry and invents no array.
    #[test]
    fn a_missing_or_zero_vote_emits_no_tmdb_entry() {
        for score in [None, Some(0.0), Some(-1.0)] {
            let mut row = json!({"audienceRating": 8.7, "audienceRatingImage": "imdb://image.rating"});
            crate::shim_store::merge_tmdb_rating(&mut row, score);
            assert!(row.get("Rating").is_none(), "score {score:?} emitted an entry");
        }
    }

    fn preview_of(fields: Value) -> MetaPreview {
        let mut base = json!({"id": "tt1", "type": "movie", "name": "Film"});
        base.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
        serde_json::from_value(base).unwrap()
    }

    /// The audience score reads from the same containers as the critic, in the MDBList-client
    /// shapes: `ratings[]` popcorn percent, `mdbListRatings` popcorn / tomatoesaudience, a
    /// `"NN%"` string — and an entry typed `audience` behind a critic alias is the crowd
    /// score, never also the critic's.
    #[test]
    fn an_addon_audience_score_reads_from_the_critic_containers() {
        let m = preview_of(json!({"ratings": [{"source": "popcorn", "value": 95}]}));
        assert_eq!(audience_score(&m), Some(95.0));
        assert_eq!(tomato_score(&m), None);
        let m = preview_of(json!({"mdbListRatings": {"popcorn": 87}}));
        assert_eq!(audience_score(&m), Some(87.0));
        let m = preview_of(json!({"mdbListRatings": {"tomatoesaudience": "63%"}}));
        assert_eq!(audience_score(&m), Some(63.0));
        // Typed audience behind a critic alias: audience takes it, critic must not double-count.
        let m = preview_of(json!({"ratings": [{"source": "tomatoes", "type": "audience", "value": 88}]}));
        assert_eq!(audience_score(&m), Some(88.0));
        assert_eq!(tomato_score(&m), None, "a typed-audience entry is not the critic score");
        // Critic-typed and untyped critic entries are never the crowd score.
        let m = preview_of(json!({"ratings": [
            {"source": "tomatoes", "type": "critic", "value": 91},
            {"source": "popcorn", "value": 95},
        ]}));
        assert_eq!(tomato_score(&m), Some(91.0));
        assert_eq!(audience_score(&m), Some(95.0));
        let m = preview_of(json!({"ratings": [{"source": "tomatoes", "value": 94}]}));
        assert_eq!(audience_score(&m), None);
        // Spaced audience spellings of the critic aliases.
        let m = preview_of(json!({"ratings": [{"source": "Rotten Tomatoes Audience", "value": "72%"}]}));
        assert_eq!(audience_score(&m), Some(72.0));
    }

    /// Garbage audience values emit nothing: zero, negative, over-range and non-numeric.
    #[test]
    fn a_garbage_audience_score_reads_as_none() {
        for value in [json!(0), json!(-3), json!(101), json!("abc")] {
            let m = preview_of(json!({"mdbListRatings": {"popcorn": value}}));
            assert_eq!(audience_score(&m), None);
        }
        let m = preview_of(json!({"ratings": [{"source": "popcorn", "value": 0}]}));
        assert_eq!(audience_score(&m), None);
    }

    /// `preview_row` puts critic, popcorn and IMDb in one `Rating[]` (the converter prefers
    /// the array wholesale, so none may replace it), keeps the critic flat pair, and an
    /// audience-only meta still gets the array with IMDb and no critic flat pair.
    #[test]
    fn preview_row_emits_critic_popcorn_and_imdb_together() {
        let shim = Shim::new(Arc::new(crate::shim_fake::FakeBackend), Config::default());
        let p = preview_of(json!({
            "imdbRating": "8.7",
            "ratings": [{"source": "tomatoes", "value": 94}, {"source": "popcorn", "value": 95}],
        }));
        let row = shim.preview_row(&p);
        let images: Vec<&str> = row["Rating"].as_array().unwrap().iter()
            .map(|r| r["image"].as_str().unwrap()).collect();
        assert_eq!(images, vec![
            "rottentomatoes://image.rating.ripe",
            "rottentomatoes://image.rating.upright",
            "imdb://image.rating",
        ]);
        assert_eq!(row["Rating"][1]["type"], "audience");
        assert_eq!(row["Rating"][1]["value"], 9.5);
        assert_eq!(row["rating"], 9.4, "the critic flat pair stays");

        let p = preview_of(json!({
            "id": "tt2", "imdbRating": "8.7", "mdbListRatings": {"popcorn": "41%"},
        }));
        let row = shim.preview_row(&p);
        let images: Vec<&str> = row["Rating"].as_array().unwrap().iter()
            .map(|r| r["image"].as_str().unwrap()).collect();
        assert_eq!(images, vec!["rottentomatoes://image.rating.spilled", "imdb://image.rating"]);
        assert_eq!(row["Rating"][0]["value"], 4.1);
        assert!(row.get("rating").is_none(), "no critic score, no critic flat pair");
        assert_eq!(row["audienceRating"], 8.7, "the flat IMDb pair stays for flat readers");
    }

    /// The bucket boundary mirrors the critic cutoff: 59 percent spills, 60 stands.
    #[test]
    fn the_popcorn_bucket_boundary_is_sixty_percent() {
        let shim = Shim::new(Arc::new(crate::shim_fake::FakeBackend), Config::default());
        for (id, value, image) in [
            ("tt59", 59, "rottentomatoes://image.rating.spilled"),
            ("tt60", 60, "rottentomatoes://image.rating.upright"),
        ] {
            let p = preview_of(json!({"id": id, "mdbListRatings": {"popcorn": value}}));
            let row = shim.preview_row(&p);
            assert_eq!(row["Rating"][0]["image"], image, "{value}% lands in its bucket");
        }
        // An out-of-range audience value emits no popcorn entry at all.
        let p = preview_of(json!({"id": "tt101", "imdbRating": "8.7", "mdbListRatings": {"popcorn": 101}}));
        let row = shim.preview_row(&p);
        assert!(row.get("Rating").is_none(), "garbage audience emits no array");
        assert_eq!(row["audienceRating"], 8.7);
    }

    /// All four providers coexist on one detail row: preview emits IMDb + RT critic + RT
    /// audience, the TMDB enrichment merge adds TMDB as the fourth, and re-merging (a second
    /// open of the same row) replaces rather than duplicates it.
    #[test]
    fn tmdb_merges_beside_imdb_critic_and_popcorn_without_dropping_any() {
        let shim = Arc::new(Shim::new(Arc::new(crate::shim_fake::FakeBackend), Config::default()));
        let p = preview_of(json!({
            "id": "tt9", "imdbRating": "8.7",
            "ratings": [{"source": "tomatoes", "value": 94}, {"source": "popcorn", "value": 95}],
        }));
        let mut row = shim.preview_row(&p);
        let rk: RatingKey = row["ratingKey"].as_str().unwrap().parse().unwrap();
        shim.enrich.insert("movie", "tt9", Enrichment {
            related: Some(RelatedSource::Movies(Vec::new())),
            videos: Some(plx_stremio::addons_tmdb::TmdbVideos::default()),
            score: Some(8.4),
            score_fetched: true,
            ..Default::default()
        });
        shim.enrich_row(rk, &mut row);
        let mut images: Vec<&str> = row["Rating"].as_array().unwrap().iter()
            .map(|r| r["image"].as_str().unwrap()).collect();
        images.sort();
        assert_eq!(images, vec![
            "imdb://image.rating",
            "rottentomatoes://image.rating.ripe",
            "rottentomatoes://image.rating.upright",
            "themoviedb://image.rating",
        ], "all four providers ride one row");
        // Idempotent: a fresh row through the same cached enrichment merges TMDB once.
        let mut again = shim.preview_row(&p);
        shim.enrich_row(rk, &mut again);
        assert_eq!(again["Rating"].as_array().unwrap().len(), 4);
    }

    /// A synthetic TMDB detail row carries TMDB's own vote as its audience score.
    #[test]
    fn a_synthetic_tmdb_detail_row_carries_its_vote() {
        let shim = Arc::new(Shim::new(Arc::new(crate::shim_fake::FakeBackend), Config::default()));
        let details = TmdbMovieDetails {
            movie: TmdbMovie { id: 157336, title: "Interstellar".into(), vote_average: Some(8.4), ..Default::default() },
            ..Default::default()
        };
        let row = shim.tmdb_details_row(&details, RatingKey(1_000_157_336));
        assert_eq!(row["Rating"][0]["image"], "themoviedb://image.rating");
        assert_eq!(row["Rating"][0]["value"], 8.4);
        assert_eq!(row["Rating"][0]["type"], "audience");
    }
}

#[cfg(test)]
mod account_progress_tests {
    use super::*;

    #[test]
    fn a_playing_report_is_throttled_and_a_settled_one_is_not() {
        let now = Instant::now();
        assert!(watch_push_due(None, false, now));
        assert!(!watch_push_due(
            Some(now),
            false,
            now + Duration::from_secs(59)
        ));
        assert!(watch_push_due(Some(now), false, now + WATCH_PUSH_INTERVAL));
        assert!(watch_push_due(Some(now), true, now));
    }

    /// The synthetic/signed-out refusal covers the outbox exactly as it covers the
    /// immediate pushes: with no account session in the injected store, none of the
    /// three push paths stamps the throttle or enqueues, and a drain attempt leaves
    /// a seeded pending op untouched (no RPC is made, so this needs no account).
    #[test]
    fn signed_out_pushes_neither_stamp_nor_enqueue_and_drain_is_refused() {
        let _watch_rows = watch_rows_serial();
        let store = crate::shim_store::test_store();
        let cfg = Config {
            store: Some(store.clone()),
            ..Default::default()
        };
        let shim = Arc::new(Shim::new(Arc::new(crate::shim_fake::FakeBackend), cfg));
        assert!(!shim.account.signed_in(), "a fresh temp store has no session");
        let rk = shim.keys.key_of(&Ident::Title {
            type_: "movie".into(),
            id: "tt0133093".into(),
        });
        assert!(!shim.push_watch_progress(rk, 5_000, 100_000, "paused"));
        shim.push_watched_state(&[rk], true);
        shim.delete_account_progress(rk);
        assert_eq!(shim.watch_sync.outbox.pending_len(), 0, "signed-out pushes enqueue nothing");
        assert!(
            shim.watch_sync.pushes.lock().unwrap_or_else(|e| e.into_inner()).is_empty(),
            "signed-out pushes stamp no throttle"
        );

        shim.watch_sync.outbox.enqueue(crate::shim_store::WatchOutboxOp::progress_upsert(
            1,
            "tt0133093".into(),
            "movie".into(),
            "tt0133093".into(),
            None,
            None,
            5_000,
            100_000,
            1_000,
            0,
            1_000,
        ));
        shim.drain_watch_outbox();
        assert_eq!(
            shim.watch_sync.outbox.pending_len(),
            1,
            "a signed-out drain attempts nothing and drops nothing"
        );
    }

    #[test]
    fn queued_timeline_reports_coalesce_latest_wins_per_rating_key() {
        let q = TimelineQueue::default();
        // First enqueue asks the caller to spawn the one worker; the rest don't.
        assert!(q.enqueue(RatingKey(7), 1_000, 100_000, "playing".into(), 0));
        for i in 1..20 {
            assert!(!q.enqueue(RatingKey(7), 1_000 + i * 100, 100_000, "playing".into(), 0));
        }
        assert!(!q.enqueue(RatingKey(8), 5_000, 100_000, "paused".into(), 0), "a different key queues beside it");
        assert_eq!(q.pending_len(), 2, "19 reports for rk 7 collapse to the latest one");
        let (submitted, coalesced, processed, workers) = q.stats();
        assert_eq!((submitted, coalesced, processed), (21, 19, 0));
        assert_eq!(workers, 0, "no worker exists until the caller spawns it");
        let st = q.lock_state();
        assert_eq!(st.pending[&RatingKey(7)].offset_ms, 1_000 + 19 * 100, "latest wins");
        assert_eq!(st.pending[&RatingKey(8)].state, "paused");
    }

    #[test]
    fn concurrent_timeline_reports_end_at_the_latest_position_on_one_worker() {
        let shim = Arc::new(Shim::new(Arc::new(crate::shim_fake::FakeBackend), Config::default()));
        // One ratingKey per submitter thread, so each thread's final report
        // is deterministic; submissions themselves race.
        let keys: Vec<(RatingKey, i64)> = (0..4)
            .map(|i| {
                let rk = shim.keys.key_of(&Ident::Title {
                    type_: "movie".into(),
                    id: format!("tt-timeline-{i}"),
                });
                (rk, 10_000 * (i + 1))
            })
            .collect();
        let mut handles = Vec::new();
        for (rk, base) in &keys {
            let (rk, base) = (*rk, *base);
            let shim = Arc::clone(&shim);
            handles.push(std::thread::spawn(move || {
                for i in 0..25 {
                    shim.submit_timeline(rk, base + i * 100, 1_000_000, "playing".into());
                }
                shim.submit_timeline(rk, base + 9_999, 1_000_000, "paused".into());
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        shim.timeline_drain();
        for (rk, base) in &keys {
            assert_eq!(
                shim.watch_sync.watch.get(*rk).offset_ms,
                base + 9_999,
                "rk {rk} must end at its latest (paused) report, never a superseded one"
            );
        }
        let (submitted, _coalesced, processed, workers) = shim.watch_sync.timeline.stats();
        assert_eq!(submitted, 4 * 26);
        assert_eq!(workers, 1, "exactly one timeline worker for the shim's life, not one per report");
        assert!(processed >= 4 && processed <= submitted, "processed={processed} of {submitted}");
    }

    /// A backend that panics building one title's meta, for the timeline-survival pin.
    struct PanicMetaBackend;

    impl Backend for PanicMetaBackend {
        fn catalogs(&self) -> Vec<CatalogInfo> { crate::shim_fake::FakeBackend.catalogs() }
        fn catalog_page(&self, key: &str, skip: u32, genre: Option<&str>) -> Fetch<MetaPreview> {
            crate::shim_fake::FakeBackend.catalog_page(key, skip, genre)
        }
        fn search(&self, query: &str) -> Vec<(CatalogInfo, Vec<MetaPreview>)> {
            crate::shim_fake::FakeBackend.search(query)
        }
        fn meta(&self, type_: &str, id: &str) -> Fetch<Meta> {
            if id == "tt-timeline-panic" {
                panic!("meta fetch exploded");
            }
            crate::shim_fake::FakeBackend.meta(type_, id)
        }
        fn streams(&self, type_: &str, id: &str, deadline: Duration, on_batch: &mut dyn FnMut(&[Stream])) -> Vec<Stream> {
            crate::shim_fake::FakeBackend.streams(type_, id, deadline, on_batch)
        }
        fn subtitles(&self, type_: &str, id: &str) -> Vec<plx_stremio::model::Subtitle> {
            crate::shim_fake::FakeBackend.subtitles(type_, id)
        }
    }

    /// A report whose row build panics must not kill the one timeline worker (or wedge the
    /// queue behind `processing = true`): the panic is caught per report, the guard clears the
    /// in-flight state, and the NEXT report still lands. Before the guard, `timeline_drain`
    /// here timed out with the worker dead and the good report unprocessed.
    #[test]
    fn a_panicking_timeline_report_does_not_wedge_the_worker() {
        // The good report's progress flushes to the process-wide store on drop; keep this
        // test out of the deck-count tests' way (see `watch_rows_serial`).
        let _watch_rows = watch_rows_serial();
        let shim = Arc::new(Shim::new(Arc::new(PanicMetaBackend), Config::default()));
        let panic_rk = shim.keys.key_of(&Ident::Title { type_: "movie".into(), id: "tt-timeline-panic".into() });
        let good_rk = shim.keys.key_of(&Ident::Title { type_: "movie".into(), id: "tt1254207".into() });
        shim.submit_timeline(panic_rk, 5_000, 1_000_000, "paused".into());
        shim.submit_timeline(good_rk, 7_777, 1_000_000, "paused".into());
        shim.timeline_drain();
        assert_eq!(shim.watch_sync.watch.get(panic_rk).offset_ms, 0, "the panicking report applied nothing");
        assert_eq!(
            shim.watch_sync.watch.get(good_rk).offset_ms, 7_777,
            "the worker died on the panic instead of draining the next report"
        );
        let (_submitted, _coalesced, processed, _workers) = shim.watch_sync.timeline.stats();
        assert_eq!(processed, 2, "both reports are counted processed, panic included");
        // The good report's row would otherwise flush into the process-wide store on drop
        // and be inherited by the next deck-counting test that opens a watch state.
        shim.watch_sync.watch.clear_progress(good_rk);
        shim.watch_sync.watch.clear_progress(panic_rk);
    }

    #[test]
    fn an_episode_id_names_its_series() {
        assert_eq!(episode_series_id("tt0944947:1:2", "tmdb:1396"), "tt0944947");
        assert_eq!(episode_series_id("tmdb:1396:3:7", "tmdb:1396"), "tmdb:1396");
        // No season/episode numbers: the content id is the only series name there is.
        assert_eq!(episode_series_id("tt0944947", "tmdb:1396"), "tmdb:1396");
    }

    #[test]
    fn a_tmdb_id_needs_no_lookup_and_an_episode_id_is_stripped_to_its_series() {
        assert_eq!(tmdb_id("tmdb:550", false), Some(550));
        assert_eq!(tmdb_id("TMDB:1396", true), Some(1396));
        assert_eq!(tmdb_id("550", false), Some(550));
        assert_eq!(tmdb_id("tmdb:1396:3:7", true), Some(1396));
        assert_eq!(tmdb_id("tmdb:0", false), None);
        assert_eq!(tmdb_id("", false), None);
    }

    /// Nuvio's account names a title by its IMDb id, so an item that already has one must be
    /// pushed as it is — never rewritten to `tmdb:` — and an episode must carry its season and
    /// episode beside the series id.
    #[test]
    fn a_movie_and_an_episode_are_named_by_imdb() {
        let shim = Shim::new(Arc::new(crate::shim_fake::FakeBackend), Config::default());
        let movie = shim.keys.key_of(&Ident::Title {
            type_: "movie".into(),
            id: "tt0133093".into(),
        });
        let i = shim.nuvio_watch_identity(movie).expect("a movie is a resume point");
        assert_eq!(i.content_id, "tt0133093");
        assert_eq!(i.content_type, "movie");
        assert_eq!(i.video_id, "tt0133093");
        assert_eq!((i.season, i.episode), (None, None));

        let episode = shim.keys.key_of(&Ident::Episode {
            series: "tt0944947".into(),
            video: "tt0944947:1:2".into(),
        });
        let i = shim.nuvio_watch_identity(episode).expect("an episode is a resume point");
        assert_eq!(i.content_id, "tt0944947");
        assert_eq!(i.content_type, "series");
        assert_eq!(i.video_id, "tt0944947:1:2");
        assert_eq!((i.season, i.episode), (Some(1), Some(2)));

        // A season names no single position; neither does a whole series.
        let season = shim
            .keys
            .key_of(&Ident::Season { series: "tt0944947".into(), n: 1 });
        assert!(shim.nuvio_watch_identity(season).is_none());
    }

    #[test]
    fn episode_numbers_reads_only_a_season_episode_tail() {
        assert_eq!(episode_numbers("tt0944947:1:2"), (Some(1), Some(2)));
        assert_eq!(episode_numbers("tmdb:1396:0:5"), (Some(0), Some(5)));
        assert_eq!(episode_numbers("tt0944947"), (None, None));
        assert_eq!(episode_numbers("tmdb:1396"), (None, None));
        assert_eq!(episode_numbers("tt0944947:1"), (None, None));
    }

    fn classified(name: &str, url: &str, hash: Option<&str>, label: &str) -> Classified {
        let mut stream = Stream {
            name: Some(name.to_string()),
            url: Some(url.to_string()),
            info_hash: hash.map(Into::into),
            ..Default::default()
        };
        stream.addon_name = "Torrentio".into();
        Classified {
            url: url.to_string(),
            index: 0,
            stream,
            info: plx_stremio::classify::StreamInfo {
                label: label.to_string(),
                filename: Some(format!("{name}.mkv")),
                size_bytes: Some(10_000),
                height: Some(1080),
                ..Default::default()
            },
        }
    }

    #[test]
    fn a_remembered_torrent_promotes_even_when_ranking_demotes_it() {
        let pinned = classified("pinned", "https://x/pinned.mkv", None, "pinned");
        let best = classified("best", "https://x/best.mkv", None, "best");
        let last = Shim::last_stream_of(&pinned);
        let mut out = vec![(0usize, best), (1usize, pinned)];
        Shim::promote_last_stream(&mut out, Some(&last), false);
        assert_eq!(out[0].1.info.label, "pinned");
    }

    /// a resume whose Part id encodes an arrival index the rebuilt slot no
    /// longer has used to answer 502. The remembered source's stable identity resolves it from
    /// the fresh ranking, while a stream still present at that index keeps priority (an explicit
    /// in-session pick must not be overridden by the memory).
    #[test]
    fn a_stale_part_index_resolves_the_remembered_source_from_fresh_ranking() {
        let remembered = classified("pinned", "https://x/pinned.mkv", None, "pinned");
        let other = classified("other", "https://x/other.mkv", None, "other");
        let last = Shim::last_stream_of(&remembered);
        let other_stream = other.stream.clone();
        let ranked = vec![(0usize, other), (1usize, remembered)];

        let resolved = Shim::part_stream(&ranked, None, Some(&last))
            .expect("a stale index must resolve from the fresh ranking");
        assert_eq!(resolved.name.as_deref(), Some("pinned"));

        // A stream still at the encoded index wins — an explicit pick is not overwritten.
        let picked = Shim::part_stream(&ranked, Some(other_stream), Some(&last))
            .expect("the slot's own stream must win");
        assert_eq!(picked.name.as_deref(), Some("other"));

        // Nothing remembered and nothing at the index: still no stream (the caller's 502).
        assert!(Shim::part_stream(&ranked, None, None).is_none());
    }

    #[test]
    fn a_missing_source_and_an_explicit_pick_steer_randomly_differently() {
        let best = classified("best", "https://x/best.mkv", None, "best");
        let other = classified("other", "https://x/other.mkv", None, "other");
        let last = LastStream {
            addon: "Torrentio".into(),
            filename: Some("gone.mkv".into()),
            size_bytes: Some(10_000),
            height: Some(1080),
            label: "gone".into(),
            ..Default::default()
        };
        let mut out = vec![(0usize, best), (1usize, other)];
        Shim::promote_last_stream(&mut out, Some(&last), false);
        assert_eq!(out[0].1.info.label, "best", "nothing promoted, ranking stands");

        let best = classified("best", "https://x/best.mkv", None, "best");
        let pinned = classified("pinned", "https://x/pinned.mkv", None, "pinned");
        let last = Shim::last_stream_of(&pinned);
        let mut out = vec![(0usize, best), (1usize, pinned)];
        Shim::promote_last_stream(&mut out, Some(&last), true);
        assert_eq!(out[0].1.info.label, "best", "an explicit pick beats the memory");
    }

    /// The slot ranking-cache fixture: a done slot holding `streams` in arrival order.
    fn ranked_cache_fixture(streams: Vec<Stream>) -> (Arc<Shim>, RatingKey, Ident, Arc<StreamSlot>) {
        let shim = Arc::new(Shim::new(Arc::new(crate::shim_fake::FakeBackend), Config::default()));
        let ident = Ident::Title { type_: "movie".into(), id: "tt1254207".into() };
        let rk = shim.keys.key_of(&ident);
        let slot = Arc::new(StreamSlot {
            started: Instant::now(),
            state: Mutex::new(SlotState { streams, done: true, ..Default::default() }),
            cv: Condvar::new(),
        });
        shim.stream_state.streams.lock().unwrap().insert(rk, slot.clone());
        (shim, rk, ident, slot)
    }

    fn cache_stream(name: &str, url: &str) -> Stream {
        let mut s = Stream { name: Some(name.into()), url: Some(url.into()), ..Default::default() };
        s.addon_name = "Torrentio".into();
        s
    }

    /// **The ranked cache serves repeat reads without re-classifying, and every
    /// rank-parameter change re-ranks.** `rank_computes` counts stored computations
    /// on the slot. Selected/last-stream promotion stays OUTSIDE the cache: both
    /// still steer a cache hit, and mangling a returned list cannot poison it
    /// (hits hand out clones).
    #[test]
    fn ranked_cache_hits_skip_classification_but_promotions_still_apply() {
        let (shim, rk, ident, slot) = ranked_cache_fixture(vec![
            cache_stream("720p", "https://x/low.mkv"),
            cache_stream("4k", "https://x/high.mkv"),
        ]);
        let computes = |slot: &Arc<StreamSlot>| slot.state.lock().unwrap().rank_computes;

        let mut r1 = shim.ranked(rk, &ident, None, Duration::ZERO, false);
        assert_eq!(r1.streams.iter().map(|(i, _)| *i).collect::<Vec<_>>(), [1, 0], "4k first; indices are arrival slots");
        assert_eq!(computes(&slot), 1);

        r1.streams.remove(0); // mutating a returned list must not poison the cache
        let r2 = shim.ranked(rk, &ident, None, Duration::ZERO, false);
        assert_eq!(computes(&slot), 1, "second read with same key is a cache hit");
        assert_eq!(r2.streams.iter().map(|(i, _)| *i).collect::<Vec<_>>(), [1, 0]);

        // Selected promotion applies per call on the cached ranking.
        slot.state.lock().unwrap().selected = Some(0);
        let r3 = shim.ranked(rk, &ident, None, Duration::ZERO, false);
        assert_eq!(computes(&slot), 1, "selected is outside the cache key");
        assert_eq!(r3.streams[0].0, 0, "the pick leads despite the cached order");

        // Last-stream promotion likewise (only when nothing is selected).
        slot.state.lock().unwrap().selected = None;
        let last = Shim::last_stream_of(&r2.streams[1].1);
        shim.watch_sync.watch.set_last_stream(rk, last);
        let r4 = shim.ranked(rk, &ident, None, Duration::ZERO, false);
        assert_eq!(computes(&slot), 1);
        assert_eq!(r4.streams[0].0, 0, "the remembered source promotes over the cache hit");

        // A landing batch bumps the generation and forces a re-rank.
        slot.state.lock().unwrap().land_batch(vec![cache_stream("1080p", "https://x/mid.mkv")]);
        let r5 = shim.ranked(rk, &ident, None, Duration::ZERO, false);
        assert_eq!(computes(&slot), 2, "new batch re-ranks");
        // (r5 order: last-stream (0) promoted first, then ranked order 1, 2.)
        assert_eq!(r5.streams.iter().map(|(i, _)| *i).collect::<Vec<_>>(), [0, 1, 2]);

        // Each rank parameter is part of the key.
        let _ = shim.ranked(rk, &ident, Some(5400), Duration::ZERO, false);
        assert_eq!(computes(&slot), 3, "changed runtime_secs re-ranks");
        shim.set_audio_codecs(vec!["aac".into()]);
        let _ = shim.ranked(rk, &ident, Some(5400), Duration::ZERO, false);
        assert_eq!(computes(&slot), 4, "changed audio_ok re-ranks");
        // White-box: the public setters clear the slot map, which would drop the
        // fixture slot; `torrent_server()` reads these two fields directly.
        shim.p2p_enabled.store(true, Ordering::Relaxed);
        *shim.torrent_server.write().unwrap() = Some("http://127.0.0.1:11470".into());
        let _ = shim.ranked(rk, &ident, Some(5400), Duration::ZERO, false);
        assert_eq!(computes(&slot), 5, "changed torrent_server re-ranks");
    }

    /// **A Part request (the seek-reopen path) resolves the same first playable
    /// stream from the cache as a fresh ranking would, every time.** The Part id
    /// names the arrival index `ranked` minted; `part` must 302 to that stream's
    /// URL on the first call and on a reopen, without re-classifying.
    #[test]
    fn part_requests_resolve_the_cached_first_playable_identically() {
        let (shim, rk, ident, slot) = ranked_cache_fixture(vec![
            cache_stream("720p", "https://x/low.mkv"),
            cache_stream("4k", "https://x/high.mkv"),
        ]);
        let ranked = shim.ranked(rk, &ident, None, Duration::ZERO, false);
        let (first_idx, first) = &ranked.streams[0];
        assert_eq!(*first_idx, 1);
        let pid = rk.0 * PART_STRIDE + *first_idx as i64;
        for _ in 0..2 {
            // First open and a seek reopen take the same path.
            let resp = shim.part(pid);
            assert_eq!(resp.status, 302);
            let location = resp.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("location")).map(|(_, v)| v.clone());
            assert_eq!(location.as_deref(), Some(first.url.as_str()), "Part resolves the ranked-first stream");
        }
        assert_eq!(slot.state.lock().unwrap().rank_computes, 1, "Part reads hit the cache");
    }

    /// **A Part serve must not re-burn the subtitle grace.** The decision read
    /// waits out `stream_grace` (2500 ms) for a pending subtitle pick; the Part
    /// serve discards subtitles, so honoring the grace there again added a
    /// constant ~2.5 s to every `ff: open` while subs were pending. The control
    /// (`ranked`, grace honored) still burns it — the Part path does not.
    #[test]
    fn part_ranked_does_not_wait_out_the_subtitle_grace() {
        let cfg = Config { stream_grace: Duration::from_millis(600), ..Config::default() };
        let shim = Arc::new(Shim::new(Arc::new(crate::shim_fake::FakeBackend), cfg));
        shim.account.set_subtitle_prefs_for_test(2, "en");
        let ident = Ident::Title { type_: "movie".into(), id: "tt1254207".into() };
        let rk = shim.keys.key_of(&ident);
        let slot = Arc::new(StreamSlot {
            started: Instant::now(),
            state: Mutex::new(SlotState {
                streams: vec![cache_stream("4k", "https://x/high.mkv")],
                done: true,
                ..Default::default()
            }),
            cv: Condvar::new(),
        });
        shim.stream_state.streams.lock().unwrap().insert(rk, slot.clone());

        let pid = rk.0 * PART_STRIDE + BEST_PART as i64;
        let t0 = Instant::now();
        let resp = shim.part(pid);
        assert_eq!(resp.status, 302);
        assert!(
            t0.elapsed() < Duration::from_millis(300),
            "Part serve waited out the subtitle grace ({:?})",
            t0.elapsed()
        );

        let t0 = Instant::now();
        let ranked = shim.ranked(rk, &ident, None, Duration::from_secs(60), true);
        assert!(!ranked.streams.is_empty());
        assert!(
            t0.elapsed() >= Duration::from_millis(550),
            "control ranked() should still burn the grace, took only {:?}",
            t0.elapsed()
        );

        // The still-filling case: addons are still answering (done=false) and no
        // pick is recorded, but a playable stream has landed. The Part serve must
        // open the file it has NOW, not arm a second grace — gating only
        // `wait_for_subs` left exactly this branch burning.
        slot.state.lock().unwrap().done = false;
        let t0 = Instant::now();
        let resp = shim.part(pid);
        assert_eq!(resp.status, 302);
        assert!(
            t0.elapsed() < Duration::from_millis(300),
            "Part serve on a filling slot re-burned the grace ({:?})",
            t0.elapsed()
        );
        let t0 = Instant::now();
        let ranked = shim.ranked(rk, &ident, None, Duration::from_secs(60), true);
        assert!(!ranked.streams.is_empty());
        assert!(
            t0.elapsed() >= Duration::from_millis(550),
            "control ranked() on a filling slot should still burn the grace, took only {:?}",
            t0.elapsed()
        );
    }

    /// A row Nuvio's own app pushed with a synthetic episode video id is placed through the
    /// series meta's season/episode, so it lands on the addon's real episode (and has a row
    /// snapshot Continue Watching can draw); an episode the series does not have is skipped.
    #[test]
    fn a_synthetic_episode_row_is_placed_through_season_and_episode() {
        let _serial = watch_rows_serial();
        let shim = Shim::new(Arc::new(crate::shim_fake::FakeBackend), Config::default());
        let series = crate::shim_fake::FAKE_SERIES_ID;
        let found = shim
            .account_watch_key(&plx_stremio::nuvio::WatchProgress {
                content_id: series.into(),
                content_type: "series".into(),
                video_id: format!("{NUVIO_SYNTHETIC_EPISODE}1:2"),
                season: Some(1),
                episode: Some(2),
                position: 1000,
                duration: 2000,
                last_watched: 3000,
            }, &shim.pull_key_scan())
            .expect("season 1 episode 2 exists");
        assert_eq!(
            shim.keys.ident(found),
            Some(Ident::Episode {
                series: series.into(),
                video: format!("{series}:1:2"),
            })
        );
        assert!(shim
            .account_watch_key(&plx_stremio::nuvio::WatchProgress {
                content_id: series.into(),
                content_type: "series".into(),
                video_id: format!("{NUVIO_SYNTHETIC_EPISODE}9:9"),
                season: Some(9),
                episode: Some(9),
                position: 1000,
                duration: 2000,
                last_watched: 3000,
            }, &shim.pull_key_scan())
            .is_none());
    }

    /// A bound row the local stamp already beats is dropped by `pull_row_key` without
    /// paying identity resolution; a bound row at exactly the local stamp (tie) still
    /// merges, and an unbound row still resolves.
    #[test]
    fn a_bound_losing_pull_row_skips_identity_resolution() {
        let _serial = watch_rows_serial();
        let shim = Shim::new(Arc::new(crate::shim_fake::FakeBackend), Config::default());
        let entry = plx_stremio::nuvio::WatchProgress {
            content_id: "tt-pull-stamp".into(),
            content_type: "movie".into(),
            video_id: "tt-pull-stamp".into(),
            season: None,
            episode: None,
            position: 1000,
            duration: 2000,
            last_watched: 50_000,
        };
        // Bind the row identity to a local key whose stamp is newer (50) than the pull (40s→ stamp passed as secs).
        shim.watch_sync.watch.bind_account_key(&entry.content_id, &entry.video_id, RatingKey(91_000_777));
        assert!(shim.watch_sync.watch.merge_remote(RatingKey(91_000_777), 500, 2000, 50, None));
        let before = ACCOUNT_WATCH_RESOLVES.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(shim.pull_row_key(shim.watch_sync.watch.profile_index(), &entry, 40, &shim.pull_key_scan()), None, "newer local stamp wins cheaply");
        assert_eq!(
            ACCOUNT_WATCH_RESOLVES.load(std::sync::atomic::Ordering::SeqCst),
            before,
            "a bound losing row performs no identity resolution"
        );
        // Tie: stamp == local merges (strictly-greater loses), still with no resolution
        // beyond the bound hit.
        assert_eq!(shim.pull_row_key(shim.watch_sync.watch.profile_index(), &entry, 50, &shim.pull_key_scan()), Some(RatingKey(91_000_777)));
        // Unbound rows resolve identity (counter moves) and then stamp-check.
        let unbound = plx_stremio::nuvio::WatchProgress { content_id: "tt-pull-unbound".into(), video_id: "tt-pull-unbound".into(), ..entry.clone() };
        assert!(shim.pull_row_key(shim.watch_sync.watch.profile_index(), &unbound, 40, &shim.pull_key_scan()).is_some());
        assert!(ACCOUNT_WATCH_RESOLVES.load(std::sync::atomic::Ordering::SeqCst) > before);
    }

    /// A key interned mid-pull (registered into the scan) is found by a later
    /// row in the other id form — the scan snapshot alone would miss it and
    /// intern a duplicate stamped 0.
    #[test]
    fn a_key_interned_mid_pull_is_found_by_a_later_row_in_the_other_id_form() {
        let _serial = watch_rows_serial();
        let shim = Shim::new(Arc::new(crate::shim_fake::FakeBackend), Config::default());
        {
            let mut cache = shim.tmdb_state.imdb_ids.lock().unwrap_or_else(|e| e.into_inner());
            cache.insert(("movie".into(), "tmdb:990005".into()), Some("tt9900005".into()));
        }
        let scan = shim.pull_key_scan();
        // Interned after the snapshot, as a pull row earlier in the same pull would.
        let ident = Ident::Title { type_: "movie".into(), id: "tmdb:990005".into() };
        let rk = shim.keys.key_of(&ident);
        scan.note_interned(rk, ident);
        assert_eq!(
            shim.existing_title_key(&scan, "movie", "tt9900005"),
            Some(rk),
            "the mid-pull interned key resolves in its other id form"
        );
    }

    /// The duplicate-id-form bug, both directions: a title interned locally in
    /// one id form (`tmdb:…` from a catalog, `tt…` from an addon) and pulled
    /// back in the other must resolve to the SAME local key — the scrobbled
    /// one, tombstone stamp and all — never a fresh key stamped 0. The TMDB
    /// resolution is seeded into the identity cache so the test needs no
    /// network; on a device the same cache is filled by TMDB itself.
    #[test]
    fn a_pulled_row_in_the_other_id_form_reuses_the_scrobbled_key() {
        let _serial = watch_rows_serial();
        let shim = Shim::new(Arc::new(crate::shim_fake::FakeBackend), Config::default());
        {
            let mut cache = shim.tmdb_state.imdb_ids.lock().unwrap_or_else(|e| e.into_inner());
            cache.insert(("movie".into(), "tmdb:990001".into()), Some("tt9900001".into()));
            cache.insert(("movie".into(), "tmdb:990002".into()), Some("tt9900002".into()));
        }
        // tmdb-local, tt-pulled: a catalog key mark-watched, the account row in tt form.
        let rk_a = shim.keys.key_of(&Ident::Title { type_: "movie".into(), id: "tmdb:990001".into() });
        shim.watch_sync.watch.progress(rk_a, 4000, 10_000, None);
        let push_a = shim.watch_sync.watch.get(rk_a).last_viewed_at;
        shim.watch_sync.watch.scrobble(rk_a, true);
        let tomb_a = shim.watch_sync.watch.get(rk_a).last_viewed_at;
        let tt_row = plx_stremio::nuvio::WatchProgress {
            content_id: "tt9900001".into(), content_type: "movie".into(), video_id: "tt9900001".into(),
            season: None, episode: None, position: 4000, duration: 10_000, last_watched: tomb_a * 1000,
        };
        assert_eq!(shim.pull_row_key(shim.watch_sync.watch.profile_index(), &tt_row, tomb_a, &shim.pull_key_scan()), Some(rk_a),
            "the tt-form row resolves to the tmdb-form scrobbled key, not a duplicate");
        assert_eq!(
            shim.keys.existing_key_of(&Ident::Title { type_: "movie".into(), id: "tt9900001".into() }),
            None, "no tt-form duplicate was interned"
        );
        // And the pre-scrobble push at its own stamp loses on that key.
        assert!(!shim.watch_sync.watch.merge_remote(rk_a, 4000, 10_000, push_a, None));
        assert_eq!((shim.watch_sync.watch.get(rk_a).view_count, shim.watch_sync.watch.get(rk_a).offset_ms), (1, 0));

        // tt-local, tmdb-pulled: an addon key mark-unwatched, the row in tmdb form.
        let rk_b = shim.keys.key_of(&Ident::Title { type_: "movie".into(), id: "tt9900002".into() });
        shim.watch_sync.watch.progress(rk_b, 4000, 10_000, None);
        let push_b = shim.watch_sync.watch.get(rk_b).last_viewed_at;
        shim.watch_sync.watch.scrobble(rk_b, false);
        let tomb_b = shim.watch_sync.watch.get(rk_b).last_viewed_at;
        let tmdb_row = plx_stremio::nuvio::WatchProgress {
            content_id: "tmdb:990002".into(), content_type: "movie".into(), video_id: "tmdb:990002".into(),
            season: None, episode: None, position: 4000, duration: 10_000, last_watched: tomb_b * 1000,
        };
        assert_eq!(shim.pull_row_key(shim.watch_sync.watch.profile_index(), &tmdb_row, tomb_b, &shim.pull_key_scan()), Some(rk_b),
            "the tmdb-form row resolves to the tt-form scrobbled key, not a duplicate");
        assert_eq!(
            shim.keys.existing_key_of(&Ident::Title { type_: "movie".into(), id: "tmdb:990002".into() }),
            None, "no tmdb-form duplicate was interned"
        );
        assert!(!shim.watch_sync.watch.merge_remote(rk_b, 4000, 10_000, push_b, None));
        assert_eq!((shim.watch_sync.watch.get(rk_b).view_count, shim.watch_sync.watch.get(rk_b).offset_ms), (0, 0));
    }

    /// A timeline report queued before a scrobble but processed after it must
    /// not re-apply its stale position — neither locally nor to the account.
    /// Deterministic: the report is enqueued with no worker running, the
    /// scrobble lands, then the worker starts.
    #[test]
    fn a_timeline_report_queued_before_a_scrobble_does_not_reapply() {
        let shim = Arc::new(Shim::new(Arc::new(crate::shim_fake::FakeBackend), Config::default()));
        let rk = shim.keys.key_of(&Ident::Title { type_: "movie".into(), id: "tt-timeline-gen".into() });
        shim.watch_sync.watch.progress(rk, 1000, 100_000, None);
        let gen = shim.watch_sync.watch.scrobble_generation();
        assert!(shim.watch_sync.timeline.enqueue(rk, 5000, 100_000, "paused".into(), gen));
        shim.watch_sync.watch.scrobble(rk, false);
        shim.spawn_timeline_worker();
        shim.timeline_drain();
        assert_eq!(shim.watch_sync.watch.get(rk).offset_ms, 0, "the stale queued report was dropped");
        // A report submitted after the scrobble applies normally.
        shim.submit_timeline(rk, 7000, 100_000, "paused".into());
        shim.timeline_drain();
        assert_eq!(shim.watch_sync.watch.get(rk).offset_ms, 7000);
    }

    /// Pulled watched rows resolve through the same canonical keys as resume
    /// points, lose to a newer local tombstone, and name episodes by
    /// season/episode. A whole-series row names no leaf and is skipped.
    #[test]
    fn a_watched_row_resolves_to_the_canonical_local_key() {
        let _serial = watch_rows_serial();
        let shim = Shim::new(Arc::new(crate::shim_fake::FakeBackend), Config::default());
        {
            let mut cache = shim.tmdb_state.imdb_ids.lock().unwrap_or_else(|e| e.into_inner());
            cache.insert(("movie".into(), "tmdb:990003".into()), Some("tt9900003".into()));
        }
        let rk = shim.keys.key_of(&Ident::Title { type_: "movie".into(), id: "tmdb:990003".into() });
        shim.watch_sync.watch.progress(rk, 4000, 10_000, None);
        let push_stamp = shim.watch_sync.watch.get(rk).last_viewed_at;
        shim.watch_sync.watch.scrobble(rk, false);
        let older = plx_stremio::nuvio::WatchedItem {
            content_id: "tt9900003".into(), content_type: "movie".into(), title: None,
            season: None, episode: None, watched_at: push_stamp * 1000,
        };
        assert_eq!(shim.watched_row_key(shim.watch_sync.watch.profile_index(), &older, push_stamp, &shim.pull_key_scan()), None,
            "an older watched row loses to the unwatched tombstone on the deduped key");
        assert_eq!(
            shim.keys.existing_key_of(&Ident::Title { type_: "movie".into(), id: "tt9900003".into() }),
            None, "resolving the losing row interned no duplicate"
        );
        let newer_stamp = push_stamp + 3600;
        let newer = plx_stremio::nuvio::WatchedItem { watched_at: newer_stamp * 1000, ..older.clone() };
        assert_eq!(shim.watched_row_key(shim.watch_sync.watch.profile_index(), &newer, newer_stamp, &shim.pull_key_scan()), Some((rk, "tt9900003".into())));

        // An episode watched row resolves through the series meta to the episode key.
        let series = crate::shim_fake::FAKE_SERIES_ID;
        let ep_rk = shim.episode_key(series, &format!("{series}:1:2"));
        shim.watch_sync.watch.progress(ep_rk, 1000, 100_000, None);
        let ep_stamp = shim.watch_sync.watch.get(ep_rk).last_viewed_at;
        let ep_row = plx_stremio::nuvio::WatchedItem {
            content_id: series.into(), content_type: "series".into(), title: None,
            season: Some(1), episode: Some(2), watched_at: (ep_stamp + 60) * 1000,
        };
        assert_eq!(
            shim.watched_row_key(shim.watch_sync.watch.profile_index(), &ep_row, ep_stamp + 60, &shim.pull_key_scan()),
            Some((ep_rk, format!("{series}:1:2")))
        );
        // A whole-series watched row names no leaf key.
        let whole = plx_stremio::nuvio::WatchedItem { season: None, episode: None, ..ep_row.clone() };
        assert_eq!(shim.watched_row_key(shim.watch_sync.watch.profile_index(), &whole, ep_stamp + 60, &shim.pull_key_scan()), None);
    }
}

/// FNV-1a (64-bit) over the string's bytes: a stable, dependency-free stamp for
/// a URL, so the same art always stamps alike and changed art stamps anew.
fn fnv1a(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// The four corners of the deterministic `UltraBlurColors` envelope derived from a poster
/// URL's hash, in `UltraBlurColors::corners` ring order (top-left, top-right, bottom-right,
/// bottom-left) as 0..1 floats — the same colours [`blur_colors`] stamps on a row, at the
/// same byte precision the hex carries. Exposed for the one consumer that never sees a row:
/// the Watchlist's guid match, which keys its page ground from these corners.
pub fn blur_corners(seed: &str) -> [[f32; 3]; 4] {
    fn hsl_rgb(h: f32, s: f32, l: f32) -> [f32; 3] {
        let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
        let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
        let m = l - c / 2.0;
        let (r1, g1, b1) = if h < 60.0 {
            (c, x, 0.0)
        } else if h < 120.0 {
            (x, c, 0.0)
        } else if h < 180.0 {
            (0.0, c, x)
        } else if h < 240.0 {
            (0.0, x, c)
        } else if h < 300.0 {
            (x, 0.0, c)
        } else {
            (c, 0.0, x)
        };
        // The byte the hex form carries, as a fraction — so the two derivations agree exactly.
        [
            ((r1 + m) * 255.0).round() as u8 as f32 / 255.0,
            ((g1 + m) * 255.0).round() as u8 as f32 / 255.0,
            ((b1 + m) * 255.0).round() as u8 as f32 / 255.0,
        ]
    }
    let h = fnv1a(if seed.is_empty() { "nuvio" } else { seed });
    std::array::from_fn(|i| {
        let i = i as u64;
        let hue =
            (((h >> (i * 13)) as f32 / (1u64 << 13) as f32) * 360.0 + (i as f32 * 97.0)) % 360.0;
        let sat = 0.62 + (((h >> (i * 7 + 3)) & 0x7f) as f32 / 127.0) * 0.28;
        let light = 0.34 + (((h >> (i * 5 + 11)) & 0x3f) as f32 / 63.0) * 0.16;
        hsl_rgb(hue, sat, light)
    })
}

/// Deterministic four-corner `UltraBlurColors` envelope derived from a poster URL's hash.
fn blur_colors(seed: &str) -> serde_json::Value {
    fn hex(c: [f32; 3]) -> String {
        format!(
            "#{:02x}{:02x}{:02x}",
            (c[0] * 255.0).round() as u8,
            (c[1] * 255.0).round() as u8,
            (c[2] * 255.0).round() as u8
        )
    }
    let corners = blur_corners(seed);
    serde_json::json!({
        "topLeft": hex(corners[0]),
        "topRight": hex(corners[1]),
        "bottomRight": hex(corners[2]),
        "bottomLeft": hex(corners[3]),
    })
}

#[cfg(test)]
mod poster_provider_tests {
    use super::*;

    /// `blur_corners` is the derivation `blur_colors` stamps on a row, read back as floats:
    /// the Watchlist guid match keys its ground from the corners, so the two must agree
    /// byte for byte or the same title would wash differently on different pages.
    #[test]
    fn blur_corners_are_the_corners_blur_colors_stamps() {
        fn hex3(s: &str) -> [f32; 3] {
            let v = u32::from_str_radix(s.trim_start_matches('#'), 16).expect("hex colour");
            [
                ((v >> 16) & 0xff) as f32 / 255.0,
                ((v >> 8) & 0xff) as f32 / 255.0,
                (v & 0xff) as f32 / 255.0,
            ]
        }
        for seed in ["https://addon/poster.jpg", "", "tmdb:603"] {
            let row = blur_colors(seed);
            let corners = blur_corners(seed);
            for (slot, key) in ["topLeft", "topRight", "bottomRight", "bottomLeft"].iter().zip(0..) {
                assert_eq!(corners[key], hex3(row[*slot].as_str().expect("corner hex")), "{seed} {slot}");
            }
            assert!(corners.iter().any(|c| *c != [0.0, 0.0, 0.0]), "not a black envelope: {seed}");
        }
    }

    /// keep the old fork's poster rule intact — the provider's identity is the
    /// item's own id. A `tmdb:` id keeps the addon's artwork; a `tt…` id gets a BetterPoster.
    #[test]
    fn the_items_own_id_is_the_poster_lookup_identity() {
        let backend = Arc::new(crate::shim_backend::AddonBackend::new(
            plx_stremio::addons::AddonSet::defaults(),
        ));
        let shim = Shim::new(backend, Config::default());
        assert_eq!(
            shim.poster_url("tmdb:603", Some("https://addon/poster.jpg")),
            "https://addon/poster.jpg"
        );
        assert!(shim
            .poster_url("tt1254207", Some("https://addon/poster.jpg"))
            .starts_with("https://btttr.cc/poster/imdb/poster-default/tt1254207.jpg"));
    }
}

#[cfg(test)]
// resume rows live in the process-wide redb store, so tests that count
// `in_progress()` rows must not overlap with the one that seeds an outgoing profile's row.
static WATCH_ROWS_SERIAL: Mutex<()> = Mutex::new(());

#[cfg(test)]
fn watch_rows_serial() -> std::sync::MutexGuard<'static, ()> {
    WATCH_ROWS_SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

/// A fresh temp store for one test, passed into the shim/watch it exercises: no
/// process-wide install, so a test's seeded rows can never answer another test.
#[cfg(test)]
fn temp_test_store() -> Arc<plx_nuvio_store::Store> {
    static SEQ: std::sync::atomic::AtomicU64 =
        std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("nuvio-shim-test-store-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    plx_nuvio_store::Store::open_at(&dir.join("t.redb")).unwrap()
}

/// Seed one profile's durable watch row (`state:<profile>`), the exact shape `WatchFile` reads.
#[cfg(test)]
fn seed_watch_rows(store: &plx_nuvio_store::Store, profile: u32, key: &str, offset_ms: i64, title: &str) {
    let file = json!({
        "items": {
            key: {
                "offset_ms": offset_ms, "duration_ms": 600_000,
                "last_viewed_at": 1_700_000_100, "view_count": 0, "last_stream": null
            }
        },
        "rows": { key: { "ratingKey": key, "title": title, "type": "movie", "librarySectionID": 1 } },
        "account_keys": {}
    });
    store
        .put(
            plx_nuvio_store::Table::Watch,
            &format!("state:{profile}"),
            &serde_json::to_vec(&file).unwrap(),
        )
        .unwrap();
}

#[cfg(test)]
mod catalog_selector_tests {
    use super::*;

    fn meta(name: &str, rating: Option<&str>, year: Option<&str>, genres: &[&str]) -> MetaPreview {
        MetaPreview {
            id: format!("tt-{name}"),
            name: name.into(),
            imdb_rating: rating.map(str::to_string),
            release_info: year.map(str::to_string),
            genres: genres.iter().map(|g| g.to_string()).collect(),
            ..Default::default()
        }
    }

    struct GenreBackend;

    impl Backend for GenreBackend {
        fn catalogs(&self) -> Vec<CatalogInfo> {
            vec![CatalogInfo {
                key: "genre/movie/all".into(),
                title: "All".into(),
                type_: "movie".into(),
                genres: Vec::new(),
            }]
        }
        fn catalog_page(
            &self,
            _key: &str,
            _skip: u32,
            _genre: Option<&str>,
        ) -> Fetch<MetaPreview> {
            Fetch::ok(vec![meta(
                "Alpha",
                Some("8.0"),
                Some("2020-01-02"),
                &["Science Fiction"],
            )], 1, 1)
        }
        fn search(&self, _query: &str) -> Vec<(CatalogInfo, Vec<MetaPreview>)> {
            Vec::new()
        }
        fn meta(&self, _type_: &str, _id: &str) -> Fetch<Meta> {
            Fetch::ok(Vec::new(), 0, 1)
        }
        fn streams(
            &self,
            _type_: &str,
            _id: &str,
            _deadline: Duration,
            _on_batch: &mut dyn FnMut(&[Stream]),
        ) -> Vec<Stream> {
            Vec::new()
        }
        fn subtitles(&self, _type_: &str, _id: &str) -> Vec<plx_stremio::model::Subtitle> {
            Vec::new()
        }
    }

    fn get(path: &str, query: &[(&str, &str)]) -> Request {
        Request {
            method: "GET".into(),
            path: path.into(),
            query: query
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
            headers: HashMap::new(),
            body: Vec::new(),
        }
    }

    /// Two movie catalogs, one of them Cinemeta's `top`, so a request that names a catalog can be
    /// told apart from the sort menu's old "popularity means top" rewrite.
    struct TwoCatalogBackend;

    impl Backend for TwoCatalogBackend {
        fn catalogs(&self) -> Vec<CatalogInfo> {
            vec![
                CatalogInfo {
                    key: "addon/movie/top".into(),
                    title: "Popular Movies".into(),
                    type_: "movie".into(),
                    genres: Vec::new(),
                },
                CatalogInfo {
                    key: "addon/movie/nfx".into(),
                    title: "Netflix Movies".into(),
                    type_: "movie".into(),
                    genres: Vec::new(),
                },
            ]
        }
        fn catalog_page(
            &self,
            key: &str,
            skip: u32,
            _genre: Option<&str>,
        ) -> Fetch<MetaPreview> {
            if skip > 0 {
                return crate::shim_backend::Fetch::ok(Vec::new(), 1, 1);
            }
            match key {
                "addon/movie/top" => Fetch::ok(vec![meta(
                    "Popular One",
                    Some("8.0"),
                    Some("2020-01-02"),
                    &[],
                )], 1, 1),
                "addon/movie/nfx" => Fetch::ok(vec![meta(
                    "Netflix One",
                    Some("7.0"),
                    Some("2021-01-02"),
                    &[],
                )], 1, 1),
                _ => Fetch::with_fault(Vec::new(), 0, 1),
            }
        }
        fn search(&self, _query: &str) -> Vec<(CatalogInfo, Vec<MetaPreview>)> {
            Vec::new()
        }
        fn meta(&self, _type_: &str, _id: &str) -> Fetch<Meta> {
            Fetch::ok(Vec::new(), 0, 1)
        }
        fn streams(
            &self,
            _type_: &str,
            _id: &str,
            _deadline: Duration,
            _on_batch: &mut dyn FnMut(&[Stream]),
        ) -> Vec<Stream> {
            Vec::new()
        }
        fn subtitles(&self, _type_: &str, _id: &str) -> Vec<plx_stremio::model::Subtitle> {
            Vec::new()
        }
    }

    fn first_title(response: &Response) -> String {
        let body: Value = serde_json::from_slice(&response.body).unwrap();
        body["MediaContainer"]["Metadata"][0]["title"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }

    /// The app fetches the first page without a sort, then sends `sort=popularity` on every page
    /// after it learned the menu. That sort must reorder *within* the chosen catalog, never rewrite
    /// the catalog: doing so made every page past the first revert to Popular Movies.
    #[test]
    fn a_named_catalog_survives_the_sort_the_client_sends_on_later_pages() {
        let shim = Arc::new(Shim::new(Arc::new(TwoCatalogBackend), Config::default()));
        let first = shim.handle(&get(
            "/library/sections/1/all",
            &[("catalog", "addon/movie/nfx")],
        ));
        assert_eq!(first_title(&first), "Netflix One");
        for sort in [
            "popularity:desc",
            "popularity:asc",
            "rating:desc",
            "titleSort",
        ] {
            let later = shim.handle(&get(
                "/library/sections/1/all",
                &[("catalog", "addon/movie/nfx"), ("sort", sort)],
            ));
            assert_eq!(
                first_title(&later),
                "Netflix One",
                "sort {sort:?} replaced the chosen catalog"
            );
        }
    }

    /// A listing that names no catalog keeps the old behavior: Cinemeta exposes orders as catalogs,
    /// so "Popularity" means its `top` one.
    #[test]
    fn without_a_named_catalog_a_popularity_sort_still_means_the_top_catalog() {
        let shim = Arc::new(Shim::new(Arc::new(TwoCatalogBackend), Config::default()));
        let response = shim.handle(&get(
            "/library/sections/1/all",
            &[("sort", "popularity:desc")],
        ));
        assert_eq!(first_title(&response), "Popular One");
    }

    #[test]
    fn parses_only_the_sorts_the_shim_advertises() {
        assert_eq!(
            parse_catalog_sort(Some("titleSort")),
            Some((CatalogSort::Title, false))
        );
        assert_eq!(
            parse_catalog_sort(Some("rating:desc")),
            Some((CatalogSort::Rating, true))
        );
        assert_eq!(
            parse_catalog_sort(Some("releaseDate:desc")),
            Some((CatalogSort::ReleaseDate, true))
        );
        assert_eq!(
            parse_catalog_sort(Some("year:asc")),
            Some((CatalogSort::ReleaseDate, false))
        );
        assert_eq!(
            parse_catalog_sort(Some("popularity:desc")),
            Some((CatalogSort::Popularity, true))
        );
        assert_eq!(
            parse_catalog_sort(Some("addedAt:desc")),
            Some((CatalogSort::AddedAt, true))
        );
        assert_eq!(parse_catalog_sort(None), None);
    }

    #[test]
    fn added_at_is_not_advertised_as_a_viewer_sort_on_nuvio_content() {
        let sorts = sort_entries_for(Some("some-addon/movie/catalog"));
        let sorts = sorts.as_array().unwrap();
        assert!(sorts.iter().all(|s| s["key"] != "addedAt"));
        assert!(sorts.iter().any(|s| s["key"] == "titleSort"));
    }

    #[test]
    fn added_at_min_filter_keeps_rows_at_or_above_the_probe() {
        assert!(added_at_min_keeps(None, 0));
        assert!(added_at_min_keeps(Some(100), 100));
        assert!(added_at_min_keeps(Some(100), 101));
        assert!(!added_at_min_keeps(Some(100), 99));
    }

    #[test]
    fn unmatched_routes_are_404_not_empty_success() {
        let shim = Arc::new(Shim::new(Arc::new(crate::shim_fake::FakeBackend), Config::default()));
        let response = shim.handle(&get("/definitely/not/a/pms/route", &[]));
        assert_eq!(response.status, 404);
    }

    #[test]
    fn compares_catalogs_by_the_advertised_keys() {
        let a = meta("Alpha", Some("7.1"), Some("2001-01-01"), &["Action"]);
        let b = meta("beta", Some("8.4"), Some("2020-01-01"), &["Drama"]);
        assert_eq!(
            compare_catalog(&a, &b, CatalogSort::Title, None),
            CmpOrdering::Less
        );
        assert_eq!(
            compare_catalog(&a, &b, CatalogSort::Rating, None),
            CmpOrdering::Less
        );
        assert_eq!(
            compare_catalog(&a, &b, CatalogSort::ReleaseDate, None),
            CmpOrdering::Less
        );
        assert_eq!(
            compare_catalog(&b, &a, CatalogSort::Rating, None),
            CmpOrdering::Greater
        );
        // Popularity is the catalog's own order: never a re-sort.
        assert_eq!(
            compare_catalog(&a, &b, CatalogSort::Popularity, None),
            CmpOrdering::Equal
        );
        // Missing scores/dates sort last rather than pretending to be zero.
        let missing = meta("Gamma", None, None, &[]);
        assert_eq!(
            compare_catalog(&a, &missing, CatalogSort::Rating, None),
            CmpOrdering::Less
        );
        assert_eq!(
            compare_catalog(&missing, &a, CatalogSort::ReleaseDate, None),
            CmpOrdering::Greater
        );
    }

    #[test]
    fn genre_matching_folds_addon_and_tmdb_spellings() {
        assert!(genre_matches("Sci-Fi", "Science Fiction"));
        assert!(genre_matches("Science Fiction", "Sci-Fi"));
        assert!(genre_matches("Action", "Action & Adventure"));
        assert!(genre_matches("Fantasy", "Sci-Fi & Fantasy"));
        assert!(!genre_matches("Comedy", "Action"));
        assert!(!genre_matches("", "Action"));
    }

    #[test]
    fn the_genre_menu_merges_the_tmdb_baseline_without_duplicates() {
        let merged = merged_genres(&["Sci-Fi".into(), "Action".into()], false);
        assert_eq!(merged[0], "Sci-Fi");
        assert_eq!(
            merged
                .iter()
                .filter(|g| genre_key(g) == genre_key("Science Fiction"))
                .count(),
            1
        );
        assert!(merged.iter().any(|g| g == "Drama"));
        let series = merged_genres(&[], true);
        assert!(series.iter().any(|g| g == "Sci-Fi & Fantasy"));
        let id = tag_id("Drama").to_string();
        assert_eq!(resolve_genre(&merged, &id), "Drama");
    }

    #[test]
    fn a_tmdb_content_id_is_split_from_its_episode_tail() {
        assert_eq!(split_content_id("tmdb:1396:1:2"), ("tmdb:1396", ":1:2"));
        assert_eq!(split_content_id("tt0944947:1:2"), ("tt0944947", ":1:2"));
        assert_eq!(split_content_id("tmdb:603"), ("tmdb:603", ""));
        assert_eq!(tmdb_content_number("tmdb:603"), Some(603));
        assert_eq!(tmdb_content_number("tt603"), None);
    }

    /// The reported crash: a genre with spaces/`&`/`%`/non-ASCII (or a numeric tag id) must answer
    /// a page, never take the shim down. This exercises the same handler the app calls.
    #[test]
    fn a_genre_with_spaces_and_specials_answers_a_page() {
        let shim = Arc::new(Shim::new(Arc::new(GenreBackend), Config::default()));
        for genre in [
            "Sci-Fi & Fantasy",
            "100%",
            "Café",
            &tag_id("Science Fiction").to_string(),
            "Science Fiction",
        ] {
            let response = shim.handle(&get(
                "/library/sections/1/all",
                &[("genre", genre), ("catalog", "genre/movie/all")],
            ));
            assert_eq!(response.status, 200, "genre {genre:?} crashed the shim");
            let body: Value = serde_json::from_slice(&response.body).unwrap();
            assert!(
                body["MediaContainer"]["Metadata"].is_array(),
                "genre {genre:?} answered no listing"
            );
        }
        // A TMDB baseline genre and its numeric tag id both reach the one matching row.
        for genre in ["Science Fiction", &tag_id("Science Fiction").to_string()] {
            let response = shim.handle(&get(
                "/library/sections/1/all",
                &[("genre", genre), ("catalog", "genre/movie/all")],
            ));
            let body: Value = serde_json::from_slice(&response.body).unwrap();
            assert_eq!(
                body["MediaContainer"]["Metadata"][0]["title"], "Alpha",
                "{genre:?}"
            );
        }
    }

    #[test]
    fn the_genre_directory_offers_the_tmdb_baseline() {
        let shim = Arc::new(Shim::new(Arc::new(GenreBackend), Config::default()));
        let response = shim.handle(&get(
            "/library/sections/1/genre",
            &[("catalog", "genre/movie/all")],
        ));
        assert_eq!(response.status, 200);
        let body: Value = serde_json::from_slice(&response.body).unwrap();
        let names: Vec<&str> = body["MediaContainer"]["Directory"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|row| row["title"].as_str())
            .collect();
        assert!(names.contains(&"Science Fiction"), "{names:?}");
        assert!(names.contains(&"Drama"), "{names:?}");
    }

    #[test]
    fn an_addon_id_is_only_rewritten_when_it_is_a_tmdb_content_id() {
        // No TMDB key in the unit environment: the id is passed through, never dropped.
        let shim = Arc::new(Shim::new(Arc::new(GenreBackend), Config::default()));
        assert_eq!(shim.addon_id_for("movie", "tt0133093"), "tt0133093");
        assert_eq!(shim.addon_id_for("movie", "kitsu:42"), "kitsu:42");
        // With a TMDB key the same id becomes an IMDb id; the episode tail survives either way.
        let episode = shim.addon_id_for("series", "tmdb:1396:1:2");
        assert!(
            episode == "tmdb:1396:1:2" || (episode.starts_with("tt") && episode.ends_with(":1:2")),
            "{episode}"
        );
    }

    /// The failure this fix is about: a catalog whose first page is cached (Home warmed it) and
    /// whose next page hangs. The section listing must answer with the cached page inside its
    /// budget — never hold the HTTP response for the addon's 30 s — and the background fill must
    /// land the rest, move `catalog_generation`, and make a re-read complete.
    struct SlowPageBackend {
        released: Mutex<bool>,
        cv: Condvar,
        second_page_reads: std::sync::atomic::AtomicUsize,
    }

    impl SlowPageBackend {
        fn new() -> Self {
            Self {
                released: Mutex::new(false),
                cv: Condvar::new(),
                second_page_reads: std::sync::atomic::AtomicUsize::new(0),
            }
        }
        fn release(&self) {
            *self.released.lock().unwrap_or_else(|e| e.into_inner()) = true;
            self.cv.notify_all();
        }
    }

    impl Backend for SlowPageBackend {
        fn catalogs(&self) -> Vec<CatalogInfo> {
            vec![CatalogInfo {
                key: "slow/movie/all".into(),
                title: "Slow Movies".into(),
                type_: "movie".into(),
                genres: Vec::new(),
            }]
        }
        fn catalog_page(
            &self,
            key: &str,
            skip: u32,
            _genre: Option<&str>,
        ) -> Fetch<MetaPreview> {
            if key != "slow/movie/all" {
                return Fetch::with_fault(Vec::new(), 0, 1);
            }
            if skip == 0 {
                return Fetch::ok((0..12).map(|i| meta(&format!("Warm {i}"), Some("7.0"), Some("2020-01-01"), &[])).collect(), 1, 1);
            }
            self.second_page_reads
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut released = self.released.lock().unwrap_or_else(|e| e.into_inner());
            // Bounded so a shim that blocks on this page fails the timing assertion instead of
            // hanging the suite.
            let (guard, _) = self
                .cv
                .wait_timeout(released, Duration::from_secs(2))
                .unwrap_or_else(|e| e.into_inner());
            released = guard;
            if !*released {
                return Fetch::with_fault(Vec::new(), 0, 1);
            }
            drop(released);
            Fetch::ok((12..112).map(|i| meta(&format!("Late {i}"), Some("7.0"), Some("2020-01-01"), &[])).collect(), 1, 1)
        }
        fn search(&self, _query: &str) -> Vec<(CatalogInfo, Vec<MetaPreview>)> {
            Vec::new()
        }
        fn meta(&self, _type_: &str, _id: &str) -> Fetch<Meta> {
            Fetch::ok(Vec::new(), 0, 1)
        }
        fn streams(
            &self,
            _type_: &str,
            _id: &str,
            _deadline: Duration,
            _on_batch: &mut dyn FnMut(&[Stream]),
        ) -> Vec<Stream> {
            Vec::new()
        }
        fn subtitles(&self, _type_: &str, _id: &str) -> Vec<plx_stremio::model::Subtitle> {
            Vec::new()
        }
    }

    #[test]
    fn a_hanging_catalog_page_answers_from_cache_and_the_fill_lands_later() {
        let backend = Arc::new(SlowPageBackend::new());
        let cfg = Config {
            catalog_wait: Duration::from_millis(50),
            ..Config::default()
        };
        let shim = Arc::new(Shim::new(backend.clone(), cfg));
        let before = shim.catalog_generation();
        let listing = || {
            get(
                "/library/sections/1/all",
                &[("catalog", "slow/movie/all"), ("X-Plex-Container-Size", "60")],
            )
        };

        let began = Instant::now();
        let first: Value = serde_json::from_slice(&shim.handle(&listing()).body).unwrap();
        let elapsed = began.elapsed();
        assert!(
            elapsed < Duration::from_millis(500),
            "a section listing waited {elapsed:?} on the addon's own page budget"
        );
        assert_eq!(
            first["MediaContainer"]["Metadata"].as_array().unwrap().len(),
            12,
            "the cached first page must be served as-is: {first:?}"
        );

        backend.release();
        let deadline = Instant::now() + Duration::from_secs(2);
        while shim.catalog_generation() == before && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            shim.catalog_generation() > before,
            "the background fill never reported that it landed rows"
        );
        assert!(
            backend.second_page_reads.load(std::sync::atomic::Ordering::SeqCst) >= 1,
            "the fill never asked for the second page"
        );

        let second: Value = serde_json::from_slice(&shim.handle(&listing()).body).unwrap();
        assert_eq!(
            second["MediaContainer"]["Metadata"].as_array().unwrap().len(),
            60,
            "the re-read must be answered from the filled cache: {second:?}"
        );
    }

    /// A poster asked for before its metadata row has landed is a WAIT: 5xx is the poster store's
    /// retryable class, while a 404 is final and would leave the tile blank even after the row
    /// arrived.
    #[test]
    fn a_photo_for_an_unlanded_metadata_row_is_a_retryable_wait() {
        let shim = Arc::new(Shim::new(Arc::new(GenreBackend), Config::default()));
        let response = shim.handle(&get(
            "/photo/:/transcode",
            &[("url", "/library/metadata/999999/thumb")],
        ));
        assert_eq!(
            response.status, 503,
            "an unlanded row must not latch as a missing poster"
        );
    }

    /// A profile switch reseats identity before the incoming profile's addon manifests land. The
    /// outgoing profile's cached catalog rows must be gone at that boundary, not later when
    /// `addons_changed()` runs, or Home repaints a stale shelf in the fetch window. A hold keeps
    /// the emptied catalogs empty until the new addon set is applied.
    #[test]
    fn profile_switch_invalidation_drops_cached_catalogs_and_advances_generation() {
        let _watch_rows = watch_rows_serial();
        // A backend whose catalog set can change, like the account sink's `replace`.
        struct SwitchBackend {
            catalogs: Mutex<Vec<CatalogInfo>>,
        }
        impl Backend for SwitchBackend {
            fn catalogs(&self) -> Vec<CatalogInfo> {
                self.catalogs.lock().unwrap_or_else(|e| e.into_inner()).clone()
            }
            fn catalog_page(
                &self,
                _key: &str,
                _skip: u32,
                _genre: Option<&str>,
            ) -> Fetch<MetaPreview> {
                Fetch::ok(vec![meta("Fresh row", Some("8.0"), Some("2021-01-01"), &[])], 1, 1)
            }
            fn search(&self, _query: &str) -> Vec<(CatalogInfo, Vec<MetaPreview>)> {
                Vec::new()
            }
            fn meta(&self, _type_: &str, _id: &str) -> Fetch<Meta> { crate::shim_backend::Fetch::ok(Vec::new(), 0, 1) }
            fn streams(
                &self,
                _: &str,
                _: &str,
                _: Duration,
                _: &mut dyn FnMut(&[Stream]),
            ) -> Vec<Stream> {
                Vec::new()
            }
            fn subtitles(&self, _: &str, _: &str) -> Vec<plx_stremio::model::Subtitle> {
                Vec::new()
            }
        }

        let backend = Arc::new(SwitchBackend {
            catalogs: Mutex::new(vec![CatalogInfo {
                key: "old/movie/all".into(),
                title: "Old shelf".into(),
                type_: "movie".into(),
                genres: Vec::new(),
            }]),
        });
        let shim = Arc::new(Shim::new(backend.clone(), Config::default()));
        let before = shim.catalog_generation();

        // Seed every in-memory, profile-scoped cache the switch drops with a stale row.
        shim.catalog_state.windows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                ("old/movie/all".into(), None),
                Arc::new(Mutex::new(CatalogCache {
                    at: Instant::now(),
                    rows: vec![meta("Stale row", Some("7.0"), Some("2020-01-01"), &[])],
                    exhausted: true,
                    filling: false,
                    refreshing: false,
                    retry_at: None,
                    cv: Arc::new(Condvar::new()),
                })),
            );
        let stale_list = vec![CatalogInfo {
            key: "old/movie/all".into(),
            title: "Old shelf".into(),
            type_: "movie".into(),
            genres: Vec::new(),
        }];
        *shim.catalog_state.list.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((Instant::now(), stale_list.clone()));
        *shim.catalog_state.browse.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((Instant::now(), stale_list));
        shim.stream_state.streams.lock().unwrap_or_else(|e| e.into_inner()).insert(
            RatingKey(1),
            Arc::new(StreamSlot {
                started: Instant::now(),
                state: Mutex::new(SlotState::default()),
                cv: Condvar::new(),
            }),
        );
        // The outgoing profile's resume point. `set_profile` runs only in the watch sink, long
        // after this boundary, so the row is still here while the new addon set is fetched.
        let stale_rk = shim.keys.key_of(&Ident::Title {
            type_: "movie".into(),
            id: "tt0111161".into(),
        });
        shim.watch_sync.watch.progress(
            stale_rk,
            60_000,
            7_200_000,
            Some(json!({
                "ratingKey": stale_rk.to_string(), "type": "movie",
                "title": "Stale resume", "librarySectionID": 1,
            })),
        );
        // the store is process-wide; put the row back to zero on every exit so
        // the deck paging tests that count rows cannot inherit this test's resume point.
        struct ClearStaleRow(Arc<Shim>, RatingKey);
        impl Drop for ClearStaleRow {
            fn drop(&mut self) { self.0.watch_sync.watch.clear_progress(self.1); }
        }
        let _clear_stale = ClearStaleRow(Arc::clone(&shim), stale_rk);
        assert_eq!(shim.continue_hub(5, None)["Metadata"].as_array().unwrap().len(), 1);

        shim.invalidate_for_profile_switch("nuvio-profile-2");

        assert_eq!(
            shim.catalog_generation(),
            before + 1,
            "a client polling the generation must see the invalidation"
        );
        assert!(
            shim.catalog_state.windows.lock().unwrap_or_else(|e| e.into_inner()).is_empty(),
            "the outgoing profile's cached rows are still present"
        );
        assert!(
            shim.catalog_state.list.lock().unwrap_or_else(|e| e.into_inner()).is_none(),
            "the outgoing profile's catalog list is still cached"
        );
        assert!(
            shim.catalog_state.browse.lock().unwrap_or_else(|e| e.into_inner()).is_none(),
            "the outgoing profile's browse list is still cached"
        );
        assert!(
            shim.stream_state.streams.lock().unwrap_or_else(|e| e.into_inner()).is_empty(),
            "the outgoing profile's stream slots are still cached"
        );

        // The hold is up: no catalog or hub read may repopulate from the still-old backend.
        assert!(shim.switching_profiles(), "the hold must be raised before the generation moves");
        assert!(
            shim.catalog_list().is_empty() && shim.all_catalogs().is_empty(),
            "the outgoing profile's catalogs were fetched back during the switch window"
        );
        let hub: Value = serde_json::from_slice(&shim.handle(&get("/hubs/nuvio/0", &[])).body).unwrap();
        assert_eq!(
            hub["MediaContainer"]["Metadata"].as_array().unwrap().len(),
            0,
            "a hub read returned rows from the outgoing profile's backend: {hub:?}"
        );
        assert!(
            shim.catalog_range("old/movie/all", None, None, None, 0, 10, Duration::from_millis(200)).0.is_empty(),
            "a catalog read seeded rows from the old addon set"
        );

        // Continue Watching and My List are profile-scoped too. The watch sink has not called
        // `set_profile` yet, so every one of these must answer empty while the hold is up.
        let cw_hub = shim.continue_hub(5, None);
        assert_eq!(
            cw_hub["Metadata"].as_array().unwrap().len(),
            0,
            "the preview hub painted the outgoing profile's resume rows: {cw_hub:?}"
        );
        assert_eq!(cw_hub["totalSize"], 0);
        let cw_page: Value = serde_json::from_slice(&shim.continue_watching_items(0, 5, None).body).unwrap();
        assert_eq!(
            cw_page["MediaContainer"]["Metadata"].as_array().unwrap().len(),
            0,
            "the paged listing painted the outgoing profile's resume rows: {cw_page:?}"
        );
        assert_eq!(cw_page["MediaContainer"]["totalSize"], 0);
        assert!(
            shim.my_list_entries(false).expect("the hold answers My List as an empty success").is_empty(),
            "My List leaked the outgoing profile's keys"
        );
        let list_route: Value = serde_json::from_slice(
            &shim.handle(&get("/hubs/nuvio/list", &[("X-Plex-Container-Start", "0")])).body,
        ).unwrap();
        assert_eq!(
            list_route["MediaContainer"]["Metadata"].as_array().unwrap().len(),
            0,
            "the paged My List route painted outgoing keys: {list_route:?}"
        );

        // The new addon set lands: the full invalidation runs and drops the hold last.
        *backend.catalogs.lock().unwrap_or_else(|e| e.into_inner()) = vec![CatalogInfo {
            key: "new/movie/all".into(),
            title: "New shelf".into(),
            type_: "movie".into(),
            genres: Vec::new(),
        }];
        shim.addons_changed();
        assert!(!shim.switching_profiles(), "the hold must not survive the new addon set");
        assert_eq!(
            shim.all_catalogs()[0].key,
            "new/movie/all",
            "reads must use the incoming addon set again"
        );
        let rows = shim.catalog_range("new/movie/all", None, None, None, 0, 10, Duration::from_secs(2)).0;
        assert_eq!(rows.len(), 1, "catalog reads must proceed once the set has landed");

        // The hold is gone: both Continue Watching reads can return the row again.
        assert_eq!(
            shim.continue_hub(5, None)["Metadata"].as_array().unwrap().len(),
            1,
            "the resume row must be readable again once the set has landed"
        );
        let cw_after: Value = serde_json::from_slice(&shim.continue_watching_items(0, 5, None).body).unwrap();
        assert_eq!(
            cw_after["MediaContainer"]["Metadata"].as_array().unwrap().len(),
            1,
            "the paged listing must be readable again once the set has landed"
        );
        // This unit shim is signed out, so the real account read now reports 401 instead of the
        // hold's forced empty success: the My List gate is gone and real rows can flow again.
        assert!(
            !matches!(shim.my_list_entries(false), Ok(entries) if entries.is_empty()),
            "My List must reach the account again once the set has landed"
        );

        // A switch to a profile with the SAME addon set takes the unchanged-fingerprint path;
        // it must still drop the hold or Home would stay empty forever.
        shim.invalidate_for_profile_switch("nuvio-profile-2");
        assert!(shim.switching_profiles());
        shim.addons_changed();
        assert!(!shim.switching_profiles(), "an unchanged addon set must also end the hold");

        // The bounded watchdog's helper: a watchdog armed for an older switch must not release
        // the hold raised by a newer one, but one holding the current generation may.
        shim.invalidate_for_profile_switch("nuvio-profile-2");
        // The watchdog identity is the HOLD generation, not the client-visible catalog
        // generation (a fill landing between raises moves only the latter, and using it
        // here let a stale watchdog value coincide with the newer hold's generation).
        let first_gen = shim.hold_snapshot().hold_gen;
        shim.invalidate_for_profile_switch("nuvio-profile-2");
        let second_gen = shim.hold_snapshot().hold_gen;
        assert_ne!(first_gen, second_gen, "a second switch must move the generation");
        assert!(
            !shim.clear_switch_hold_if_current(first_gen),
            "an older watchdog must not fire"
        );
        assert!(shim.switching_profiles(), "the newer switch's hold must survive");
        assert!(
            shim.clear_switch_hold_if_current(second_gen),
            "a watchdog for the current generation releases the hold"
        );
        assert!(!shim.switching_profiles(), "the watchdog must actually clear the hold");
    }
}

#[cfg(test)]
// per-profile catalog reuse is durable, so these tests need an isolated redb: each test
// opens its own temp store and passes it into its shim's Config (no thread-local seam).
mod profile_switch_cache_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering as AOrdering};

    static STORE_NO: AtomicUsize = AtomicUsize::new(0);

    struct TestStore {
        dir: std::path::PathBuf,
        store: Arc<plx_nuvio_store::Store>,
    }

    impl TestStore {
        fn open() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "nuvio-switch-cache-{}-{}",
                std::process::id(),
                STORE_NO.fetch_add(1, AOrdering::SeqCst)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            let store = plx_nuvio_store::Store::open_at(&dir.join("t.redb")).unwrap();
            TestStore { dir, store }
        }

        fn cfg(&self) -> Config {
            Config { store: Some(self.store.clone()), ..Config::default() }
        }
    }

    impl Drop for TestStore {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn cat(key: &str) -> CatalogInfo {
        CatalogInfo {
            key: key.into(),
            title: key.into(),
            type_: "movie".into(),
            genres: Vec::new(),
        }
    }

    fn preview(id: &str) -> MetaPreview {
        MetaPreview { id: id.into(), type_: "movie".into(), name: id.into(), ..Default::default() }
    }

    fn get() -> Request {
        Request {
            method: "GET".into(),
            path: "/hubs".into(),
            query: HashMap::new(),
            headers: HashMap::new(),
            body: Vec::new(),
        }
    }

    /// Counts every backend read so the hold can be proven not to touch a backend that still
    /// describes the outgoing profile.
    struct CountingBackend {
        home: Mutex<Vec<CatalogInfo>>,
        browse: Mutex<Vec<CatalogInfo>>,
        decl_calls: AtomicUsize,
        page_calls: AtomicUsize,
    }

    impl CountingBackend {
        fn new(home: Vec<CatalogInfo>, browse: Vec<CatalogInfo>) -> Self {
            CountingBackend {
                home: Mutex::new(home),
                browse: Mutex::new(browse),
                decl_calls: AtomicUsize::new(0),
                page_calls: AtomicUsize::new(0),
            }
        }
    }

    impl Backend for CountingBackend {
        fn catalogs(&self) -> Vec<CatalogInfo> {
            self.decl_calls.fetch_add(1, AOrdering::SeqCst);
            self.home.lock().unwrap_or_else(|e| e.into_inner()).clone()
        }
        fn all_catalogs(&self) -> Vec<CatalogInfo> {
            self.decl_calls.fetch_add(1, AOrdering::SeqCst);
            self.browse.lock().unwrap_or_else(|e| e.into_inner()).clone()
        }
        fn catalog_page(&self, _: &str, _: u32, _: Option<&str>) -> Fetch<MetaPreview> {
            self.page_calls.fetch_add(1, AOrdering::SeqCst);
            crate::shim_backend::Fetch::ok(Vec::new(), 1, 1)
        }
        fn search(&self, _: &str) -> Vec<(CatalogInfo, Vec<MetaPreview>)> { Vec::new() }
        fn meta(&self, _: &str, _: &str) -> Fetch<Meta> { crate::shim_backend::Fetch::ok(Vec::new(), 0, 1) }
        fn streams(&self, _: &str, _: &str, _: Duration, _: &mut dyn FnMut(&[Stream])) -> Vec<Stream> {
            Vec::new()
        }
        fn subtitles(&self, _: &str, _: &str) -> Vec<plx_stremio::model::Subtitle> { Vec::new() }
    }

    /// A real addon-set change for the active profile must not wipe another profile's durable
    /// catalog pages or its recorded namespace/declarations. Both are reused on a later switch.
    #[test]
    fn another_profiles_durable_rows_survive_an_addon_change() {
        let store = TestStore::open();
        let backend = Arc::new(CountingBackend::new(vec![cat("a/movie/top")], vec![cat("a/movie/top")]));
        let shim = Arc::new(Shim::new(backend.clone(), store.cfg()));
        shim.addons_changed(); // records the active profile's first snapshot

        let other_key = crate::shim_catalog_cache::CatalogCache::key("ns-other", "b/movie/top", None);
        shim.catalog_state.durable.put(&other_key, vec![preview("tt-other")], true);
        shim.store_profile_catalogs(2, &ProfileCatalogs {
            namespace: "ns-other".into(),
            home: vec![cat("b/movie/top")],
            browse: vec![cat("b/movie/top")],
        });

        *backend.home.lock().unwrap_or_else(|e| e.into_inner()) = vec![cat("a/movie/new")];
        *backend.browse.lock().unwrap_or_else(|e| e.into_inner()) = vec![cat("a/movie/new")];
        shim.addons_changed();

        let kept = shim.catalog_state.durable.get(&other_key).expect("another profile's rows were wiped");
        assert_eq!(kept.rows[0].id, "tt-other");
        let other = shim.load_profile_catalogs(2).expect("another profile's snapshot was wiped");
        assert_eq!(other.namespace, "ns-other");
        assert_eq!(other.home[0].key, "b/movie/top");
        let active = shim.load_profile_catalogs(1).expect("the active profile was not recorded");
        assert_eq!(
            active.namespace,
            shim.catalog_state.ns.read().unwrap_or_else(|e| e.into_inner()).clone(),
            "the active profile's namespace must follow the set that just landed"
        );
    }

    /// During the hold, declarations and rows come from the target profile's cached namespace, and
    /// NOTHING is read from the backend that still describes the outgoing profile.
    #[test]
    fn the_hold_serves_the_target_profiles_cached_catalogs_without_touching_the_backend() {
        let store = TestStore::open();
        let backend = Arc::new(CountingBackend::new(
            vec![cat("out/movie/top")],
            vec![cat("out/movie/top")],
        ));
        let shim = Arc::new(Shim::new(backend.clone(), store.cfg()));
        shim.store_profile_catalogs(2, &ProfileCatalogs {
            namespace: "ns-target".into(),
            home: vec![cat("in/movie/top")],
            browse: vec![cat("in/movie/top")],
        });
        let key = crate::shim_catalog_cache::CatalogCache::key("ns-target", "in/movie/top", None);
        shim.catalog_state.durable.put(&key, vec![preview("tt-target")], true);
        let decls_before = backend.decl_calls.load(AOrdering::SeqCst);
        let pages_before = backend.page_calls.load(AOrdering::SeqCst);

        shim.invalidate_for_profile_switch("nuvio-profile-2");
        assert!(shim.switching_profiles());
        assert_eq!(shim.catalog_list()[0].key, "in/movie/top");
        assert_eq!(shim.all_catalogs()[0].key, "in/movie/top");
        let (rows, total) = shim.catalog_range("in/movie/top", None, None, None, 0, 10, Duration::from_millis(100));
        assert_eq!(rows.len(), 1, "the target profile's durable row was not served");
        assert_eq!(rows[0].id, "tt-target");
        assert_eq!(total, 1);
        assert_eq!(backend.decl_calls.load(AOrdering::SeqCst), decls_before,
            "a declaration read hit the outgoing backend");
        assert_eq!(backend.page_calls.load(AOrdering::SeqCst), pages_before,
            "a fill fetched from the outgoing backend during the hold");
        assert!(
            now_secs().saturating_sub(shim.catalog_state.durable.get(&key).unwrap().at)
                >= CATALOG_TTL.as_secs() as i64,
            "the seeded durable row must be stale so it revalidates after the hold"
        );

        shim.addons_changed();
        assert!(!shim.switching_profiles());
        assert!(shim.hold_snapshot().override_catalogs.is_none(),
            "the switch override survived the addon set landing");
    }

    /// The Live TV lineup is a catalog read too: during the hold it must answer from the
    /// incoming profile's snapshot declarations and durable rows, never the outgoing
    /// backend's — the outgoing set answering empty is what latched presence Absent on the
    /// device when a Live-TV profile was picked.
    #[test]
    fn the_hold_serves_the_incoming_profiles_live_tv_lineup_from_its_snapshot() {
        let store = TestStore::open();
        let backend = Arc::new(CountingBackend::new(
            vec![cat("out/movie/top")],
            vec![cat("out/movie/top")],
        ));
        let shim = Arc::new(Shim::new(backend.clone(), store.cfg()));
        let tv = CatalogInfo {
            key: "in/tv/top".into(),
            title: "Live".into(),
            type_: "tv".into(),
            genres: Vec::new(),
        };
        shim.store_profile_catalogs(2, &ProfileCatalogs {
            namespace: "ns-live".into(),
            home: vec![tv.clone()],
            browse: vec![tv],
        });
        let key = crate::shim_catalog_cache::CatalogCache::key("ns-live", "in/tv/top", None);
        shim.catalog_state.durable.put(&key, vec![preview("tt-live")], true);

        shim.invalidate_for_profile_switch("nuvio-profile-2");
        let req = Request {
            method: "GET".into(),
            path: "/tv.plex.providers.epg.nuvio:1/lineups/dvr/channels".into(),
            query: HashMap::new(),
            headers: HashMap::new(),
            body: Vec::new(),
        };
        let answer = shim.handle(&req);
        assert_eq!(
            answer.status, 200,
            "the incoming snapshot answers its own lineup: {}",
            String::from_utf8_lossy(&answer.body)
        );
        let body: Value = serde_json::from_slice(&answer.body).unwrap();
        let channels = body["MediaContainer"]["Channel"].as_array().unwrap();
        assert_eq!(channels.len(), 1, "the incoming profile's durable channel is served");
        assert_eq!(channels[0]["vcn"], "1");
    }

    /// The addon generation is the Live TV store's re-discovery trigger, so it must move on
    /// a real set change only — a no-op re-apply or a repeated call must not move it (the
    /// store would re-ask for nothing), and one real change moves it exactly once.
    #[test]
    fn the_addon_generation_moves_only_when_the_addon_roles_move() {
        let store = TestStore::open();
        let backend = Arc::new(CountingBackend::new(vec![cat("a/movie/top")], vec![cat("a/movie/top")]));
        let shim = Arc::new(Shim::new(backend.clone(), store.cfg()));
        assert_eq!(shim.addon_generation(), 0);
        shim.addons_changed();
        assert_eq!(shim.addon_generation(), 0, "a no-op re-apply is not a set change");
        *backend.home.lock().unwrap_or_else(|e| e.into_inner()) = vec![cat("a/movie/new")];
        shim.addons_changed();
        assert_eq!(shim.addon_generation(), 1, "a moved catalog role is a set change");
        shim.addons_changed();
        assert_eq!(shim.addon_generation(), 1, "once per actual change, not per call");
    }

    /// QR approval takes the same hold as a profile pick, with the account-resolved slot as the
    /// target. A fresh profile has no durable shelves, so `/hubs` stays in flight until the addon
    /// set lands. `addons_changed()` — the existing release — clears both the hold and the target;
    /// no new release path is introduced for sign-in.
    // pin that sign-in reuses the switch hold and its addon-sink release.
    #[test]
    fn sign_in_hold_is_raised_for_the_resolved_profile_and_cleared_by_addons_changed() {
        let store = TestStore::open();
        let backend = Arc::new(CountingBackend::new(
            vec![cat("out/movie/top")], vec![cat("out/movie/top")],
        ));
        let shim = Arc::new(Shim::new(backend.clone(), store.cfg()));
        let before = shim.catalog_generation();
        shim.catalog_state.windows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                ("out/movie/top".into(), None),
                Arc::new(Mutex::new(CatalogCache {
                    at: Instant::now(),
                    rows: vec![preview("tt-stale")],
                    exhausted: true,
                    filling: false,
                    refreshing: false,
                    retry_at: None,
                    cv: Arc::new(Condvar::new()),
                })),
            );
        *shim.catalog_state.list.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((Instant::now(), vec![cat("out/movie/top")]));
        *shim.catalog_state.browse.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((Instant::now(), vec![cat("out/movie/top")]));

        shim.begin_sign_in_hold(2);

        assert!(shim.switching_profiles(), "QR approval must raise the hold");
        assert_eq!(shim.hold_snapshot().profile, 2,
            "hold reads must target the account's resolved slot");
        assert_eq!(shim.catalog_generation(), before + 1,
            "the hold must move the generation clients poll");
        assert!(shim.catalog_state.windows.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
        assert!(shim.catalog_state.list.lock().unwrap_or_else(|e| e.into_inner()).is_none());
        assert!(shim.catalog_state.browse.lock().unwrap_or_else(|e| e.into_inner()).is_none());
        assert!(shim.hold_snapshot().override_catalogs.is_none(),
            "a fresh account has no durable shelves to paint during the hold");
        assert!(!shim.hold_has_paintable_shelves());

        shim.addons_changed(); // the account addon set landed

        assert!(!shim.switching_profiles(), "addons_changed must release the sign-in hold");
        assert_eq!(shim.hold_snapshot().profile, 0,
            "the target profile must be cleared with the hold");
        assert!(shim.hold_snapshot().override_catalogs.is_none());
    }

    /// The armed hold outlives the addon sink: `addons_changed` no longer releases it while
    /// the profile's watch pull is still owed, so the first paint carries the merged
    /// Continue Watching instead of painting durable rows and repainting when the merge
    /// lands. The pull's finish is the release; a stale pull's finish must never release a
    /// newer hold (its generation compare-exchange fails).
    #[test]
    fn an_armed_hold_waits_for_the_watch_pull_to_finish() {
        let store = TestStore::open();
        let backend = Arc::new(CountingBackend::new(
            vec![cat("out/movie/top")], vec![cat("out/movie/top")],
        ));
        let shim = Arc::new(Shim::new(backend.clone(), store.cfg()));
        shim.begin_sign_in_hold(2);
        assert!(shim.switching_profiles());
        assert!(!shim.hold_pull_pending(), "no pull armed yet");

        shim.arm_hold_pull();
        assert!(shim.hold_pull_pending());
        let gen = shim.catalog_generation();

        shim.addons_changed(); // the account addon set landed
        assert!(shim.switching_profiles(),
            "addons landed but the watch pull is still owed: the hold must stay");

        shim.finish_hold_pull(gen);
        assert!(!shim.switching_profiles(), "the pull finish must release the hold");
        assert!(!shim.hold_pull_pending());

        shim.begin_sign_in_hold(2);
        let gen2 = shim.catalog_generation();
        shim.arm_hold_pull();
        shim.finish_hold_pull(gen);
        assert!(shim.switching_profiles(), "a stale pull finish released the newer hold");
        shim.finish_hold_pull(gen2);
        assert!(!shim.switching_profiles());
    }

    /// The hold's identity is its own generation, not `catalog_gen`: a catalog fill landing
    /// mid-hold (started before the hold, publishing after it) moves only the client-visible
    /// generation. The armed pull must stay pending across it, a watchdog stamped with the
    /// post-fill catalog generation must not fire, and the pull's finish must still release
    /// the hold. With the shared generation this fill stale-armed the pull (the pending
    /// compare failed forever) and let the countdown release ride on fill traffic.
    #[test]
    fn a_catalog_fill_during_the_hold_does_not_stale_the_armed_pull() {
        let store = TestStore::open();
        let backend = Arc::new(CountingBackend::new(
            vec![cat("out/movie/top")], vec![cat("out/movie/top")],
        ));
        let shim = Arc::new(Shim::new(backend.clone(), store.cfg()));
        shim.begin_sign_in_hold(2);
        shim.arm_hold_pull();
        assert!(shim.hold_pull_pending());
        let armed = shim.hold_snapshot().pull_gen;
        let catalogs_before = shim.catalog_generation();

        // A fill that was in flight lands during the hold (its rows are empty here; only the
        // generation move matters).
        let entry = Arc::new(Mutex::new(CatalogCache {
            at: Instant::now(),
            rows: Vec::new(),
            exhausted: false,
            filling: false,
            refreshing: false,
            retry_at: None,
            cv: Arc::new(Condvar::new()),
        }));
        let k = ("out/movie/top".to_string(), None);
        shim.catalog_state.windows.lock().unwrap_or_else(|e| e.into_inner()).insert(k.clone(), Arc::clone(&entry));
        shim.fill_catalog(Arc::clone(&entry), k, None, None, 10);
        assert_eq!(shim.catalog_generation(), catalogs_before + 1, "the fill moved the client-visible generation");

        assert!(shim.switching_profiles(), "the fill must not end the hold");
        assert!(shim.hold_pull_pending(), "the fill stale-armed the watch pull");
        assert!(
            !shim.clear_switch_hold_if_current(shim.catalog_generation()),
            "a stamp from the client-visible generation must not release the hold"
        );
        assert!(shim.switching_profiles());

        shim.finish_hold_pull(armed);
        assert!(!shim.switching_profiles(), "the armed pull's finish must still release the hold");
        assert!(!shim.hold_pull_pending());
    }

    /// Cached declarations alone are not shelves: a hub with no rows is dropped, so `/hubs` must
    /// still wait rather than landing the empty state.
    #[test]
    fn declarations_without_durable_rows_are_not_paintable() {
        let store = TestStore::open();
        let shim = Arc::new(Shim::new(
            Arc::new(CountingBackend::new(Vec::new(), Vec::new())),
            store.cfg(),
        ));
        shim.store_profile_catalogs(2, &ProfileCatalogs {
            namespace: "ns-empty".into(),
            home: vec![cat("in/movie/top")],
            browse: vec![cat("in/movie/top")],
        });
        shim.invalidate_for_profile_switch("nuvio-profile-2");
        assert!(!shim.hold_has_paintable_shelves());
        let key = crate::shim_catalog_cache::CatalogCache::key("ns-empty", "in/movie/top", None);
        shim.catalog_state.durable.put(&key, vec![preview("tt-now")], true);
        assert!(shim.hold_has_paintable_shelves());
    }

    /// A `/hubs` read with nothing to paint stays in flight until the hold clears, rather than
    /// landing a successful empty answer that the app would show as "Nothing on this server yet".
    #[test]
    fn a_hubs_read_waits_for_the_hold_and_is_released_when_it_clears() {
        let store = TestStore::open();
        let shim = Arc::new(Shim::new(
            Arc::new(CountingBackend::new(Vec::new(), Vec::new())),
            store.cfg(),
        ));
        shim.invalidate_for_profile_switch("nuvio-profile-2");
        let (tx, rx) = std::sync::mpsc::channel();
        let reader = Arc::clone(&shim);
        std::thread::spawn(move || {
            let started = Instant::now();
            let response = reader.handle(&get());
            let _ = tx.send((response, started.elapsed()));
        });
        std::thread::sleep(Duration::from_millis(150));
        assert!(
            rx.recv_timeout(Duration::from_millis(50)).is_err(),
            "the hub read answered before the hold cleared"
        );
        shim.addons_changed(); // the addon set landed: one helper releases the hold and wakes the reader
        let (response, elapsed) = rx
            .recv_timeout(Duration::from_secs(3))
            .expect("the hub read was not released when the hold cleared");
        assert!(elapsed < Duration::from_secs(3));
        let hubs: Value = serde_json::from_slice(&response.body).unwrap();
        let shelves = hubs["MediaContainer"]["Hub"].as_array().unwrap();
        assert!(
            shelves.iter().all(|h| h["hubIdentifier"].as_str() == Some("home.continue")),
            "a catalog shelf was painted during the hold: {shelves:?}"
        );
    }

    /// The same wait is bounded: a refused switch or a failed manifest fetch must still let Home
    /// answer, and the timeout does not release the switch hold itself.
    #[test]
    fn a_hubs_read_gives_up_at_the_bounded_switch_deadline() {
        let store = TestStore::open();
        let shim = Arc::new(Shim::new(
            Arc::new(CountingBackend::new(Vec::new(), Vec::new())),
            store.cfg(),
        ));
        shim.invalidate_for_profile_switch("nuvio-profile-2");
        let (tx, rx) = std::sync::mpsc::channel();
        let reader = Arc::clone(&shim);
        std::thread::spawn(move || {
            let started = Instant::now();
            let response = reader.handle(&get());
            let _ = tx.send((response, started.elapsed()));
        });
        let (response, elapsed) = rx
            .recv_timeout(HUBS_SWITCH_WAIT + Duration::from_secs(4))
            .expect("the hub read never answered at its bound");
        assert!(
            elapsed >= HUBS_SWITCH_WAIT.saturating_sub(Duration::from_millis(500)),
            "the hub read answered early: {elapsed:?}"
        );
        assert!(shim.switching_profiles(), "the hub deadline must not end the switch hold");
        let hubs: Value = serde_json::from_slice(&response.body).unwrap();
        let shelves = hubs["MediaContainer"]["Hub"].as_array().unwrap();
        assert!(
            shelves.iter().all(|h| h["hubIdentifier"].as_str() == Some("home.continue")),
            "a catalog shelf was painted at the bound: {shelves:?}"
        );
    }
}

#[cfg(test)]
// the switch hold now paints the incoming profile's durable watch and My List
// rows. These tests seed those rows under the target profile's redb keys and prove no other
// profile's rows and no backend fetch are involved.
mod switch_durable_rows_tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn request(path: &str, start: usize) -> Request {
        let mut query = HashMap::new();
        query.insert("X-Plex-Container-Start".to_string(), start.to_string());
        Request {
            method: "GET".into(),
            path: path.into(),
            query,
            headers: HashMap::new(),
            body: Vec::new(),
        }
    }

    /// Counts every backend read so a hold that fetched rows from the still-live (outgoing)
    /// backend is caught, not just one that returned the wrong rows.
    struct CountingBackend {
        pages: AtomicUsize,
        decls: AtomicUsize,
    }

    impl Backend for CountingBackend {
        fn catalogs(&self) -> Vec<CatalogInfo> {
            self.decls.fetch_add(1, Ordering::SeqCst);
            Vec::new()
        }
        fn catalog_page(&self, _: &str, _: u32, _: Option<&str>) -> Fetch<MetaPreview> {
            self.pages.fetch_add(1, Ordering::SeqCst);
            crate::shim_backend::Fetch::ok(Vec::new(), 1, 1)
        }
        fn search(&self, _: &str) -> Vec<(CatalogInfo, Vec<MetaPreview>)> { Vec::new() }
        fn meta(&self, _: &str, _: &str) -> Fetch<Meta> { crate::shim_backend::Fetch::ok(Vec::new(), 0, 1) }
        fn streams(&self, _: &str, _: &str, _: Duration, _: &mut dyn FnMut(&[Stream])) -> Vec<Stream> {
            Vec::new()
        }
        fn subtitles(&self, _: &str, _: &str) -> Vec<plx_stremio::model::Subtitle> { Vec::new() }
    }

    fn backend() -> Arc<CountingBackend> {
        Arc::new(CountingBackend {
            pages: AtomicUsize::new(0),
            decls: AtomicUsize::new(0),
        })
    }

    /// `in_progress_for(2)` reads profile 2's durable resume row and leaves the active profile's
    /// state completely untouched — the two must never mix at a switch boundary.
    #[test]
    fn in_progress_for_reads_another_profiles_rows_without_switching_the_active_one() {
        let _watch_rows = watch_rows_serial();
        let store = temp_test_store();
        let _ = store.remove(plx_nuvio_store::Table::Watch, "state:2");
        seed_watch_rows(&store, 2, "77", 120_000, "Profile 2 resume");
        let w = WatchState::open_with_store(Some(store.clone()), None);
        let before = (w.get(RatingKey(77)).offset_ms, w.in_progress().len());

        let rows = w.in_progress_for(2);
        assert_eq!(rows.len(), 1, "profile 2's durable row was not read");
        assert_eq!(rows[0].0, RatingKey(77));
        assert_eq!(rows[0].1.offset_ms, 120_000);
        assert_eq!(rows[0].2["title"], "Profile 2 resume");
        assert_eq!(
            (w.get(RatingKey(77)).offset_ms, w.in_progress().len()),
            before,
            "in_progress_for must not change the active profile's state"
        );
        assert!(w.in_progress_for(3).is_empty(), "a missing profile is an empty answer, not an error");
        let _ = store.remove(plx_nuvio_store::Table::Watch, "state:2");
    }

    /// During a switch, both Continue Watching reads serve the target profile's durable rows and
    /// fetch nothing from the backend that still describes the outgoing profile.
    #[test]
    fn the_hold_serves_the_target_profiles_resume_rows_without_a_backend_fetch() {
        let _watch_rows = watch_rows_serial();
        let store = temp_test_store();
        let _ = store.remove(plx_nuvio_store::Table::Watch, "state:2");
        seed_watch_rows(&store, 2, "77", 120_000, "Profile 2 resume");
        let backend = backend();
        let shim = Arc::new(Shim::new(backend.clone(), Config { store: Some(store.clone()), ..Config::default() }));
        shim.invalidate_for_profile_switch("nuvio-profile-2");
        assert!(shim.switching_profiles());
        let pages_before = backend.pages.load(Ordering::SeqCst);
        let decls_before = backend.decls.load(Ordering::SeqCst);

        let rows = shim.continue_rows(None);
        assert_eq!(rows.len(), 1, "the target profile's durable resume row was not served");
        assert_eq!(rows[0]["title"], "Profile 2 resume");
        assert_eq!(rows[0]["viewOffset"], 120_000);
        let cw: Value = serde_json::from_slice(&shim.continue_watching_items(0, 5, None).body).unwrap();
        assert_eq!(cw["MediaContainer"]["Metadata"].as_array().unwrap().len(), 1);
        assert_eq!(cw["MediaContainer"]["totalSize"], 1);
        assert_eq!(backend.pages.load(Ordering::SeqCst), pages_before, "a resume read fetched a page");
        assert_eq!(
            backend.decls.load(Ordering::SeqCst), decls_before,
            "a resume read fetched catalog declarations"
        );
        let _ = store.remove(plx_nuvio_store::Table::Watch, "state:2");
    }

    /// During a switch, My List serves ONLY the target profile's durable rows, is empty when none
    /// are stored, and marks the row stale so the normal read revalidates after the hold.
    #[test]
    fn the_hold_serves_only_the_target_profiles_durable_my_list() {
        let _watch_rows = watch_rows_serial();
        let store = temp_test_store();
        let key2 = crate::shim_account::durable_library_key("2");
        let key1 = crate::shim_account::durable_library_key("1");
        let _ = store.remove(plx_nuvio_store::Table::InstallPrefs, &key2);
        let _ = store.remove(plx_nuvio_store::Table::InstallPrefs, &key1);
        let shim = Arc::new(Shim::new(backend(), Config { store: Some(store.clone()), ..Config::default() }));
        shim.invalidate_for_profile_switch("nuvio-profile-2");

        // Nothing durable for profile 2: the hold answers empty so the network pull can happen.
        assert!(shim.my_list_entries(false).unwrap().is_empty());
        let empty: Value = serde_json::from_slice(
            &shim.handle(&request("/hubs/nuvio/list", 0)).body,
        ).unwrap();
        assert_eq!(empty["MediaContainer"]["Metadata"].as_array().unwrap().len(), 0);

        // Seed only profile 2's list. Profile 1's row must never leak into the switch answer.
        let other = MetaPreview {
            id: "tt-other".into(), type_: "movie".into(), name: "Other profile".into(),
            ..Default::default()
        };
        crate::shim_account::store_durable_library(Some(store.as_ref()), "1", &[other]);
        let matrix = MetaPreview {
            id: "tt0133093".into(),
            type_: "movie".into(),
            name: "The Matrix".into(),
            poster: Some("https://poster/matrix.jpg".into()),
            release_info: Some("1999".into()),
            imdb_rating: Some("8.7".into()),
            ..Default::default()
        };
        crate::shim_account::store_durable_library(Some(store.as_ref()), "2", &[matrix]);

        let entries = shim.my_list_entries(false).unwrap();
        assert_eq!(entries.len(), 1, "only the target profile's row may be served");
        assert_eq!(entries[0].title, "The Matrix");
        assert_eq!(entries[0].year, Some(1999));
        assert_eq!(entries[0].thumb, "https://poster/matrix.jpg");
        let page: Value = serde_json::from_slice(
            &shim.handle(&request("/hubs/nuvio/list", 0)).body,
        ).unwrap();
        let rows = page["MediaContainer"]["Metadata"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["title"], "The Matrix");
        assert_eq!(page["MediaContainer"]["totalSize"], 1);

        // Serving marks the durable row stale so the read after the hold revalidates.
        let bytes = store.get(plx_nuvio_store::Table::InstallPrefs, &key2).unwrap();
        let durable: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(
            durable["at"].as_i64().unwrap() < now_secs() - 60,
            "the served durable My List row must be stale"
        );
        let _ = store.remove(plx_nuvio_store::Table::InstallPrefs, &key2);
        let _ = store.remove(plx_nuvio_store::Table::InstallPrefs, &key1);
    }
}

#[cfg(test)]
mod my_list_removal_tests {
    use super::*;

    /// A removal is keyed by the account's own `(type, id)` and must not depend on the add-on
    /// metadata cache, which is in memory with a six-hour TTL. An add still needs that metadata.
    #[test]
    fn a_remove_needs_no_cached_metadata_but_an_add_does() {
        let removal =
            Shim::write_meta(None, "movie", "tt0133093", false).expect("a removal has its key");
        assert_eq!(
            (removal.id.as_str(), removal.type_.as_str()),
            ("tt0133093", "movie")
        );
        assert!(
            Shim::write_meta(None, "movie", "tt0133093", true).is_none(),
            "an add still needs metadata"
        );
        let cached = Arc::new(Meta {
            id: "tt1".into(),
            type_: "movie".into(),
            name: "Matrix".into(),
            ..Default::default()
        });
        assert_eq!(
            Shim::write_meta(Some(cached), "movie", "tt1", false)
                .expect("cached")
                .name,
            "Matrix"
        );
    }
}

#[cfg(test)]
mod continue_watching_paging_tests {
    use super::*;

    fn request(path: &str, query: &[(&str, &str)]) -> Request {
        Request {
            method: "GET".into(),
            path: path.into(),
            query: query
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
            headers: HashMap::new(),
            body: Vec::new(),
        }
    }

    fn json_of(response: Response) -> Value {
        assert_eq!(response.status, 200, "the deck's listing must not refuse");
        serde_json::from_slice(&response.body).unwrap()
    }

    /// Five in-progress rows, most recent first by insertion order (same second is fine: the
    /// assertion below compares sets, not order).
    /// The store is process-wide: leave no resume row behind for the next test that counts them.
    struct ClearSeeded(Arc<Shim>, Vec<RatingKey>);
    impl Drop for ClearSeeded {
        fn drop(&mut self) {
            for rk in &self.1 {
                self.0.watch_sync.watch.scrobble(*rk, false);
            }
        }
    }

    fn seeded(shim: &Arc<Shim>) -> Vec<RatingKey> {
        (0..5)
            .map(|i| {
                let rk = shim.keys.key_of(&Ident::Title {
                    type_: "movie".into(),
                    id: format!("tt90{i}"),
                });
                shim.watch_sync.watch.progress(
                    rk,
                    60_000,
                    7_200_000,
                    Some(json!({
                        "ratingKey": rk.to_string(),
                        "type": "movie",
                        "title": format!("Film {i}"),
                        "librarySectionID": 1,
                    })),
                );
                rk
            })
            .collect()
    }

    /// `data/src/stores/deck.rs` reads each server's listing a window at a time and rejects a page
    /// whose echoed `offset` is not the start it asked for. The shim answered only the hub preview,
    /// so every paged read fell through to the unhandled route and the deck never read past it.
    #[test]
    fn the_deck_listing_pages_contiguously_and_states_its_total() {
        let _watch_rows = watch_rows_serial();
        let shim = Arc::new(Shim::new(
            Arc::new(crate::shim_fake::FakeBackend),
            Config::default(),
        ));
        let mut want = seeded(&shim);
        let _clean = ClearSeeded(Arc::clone(&shim), want.clone());

        let first = json_of(shim.handle(&request(
            "/hubs/continueWatching/items",
            &[
                ("X-Plex-Container-Start", "0"),
                ("X-Plex-Container-Size", "2"),
            ],
        )));
        assert_eq!(first["MediaContainer"]["offset"], 0);
        assert_eq!(first["MediaContainer"]["totalSize"], 5);
        assert_eq!(first["MediaContainer"]["size"], 2);

        let second = json_of(shim.handle(&request(
            "/hubs/continueWatching/items",
            &[
                ("X-Plex-Container-Start", "2"),
                ("X-Plex-Container-Size", "2"),
            ],
        )));
        assert_eq!(
            second["MediaContainer"]["offset"], 2,
            "the deck re-anchors on this echo"
        );
        assert_eq!(second["MediaContainer"]["totalSize"], 5);

        let last = json_of(shim.handle(&request(
            "/hubs/continueWatching/items",
            &[
                ("X-Plex-Container-Start", "4"),
                ("X-Plex-Container-Size", "2"),
            ],
        )));
        assert_eq!(
            last["MediaContainer"]["size"], 1,
            "the last page is what is left"
        );

        let mut seen: Vec<RatingKey> = [first, second, last]
            .iter()
            .flat_map(|p| p["MediaContainer"]["Metadata"].as_array().unwrap().iter())
            .map(|row| row["ratingKey"].as_str().unwrap().parse().unwrap())
            .collect();
        seen.sort();
        want.sort();
        assert_eq!(seen, want, "one page each, no gap and no repeat");
    }

    /// The preview is the head of the same listing, so it must say how long the whole thing is:
    /// `data`'s `project_deck` uses `more`/`totalSize` to decide whether the deck has more to read.
    #[test]
    fn the_preview_hub_states_the_whole_listing_and_its_more_flag() {
        let _watch_rows = watch_rows_serial();
        let shim = Arc::new(Shim::new(
            Arc::new(crate::shim_fake::FakeBackend),
            Config::default(),
        ));
        let rows = seeded(&shim);
        let _clean = ClearSeeded(Arc::clone(&shim), rows);
        let body = json_of(shim.handle(&request("/hubs/continueWatching", &[("count", "2")])));
        let hub = &body["MediaContainer"]["Hub"][0];
        assert_eq!(hub["size"], 2);
        assert_eq!(hub["totalSize"], 5);
        assert_eq!(hub["more"], true);
    }

    fn assert_stamped(path: &str, rk: RatingKey, kind: &str) {
        let prefix = format!("/library/metadata/{rk}/{kind}/");
        let stamp = path
            .strip_prefix(&prefix)
            .unwrap_or_else(|| panic!("{path} is not a stamped {kind} path for {rk}"));
        assert!(
            !stamp.is_empty() && stamp.bytes().all(|b| b.is_ascii_digit()),
            "stamp {stamp:?} of {path} is not numeric"
        );
    }

    /// The app bakes a deck card's composite only from a server-relative `art` and a
    /// stamped clearLogo in `Image[]`; a resume row carrying the absolute CDN shapes
    /// every other row carries could never take that rung and drew its title in type.
    #[test]
    fn a_movie_resume_row_carries_the_decks_stamped_art_and_logo() {
        let _watch_rows = watch_rows_serial();
        let shim = Arc::new(Shim::new(
            Arc::new(crate::shim_fake::FakeBackend),
            Config::default(),
        ));
        let rk = shim.keys.key_of(&Ident::Title {
            type_: "movie".into(),
            id: "tt1254207".into(),
        });
        shim.watch_sync.watch.progress(
            rk,
            60_000,
            7_200_000,
            Some(json!({
                "ratingKey": rk.to_string(), "type": "movie", "title": "Big Buck Bunny",
                "librarySectionID": 1,
                "art": "https://images.metahub.space/background/medium/tt1254207/img",
                "clearLogo": "https://images.metahub.space/logo/medium/tt1254207/img",
            })),
        );
        let _clean = ClearSeeded(Arc::clone(&shim), vec![rk]);

        let rows = shim.continue_rows(None);
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        let art = row["art"].as_str().expect("the row's art");
        assert_stamped(art, rk, "art");
        let images = row["Image"].as_array().expect("the deck art Image[]");
        let background = images
            .iter()
            .find(|i| i["type"] == "background")
            .expect("a background image entry");
        assert_eq!(
            background["url"], art,
            "the Image background names the row's art"
        );
        let clear = images
            .iter()
            .find(|i| i["type"] == "clearLogo")
            .expect("a clearLogo image entry");
        assert_stamped(
            clear["url"].as_str().expect("the clearLogo url"),
            rk,
            "clearLogo",
        );
    }

    /// **The deck card and the item's own detail row name ONE picture.** The detail page paints the
    /// row it was opened from first and the item's row when the read lands; if the two name the
    /// picture differently (a stamped path vs the addon's absolute URL) the backdrop and clear logo
    /// re-key on landing — the owner's blink — and a stale snapshot's art shows a different picture
    /// than the read. Both surfaces now stamp the item's CURRENT art/logo, so the identities match.
    #[test]
    fn a_resume_card_and_its_detail_row_name_the_same_art_and_logo() {
        let _watch_rows = watch_rows_serial();
        let shim = Arc::new(Shim::new(
            Arc::new(crate::shim_fake::FakeBackend),
            Config::default(),
        ));
        let series = "tt1254207";
        let rk = shim.keys.key_of(&Ident::Title {
            type_: "movie".into(),
            id: series.into(),
        });
        let art = "https://images.metahub.space/background/medium/tt1254207/img";
        let logo = "https://images.metahub.space/logo/medium/tt1254207/img";
        shim.metas.insert(
            "movie",
            series,
            Arc::new(Meta {
                id: series.into(),
                type_: "movie".into(),
                name: "Big Buck Bunny".into(),
                background: Some(art.into()),
                logo: Some(logo.into()),
                ..Default::default()
            }),
        );
        // A snapshot taken before the meta last moved: its URLs are stale, so only the CURRENT
        // meta can make the two surfaces agree.
        shim.watch_sync.watch.progress(
            rk,
            60_000,
            7_200_000,
            Some(json!({
                "ratingKey": rk.to_string(), "type": "movie", "title": "Big Buck Bunny",
                "librarySectionID": 1,
                "art": "https://old-cdn.example/stale-backdrop.jpg",
                "clearLogo": "https://old-cdn.example/stale-logo.png",
            })),
        );
        let _clean = ClearSeeded(Arc::clone(&shim), vec![rk]);

        let cw = shim.continue_rows(None);
        assert_eq!(cw.len(), 1);
        let mut detail = shim.row(rk).expect("the item's own row");
        shim.speak_pms_art(&mut detail, rk);
        assert_eq!(
            cw[0]["art"], detail["art"],
            "the card and the detail row must name one background"
        );
        assert_eq!(
            cw[0]["clearLogo"], detail["clearLogo"],
            "…and one clear logo"
        );
        let want = format!("/library/metadata/{rk}/art/{}", fnv1a(art));
        assert_eq!(
            cw[0]["art"].as_str(),
            Some(want.as_str()),
            "stamped from the current meta URL, not the stale snapshot"
        );

        // A hub row goes through the same stamp: Home's dwell probe and the detail page must ask
        // for ONE key, or the backdrop is fetched and uploaded twice for one picture.
        let mut hub = json!({"Hub": [{"Metadata": [shim.row(rk).expect("the item's own row")]}]});
        shim.stamp_pms_rows(&mut hub);
        assert_eq!(
            hub["Hub"][0]["Metadata"][0]["art"], detail["art"],
            "a Home hub row and the item's row name one background"
        );
        assert_eq!(
            hub["Hub"][0]["Metadata"][0]["clearLogo"], detail["clearLogo"],
            "…and one clear logo"
        );
        let once = hub.clone();
        shim.stamp_pms_rows(&mut hub);
        assert_eq!(hub, once, "stamping a response twice changes nothing");
    }

    /// **A facts fill must not re-key a resume card's art.** Cinemeta (the first meta provider)
    /// answers with a runtime and MetaHub art but no certificate; the rated provider (Nuvio
    /// Catalog) answers the same title with a certificate and TMDB art. The fill used to insert
    /// the rated meta wholesale, so a fill landing after the card's first paint flipped the
    /// card's stamped backdrop MetaHub → TMDB (the stamp prefers the current cached meta over
    /// the snapshot). Now the first meta keeps its art and provider and merely borrows the
    /// certificate: the stamped `art` is byte-identical before and after the real fill, and the
    /// detail row names that same stamp while carrying the lent rating. The fill runs through
    /// `shim_facts::Worker::fill_one` against this shim's own `metas` — the test lives here
    /// because `continue_rows`/`row`/`metas` are this module's privates, and widening only
    /// `Worker` (crate-visible) is a far smaller seam than widening all of those.
    #[test]
    fn the_facts_fill_does_not_rekey_a_resume_cards_art() {
        struct ArtPinBackend {
            first: Meta,
            rated: Meta,
        }
        impl Backend for ArtPinBackend {
            fn catalogs(&self) -> Vec<CatalogInfo> { Vec::new() }
            fn catalog_page(&self, _: &str, _: u32, _: Option<&str>) -> Fetch<MetaPreview> {
                crate::shim_backend::Fetch::ok(Vec::new(), 1, 1)
            }
            fn search(&self, _: &str) -> Vec<(CatalogInfo, Vec<MetaPreview>)> { Vec::new() }
            fn meta(&self, _: &str, _: &str) -> Fetch<Meta> { crate::shim_backend::Fetch::ok(vec![self.first.clone()], 1, 1) }
            fn meta_and_rated(&self, _: &str, _: &str) -> (Option<Meta>, Option<Meta>) {
                (Some(self.first.clone()), Some(self.rated.clone()))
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
            fn subtitles(&self, _: &str, _: &str) -> Vec<plx_stremio::model::Subtitle> { Vec::new() }
        }

        let _watch_rows = watch_rows_serial();
        let id = "tt1254207";
        let art = "https://images.metahub.space/background/medium/tt1254207/img";
        let logo = "https://images.metahub.space/logo/medium/tt1254207/img";
        let first = Meta {
            id: id.into(),
            type_: "movie".into(),
            name: "Big Buck Bunny".into(),
            runtime: Some("10 min".into()),
            background: Some(art.into()),
            logo: Some(logo.into()),
            provider: Some(plx_stremio::addons::CINEMETA_URL.into()),
            ..Default::default()
        };
        let rated = Meta {
            id: id.into(),
            type_: "movie".into(),
            name: "Big Buck Bunny".into(),
            runtime: Some("9 min".into()),
            certification: Some("R".into()),
            background: Some("https://image.tmdb.org/t/p/original/rated-backdrop.jpg".into()),
            logo: Some("https://image.tmdb.org/t/p/original/rated-logo.png".into()),
            provider: Some(plx_stremio::addons::NUVIO_CATALOG_URL.into()),
            ..Default::default()
        };
        let backend: Arc<dyn Backend> = Arc::new(ArtPinBackend { first: first.clone(), rated });
        let shim = Arc::new(Shim::new(Arc::clone(&backend), Config::default()));
        let rk = shim.keys.key_of(&Ident::Title {
            type_: "movie".into(),
            id: id.into(),
        });
        // The first meta is already cached, exactly as `Shim::meta` caches the first answer.
        shim.metas.insert("movie", id, Arc::new(first));
        shim.watch_sync.watch.progress(
            rk,
            60_000,
            7_200_000,
            Some(json!({
                "ratingKey": rk.to_string(), "type": "movie", "title": "Big Buck Bunny",
                "librarySectionID": 1,
                "art": art,
                "clearLogo": logo,
            })),
        );
        let _clean = ClearSeeded(Arc::clone(&shim), vec![rk]);

        let before = shim.continue_rows(None);
        assert_eq!(before.len(), 1);
        let art_before = before[0]["art"].clone();
        let want_art = format!("/library/metadata/{rk}/art/{}", fnv1a(art));
        assert_eq!(
            art_before.as_str(),
            Some(want_art.as_str()),
            "before the fill the card stamps the first provider's MetaHub art"
        );

        assert!(
            crate::shim_facts::Worker::fill_one(backend.as_ref(), &shim.metas, "movie", id),
            "the real facts fill lands the rating"
        );

        let after = shim.continue_rows(None);
        assert_eq!(after.len(), 1);
        assert_eq!(after[0]["art"], art_before, "the stamped art is byte-identical after the fill");
        assert_eq!(after[0]["clearLogo"], before[0]["clearLogo"], "…and so is the stamped clear logo");

        let mut detail = shim.row(rk).expect("the item's own row");
        shim.speak_pms_art(&mut detail, rk);
        assert_eq!(detail["art"], art_before, "the detail row names the same stamp as the card");
        assert_eq!(detail["contentRating"], "R", "the lent certificate reaches the detail row");
    }

    /// An episode's deck art is its SHOW's, stamped under the show's key — including    /// for a snapshot stored before episode rows carried the show's logo, whose logo
    /// is read from the meta cache the snapshot was built from, never fetched.
    #[test]
    fn an_episode_resume_row_carries_its_shows_stamped_art_and_logo() {
        let _watch_rows = watch_rows_serial();
        let shim = Arc::new(Shim::new(
            Arc::new(crate::shim_fake::FakeBackend),
            Config::default(),
        ));
        let series = "tt0640658";
        let show_rk = shim.keys.key_of(&Ident::Title {
            type_: "series".into(),
            id: series.into(),
        });
        let ep_rk = shim.episode_key(series, "tt0640658:1:4");
        shim.metas.insert(
            "series",
            series,
            Arc::new(Meta {
                id: series.into(),
                type_: "series".into(),
                name: "Show".into(),
                background: Some("https://images.metahub.space/background/medium/show/img".into()),
                logo: Some("https://images.metahub.space/logo/medium/show/img".into()),
                ..Default::default()
            }),
        );
        shim.watch_sync.watch.progress(
            ep_rk,
            60_000,
            3_000_000,
            Some(json!({
                "ratingKey": ep_rk.to_string(), "type": "episode", "title": "S1 E4",
                "grandparentRatingKey": show_rk.to_string(), "grandparentTitle": "Show",
                "librarySectionID": 2,
                "art": "https://images.metahub.space/background/medium/show/img",
            })),
        );
        let _clean = ClearSeeded(Arc::clone(&shim), vec![ep_rk]);

        let rows = shim.continue_rows(None);
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_stamped(row["art"].as_str().expect("the row's art"), show_rk, "art");
        let images = row["Image"].as_array().expect("the deck art Image[]");
        let clear = images
            .iter()
            .find(|i| i["type"] == "clearLogo")
            .expect("a clearLogo image entry");
        assert_stamped(
            clear["url"].as_str().expect("the clearLogo url"),
            show_rk,
            "clearLogo",
        );
    }

    /// A section's Continue Watching hub carries the per-section identity a real PMS
    /// gives it (`tv.inprogress.{id}`, the section items key), not the whole-server
    /// `home.continue` — the client recognises a section's deck by that id/key alone,
    /// and with the whole-server spelling the Recommended page drew the shelf as an
    /// ordinary episode row: no deck art walk, plain backdrop and live text. Its
    /// listing key pages the same section-filtered rows.
    #[test]
    fn a_section_continue_hub_carries_the_per_section_identity_and_listing() {
        let _watch_rows = watch_rows_serial();
        let shim = Arc::new(Shim::new(
            Arc::new(crate::shim_fake::FakeBackend),
            Config::default(),
        ));
        let series = "tt0640658";
        let ep_rk = shim.episode_key(series, "tt0640658:1:4");
        let movie_rk = shim.keys.key_of(&Ident::Title {
            type_: "movie".into(),
            id: "tt0371746".into(),
        });
        shim.watch_sync.watch.progress(
            ep_rk,
            600_000,
            3_000_000,
            Some(json!({
                "ratingKey": ep_rk.to_string(), "type": "episode", "title": "S1 E4",
                "grandparentGuid": format!("nuvio://show/{series}"), "librarySectionID": 2,
            })),
        );
        shim.watch_sync.watch.progress(
            movie_rk,
            600_000,
            7_200_000,
            Some(json!({
                "ratingKey": movie_rk.to_string(), "type": "movie", "title": "Iron Man",
                "librarySectionID": 1,
            })),
        );
        let _clean = ClearSeeded(Arc::clone(&shim), vec![ep_rk, movie_rk]);

        let body = json_of(shim.handle(&request("/hubs/sections/2", &[("count", "12")])));
        let hub = &body["MediaContainer"]["Hub"][0];
        assert_eq!(hub["hubIdentifier"], "tv.inprogress.2");
        assert_eq!(hub["key"], "/hubs/sections/2/continueWatching/items");
        let rows = hub["Metadata"].as_array().expect("the section deck's rows");
        assert_eq!(rows.len(), 1, "only the show section's row: {hub:?}");
        assert_eq!(rows[0]["ratingKey"], ep_rk.to_string());

        let page = json_of(shim.handle(&request(
            "/hubs/sections/2/continueWatching/items",
            &[("X-Plex-Container-Start", "0"), ("X-Plex-Container-Size", "12")],
        )));
        assert_eq!(page["MediaContainer"]["offset"], 0);
        let rows = page["MediaContainer"]["Metadata"].as_array().expect("the listing's rows");
        assert_eq!(rows.len(), 1, "the listing names the hub's own rows: {page:?}");
        assert_eq!(rows[0]["ratingKey"], ep_rk.to_string());

        let body = json_of(shim.handle(&request("/hubs/sections/1", &[("count", "12")])));
        assert_eq!(body["MediaContainer"]["Hub"][0]["hubIdentifier"], "movie.inprogress.1");
        assert_eq!(
            body["MediaContainer"]["Hub"][0]["key"],
            "/hubs/sections/1/continueWatching/items"
        );
        assert_eq!(shim.continue_hub(5, None)["hubIdentifier"], "home.continue");
    }

    /// A real PMS hub lists one episode per show, and the client's cross-server grouping is a no-op
    /// with the shim's one server. Two half-watched episodes of one series must therefore collapse
    /// to one card on Home, keeping the most recently viewed one; a movie never groups.
    #[test]
    fn one_show_keeps_only_its_newest_episode() {
        let _watch_rows = watch_rows_serial();
        let shim = Arc::new(Shim::new(
            Arc::new(crate::shim_fake::FakeBackend),
            Config::default(),
        ));
        let series = "tt0640658";
        let older = shim.episode_key(series, "tt0640658:1:3");
        let newer = shim.episode_key(series, "tt0640658:1:4");
        let movie = shim.keys.key_of(&Ident::Title {
            type_: "movie".into(),
            id: "tt0371746".into(),
        });
        let stamp = now_secs();
        shim.watch_sync.watch.merge_remote(older, 900_000, 3_000_000, stamp, Some(json!({
            "ratingKey": older.to_string(), "type": "episode", "title": "S1 E3",
            "grandparentGuid": format!("nuvio://show/{series}"), "librarySectionID": 2,
        })));
        shim.watch_sync.watch.merge_remote(newer, 600_000, 3_000_000, stamp + 10, Some(json!({
            "ratingKey": newer.to_string(), "type": "episode", "title": "S1 E4",
            "grandparentGuid": format!("nuvio://show/{series}"), "librarySectionID": 2,
        })));
        shim.watch_sync.watch.merge_remote(movie, 1_200_000, 7_200_000, stamp + 20, Some(json!({
            "ratingKey": movie.to_string(), "type": "movie", "title": "Iron Man",
            "librarySectionID": 1,
        })));
        let _clean = ClearSeeded(Arc::clone(&shim), vec![older, newer, movie]);

        let rows = shim.continue_rows(None);
        assert_eq!(rows.len(), 2, "one card per show plus the movie");
        assert_eq!(rows[0]["ratingKey"], movie.to_string(), "most recently viewed first");
        assert_eq!(rows[1]["ratingKey"], newer.to_string(), "the show keeps its newest episode");
        assert_eq!(rows[1]["grandparentGuid"], format!("nuvio://show/{series}"));
        assert_eq!(rows[1]["viewOffset"], 600_000);

        let hub = shim.continue_hub(5, None);
        assert_eq!(hub["totalSize"], 2, "the preview and the paged listing agree");
    }
}

/// The count the app polls to learn that content arrived after its first Home read. Each of
/// these is a path that changes what `/hubs` should answer; a steady-state boot must not move it.
#[cfg(test)]
mod content_generation_tests {
    use super::*;

    fn shim() -> Arc<Shim> {
        Arc::new(Shim::new(
            Arc::new(crate::shim_fake::FakeBackend),
            Config::default(),
        ))
    }

    /// The real backend, so the test exercises the same `replace` -> `addons_changed` sequence the
    /// account sink runs at boot and Settings runs at run time.
    fn addon_shim() -> (Arc<Shim>, Arc<crate::shim_backend::AddonBackend>) {
        let backend = Arc::new(crate::shim_backend::AddonBackend::new(
            plx_stremio::addons::AddonSet::defaults(),
        ));
        let shim = Arc::new(Shim::new(backend.clone(), Config::default()));
        (shim, backend)
    }

    #[test]
    fn replacing_the_addon_set_asks_home_to_read_again() {
        let (shim, backend) = addon_shim();
        let before = shim.content_generation();
        let mut set = (*backend.snapshot()).clone();
        // Cinemeta owns Home catalogs, so this is an observable addon-set change.
        set.addons[0].disabled = true;
        backend.replace(set);
        shim.addons_changed();
        assert_eq!(shim.content_generation(), before + 1);
    }

    /// at boot the account sink re-applies the persisted set before the first
    /// request. That is not an addon change — clearing there threw away the rows `MetaCache` had
    /// just loaded from the durable store (DETAIL-LATENCY Stage 2A).
    #[test]
    fn a_reapplied_addon_set_does_not_clear_the_caches() {
        let (shim, backend) = addon_shim();
        let before = shim.content_generation();
        shim.metas.insert("movie", "tt0200400", Arc::new(plx_stremio::model::Meta {
            id: "tt0200400".into(), type_: "movie".into(), name: "Kept".into(), ..Default::default()
        }));
        assert!(shim.metas.get("movie", "tt0200400").is_some());

        // The first call after boot, and a second one with the same set, are both no-ops.
        backend.replace((*backend.snapshot()).clone());
        shim.addons_changed();
        shim.addons_changed();
        assert_eq!(shim.content_generation(), before);
        assert!(shim.metas.get("movie", "tt0200400").is_some(), "a boot re-apply must keep the warm-started row");

        // A genuine change clears, and only once: the new set becomes the baseline.
        let mut set = (*backend.snapshot()).clone();
        set.addons[0].disabled = true;
        backend.replace(set);
        shim.addons_changed();
        assert_eq!(shim.content_generation(), before + 1);
        assert!(shim.metas.get("movie", "tt0200400").is_none(), "a real change must drop the cache");
        shim.addons_changed();
        assert_eq!(shim.content_generation(), before + 1);
    }

    #[test]
    fn a_pull_that_merged_nothing_does_not_ask_home_to_read_again() {
        let shim = shim();
        let before = shim.content_generation();
        shim.account_watch_merged(0);
        assert_eq!(shim.content_generation(), before);
    }

    #[test]
    fn a_pull_that_merged_a_resume_point_asks_home_to_read_again() {
        let shim = shim();
        let before = shim.content_generation();
        shim.account_watch_merged(2);
        assert_eq!(shim.content_generation(), before + 1);
    }

    /// `/hubs` omits catalogs that miss its 4 s budget. A finished warm has those rows cached, so
    /// the client that saw the partial answer must be told to ask again.
    #[test]
    fn a_finished_warm_asks_home_to_read_again() {
        let shim = shim();
        let before = shim.content_generation();
        shim.warm();
        let deadline = Instant::now() + Duration::from_secs(5);
        while shim.content_generation() == before && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            shim.content_generation() > before,
            "a finished warm must be announced"
        );
    }
}

#[cfg(test)]
mod image_sizing_tests {
    use super::{canonical_episode_thumb, photo_candidates, sized_image_url};

    /// The card box is 250×375 (`widgets::POSTER_RES`). MetaHub's `small` is 300×450 (540 KB
    /// decoded); its `medium` is 500×750 (1.5 MB), which crosses `tex::RESIDENCY_BYTES` and makes
    /// every poster a solo upload. Asking for medium here measured fps 44–54 during a fast Home
    /// scroll, with `budget …/solo:residency` on the television (2026-11-02).
    #[test]
    fn a_card_sized_metahub_poster_asks_for_the_small_ladder() {
        let base = "https://images.metahub.space/poster/medium/tt0111161/img";
        let at = |w| sized_image_url(base, w);
        assert_eq!(
            at(250),
            "https://images.metahub.space/poster/small/tt0111161/img"
        );
        assert_eq!(
            at(300),
            "https://images.metahub.space/poster/small/tt0111161/img"
        );
        assert_eq!(
            at(375),
            "https://images.metahub.space/poster/medium/tt0111161/img"
        );
        assert_eq!(
            at(500),
            "https://images.metahub.space/poster/medium/tt0111161/img"
        );
        assert_eq!(
            at(700),
            "https://images.metahub.space/poster/large/tt0111161/img"
        );
    }

    /// TMDB's ladder is unchanged: a 250-wide card box is still served `w342`, not the `w500` that
    /// would cross the same 1 MiB threshold.
    #[test]
    fn tmdb_posters_keep_their_ladder() {
        let url = "https://image.tmdb.org/t/p/w500/abc.jpg";
        assert_eq!(
            sized_image_url(url, 250),
            "https://image.tmdb.org/t/p/w342/abc.jpg"
        );
        assert_eq!(
            sized_image_url(url, 500),
            "https://image.tmdb.org/t/p/w500/abc.jpg"
        );
        assert_eq!(
            sized_image_url(url, 780),
            "https://image.tmdb.org/t/p/w780/abc.jpg"
        );
    }

    /// **A 1920×1080 box gets a 1920×1080 picture, not the 3840×2160 original.** The hero and the
    /// detail backdrop ask for 1920×1080, and TMDB's CDN serves exactly that at `w1920` while its
    /// published `backdrop_sizes` stop at `w1280`. Before this rung existed the request fell
    /// through to `original` — 4× the pixels to decode and (measured on `movie/603`) 823 KB
    /// against 310 KB — for a picture the poster worker then downscaled into the same 1920 box.
    #[test]
    fn a_1920_box_gets_the_1920_rung_not_the_original() {
        let url = "https://image.tmdb.org/t/p/w1280/abc.jpg";
        assert_eq!(
            sized_image_url(url, 1920),
            "https://image.tmdb.org/t/p/w1920/abc.jpg",
            "the panel's own box is a rung TMDB serves"
        );
        assert_eq!(
            sized_image_url(url, 1280),
            "https://image.tmdb.org/t/p/w1280/abc.jpg",
            "the Home hero's box is unchanged"
        );
        assert_eq!(
            sized_image_url(url, 1921),
            "https://image.tmdb.org/t/p/original/abc.jpg",
            "above the panel's width the original is the only larger picture"
        );
        assert_eq!(
            sized_image_url(url, 720),
            "https://image.tmdb.org/t/p/w780/abc.jpg"
        );
    }

    /// The `w1920` rung is real but UNPUBLISHED by TMDB, so the source URL stays in the candidate
    /// list as the last resort: a tier that vanishes costs one full-size download, never a blank
    /// tile. The list is deduplicated, so an un-rewritten request is fetched once.
    #[test]
    fn an_unpublished_size_tier_falls_back_to_the_source() {
        let source = "https://image.tmdb.org/t/p/w1280/abc.jpg";
        assert_eq!(
            photo_candidates(
                "https://image.tmdb.org/t/p/w1920/abc.jpg".into(),
                source,
                Some("https://image.tmdb.org/t/p/w780/fb.jpg".into()),
                1920
            ),
            vec![
                "https://image.tmdb.org/t/p/w1920/abc.jpg".to_string(),
                source.to_string(),
                "https://image.tmdb.org/t/p/w1920/fb.jpg".to_string(),
            ]
        );
        assert_eq!(
            photo_candidates(
                "https://example.invalid/a.png".into(),
                "https://example.invalid/a.png",
                None,
                0
            ),
            vec!["https://example.invalid/a.png".to_string()],
            "a source that was not re-written is named once"
        );
    }

    /// Cinemeta episode stills arrive at w780; each ask gets the size its box
    /// needs — a backdrop-width ask (1280 and up) gets the original (a
    /// 1920x1080 still for the 1920x1080 backdrop box), rather than a native
    /// w1280 encode (1280x720) stretched 1.5x soft over the panel.
    #[test]
    fn an_episode_still_asks_for_the_size_the_box_needs() {
        let url = "https://episodes.metahub.space/tt2357547/1/6/w1280.jpg";
        assert_eq!(
            sized_image_url(url, 420),
            "https://episodes.metahub.space/tt2357547/1/6/w500.jpg"
        );
        assert_eq!(
            sized_image_url(url, 780),
            "https://episodes.metahub.space/tt2357547/1/6/w780.jpg"
        );
        assert_eq!(
            sized_image_url(url, 0),
            "https://episodes.metahub.space/tt2357547/1/6/w780.jpg"
        );
        assert_eq!(
            sized_image_url(url, 1280),
            "https://episodes.metahub.space/tt2357547/1/6/original.jpg",
            "a backdrop-width ask gets the original"
        );
        assert_eq!(
            sized_image_url(url, 1920),
            "https://episodes.metahub.space/tt2357547/1/6/original.jpg"
        );
        assert_eq!(
            canonical_episode_thumb("https://episodes.metahub.space/tt2357547/1/6/w780.jpg"),
            url,
            "rows carry the canonical segment"
        );
        assert_eq!(
            canonical_episode_thumb("https://example.invalid/still.jpg"),
            "https://example.invalid/still.jpg"
        );
    }
}

/// `shutdown_workers` (the `Handle::shutdown` tail) waits — bounded — for a
/// guarded worker to finish instead of abandoning it holding an `Arc<Shim>`.
#[cfg(test)]
mod worker_shutdown_tests {
    use super::*;

    #[test]
    fn shutdown_workers_waits_for_a_live_worker_to_finish() {
        let shim = Shim::new(Arc::new(crate::shim_fake::FakeBackend), Config::default());
        let guard = shim.worker_guard();
        let done = Arc::new(AtomicBool::new(false));
        let done_in_thread = Arc::clone(&done);
        let thread = std::thread::spawn(move || {
            let _guard = guard;
            std::thread::sleep(Duration::from_millis(120));
            done_in_thread.store(true, Ordering::SeqCst);
        });
        let started = Instant::now();
        shim.shutdown_workers();
        assert!(done.load(Ordering::SeqCst), "shutdown returned before the worker finished");
        assert!(started.elapsed() < Duration::from_secs(5), "the drain is bounded");
        thread.join().unwrap();
    }
}

/// The bounded session maps of the constants block: each cap holds at its
/// constant, the oldest-sequence entry is the one evicted, and a hit refreshes
/// an entry so the item in active use is never the one evicted.
#[cfg(test)]
mod session_map_cap_tests {
    use super::*;

    fn shim() -> Arc<Shim> {
        Arc::new(Shim::new(Arc::new(crate::shim_fake::FakeBackend), Config::default()))
    }

    #[test]
    fn tmdb_fallbacks_evict_oldest_first_and_a_hit_refreshes() {
        let shim = shim();
        for i in 0..TMDB_FALLBACK_MAX as i64 {
            shim.insert_tmdb_fallback(
                RatingKey(i),
                TmdbMovie { id: i as u64, title: format!("Film {i}"), ..Default::default() },
            );
        }
        assert_eq!(
            shim.tmdb_state.tmdb_fallbacks.lock().unwrap_or_else(|e| e.into_inner()).len(),
            TMDB_FALLBACK_MAX
        );
        shim.insert_tmdb_fallback(
            RatingKey(TMDB_FALLBACK_MAX as i64),
            TmdbMovie { id: TMDB_FALLBACK_MAX as u64, title: "Newest".into(), ..Default::default() },
        );
        assert_eq!(
            shim.tmdb_state.tmdb_fallbacks.lock().unwrap_or_else(|e| e.into_inner()).len(),
            TMDB_FALLBACK_MAX,
            "the map holds at its cap"
        );
        assert!(shim.tmdb_fallback_movie(RatingKey(0)).is_none(), "the oldest fallback is evicted");
        assert_eq!(shim.tmdb_fallback_movie(RatingKey(1)).map(|m| m.id), Some(1));
        assert_eq!(
            shim.tmdb_fallback_movie(RatingKey(TMDB_FALLBACK_MAX as i64)).map(|m| m.id),
            Some(TMDB_FALLBACK_MAX as u64),
            "the newest fallback is kept"
        );
        // The hit on 1 above refreshed it: the next insert evicts 2, not 1.
        shim.insert_tmdb_fallback(
            RatingKey(TMDB_FALLBACK_MAX as i64 + 1),
            TmdbMovie { id: (TMDB_FALLBACK_MAX + 1) as u64, title: "Later".into(), ..Default::default() },
        );
        assert!(shim.tmdb_fallback_movie(RatingKey(1)).is_some(), "a refreshed entry survives");
        assert!(shim.tmdb_fallback_movie(RatingKey(2)).is_none(), "the next-oldest is evicted instead");
    }

    #[test]
    fn sub_urls_evict_oldest_first_and_a_hit_refreshes() {
        let shim = shim();
        for i in 0..SUB_URL_MAX as i64 {
            shim.insert_sub_url(i, format!("https://subs.example/{i}.srt"));
        }
        shim.insert_sub_url(SUB_URL_MAX as i64, "https://subs.example/new.srt".into());
        assert_eq!(
            shim.stream_state.sub_urls.lock().unwrap_or_else(|e| e.into_inner()).len(),
            SUB_URL_MAX,
            "the map holds at its cap"
        );
        assert!(shim.sub_url(0).is_none(), "the oldest subtitle URL is evicted");
        assert_eq!(shim.sub_url(1).as_deref(), Some("https://subs.example/1.srt"));
        assert_eq!(
            shim.sub_url(SUB_URL_MAX as i64).as_deref(),
            Some("https://subs.example/new.srt"),
            "the newest subtitle URL is kept"
        );
        // The hit on 1 above refreshed it: the next insert evicts 2, not 1.
        shim.insert_sub_url(SUB_URL_MAX as i64 + 1, "https://subs.example/later.srt".into());
        assert!(shim.sub_url(1).is_some(), "a refreshed entry survives");
        assert!(shim.sub_url(2).is_none(), "the next-oldest is evicted instead");
    }

    #[test]
    fn resolved_urls_evict_oldest_first_and_a_hit_refreshes() {
        let shim = shim();
        for i in 0..RESOLVED_URL_MAX as i64 {
            shim.insert_resolved((RatingKey(i), format!("marker-{i}")), format!("https://engine.example/{i}"));
        }
        shim.insert_resolved(
            (RatingKey(RESOLVED_URL_MAX as i64), format!("marker-{RESOLVED_URL_MAX}")),
            "https://engine.example/new".into(),
        );
        assert_eq!(
            shim.stream_state.resolved.lock().unwrap_or_else(|e| e.into_inner()).len(),
            RESOLVED_URL_MAX,
            "the map holds at its cap"
        );
        assert!(shim.cached_open_url(RatingKey(0), "marker-0").is_none(), "the oldest resolve is evicted");
        assert_eq!(shim.cached_open_url(RatingKey(1), "marker-1").as_deref(), Some("https://engine.example/1"));
        assert_eq!(
            shim.cached_open_url(RatingKey(RESOLVED_URL_MAX as i64), &format!("marker-{RESOLVED_URL_MAX}"))
                .as_deref(),
            Some("https://engine.example/new"),
            "the newest resolve is kept"
        );
        // The hit on 1 above refreshed it: the next insert evicts 2, not 1.
        shim.insert_resolved(
            (RatingKey(RESOLVED_URL_MAX as i64 + 1), format!("marker-{}", RESOLVED_URL_MAX + 1)),
            "https://engine.example/later".into(),
        );
        assert!(shim.cached_open_url(RatingKey(1), "marker-1").is_some(), "a refreshed entry survives");
        assert!(shim.cached_open_url(RatingKey(2), "marker-2").is_none(), "the next-oldest is evicted instead");
    }
}

#[cfg(test)]
mod resolved_url_cache_tests {
    use super::{engine_url_is_current, shim_media};

    /// Switching sources and then switching back returned the first source's cached engine URL
    /// after `sbengine::remember` had deleted its torrent: the engine answered `/stream/<id>` with
    /// 404 for the rest of the session and the player retried it forever (`ff: http_open FAILED
    /// status=404`, `playback retry: resolving item again`). A cached engine URL is only usable
    /// while its marker names the torrent the engine is serving now.
    #[test]
    fn a_cached_engine_url_is_only_reused_for_the_active_torrent() {
        let hash = "0123456789abcdef0123456789abcdef01234567";
        let marker = format!("{}{hash}", shim_media::TORRENT_SCHEME);
        assert!(engine_url_is_current(&marker, Some(hash)));
        assert!(engine_url_is_current(&marker, Some(&hash.to_uppercase())));
        assert!(
            !engine_url_is_current(&marker, Some("ffffffffffffffffffffffffffffffffffffffff")),
            "a released torrent's URL is dead, not reusable"
        );
        assert!(!engine_url_is_current(&marker, None));
        // Nothing that is not a marker has an engine stream behind it.
        assert!(engine_url_is_current("https://example.invalid/a.mkv", None));
    }
}
#[cfg(test)]
mod trailer_tests {
    use super::*;
    use crate::shim_backend::Backend;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TrailerMetaBackend {
        calls: AtomicUsize,
        trailer: String,
    }

    impl Backend for TrailerMetaBackend {
        fn catalogs(&self) -> Vec<CatalogInfo> {
            Vec::new()
        }
        fn catalog_page(
            &self,
            _key: &str,
            _skip: u32,
            _genre: Option<&str>,
        ) -> Fetch<MetaPreview> {
            crate::shim_backend::Fetch::ok(Vec::new(), 1, 1)
        }
        fn search(&self, _query: &str) -> Vec<(CatalogInfo, Vec<MetaPreview>)> {
            Vec::new()
        }
        fn meta(&self, type_: &str, id: &str) -> Fetch<Meta> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Fetch::ok(vec![Meta {
                id: id.into(),
                type_: type_.into(),
                name: "Trailer Host".into(),
                trailer_streams: vec![json!(format!(
                    "https://www.youtube.com/watch?v={}",
                    self.trailer
                ))],
                ..Default::default()
            }], 1, 1)
        }
        fn streams(
            &self,
            _type_: &str,
            _id: &str,
            _deadline: Duration,
            _on_batch: &mut dyn FnMut(&[Stream]),
        ) -> Vec<Stream> {
            Vec::new()
        }
        fn subtitles(&self, _type_: &str, _id: &str) -> Vec<plx_stremio::model::Subtitle> {
            Vec::new()
        }
    }

    struct FixedResolver {
        resolved: Option<crate::shim_trailer::TrailerResolved>,
    }

    impl crate::shim_trailer::TrailerResolver for FixedResolver {
        fn resolve(&self, _youtube_id: &str) -> Option<crate::shim_trailer::TrailerResolved> {
            self.resolved.clone()
        }
    }

    fn muxed_resolved() -> crate::shim_trailer::TrailerResolved {
        crate::shim_trailer::TrailerResolved {
            url: "https://cdn.example/muxed.mp4?sig=x".into(),
            itag: 18,
            height: 360,
            is_dash: false,
            dash: None,
            dash_alternates: Vec::new(),
            muxed_url: Some("https://cdn.example/muxed.mp4?sig=x".into()),
            muxed_itag: 18,
            muxed_height: 360,
        }
    }

    fn dash_resolved() -> crate::shim_trailer::TrailerResolved {
        crate::shim_trailer::TrailerResolved {
            url: "https://cdn.example/video?sig=a&exp=1".into(),
            itag: 137,
            height: 1080,
            is_dash: true,
            dash: Some(crate::shim_trailer::DashInfo {
                video_url: "https://cdn.example/video?sig=a&exp=1".into(),
                audio_url: "https://cdn.example/audio?sig=c&exp=1".into(),
                video_itag: 137,
                audio_itag: 140,
                width: 1920,
                height: 1080,
                fps: 24,
                hdr: false,
                video_mime: "video/mp4; codecs=\"avc1.640028\"".into(),
                audio_mime: "audio/mp4; codecs=\"mp4a.40.2\"".into(),
                video_bitrate: 5_000_000,
                audio_bitrate: 128_000,
                video_init: (0, 999),
                video_index: (1000, 2000),
                audio_init: (2001, 2999),
                audio_index: (3000, 4000),
                duration_ms: 145_000,
            }),
            dash_alternates: Vec::new(),
            muxed_url: Some("https://cdn.example/muxed.mp4?sig=x".into()),
            muxed_itag: 18,
            muxed_height: 360,
        }
    }

    /// A 2160p trailer pair. YouTube ships 4K only as VP9/AV1, and the VP9
    /// DASH track is WebM — `ff_probe::MediaProbe::container()` names that
    /// family `mkv`, because the format string is `matroska,webm`.
    fn dash_4k_resolved() -> crate::shim_trailer::TrailerResolved {
        crate::shim_trailer::TrailerResolved {
            url: "https://cdn.example/video4k?sig=a&exp=1".into(),
            itag: 313,
            height: 2160,
            is_dash: true,
            dash: Some(crate::shim_trailer::DashInfo {
                video_url: "https://cdn.example/video4k?sig=a&exp=1".into(),
                audio_url: "https://cdn.example/audio?sig=c&exp=1".into(),
                video_itag: 313,
                audio_itag: 140,
                width: 3840,
                height: 2160,
                fps: 30,
                hdr: false,
                video_mime: "video/webm; codecs=\"vp9\"".into(),
                audio_mime: "audio/mp4; codecs=\"mp4a.40.2\"".into(),
                video_bitrate: 20_000_000,
                audio_bitrate: 128_000,
                video_init: (0, 999),
                video_index: (1000, 2000),
                audio_init: (2001, 2999),
                audio_index: (3000, 4000),
                duration_ms: 145_000,
            }),
            dash_alternates: Vec::new(),
            muxed_url: Some("https://cdn.example/muxed.mp4?sig=x".into()),
            muxed_itag: 18,
            muxed_height: 360,
        }
    }

    /// The ranked pairs the refreshed child returns on an AV1 set: AV1 4K
    /// first, then the VP9 4K alternate, then the h264 1080 alternate the
    /// publish walk falls to when both 4K pairs refuse.
    fn dash_4k_av1_then_vp9_resolved() -> crate::shim_trailer::TrailerResolved {
        let mut resolved = dash_4k_resolved();
        let vp9 = resolved.dash.clone().expect("vp9 4k dash fixture");
        let h264 = dash_resolved().dash.expect("h264 dash fixture");
        let av1 = crate::shim_trailer::DashInfo {
            video_url: "https://cdn.example/video4k-av1?sig=a&exp=1".into(),
            video_itag: 401,
            video_mime: "video/mp4; codecs=\"av01.0.13M.08\"".into(),
            video_bitrate: 14_800_000,
            ..vp9.clone()
        };
        resolved.url = av1.video_url.clone();
        resolved.itag = 401;
        resolved.dash = Some(av1);
        resolved.dash_alternates = vec![vp9, h264];
        resolved
    }

    fn ok_probe(container: &str, vcodec: &str) -> crate::shim_probe::ProbeInfo {
        crate::shim_probe::ProbeInfo {
            container: container.into(),
            duration_ms: 145_000,
            size: 1_000_000,
            video_decodable: true,
            video: Some(crate::shim_probe::Video {
                codec: vcodec.into(),
                width: 1920,
                height: 1080,
                fps: 24.0,
                bit_depth: 8,
                profile: 0,
                color_trc: 0,
                color_primaries: 0,
                color_space: 0,
                dovi: None,
            }),
            audio: vec![crate::shim_probe::Audio {
                codec: "aac".into(),
                profile: 0,
                channels: 2,
                sample_rate: 0,
                language: "en".into(),
                title: String::new(),
                default: true,
                decodable: true,
            }],
            subtitles: Vec::new(),
            chapters: Vec::new(),
        }
    }

    fn parent_with_trailer() -> (Arc<Shim>, RatingKey) {
        let backend = Arc::new(TrailerMetaBackend {
            calls: AtomicUsize::new(0),
            trailer: "dQw4w9WgXcQ".into(),
        });
        let shim = Arc::new(Shim::new(backend, Config::default()));
        let parent = shim.keys.key_of(&Ident::Title {
            type_: "movie".into(),
            id: "tt9990001".into(),
        });
        shim.metas.insert(
            "movie",
            "tt9990001",
            Arc::new(Meta {
                id: "tt9990001".into(),
                type_: "movie".into(),
                name: "Trailer Host".into(),
                trailer_streams: vec![json!("https://www.youtube.com/watch?v=dQw4w9WgXcQ")],
                ..Default::default()
            }),
        );
        (shim, parent)
    }

    /// The same shim with `ids` as the title's trailer list, in order.
    fn parent_with_trailers(ids: &[&str]) -> (Arc<Shim>, RatingKey) {
        let backend = Arc::new(TrailerMetaBackend {
            calls: AtomicUsize::new(0),
            trailer: ids.first().copied().unwrap_or("dQw4w9WgXcQ").into(),
        });
        let shim = Arc::new(Shim::new(backend, Config::default()));
        let parent = shim.keys.key_of(&Ident::Title {
            type_: "movie".into(),
            id: "tt9990001".into(),
        });
        let trailer_streams = ids
            .iter()
            .map(|id| json!(format!("https://www.youtube.com/watch?v={id}")))
            .collect();
        shim.metas.insert(
            "movie",
            "tt9990001",
            Arc::new(Meta {
                id: "tt9990001".into(),
                type_: "movie".into(),
                name: "Trailer Host".into(),
                trailer_streams,
                ..Default::default()
            }),
        );
        (shim, parent)
    }

    /// One candidate's rendition, keyed by its id (the URL carries the id so
    /// a test prober can answer per candidate).
    fn resolved_at(id: &str, height: i64) -> crate::shim_trailer::TrailerResolved {
        let width = if height >= 2000 { 3840 } else { 1920 };
        resolved_dims(id, width, height)
    }

    /// The same, with the raster stated: a widescreen trailer is 3840x1600.
    fn resolved_dims(id: &str, width: i64, height: i64) -> crate::shim_trailer::TrailerResolved {
        let (itag, mime) = if width >= 3800 || height >= 2000 {
            (313, "video/webm; codecs=\"vp9\"")
        } else {
            (137, "video/mp4; codecs=\"avc1.640028\"")
        };
        let dash = crate::shim_trailer::DashInfo {
            video_url: format!("https://cdn.example/{id}/video?sig=a&exp=1"),
            audio_url: format!("https://cdn.example/{id}/audio?sig=c&exp=1"),
            video_itag: itag,
            audio_itag: 140,
            width,
            height,
            fps: 24,
            hdr: false,
            video_mime: mime.into(),
            audio_mime: "audio/mp4; codecs=\"mp4a.40.2\"".into(),
            video_bitrate: 5_000_000,
            audio_bitrate: 128_000,
            video_init: (0, 999),
            video_index: (1000, 2000),
            audio_init: (2001, 2999),
            audio_index: (3000, 4000),
            duration_ms: 145_000,
        };
        crate::shim_trailer::TrailerResolved {
            url: dash.video_url.clone(),
            itag,
            height,
            is_dash: true,
            dash: Some(dash),
            dash_alternates: Vec::new(),
            muxed_url: Some(format!("https://cdn.example/{id}/muxed.mp4?sig=x")),
            muxed_itag: 18,
            muxed_height: 360,
        }
    }

    /// Per-id rendition heights, with the device ceiling the scan stops at.
    struct MapResolver {
        heights: HashMap<String, i64>,
        ceiling: i64,
        calls: Arc<AtomicUsize>,
    }

    impl crate::shim_trailer::TrailerResolver for MapResolver {
        fn resolve(&self, youtube_id: &str) -> Option<crate::shim_trailer::TrailerResolved> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let height = *self.heights.get(youtube_id)?;
            Some(resolved_at(youtube_id, height))
        }
        fn max_height(&self) -> i64 {
            self.ceiling
        }
    }

    /// Per-id rasters, for the widescreen case (3840x1600).
    struct DimsResolver {
        dims: HashMap<String, (i64, i64)>,
        calls: Arc<AtomicUsize>,
    }

    impl crate::shim_trailer::TrailerResolver for DimsResolver {
        fn resolve(&self, youtube_id: &str) -> Option<crate::shim_trailer::TrailerResolved> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let (width, height) = *self.dims.get(youtube_id)?;
            Some(resolved_dims(youtube_id, width, height))
        }
        fn max_height(&self) -> i64 {
            2160
        }
    }

    /// Per-id HDR flags at a fixed 1080p raster, for the equal-height HDR
    /// tiebreak pin below.
    struct HdrResolver {
        hdr: HashMap<String, bool>,
        calls: Arc<AtomicUsize>,
    }

    impl crate::shim_trailer::TrailerResolver for HdrResolver {
        fn resolve(&self, youtube_id: &str) -> Option<crate::shim_trailer::TrailerResolved> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let mut resolved = resolved_at(youtube_id, 1080);
            if let Some(dash) = resolved.dash.as_mut() {
                dash.hdr = self.hdr.get(youtube_id).copied().unwrap_or(false);
            }
            Some(resolved)
        }
        fn max_height(&self) -> i64 {
            2160
        }
    }

    /// A 3840x1600 trailer is 4K even though its height is below 2000: it must
    /// rank above 1080p and settle the scan at the device ceiling on its own.
    #[test]
    fn a_widescreen_4k_raster_reaches_the_ceiling_by_width() {
        let (shim, parent) = parent_with_trailers(&["AAAAAAAAAAA", "BBBBBBBBBBB"]);
        let mut shim = Arc::try_unwrap(shim).ok().expect("single owner");
        let calls = Arc::new(AtomicUsize::new(0));
        shim.trailers.resolver = Box::new(DimsResolver {
            dims: HashMap::from([
                ("AAAAAAAAAAA".to_string(), (1920, 1080)),
                ("BBBBBBBBBBB".to_string(), (3840, 1600)),
            ]),
            calls: calls.clone(),
        });
        shim.probes
            .set_prober(Arc::new(|_url: &str, _deadline|{ Ok(ok_probe("mp4", "h264"))}));
        let shim = Arc::new(shim);
        let row = shim.trailer_row(parent).expect("a row");
        assert_eq!(row["Media"][0]["width"], 3840);
        assert_eq!(row["Media"][0]["height"], 1600);
        assert_eq!(row["Media"][0]["videoResolution"], "4k");
        // The widescreen 4K is the SECOND candidate, so the scan spends two
        // spawns (1080p first), then stops — no third candidate exists.
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // With the same raster listed FIRST, the width alone settles the scan:
        // no second spawn for a 1080p candidate the device would never prefer.
        let (shim, parent) = parent_with_trailers(&["BBBBBBBBBBB", "AAAAAAAAAAA"]);
        let mut shim = Arc::try_unwrap(shim).ok().expect("single owner");
        let calls = Arc::new(AtomicUsize::new(0));
        shim.trailers.resolver = Box::new(DimsResolver {
            dims: HashMap::from([
                ("AAAAAAAAAAA".to_string(), (1920, 1080)),
                ("BBBBBBBBBBB".to_string(), (3840, 1600)),
            ]),
            calls: calls.clone(),
        });
        shim.probes
            .set_prober(Arc::new(|_url: &str, _deadline|{ Ok(ok_probe("mp4", "h264"))}));
        let shim = Arc::new(shim);
        let row = shim.trailer_row(parent).expect("a row");
        assert_eq!(row["Media"][0]["videoResolution"], "4k");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    /// The scan is a budget, not a full ranking: with no 4K anywhere it stops
    /// at [`TRAILER_QUALITY_SCAN`] candidates and publishes the first one
    /// rather than resolving the whole shelf.
    #[test]
    fn the_scan_budget_caps_how_many_candidates_autoplay_waits_for() {
        let (shim, parent) =
            parent_with_trailers(&["AAAAAAAAAAA", "BBBBBBBBBBB", "CCCCCCCCCCC"]);
        let mut shim = Arc::try_unwrap(shim).ok().expect("single owner");
        let calls = Arc::new(AtomicUsize::new(0));
        shim.trailers.resolver = Box::new(MapResolver {
            heights: HashMap::from([
                ("AAAAAAAAAAA".to_string(), 1080),
                ("BBBBBBBBBBB".to_string(), 1080),
                ("CCCCCCCCCCC".to_string(), 1080),
            ]),
            ceiling: 2160,
            calls: calls.clone(),
        });
        shim.probes
            .set_prober(Arc::new(|_url: &str, _deadline|{ Ok(ok_probe("mp4", "h264"))}));
        let shim = Arc::new(shim);
        let row = shim.trailer_row(parent).expect("a row");
        assert_eq!(row["Media"][0]["height"], 1080);
        assert_eq!(calls.load(Ordering::SeqCst), TRAILER_QUALITY_SCAN);
    }

    /// The scan budget counts RESOLVED candidates: head ids whose decipher
    /// refuses (absent from the resolver map — bot-walled, age-gated, deleted)
    /// do not eat the two slots, so a working trailer third in line still
    /// publishes instead of stranding the title with no row at all.
    #[test]
    fn dead_head_candidates_do_not_strand_the_autoplay_tile() {
        let (shim, parent) = parent_with_trailers(&[
            "AAAAAAAAAAA", "BBBBBBBBBBB", "CCCCCCCCCCC", "DDDDDDDDDDD",
        ]);
        let mut shim = Arc::try_unwrap(shim).ok().expect("single owner");
        let calls = Arc::new(AtomicUsize::new(0));
        shim.trailers.resolver = Box::new(MapResolver {
            // AAAA/BBBB decipher-refuse; CCCC resolves 1080; DDDD resolves 2160
            // and wins the rank sort once the scan settles after two resolves.
            heights: HashMap::from([
                ("CCCCCCCCCCC".to_string(), 1080),
                ("DDDDDDDDDDD".to_string(), 2160),
            ]),
            ceiling: 2160,
            calls: calls.clone(),
        });
        shim.probes
            .set_prober(Arc::new(|_url: &str, _deadline|{ Ok(ok_probe("mp4", "h264"))}));
        let shim = Arc::new(shim);
        let row = shim.trailer_row(parent).expect("a row past the dead head ids");
        assert_eq!(row["Media"][0]["height"], 2160);
        assert_eq!(calls.load(Ordering::SeqCst), 4,
            "two dead attempts, then resolves keep walking until the scan settles");
    }

    /// The autoplay tile is the title's BEST trailer, not its first: TMDB
    /// routinely lists a 1080p cut before the 4K rendition, and the old
    /// first-resolved walk pinned autoplay to the 1080p one.
    #[test]
    fn the_autoplay_tile_picks_the_tallest_resolved_trailer() {
        let (shim, parent) =
            parent_with_trailers(&["AAAAAAAAAAA", "BBBBBBBBBBB", "CCCCCCCCCCC"]);
        let mut shim = Arc::try_unwrap(shim).ok().expect("single owner");
        let calls = Arc::new(AtomicUsize::new(0));
        shim.trailers.resolver = Box::new(MapResolver {
            heights: HashMap::from([
                ("AAAAAAAAAAA".to_string(), 1080),
                ("BBBBBBBBBBB".to_string(), 2160),
                ("CCCCCCCCCCC".to_string(), 720),
            ]),
            ceiling: 2160,
            calls: calls.clone(),
        });
        shim.probes.set_prober(Arc::new(|url: &str, _deadline| {
            if url.contains("BBBBBBBBBBB") {
                Ok(ok_probe("mkv", "vp9"))
            } else {
                Ok(ok_probe("mp4", "h264"))
            }
        }));
        let shim = Arc::new(shim);
        let row = shim.trailer_row(parent).expect("the best trailer");
        assert!(
            row["thumb"].as_str().unwrap().contains("BBBBBBBBBBB"),
            "the row names the 4K candidate that actually plays"
        );
        let media = row["Media"].as_array().unwrap();
        assert_eq!(media[0]["height"], 2160);
        assert_eq!(media[0]["videoResolution"], "4k");
        assert_eq!(media[0]["videoCodec"], "vp9");
        // 1080p first, then the 2160p candidate: the scan settles at the
        // device ceiling and never pays a third spawn for the 720p one.
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    /// At equal rung and height, the HDR candidate beats the SDR one — but
    /// only when both were resolved anyway: both candidates here are 1080p
    /// on a 2160p set, so the scan pays both resolves and the tiebreak is
    /// free. (The ceiling early-break is untouched: a 2160p SDR first
    /// candidate still settles the scan without asking for a second.)
    #[test]
    fn an_hdr_twin_beats_equal_height_sdr_when_both_resolve() {
        let (shim, parent) = parent_with_trailers(&["AAAAAAAAAAA", "BBBBBBBBBBB"]);
        let mut shim = Arc::try_unwrap(shim).ok().expect("single owner");
        let calls = Arc::new(AtomicUsize::new(0));
        shim.trailers.resolver = Box::new(HdrResolver {
            hdr: HashMap::from([
                ("AAAAAAAAAAA".to_string(), false),
                ("BBBBBBBBBBB".to_string(), true),
            ]),
            calls: calls.clone(),
        });
        shim.probes
            .set_prober(Arc::new(|_url: &str, _deadline|{ Ok(ok_probe("mp4", "h264"))}));
        let shim = Arc::new(shim);
        let row = shim.trailer_row(parent).expect("the best trailer");
        assert!(
            row["thumb"].as_str().unwrap().contains("BBBBBBBBBBB"),
            "the HDR twin publishes over the equal-height SDR: {}",
            row["thumb"]
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2, "both candidates resolved, tiebreak free");
    }

    /// The player's first Part request goes through the same scan, so the
    /// background warm and the request cannot disagree about which trailer
    /// plays.
    #[test]
    fn the_autoplay_part_resolves_to_the_tallest_trailer() {
        let (shim, parent) = parent_with_trailers(&["AAAAAAAAAAA", "BBBBBBBBBBB"]);
        let mut shim = Arc::try_unwrap(shim).ok().expect("single owner");
        shim.trailers.resolver = Box::new(MapResolver {
            heights: HashMap::from([
                ("AAAAAAAAAAA".to_string(), 1080),
                ("BBBBBBBBBBB".to_string(), 2160),
            ]),
            ceiling: 2160,
            calls: Arc::new(AtomicUsize::new(0)),
        });
        shim.probes
            .set_prober(Arc::new(|_url: &str, _deadline|{ Ok(ok_probe("mp4", "h264"))}));
        let shim = Arc::new(shim);
        let clip = trailer_rk(parent);
        // Asking for tile 0's Part resolves the 2160p candidate, not tile 0's
        // own 1080p video.
        let resp = shim.part(clip.0 * 1000 + 998);
        assert_eq!(resp.status, 200);
        let mpd = String::from_utf8(resp.body).unwrap();
        assert!(mpd.contains("BBBBBBBBBBB"), "{mpd}");
        assert!(mpd.contains("height=\"2160\""), "{mpd}");
    }

    /// A 1080p set cannot decode 4K, so the scan settles on the first 1080p
    /// candidate instead of paying a second spawn it could not use.
    #[test]
    fn a_1080p_ceiling_stops_the_scan_at_the_first_1080p_candidate() {
        let (shim, parent) = parent_with_trailers(&["AAAAAAAAAAA", "BBBBBBBBBBB"]);
        let mut shim = Arc::try_unwrap(shim).ok().expect("single owner");
        let calls = Arc::new(AtomicUsize::new(0));
        shim.trailers.resolver = Box::new(MapResolver {
            heights: HashMap::from([
                ("AAAAAAAAAAA".to_string(), 1080),
                ("BBBBBBBBBBB".to_string(), 2160),
            ]),
            ceiling: 1080,
            calls: calls.clone(),
        });
        shim.probes
            .set_prober(Arc::new(|_url: &str, _deadline|{ Ok(ok_probe("mp4", "h264"))}));
        let shim = Arc::new(shim);
        let row = shim.trailer_row(parent).expect("a row");
        assert_eq!(row["Media"][0]["height"], 1080);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn trailer_key_never_decodes_as_collection() {
        let parent = RatingKey(10_137);
        let clip = trailer_rk(parent);
        assert_eq!(clip, RatingKey(5_000_010_137));
        assert_eq!(trailer_parent_rk(clip), Some(parent));
        // A collection key still decodes, a trailer key never does.
        assert_eq!(RatingKey(4_000_000_234).synthetic_collection_id(), Some(234));
        assert_eq!(clip.synthetic_collection_id(), None);
        assert_eq!(trailer_rk(RatingKey(1_000_000_603)).synthetic_collection_id(), None);
        // Part ids are numeric and bounded.
        assert!(clip.0 * 1000 + 999 < i64::MAX);
    }

    #[test]
    fn trailer_clip_has_its_own_rating_key_and_decision() {
        let (shim, parent) = parent_with_trailer();
        let clip = trailer_rk(parent);
        assert_ne!(clip, parent);
        assert_eq!(trailer_parent_rk(clip), Some(parent));
        // Replace the Node resolver with a muxed fake and install a good prober.
        let mut shim = Arc::try_unwrap(shim).ok().expect("single owner");
        shim.trailers.resolver = Box::new(FixedResolver {
            resolved: Some(muxed_resolved()),
        });
        shim.probes.set_prober(Arc::new(|url: &str, _deadline| {
            assert!(url.contains("muxed.mp4"));
            Ok(ok_probe("mp4", "h264"))
        }));
        let shim = Arc::new(shim);
        let row = shim.trailer_row(parent).expect("a clip row");
        assert_eq!(row["ratingKey"].as_str().unwrap(), clip.to_string());
        assert_eq!(
            row["key"].as_str().unwrap(),
            format!("/library/metadata/{clip}")
        );
        assert_eq!(row["type"], "clip");
        let media = row["Media"].as_array().unwrap();
        assert_eq!(media.len(), 1, "muxed-only has one Media");
        assert_eq!(media[0]["container"], "mp4");
        assert_eq!(media[0]["videoCodec"], "h264");
        // `/decision` direct-plays the clip Part, not the film's ranked streams.
        let (drow, verdict, _) = shim.item_probed(clip, Some(0)).expect("clip item");
        assert_eq!(drow["ratingKey"].as_str().unwrap(), clip.to_string());
        assert!(matches!(verdict, Some(Ok(_))));
        let resp = shim.handle(&Request {
            method: "GET".into(),
            path: "/video/:/transcode/universal/decision".into(),
            query: HashMap::from([("path".into(), format!("/library/metadata/{clip}"))]),
            headers: HashMap::new(),
            body: vec![],
        });
        let body: Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(body["MediaContainer"]["generalDecisionCode"], 1000);
    }

    #[test]
    fn trailer_dash_serves_mpd_and_decision_direct_plays() {
        let (shim, parent) = parent_with_trailer();
        let clip = trailer_rk(parent);
        let dash_part_id = clip.0 * 1000 + 998;
        let muxed_part_id = clip.0 * 1000 + 999;
        let mut shim = Arc::try_unwrap(shim).ok().expect("single owner");
        shim.trailers.resolver = Box::new(FixedResolver {
            resolved: Some(dash_resolved()),
        });
        shim.probes.set_prober(Arc::new(|_url: &str, _deadline| {
            Ok(ok_probe("mp4", "h264"))
        }));
        let shim = Arc::new(shim);
        // MPD shape matches the dash.rs parser contract verbatim.
        let mpd = super::dash_manifest(
            shim.trailers.resolver
                .resolve("x")
                .as_ref()
                .unwrap()
                .dash
                .as_ref()
                .unwrap(),
            None,
            None,
        );
        assert!(mpd.contains("<MPD"));
        assert!(mpd.contains("type=\"static\""));
        assert!(mpd.contains("mediaPresentationDuration=\"PT145S\""));
        assert!(mpd.contains("<SegmentBase"));
        assert!(mpd.contains("<Initialization range=\"0-999\""));
        assert!(mpd.contains("indexRange=\"1000-2000\""));
        assert!(mpd.contains("&amp;"), "BaseURL must be xml-escaped");
        assert!(
            !mpd.contains("<SegmentTemplate"),
            "parser rejects SegmentTemplate"
        );
        // the generator/parser contract, exercised rather than asserted as a comment.
        // What the shim actually serves must parse into the two tracks the Feed demux opens.
        let parsed = plx_nuvio_dash::parse_manifest(&mpd).expect("generated MPD parses");
        assert_eq!(parsed.video.mime, "video/mp4");
        assert_eq!(parsed.audio.mime, "audio/mp4");
        assert_eq!(parsed.duration_ms, Some(145_000));
        assert!(
            parsed.video.base_url.starts_with("https://")
                && parsed.audio.base_url.starts_with("https://"),
            "the direct googlevideo BaseURLs survive XML unescaping"
        );
        assert_ne!(parsed.video.base_url, parsed.audio.base_url);
        assert_eq!(parsed.video.init_range, (0, 999));
        assert_eq!(parsed.video.index_range, (1000, 2000));
        let row = shim.trailer_row(parent).expect("a dash clip row");
        let media = row["Media"].as_array().unwrap();
        assert_eq!(media.len(), 2, "DASH leads, muxed falls back");
        assert_eq!(media[0]["Part"][0]["id"], dash_part_id);
        assert_eq!(
            media[0]["Part"][0]["key"].as_str().unwrap(),
            format!("/library/parts/{dash_part_id}/0/file.mpd")
        );
        assert_eq!(media[0]["container"], "mp4");
        assert_eq!(media[0]["videoCodec"], "h264");
        assert_eq!(media[1]["Part"][0]["id"], muxed_part_id);
        // `/library/parts` answers: MPD bytes for DASH, 302 for muxed.
        let mpd_resp = shim.part(dash_part_id);
        assert_eq!(mpd_resp.status, 200);
        assert_eq!(mpd_resp.content_type, "application/dash+xml");
        assert!(String::from_utf8(mpd_resp.body).unwrap().contains("<MPD"));
        let muxed_resp = shim.part(muxed_part_id);
        assert_eq!(muxed_resp.status, 302);
        // `/decision` for clip idx0 direct-plays the DASH Part.
        let resp = shim.handle(&Request {
            method: "GET".into(),
            path: "/video/:/transcode/universal/decision".into(),
            query: HashMap::from([("path".into(), format!("/library/metadata/{clip}"))]),
            headers: HashMap::new(),
            body: vec![],
        });
        let body: Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(body["MediaContainer"]["generalDecisionCode"], 1000);
        assert_eq!(
            body["MediaContainer"]["Metadata"][0]["Media"][0]["Part"][0]["id"],
            dash_part_id
        );
        // `/trailer` single route returns the same clip row.
        let single = shim.trailer_single_response(&parent.to_string(), false).0;
        assert_eq!(single.status, 200);
        let sbody: Value = serde_json::from_slice(&single.body).unwrap();
        assert_eq!(
            sbody["MediaContainer"]["Metadata"][0]["ratingKey"]
                .as_str()
                .unwrap(),
            clip.to_string()
        );
    }

    #[test]
    fn trailer_dash_probe_refusal_falls_back_to_muxed_only() {
        let (shim, parent) = parent_with_trailer();
        let clip = trailer_rk(parent);
        let dash_part_id = clip.0 * 1000 + 998;
        let muxed_part_id = clip.0 * 1000 + 999;
        let mut shim = Arc::try_unwrap(shim).ok().expect("single owner");
        shim.trailers.resolver = Box::new(FixedResolver {
            resolved: Some(dash_resolved()),
        });
        // Video-track probe refuses (e.g. a 403 on the video-only URL): the
        // DASH Media must not ship, the verified muxed row replaces it.
        shim.probes.set_prober(Arc::new(|url: &str, _deadline| {
            if url.contains("cdn.example/video") {
                Err("Status(403)".to_string())
            } else {
                Ok(ok_probe("mp4", "h264"))
            }
        }));
        let shim = Arc::new(shim);
        let row = shim
            .trailer_row(parent)
            .expect("muxed fallback row after dash refusal");
        let media = row["Media"].as_array().unwrap();
        assert_eq!(media.len(), 1, "known-403 DASH must not publish");
        assert_eq!(
            media[0]["Part"][0]["key"].as_str().unwrap(),
            format!("/library/parts/{muxed_part_id}/0/file.mp4")
        );
        // The refused DASH part never entered the map.
        assert_eq!(shim.part(dash_part_id).status, 404);
    }

    /// The 4K rung. YouTube's only 2160p formats are VP9/AV1, and its VP9
    /// DASH track is WebM — which the probe names `mkv` (`matroska,webm`), not
    /// `webm`. A gate that accepts only `mp4|mov|webm` therefore refused every
    /// 4K pair and demoted the row to the 360p muxed file; this pins the
    /// published 2160p VP9 row.
    #[test]
    fn a_vp9_webm_dash_pair_publishes_the_4k_row() {
        let (shim, parent) = parent_with_trailer();
        let clip = trailer_rk(parent);
        let dash_part_id = clip.0 * 1000 + 998;
        let mut shim = Arc::try_unwrap(shim).ok().expect("single owner");
        shim.trailers.resolver = Box::new(FixedResolver {
            resolved: Some(dash_4k_resolved()),
        });
        shim.probes
            .set_prober(Arc::new(|_url: &str, _deadline| Ok(ok_probe("mkv", "vp9"))));
        let shim = Arc::new(shim);
        let row = shim.trailer_row(parent).expect("the 4k dash row");
        let media = row["Media"].as_array().unwrap();
        assert_eq!(media.len(), 2, "DASH leads, muxed falls back");
        assert_eq!(media[0]["videoResolution"], "4k");
        assert_eq!(media[0]["height"], 2160);
        assert_eq!(media[0]["container"], "webm");
        assert_eq!(media[0]["videoCodec"], "vp9");
        let mpd_resp = shim.part(dash_part_id);
        assert_eq!(mpd_resp.status, 200, "the 4k MPD is registered");
        let mpd = String::from_utf8(mpd_resp.body).unwrap();
        assert!(mpd.contains("video/webm"), "{mpd}");
        assert!(mpd.contains("width=\"3840\""), "{mpd}");
        assert!(mpd.contains("height=\"2160\""), "{mpd}");
    }

    /// The ranked walk: the child's AV1-first pair fails the tail gate, so
    /// publish demotes to the VP9 alternate at the same height instead of
    /// straight to the 360p muxed row.
    #[test]
    fn a_refused_av1_pair_walks_to_the_vp9_alternate() {
        let (shim, parent) = parent_with_trailer();
        let clip = trailer_rk(parent);
        let dash_part_id = clip.0 * 1000 + 998;
        let mut shim = Arc::try_unwrap(shim).ok().expect("single owner");
        shim.trailers.resolver = Box::new(FixedResolver {
            resolved: Some(dash_4k_av1_then_vp9_resolved()),
        });
        shim.probes.set_prober(Arc::new(|url: &str, _deadline| {
            if url.contains("video4k-av1") {
                Ok(ok_probe("mp4", "av1"))
            } else if url.contains("video4k") {
                Ok(ok_probe("mkv", "vp9"))
            } else {
                Ok(ok_probe("mp4", "h264"))
            }
        }));
        shim.set_trailer_reacher(Arc::new(|url: &str, at: i64, _deadline| {
            if url.contains("video4k-av1") && at != 0 {
                Err("Status(403)".to_string())
            } else {
                Ok(42_000_000)
            }
        }));
        let shim = Arc::new(shim);
        let row = shim.trailer_row(parent).expect("the vp9 alternate row");
        let media = row["Media"].as_array().unwrap();
        assert_eq!(media.len(), 2, "the walked VP9 pair publishes, muxed stays fallback");
        assert_eq!(media[0]["videoCodec"], "vp9");
        assert_eq!(media[0]["container"], "webm");
        assert_eq!(media[0]["height"], 2160);
        let mpd_resp = shim.part(dash_part_id);
        assert_eq!(mpd_resp.status, 200, "the alternate pair's MPD is registered");
        let mpd = String::from_utf8(mpd_resp.body).unwrap();
        assert!(mpd.contains("cdn.example/video4k?sig"), "{mpd}");
        assert!(!mpd.contains("video4k-av1"), "{mpd}");
    }

    /// Rate demotion: the AV1 pair probes Ok but its head took seconds to arrive (a
    /// crawling edge — the Shawshank 2160p AV1 pair whose 8.6 s probe preceded 75 s
    /// mid-playback holds). Publish walks to the VP9 alternate instead of shipping the
    /// crawl, and the gate spends the HEAD prober only: the full prober panics if called.
    #[test]
    fn a_slow_av1_pair_walks_to_the_vp9_alternate() {
        let (shim, parent) = parent_with_trailer();
        let clip = trailer_rk(parent);
        let dash_part_id = clip.0 * 1000 + 998;
        let mut shim = Arc::try_unwrap(shim).ok().expect("single owner");
        shim.trailers.resolver = Box::new(FixedResolver {
            resolved: Some(dash_4k_av1_then_vp9_resolved()),
        });
        shim.probes.set_prober(Arc::new(|_url: &str, _deadline| {
            panic!("the trailer gate must use the head prober, not the full movie probe")
        }));
        shim.probes.set_head_prober(Arc::new(|url: &str, _deadline| {
            if url.contains("video4k-av1") {
                // Past TRAILER_PROBE_SLOW_MS (3000): the crawling-edge signature.
                std::thread::sleep(std::time::Duration::from_millis(3100));
                Ok(ok_probe("mp4", "av1"))
            } else if url.contains("video4k") {
                Ok(ok_probe("mkv", "vp9"))
            } else {
                Ok(ok_probe("mp4", "h264"))
            }
        }));
        let shim = Arc::new(shim);
        let row = shim.trailer_row(parent).expect("the vp9 alternate row");
        let media = row["Media"].as_array().unwrap();
        assert_eq!(media.len(), 2, "the fast VP9 pair publishes, muxed stays fallback");
        assert_eq!(media[0]["videoCodec"], "vp9");
        assert_eq!(media[0]["container"], "webm");
        let mpd_resp = shim.part(dash_part_id);
        assert_eq!(mpd_resp.status, 200, "the alternate pair's MPD is registered");
        let mpd = String::from_utf8(mpd_resp.body).unwrap();
        assert!(mpd.contains("cdn.example/video4k?sig"), "{mpd}");
        assert!(!mpd.contains("video4k-av1"), "{mpd}");
    }

    /// The full chain: AV1 refused, VP9 refused, so the h264 alternate
    /// publishes — the walk does not concede to muxed while a listed codec
    /// still has a pair standing.
    #[test]
    fn refused_av1_and_vp9_pairs_walk_to_the_h264_alternate() {
        let (shim, parent) = parent_with_trailer();
        let clip = trailer_rk(parent);
        let dash_part_id = clip.0 * 1000 + 998;
        let mut shim = Arc::try_unwrap(shim).ok().expect("single owner");
        shim.trailers.resolver = Box::new(FixedResolver {
            resolved: Some(dash_4k_av1_then_vp9_resolved()),
        });
        shim.probes.set_prober(Arc::new(|url: &str, _deadline| {
            if url.contains("video4k") {
                Err("Status(403)".to_string())
            } else {
                Ok(ok_probe("mp4", "h264"))
            }
        }));
        let shim = Arc::new(shim);
        let row = shim.trailer_row(parent).expect("the h264 alternate row");
        let media = row["Media"].as_array().unwrap();
        assert_eq!(media.len(), 2, "the walked h264 pair publishes, muxed stays fallback");
        assert_eq!(media[0]["videoCodec"], "h264");
        assert_eq!(media[0]["container"], "mp4");
        assert_eq!(media[0]["height"], 1080);
        let mpd_resp = shim.part(dash_part_id);
        assert_eq!(mpd_resp.status, 200, "the h264 pair's MPD is registered");
        let mpd = String::from_utf8(mpd_resp.body).unwrap();
        assert!(mpd.contains("cdn.example/video?sig"), "{mpd}");
        assert!(!mpd.contains("video4k"), "{mpd}");
    }

    /// The walk terminates at the muxed row only when every ranked pair
    /// refused — here all three pairs fail the probe.
    #[test]
    fn every_refused_ranked_pair_falls_back_to_muxed_only() {
        let (shim, parent) = parent_with_trailer();
        let clip = trailer_rk(parent);
        let dash_part_id = clip.0 * 1000 + 998;
        let muxed_part_id = clip.0 * 1000 + 999;
        let mut shim = Arc::try_unwrap(shim).ok().expect("single owner");
        shim.trailers.resolver = Box::new(FixedResolver {
            resolved: Some(dash_4k_av1_then_vp9_resolved()),
        });
        shim.probes.set_prober(Arc::new(|url: &str, _deadline| {
            if url.contains("video4k") || url.contains("cdn.example/video") {
                Err("Status(403)".to_string())
            } else {
                Ok(ok_probe("mp4", "h264"))
            }
        }));
        let shim = Arc::new(shim);
        let row = shim.trailer_row(parent).expect("the muxed row after every pair refused");
        let media = row["Media"].as_array().unwrap();
        assert_eq!(media.len(), 1, "no DASH pair may publish");
        assert_eq!(
            media[0]["Part"][0]["key"].as_str().unwrap(),
            format!("/library/parts/{muxed_part_id}/0/file.mp4")
        );
        assert_eq!(shim.part(dash_part_id).status, 404, "no MPD was registered");
    }

    #[test]
    fn trailer_dash_probe_uses_direct_googlevideo_baseurls() {
        let (shim, parent) = parent_with_trailer();
        let clip = trailer_rk(parent);
        let dash_part_id = clip.0 * 1000 + 998;
        let mut shim = Arc::try_unwrap(shim).ok().expect("single owner");
        shim.trailers.resolver = Box::new(FixedResolver {
            resolved: Some(dash_resolved()),
        });
        let probed = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let probed_clone = probed.clone();
        shim.probes
            .set_prober(Arc::new(move |url: &str, _deadline| {
                probed_clone.lock().unwrap().push(url.to_string());
                Ok(ok_probe("mp4", "h264"))
            }));
        let shim = Arc::new(shim);
        let row = shim.trailer_row(parent).expect("a direct dash clip row");
        let media = row["Media"].as_array().unwrap();
        assert_eq!(media.len(), 2, "DASH leads, muxed falls back");
        // The probe asked the player-visible address (raw googlevideo, fetched
        // via curlio with the IOS UA override), not a loopback proxy.
        let probed = probed.lock().unwrap();
        assert!(
            probed.iter().any(|u| u.contains("cdn.example/video")),
            "probe must hit raw googlevideo, got {probed:?}"
        );
        assert!(
            !probed.iter().any(|u| u.starts_with("http://127.0.0.1")),
            "probe must not hit a loopback proxy, got {probed:?}"
        );
        drop(probed);
        let mpd_resp = shim.part(dash_part_id);
        assert_eq!(mpd_resp.status, 200);
        let mpd = String::from_utf8(mpd_resp.body).unwrap();
        assert!(
            mpd.contains("cdn.example/video"),
            "MPD BaseURLs carry the raw googlevideo URLs"
        );
    }

    /// **The DASH gate's second question.** A googlevideo URL can answer its first window (the
    /// probe passes) and then refuse every later range: the track starts and never finishes, and
    /// the viewer sees "playback failed" instead of the 360p file that plays. The tail ask decides
    /// it, and a refused tail publishes the muxed row only.
    #[test]
    fn a_throttled_dash_pair_publishes_the_muxed_row_only() {
        let (shim, parent) = parent_with_trailer();
        let clip = trailer_rk(parent);
        let dash_part_id = clip.0 * 1000 + 998;
        let mut shim = Arc::try_unwrap(shim).ok().expect("single owner");
        shim.trailers.resolver = Box::new(FixedResolver {
            resolved: Some(dash_resolved()),
        });
        shim.probes
            .set_prober(Arc::new(|_url: &str, _deadline|{ Ok(ok_probe("mp4", "h264"))}));
        shim.set_trailer_reacher(Arc::new(|_url: &str, at: i64, _deadline| {
            if at == 0 {
                Ok(42_000_000)
            } else {
                Err("Status(403)".to_string())
            }
        }));
        let shim = Arc::new(shim);
        let row = shim.trailer_row(parent).expect("the muxed row still plays");
        let media = row["Media"].as_array().unwrap();
        assert_eq!(media.len(), 1, "a throttled DASH pair must not publish");
        assert_eq!(
            media[0]["Part"][0]["key"].as_str().unwrap(),
            format!("/library/parts/{}/0/file.mp4", clip.0 * 1000 + 999),
            "the muxed fallback is the row"
        );
        assert_eq!(shim.part(dash_part_id).status, 404, "no MPD was registered");
    }

    /// The same pair when the server does serve its end: the DASH `Media` leads and the muxed
    /// file stays as the fallback.
    #[test]
    fn a_fully_served_dash_pair_publishes_both_medias() {
        let (shim, parent) = parent_with_trailer();
        let clip = trailer_rk(parent);
        let dash_part_id = clip.0 * 1000 + 998;
        let mut shim = Arc::try_unwrap(shim).ok().expect("single owner");
        shim.trailers.resolver = Box::new(FixedResolver {
            resolved: Some(dash_resolved()),
        });
        shim.probes
            .set_prober(Arc::new(|_url: &str, _deadline|{ Ok(ok_probe("mp4", "h264"))}));
        shim.set_trailer_reacher(Arc::new(|_url: &str, _at: i64, _deadline| Ok(42_000_000)));
        let shim = Arc::new(shim);
        let row = shim.trailer_row(parent).expect("the dash row");
        assert_eq!(row["Media"].as_array().unwrap().len(), 2);
        assert_eq!(shim.part(dash_part_id).status, 200, "the MPD is registered");
    }

    /// A detail publish and the player's Part request ask the same pair within seconds. The
    /// gate is four googlevideo round trips, so the second publish must reuse the verdict —
    /// but only briefly, or a URL that starts throttling would stay published for 30 minutes.
    #[test]
    fn a_second_publish_of_the_same_pair_reuses_the_reach_verdict() {
        let (shim, parent) = parent_with_trailer();
        let mut shim = Arc::try_unwrap(shim).ok().expect("single owner");
        shim.trailers.resolver = Box::new(FixedResolver {
            resolved: Some(dash_resolved()),
        });
        shim.probes
            .set_prober(Arc::new(|_url: &str, _deadline|{ Ok(ok_probe("mp4", "h264"))}));
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = calls.clone();
        shim.set_trailer_reacher(Arc::new(move |_url: &str, at: i64, _deadline| {
            if at == 0 {
                counted.fetch_add(1, Ordering::Relaxed);
            }
            Ok(42_000_000)
        }));
        let shim = Arc::new(shim);
        assert!(shim.trailer_row(parent).is_some(), "first publish");
        assert!(shim.trailer_row(parent).is_some(), "second publish");
        assert_eq!(
            calls.load(Ordering::Relaxed),
            2,
            "one gate pass = one head ask per track; the second publish must not repeat it"
        );
    }

    /// A 2160p VP9 pair (the level a 4K-capable codec table unlocks) must be
    /// declared as what it actually is — `webm`/`vp9`/`4k` — not as h264. The
    /// player picks its feed lane from those fields, and the probe gate now
    /// admits VP9 and AV1.
    #[test]
    fn a_vp9_2160p_dash_pair_is_declared_as_webm_4k() {
        let (shim, parent) = parent_with_trailer();
        let mut resolved = dash_resolved();
        {
            let d = resolved.dash.as_mut().expect("dash fixture");
            d.video_mime = "video/webm; codecs=\"vp9\"".into();
            d.width = 3840;
            d.height = 2160;
        }
        let mut shim = Arc::try_unwrap(shim).ok().expect("single owner");
        shim.trailers.resolver = Box::new(FixedResolver {
            resolved: Some(resolved),
        });
        shim.probes
            .set_prober(Arc::new(|_url: &str, _deadline|{ Ok(ok_probe("webm", "vp9"))}));
        let shim = Arc::new(shim);
        let row = shim.trailer_row(parent).expect("the vp9 row");
        let media = row["Media"].as_array().expect("Media");
        assert_eq!(media[0]["container"], "webm");
        assert_eq!(media[0]["videoCodec"], "vp9");
        assert_eq!(media[0]["videoResolution"], "4k");
    }

    struct CountingResolver {
        resolved: Option<crate::shim_trailer::TrailerResolved>,
        calls: Arc<AtomicUsize>,
    }

    impl crate::shim_trailer::TrailerResolver for CountingResolver {
        fn resolve(&self, _youtube_id: &str) -> Option<crate::shim_trailer::TrailerResolved> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.resolved.clone()
        }
    }

    /// A title's next trailer is what plays when the first id is age-gated.
    struct FirstBlocked {
        blocked: String,
        resolved: crate::shim_trailer::TrailerResolved,
        calls: Arc<AtomicUsize>,
    }

    impl crate::shim_trailer::TrailerResolver for FirstBlocked {
        fn resolve(&self, youtube_id: &str) -> Option<crate::shim_trailer::TrailerResolved> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            (youtube_id != self.blocked).then(|| self.resolved.clone())
        }
        fn blocked(&self, youtube_id: &str) -> bool {
            youtube_id == self.blocked
        }
    }

    /// The detail page's `/extras` GET is on its critical path and is asked
    /// again by every focus prefetch. It must answer the shelf row without
    /// spawning Node; the resolve belongs to the first Part request.
    #[test]
    fn the_detail_shelf_row_is_built_without_resolving_the_trailer() {
        let (shim, parent) = parent_with_trailer();
        let clip = trailer_rk(parent);
        let mut shim = Arc::try_unwrap(shim).ok().expect("single owner");
        let calls = Arc::new(AtomicUsize::new(0));
        shim.trailers.resolver = Box::new(CountingResolver {
            resolved: Some(dash_resolved()),
            calls: calls.clone(),
        });
        let shim = Arc::new(shim);
        let resp = shim.handle(&Request {
            method: "GET".into(),
            path: format!("/library/metadata/{parent}/extras"),
            query: HashMap::new(),
            headers: HashMap::new(),
            body: vec![],
        });
        assert_eq!(resp.status, 200);
        let body: Value = serde_json::from_slice(&resp.body).unwrap();
        let rows = body["MediaContainer"]["Metadata"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["ratingKey"].as_str().unwrap(), clip.to_string());
        assert_eq!(
            rows[0]["Media"][0]["Part"][0]["key"].as_str().unwrap(),
            format!("/library/parts/{}/0/file.mpd", clip.0 * 1000 + 998)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0, "the shelf must not resolve");

        // The player's first byte request is where the Node child runs.
        let mpd = shim.part(clip.0 * 1000 + 998);
        assert_eq!(mpd.status, 200, "the lazy resolve produced the MPD");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    /// A red-band trailer answers `LOGIN_REQUIRED` to every anonymous client.
    /// The clip row must fall through to the next trailer the title lists
    /// instead of leaving the button dead.
    #[test]
    fn an_age_blocked_trailer_uses_the_next_candidate() {
        let (shim, parent) = parent_with_trailer();
        let mut shim = Arc::try_unwrap(shim).ok().expect("single owner");
        shim.metas.insert(
            "movie",
            "tt9990001",
            Arc::new(Meta {
                id: "tt9990001".into(),
                type_: "movie".into(),
                name: "Trailer Host".into(),
                trailer_streams: vec![
                    json!("https://www.youtube.com/watch?v=BBBBBBBBBBB"),
                    json!("https://www.youtube.com/watch?v=CCCCCCCCCCC"),
                ],
                ..Default::default()
            }),
        );
        let calls = Arc::new(AtomicUsize::new(0));
        shim.trailers.resolver = Box::new(FirstBlocked {
            blocked: "BBBBBBBBBBB".into(),
            resolved: dash_resolved(),
            calls: calls.clone(),
        });
        let shim = Arc::new(shim);
        let row = shim.trailer_row(parent).expect("the playable alternate");
        assert!(
            row["thumb"]
                .as_str()
                .unwrap()
                .contains("CCCCCCCCCCC"),
            "the row names the candidate that actually plays"
        );
        // The blocked id is filtered before the resolve, so no Node spawn is
        // spent re-learning a permanent refusal: only the playable candidate
        // is asked for.
        assert_eq!(calls.load(Ordering::SeqCst), 1, "only the playable candidate");
    }

    /// Every trailer a title lists becomes its own shelf tile, each with its
    /// own deterministic Part key; the shelf itself resolves nothing, and a
    /// press resolves exactly the tile that was pressed.
    /// A related show is addressed by a synthetic key and has no Cinemeta
    /// meta to read; its TMDB `videos` answer is the only trailer source, and
    /// it must reach the shelf in trailer-before-teaser order.
    #[test]
    fn a_shows_tmdb_videos_become_shelf_candidates() {
        use plx_stremio::addons_tmdb::{TmdbVideo, TmdbVideos};
        let backend = Arc::new(TrailerMetaBackend {
            calls: AtomicUsize::new(0),
            trailer: String::new(),
        });
        let shim = Arc::new(Shim::new(backend, Config::default()));
        let videos = TmdbVideos {
            results: vec![
                TmdbVideo {
                    key: "BBBBBBBBBBB".into(),
                    name: "Teaser 2".into(),
                    site: "YouTube".into(),
                    type_: "Teaser".into(),
                    ..Default::default()
                },
                TmdbVideo {
                    key: "AAAAAAAAAAA".into(),
                    name: "Official Trailer".into(),
                    site: "YouTube".into(),
                    type_: "Trailer".into(),
                    ..Default::default()
                },
            ],
        };
        let rk = RatingKey(TMDB_SHOW_KEY_BASE.0 + 1396);
        let candidates = shim.trailer_candidates_from_videos(rk, Some(&videos));
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].youtube_id, "AAAAAAAAAAA", "trailer before teaser");
        assert_eq!(candidates[1].youtube_id, "BBBBBBBBBBB");
        let rows = shim.trailer_shelf_rows(rk);
        // `Shim::trailer_candidates` would ask TMDB here; this test exercises
        // the details-in-hand path, so check the row shape directly.
        assert_eq!(trailer_extras(rk, &candidates)["Video"][0]["title"], "Official Trailer");
        assert_eq!(rows.len(), 0, "no TMDB key/meta in this test: nothing to resolve");
    }

    #[test]
    fn the_shelf_lists_every_trailer_and_resolves_only_the_tile_asked_for() {
        let (shim, parent) = parent_with_trailer();
        let mut shim = Arc::try_unwrap(shim).ok().expect("single owner");
        shim.metas.insert(
            "movie",
            "tt9990001",
            Arc::new(Meta {
                id: "tt9990001".into(),
                type_: "movie".into(),
                name: "Trailer Host".into(),
                trailer_streams: vec![
                    json!({"name": "Official Trailer", "ytId": "AAAAAAAAAAA"}),
                    json!({"name": "Teaser 2", "ytId": "BBBBBBBBBBB"}),
                ],
                ..Default::default()
            }),
        );
        struct Recorder {
            seen: Arc<Mutex<Vec<String>>>,
        }
        impl crate::shim_trailer::TrailerResolver for Recorder {
            fn resolve(&self, youtube_id: &str) -> Option<crate::shim_trailer::TrailerResolved> {
                self.seen
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(youtube_id.to_string());
                Some(dash_resolved())
            }
        }
        let seen = Arc::new(Mutex::new(Vec::new()));
        shim.trailers.resolver = Box::new(Recorder { seen: seen.clone() });
        shim.probes.set_prober(Arc::new(|_url: &str, _deadline| {
            Ok(ok_probe("mp4", "h264"))
        }));
        let shim = Arc::new(shim);

        let rows = shim.trailer_shelf_rows(parent);
        assert_eq!(rows.len(), 2, "both trailers are tiles");
        assert_eq!(rows[0]["title"].as_str().unwrap(), "Official Trailer");
        assert_eq!(rows[1]["title"].as_str().unwrap(), "Teaser 2");
        let clip1 = trailer_rk_at(parent, 1);
        assert_eq!(rows[1]["ratingKey"].as_str().unwrap(), clip1.to_string());
        assert_eq!(
            rows[1]["Media"][0]["Part"][0]["key"].as_str().unwrap(),
            format!("/library/parts/{}/0/file.mpd", clip1.0 * 1000 + 998)
        );
        assert_eq!(
            rows[1]["thumb"].as_str().unwrap(),
            "https://img.youtube.com/vi/BBBBBBBBBBB/hqdefault.jpg"
        );
        assert!(
            seen.lock().unwrap_or_else(|e| e.into_inner()).is_empty(),
            "the shelf must not resolve"
        );

        // Pressing the SECOND tile resolves the second id only.
        let resp = shim.part(clip1.0 * 1000 + 998);
        assert_eq!(resp.status, 200);
        assert_eq!(
            *seen.lock().unwrap_or_else(|e| e.into_inner()),
            vec!["BBBBBBBBBBB".to_string()]
        );

        // The first tile is still untouched until it is asked for.
        let first = shim.part(trailer_rk_at(parent, 0).0 * 1000 + 998);
        assert_eq!(first.status, 200);
        assert_eq!(
            *seen.lock().unwrap_or_else(|e| e.into_inner()),
            vec!["BBBBBBBBBBB".to_string(), "AAAAAAAAAAA".to_string()]
        );
    }

    #[test]
    fn trailer_extras_route_serves_playable_trailer_row() {
        let (shim, parent) = parent_with_trailer();
        let clip = trailer_rk(parent);
        let mut shim = Arc::try_unwrap(shim).ok().expect("single owner");
        shim.trailers.resolver = Box::new(FixedResolver {
            resolved: Some(dash_resolved()),
        });
        shim.probes.set_prober(Arc::new(|_url: &str, _deadline| {
            Ok(ok_probe("mp4", "h264"))
        }));
        let shim = Arc::new(shim);
        // `GET /library/metadata/{parent}/extras` is the detail shelf source
        // (`fetch_extras_rows` -> `pick_trailer`); it must return the clip row
        // with the trailer subtype contract plus a non-empty Part key.
        let resp = shim.handle(&Request {
            method: "GET".into(),
            path: format!("/library/metadata/{parent}/extras"),
            query: HashMap::new(),
            headers: HashMap::new(),
            body: vec![],
        });
        assert_eq!(resp.status, 200);
        let body: Value = serde_json::from_slice(&resp.body).unwrap();
        let rows = body["MediaContainer"]["Metadata"]
            .as_array()
            .expect("extras Metadata array");
        assert_eq!(rows.len(), 1, "one playable trailer row");
        let row = &rows[0];
        assert_eq!(row["ratingKey"].as_str().unwrap(), clip.to_string());
        assert_eq!(row["type"], "clip");
        assert_eq!(row["subtype"], "trailer");
        let extra_type = row["extraType"]
            .as_i64()
            .or_else(|| row["extraType"].as_str().and_then(|s| s.parse().ok()));
        assert_eq!(extra_type, Some(1));
        let part_key = row["Media"][0]["Part"][0]["key"]
            .as_str()
            .expect("first Part key");
        assert!(
            !part_key.is_empty(),
            "playable_trailer_meta needs a Part key"
        );
        // `is_trailer_meta` / `playable_trailer_meta` equivalent.
        let is_trailer = row["subtype"] == "trailer" || extra_type == Some(1);
        assert!(
            is_trailer && !part_key.is_empty(),
            "pick_trailer must accept it"
        );
        // Non-numeric rk and a thumbnail-only title both answer empty, not 404.
        let bad = shim.handle(&Request {
            method: "GET".into(),
            path: "/library/metadata/nope/extras".into(),
            query: HashMap::new(),
            headers: HashMap::new(),
            body: vec![],
        });
        let bbody: Value = serde_json::from_slice(&bad.body).unwrap();
        assert!(bbody["MediaContainer"]["Metadata"]
            .as_array()
            .is_some_and(|a| a.is_empty()));
        // A title whose trailer the resolver cannot serve still advertises the
        // shelf row: the detail open must not wait for (or depend on) a Node
        // round-trip. The Parts answer 404 only when the player asks for bytes.
        let (shim2, parent2) = parent_with_trailer();
        let mut shim2 = Arc::try_unwrap(shim2).ok().expect("single owner");
        shim2.trailers.resolver = Box::new(FixedResolver { resolved: None });
        let shim2 = Arc::new(shim2);
        let shelf = shim2.handle(&Request {
            method: "GET".into(),
            path: format!("/library/metadata/{parent2}/extras"),
            query: HashMap::new(),
            headers: HashMap::new(),
            body: vec![],
        });
        let ebody: Value = serde_json::from_slice(&shelf.body).unwrap();
        let rows = ebody["MediaContainer"]["Metadata"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "the shelf row needs no resolve");
        let part = rows[0]["Media"][0]["Part"][0]["key"].as_str().unwrap();
        assert!(part.ends_with("/file.mpd"));
        let pid = trailer_rk(parent2).0 * 1000 + 998;
        assert_eq!(
            shim2.part(pid).status,
            404,
            "with no resolver the first byte request is refused"
        );
    }

    #[test]
    fn synthetic_movie_show_extras_nonempty_from_live_fetch() {
        // This shim's caches are its own (no store passed), so no other test's cached meta
        // for the same synthetic id can shadow this fixture's live answer.
        // Synthetic keys have no `Ident` and never populate `metas`, so the
        // live `meta()` fetch is the only way the trailer id is found.
        let backend = Arc::new(TrailerMetaBackend {
            calls: AtomicUsize::new(0),
            trailer: "dQw4w9WgXcQ".into(),
        });
        let shim = Arc::new(Shim::new(backend.clone(), Config::default()));
        // No Keys entry, no metas entry: the rug.
        assert!(shim.keys.ident(RatingKey(TMDB_FALLBACK_KEY_BASE.0 + 603)).is_none());
        assert!(shim.keys.ident(RatingKey(TMDB_SHOW_KEY_BASE.0 + 1396)).is_none());
        for rk in [RatingKey(TMDB_FALLBACK_KEY_BASE.0 + 603), RatingKey(TMDB_SHOW_KEY_BASE.0 + 1396)] {
            let candidates = shim.trailer_candidates(rk, false);
            assert_eq!(
                candidates.first().map(|c| c.youtube_id.as_str()),
                Some("dQw4w9WgXcQ"),
                "live fetch finds the id"
            );
            let extras = trailer_extras(rk, &candidates);
            assert_eq!(extras["Video"].as_array().unwrap().len(), 1);
            assert_eq!(
                extras["Video"][0]["thumb"].as_str().unwrap(),
                "https://img.youtube.com/vi/dQw4w9WgXcQ/hqdefault.jpg"
            );
            assert_eq!(
                extras["Video"][0]["key"].as_str().unwrap(),
                format!("/library/metadata/{}", trailer_rk(rk))
            );
        }
        assert!(
            backend.calls.load(Ordering::SeqCst) >= 2,
            "both kinds went to the backend live"
        );
    }

    /// **One addon trailer does not end the enrichment.** Cinemeta and Nuvio's catalogs often name
    /// exactly one trailer; TMDB's `videos` is a set, so the append now asks for it for every title
    /// and the shelf merges both — the addon's id first, TMDB's extras behind it, deduped by
    /// YouTube id. The merge reads the enrichment row the detail open already paid for, so it
    /// costs no request of its own.
    #[test]
    fn a_single_addon_trailer_is_widened_by_the_tmdb_videos() {
        let backend = Arc::new(TrailerMetaBackend {
            calls: AtomicUsize::new(0),
            trailer: "metatrailer".into(),
        });
        let shim = Arc::new(Shim::new(backend.clone(), Config::default()));
        let rk = shim.keys.key_of(&Ident::Title { type_: "movie".into(), id: "tt0133094".into() });
        // The addon's own id is in the cached set too: a merge must dedupe it, not draw it twice.
        shim.enrich.insert(
            "movie",
            "tt0133094",
            crate::shim_store::Enrichment {
                videos: Some(plx_stremio::addons_tmdb::TmdbVideos {
                    results: ["metatrailer", "tmdbvideo"]
                        .iter()
                        .map(|key| plx_stremio::addons_tmdb::TmdbVideo {
                            id: format!("v-{key}"),
                            key: (*key).into(),
                            site: "YouTube".into(),
                            name: "Trailer".into(),
                            type_: "Trailer".into(),
                        })
                        .collect(),
                }),
                ..Default::default()
            },
        );
        let ids = |alternates: bool| -> Vec<String> {
            shim.trailer_candidates(rk, alternates)
                .into_iter()
                .map(|c| c.youtube_id)
                .collect()
        };
        assert_eq!(
            ids(false),
            vec!["metatrailer".to_string(), "tmdbvideo".to_string()],
            "the detail open keeps the addon's own trailer first and adds TMDB's behind it"
        );
        let mut shelf = ids(true);
        shelf.sort();
        assert_eq!(shelf, vec!["metatrailer".to_string(), "tmdbvideo".to_string()]);
        assert_eq!(
            backend.calls.load(Ordering::SeqCst),
            1,
            "one meta read; the widened set comes from the enrichment cache, not a live details call"
        );
    }

    /// the shelf and the play-time picker both ask for trailer ids on a warm
    /// detail open. They must come from the raw TMDB videos the enrichment row already paid for,
    /// not from a second live `movie_details` call (that was ~1.5 s of `related_ms` per open).
    #[test]
    fn trailer_candidates_come_from_the_persisted_videos() {
        let backend = Arc::new(TrailerMetaBackend {
            calls: AtomicUsize::new(0),
            trailer: String::new(),
        });
        let shim = Arc::new(Shim::new(backend, Config::default()));
        let rk = shim.keys.key_of(&Ident::Title { type_: "movie".into(), id: "tt0133093".into() });
        shim.enrich.insert(
            "movie",
            "tt0133093",
            crate::shim_store::Enrichment {
                videos: Some(plx_stremio::addons_tmdb::TmdbVideos {
                    results: vec![plx_stremio::addons_tmdb::TmdbVideo {
                        id: "v1".into(),
                        key: "dQw4w9WgXcQ".into(),
                        site: "YouTube".into(),
                        name: "Trailer".into(),
                        type_: "Trailer".into(),
                    }],
                }),
                ..Default::default()
            },
        );
        // The fake backend names no trailer, so a cached video is the only possible answer.
        for alternates in [false, true] {
            let candidates = shim.trailer_candidates(rk, alternates);
            assert_eq!(
                candidates.first().map(|c| c.youtube_id.as_str()),
                Some("dQw4w9WgXcQ")
            );
        }
    }

    fn tmdb_videos_fixture(key: &str) -> plx_stremio::addons_tmdb::TmdbVideos {
        plx_stremio::addons_tmdb::TmdbVideos {
            results: vec![plx_stremio::addons_tmdb::TmdbVideo {
                id: "v1".into(),
                key: key.into(),
                site: "YouTube".into(),
                name: "Official Trailer".into(),
                type_: "Trailer".into(),
                ..Default::default()
            }],
        }
    }

    fn install_tmdb_fetch_seam(
        shim: &Shim,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    ) {
        *shim.trailers.trailer_tmdb_fetch.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(
            move |_type_: &str, _id: &str, _rk: RatingKey, _series: bool| {
                calls.fetch_add(1, Ordering::SeqCst);
                Some(Some(tmdb_videos_fixture("AAAAAAAAAAA")))
            },
        ));
    }

    /// Slice 6 A: the live TMDB fallback answer is cached per `(type, id)` —
    /// the shelf ask, the prefetch check, the warm thread and the decision
    /// read for the same title must not each pay a details call. A different
    /// title fetches its own, and a synthetic key (which can never populate
    /// the enrichment cache) caches exactly like a real one.
    #[test]
    fn trailer_tmdb_fallback_is_cached_per_title_including_synthetic_keys() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let backend = Arc::new(TrailerMetaBackend {
            calls: AtomicUsize::new(0),
            trailer: String::new(),
        });
        let shim = Arc::new(Shim::new(backend, Config::default()));
        install_tmdb_fetch_seam(&shim, calls.clone());

        let rk = shim.keys.key_of(&Ident::Title {
            type_: "movie".into(),
            id: "tt0133094".into(),
        });
        shim.metas.insert(
            "movie",
            "tt0133094",
            Arc::new(Meta {
                id: "tt0133094".into(),
                type_: "movie".into(),
                name: "No Trailer In Meta".into(),
                ..Default::default()
            }),
        );
        for alternates in [false, true, false] {
            let candidates = shim.trailer_candidates(rk, alternates);
            assert_eq!(
                candidates.first().map(|c| c.youtube_id.as_str()),
                Some("AAAAAAAAAAA"),
                "alternates={alternates}"
            );
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "three asks for one title = one live TMDB fetch"
        );

        let other = shim.keys.key_of(&Ident::Title {
            type_: "movie".into(),
            id: "tt0133095".into(),
        });
        shim.metas.insert(
            "movie",
            "tt0133095",
            Arc::new(Meta {
                id: "tt0133095".into(),
                type_: "movie".into(),
                name: "Other Title".into(),
                ..Default::default()
            }),
        );
        let _ = shim.trailer_candidates(other, true);
        assert_eq!(calls.load(Ordering::SeqCst), 2, "a different title fetches its own");

        let synthetic = RatingKey(TMDB_SHOW_KEY_BASE.0 + 1396);
        for _ in 0..2 {
            let candidates = shim.trailer_candidates(synthetic, true);
            assert_eq!(
                candidates.first().map(|c| c.youtube_id.as_str()),
                Some("AAAAAAAAAAA"),
                "synthetic key answers from its TMDB videos"
            );
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            3,
            "the synthetic title's fallback is cached too (enrichment can never hold it)"
        );
    }

    /// Slice 6 A: `/extras` builds the shelf from one candidate list and
    /// hands that same list to the prefetch — the prefetch must not re-ask
    /// `playable_candidates` (a second full pass, pre-cache a second fetch).
    #[test]
    fn prefetch_reuses_the_shelf_candidate_list() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let backend = Arc::new(TrailerMetaBackend {
            calls: AtomicUsize::new(0),
            trailer: String::new(),
        });
        let shim = Arc::new(Shim::new(backend, Config::default()));
        install_tmdb_fetch_seam(&shim, calls.clone());
        let rk = shim.keys.key_of(&Ident::Title {
            type_: "movie".into(),
            id: "tt0133094".into(),
        });
        shim.metas.insert(
            "movie",
            "tt0133094",
            Arc::new(Meta {
                id: "tt0133094".into(),
                type_: "movie".into(),
                name: "No Trailer In Meta".into(),
                ..Default::default()
            }),
        );
        let (rows, candidates) = shim.trailer_shelf_rows_counted(rk);
        assert_eq!(rows.len(), 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        shim.prefetch_trailer(rk, &candidates);
        assert_eq!(
            *shim.trailers.trailer_prefetch_lens.lock().unwrap_or_else(|e| e.into_inner()),
            vec![1],
            "prefetch received the shelf's candidate list"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "no second candidate ask (and no second TMDB fetch) for the prefetch"
        );
    }

    /// Slice 6 B: a decision for an already-published clip reuses the exact
    /// published row (one publish, identical MPD); clearing the Part maps
    /// makes the next decision publish again.
    #[test]
    fn a_second_decision_for_a_published_clip_does_not_republish() {
        let (shim, parent) = parent_with_trailer();
        let clip = trailer_rk(parent);
        let dash_part_id = clip.0 * 1000 + 998;
        let mut shim = Arc::try_unwrap(shim).ok().expect("single owner");
        shim.trailers.resolver = Box::new(FixedResolver {
            resolved: Some(dash_resolved()),
        });
        shim.probes
            .set_prober(Arc::new(|_url: &str, _deadline|{ Ok(ok_probe("mp4", "h264"))}));
        shim.set_trailer_reacher(Arc::new(|_url: &str, _at: i64, _deadline| Ok(42_000_000)));
        let shim = Arc::new(shim);

        let (row1, _, _) = shim.item_probed(clip, None).expect("first decision publishes");
        assert_eq!(
            shim.trailers.trailer_publish_count.load(Ordering::Relaxed),
            1,
            "first decision published once"
        );
        let mpd1 = shim
            .trailers.dash
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&dash_part_id)
            .cloned()
            .expect("MPD registered");
        let (row2, _, _) = shim.item_probed(clip, Some(0)).expect("second decision reuses");
        assert_eq!(row2, row1, "the reused row is byte-identical");
        assert_eq!(
            shim.trailers.trailer_publish_count.load(Ordering::Relaxed),
            1,
            "second decision did not republish"
        );
        assert_eq!(shim.part(dash_part_id).status, 200, "the MPD still serves");

        shim.trailers.dash.lock().unwrap_or_else(|e| e.into_inner()).clear();
        shim.trailers.parts.lock().unwrap_or_else(|e| e.into_inner()).clear();
        shim.trailers.rows.lock().unwrap_or_else(|e| e.into_inner()).clear();
        let (row3, _, _) = shim.item_probed(clip, None).expect("map miss publishes again");
        assert_eq!(row3, row1, "republish rebuilds the same row");
        assert_eq!(
            shim.trailers.trailer_publish_count.load(Ordering::Relaxed),
            2,
            "a map miss still publishes"
        );
        assert_eq!(
            shim.trailers.dash
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&dash_part_id)
                .cloned(),
            Some(mpd1),
            "identical MPD after republish"
        );
    }

    /// Slice 6 B: a reacher that stalls past the deadline is abandoned at
    /// the deadline — the gate answers `false` instead of waiting for the
    /// opener's own defaults.
    #[test]
    fn a_stalled_reacher_is_abandoned_at_the_deadline() {
        let (shim, _parent) = parent_with_trailer();
        shim.set_trailer_reacher(Arc::new(|_url: &str, _at: i64, _deadline| {
            std::thread::sleep(Duration::from_secs(2));
            Ok(42_000_000)
        }));
        let started = Instant::now();
        let ok = shim.trailer_tracks_reachable_with(
            "https://cdn.example/video?sig=a",
            "https://cdn.example/audio?sig=c",
            Duration::from_millis(150),
        );
        assert!(!ok, "a stalled track cannot pass the gate");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "the gate waited for the stalled opener ({}s)",
            started.elapsed().as_secs_f64()
        );
    }

    /// Every remembered-torrent warm spawns its own `p2p-warm` thread —
    /// the v0.1.2 behaviour. No dedup claim may outlive its swarm: player
    /// exit removes every torrent, so a claimed hash would skip the spawn
    /// over a closed engine and reopen the swarm only at click time.
    #[test]
    fn every_remembered_torrent_warm_spawns_its_own_thread() {
        let cfg = Config { p2p_enabled: true, ..Config::default() };
        let shim = Arc::new(Shim::new(Arc::new(crate::shim_fake::FakeBackend), cfg));
        let rk = shim.keys.key_of(&Ident::Title {
            type_: "movie".into(),
            id: "tt1254207".into(),
        });
        shim.watch_sync.watch.progress(rk, 60_000, 3_600_000, None);
        let hash = "0123456789abcdef0123456789abcdef01234567".to_string();
        shim.watch_sync.watch.set_last_stream(
            rk,
            crate::shim_store::LastStream {
                addon: "test".into(),
                info_hash: Some(hash.clone()),
                ..Default::default()
            },
        );
        assert!(shim.warm_remembered_torrent(rk), "first warm spawns");
        assert!(shim.warm_remembered_torrent(rk), "a repeat spawns again, claim-free");
        assert!(shim.warm_remembered_torrent(rk));
        assert_eq!(
            shim.torrent_warm_state.torrent_warm_spawns.load(Ordering::Relaxed),
            3,
            "one spawn per warm call, same hash or not"
        );
        shim.watch_sync.watch.set_last_stream(
            rk,
            crate::shim_store::LastStream {
                addon: "test".into(),
                info_hash: Some("fedcba9876543210fedcba9876543210fedcba98".into()),
                ..Default::default()
            },
        );
        assert!(shim.warm_remembered_torrent(rk));
        assert_eq!(
            shim.torrent_warm_state.torrent_warm_spawns.load(Ordering::Relaxed),
            4,
            "a different torrent warms its own swarm"
        );
        let _ = hash;
    }

    /// Slice 6 C: a pre-probe claimed while its probe is still in flight
    /// spawns no second thread; the decision-time probe still serialises
    /// behind the one running probe.
    #[test]
    fn repeated_preprobe_during_inflight_spawns_one_thread() {
        let shim = Arc::new(Shim::new(
            Arc::new(crate::shim_fake::FakeBackend),
            Config::default(),
        ));
        let entries = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let gate = Arc::new(Mutex::new(Some(release_rx)));
        let entered = entries.clone();
        shim.probes.set_prober(Arc::new(move |_url: &str, _deadline| {
            entered.fetch_add(1, Ordering::SeqCst);
            let rx = gate.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(rx) = rx {
                let _ = rx.recv();
            }
            Ok(ok_probe("mkv", "h264"))
        }));
        let url = "https://cdn.example/stream/file.mkv".to_string();
        assert!(shim.spawn_preprobe(url.clone(), None, url.clone()), "first claim spawns");
        let deadline = Instant::now() + Duration::from_secs(5);
        while entries.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(entries.load(Ordering::SeqCst), 1, "the probe started");
        assert!(
            shim.probes.inflight_for(&url, None, &url),
            "the in-flight window is visible"
        );
        assert!(
            !shim.spawn_preprobe(url.clone(), None, url.clone()),
            "a second pre-probe during the window spawns nothing"
        );
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(entries.load(Ordering::SeqCst), 1, "still one probe");
        let _ = release_tx.send(());
        let deadline = Instant::now() + Duration::from_secs(5);
        while shim.probes.cached_for(&url, None, &url).is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(shim.probes.cached_for(&url, None, &url).is_some(), "the probe settled");
        assert_eq!(entries.load(Ordering::SeqCst), 1);
    }

    /// Movie detail reads warm IntroDB/SkipDB in the BACKGROUND (never blocking the
    /// read, publishing nothing on it), so the play read finds settled hits instead
    /// of fetching cold. Pinned here: with both flights already held (a warm in
    /// flight), the detail read returns promptly, publishes no crowd markers, starts
    /// no second fetch, and the caches stay cold; a zero marker budget still fetches
    /// nothing. With the flights free, `warm_markers_background` claims them (the
    /// detached warm is in flight). The join/settle rules themselves are pinned in
    /// the marker caches' own tests.
    #[test]
    fn a_movie_detail_read_warms_markers_in_background_without_blocking() {
        let shim = Arc::new(Shim::new(
            Arc::new(crate::shim_fake::FakeBackend),
            Config::default(),
        ));
        let ident = Ident::Title {
            type_: "movie".into(),
            id: "tt1254207".into(),
        };
        let rk = shim.keys.key_of(&ident);
        let key = "tt1254207|None|None";

        let held_intro = shim.introdb.claim_for_test(key).expect("introdb flight free");
        let held_skip = shim.skipdb.claim_for_test(key).expect("skipdb flight free");
        let started = Instant::now();
        let (row, _, _) = shim.item_probed_warm(rk, None, true).expect("a detail row");
        assert!(started.elapsed() < Duration::from_secs(1), "the detail read never waits on the warm");
        assert!(row.get("Marker").is_none(), "a detail read publishes no crowd markers: {row}");
        assert!(shim.introdb.get(key).is_none(), "no fetch settled behind the held flight");
        assert!(shim.skipdb.get(key).is_none(), "no fetch settled behind the held flight");

        assert_eq!(shim.introdb_segments(&ident, 1_260_000, 0), None, "zero budget fetches nothing");
        assert_eq!(shim.skipdb_credits(&ident, 1_260_000, 0), None, "zero budget fetches nothing");
        assert!(shim.introdb.get(key).is_none(), "a zero-budget skip caches no miss");
        assert!(shim.skipdb.get(key).is_none(), "a zero-budget skip caches no miss");

        drop(held_intro);
        drop(held_skip);
        shim.warm_markers_background(&ident, 1_260_000);
        // Spin-poll (never sleep): on a host where the fetch fails transport in
        // well under a millisecond, the claim window is shorter than any sleep
        // granularity — yielding keeps the check inside it.
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let warming = shim.introdb.is_claimed(key)
                || shim.skipdb.is_claimed(key)
                || shim.introdb.get(key).is_some()
                || shim.skipdb.get(key).is_some();
            if warming {
                break;
            }
            assert!(Instant::now() < deadline, "the background warm claimed a marker flight");
            std::thread::yield_now();
        }

        // A seeded cache still publishes through the play-path reader, no network.
        shim.introdb.warm_sync_with(key.to_owned(), "http://unused".into(), 1_260_000, |_, _| {
            Some(crate::shim_introdb::Segments {
                intro: Some((10_000, 20_000)),
                ..Default::default()
            })
        });
        let seg = shim.introdb_segments(&ident, 1_260_000, 3_000).expect("seeded segments");
        assert_eq!(seg.intro, Some((10_000, 20_000)));
    }
}

#[cfg(test)]
mod subtitle_search_tests {
    use super::*;
    use plx_stremio::model::Subtitle;

    /// Answers the on-demand search with one English and one German candidate, and records what
    /// `(type, id)` the shim asked for.
    #[derive(Default)]
    struct SearchBackend {
        asked: Mutex<Vec<(String, String)>>,
        fail: bool,
        /// What the viewer's own installed addons carry (the automatic lane's source).
        own: Vec<Subtitle>,
    }

    impl Backend for SearchBackend {
        fn catalogs(&self) -> Vec<CatalogInfo> {
            Vec::new()
        }
        fn catalog_page(&self, _key: &str, _skip: u32, _genre: Option<&str>) -> Fetch<MetaPreview> {
            crate::shim_backend::Fetch::ok(Vec::new(), 1, 1)
        }
        fn search(&self, _query: &str) -> Vec<(CatalogInfo, Vec<MetaPreview>)> {
            Vec::new()
        }
        fn meta(&self, type_: &str, id: &str) -> Fetch<Meta> {
            Fetch::ok(vec![Meta { id: id.into(), type_: type_.into(), name: "Test Title".into(), ..Default::default() }], 1, 1)
        }
        fn streams(&self, _type_: &str, _id_: &str, _deadline: Duration, _on_batch: &mut dyn FnMut(&[Stream])) -> Vec<Stream> {
            vec![Stream { url: Some("https://example.com/f.mkv".into()), name: Some("Source".into()), ..Default::default() }]
        }
        fn subtitles(&self, _type_: &str, _id_: &str) -> Vec<Subtitle> {
            self.own.clone()
        }
        fn search_subtitles(&self, type_: &str, id: &str) -> Option<Vec<Subtitle>> {
            self.asked.lock().unwrap().push((type_.into(), id.into()));
            if self.fail {
                return None;
            }
            Some(vec![
                Subtitle {
                    id: Some("a".into()),
                    url: "https://subs.example/en.srt".into(),
                    lang: "eng".into(),
                    movie_release_name: Some("The.Matrix.1999.1080p.BluRay".into()),
                    provider: Some("OpenSubtitles".into()),
                    ..Default::default()
                },
                Subtitle {
                    id: Some("b".into()),
                    url: "https://subs.example/de.srt".into(),
                    lang: "ger".into(),
                    subtitle_file_name: Some("Matrix.german.srt".into()),
                    provider: Some("OpenSubtitles".into()),
                    ..Default::default()
                },
            ])
        }
    }

    fn request(method: &str, path: &str, query: &[(&str, &str)]) -> Request {
        Request {
            method: method.into(),
            path: path.into(),
            query: query.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect(),
            headers: HashMap::new(),
            body: Vec::new(),
        }
    }

    fn body(response: &Response) -> Value {
        serde_json::from_slice(&response.body).unwrap()
    }

    fn search_path(rk: RatingKey) -> String {
        format!("/library/metadata/{rk}/subtitles")
    }

    /// The Search page asks in a 2-letter language; the addon answers in 639-2 spellings. Only the
    /// asked language comes back, each row carrying a servable key and the release name it will be
    /// recognised by later.
    #[test]
    fn the_search_answers_the_builtin_provider_in_the_asked_language() {
        let backend = Arc::new(SearchBackend::default());
        let shim = Arc::new(Shim::new(backend.clone(), Config::default()));
        let rk = shim.keys.key_of(&Ident::Title { type_: "movie".into(), id: "tt0133093".into() });

        let response = shim.handle(&request("GET", &search_path(rk), &[("language", "en")]));
        assert_eq!(response.status, 200);
        let body = body(&response);
        let streams = body["MediaContainer"]["Stream"].as_array().unwrap();
        assert_eq!(streams.len(), 1, "the German row is on the page's other language");
        let row = &streams[0];
        assert_eq!(row["languageCode"], "eng");
        assert_eq!(row["providerTitle"], "OpenSubtitles");
        assert_eq!(row["title"], "The.Matrix.1999.1080p.BluRay");

        let key = row["key"].as_str().unwrap();
        assert!(key.starts_with("/library/streams/") && key.ends_with(".srt"), "{key}");
        let sid: i64 = key.trim_start_matches("/library/streams/").trim_end_matches(".srt").parse().unwrap();
        assert_eq!(
            shim.sub_url(sid).as_deref(),
            Some("https://subs.example/en.srt"),
            "the key's id is how the install finds the URL"
        );
        assert_eq!(
            *backend.asked.lock().unwrap(),
            vec![("movie".to_string(), "tt0133093".to_string())]
        );
    }

    /// A series is searched by the EPISODE's video id (`tt…:S:E`), which is what OpenSubtitles v3
    /// indexes; asking for the show would return the show's own subtitles, not this episode's.
    #[test]
    fn an_episode_is_searched_by_its_video_id() {
        let backend = Arc::new(SearchBackend::default());
        let shim = Arc::new(Shim::new(backend.clone(), Config::default()));
        let rk = shim.keys.key_of(&Ident::Episode {
            series: "tt0944947".into(),
            video: "tt0944947:1:1".into(),
        });
        let _ = shim.handle(&request("GET", &search_path(rk), &[("language", "eng")]));
        assert_eq!(
            *backend.asked.lock().unwrap(),
            vec![("series".to_string(), "tt0944947:1:1".to_string())]
        );
    }

    /// The `PUT` names only the key; the item's next read must list the sidecar under that
    /// release name, selected — the same shape a real PMS produces, which is what `identify`
    /// diffs and the panel then auto-selects.
    #[test]
    fn an_installed_candidate_becomes_a_selected_sidecar_of_the_item() {
        let shim = Arc::new(Shim::new(Arc::new(SearchBackend::default()), Config::default()));
        let rk = shim.keys.key_of(&Ident::Title { type_: "movie".into(), id: "tt0133093".into() });
        let found = body(&shim.handle(&request("GET", &search_path(rk), &[("language", "en")])));
        let key = found["MediaContainer"]["Stream"][0]["key"].as_str().unwrap().to_string();

        let put = shim.handle(&request("PUT", &search_path(rk), &[("key", &key)]));
        assert_eq!(put.status, 200);

        let item = body(&shim.handle(&request("GET", &format!("/library/metadata/{rk}"), &[])));
        let media = item["MediaContainer"]["Metadata"][0]["Media"].as_array().expect("a part carries the sidecars");
        let streams = media[0]["Part"][0]["Stream"].as_array().unwrap();
        let sub = streams
            .iter()
            .find(|s| s["streamType"] == 3)
            .expect("the installed subtitle is on the item");
        assert_eq!(sub["title"], "The.Matrix.1999.1080p.BluRay");
        assert_eq!(sub["languageCode"], "eng");
        assert_eq!(sub["selected"], true, "the newest install is the server's pick");
    }

    /// **The page searches what the viewer already has, too.** A language the builtin provider's
    /// answer does not carry may still be on the item from the viewer's own subtitle addons — the
    /// same set that fills "Other languages" — and the Search page must not say "none found" for
    /// a subtitle the menu beside it lists. Rows carry the answering addon's name.
    #[test]
    fn a_language_only_the_viewers_addons_carry_is_found() {
        let backend = Arc::new(SearchBackend {
            own: vec![Subtitle {
                id: Some("c".into()),
                url: "https://subs.example/id.srt".into(),
                lang: "ind".into(),
                movie_release_name: Some("The.Matrix.1999.1080p.BluRay".into()),
                provider: Some("SubDL".into()),
                ..Default::default()
            }],
            ..Default::default()
        });
        let shim = Arc::new(Shim::new(backend, Config::default()));
        let rk = shim.keys.key_of(&Ident::Title { type_: "movie".into(), id: "tt0133093".into() });

        let found = body(&shim.handle(&request("GET", &search_path(rk), &[("language", "id")])));
        let rows = found["MediaContainer"]["Stream"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "the builtin answers only English/German");
        assert_eq!(rows[0]["languageCode"], "ind");
        assert_eq!(rows[0]["providerTitle"], "SubDL");
        assert_eq!(rows[0]["title"], "The.Matrix.1999.1080p.BluRay");
    }

    /// A provider that did not answer is a fault the page offers a retry for, never "none found".
    #[test]
    fn a_provider_failure_is_a_fault_the_page_can_retry() {
        let backend = Arc::new(SearchBackend { fail: true, ..Default::default() });
        let shim = Arc::new(Shim::new(backend, Config::default()));
        let rk = shim.keys.key_of(&Ident::Title { type_: "movie".into(), id: "tt0133093".into() });
        let response = shim.handle(&request("GET", &search_path(rk), &[("language", "en")]));
        assert_eq!(response.status, 502);
    }
}


/// The host twin of the device's C-engine path: the real shim, the real `libsbengine.so` and a
/// real loopback socket. Run it with `tools/host-engine-check.sh`; it is ignored everywhere else
/// because a host without the x86-64 engine has nothing to exercise.
#[cfg(test)]
mod host_c_engine {
    use super::*;
    use plx_stremio::model::Stream;
    use std::io::{Read, Write};

    const PEERLESS_ID: &str = "tt9900001";
    const SEEDED_ID: &str = "tt9900002";
    /// No tracker, no DHT entry, no peers: the engine accepts the magnet and never learns its
    /// metadata, so `resolve_stream` sits out its whole 30 s budget before failing.
    const PEERLESS_HASH: &str = "0f1e2d3c4b5a69788796a5b4c3d2e1f001234567";

    struct OneMagnetBackend {
        magnet: String,
        id: &'static str,
    }

    impl OneMagnetBackend {
        fn peerless() -> OneMagnetBackend {
            OneMagnetBackend {
                magnet: format!("magnet:?xt=urn:btih:{PEERLESS_HASH}"),
                id: PEERLESS_ID,
            }
        }
        fn seeded(magnet: String) -> OneMagnetBackend {
            OneMagnetBackend { magnet, id: SEEDED_ID }
        }
    }

    impl Backend for OneMagnetBackend {
        fn catalogs(&self) -> Vec<CatalogInfo> {
            Vec::new()
        }
        fn catalog_page(&self, _key: &str, _skip: u32, _genre: Option<&str>) -> Fetch<MetaPreview> {
            crate::shim_backend::Fetch::ok(Vec::new(), 1, 1)
        }
        fn search(&self, _query: &str) -> Vec<(CatalogInfo, Vec<MetaPreview>)> {
            Vec::new()
        }
        fn meta(&self, type_: &str, id: &str) -> Fetch<Meta> {
            if type_ == "movie" && id == self.id {
                Fetch::ok(vec![Meta {
                    id: id.into(),
                    type_: type_.into(),
                    name: "Host Movie".into(),
                    runtime: Some("2 h".into()),
                    ..Default::default()
                }], 1, 1)
            } else {
                Fetch::ok(Vec::new(), 0, 1)
            }
        }
        fn streams(
            &self,
            _type_: &str,
            _id: &str,
            _deadline: Duration,
            _on_batch: &mut dyn FnMut(&[Stream]),
        ) -> Vec<Stream> {
            vec![Stream {
                url: Some(self.magnet.clone()),
                name: Some("Torrentio\n1080p".into()),
                addon_name: "Torrentio".into(),
                addon_id: "torrentio".into(),
                ..Default::default()
            }]
        }
        fn subtitles(&self, _type_: &str, _id: &str) -> Vec<plx_stremio::model::Subtitle> {
            Vec::new()
        }
    }

    fn host_engine_enabled() -> bool {
        std::env::var_os("PLX_HOST_ENGINE_CHECK").as_deref() == Some(std::ffi::OsStr::new("1"))
    }

    fn start_host_engine() {
        assert!(
            plx_stremio::sbengine::available(),
            "libsbengine.so did not load; point PLXNATIVE_APP_DIR at build/sbengine-host"
        );
        let root = std::env::temp_dir().join(format!("nuvio-host-engine-{}", std::process::id()));
        let (state, cache) = (root.join("state"), root.join("cache"));
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&cache).unwrap();
        assert!(
            plx_stremio::sbengine::start_engine(
                state.to_str().unwrap(),
                cache.to_str().unwrap()
            ),
            "the host engine refused to start"
        );
    }

    fn host_shim(backend: OneMagnetBackend, id: &str) -> (crate::shim_core::Handle, RatingKey) {
        let cfg = Config {
            p2p_enabled: true,
            // Only the marker that torrents are on; the engine serves its own URL and this
            // address is never dialled.
            torrent_server: Some("http://127.0.0.1:1".into()),
            ..Config::default()
        };
        let handle = crate::shim_core::start(Arc::new(backend), cfg, 0).expect("bind loopback");
        let rk = handle.shim.keys.key_of(&Ident::Title {
            type_: "movie".into(),
            id: id.into(),
        });
        (handle, rk)
    }

    struct HttpReply {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl HttpReply {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.as_str())
        }
    }

    fn http_get(host: &str, port: u16, target: &str, range: Option<&str>, wait: Duration) -> HttpReply {
        let mut sock = std::net::TcpStream::connect((host, port)).expect("connect");
        sock.set_read_timeout(Some(wait)).unwrap();
        let mut request = format!(
            "GET {target} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n"
        );
        if let Some(r) = range {
            request.push_str(&format!("Range: {r}\r\n"));
        }
        request.push_str("\r\n");
        sock.write_all(request.as_bytes()).unwrap();
        let mut raw = Vec::new();
        sock.read_to_end(&mut raw).unwrap();
        let split = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("a complete HTTP response");
        let head = std::str::from_utf8(&raw[..split]).unwrap();
        let mut lines = head.split("\r\n");
        let status = lines
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse().ok())
            .expect("an HTTP status");
        let headers = lines
            .filter_map(|l| l.split_once(':'))
            .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
            .collect();
        HttpReply { status, headers, body: raw[split + 4..].to_vec() }
    }

    fn http_get_url(url: &str, range: Option<&str>, wait: Duration) -> HttpReply {
        let rest = url.strip_prefix("http://").expect("a plaintext engine URL");
        let (authority, target) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        let (host, port) = authority.rsplit_once(':').expect("host:port");
        http_get(host, port.parse().expect("a port"), target, range, wait)
    }

    #[test]
    #[ignore = "host-only: needs a host libsbengine.so (tools/host-engine-check.sh)"]
    fn host_c_engine_keeps_the_decision_silent_past_the_media_budget() {
        if !host_engine_enabled() {
            panic!("missing prerequisite PLX_HOST_ENGINE_CHECK=1: host-only test needs a host libsbengine.so (run tools/host-engine-check.sh)");
        }
        start_host_engine();
        let (handle, rk) = host_shim(OneMagnetBackend::peerless(), PEERLESS_ID);

        let started = Instant::now();
        let reply = http_get(
            "127.0.0.1",
            handle.port,
            &format!("/video/:/transcode/universal/decision?path=/library/metadata/{rk}"),
            None,
            Duration::from_secs(90),
        );
        let elapsed = started.elapsed();

        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        let container = &body["MediaContainer"];
        // The peerless magnet never resolves, so the answer is a refusal — but it ARRIVES, after
        // the engine's 30 s metadata budget. The old client capped this at the 15 s media stall
        // budget and gave up first, which is the first-play "playback failed" this test guards.
        assert_eq!(container["generalDecisionCode"], 2000, "{body}");
        assert!(
            container["transcodeDecisionText"]
                .as_str()
                .is_some_and(|t| t.contains("could not be opened")),
            "{body}"
        );
        assert_eq!(
            plx_stremio::sbengine::active_hash().as_deref(),
            Some(PEERLESS_HASH),
            "the engine never adopted the magnet"
        );
        println!("host C engine held /decision for {elapsed:?} and then answered");
    }

    /// The first-try playback the release gate is about: one `/decision` request, no retry, a
    /// directplay verdict, and the player's Part URL serving the seeded file's own bytes through
    /// the engine. `tools/host-engine-check.sh` starts the loopback seeder and sets both env vars.
    #[test]
    #[ignore = "host-only: needs a host libsbengine.so and a loopback seeder (tools/host-engine-check.sh)"]
    fn host_torrent_plays_on_first_try() {
        if !host_engine_enabled() {
            panic!("missing prerequisite PLX_HOST_ENGINE_CHECK=1: host-only test needs a host libsbengine.so (run tools/host-engine-check.sh)");
        }
        let (Ok(magnet), Ok(payload_path)) = (
            std::env::var("PLX_HOST_TORRENT_MAGNET"),
            std::env::var("PLX_HOST_TORRENT_FILE"),
        ) else {
            panic!("missing prerequisite PLX_HOST_TORRENT_MAGNET / PLX_HOST_TORRENT_FILE: host-only test needs a loopback seeder (run tools/host-engine-check.sh)");
        };
        let payload = std::fs::read(payload_path).expect("the seeded payload");
        assert!(!payload.is_empty(), "the seeded payload is empty");
        start_host_engine();
        let (handle, rk) = host_shim(OneMagnetBackend::seeded(magnet), SEEDED_ID);

        // Exactly one decision request, by construction: no retry can hide a cold-start failure.
        let started = Instant::now();
        let reply = http_get(
            "127.0.0.1",
            handle.port,
            &format!("/video/:/transcode/universal/decision?path=/library/metadata/{rk}&mediaIndex=0"),
            None,
            Duration::from_secs(90),
        );
        let decision_wait = started.elapsed();
        assert_eq!(reply.status, 200, "the decision answered {}", reply.status);
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        let container = &body["MediaContainer"];
        assert_eq!(
            container["generalDecisionCode"],
            1000,
            "{body} engine stats {:?}",
            plx_stremio::sbengine::stats()
        );
        let media = &container["Metadata"][0]["Media"][0];
        assert_eq!(media["Part"][0]["decision"], "directplay", "{body}");
        let part_key = media["Part"][0]["key"]
            .as_str()
            .expect("the Part key the player opens")
            .to_string();

        let part = http_get("127.0.0.1", handle.port, &part_key, None, Duration::from_secs(30));
        assert_eq!(part.status, 302, "the Part must hand the player the engine URL");
        let location = part.header("location").expect("a Location header").to_string();
        assert!(location.starts_with("http://127.0.0.1:"), "{location}");

        let served = http_get_url(&location, Some("bytes=0-262143"), Duration::from_secs(90));
        assert!(
            served.status == 200 || served.status == 206,
            "the engine answered {} for the stream",
            served.status
        );
        assert!(!served.body.is_empty(), "the engine served no bytes");
        let n = served.body.len().min(payload.len());
        assert_eq!(
            &served.body[..n],
            &payload[..n],
            "the engine served bytes that are not the seeded file"
        );
        assert!(
            served.body.len() >= 256 * 1024 || served.body.len() == payload.len(),
            "only {} bytes were served",
            served.body.len()
        );
        println!(
            "first decision directplayed in {decision_wait:?}; {} bytes from the engine match the seeded file",
            served.body.len()
        );
    }
}

#[cfg(test)]
mod compatibility_surface_tests {
    use super::*;

    /// A small catalog with one series and two movies. No streams: every route under test here
    /// answers from meta/watch state and must not wait on an addon fan-out.
    struct CatalogBackend;

    impl Backend for CatalogBackend {
        fn catalogs(&self) -> Vec<CatalogInfo> {
            vec![CatalogInfo {
                key: "test/movie/top".into(),
                title: "Top".into(),
                type_: "movie".into(),
                genres: Vec::new(),
            }]
        }
        fn catalog_page(
            &self,
            _key: &str,
            skip: u32,
            _genre: Option<&str>,
        ) -> Fetch<MetaPreview> {
            let all = ["Watched One", "Unwatched Two"]
                .into_iter()
                .enumerate()
                .map(|(n, name)| MetaPreview {
                    id: format!("tt100000{n}"),
                    type_: "movie".into(),
                    name: name.into(),
                    ..Default::default()
                })
                .collect::<Vec<_>>();
            Fetch::ok(all.into_iter().skip(skip as usize).collect(), 1, 1)
        }
        fn search(&self, query: &str) -> Vec<(CatalogInfo, Vec<MetaPreview>)> {
            if query != "film" {
                return Vec::new();
            }
            let rows = ["Film A", "Film B", "Film C"]
                .into_iter()
                .enumerate()
                .map(|(n, name)| MetaPreview {
                    id: format!("tt200000{n}"),
                    type_: "movie".into(),
                    name: name.into(),
                    ..Default::default()
                })
                .collect();
            vec![(self.catalogs().remove(0), rows)]
        }
        fn meta(&self, type_: &str, id: &str) -> Fetch<Meta> {
            if type_ == "series" && id == "show-1" {
                let videos = (1..=3)
                    .map(|n| Video {
                        id: format!("show-1:1:{n}"),
                        title: Some(format!("Episode {n}")),
                        season: Some(1),
                        episode: Some(n),
                        ..Default::default()
                    })
                    .collect();
                return Fetch::ok(vec![Meta {
                    id: id.into(),
                    type_: type_.into(),
                    name: "Test Show".into(),
                    videos,
                    runtime: Some("45 min".into()),
                    ..Default::default()
                }], 1, 1);
            }
            Fetch::ok(Vec::new(), 0, 1)
        }
        fn streams(
            &self,
            _type_: &str,
            _id: &str,
            _deadline: Duration,
            _on_batch: &mut dyn FnMut(&[Stream]),
        ) -> Vec<Stream> {
            Vec::new()
        }
        fn subtitles(&self, _type_: &str, _id: &str) -> Vec<plx_stremio::model::Subtitle> {
            Vec::new()
        }
    }

    fn shim() -> Arc<Shim> {
        Arc::new(Shim::new(Arc::new(CatalogBackend), Config::default()))
    }

    /// The watch table is process-wide in tests. Undo what a test seeds so the Continue Watching
    /// tests that count rows cannot inherit it.
    struct ClearResume(Arc<Shim>, RatingKey);
    impl Drop for ClearResume {
        fn drop(&mut self) {
            self.0.watch_sync.watch.clear_progress(self.1);
        }
    }
    struct Unwatch(Arc<Shim>, RatingKey);
    impl Drop for Unwatch {
        fn drop(&mut self) {
            self.0.watch_sync.watch.scrobble(self.1, false);
        }
    }

    /// Build the same split `Request` the HTTP server hands `Shim::route`: a path WITHOUT its
    /// query, with the query parsed into the map `q()` reads.
    fn request(method: &str, target: &str, headers: Vec<(&str, &str)>) -> Request {
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        Request {
            method: method.into(),
            path: path.into(),
            query: query
                .split('&')
                .filter(|part| !part.is_empty())
                .filter_map(|part| {
                    let (key, value) = part.split_once('=')?;
                    Some((key.into(), value.into()))
                })
                .collect(),
            // The real server lower-cases header names; mirror that here or `q_or_header` cannot
            // see a paging header.
            headers: headers
                .into_iter()
                .map(|(k, v)| (k.to_ascii_lowercase(), v.into()))
                .collect(),
            body: Vec::new(),
        }
    }

    fn get(shim: &Arc<Shim>, target: &str, headers: Vec<(&str, &str)>) -> Value {
        let response = shim.handle(&request("GET", target, headers));
        let body: Value = serde_json::from_slice(&response.body).unwrap();
        body["MediaContainer"].clone()
    }

    #[test]
    fn a_show_detail_publishes_the_resumed_episode_as_on_deck() {
        let _watch_rows = watch_rows_serial();
        let shim = shim();
        let show_rk = shim.keys.key_of(&Ident::Title {
            type_: "series".into(),
            id: "show-1".into(),
        });
        let ep_rk = shim.episode_key("show-1", "show-1:1:2");
        shim.watch_sync.watch.progress(
            ep_rk,
            120_000,
            2_700_000,
            Some(json!({"ratingKey": ep_rk.to_string()})),
        );
        let _clean = ClearResume(Arc::clone(&shim), ep_rk);
        let mc = get(&shim, &format!("/library/metadata/{show_rk}"), Vec::new());
        assert_eq!(
            mc["Metadata"][0]["OnDeck"]["Metadata"]["ratingKey"],
            ep_rk.to_string(),
            "a resumed show must open on that episode"
        );
        assert_eq!(mc["Metadata"][0]["OnDeck"]["Metadata"]["parentIndex"], 1);
        assert_eq!(mc["Metadata"][0]["OnDeck"]["Metadata"]["index"], 2);
    }

    #[test]
    fn a_show_keyed_queue_selects_the_requested_episode_with_its_predecessors() {
        let _watch_rows = watch_rows_serial();
        let shim = shim();
        let show_rk = shim.keys.key_of(&Ident::Title {
            type_: "series".into(),
            id: "show-1".into(),
        });
        let ep_rk = shim.episode_key("show-1", "show-1:1:2");
        let response = shim.handle(&request(
            "POST",
            &format!(
                "/playQueues?type=video&uri=server://nuvionative-pmsshim-0001/library/metadata/{show_rk}&key=/library/metadata/{ep_rk}&shuffle=0&repeat=0"
            ),
            Vec::new(),
        ));
        let mc: Value = serde_json::from_slice(&response.body).unwrap();
        let mc = mc["MediaContainer"].clone();
        assert_eq!(mc["playQueueTotalCount"], 3);
        assert_eq!(mc["playQueueSelectedItemID"], 2);
        assert_eq!(mc["playQueueSelectedItemOffset"], 1);
        assert_eq!(mc["Metadata"][0]["playQueueItemID"], 1);
        assert_eq!(mc["Metadata"][1]["ratingKey"], ep_rk.to_string());
        assert_eq!(
            mc["Metadata"][1]["grandparentGuid"],
            "nuvio://show/show-1"
        );

        let window = get(&shim, "/playQueues/1?center=2&window=50&includeBefore=1", Vec::new());
        assert_eq!(window["playQueueID"], 1);
        assert!(window["Metadata"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["playQueueItemID"] == 1), "the window must carry the predecessor");
    }

    #[test]
    fn a_typed_search_page_echoes_the_offset_the_tail_reader_checks() {
        let _watch_rows = watch_rows_serial();
        let shim = shim();
        let mc = get(
            &shim,
            // The client sends `limit = start + size` (plex/hubs.rs::typed_search_path).
            "/library/search?query=film&searchTypes=movies&limit=4",
            vec![
                ("X-Plex-Container-Start", "2"),
                ("X-Plex-Container-Size", "2"),
            ],
        );
        assert_eq!(mc["offset"], 2, "a missing offset makes the client retry forever");
        assert_eq!(mc["totalSize"], 3);
        assert_eq!(mc["SearchResult"].as_array().unwrap().len(), 1);
        assert_eq!(mc["SearchResult"][0]["Metadata"]["title"], "Film C");
    }

    #[test]
    fn the_a_z_rail_uses_a_filtered_title_sorted_catalog_and_offset_keys() {
        let _watch_rows = watch_rows_serial();
        let shim = shim();
        let mc = get(&shim, "/library/sections/1/firstCharacter", Vec::new());
        let dirs = mc["Directory"].as_array().unwrap();
        assert!(!dirs.is_empty());
        assert!(dirs.iter().all(|d| d["size"].as_u64().unwrap_or(0) > 0));
        assert!(dirs.iter().all(|d| {
            let key = d["key"].as_str().unwrap_or("");
            !key.contains("firstCharacter=") && key.contains("X-Plex-Container-Start=")
        }));
        assert!(dirs.iter().any(|d| d["key"].as_str().unwrap_or("").contains("sort=titleSort")));
    }

    #[test]
    fn the_notifications_feed_is_parked_with_a_4xx_not_an_empty_200() {
        let _watch_rows = watch_rows_serial();
        let shim = shim();
        let response = shim.handle(&request(
            "GET",
            "/:/eventsource/notifications?filters=playing%2Ctimeline",
            Vec::new(),
        ));
        assert_eq!(
            response.status, 404,
            "an empty 200 makes the client reconnect with backoff forever; a 4xx parks it"
        );
    }

    #[test]
    fn the_advertised_unwatched_filter_actually_narrows_the_grid() {
        let _watch_rows = watch_rows_serial();
        let shim = shim();
        let watched_rk = shim.keys.key_of(&Ident::Title {
            type_: "movie".into(),
            id: "tt1000000".into(),
        });
        shim.watch_sync.watch.scrobble(watched_rk, true);
        let _clean = Unwatch(Arc::clone(&shim), watched_rk);
        let mc = get(&shim, "/library/sections/1/all?unwatched=1", Vec::new());
        assert_eq!(mc["totalSize"], 1);
        assert_eq!(mc["Metadata"].as_array().unwrap().len(), 1);
        let other_rk = shim.keys.key_of(&Ident::Title {
            type_: "movie".into(),
            id: "tt1000001".into(),
        });
        assert_eq!(mc["Metadata"][0]["ratingKey"], other_rk.to_string());
    }
}

#[cfg(test)]
mod watch_pull_window_tests {
    use super::Shim;

    /// A relaunch shortly after a successful pull skips the account RPC; a longer gap re-pulls.
    #[test]
    fn the_account_watch_pull_has_a_bounded_relaunch_window() {
        let ttl = super::WATCH_PULL_TTL.as_secs() as i64;
        assert!(Shim::watch_pull_due(1000, None, ttl), "a missing stamp is always due");
        assert!(!Shim::watch_pull_due(1000 + ttl - 1, Some(1000), ttl));
        assert!(Shim::watch_pull_due(1000 + ttl, Some(1000), ttl));
        // Deliberately reversed from the old pin: a future stamp used to suppress pulls until
        // this clock caught up to it, however far out it sat. It is due instead — the pull is
        // the only way the window ever re-stamps to a sane value.
        assert!(Shim::watch_pull_due(1000, Some(1000 + ttl), ttl), "a future stamp is due");
        assert!(Shim::watch_pull_due(1000, Some(i64::MAX / 2), ttl), "an absurd future stamp is due");
        assert_eq!(Shim::watch_pull_stamp_key(3), "account_watch_pulled_at:3");
    }

    /// Inbound stamps are clamped to seven days ahead of this TV's clock: a plausible
    /// ahead-clock stamp (the store tests pin stamps a few hours out landing intact) passes
    /// through at face value, an absurd one stops there instead of flooring tombstones years
    /// out, and past stamps are never moved.
    #[test]
    fn an_inbound_pull_stamp_is_clamped_seven_days_out() {
        let now = 1_700_000_000;
        assert_eq!(super::MAX_PULL_STAMP_SKEW_SECS, 7 * 24 * 60 * 60);
        assert_eq!(Shim::clamp_pull_stamp(now - 3600, now), now - 3600, "a past stamp is untouched");
        assert_eq!(Shim::clamp_pull_stamp(now + 10_000, now), now + 10_000, "a plausible ahead-clock stamp passes through");
        assert_eq!(
            Shim::clamp_pull_stamp(now + 30 * 24 * 3600, now),
            now + super::MAX_PULL_STAMP_SKEW_SECS,
            "a stamp a month out clamps to the skew bound"
        );
        assert_eq!(
            Shim::clamp_pull_stamp(i64::MAX / 1000, now),
            now + super::MAX_PULL_STAMP_SKEW_SECS,
            "a garbage stamp clamps instead of overflowing"
        );
    }
}

#[cfg(test)]
mod synthetic_continue_watching_seed_tests {
    use super::*;

    fn armed() -> Config {
        Config {
            synthetic: true,
            seed_synthetic_continue_watching: true,
            ..Default::default()
        }
    }

    /// A shim whose meta cache already answers every seeded id, so the seed builds its
    /// row snapshots without the network: the same cache `row()` reads before fetching.
    fn shim_with_seed_metas() -> Arc<Shim> {
        let shim = Arc::new(Shim::new(
            Arc::new(crate::shim_fake::FakeBackend),
            armed(),
        ));
        for (id, name) in [
            ("tt0133093", "The Matrix"),
            ("tt0110912", "Pulp Fiction"),
            ("tt0468569", "The Dark Knight"),
            ("tt0109830", "Forrest Gump"),
        ] {
            shim.metas.insert(
                "movie",
                id,
                Arc::new(Meta {
                    id: id.into(),
                    type_: "movie".into(),
                    name: name.into(),
                    poster: Some(format!("https://poster.example/{id}.jpg")),
                    background: Some(format!("https://poster.example/{id}-bg.jpg")),
                    logo: Some(format!("https://poster.example/{id}-logo.jpg")),
                    ..Default::default()
                }),
            );
        }
        for (series, name, eps) in [
            ("tt0903747", "Breaking Bad", vec![(1u32, 1u32, "Pilot"), (1, 2, "Cat Dip")]),
            ("tt0944947", "Game of Thrones", vec![(1, 1, "Winter Is Coming")]),
            ("tt4574334", "Stranger Things", vec![(1, 1, "Chapter One")]),
            ("tt7366338", "Chernobyl", vec![(1, 1, "Secrets")]),
        ] {
            shim.metas.insert(
                "series",
                series,
                Arc::new(Meta {
                    id: series.into(),
                    type_: "series".into(),
                    name: name.into(),
                    poster: Some(format!("https://poster.example/{series}.jpg")),
                    background: Some(format!("https://poster.example/{series}-bg.jpg")),
                    logo: Some(format!("https://poster.example/{series}-logo.jpg")),
                    videos: eps
                        .into_iter()
                        .map(|(season, episode, title)| Video {
                            id: format!("{series}:{season}:{episode}"),
                            title: Some(title.into()),
                            season: Some(season),
                            episode: Some(episode),
                            ..Default::default()
                        })
                        .collect(),
                    ..Default::default()
                }),
            );
        }
        shim
    }

    /// The ratingKeys the seed interns, so the test can leave the shared store clean.
    fn seeded_keys(shim: &Shim) -> Vec<RatingKey> {
        let mut keys = Vec::new();
        for entry in SYNTHETIC_CONTINUE_WATCHING_SEED {
            match entry {
                SyntheticContinueWatchingSeed::Movie { id, .. } => {
                    keys.push(shim.keys.key_of(&Ident::Title {
                        type_: "movie".into(),
                        id: (*id).into(),
                    }));
                }
                SyntheticContinueWatchingSeed::Episode { series, season, episode, .. } => {
                    keys.push(shim.episode_key(series, &format!("{series}:{season}:{episode}")));
                }
            }
        }
        keys
    }

    struct Clean(Arc<Shim>, Vec<RatingKey>);
    impl Drop for Clean {
        fn drop(&mut self) {
            for rk in &self.1 {
                self.0.watch_sync.watch.scrobble(*rk, false);
            }
        }
    }

    /// The seed is synthetic-boot-only: neither flag alone (or absent) may write a
    /// resume point into any store.
    #[test]
    fn seeding_requires_the_synthetic_seed_gate() {
        let _serial = watch_rows_serial();
        for cfg in [
            Config { synthetic: false, seed_synthetic_continue_watching: true, ..Default::default() },
            Config { synthetic: true, seed_synthetic_continue_watching: false, ..Default::default() },
            Config::default(),
        ] {
            let shim = Arc::new(Shim::new(Arc::new(crate::shim_fake::FakeBackend), cfg));
            assert_eq!(shim.seed_synthetic_continue_watching(), 0);
            assert!(shim.watch_sync.watch.in_progress().is_empty(), "a refused seed wrote progress");
        }
    }

    /// Nine seeded resume points paint eight distinct cards (the two Breaking Bad
    /// episodes group to one), every point mid-progress and never watched, stamps
    /// strictly staggered — and a second seed over the same store is a no-op.
    #[test]
    fn the_seed_paints_eight_grouped_cards_once_and_never_watched() {
        let _serial = watch_rows_serial();
        let shim = shim_with_seed_metas();
        let keys = seeded_keys(&shim);
        let _clean = Clean(Arc::clone(&shim), keys);

        assert_eq!(
            shim.seed_synthetic_continue_watching(),
            SYNTHETIC_CONTINUE_WATCHING_SEED.len(),
        );
        assert_eq!(shim.content_generation(), 1, "a landed seed bumps Home's re-read once");

        let points = shim.watch_sync.watch.in_progress();
        assert_eq!(points.len(), SYNTHETIC_CONTINUE_WATCHING_SEED.len());
        for (_, w, _) in &points {
            assert!(w.offset_ms > 0 && w.duration_ms > 0, "seeded point needs a position");
            assert!(
                w.offset_ms * 10 < w.duration_ms * 9,
                "seeded point at {} of {} must stay short of watched",
                w.offset_ms, w.duration_ms,
            );
            assert_eq!(w.view_count, 0, "a seeded resume point is not a viewing");
        }
        let stamps: Vec<i64> = points.iter().map(|(_, w, _)| w.last_viewed_at).collect();
        assert!(
            stamps.windows(2).all(|pair| pair[0] > pair[1]),
            "stamps must stagger newest-first: {stamps:?}",
        );

        let cards = shim.continue_rows(None);
        assert_eq!(cards.len(), 8, "9 resume points must paint 8 cards");
        let distinct: std::collections::HashSet<&str> = cards
            .iter()
            .map(|c| c["ratingKey"].as_str().expect("card key"))
            .collect();
        assert_eq!(distinct.len(), 8, "cards must be distinct items");
        let breaking_bad = cards
            .iter()
            .filter(|c| c["grandparentTitle"] == "Breaking Bad")
            .count();
        assert_eq!(breaking_bad, 1, "two episodes of one show group to its newest card");

        assert_eq!(shim.seed_synthetic_continue_watching(), 0, "reseeding must be a no-op");
        assert_eq!(shim.watch_sync.watch.in_progress().len(), points.len());
        assert_eq!(shim.continue_rows(None).len(), 8);
        assert_eq!(shim.content_generation(), 1, "a refused reseed must not repaint Home");
    }
}


#[derive(Clone, Copy)]
struct AllowAny;
impl plx_net::range_io::UrlAuthorizer for AllowAny {
    fn allows(_: &str) -> bool { true }
}

struct CurlSourceReader {
    source: Box<plx_net::range_io::CurlSource<AllowAny>>,
    remaining: Option<u64>,
}
// The reader owns its libcurl source exclusively; no concurrent use.
unsafe impl Send for CurlSourceReader {}
impl std::io::Read for CurlSourceReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.remaining == Some(0) || buf.is_empty() { return Ok(0); }
        let want = match self.remaining {
            Some(remaining) => buf.len().min(usize::try_from(remaining).unwrap_or(usize::MAX)),
            None => buf.len(),
        };
        let n = self.source.read(&mut buf[..want]);
        if n < 0 { return Err(std::io::Error::other("upstream stream failed")); }
        let n = n as usize;
        if let Some(remaining) = self.remaining.as_mut() { *remaining = remaining.saturating_sub(n as u64); }
        Ok(n)
    }
}

pub(crate) fn proxy_headers_request(headers: Option<&serde_json::Value>) -> Vec<String> {
    headers
        .and_then(|h| h.get("request"))
        .and_then(|v| v.as_object())
        .map(|obj|{ obj.iter().filter_map(|(k, v)| {
            let value = match v { serde_json::Value::String(s) => s.clone(), other => other.to_string() };
            if k.trim().is_empty() || value.contains(['\r','\n']) || k.contains(['\r','\n']) { None } else { Some(format!("{k}: {value}")) }
        }).collect()})
        .unwrap_or_default()
}

fn proxy_headers_response(headers: Option<&serde_json::Value>) -> Option<Vec<(String,String)>> {
    headers.and_then(|h| h.get("response")).and_then(|v| v.as_object()).map(|obj| {
        obj.iter().filter_map(|(k,v)| {
            let value = match v { serde_json::Value::String(s) => s.clone(), other => other.to_string() };
            let lower = k.to_ascii_lowercase();
            let transport = ["connection", "content-length", "transfer-encoding", "location", "content-range", "accept-ranges"];
            if k.trim().is_empty() || transport.contains(&lower.as_str()) || value.contains(['\r','\n']) || k.contains(['\r','\n']) { None } else { Some((k.clone(), value)) }
        }).collect()
    })
}

pub(crate) fn range_start(range: &str) -> Option<i64> {
    let raw = range.trim().strip_prefix("bytes=")?.split(',').next()?.trim();
    raw.split_once('-')?.0.trim().parse().ok().filter(|start| *start >= 0)
}

pub(crate) fn range_end(range: &str) -> Option<i64> {
    let raw = range.trim().strip_prefix("bytes=")?.split(',').next()?.trim();
    let (start, end) = raw.split_once('-')?;
    if start.trim().is_empty() { return None; }
    end.trim().parse().ok()
}

pub(crate) fn proxy_stream(
    url: &str,
    range_from: i64,
    range_end: Option<i64>,
    request_headers: Vec<String>,
    response_headers: Option<Vec<(String,String)>>,
) -> Response {
    match plx_net::range_io::CurlSource::<AllowAny>::open_with_headers(url, range_from, &request_headers) {
        Ok(source) => {
            let remaining = range_end.and_then(|end| {
                end.checked_sub(range_from).and_then(|n| n.checked_add(1)).and_then(|n| u64::try_from(n).ok())
            });
            let range_requested = range_from > 0 || remaining.is_some();
            let status = if range_requested { 206 } else { source.status() as u16 };
            let content_range = range_requested.then(|| source.content_range_limited(remaining)).flatten();
            let mut headers = response_headers.unwrap_or_default();
            headers.push(("Accept-Ranges".into(), "bytes".into()));
            if let Some(content_range) = content_range { headers.push(("Content-Range".into(), content_range)); }
            Response::stream(status, "application/octet-stream", headers, Box::new(CurlSourceReader { source, remaining }))
        }
        Err(_) => Response::bytes(502, "text/plain", b"proxy stream failed".to_vec()),
    }
}

#[cfg(test)]
mod proxy_headers_tests {
    use super::*;
    use plx_stremio::model::StreamBehaviorHints;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;

    #[test]
    fn proxy_headers_end_to_end_local_server_range_headers_and_streaming() {
        let _ = plx_net::net::global_init();
        assert!(plx_net::range_io::available(), "host libcurl must be available for this transport test");

        let upstream = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let upstream_port = upstream.local_addr().unwrap().port();
        let (upstream_tx, upstream_rx) = mpsc::channel::<String>();
        let upstream_thread = thread::spawn(move || {
            let (mut socket, _) = upstream.accept().unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut request = Vec::new();
            let mut buf = [0u8; 4096];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = socket.read(&mut buf).unwrap();
                assert!(n > 0, "upstream request ended before headers");
                request.extend_from_slice(&buf[..n]);
            }
            let request_text = String::from_utf8_lossy(&request).into_owned();
            let range_start = request_text.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("range")
                    .then(||{ value.trim().strip_prefix("bytes=").unwrap_or("0").split('-').next().unwrap_or("0").parse::<usize>().ok()})
                    .flatten()
            }).unwrap_or(0);
            let media = b"abcdef";
            let payload = &media[range_start.min(media.len())..];
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nAccept-Ranges: bytes\r\nX-Upstream: kept-by-origin\r\n\r\n",
                payload.len(), range_start, media.len().saturating_sub(1).max(range_start), media.len()
            );
            socket.write_all(head.as_bytes()).unwrap();
            socket.write_all(payload).unwrap();
            socket.flush().unwrap();
            upstream_tx.send(request_text).unwrap();
        });

        let shim = Arc::new(Shim::new(Arc::new(crate::shim_fake::FakeBackend), Config::default()));
        let rk = shim.keys.key_of(&Ident::Title { type_: "movie".into(), id: "tt1254207".into() });
        let stream = Stream {
            url: Some(format!("http://127.0.0.1:{upstream_port}/media")),
            behavior_hints: StreamBehaviorHints {
                proxy_headers: Some(json!({
                    "request": { "X-Proxy-Token": "addon-token", "Range": "bytes=0-", "Host": "not-origin" },
                    "response": { "X-Addon-Response": "from-addon", "Content-Length": "999", "Content-Range": "bytes 0-0/1", "Connection": "close" }
                })),
                ..Default::default()
            },
            ..Default::default()
        };
        shim.stream_state.streams.lock().unwrap().insert(rk, Arc::new(StreamSlot {
            started: Instant::now(),
            state: Mutex::new(SlotState { streams: vec![stream], done: true, ..Default::default() }),
            cv: Condvar::new(),
        }));
        let request = Request {
            method: "GET".into(),
            path: format!("/library/parts/{}/file", rk.0 * PART_STRIDE),
            query: HashMap::new(),
            headers: HashMap::from([("range".into(), "bytes=1-3".into())]),
            body: Vec::new(),
        };
        let mut response = shim.handle(&request);
        assert_eq!(response.status, 206);
        assert_eq!(response.content_type, "application/octet-stream");
        assert!(response.body.is_empty());
        assert!(response.content_length.is_none(), "streaming proxy must not claim a buffered length");
        let header = |name: &str|{ response.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.clone())};
        assert_eq!(header("Content-Range").as_deref(), Some("bytes 1-3/6"));
        assert_eq!(header("Accept-Ranges").as_deref(), Some("bytes"));
        assert_eq!(header("X-Addon-Response").as_deref(), Some("from-addon"));
        assert!(header("Content-Length").is_none());
        assert!(header("Connection").is_none());
        let mut body = Vec::new();
        response.stream.take().expect("streaming body").read_to_end(&mut body).unwrap();
        assert_eq!(body, b"bcd");

        let upstream_request = upstream_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let request_header = |name: &str|{ upstream_request.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name).then(|| value.trim().to_string())
        })};
        assert_eq!(request_header("x-proxy-token").as_deref(), Some("addon-token"));
        assert_eq!(request_header("host").as_deref(), Some(format!("127.0.0.1:{upstream_port}").as_str()));
        assert_eq!(request_header("range").as_deref(), Some("bytes=1-"), "app Range is applied by CurlSource; addon request.Range cannot override it");
        upstream_thread.join().unwrap();
    }

    #[test]
    fn ordinary_part_stays_redirect_without_proxy_headers() {
        let shim = Arc::new(Shim::new(Arc::new(crate::shim_fake::FakeBackend), Config::default()));
        let rk = shim.keys.key_of(&Ident::Title { type_: "movie".into(), id: "tt1254207".into() });
        shim.stream_state.streams.lock().unwrap().insert(rk, Arc::new(StreamSlot {
            started: Instant::now(),
            state: Mutex::new(SlotState { streams: vec![Stream { url: Some("https://example.invalid/a.mkv".into()), ..Default::default() }], done: true, ..Default::default() }),
            cv: Condvar::new(),
        }));
        let request = Request { method: "GET".into(), path: format!("/library/parts/{}/file", rk.0 * PART_STRIDE), query: HashMap::new(), headers: HashMap::new(), body: Vec::new() };
        let response = shim.handle(&request);
        assert_eq!(response.status, 302);
        assert!(response.stream.is_none());
    }
}

#[cfg(test)]
mod shim_shutdown_sign_out_tests {
    use super::*;

    #[test]
    fn sign_out_is_a_checked_post_route_separate_from_shutdown() {
        let shim = Arc::new(Shim::new(
            Arc::new(crate::shim_fake::FakeBackend),
            Config { synthetic: true, ..Default::default() },
        ));
        let request = Request {
            method: "POST".into(),
            path: "/nuvio/sign-out".into(),
            query: HashMap::new(),
            headers: HashMap::new(),
            body: Vec::new(),
        };
        let response = shim.handle(&request);
        assert_eq!(response.status, 200);
        assert_eq!(serde_json::from_slice::<Value>(&response.body).unwrap(), json!({"ok": true}));
    }
}

/// The addon-set fingerprint is split by role, and a meta row is dropped by PROVIDER, not by set.
/// These are the cases that made a single streams-only toggle throw away every title's metadata.
#[cfg(test)]
mod addon_role_tests {
    use super::*;
    use plx_stremio::model::{Addon, Manifest};

    fn addon(url: &str, resources: &[&str]) -> Addon {
        Addon {
            transport_url: url.into(),
            manifest: Manifest {
                id: url.into(),
                name: url.into(),
                version: "1".into(),
                raw_resources: resources.iter().map(|r| json!(r)).collect(),
                types: vec!["movie".into(), "series".into()],
                ..Default::default()
            },
            disabled: false,
            display_name: None,
        }
    }

    fn shim_with(set: plx_stremio::addons::AddonSet) -> (Arc<Shim>, Arc<crate::shim_backend::AddonBackend>) {
        let backend = Arc::new(crate::shim_backend::AddonBackend::new(set));
        let shim = Arc::new(Shim::new(backend.clone(), Config::default()));
        (shim, backend)
    }

    fn meta(id: &str, provider: &str) -> Arc<plx_stremio::model::Meta> {
        Arc::new(plx_stremio::model::Meta {
            id: id.into(),
            type_: "movie".into(),
            name: id.into(),
            provider: Some(provider.into()),
            ..Default::default()
        })
    }

    fn disable(backend: &Arc<crate::shim_backend::AddonBackend>, url: &str) {
        let mut set = (*backend.snapshot()).clone();
        let i = set.addons.iter().position(|a| a.transport_url == url).expect("installed");
        set.addons[i].disabled = true;
        backend.replace(set);
    }

    /// **A streams-only toggle cannot invalidate metadata.** Disabling Torrentio used to drop every
    /// title's `MetaCache` and `EnrichCache`; now only the cache the stream role owns is touched.
    #[test]
    fn a_stream_only_change_keeps_metadata_and_enrichment() {
        let mut set = plx_stremio::addons::AddonSet::defaults();
        set.addons.push(addon("https://torrentio.test", &["stream"]));
        let (shim, backend) = shim_with(set);
        shim.metas.insert("movie", "tt1", meta("tt1", plx_stremio::addons::CINEMETA_URL));
        shim.enrich.insert(
            "movie",
            "tt1",
            crate::shim_store::Enrichment { tmdb_id: 603, ..Default::default() },
        );

        disable(&backend, "https://torrentio.test");
        shim.addons_changed();

        assert!(shim.metas.get("movie", "tt1").is_some(), "a stream toggle must not drop metadata");
        assert!(
            shim.enrich.get("movie", "tt1").is_some(),
            "TMDB enrichment is keyed by content, not by the addon set"
        );
    }

    /// **Only the rows of the provider that left.** A third-party meta addon disabled while
    /// Cinemeta stays keeps Cinemeta's rows warm and drops the third party's.
    #[test]
    fn a_meta_change_drops_only_the_provider_that_left() {
        let mut set = plx_stremio::addons::AddonSet::defaults();
        set.addons.push(addon("https://meta.example", &["meta"]));
        let (shim, backend) = shim_with(set);
        shim.metas.insert("movie", "tt1", meta("tt1", "https://meta.example"));
        shim.metas.insert("movie", "tt2", meta("tt2", plx_stremio::addons::CINEMETA_URL));

        disable(&backend, "https://meta.example");
        shim.addons_changed();

        assert!(shim.metas.get("movie", "tt1").is_none(), "the provider that left is dropped");
        assert!(shim.metas.get("movie", "tt2").is_some(), "Cinemeta is still reachable and keeps its row");
    }

    /// Disabling the INSTALLED Cinemeta loses nothing: the baked Cinemeta answers the same URL, so
    /// the rows stay warm instead of being refetched on the next Home paint.
    #[test]
    fn a_disabled_installed_provider_still_served_by_its_baked_twin_keeps_its_rows() {
        let (shim, backend) = shim_with(plx_stremio::addons::AddonSet::defaults());
        shim.metas.insert("movie", "tt3", meta("tt3", plx_stremio::addons::CINEMETA_URL));

        disable(&backend, plx_stremio::addons::CINEMETA_URL);
        shim.addons_changed();

        assert!(shim.metas.get("movie", "tt3").is_some());
    }
}

/// Slice-4 pins: warm-path churn guards (A), inline cached hubs + stamp-once (B),
/// decorated catalog sorts (D) and capped search builds (E). Lock-off-IO (C) is pinned
/// in `shim_catalog_cache`, `shim_subtitle_cache` and `shim_account`.
#[cfg(test)]
mod slice4_tests {
    use super::*;
    use plx_stremio::model::Subtitle;

    struct Slice4Backend;

    fn preview(id: &str, type_: &str, name: &str) -> MetaPreview {
        serde_json::from_value(json!({
            "id": id, "type": type_, "name": name,
            "poster": "https://cdn.example/orig.jpg",
            "background": "https://cdn.example/back.jpg",
            "runtime": "90 min", "certification": "PG"
        }))
        .unwrap()
    }

    impl Backend for Slice4Backend {
        fn catalogs(&self) -> Vec<CatalogInfo> {
            vec![CatalogInfo {
                key: "a/movie/top".into(),
                title: "Top Movies".into(),
                type_: "movie".into(),
                genres: vec![],
            }]
        }
        fn catalog_page(&self, _key: &str, skip: u32, _genre: Option<&str>) -> Fetch<MetaPreview> {
            if skip == 0 {
                Fetch::ok((0..3).map(|i| preview(&format!("tt31000{i:02}"), "movie", &format!("Film {i}"))).collect(), 1, 1)
            } else {
                crate::shim_backend::Fetch::ok(Vec::new(), 1, 1)
            }
        }
        fn search(&self, _query: &str) -> Vec<(CatalogInfo, Vec<MetaPreview>)> {
            // Interleaved movies/shows with duplicates: dedup keeps the first of each id.
            let mut hits = Vec::new();
            for i in 0..15 {
                hits.push(preview(&format!("tt20000{i:02}"), "movie", &format!("Movie {i}")));
                hits.push(preview(&format!("tt21000{i:02}"), "series", &format!("Show {i}")));
            }
            hits.push(preview("tt2000000", "movie", "Movie 0 duplicate"));
            vec![(
                CatalogInfo { key: "s/movie/search".into(), title: "Search".into(), type_: "movie".into(), genres: vec![] },
                hits,
            )]
        }
        fn meta(&self, type_: &str, id: &str) -> Fetch<Meta> {
            Fetch::ok(vec![Meta { id: id.into(), type_: type_.into(), ..Default::default() }], 1, 1)
        }
        fn streams(
            &self,
            _type_: &str,
            _id: &str,
            _deadline: Duration,
            _on_batch: &mut dyn FnMut(&[Stream]),
        ) -> Vec<Stream> {
            Vec::new()
        }
        fn subtitles(&self, _type_: &str, _id: &str) -> Vec<Subtitle> {
            Vec::new()
        }
        fn poster(&self, id: &str, _original: Option<&str>) -> Option<String> {
            Some(format!("https://better.example/{id}.jpg"))
        }
    }

    fn slice4_shim() -> Arc<Shim> {
        Arc::new(Shim::new(Arc::new(Slice4Backend), Config::default()))
    }

    fn slice4_request(path: &str, query: &[(&str, &str)]) -> Request {
        Request {
            method: "GET".into(),
            path: path.into(),
            query: query.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect(),
            headers: HashMap::new(),
            body: Vec::new(),
        }
    }

    /// (A) A repaint rebuilds the identical row: the card cache and the poster-fallback
    /// map must be content-identical afterwards (no re-clone/re-insert churn), a CHANGED
    /// row still replaces its card, and a no-remember build stores nothing.
    #[test]
    fn a_repaint_rebuilds_rows_without_card_or_fallback_churn() {
        let shim = slice4_shim();
        let p = preview("tt3100099", "movie", "The Film");
        let row = shim.preview_row(&p);
        let rk: RatingKey = row["ratingKey"].as_str().unwrap().parse().unwrap();
        let cards_after_first = shim.handoff_state.cards.lock().unwrap().clone();
        let fallbacks_after_first = shim.handoff_state.poster_fallbacks.lock().unwrap().clone();
        assert_eq!(cards_after_first.len(), 1);
        assert_eq!(fallbacks_after_first.len(), 1, "the BetterPoster fallback is recorded once");

        let again = shim.preview_row(&p);
        assert_eq!(again, row);
        assert_eq!(*shim.handoff_state.cards.lock().unwrap(), cards_after_first, "an identical repaint stores nothing new");
        assert_eq!(*shim.handoff_state.poster_fallbacks.lock().unwrap(), fallbacks_after_first);
        assert_eq!(shim.handoff_state.cards.lock().unwrap().get(&rk), Some(&row));

        // A changed row replaces its card (same key, new content).
        let mut changed = p.clone();
        changed.name = "The Film: Changed".into();
        let changed_row = shim.preview_row(&changed);
        assert_eq!(shim.handoff_state.cards.lock().unwrap().len(), 1);
        assert_eq!(shim.handoff_state.cards.lock().unwrap().get(&rk), Some(&changed_row));

        // A no-remember build (synthetic TMDB rows) inserts no card at all.
        let other = preview("tt3100098", "movie", "Other");
        let _ = shim.preview_row_card(&other, false);
        assert_eq!(shim.handoff_state.cards.lock().unwrap().len(), 1, "the synthetic build must not remember a card");
    }

    /// (B) A fully cached catalog hub is built inline — the second `catalog_hubs` spawns
    /// no thread — and answers byte-identically.
    #[test]
    fn cached_complete_hubs_serve_without_a_thread_spawn() {
        let shim = slice4_shim();
        let list = shim.backend.catalogs();
        let first = shim.catalog_hubs(&list, |_| true, 2, true, Duration::from_secs(10), None);
        assert_eq!(first.0.len(), 1, "the seeded catalog paints one hub: {:?}", first.0);
        let spawns_after_first = shim.catalog_spawns.load(Ordering::Relaxed);
        let second = shim.catalog_hubs(&list, |_| true, 2, true, Duration::from_secs(10), None);
        assert_eq!(
            shim.catalog_spawns.load(Ordering::Relaxed),
            spawns_after_first,
            "a fully cached repaint must not spawn a thread per catalog"
        );
        assert_eq!(serde_json::to_string(&second.0).unwrap(), serde_json::to_string(&first.0).unwrap());
    }

    /// (B) The hub-body stamp leaves Continue Watching hubs byte-identical (their rows
    /// were stamped at row-build time) while still stamping catalog hub rows.
    #[test]
    fn stamp_hubs_body_skips_continue_watching_and_stamps_catalog_rows() {
        let shim = slice4_shim();
        let p = preview("tt3100097", "movie", "Catalog Film");
        let catalog_row = shim.preview_row(&p);
        let rk = catalog_row["ratingKey"].clone();
        let cw_hub = json!({
            "title": "Continue Watching", "type": "mixed", "hubIdentifier": "home.continue",
            "key": "/hubs/continueWatching", "size": 1,
            "Metadata": [{
                "ratingKey": "42", "type": "movie", "title": "Resume Film",
                "art": "/library/metadata/42/art/12345",
                "clearLogo": "/library/metadata/42/clearLogo/67890",
                "Image": [
                    {"type": "background", "url": "/library/metadata/42/art/12345"},
                    {"type": "clearLogo", "url": "/library/metadata/42/clearLogo/67890"}
                ]
            }]
        });
        let mut body = json!({"Hub": [cw_hub.clone(), {"title": "Top", "type": "movie",
            "hubIdentifier": "show.recentlyadded.nuvio-0", "key": "/hubs/nuvio/0", "size": 1,
            "Metadata": [catalog_row]}]});
        shim.stamp_hubs_body(&mut body);
        assert_eq!(body["Hub"][0], cw_hub, "CW art must appear exactly as the row-build stamp left it");
        let stamped = &body["Hub"][1]["Metadata"][0];
        assert_eq!(stamped["ratingKey"], rk);
        assert_eq!(
            stamped["art"].as_str().unwrap_or_default().contains("/art/"),
            true,
            "catalog rows are still stamped: {stamped}"
        );
        assert!(is_continue_hub(&cw_hub));
        assert!(!is_continue_hub(&body["Hub"][1]));
    }

    /// (D) The decorated order equals the old per-comparison comparator order on a
    /// fixture with ties (articles/case, equal ratings/dates), missing ratings/dates
    /// and AddedAt (no store in tests: every key is the same `now`, so the stable
    /// input order must survive untouched).
    #[test]
    fn decorated_sort_matches_the_comparator_including_ties_and_missing() {
        let rows: Vec<MetaPreview> = [
            preview("tt1", "movie", "The Beta"),
            preview("tt2", "movie", "alpha"),
            preview("tt3", "movie", "Alpha"),
            preview("tt4", "movie", "Gamma"),
            preview("tt5", "movie", "beta"),
        ]
        .into_iter()
        .collect();
        let mut tweaked = rows.clone();
        // Ratings/dates: tt1 best+newest, tt2/tt3 tied, tt4 missing, tt5 mid.
        tweaked[0].imdb_rating = Some("9.0".into());
        tweaked[0].release_info = Some("2020-05-01".into());
        tweaked[1].imdb_rating = Some("7.5".into());
        tweaked[1].release_info = Some("2010-01-01".into());
        tweaked[2].imdb_rating = Some("7.5".into());
        tweaked[2].release_info = Some("2010-01-01".into());
        tweaked[3].imdb_rating = None;
        tweaked[3].release_info = None;
        tweaked[4].imdb_rating = Some("8.0".into());
        tweaked[4].release_info = Some("2015".into());
        let refs: Vec<&MetaPreview> = tweaked.iter().collect();
        for sort in [CatalogSort::Title, CatalogSort::Rating, CatalogSort::ReleaseDate, CatalogSort::AddedAt] {
            let mut want: Vec<&MetaPreview> = refs.clone();
            want.sort_by(|a, b| compare_catalog(a, b, sort, None)); // the old stable comparator sort
            let got = sort_catalog_rows(&refs, sort, None);
            let got_ids: Vec<&str> = got.iter().map(|p| p.id.as_str()).collect();
            let want_ids: Vec<&str> = want.iter().map(|p| p.id.as_str()).collect();
            assert_eq!(got_ids, want_ids, "decorated order must equal the comparator order for {sort:?}");
        }
        // Missing rating/date sorts last; tied tt2/tt3 keep input order.
        let by_rating = sort_catalog_rows(&refs, CatalogSort::Rating, None);
        assert_eq!(by_rating.last().unwrap().id, "tt4", "missing rating last");
        assert_eq!(by_rating[0].id, "tt2", "7.5 tie keeps input order…");
        assert_eq!(by_rating[1].id, "tt3", "…tt2 before tt3");
        assert_eq!(by_rating[2].id, "tt5", "8.0 next (ascending, as the comparator)");
        assert_eq!(by_rating[3].id, "tt1", "9.0 last of the rated");
    }

    /// (E) `/hubs/search` keeps exactly the first `limit` deduped hits per type (the old
    /// build-then-truncate rows) and builds NO preview rows for discarded hits — the
    /// card cache holds only the kept rows.
    #[test]
    fn hubs_search_caps_builds_at_the_per_type_limit() {
        let shim = slice4_shim();
        let response = shim.search("film", 10);
        let body: Value = serde_json::from_slice(&response.body).unwrap();
        let hubs = body["MediaContainer"]["Hub"].as_array().unwrap();
        let movies = hubs[0]["Metadata"].as_array().unwrap();
        let shows = hubs[1]["Metadata"].as_array().unwrap();
        assert_eq!(movies.len(), 10);
        assert_eq!(shows.len(), 10);
        let want_movies: Vec<String> = (0..10).map(|i| format!("Movie {i}")).collect();
        let got_movies: Vec<&str> = movies.iter().map(|r| r["title"].as_str().unwrap()).collect();
        assert_eq!(got_movies, want_movies.iter().map(String::as_str).collect::<Vec<_>>());
        let want_shows: Vec<String> = (0..10).map(|i| format!("Show {i}")).collect();
        let got_shows: Vec<&str> = shows.iter().map(|r| r["title"].as_str().unwrap()).collect();
        assert_eq!(got_shows, want_shows.iter().map(String::as_str).collect::<Vec<_>>());
        assert_eq!(
            shim.handoff_state.cards.lock().unwrap().len(),
            20,
            "discarded hits (15/type) must produce no card inserts"
        );
    }

    /// (E) `typed_search` likewise stops at `limit`: totalSize is the truncated count
    /// (as before) and only kept hits were built.
    #[test]
    fn typed_search_caps_builds_at_the_limit() {
        let shim = slice4_shim();
        let response = shim.handle(&slice4_request(
            "/library/search",
            &[("query", "film"), ("limit", "5"), ("searchTypes", "movies,tv")],
        ));
        assert_eq!(response.status, 200);
        let body: Value = serde_json::from_slice(&response.body).unwrap();
        let results = body["MediaContainer"]["SearchResult"].as_array().unwrap();
        assert_eq!(body["MediaContainer"]["totalSize"], 5);
        assert_eq!(results.len(), 5);
        // Interleaved backend order, deduped: Movie 0, Show 0, Movie 1, Show 1, Movie 2.
        let titles: Vec<&str> = results
            .iter()
            .map(|r| r["Metadata"]["title"].as_str().unwrap())
            .collect();
        assert_eq!(titles, vec!["Movie 0", "Show 0", "Movie 1", "Show 1", "Movie 2"]);
        assert_eq!(shim.handoff_state.cards.lock().unwrap().len(), 5, "only kept hits were built");
    }
}
