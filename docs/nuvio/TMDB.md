# TMDB enrichment client (Nuvio Native, fork-owned)

This document describes the TMDB client in `plx_stremio` (`rust-modules/stremio/src/addons_tmdb.rs`).
The in-process PMS shim uses it to enrich the rows it builds: cast on detail rows, a "More Like
This" hub, the title logo (`clearLogo`), clickable person pages with biography and filmography,
trailers, and franchise shelves. This is Nuvio-only — upstream PlxNative talks to Plex, not TMDB.

## Public API (the shim codes against exactly this)

```rust
pub struct TmdbClient { /* Clone, Debug (redacted), Default */ }

impl TmdbClient {
    pub fn new() -> Self;                                   // option_env!("TMDB_API_KEY") -> std::env; blank/unset => configured()==false
    pub fn from_env() -> Option<Self>;                      // the old fork's constructor: None when unconfigured
    pub fn configured(&self) -> bool;
    pub fn movie_details(&self, id: u64) -> Result<TmdbMovieDetails>;
    pub fn tv_details(&self, id: u64) -> Result<TmdbShowDetails>;
    pub fn movie_id(&self, id: &str) -> Result<Option<u64>>;
    pub fn series_id(&self, id: &str) -> Result<Option<u64>>;
    pub fn movie_external_ids(&self, id: u64) -> Result<Option<String>>;
    pub fn external_ids(&self, id: u64) -> Result<Option<String>>;  // old alias
    pub fn tv_external_ids(&self, id: u64) -> Result<Option<String>>;
    pub fn credits(&self, movie_id: u64) -> Result<Vec<TmdbCast>>;
    pub fn recommendations(&self, movie_id: u64) -> Result<Vec<TmdbMovie>>;
    pub fn videos(&self, movie_id: u64) -> Result<Vec<TmdbVideo>>;
    pub fn person_details(&self, id: u64) -> Result<TmdbPerson>;
    pub fn person_credits(&self, id: u64) -> Result<Vec<TmdbCredit>>;  // cast-only filmography
    pub fn person_career(&self, id: u64) -> Result<TmdbCombinedCredits>;
    pub fn collection_details(&self, id: u64) -> Result<TmdbCollection>;
}
```

`Result`/`Error` come from `plx_stremio::model`. A network call on an unconfigured client returns
`Err(Error::NoAddon)` **before** touching the HTTP door, so an unset key makes no request — but
`movie_id`/`series_id` short-circuit first: a direct TMDB id (`tmdb:N`, numeric) returns
`Ok(Some(N))` and any other non-`tt` id `Ok(None)`, configured or not.
`Debug` on the client prints only `configured`, never the key.

### Types

All public serde types derive `Clone, Debug, Default, Serialize, Deserialize`, carry
`#[serde(default)]` at the container level, and have all fields `pub`, so a missing field never
fails a whole response. The fields are exactly:

- `TmdbCast { id, name, character, profile_path }` — TMDB's cast row (the shim builds Plex
  `Role[]` rows from it); `id` is TMDB's person id — the synthetic person key
  (`TMDB_PERSON_KEY_BASE + id`) is made downstream in the shim.
- `TmdbCredit { id, name, title, overview, poster_path, backdrop_path, release_date, first_air_date, character, job, department, profile_path, media_type }` — one combined-credit row. `TmdbCredit::movie()` / `::show()` turn it into the WORK the person appeared in, so a filmography row shows that title's poster, synopsis and year rather than the person's face.
- `TmdbGenre { id, name }`, `TmdbCollectionRef { id, name }`, `TmdbMovie { id, title, overview, release_date, runtime, backdrop_path, poster_path, genres, vote_average, belongs_to_collection }`, `TmdbCollection { id, name, overview, poster_path, backdrop_path, parts }`.
- `TmdbShow { id, name, overview, first_air_date, backdrop_path, poster_path, genres, vote_average }` — a show spells a movie's `title`/`release_date` as `name`/`first_air_date`. `vote_average` is TMDB's audience score on the 0–10 scale (`None` when TMDB publishes no vote); the shim merges it into a detail row's `Rating[]` as the `themoviedb://image.rating` audience entry, which the shared renderer prints as a percentage beside the IMDb/RT entries — detail rows only, never a hub row.
- `TmdbPerson { id, name, biography, birthday, deathday, place_of_birth, known_for_department, profile_path }`.
- `TmdbVideo { id, key, site, name, type_ }` (`type_` is the wire `type`), `TmdbVideos { results }`.
- `TmdbCredits { cast: Vec<TmdbCast>, crew: Vec<TmdbCredit> }` — cast rows carry the character,
  crew rows carry department/job for the filmography's tabs.
