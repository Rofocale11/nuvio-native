//! TMDB movie/TV metadata for the in-process PMS shim (cast, recommendations, title logos,
//! trailers, person pages, franchise shelves). This is a Nuvio-only enrichment source: upstream
//! PlxNative talks to Plex, not TMDB, so there is no equivalent module to extend.
//!
//! added as a fork-owned metadata client. The shim needs one HTTP request per
//! detail row (`append_to_response=credits,recommendations,images,videos`) and a 15-minute cache,
//! so this module owns both rather than teaching the addon protocol layer about TMDB.

use crate::addon_http;
use crate::model::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

const API_BASE: &str = "https://api.themoviedb.org/3";
const CACHE_TTL: Duration = Duration::from_secs(15 * 60);
/// Serialized-size budget for the shared TMDB response cache (~16 MiB of JSON
/// payload, measured with `serde_json::to_vec` on insert; oldest entries are
/// evicted first). Named without a cap word: it bounds cached bytes (memory
/// work), never a list a viewer browses.
const CACHE_TOTAL_BYTES: usize = 16 * 1024 * 1024;

/// The append set a **synthetic** TMDB detail row needs (`tmdb_details_row`,
/// `tmdb_show_details_row`). `images` is here for its `logos`: a synthetic key has no addon `meta`
/// behind it, so TMDB's wordmark is the only logo it can have.
pub const DETAIL_APPENDS_TILE: &str = "credits,recommendations,images,videos";

/// The default append set an **addon-backed** detail read falls back to when nothing is known about
/// the addon's own `meta` (a synthetic key, which has no addon behind it). A real addon-backed read
/// builds its set per title instead — `shim_pms.rs::enrich_appends` drops `videos` when the meta
/// already named a trailer and `images` when it already supplied a wordmark.
///
/// `credits` carries the TMDB person ids the cast shelf opens a person page by, and
/// `recommendations` is the Related shelf's only source; no addon can supply either.
pub const DETAIL_APPENDS_ENRICH: &str = "credits,recommendations,videos";

/// The one place a details path is spelled: `/movie/603?append_to_response=…`.
fn details_path(kind: &str, id: u64, appends: &str) -> String {
    match appends.trim() {
        "" => format!("/{kind}/{id}"),
        appends => format!("/{kind}/{id}?append_to_response={appends}"),
    }
}

/// Origin for TMDB image paths (`/w500/...`), overridden by `TMDB_IMAGE_BASE` so a hermetic
/// harness can serve logos, headshots and collection art from loopback too.
pub fn tmdb_image_base() -> &'static str {
    static BASE: OnceLock<String> = OnceLock::new();
    BASE.get_or_init(|| {
        std::env::var("TMDB_IMAGE_BASE")
            .ok()
            .map(|base| base.trim().trim_end_matches('/').to_string())
            .filter(|base| !base.is_empty())
            .unwrap_or_else(|| "https://image.tmdb.org/t/p".to_string())
    }).as_str()
}

/// Cached responses are shared, never deep-cloned: a hit is an `Arc` pointer copy and
/// the caller deserializes from the borrowed `Value`. A details payload is ~150 KB, so
/// the old `Value::clone()` per hit (plus a second clone into the cache on a miss)
/// dominated the cache-hit path.
type CacheKey = (String, String);
/// `(inserted at, value, serialized byte len, insertion sequence)`. The sequence
/// makes oldest-first eviction deterministic even for inserts in the same tick.
type CacheEntry = (Instant, Arc<Value>, usize, u64);
type ResponseCache = Mutex<HashMap<CacheKey, CacheEntry>>;

/// The cache key for one lookup: `(api_base, path)`. The base is part of the
/// key because a hermetic harness can point `api_base` at a loopback fixture
/// whose body for a path differs from TMDB's. The plaintext API key is
/// deliberately never part of the key (or of the single-flight key derived
/// from it): these keys can linger in the map and in diagnostics, and a
/// cached TMDB body is public data that does not vary with which valid key
/// fetched it.
fn cache_key(api_base: &str, path: &str) -> CacheKey {
    (api_base.to_string(), path.to_string())
}

/// Insert into the cache map under a serialized-byte budget, evicting the
/// oldest entries (never a clear-all) until the new entry fits. Expired
/// entries are dropped first. Returns `false` (and caches nothing) when the
/// single new entry alone exceeds the budget. Replacing the same key frees
/// its old bytes and makes it the newest entry.
fn insert_cached(
    cache: &mut HashMap<CacheKey, CacheEntry>,
    key: CacheKey,
    value: Arc<Value>,
    budget_bytes: usize,
) -> bool {
    let bytes = serde_json::to_vec(&*value).map(|v| v.len()).unwrap_or(0);
    if bytes > budget_bytes {
        return false;
    }
    cache.retain(|_, (at, _, _, _)| at.elapsed() < CACHE_TTL);
    cache.remove(&key);
    let mut total: usize = cache.values().map(|e| e.2).sum();
    let mut oldest: Vec<(u64, CacheKey)> = cache.iter().map(|(k, e)| (e.3, k.clone())).collect();
    oldest.sort_by_key(|(seq, _)| *seq);
    for (_, oldest_key) in oldest {
        if total + bytes <= budget_bytes {
            break;
        }
        if let Some(evicted) = cache.remove(&oldest_key) {
            total = total.saturating_sub(evicted.2);
        }
    }
    let seq = cache.values().map(|e| e.3).max().map(|m| m + 1).unwrap_or(0);
    cache.insert(key, (Instant::now(), value, bytes, seq));
    true
}

fn shared_cache() -> Arc<ResponseCache> {
    static CACHE: OnceLock<Arc<ResponseCache>> = OnceLock::new();
    CACHE.get_or_init(|| Arc::new(Mutex::new(HashMap::new()))).clone()
}

/// One in-flight fetch per cache key. Concurrent detail reads (the item, related and extras
/// legs of one open) miss the cache for the same title together; the second must wait for the
/// download already running, not start a second one. upstream's `plx_base::flight` does not
/// exist in this fork, so this is a small local Condvar-based single-flight scoped to this
/// module's cache keys.
struct Flight {
    done: Mutex<bool>,
    wake: Condvar,
}

type Flights = Mutex<HashMap<String, Arc<Flight>>>;

fn shared_flights() -> Arc<Flights> {
    static FLIGHTS: OnceLock<Arc<Flights>> = OnceLock::new();
    FLIGHTS.get_or_init(|| Arc::new(Mutex::new(HashMap::new()))).clone()
}

/// The leader's hold on one flight key, mirroring `pmsshim`'s `shim_flight::Claim`: dropping it
/// retires the key and wakes the waiters, who then re-check the cache (or claim a fresh flight
/// when the fetch produced nothing). The drop runs on the normal return and on unwind out of a
/// panicking `fetch()` alike — without it a panicking leader would leave `done` false forever
/// and every waiter would hang on the Condvar (the wait has no timeout).
struct FlightClaim<'a> {
    flights: &'a Flights,
    flight_key: String,
    flight: Arc<Flight>,
}

