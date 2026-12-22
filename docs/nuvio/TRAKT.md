# Trakt public-list client (Nuvio Native, fork-owned)

This document describes the Trakt client in `plx_stremio` (`rust-modules/stremio/src/trakt.rs`)
and the pure collection-source mapping in `rust-modules/stremio/src/collections.rs`. The in-process
PMS shim uses them to resolve Nuvio collection folders whose source is `provider: "trakt"` and,
later, the collection editor's Trakt list metadata, search, trending and popular pickers.

Only **public** lists are supported. Every request sends the public client headers
`trakt-api-key: <client id>` and `trakt-api-version: 2`; there is no user OAuth token and private
lists are not requested.

## Public API (the shim codes against exactly this)

```rust
pub struct TraktClient { /* Clone, Debug (redacted), Default */ }

impl TraktClient {
    pub fn from_env() -> Option<Self>;          // process-wide; None when no TRAKT_CLIENT_ID
    pub fn new() -> Self;                       // runtime TRAKT_CLIENT_ID, else option_env!; blank => configured()==false
    pub fn with_endpoint(client_id: &str, api_base: &str) -> Self; // loopback tests/fixtures
    pub fn configured(&self) -> bool;
    pub fn list_details(&self, id_or_slug: &str) -> Result<TraktListSummary>;
    pub fn list_items(
        &self,
        list_id: i64,
        media_type: MediaType,
        sort_by: &str,
        sort_how: &str,
        page: u32,
    ) -> Result<TraktListPage>;
    pub fn list_import_metadata(&self, input: &str) -> Result<TraktListMetadata>;
    pub fn search_lists(&self, query: &str) -> Result<Vec<TraktListSearchResult>>;
    pub fn trending_lists(&self) -> Result<Vec<TraktListSearchResult>>;
    pub fn popular_lists(&self) -> Result<Vec<TraktListSearchResult>>;
}

pub fn trakt_image_base() -> Option<&'static str>;
pub fn normalize_trakt_image_url(raw: &str) -> Option<String>;
pub fn first_trakt_image(values: Option<&[String]>) -> Option<String>;
```

`Result`/`Error` come from `plx_stremio::model`. A network call on an unconfigured client returns
`Err(Error::NoAddon)` **before** touching the HTTP door, so an unset client id makes no request.
`Debug` on the client prints only `configured`, never the id.

### Configuration

- `TRAKT_CLIENT_ID`: runtime environment first (so the loopback harness can override a binary built
  with a key), then compile-time `option_env!("TRAKT_CLIENT_ID")`. The Makefile loads the key from
  the gitignored `rust-modules/stremio/nuvio.local.env` and passes it to cargo only when set,
  including it hashed in the build stamp; tracked files never hold the value. A blank or unset id
  leaves the rest of the app working and disables only Trakt sources.
- `TRAKT_API_BASE`: loopback-only endpoint override (`http://127.0.0.1:PORT`), default
  `https://api.trakt.tv`.
- `TRAKT_IMAGE_BASE`: loopback-only base prefixed to root-relative fixture image paths; unset in
  production.
- `from_env()` freezes the configuration once per process, matching `TmdbClient::from_env`.

### HTTP seam

The client uses `addon_http::request_status_with_headers`, which sends
`Accept: application/json` plus the two Trakt headers and calls
`plx_net::net::request_result_with_headers`. Because the request carries headers it takes the
no-redirect path, so the client id is never replayed to a redirect target. The net layer's
existing header callback keeps a bounded copy of the **final** hop's headers (cleared on every
status line, at most 64 lines and 4 KiB per value) so the client can read
`X-Pagination-Page-Count`; failures still surface as `Error::Network`, and no URL or header value is
logged.

### Wire types

All public serde types derive `Clone, Debug, Default, Serialize, Deserialize`, carry
`#[serde(default)]` at the container level, and expose `pub` fields, so a missing field never fails
a whole response. Names mirror the live Trakt API:

- `TraktIds { trakt, slug, imdb, tmdb, tvdb }`
- `TraktImages { fanart, poster, logo, clearart, banner, thumb }` — each an optional list of URL
  strings; `trakt.tv` commonly omits the `https://` scheme.
- `TraktMedia { title, year, ids, tagline, overview, released, first_aired, runtime, country,
  status, rating, genres, certification, languages, original_title, images }` — movies populate
  `released`, shows populate `first_aired`.
- `TraktListItem { rank, id, listed_at, notes, type_, movie, show }` (`type_` is wire `type`).
- `TraktListIds { trakt, slug }`, `TraktListImages { posters }`, `TraktUser { username, name }`,
  `TraktListSummary { name, description, privacy, share_link, type_, display_numbers,
  allow_comments, sort_by, sort_how, item_count, comment_count, likes, created_at, updated_at, ids,
  user, images }`.
- `TraktProminentList { like_count, comment_count, list }` (trending/popular rows) and
  `TraktSearchResult { score, type_, list }`.
- Client result types: `TraktListPage { items, page_count }`,
  `TraktListMetadata { title, cover_image_url, trakt_list_id }`, and
  `TraktListSearchResult { trakt_list_id, title, subtitle, cover_image_url, sort_by, sort_how }`.

## Endpoints and parameters

The pure helpers in `plx_stremio::collections` own path and query construction; the shim never
builds URLs itself.

| Call | Request | Notes |
|---|---|---|
| folder items | `GET /lists/{id}/items/{movie\|show}?extended=full%2Cimages&page={n}&limit=50&sort_by={sort}&sort_how={asc\|desc}` | `page` starts at 1; sort defaults `rank` / `asc`; page count from `X-Pagination-Page-Count` (absent ⇒ current page, so no extra page is invented) |
| list details | `GET /lists/{id-or-slug}?extended=full%2Cimages` | HTTP 204 means missing/private and is surfaced as `Error::Status(404)` |
| list metadata | parse the input, then `list_details` | accepts a bare positive numeric id, `?id=`/`&id=`, `trakt.tv/lists/<id-or-slug>`, `trakt.tv/users/<user>/lists/<slug>`, or a bare `[A-Za-z0-9_-]+` slug; `traktListId` prefers `ids.trakt`, else a numeric path reference |
| search | `GET /search/list?query={q}&extended=full%2Cimages&page=1&limit=20` | blank/whitespace query returns empty **without a request**; rows whose `type` is not `list` are dropped |
| trending | `GET /lists/trending?extended=full%2Cimages&page=1&limit=20` | prominent rows use outer `like_count` over `list.likes` |
| popular | `GET /lists/popular?extended=full%2Cimages&page=1&limit=20` | same row mapping |

Picker rows use `title` from the list name (blank ⇒ `Trakt List {id}`), a subtitle joining the
owner username, `"{n} items"` and `"{n} likes"` with ` • ` (empty ⇒ `Trakt public list`), the first
poster image, and the list's normalized `sort_by` / `sort_how`.

## Collection source mapping (pure)

`plx_stremio::collections` mirrors `TraktPublicListSourceResolver` from NuvioTV (Android TV):

- **Request shape.** `MediaType::Movie` maps to `/movie`, `MediaType::Tv` to `/show`. `sortBy`
  normalizes to one of `rank`, `added`, `title`, `released`, `runtime`, `popularity`, `percentage`,
  `votes` (default `rank`); `sortHow` normalizes to `asc`/`desc` (default `asc`). Page size is 50.
- **Paging.** The shim maps one page with `collections::trakt_list_previews`; `hasMore` is
  `page < page_count && !items.is_empty()`. `skipStep` is 50, `supportsSkip` equals `hasMore`, and
  `nextSkip = (page - 1) * 50 + 50` only while more pages exist. The folder-page cache key includes
  the profile, addon-set fingerprint, the source's normalized signature (provider, id, media type,
  sort, preserved extras) and page; faults are not cached.