- `TmdbLogo { file_path, iso_639_1 }`, `TmdbImages { logos }`, `TmdbRecommendations { results }`, `TmdbShowRecommendations { results }`.
- `TmdbMovieDetails` and `TmdbShowDetails` — the wire fields are `id`, title/name, release/first-air
  date, `backdrop_path`, `belongs_to_collection`, `credits`, `recommendations`, `images`, `videos`
  (`images`/`videos` optional). In Rust the extra fields are held through `#[serde(flatten)] movie:
  TmdbMovie` / `show: TmdbShow`, so the JSON stays flat while the structs stay factored.
- `TmdbCombinedCredits { cast: Vec<TmdbCredit>, crew: Vec<TmdbCredit> }`.

## One request per title

`movie_details` and `tv_details` each fetch once, with one of two append sets:

| Constant | Append | Used by |
| --- | --- | --- |
| `DETAIL_APPENDS_TILE` | `credits,recommendations,images,videos` | a **synthetic** TMDB detail row (`tmdb_details_row`, `tmdb_show_details_row`): no addon `meta` is consulted first, so `images.logos` is its first logo source; when TMDB names none, the same title's cached (or once-fetched) meta wordmark is the fallback |
| `DETAIL_APPENDS_ENRICH` | `credits,recommendations,videos` | the default for a key with no addon `meta` behind it (a synthetic card); a real addon-backed read builds its own set, below |

A real addon-backed read builds its set per title in `shim_pms.rs::enrich_appends`, from the `Meta`
the read already holds — ask for what is missing, and nothing else:

- `credits` and `recommendations` **always**: no addon names a TMDB person id (the cast shelf's
  click-through and the filmography behind it) or a recommendation list (the Related shelf's only
  source).
- `videos` **always**. An addon meta may name one trailer — Cinemeta and Nuvio's catalogs often name
  exactly one — but TMDB's `videos` is a *set*, so the append widens the shelf instead of skipping
  it. The leg costs ≈7 KB on a request that is paid for anyway, and `trailer_candidates` keeps the
  addon's own ids first, then merges TMDB's behind them deduped by YouTube id. The only thing still
  gated on the meta naming nothing is its *live* network fallback: a title whose shelf already has
  an id never pays a second details call.
- `images` only when the addon's meta has **no** wordmark. It is roughly half the answer (≈76 KB of
  ≈154 KB on `movie/603`), so a title whose addon supplied a logo never pays for it, and a thin
  addon gets a real logo instead of the text fallback.

`enrich_row` and `/related` compute the set from the same cached meta, so a detail open keeps
making **one** request: both halves name the same URL and share the cache entry.

The other half of the rule is `shim_pms.rs::tmdb_fill`: the same response fills the row fields the
addon left **blank** — `summary` from `overview`, `thumb` from `poster_path`, `art` from
`backdrop_path`, `clearLogo` from `images.logos` — and those fills are written back into the meta
cache, so a later open needs no TMDB call for them. A field the addon supplied is never overwritten.
The vote is not a blank-fill: it is kept in the enrichment row (`score`, with `score_fetched`
marking that a completed fetch asked for it) and merged into the row's `Rating[]` on every detail
read, promoting the flat IMDb pair first when the row has no array yet, so no addon score is lost.

Do not add separate `/credits`, `/recommendations`, `/images` or `/videos` calls — trailers ride in
the same append and are the only source a synthetic related-show key has. `/collection/{id}` is the
one extra hop, for a film that belongs to a franchise. `/person/{id}` and
`/person/{id}/combined_credits` are the two requests behind a person's header and filmography (they
share the cache).

Responses are cached in memory for **15 minutes**, keyed by `(api_key, path)`. Clones of a client
share one cache. The cache is bounded to 512 entries; when full it drops expired entries, then
clears wholesale — a bound on work/memory, never on reachable content.

## ID resolution: `movie_results` vs `tv_results`

`direct_tmdb_id` resolves `tmdb:123`, `123` and `tmdb603` locally with no request. IMDb `tt…` ids
go through `GET /find/{id}?external_source=imdb_id`, cached under the same key for both helpers
(one request serves both). `movie_id` reads `movie_results`; `series_id` reads `tv_results` from
that same answer. On the `/find` path, using `movie_id` for a series returns `None` and drops
the cast, so match the helper to the kind for IMDb ids. A direct `tmdb:N`/numeric series id is
the exception: it returns `Some(N)` from either helper, and the caller then goes to `/movie/{n}`
or `/tv/{n}` accordingly. `crate::addons::content_level_id` first strips
episode suffixes (`tt0944947:1:2` → `tt0944947`). The shim checks `Meta::moviedb_id` (Cinemeta's
`moviedb_id`) before either helper, so a Cinemeta title never reaches `/find`.

`movie_external_ids` / `tv_external_ids` read `/movie|tv/{id}/external_ids`, trim the `imdb_id`,
and keep it only when it starts with `tt`.

## Where TMDB is allowed (owner's rule)