impl Drop for FlightClaim<'_> {
    fn drop(&mut self) {
        // Retire the key before waking: anyone arriving after this point sees the fresh cache
        // on their first check, or claims a brand-new flight if the fetch failed.
        {
            let mut map = self.flights.lock().unwrap_or_else(|error| error.into_inner());
            if map.get(&self.flight_key).is_some_and(|cur| Arc::ptr_eq(cur, &self.flight)) {
                map.remove(&self.flight_key);
            }
        }
        *self.flight.done.lock().unwrap_or_else(|error| error.into_inner()) = true;
        self.flight.wake.notify_all();
    }
}

/// A cached TMDB client. `Clone` shares the cache and the single-flight table across clones.
/// `Debug` never prints the API key: these clients can be captured in diagnostics.
#[derive(Clone)]
pub struct TmdbClient {
    api_key: String,
    /// HTTP origin for every lookup. The default is TMDB; a hermetic harness can point this at
    /// a loopback fixture with `TMDB_API_BASE`. Fork-owned module, so no upstream merge surface.
    api_base: String,
    cache: Arc<ResponseCache>,
    flights: Arc<Flights>,
}

impl std::fmt::Debug for TmdbClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TmdbClient")
            .field("configured", &self.configured())
            .finish_non_exhaustive()
    }
}

impl Default for TmdbClient {
    fn default() -> Self {
        Self::new()
    }
}

// ---- public serde shapes ---------------------------------------------------------------------

/// One cast row. `id` is TMDB's person id: the shim encodes it into a synthetic ratingKey so a
/// headshot can open the person's filmography.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TmdbCast {
    pub id: u64,
    pub name: String,
    pub character: String,
    pub profile_path: Option<String>,
}

/// One crew/cast row of a person's combined credits. The kind is per row (`media_type`), and the
/// title fields follow it: `title`/`release_date` for a film, `name`/`first_air_date` for a show.
/// the old fork carried these so a filmography row shows the WORK's poster and
/// synopsis; the merge reduced them to the person's profile path and name.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TmdbCredit {
    pub id: u64,
    pub name: String,
    pub title: String,
    pub original_title: Option<String>,
    pub original_name: Option<String>,
    pub overview: Option<String>,
    pub poster_path: Option<String>,
    pub backdrop_path: Option<String>,
    pub release_date: Option<String>,
    pub first_air_date: Option<String>,
    pub character: String,
    pub job: String,
    pub department: String,
    pub profile_path: Option<String>,
    pub media_type: String,
    pub vote_average: Option<f64>,
    pub vote_count: Option<i64>,
    pub popularity: Option<f64>,
}

impl TmdbCredit {
    /// this credit as the film it is, for the row builders that speak TmdbMovie.
    pub fn movie(&self) -> TmdbMovie {
        TmdbMovie {
            id: self.id,
            title: if self.title.is_empty() { self.name.clone() } else { self.title.clone() },
            original_title: self.original_title.clone(),
            overview: self.overview.clone(),
            poster_path: self.poster_path.clone(),
            backdrop_path: self.backdrop_path.clone(),
            release_date: self.release_date.clone(),
            vote_average: self.vote_average,
            vote_count: self.vote_count,
            popularity: self.popularity,
            ..TmdbMovie::default()
        }
    }

    /// this credit as the show it is; TMDB spells a show's fields differently.
    pub fn show(&self) -> TmdbShow {
        TmdbShow {
            id: self.id,
            name: if self.name.is_empty() { self.title.clone() } else { self.name.clone() },
            original_name: self.original_name.clone(),
            overview: self.overview.clone(),
            poster_path: self.poster_path.clone(),
            backdrop_path: self.backdrop_path.clone(),
            first_air_date: self.first_air_date.clone(),
            vote_average: self.vote_average,
            vote_count: self.vote_count,
            popularity: self.popularity,
            ..TmdbShow::default()
        }
    }
}

/// a TMDB genre, used by the Library sort/filter baseline and recommendation rows.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TmdbGenre {
    pub id: u64,
    pub name: String,
}