- **Preview IDs** follow `normalizeContentId`: non-blank IMDb id first, else `tmdb:<n>` (positive),
  else `trakt:<n>` (positive), else slug fallback `movie:<slug>` / `series:<slug>`. A row without a
  non-blank title or any usable id is dropped. Rows are de-duplicated on `type:id` in server order.
- **Preview fields.** `type` is `movie` / `series`; poster is first `poster` else first `fanart`;
  background is first `fanart` else `banner` else `thumb` else `poster`; logo is first `logo` else
  `clearart`; `releaseInfo` is `year` else the first four characters of `released` (movies) /
  `first_aired` (shows); rating is the string form of Trakt's `rating`; `runtime` is `"{n} min"`
  only when `n > 0`; overview/genres/certification map directly (blank overview/certification stay
  absent).
- **Image URLs** mirror `TraktImageUtils.toTraktImageUrl`: trim, upgrade `http://` to `https://`,
  add `https:` to `//…`, prepend `https://` to bare host paths, and keep a root-relative path only
  for the loopback fixture (prefixed with `TRAKT_IMAGE_BASE` when configured). Blank entries are
  skipped.
- **Synthetic detail keys.** A preview id of `tmdb:<n>` is mapped by the shim's shared
  `collection_item_row` path to the existing synthetic TMDB ratingKey, so opening it is the ordinary
  Detail page and Play resolves streams through installed addons. IMDb/trakt/slug ids keep the
  ordinary preview-row flow.

## Error messages and failure isolation

The shim maps client failures to the official strings:

- HTTP 401/403/404 (and a 204 list-details answer) ⇒ `Trakt list not found or not public`
- HTTP 429 ⇒ `Trakt rate limit reached`
- other non-2xx status ⇒ `Could not load Trakt list ({code})`
- transport/parse failure ⇒ `Trakt request failed`
- unconfigured client id ⇒ `Trakt source is not available` (plus one info log per process,
  `nuvio collections: TRAKT_CLIENT_ID is not configured; Trakt sources are disabled`)

A failed source is isolated to its tab/row in the folder page and never blanks the folder or other
sources. A missing client id disables only Trakt sources; TMDB, addons and the rest of the app keep
working.

## Tests and fixtures

- `cargo test -p plx_stremio --lib trakt` grades wire-shape decoding, unconfigured-client no-request
  and redacted `Debug`, image URL normalization, and a loopback server that checks request paths,
  headers, query parameters (`extended`, `page`, `limit`, sort), pagination header capture,
  metadata input parsing, picker row mapping, 204≈404 and 401/403/429/500 status propagation.
- `cargo test -p plx_stremio --lib collections` grades the pure Trakt helpers against recorded
  Trakt API responses under `rust-modules/stremio/tests/fixtures/trakt_*.json` (ids, title/year
  fallbacks, image fallbacks, IMDb/TMDB/trakt/slug precedence, dedup, request params and input
  parsing).
- `cargo test -p plx_pmsshim --lib shim_collections` grades the resolver's movie/show pages, paging
  cursors and error-state strings against a loopback Trakt endpoint.
- `cargo test -p plx_net --lib response_header_tests` grades bounded final-hop header capture.
- Host scenes `fork-collections-trakt` and `fork-collections-trakt-detail` in
  `tests/nuvio-fork-scenes.json` drive `tests/fixtures/nuvio-collections-trakt-sim.json` through
  `tools/nuvio-trakt-fixture.py` (`TRAKT_API_BASE`, `TRAKT_IMAGE_BASE`, `TRAKT_CLIENT_ID` fixture
  env); see `SIM-LOOP.md` and `COLLECTIONS.md` §8. Live Trakt network calls are not part of the
  hermetic host loop or CI; the recorded fixtures cover the wire shapes.