TMDB is **only** for the detail page and its children: cast, title logo (`clearLogo`), landscape
`art`, trailers, More Like This, franchise collections, and the audience-score entry (`vote_average`
as `themoviedb://image.rating`, merged into the detail row's `Rating[]` beside any IMDb/RT entries
the addon sent; a missing or zero vote emits no entry). It is never used while building a hub.

No TMDB image is published as a `thumb` on any title row. The synthetic
related/collection fallback row (`tmdb_fallback_row`) may publish a TMDB `art` for a
detail-page child shelf; it is not an addon catalog row. The poster is chosen by the
item's **own** id, not by a
resolved IMDb id, in `poster_url(type, id, original)`: a literal `tt…` id of at least seven digits
is rewritten by `AddonBackend::poster` to the BetterPosters IMDb-form `?rs=RT` URL, and a
`tmdb:<n>` id is rewritten in `poster_url` itself to the TMDB form of the same generated poster
(`https://btttr.cc/poster/tmdb/poster-default/{movie|series}-{n}.jpg?rs=RT` — btttr resolves the
TMDB id server-side; the bytes are identical to the IMDb form). The TMDB form is a pure string
build from the id the card already carries: stable for the title's life, so the URL-keyed image
cache reuses the one fetched image, and no IMDb pairing is ever looked up for a poster. The
original addon/TMDB poster is registered as the `/photo` fallback either way. Every other id
keeps the addon's original (`shim_backend.rs` `AddonBackend::poster`; `poster_url` in
`shim_pms.rs`). `imdb_base` is **not** called
on the poster path; it serves account identity/watch mirroring and `addon_id_for` translation
(`shim_pms.rs:2929-2948`, `:3692-3734`). The in-memory `Shim::imdb_ids` map (512 entries, negatives
cached) and the durable `IMDB_TMDB` table are those two directions, not a poster lookup.

`art` and `clearLogo` on real rows are the addon's `background` and `logo` verbatim
(`shim_pms.rs:4077`, `:4082-4085`). TMDB backdrops and logos are published only on synthetic TMDB
detail rows (`shim_pms.rs:5580-5585`, `:5639-5644` via `tmdb_image`/`tmdb_logo` at `:947-967`), with
one fallback: when TMDB names no logo, a synthetic row draws the same title's addon-meta wordmark
instead of omitting `clearLogo`; enrichment never overwrites a real row's artwork
(`:4174-4268`). A vector (`.svg`) wordmark is not a candidate on either side: the app's decoder
is raster-only, so `tmdb_logo` (and every later serve/backfill decision, `drawable_logo`) skips
the vectors TMDB often lists first and takes the raster, or the addon's raster logo.
`UltraBlurColors` is derived from
the poster actually chosen. The complete shipped behavior, including `/photo` fallbacks and
app-side logo ink fitting, is in `PMSSHIM.md` §7–8.

## Filmography

The person page's cast/crew rows are built from `TmdbCredit::movie()` / `::show()` and ordered
newest first, undated last. The rows are remembered in the shim so the page's batched
`/library/metadata/{csv}` caption read is answered locally. `person_credits()` supplies the
cast-only filmography the `/library/people/{id}/media` route uses.

## Single-flight choice

This fork has **no** `plx_base::flight`, so `addons_tmdb.rs` implements a tiny local per-key
single-flight (a `Mutex<HashMap<key, Arc<Flight>>>` of `Condvar` gates) inside the module.
Concurrent detail reads miss the cache together — the item leg and the related/extras legs
beside it ask for the same TMDB answers; the second waits for the first download instead of
issuing a duplicate request. On error the key is released so a waiter retries rather
than inheriting a failure. The `concurrent_misses_share_one_fetch` test proves one fetch for four
simultaneous misses.

## Build wiring

`TMDB_API_KEY` is injected at compile time (`option_env!("TMDB_API_KEY")`) with a runtime
`std::env` fallback. `TMDB_API_BASE` and `TMDB_IMAGE_BASE` are also honored as overrides for the
hermetic fixtures; production leaves them at the TMDB defaults. The Makefile reads the key from the gitignored
`rust-modules/stremio/nuvio.local.env`, passes it to cargo via `NUVIO_ENV_VARS`/`TELEMETRY_ENV`,
and folds its **hash** into `TELEMETRY_CFG` (never writing the value to a tracked file). When the
key is unset the hash contribution is empty, so the build stamp — and the binary's behavior — is
byte-for-byte what it was without this feature. Never log the key; `Debug` on `TmdbClient` is
redacted and `addon_http` logs no URLs.

## Tests

`cargo test -p plx_stremio --lib addons_tmdb` (no network): `moviedb_id` number/string decoding,
`movie_results` vs `tv_results` extraction from fake JSON, direct ids and unconfigured clients
making no request, trimmed `external_ids`, cache reuse without a second fetch, and single-flight
sharing.