/// `belongs_to_collection` on a movie: the id to ask `/collection/{id}` with, and the name to head
/// the shelf with until that answer arrives. `None` for a standalone film.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TmdbCollectionRef {
    pub id: u64,
    pub name: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TmdbMovie {
    pub id: u64,
    pub title: String,
    pub original_title: Option<String>,
    /// a recommendation/filmography row's synopsis; the merge dropped it.
    pub overview: Option<String>,
    pub release_date: Option<String>,
    pub runtime: Option<u32>,
    pub backdrop_path: Option<String>,
    pub poster_path: Option<String>,
    /// Genre tags on a TMDB-only recommendation row.
    pub genres: Vec<TmdbGenre>,
    /// TMDB's audience `vote_average` on the 0–10 scale, as the details payload spells it. The
    /// shim publishes it on a detail row as the `themoviedb://image.rating` audience score, which
    /// the shared renderer prints as a percentage. Missing/null stays `None`: no vote, no entry.
    pub vote_average: Option<f64>,
    pub vote_count: Option<i64>,
    pub popularity: Option<f64>,
    pub belongs_to_collection: Option<TmdbCollectionRef>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TmdbCollection {
    pub id: u64,
    pub name: String,
    pub overview: Option<String>,
    pub poster_path: Option<String>,
    pub backdrop_path: Option<String>,
    pub parts: Vec<TmdbMovie>,
}

/// A show, where TMDB spells a movie's `title`/`release_date` as `name`/`first_air_date`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TmdbShow {
    pub id: u64,
    pub name: String,
    pub original_name: Option<String>,
    /// restoration of the old fork's show shape.
    pub overview: Option<String>,
    pub first_air_date: Option<String>,
    pub backdrop_path: Option<String>,
    pub poster_path: Option<String>,
    pub genres: Vec<TmdbGenre>,
    /// TMDB's audience `vote_average` on the 0–10 scale; see `TmdbMovie::vote_average`.
    pub vote_average: Option<f64>,
    pub vote_count: Option<i64>,
    pub popularity: Option<f64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TmdbPerson {
    /// TMDB's person id, restored from the old fork's type.
    pub id: u64,
    pub name: String,
    pub biography: String,
    pub birthday: Option<String>,
    pub deathday: Option<String>,
    pub place_of_birth: Option<String>,
    pub known_for_department: Option<String>,
    pub profile_path: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TmdbVideo {
    pub id: String,
    pub key: String,
    pub site: String,
    pub name: String,
    #[serde(rename = "type")]
    pub type_: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TmdbVideos {
    pub results: Vec<TmdbVideo>,
}

/// The `credits` half of a details response. Cast rows carry the character/profile path a Role
/// needs; crew rows carry the department/job the person page groups by.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TmdbCredits {
    pub cast: Vec<TmdbCast>,
    pub crew: Vec<TmdbCredit>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TmdbLogo {
    pub file_path: Option<String>,
    /// `"en"`, `"de"`, `"xx"` for a wordmark with no words, or `null`.
    pub iso_639_1: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TmdbImages {
    pub logos: Vec<TmdbLogo>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TmdbRecommendations {
    pub results: Vec<TmdbMovie>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TmdbShowRecommendations {
    pub results: Vec<TmdbShow>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TmdbMovieDetails {
    /// the old fork's nested shape. `TmdbMovie` already carries the About text,
    /// Genre tags and collection reference the flattened version duplicated.
    #[serde(flatten)]
    pub movie: TmdbMovie,
    pub credits: TmdbCredits,
    pub recommendations: TmdbRecommendations,
    pub images: Option<TmdbImages>,
    pub videos: Option<TmdbVideos>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TmdbShowDetails {
    /// the old fork's nested shape, matching `TmdbMovieDetails`.
    #[serde(flatten)]
    pub show: TmdbShow,
    pub credits: TmdbCredits,
    pub recommendations: TmdbShowRecommendations,
    pub images: Option<TmdbImages>,
    pub videos: Option<TmdbVideos>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TmdbCombinedCredits {
    pub cast: Vec<TmdbCredit>,
    pub crew: Vec<TmdbCredit>,
}

/// One row of a public TMDB list (`/list/{id}`), a discover answer or a search result. TMDB
/// spells a film's title `title` and a show's `name`; both carry `media_type` on a list.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TmdbListItem {
    pub id: u64,
    pub title: Option<String>,
    pub name: Option<String>,
    pub original_title: Option<String>,
    pub original_name: Option<String>,
    pub media_type: Option<String>,
    pub poster_path: Option<String>,
    pub backdrop_path: Option<String>,
    pub overview: Option<String>,
    pub release_date: Option<String>,
    pub first_air_date: Option<String>,
    pub vote_average: Option<f64>,
    pub vote_count: Option<i64>,
    pub popularity: Option<f64>,
}

/// `GET /list/{id}?language&page` — a public list page. `items` may mix movies and shows.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TmdbListDetails {
    pub id: u64,
    pub name: Option<String>,
    pub description: Option<String>,
    pub item_count: Option<u64>,
    pub items: Vec<TmdbListItem>,
    pub page: Option<u32>,
    pub total_pages: Option<u32>,
}

/// `GET /discover/movie|tv` — one page of TMDB's discover result set.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TmdbDiscoverResponse {
    pub page: Option<u32>,
    pub results: Vec<TmdbListItem>,
    pub total_pages: Option<u32>,
    pub total_results: Option<u64>,
}

/// `GET /company/{id}` — the editor's import-metadata lookup.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TmdbCompanyDetails {
    pub id: u64,
    pub name: Option<String>,
    pub description: Option<String>,
    pub headquarters: Option<String>,
    pub homepage: Option<String>,
    pub logo_path: Option<String>,
    pub origin_country: Option<String>,
}

/// `GET /network/{id}` — the editor's import-metadata lookup.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TmdbNetworkDetails {
    pub id: u64,
    pub name: Option<String>,
    pub headquarters: Option<String>,
    pub homepage: Option<String>,
    pub logo_path: Option<String>,
    pub origin_country: Option<String>,
}

/// One company search result (`GET /search/company`).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TmdbCompanyResult {
    pub id: u64,
    pub name: Option<String>,
    pub logo_path: Option<String>,
    pub origin_country: Option<String>,
}

/// One collection search result (`GET /search/collection`).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TmdbCollectionResult {
    pub id: u64,
    pub name: Option<String>,
    pub poster_path: Option<String>,
    pub backdrop_path: Option<String>,
    pub overview: Option<String>,
}

/// One keyword search result (`GET /search/keyword`).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TmdbKeywordResult {
    pub id: u64,
    pub name: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct TmdbSearchPage<T> {
    results: Vec<T>,
}

// ---- wire helpers ---------------------------------------------------------------------------

#[derive(Default, Deserialize)]
#[serde(default)]
struct FindResponse {
    movie_results: Vec<TmdbMovie>,
    tv_results: Vec<TmdbShow>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ExternalIdsResponse {
    imdb_id: Option<String>,
}

/// `/find` answers a movie's IMDb id under `movie_results`.
fn movie_from_find(found: &FindResponse) -> Option<u64> {
    found.movie_results.first().map(|m| m.id).filter(|id| *id > 0)
}

/// `/find` answers a show's IMDb id under `tv_results`, not `movie_results` — using the movie
/// helper for a series silently drops the cast and every show-only field.
fn tv_from_find(found: &FindResponse) -> Option<u64> {
    found.tv_results.first().map(|s| s.id).filter(|id| *id > 0)
}

fn trimmed_imdb_id(response: &ExternalIdsResponse) -> Option<String> {
    response
        .imdb_id
        .as_deref()
        .map(str::trim)
        .filter(|id| id.starts_with("tt"))
        .map(str::to_string)
}

/// `tmdb:123`, `123` and `tmdb603` need no `/find` round trip. Returns `None` for an IMDb id or
/// any other shape, which is the signal to fall through to the cached `/find` call.
fn direct_tmdb_id(id: &str) -> Option<u64> {
    let value = id
        .strip_prefix("tmdb:")
        .or_else(|| id.strip_prefix("TMDB:"))
        .or_else(|| id.strip_prefix("tmdb"))
        .unwrap_or(id);
    value
        .split(':')
        .next()
        .unwrap_or("")
        .parse::<u64>()
        .ok()
        .filter(|id| *id > 0)
}

// ---- client ----------------------------------------------------------------------------------

impl TmdbClient {
    /// the old fork's constructor — `None` when no key is configured, so a caller
    /// can skip the lookup entirely instead of checking `configured()`.
    pub fn from_env() -> Option<Self> {
        // Resolve the env configuration once per process instead of re-reading the
        // environment at every one of the shim's ~19 call sites. Safe because nothing
        // mutates `TMDB_API_KEY`/`TMDB_API_BASE` in-process: production carries the key
        // at compile time (`option_env!`), the host harness sets the env on the child
        // before exec, no test writes these vars (tests construct field-direct clients
        // or call `new()`, which keeps its per-call read), and `tmdb_image_base`
        // already freezes `TMDB_IMAGE_BASE` the same way.
        static CLIENT: OnceLock<Option<TmdbClient>> = OnceLock::new();
        CLIENT.get_or_init(|| {
            let client = Self::new();
            client.configured().then_some(client)
        }).clone()
    }

    /// Uses the compiled-in or runtime `TMDB_API_KEY`; an unset or blank key disables every lookup.
    /// `Debug` and the cache key never expose the value.
    pub fn new() -> Self {
        let api_key = option_env!("TMDB_API_KEY")
            .map(str::to_string)
            .or_else(|| std::env::var("TMDB_API_KEY").ok())
            .map(|key| key.trim().to_string())
            .filter(|key| !key.is_empty())
            .unwrap_or_default();
        let api_base = std::env::var("TMDB_API_BASE")
            .ok()
            .map(|base| base.trim().trim_end_matches('/').to_string())
            .filter(|base| !base.is_empty())
            .unwrap_or_else(|| API_BASE.to_string());
        Self {
            api_key,
            api_base,
            cache: shared_cache(),
            flights: shared_flights(),
        }
    }

    /// A client pinned to an explicit key and HTTP origin. The production constructor reads the
    /// environment once; this entry point exists for hermetic loopback harnesses and tests.
    pub fn with_endpoint(api_key: &str, api_base: &str) -> Self {
        Self {
            api_key: api_key.trim().to_string(),
            api_base: api_base.trim().trim_end_matches('/').to_string(),
            cache: shared_cache(),
            flights: shared_flights(),
        }
    }

    pub fn configured(&self) -> bool {
        !self.api_key.is_empty()
    }

    fn url(&self, path: &str) -> String {
        let separator = if path.contains('?') { '&' } else { '?' };
        format!(
            "{}{path}{separator}api_key={}",
            self.api_base,
            addon_http::encode_component(&self.api_key)
        )
    }

    /// The single door to the cache and the HTTP client. An unconfigured client never reaches the
    /// HTTP door, so an unset key makes no request at all.
    fn cached(&self, path: &str) -> Result<Arc<Value>> {
        if !self.configured() {
            return Err(Error::NoAddon);
        }
        let key = cache_key(&self.api_base, path);
        let url = self.url(path);
        cached_json(&self.cache, &self.flights, key, || {
            addon_http::get_json(&url, addon_http::ADDON)
        })
    }

    fn get<T: serde::de::DeserializeOwned>(&self, path: &str) -> Result<T> {
        let body = self.cached(path)?;
        // Deserialize from the borrowed cached `Value` — no deep clone on a hit or a miss.
        T::deserialize(&*body).map_err(|error| Error::Parse(error.to_string()))
    }

    /// `/movie/{id}` with [`DETAIL_APPENDS_TILE`] — one request for the cast, related films, title
    /// logo and every trailer.
    pub fn movie_details(&self, id: u64) -> Result<TmdbMovieDetails> {
        self.movie_details_with(id, DETAIL_APPENDS_TILE)
    }

    /// [`Self::movie_details`] with an explicit `append_to_response` set, so a caller that already
    /// holds what one of the legs would bring does not pay for it (see
    /// [`DETAIL_APPENDS_ENRICH`]).
    pub fn movie_details_with(&self, id: u64, appends: &str) -> Result<TmdbMovieDetails> {
        self.get(&details_path("movie", id, appends))
    }

    /// `/tv/{id}` with [`DETAIL_APPENDS_TILE`]. A show's `credits`/`videos` live only here; there
    /// is no separate `/videos` hop.
    pub fn tv_details(&self, id: u64) -> Result<TmdbShowDetails> {
        self.tv_details_with(id, DETAIL_APPENDS_TILE)
    }

    /// [`Self::tv_details`] with an explicit `append_to_response` set.
    pub fn tv_details_with(&self, id: u64, appends: &str) -> Result<TmdbShowDetails> {
        self.get(&details_path("tv", id, appends))
    }

    /// Resolves a Stremio movie id (`tmdb:123`, `123`, `tt…`) to TMDB's numeric id. An IMDb id uses
    /// the shared `/find` endpoint and reads `movie_results`.
    pub fn movie_id(&self, id: &str) -> Result<Option<u64>> {
        let id = crate::addons::content_level_id(id);
        if let Some(parsed) = direct_tmdb_id(&id) {
            return Ok(Some(parsed));
        }
        if id.starts_with("tt") {
            let found: FindResponse = self.get(&format!("/find/{id}?external_source=imdb_id"))?;
            return Ok(movie_from_find(&found));
        }
        Ok(None)
    }

    /// Resolves a series id. Same endpoint as [`Self::movie_id`], but a show's IMDb id is returned
    /// under `tv_results` — reading `movie_results` here loses the show.
    pub fn series_id(&self, id: &str) -> Result<Option<u64>> {
        let id = crate::addons::content_level_id(id);
        if let Some(parsed) = direct_tmdb_id(&id) {
            return Ok(Some(parsed));
        }
        if !id.starts_with("tt") {
            // the old fork fell back to the movie lookup for any non-IMDb id —
            // a bare numeric id or `tmdb:<n>` is a series just as much as a film.
            return self.movie_id(&id);
        }
        let found: FindResponse = self.get(&format!("/find/{id}?external_source=imdb_id"))?;
        Ok(tv_from_find(&found))
    }

    /// the old fork's separate cast call, retained for callers that do not need a
    /// full details answer.
    pub fn credits(&self, movie_id: u64) -> Result<Vec<TmdbCast>> {
        let response: TmdbCredits = self.get(&format!("/movie/{movie_id}/credits"))?;
        Ok(response.cast)
    }

    /// cast-only filmography, as the old `/library/people/{id}/media` used it.
    pub fn person_credits(&self, person_id: u64) -> Result<Vec<TmdbCredit>> {
        let response: TmdbCombinedCredits = self.get(&format!("/person/{person_id}/combined_credits"))?;
        Ok(response.cast)
    }

    /// the old alias kept for callers that spoke the generic name.
    pub fn external_ids(&self, movie_id: u64) -> Result<Option<String>> {
        self.movie_external_ids(movie_id)
    }

    /// the old standalone trailer-list call. Current details fold `videos` into
    /// their `append_to_response`, so this is a cached single-path helper, not a new request shape.
    pub fn videos(&self, movie_id: u64) -> Result<Vec<TmdbVideo>> {
        let response: TmdbVideos = self.get(&format!("/movie/{movie_id}/videos"))?;
        Ok(response.results)
    }

    /// the old standalone recommendations call.
    pub fn recommendations(&self, movie_id: u64) -> Result<Vec<TmdbMovie>> {
        let response: TmdbRecommendations = self.get(&format!("/movie/{movie_id}/recommendations"))?;
        Ok(response.results)
    }

    /// One numbered page of `GET /movie/{id}/recommendations` (20 a page).
    /// The details append only ever carries page 1, which a franchise can
    /// almost entirely fill — the Related shelf's top-up walks pages 2+ when
    /// page 1 leaves it short of non-members.
    pub fn recommendations_page(&self, movie_id: u64, page: u32) -> Result<Vec<TmdbMovie>> {
        let response: TmdbRecommendations = self.get(&format!("/movie/{movie_id}/recommendations?page={page}"))?;
        Ok(response.results)
    }

    pub fn movie_external_ids(&self, id: u64) -> Result<Option<String>> {
        let response: ExternalIdsResponse = self.get(&format!("/movie/{id}/external_ids"))?;
        Ok(trimmed_imdb_id(&response))
    }

    pub fn tv_external_ids(&self, id: u64) -> Result<Option<String>> {
        let response: ExternalIdsResponse = self.get(&format!("/tv/{id}/external_ids"))?;
        Ok(trimmed_imdb_id(&response))
    }

    /// `/person/{id}` — the biography and life facts the person page's header draws.
    pub fn person_details(&self, id: u64) -> Result<TmdbPerson> {
        self.get(&format!("/person/{id}"))
    }

    /// `/person/{id}/combined_credits` — both halves: what they played and what they worked on.
    pub fn person_career(&self, id: u64) -> Result<TmdbCombinedCredits> {
        self.get(&format!("/person/{id}/combined_credits"))
    }

    /// `/collection/{id}` — the franchise a movie's `belongs_to_collection` names.
    pub fn collection_details(&self, id: u64) -> Result<TmdbCollection> {
        self.get(&format!("/collection/{id}"))
    }

    /// `/collection/{id}` with an explicit language, for a collections source.
    pub fn collection_details_language(&self, id: u64, language: &str) -> Result<TmdbCollection> {
        let query = crate::collections::tmdb_collection_params(language);
        self.get(&crate::collections::tmdb_path_with_query(&format!("/collection/{id}"), &query))
    }

    /// `/list/{id}?language&page` — one page of a public list (items may mix movie and show).
    pub fn list_details(&self, id: u64, language: &str, page: u32) -> Result<TmdbListDetails> {
        let query = crate::collections::tmdb_list_params(language, page);
        self.get(&crate::collections::tmdb_path_with_query(&format!("/list/{id}"), &query))
    }

    /// `/person/{id}/combined_credits?language` — a person's cast and crew filmography.
    pub fn person_career_language(&self, id: u64, language: &str) -> Result<TmdbCombinedCredits> {
        let query = crate::collections::tmdb_person_credits_params(language);
        self.get(&crate::collections::tmdb_path_with_query(
            &format!("/person/{id}/combined_credits"),
            &query,
        ))
    }

    /// `/trending/{movie|tv}/week?language&page` — one page of TMDB's weekly trending list,
    /// decoded into the same response shape as `/discover`. Used by the collections native TMDB
    /// fallback for AIO Metadata's `tmdb.trending` / `trakt.recommendations.*` catalogs.
    pub fn trending(
        &self,
        media_type: crate::collections::MediaType,
        language: &str,
        page: u32,
    ) -> Result<TmdbDiscoverResponse> {
        let mut params = Vec::new();
        crate::collections::push_tmdb_text(
            &mut params,
            "language",
            &crate::collections::normalize_tmdb_language(language),
        );
        crate::collections::push_tmdb_text(&mut params, "page", &page.max(1).to_string());
        self.get(&crate::collections::tmdb_path_with_query(
            &format!("/trending/{}/week", media_type.api_name()),
            &params,
        ))
    }

    /// `/discover/movie|tv` with the collection filter parameter set, already filtered to
    /// non-null values by `plx_stremio::collections::tmdb_discover_params`.
    pub fn discover(
        &self,
        media_type: crate::collections::MediaType,
        params: &[(&str, String)],
    ) -> Result<TmdbDiscoverResponse> {
        self.get(&crate::collections::tmdb_path_with_query(
            &format!("/discover/{}", media_type.api_name()),
            params,
        ))
    }

    /// `/person/{id}` with an explicit language, for the editor's person import metadata.
    pub fn person_details_language(&self, id: u64, language: &str) -> Result<TmdbPerson> {
        let mut params = Vec::new();
        crate::collections::push_tmdb_text(
            &mut params,
            "language",
            &crate::collections::normalize_tmdb_language(language),
        );
        self.get(&crate::collections::tmdb_path_with_query(&format!("/person/{id}"), &params))
    }

    /// `/company/{id}` — company title/logo for the editor.
    pub fn company_details(&self, id: u64) -> Result<TmdbCompanyDetails> {
        self.get(&format!("/company/{id}"))
    }

    /// `/network/{id}` — network title/logo for the editor.
    pub fn network_details(&self, id: u64) -> Result<TmdbNetworkDetails> {
        self.get(&format!("/network/{id}"))
    }

    /// `/search/company?query&page=1` — editor company picker.
    pub fn search_companies(&self, query: &str) -> Result<Vec<TmdbCompanyResult>> {
        let mut params = Vec::new();
        crate::collections::push_tmdb_text(&mut params, "query", query);
        crate::collections::push_tmdb_text(&mut params, "page", "1");
        let page: TmdbSearchPage<TmdbCompanyResult> =
            self.get(&crate::collections::tmdb_path_with_query("/search/company", &params))?;
        Ok(page.results)
    }

    /// `/search/collection?query&language&page=1&include_adult=false` — editor collection picker.
    pub fn search_collections(
        &self,
        query: &str,
        language: &str,
    ) -> Result<Vec<TmdbCollectionResult>> {
        let mut params = Vec::new();
        crate::collections::push_tmdb_text(&mut params, "query", query);
        crate::collections::push_tmdb_text(
            &mut params,
            "language",
            &crate::collections::normalize_tmdb_language(language),
        );
        crate::collections::push_tmdb_text(&mut params, "page", "1");
        crate::collections::push_tmdb_text(&mut params, "include_adult", "false");
        let page: TmdbSearchPage<TmdbCollectionResult> =
            self.get(&crate::collections::tmdb_path_with_query("/search/collection", &params))?;
        Ok(page.results)
    }

    /// `/search/person?query&language&page=1&include_adult=false` — editor person picker.
    pub fn search_people(&self, query: &str, language: &str) -> Result<Vec<TmdbPerson>> {
        let mut params = Vec::new();
        crate::collections::push_tmdb_text(&mut params, "query", query);
        crate::collections::push_tmdb_text(
            &mut params,
            "language",
            &crate::collections::normalize_tmdb_language(language),
        );
        crate::collections::push_tmdb_text(&mut params, "page", "1");
        crate::collections::push_tmdb_text(&mut params, "include_adult", "false");
        let page: TmdbSearchPage<TmdbPerson> =
            self.get(&crate::collections::tmdb_path_with_query("/search/person", &params))?;
        Ok(page.results)
    }

    /// `/search/keyword?query&page=1` — editor keyword picker.
    pub fn search_keywords(&self, query: &str) -> Result<Vec<TmdbKeywordResult>> {
        let mut params = Vec::new();
        crate::collections::push_tmdb_text(&mut params, "query", query);
        crate::collections::push_tmdb_text(&mut params, "page", "1");
        let page: TmdbSearchPage<TmdbKeywordResult> =
            self.get(&crate::collections::tmdb_path_with_query("/search/keyword", &params))?;
        Ok(page.results)
    }

    /// `/genre/movie/list` or `/genre/tv/list` — editor genre picker.
    pub fn genres(
        &self,
        media_type: crate::collections::MediaType,
        language: &str,
    ) -> Result<Vec<TmdbGenre>> {
        let mut params = Vec::new();
        crate::collections::push_tmdb_text(
            &mut params,
            "language",
            &crate::collections::normalize_tmdb_language(language),
        );
        let path = format!("/genre/{}/list", media_type.api_name());
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct GenresPage {
            genres: Vec<TmdbGenre>,
        }
        let page: GenresPage = self.get(&crate::collections::tmdb_path_with_query(&path, &params))?;
        Ok(page.genres)
    }
}

/// Cached GET with a tiny per-key single-flight. The cache is checked first; on a miss the first
/// caller claims the key and fetches while the others wait on its Condvar, then re-check the cache.
/// An error releases the key so a waiter retries rather than inheriting a failure it never saw.
fn cached_json<F>(
    cache: &ResponseCache,
    flights: &Flights,
    key: CacheKey,
    mut fetch: F,
) -> Result<Arc<Value>>
where
    F: FnMut() -> Result<Value>,
{
    loop {
        if let Some((at, value, _, _)) = cache
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&key)
        {
            if at.elapsed() < CACHE_TTL {
                return Ok(Arc::clone(value));
            }
        }

        let flight_key = format!("{}\u{0}{}", key.0, key.1);
        let (flight, leader) = {
            let mut map = flights.lock().unwrap_or_else(|error| error.into_inner());
            match map.get(&flight_key) {
                Some(existing) => (existing.clone(), false),
                None => {
                    let entry = Arc::new(Flight {
                        done: Mutex::new(false),
                        wake: Condvar::new(),
                    });
                    map.insert(flight_key.clone(), entry.clone());
                    (entry, true)
                }
            }
        };

        if !leader {
            let mut done = flight.done.lock().unwrap_or_else(|error| error.into_inner());
            while !*done {
                done = flight.wake.wait(done).unwrap_or_else(|error| error.into_inner());
            }
            continue;
        }

        // The claim owns retiring the key and waking the waiters, so both happen on the normal
        // return below and on unwind out of `fetch()`: a panicking leader releases its waiters
        // to retry instead of parking them on the Condvar forever.
        let claim = FlightClaim { flights, flight_key, flight };
        let result = fetch().map(Arc::new);
        if let Ok(value) = &result {
            let mut cache = cache.lock().unwrap_or_else(|error| error.into_inner());
            insert_cached(&mut cache, key.clone(), Arc::clone(value), CACHE_TOTAL_BYTES);
        }
        // The cache insert above lands before this drop wakes the waiters, so a waiter that
        // re-checks on waking finds the fresh entry rather than fetching again.
        drop(claim);
        return result;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Meta;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn client(api_key: &str) -> TmdbClient {
        TmdbClient {
            api_key: api_key.to_string(),
            api_base: API_BASE.to_string(),
            cache: Arc::new(Mutex::new(HashMap::new())),
            flights: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    #[test]
    fn moviedb_id_decodes_a_number_and_a_string() {
        let number: Meta = serde_json::from_value(serde_json::json!({
            "id": "tt1", "type": "movie", "name": "M", "moviedb_id": 603
        }))
        .unwrap();
        assert_eq!(number.moviedb_id, Some(603));

        let string: Meta = serde_json::from_value(serde_json::json!({
            "id": "tt2", "type": "series", "name": "S", "moviedb_id": "1396"
        }))
        .unwrap();
        assert_eq!(string.moviedb_id, Some(1396));

        let absent: Meta = serde_json::from_value(serde_json::json!({
            "id": "tt3", "type": "movie", "name": "X"
        }))
        .unwrap();
        assert_eq!(absent.moviedb_id, None);
    }

    #[test]
    fn an_enrich_read_asks_for_no_images_and_a_synthetic_tile_read_does() {
        // These two strings are the whole contract: the addon-backed read must not pay for
        // `images` (≈76 KB of ≈154 KB, and `enrich_row` reads no logo from it), while a synthetic
        // TMDB row needs `images` for its wordmark.
        assert_eq!(
            details_path("movie", 603, DETAIL_APPENDS_ENRICH),
            "/movie/603?append_to_response=credits,recommendations,videos"
        );
        assert_eq!(
            details_path("tv", 1399, DETAIL_APPENDS_ENRICH),
            "/tv/1399?append_to_response=credits,recommendations,videos"
        );
        assert!(!DETAIL_APPENDS_ENRICH.contains("images"));
        assert!(DETAIL_APPENDS_TILE.contains("images"));
        assert_eq!(
            details_path("movie", 603, DETAIL_APPENDS_TILE),
            "/movie/603?append_to_response=credits,recommendations,images,videos"
        );
        // A caller that needs only the base row asks for nothing appended.
        assert_eq!(details_path("movie", 603, ""), "/movie/603");
    }

    #[test]
    fn movie_id_reads_movie_results_and_series_id_reads_tv_results() {
        let found: FindResponse = serde_json::from_value(serde_json::json!({
            "movie_results": [{"id": 603, "title": "The Matrix"}],
            "tv_results": [{"id": 1396, "name": "Breaking Bad"}]
        }))
        .unwrap();
        assert_eq!(movie_from_find(&found), Some(603));
        assert_eq!(tv_from_find(&found), Some(1396));

        // The classic bug: a show answered only under tv_results must not be lost by the movie
        // helper, and a movie must not be misread by the series helper.
        let shows_only: FindResponse = serde_json::from_value(serde_json::json!({
            "movie_results": [],
            "tv_results": [{"id": 1396, "name": "Breaking Bad"}]
        }))
        .unwrap();
        assert_eq!(movie_from_find(&shows_only), None);
        assert_eq!(tv_from_find(&shows_only), Some(1396));
    }

    #[test]
    fn direct_tmdb_ids_need_no_request() {
        let c = client("key");
        assert_eq!(c.movie_id("tmdb:603:1:2").unwrap(), Some(603));
        assert_eq!(c.series_id("1396").unwrap(), Some(1396));
        assert_eq!(c.movie_id("tmdb603").unwrap(), Some(603));
        assert_eq!(c.movie_id("not-an-id").unwrap(), None);
        assert!(c.cache.lock().unwrap().is_empty());
    }

    #[test]
    fn an_unconfigured_client_makes_no_request() {
        let c = client("");
        assert!(!c.configured());
        assert!(matches!(c.movie_details(603), Err(Error::NoAddon)));
        assert!(matches!(c.tv_details(1396), Err(Error::NoAddon)));
        assert!(matches!(c.series_id("tt0944947"), Err(Error::NoAddon)));
        assert!(matches!(c.movie_external_ids(603), Err(Error::NoAddon)));
        assert!(matches!(c.person_career(638), Err(Error::NoAddon)));
        assert!(c.cache.lock().unwrap().is_empty());
        assert!(c.flights.lock().unwrap().is_empty());
    }

    #[test]
    fn unconfigured_collection_and_editor_calls_make_no_request() {
        let c = client("");
        assert!(matches!(c.list_details(1234, "en", 1), Err(Error::NoAddon)));
        assert!(matches!(c.collection_details_language(10, "en"), Err(Error::NoAddon)));
        assert!(matches!(c.person_career_language(638, "en"), Err(Error::NoAddon)));
        assert!(matches!(
            c.discover(crate::collections::MediaType::Movie, &[]),
            Err(Error::NoAddon)
        ));
        assert!(matches!(c.search_companies("disney"), Err(Error::NoAddon)));
        assert!(matches!(c.search_collections("star", "en"), Err(Error::NoAddon)));
        assert!(matches!(c.search_keywords("space"), Err(Error::NoAddon)));
        assert!(matches!(c.genres(crate::collections::MediaType::Tv, "en"), Err(Error::NoAddon)));
        assert!(matches!(c.company_details(420), Err(Error::NoAddon)));
        assert!(matches!(c.network_details(213), Err(Error::NoAddon)));
        assert!(c.cache.lock().unwrap().is_empty());
        assert!(c.flights.lock().unwrap().is_empty());
    }

    #[test]
    fn collection_and_editor_wire_types_decode_their_recorded_shapes() {
        let list: TmdbListDetails = serde_json::from_value(serde_json::json!({
            "id": 1234, "name": "Fixture List", "page": 1, "total_pages": 2,
            "items": [{"id": 901, "media_type": "movie", "title": "Film", "vote_average": 8.4, "vote_count": 12}]
        }))
        .unwrap();
        assert_eq!(list.name.as_deref(), Some("Fixture List"));
        assert_eq!(list.total_pages, Some(2));
        assert_eq!(list.items[0].title.as_deref(), Some("Film"));
        assert_eq!(list.items[0].media_type.as_deref(), Some("movie"));
        assert_eq!(list.items[0].vote_count, Some(12));

        let discover: TmdbDiscoverResponse = serde_json::from_value(serde_json::json!({
            "page": 2, "total_pages": 4, "total_results": 61,
            "results": [{"id": 602, "name": "Show", "first_air_date": "2020-01-01"}]
        }))
        .unwrap();
        assert_eq!(discover.page, Some(2));
        assert_eq!(discover.total_pages, Some(4));
        assert_eq!(discover.results[0].name.as_deref(), Some("Show"));

        let company: TmdbCompanyDetails = serde_json::from_value(serde_json::json!({
            "id": 420, "name": "Company", "logo_path": "/logo.png", "origin_country": "US"
        }))
        .unwrap();
        assert_eq!(company.name.as_deref(), Some("Company"));
        assert_eq!(company.logo_path.as_deref(), Some("/logo.png"));
        let network: TmdbNetworkDetails = serde_json::from_value(serde_json::json!({
            "id": 213, "name": "Network", "logo_path": "/net.png"
        }))
        .unwrap();
        assert_eq!(network.name.as_deref(), Some("Network"));

        let companies: TmdbCompanyResult = serde_json::from_value(serde_json::json!({
            "id": 420, "name": "Company", "logo_path": "/logo.png"
        }))
        .unwrap();
        assert_eq!(companies.id, 420);
        let collection: TmdbCollectionResult = serde_json::from_value(serde_json::json!({
            "id": 10, "name": "Collection", "poster_path": "/poster.png", "backdrop_path": "/backdrop.png"
        }))
        .unwrap();
        assert_eq!(collection.name.as_deref(), Some("Collection"));
        let keyword: TmdbKeywordResult = serde_json::from_value(serde_json::json!({
            "id": 99, "name": "keyword"
        }))
        .unwrap();
        assert_eq!(keyword.id, 99);
    }

    #[test]
    fn editor_lookups_issue_their_documented_paths_and_decode_results() {
        use std::io::{Read, Write};
        use std::sync::Arc;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind TMDB fixture");
        let port = listener.local_addr().expect("fixture address").port();
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_thread = Arc::clone(&seen);
        let _ = plx_net::net::global_init();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    let Ok(n) = stream.read(&mut chunk) else { break };
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                let head = String::from_utf8_lossy(&buf);
                let target = head
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("")
                    .to_string();
                seen_thread.lock().unwrap_or_else(|e| e.into_inner()).push(target.clone());
                let body = if target.starts_with("/3/search/company") {
                    serde_json::json!({"results": [{"id": 420, "name": "Company", "logo_path": "/logo.png", "origin_country": "US"}]})
                } else if target.starts_with("/3/search/collection") {
                    serde_json::json!({"results": [{"id": 10, "name": "Collection", "poster_path": "/poster.png", "backdrop_path": "/backdrop.png"}]})
                } else if target.starts_with("/3/search/keyword") {
                    serde_json::json!({"results": [{"id": 99, "name": "space"}]})
                } else if target.starts_with("/3/search/person") {
                    serde_json::json!({"results": [{"id": 638, "name": "Person", "profile_path": "/p.jpg"}]})
                } else if target.starts_with("/3/genre/") {
                    serde_json::json!({"genres": [{"id": 18, "name": "Drama"}]})
                } else if target.starts_with("/3/company/") {
                    serde_json::json!({"id": 420, "name": "Company", "logo_path": "/logo.png", "origin_country": "US"})
                } else if target.starts_with("/3/network/") {
                    serde_json::json!({"id": 213, "name": "Network", "logo_path": "/net.png"})
                } else if target.starts_with("/3/person/") {
                    serde_json::json!({"id": 638, "name": "Person"})
                } else {
                    serde_json::json!({"results": []})
                };
                let bytes = serde_json::to_vec(&body).unwrap_or_default();
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    bytes.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&bytes);
                let _ = stream.flush();
            }
        });
        let c = TmdbClient::with_endpoint("key", &format!("http://127.0.0.1:{port}/3"));
        let companies = c.search_companies(" disney ").unwrap();
        assert_eq!(companies.len(), 1);
        assert_eq!(companies[0].id, 420);
        let collections = c.search_collections("star", "it_it").unwrap();
        assert_eq!(collections[0].id, 10);
        let keywords = c.search_keywords("space").unwrap();
        assert_eq!(keywords[0].id, 99);
        let people = c.search_people(" nolan ", "it_it").unwrap();
        assert_eq!(people[0].id, 638);
        assert_eq!(people[0].name, "Person");
        let genres = c.genres(crate::collections::MediaType::Tv, "it_it").unwrap();
        assert_eq!(genres[0].name, "Drama");
        assert_eq!(c.company_details(420).unwrap().name.as_deref(), Some("Company"));
        assert_eq!(c.network_details(213).unwrap().name.as_deref(), Some("Network"));
        assert_eq!(c.person_details_language(638, "it_it").unwrap().name, "Person");

        let paths = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let request = |prefix: &str| {
            paths
                .iter()
                .find(|path| path.starts_with(prefix))
                .unwrap_or_else(|| panic!("missing request {prefix}: {paths:?}"))
                .clone()
        };
        let company_req = request("/3/search/company?");
        assert!(company_req.contains("query=disney"), "{company_req}");
        assert!(company_req.contains("page=1"), "{company_req}");
        assert!(company_req.contains("api_key=key"), "{company_req}");
        let collection_req = request("/3/search/collection?");
        assert!(collection_req.contains("query=star"), "{collection_req}");
        assert!(collection_req.contains("language=it-IT"), "{collection_req}");
        assert!(collection_req.contains("include_adult=false"), "{collection_req}");
        let keyword_req = request("/3/search/keyword?");
        assert!(keyword_req.contains("query=space"), "{keyword_req}");
        assert!(keyword_req.contains("page=1"), "{keyword_req}");
        let person_search_req = request("/3/search/person?");
        assert!(person_search_req.contains("query=nolan"), "{person_search_req}");
        assert!(person_search_req.contains("language=it-IT"), "{person_search_req}");
        assert!(person_search_req.contains("include_adult=false"), "{person_search_req}");
        let genre_req = request("/3/genre/tv/list?");
        assert!(genre_req.contains("language=it-IT"), "{genre_req}");
        assert!(request("/3/company/420?").contains("api_key=key"));
        assert!(request("/3/network/213?").contains("api_key=key"));
        let person_req = request("/3/person/638?");
        assert!(person_req.contains("language=it-IT"), "{person_req}");
    }

    #[test]
    fn external_ids_returns_a_trimmed_imdb_id() {
        let response: ExternalIdsResponse = serde_json::from_value(serde_json::json!({
            "imdb_id": " tt10872600 "
        }))
        .unwrap();
        assert_eq!(trimmed_imdb_id(&response).as_deref(), Some("tt10872600"));

        let none: ExternalIdsResponse = serde_json::from_value(serde_json::json!({
            "imdb_id": "not-an-imdb-id"
        }))
        .unwrap();
        assert_eq!(trimmed_imdb_id(&none), None);
    }

    #[test]
    fn cache_serves_the_second_call_without_a_second_fetch() {
        let cache = ResponseCache::default();
        let flights = Flights::default();
        let key = cache_key(API_BASE, "/movie/603");
        let calls = AtomicUsize::new(0);
        let first = cached_json(&cache, &flights, key.clone(), || {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(serde_json::json!({"id": 603}))
        })
        .unwrap();
        let second = cached_json(&cache, &flights, key, || {
            panic!("a fresh cached response must not trigger another fetch")
        })
        .unwrap();
        assert_eq!(first, second);
        assert!(Arc::ptr_eq(&first, &second), "a hit must return the cached Arc, not a deep clone");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn concurrent_misses_share_one_fetch() {
        let cache = ResponseCache::default();
        let flights = Flights::default();
        let calls = AtomicUsize::new(0);
        let key = cache_key(API_BASE, "/movie/603");
        let barrier = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                let (cache, flights, calls, key, barrier) =
                    (&cache, &flights, &calls, &key, &barrier);
                scope.spawn(move || {
                    barrier.wait();
                    let value = cached_json(cache, flights, key.clone(), || {
                        calls.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(50));
                        Ok(serde_json::json!({"id": 603}))
                    })
                    .unwrap();
                    assert_eq!(value["id"], 603);
                });
            }
        });
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_panicking_leader_releases_its_waiters_to_retry() {
        // Before the FlightClaim guard, a panic inside the leader's fetch left `done` false and
        // the key in the map, so this waiter would have hung on the Condvar forever.
        let cache = ResponseCache::default();
        let flights = Flights::default();
        let key = cache_key(API_BASE, "/movie/603");
        let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        // `Receiver` is not `Sync`, so the leader thread borrows it through a Mutex.
        let release_rx = Mutex::new(release_rx);
        let waiter_calls = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            let leader = scope.spawn(|| {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    cached_json(&cache, &flights, key.clone(), || {
                        let _ = started_tx.send(());
                        let _ = release_rx.lock().unwrap_or_else(|error| error.into_inner()).recv();
                        panic!("leader fetch panicked");
                    })
                }))
            });
            started_rx.recv().unwrap();
            let waiter = scope.spawn(|| {
                cached_json(&cache, &flights, key.clone(), || {
                    waiter_calls.fetch_add(1, Ordering::SeqCst);
                    Ok(serde_json::json!({"id": 603}))
                })
            });
            // Let the waiter reach the gate while the leader is still inside fetch(), then let
            // the leader panic: unwinding drops the claim, which wakes the waiter to retry.
            std::thread::sleep(Duration::from_millis(50));
            release_tx.send(()).unwrap();
            let leader_result = leader.join().unwrap();
            assert!(leader_result.is_err(), "the leader's fetch panicked");
            let waited = waiter.join().unwrap().expect("a released waiter retries and succeeds");
            assert_eq!(waited["id"], 603);
        });
        assert_eq!(waiter_calls.load(Ordering::SeqCst), 1, "the released waiter becomes the next leader");
        assert!(flights.lock().unwrap().is_empty(), "the panicked flight must not linger");
    }

    #[test]
    fn cache_key_names_the_base_never_the_api_key() {
        let real = cache_key(API_BASE, "/movie/603");
        let fixture = cache_key("http://127.0.0.1:9/3", "/movie/603");
        assert_ne!(real, fixture, "the same path on a different origin is a different entry");
        assert_eq!(real.0, API_BASE);
        // By construction there is no key material to leak: changing only the
        // client's api_key cannot change the key a lookup is stored under.
        let other_key_same_base = cache_key(API_BASE, "/movie/603");
        assert_eq!(real, other_key_same_base);
    }

    #[test]
    fn byte_budget_evicts_oldest_first_instead_of_clearing_all() {
        // {"v":"a"} serializes to 9 bytes; a 27-byte budget holds exactly three.
        let mut cache: HashMap<CacheKey, CacheEntry> = HashMap::new();
        let val = |s: &str| Arc::new(serde_json::json!({"v": s}));
        for (path, s) in [("/1", "a"), ("/2", "b"), ("/3", "c")] {
            assert!(insert_cached(&mut cache, cache_key(API_BASE, path), val(s), 27));
        }
        assert_eq!(cache.len(), 3);
        // The fourth insert evicts only the oldest entry, not the whole cache.
        assert!(insert_cached(&mut cache, cache_key(API_BASE, "/4"), val("d"), 27));
        assert!(!cache.contains_key(&cache_key(API_BASE, "/1")), "oldest must be evicted");
        for path in ["/2", "/3", "/4"] {
            assert!(cache.contains_key(&cache_key(API_BASE, path)), "{path} must survive");
        }
        assert!(cache.values().map(|e| e.2).sum::<usize>() <= 27);
    }

    #[test]
    fn byte_budget_rejects_one_oversized_entry_and_refreshes_replaced_keys() {
        let mut cache: HashMap<CacheKey, CacheEntry> = HashMap::new();
        let val = |s: &str| Arc::new(serde_json::json!({"v": s}));
        assert!(insert_cached(&mut cache, cache_key(API_BASE, "/1"), val("a"), 27));
        assert!(insert_cached(&mut cache, cache_key(API_BASE, "/2"), val("b"), 27));
        assert!(insert_cached(&mut cache, cache_key(API_BASE, "/3"), val("c"), 27));
        // Re-inserting /1 makes it newest, so the next insert evicts /2.
        assert!(insert_cached(&mut cache, cache_key(API_BASE, "/1"), val("a"), 27));
        assert!(insert_cached(&mut cache, cache_key(API_BASE, "/4"), val("d"), 27));
        assert!(!cache.contains_key(&cache_key(API_BASE, "/2")));
        assert!(cache.contains_key(&cache_key(API_BASE, "/1")));
        // A single entry bigger than the whole budget is returned to its caller
        // by cached_json but never stored.
        let big = Arc::new(serde_json::json!({"v": "x".repeat(100)}));
        assert!(!insert_cached(&mut cache, cache_key(API_BASE, "/big"), big, 27));
        assert!(!cache.contains_key(&cache_key(API_BASE, "/big")));
    }
}
