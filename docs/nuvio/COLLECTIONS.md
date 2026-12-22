# Nuvio collections in Nuvio Native

Design record for Nuvio collections with no functional parity gap from NuvioTVSmart (the official
webOS/Tizen Nuvio app). **Implemented slice by slice; see §8 for landed slices and open gaps —
owner decisions are settled in §9.** Companion
documents: `ARCHITECTURE.md` (components
and the one redb store), `PMSSHIM.md` (HTTP and account seams), `TMDB.md`, `TRAKT.md`, `WATCH-PROGRESS.md`
(account sync and pull/push conventions), `docs/sans-io-guide.md` and
`rust-modules/data/src/AGENTS.md` (the store/job recipe), `rust-modules/ui/src/CLAUDE.md` and
`rust-modules/screens/src/CLAUDE.md` (the UI system and screen rules).

"Nuvio collections" here is the app's home-layout feature: a collection is a list of folders, each
folder is a list of sources (addon catalogs, TMDB sources, Trakt lists), and the folders draw as
cards on Home. It is **not** the Plex collections page or the TMDB franchise shelves described in
`FEATURE.md`; those keep their own code and vocabulary.

## Parity definition

Parity means the NuvioTVSmart Collections **capability and behaviour**: every stored field, every
source provider and resolution rule, both layouts' folder-page modes, the Home row and hero
behaviour, the editor and sync semantics, and the focus extras (focus art/GIF, glow, hero video,
title logo, emoji, shapes). It does **not** mean porting the official React/DOM screens or matching
their pixel geometry: our pages are composed from `plx_ui`/`plx_screens` (the `cards::Shelf` /
`cards::Grid` system, forms and pickers). That visual-system difference is the one accepted
non-parity; everything in the matrix below is closed or recorded as an explicit decision.

The reference implementations, read as the specification:

- NuvioTVSmart (webOS/Tizen): `js/data/local/collectionsStore.js`,
  `js/core/profile/collectionSyncService.js`, `js/core/collections/collectionSourceResolver.js`,
  `js/core/collections/collectionEditorModel.js`, `js/ui/screens/collection/*`,
  `js/ui/screens/home/homeScreenHelpers-05-normalize-collection-folder-item.js`,
  `js/ui/screens/home/homeScreenMethods-12-sync-collection-hero-media.js`,
  `js/ui/screens/home/homeScreenMethods-22-pick-initial-hero.js` (`sortAndFilterRows`),
  `js/ui/screens/home/collectionFolderExpansion.test.mjs`.
- NuvioTV (Android TV): `domain/model/Collection.kt`,
  `data/local/CollectionsDataStore.kt` (+ `CollectionsDataStoreSourceMigrationTest.kt`),
  `core/tmdb/TmdbCollectionSourceResolver.kt`,
  `core/trakt/TraktPublicListSourceResolver.kt`, `ui/screens/collection/FolderDetailViewModel.kt`.
- Real packs used as fixtures: Nuvio Perfect Collections (8 collections, 83 folders, 174 addon
  sources, all `aio-metadata`), Kaptain's Mega v0.61 (mixed TMDB, Trakt and addon), and
  `mali-king/nuvio-collections` (native TMDB rails including watch-provider and director sources).

Those repositories are not vendored. When the upstream model changes, re-read them before changing
the types here.

## 1. The data model

```
Collection
  id, title, backdropImageUrl, pinToTop, focusGlowEnabled, viewMode, showAllTab
  folders[]
    id, title, tileShape, hideTitle, coverImageUrl, heroBackdropUrl, coverEmoji,
    titleLogoUrl, focusGifUrl, focusGifEnabled, heroVideoUrl
    sources[]  (new)   | catalogSources[] (legacy addon-only projection)
      provider = "addon"  : addonId, addonBaseUrl?, type, catalogId, genre?
      provider = "tmdb"   : tmdbSourceType, tmdbId?, title, mediaType, sortBy, filters
      provider = "trakt"  : traktListId, title, mediaType, sortBy, sortHow
```

Defaults and normalisation (follow `collectionsStore.js` first, `CollectionsDataStore.kt` second;
they differ only on the empty-`sources` edge, where the web client falls back to `catalogSources`):

| field | default / rule |
|---|---|
| `viewMode` | `TABBED_GRID`; `ROWS` and `FOLLOW_LAYOUT` preserved; anything else → `TABBED_GRID` |
| `tileShape` | `SQUARE`; `POSTER`, `LANDSCAPE`; `WIDE` is accepted as `LANDSCAPE` |
| `pinToTop`, `hideTitle`, `focusGlowEnabled`, `focusGifEnabled`, `showAllTab` | booleans; the three `*Enabled`/`showAllTab` default **true** when absent, `pinToTop`/`hideTitle` default false |
| `focusGifUrl` | null/empty when absent |
| folders without `id` or `title`, collections without `id` or `title` | dropped by the normaliser |
| duplicate collection ids | de-duplicated by id (Android `associateBy { it.id }`) |
| `sources` | primary when non-empty; otherwise legacy `catalogSources` with `provider: "addon"` |
| source `provider` | absent → `"addon"`; compared lower-case; unknown providers are dropped from the typed list, never crash the collection |
| addon source required fields | `addonId`, `type`, `catalogId`; `genre` equal to `"None"` / `"null"` / `""` is treated as absent (old packs contain the literal string `"None"`) |
| addon source aliases | `addonBaseUrl` / `addon_base_url` / `baseUrl` / `addonUrl` / `url`, `addonId` / `addon_id`, `catalogId` / `catalog_id`, `type` / `api_type`, optional `addonName`, `catalogName`, `title`, `name` |
| TMDB source | `tmdbSourceType` required, upper-cased (`LIST`, `COLLECTION`, `COMPANY`, `NETWORK`, `DISCOVER`, `PERSON`, `DIRECTOR`); `mediaType` is `MOVIE` or `TV` (any case, default `MOVIE`); `sortBy` default `popularity.desc` — except LIST/COLLECTION, where an unset/popularity sort normalises to `original`; `tmdbId` is absent for `DISCOVER`; `filters` has 18 nullable fields (`withGenres`, `withoutGenres`, `releaseDateGte/Lte`, `voteAverageGte/Lte`, `voteCountGte`, `withOriginalLanguage`, `withOriginCountry`, `withKeywords/withoutKeywords`, `withCompanies/withoutCompanies`, `withNetworks`, `year`, `watchRegion`, `withWatchProviders/withoutWatchProviders`); null is not zero |
| Trakt source | `traktListId` required positive; `mediaType` movie/tv; `sortBy` default `rank`; `sortHow` default `asc` |
| export | keeps `sources` and writes the `catalogSources` projection of the addon sources alongside it, because older clients still read it |

Unknown fields are preserved when a collection is round-tripped (read → edit one field → write),
even though the typed model does not use them. That is how a newer Nuvio client's field survives a
TV edit.

## 2. Parity matrix

| capability | NuvioTVSmart behaviour | requirement here |
|---|---|---|
| account sync | `sync_pull_collections` / `sync_push_collections`, per `p_profile_id`; push debounced 500 ms, full-replace JSON array; backoff on failure; pull at boot, profile switch and foreground | same RPCs, same debounce and full-replace payload, durable push outbox, recent pull on foreground moves Home's content generation |
| local storage | per-profile envelope, deflate-packed (Smart TV 1.3.8); missing profile reads empty, never inherits profile 1; failed durable write does not report success; profile removal drops its row | one redb row per profile, deflated; read-back after write; profile delete cleans the row; durable rows never shed by the cache budget |
| Home rows | one row per non-empty collection of folder cards; `pinToTop` rows first in collection order; remaining rows follow the saved home row order; rows can be disabled | collection rows join the existing hub list (`/hubs`), pinned first, then `HomeCatalogPrefs` order/hidden using keys `collection_<id>`; Settings > Home catalogues lists them |
| folder card | art precedence: card image `coverImageUrl ?? collection.backdropImageUrl`; hero `heroBackdropUrl ?? coverImageUrl ?? collection.backdropImageUrl`; `tileShape`; `titleLogoUrl` over art; `coverEmoji` prefix; `hideTitle` hides the visible name but keeps the accessible name | shared folder-card component in `plx_ui` used by Home and the folder page; all fields above; card press opens the folder page |
| focus extras | focus GIF plays on hover/focus when enabled (classic); modern expands the poster; `focusGlowEnabled` ring; `heroVideoUrl` muted loop in the hero panel | animated focus art (GIF or WebP), glow ring and hero video with static fallback (see §6); per-card gating so only the focused card animates |
| hero | folder items can become Home hero candidates with their backdrop, logo and video | include folder items in Home's existing hero candidate pool with the same precedence |
| folder page | `TABBED_GRID` (one tab per source), `ROWS` (one row per source), `FOLLOW_LAYOUT` (follows the app's home presentation); All tab round-robin merge only when `showAllTab` and ≥2 sources; per-source loading/error; load-more appends de-duplicated | new folder screen over the shared grid/shelf; exact mode and All-tab rules; per-source failure isolated; paging de-duplicates on `${type}:${id}` |
| items | items are ordinary previews; detail and play use the existing app flow; watched badges follow watch state | every source item resolves to an existing `ratingKey` (addon meta or TMDB synthetic key), so Detail, Play, watch marks and scrobble work unchanged |
| sources — addon | match addon by manifest id, else by canonical `addonBaseUrl`; catalog by exact `catalogId` + `type`, else the base id before a comma, else the first installed addon with that id + type; `genre` is the `genre` extra (label " · genre") | same lookup chain against enabled installed addons; same base-id fallback and cross-addon scan; `all`/`anime` types passed through |
| sources — TMDB | seven source types over the bundled key; exact sort mapping; discover filters; network forces TV, status 0\|3\|4 and first-air-date ≤ today; list/collection default to original order; person = cast, director = director crew | new TMDB client methods and mapping to TMDB synthetic previews; exact rules in §4 |
| sources — Trakt | public lists only (client id header, no user OAuth); 50/page; `sort_by`/`sort_how`; 401/403/404 shown as "Trakt list not found or not public", 429 as "Trakt rate limit reached" | new Trakt public-list client; uses the owner-provided Trakt client id, kept outside tracked files (§9); private lists unsupported |
| manager | list collections; new, edit, reorder, delete | fork-owned Settings > Collections page; same actions |
| editor | collection fields; folder add/edit/reorder/delete; source add/edit/reorder/remove; addon catalog picker, TMDB picker/search, Trakt picker/search; shape, hide title, cover, backdrop, logo, emoji, GIF, glow, pin, show-all and view mode | same model edits with our form/picker components; validation matching Android's `validateCollectionsJson`; JSON import/export |
| storage of edits | local write rolls back if the durable write fails; edits trigger a debounced push; remote pull never applies while local edits are in flight | redb write + verify before the screen reports saved; edit session cancels stale pull; outbox retries pushes |
| accessibility and text | folder cards and tabs are focusable and named | every folder card and tab has an a11y id; a folder card names the folder/collection; records follow the existing registry/a11y tables, localization, and text-fit rules |

## 3. Architecture in this fork

```
                 Nuvio account (Supabase)
      sync_pull_collections / sync_push_collections
                    ▲                    │
        plx_stremio::nuvio (REST/RPC)    ▼
  ┌──────────────────────────────────────────────────────────────┐
  │ plx_pmsshim::shim_collections                                │
  │   typed model · normaliser · per-profile cache (redb)        │
  │   source resolvers: addon | tmdb | trakt                     │
  │   folder-page cache (TTL + stale-while-revalidate)           │
  │   art routes · collection HTTP routes                        │
  └───────┬───────────────────────────────┬──────────────────────┘
          │ /hubs rows (folder metadata)   │ /nuvio/collections/...
          ▼                                ▼
  plx_plex client  ◄── HTTP (loopback) ──►  plx_data Sans-IO stores
          │                                  hubs · collection_folders · collections_admin
          ▼
  plx_screens (Home folder cards · folder page · Collections manager/editor)
          │
          ▼
  plx_ui shared components (folder tile, shapes, focus art/glow, cards::Shelf/Grid)
```

### Where the code goes

- **`plx_stremio`**
  - New fork-owned `src/collections.rs`: collection/folder/source types, lenient deserialisation and
    normalisation, the `sources`/`catalogSources` rule, source signatures and cache keys, TMDB/Trakt
    request parameter construction, and the stable JSON projection for export. Pure functions only;
    no IO.
  - `src/nuvio.rs`: `pull_collections(session, profile) -> Result<Vec<Collection>>` (or raw JSON
    plus parse) and `push_collections(session, profile, collections)`; RPC names and body shapes
    from `CollectionSyncService.kt` / `collectionSyncService.js`.
  - `src/addons_tmdb.rs`: the TMDB endpoints and typed rows for LIST, COLLECTION, PERSON/DIRECTOR,
    COMPANY, NETWORK and DISCOVER, plus the search/import-metadata calls the editor needs. Do not
    make the existing detail-enrichment methods depend on collections.
  - New `src/trakt.rs`: public-list client (list details, items, search, trending, popular) over
    the shared HTTPS transport.
  - `src/addons.rs`: expose the addon/catalog lookup used by resolution (manifest id and canonical
    base URL, type/catalog/base-id rules) as one shared helper so the shim does not re-invent it.
- **`plx_nuvio_store`**: one `Table::NuvioCollections` row per profile, or `InstallPrefs` keys
  `profile_collections:<profile>` beside `profile_catalog_prefs:<profile>` (the existing pattern).
  `pmsshim` already depends on `flate2`: store a deflated envelope with a format byte (plain JSON
  and packed envelopes read on migration), one profile per row. Profile deletion removes the row.
  The store's 50 MiB budget must count these durable rows and never shed them as caches.
- **`plx_pmsshim::shim_collections`** (new fork-owned module): owns the in-memory per-profile
  collections, pulls and pushes on worker threads, the resolver cache, error/backoff state, and the
  HTTP routes. Hooks:
  - profile load (`Account::load_profile` / `shim_account.rs`): install the profile's collections
    and pull in the background, like addons then watch pull; never block Home's first paint on the
    network if a durable row exists.
  - boot and foreground (`Shim::refresh_account_cloud`, `shim_core.rs`): refresh on the same
    foreground path as My List / watch, with a per-profile TTL for passive relaunches; a pull that
    changed the set bumps `content_generation`, so Home and an open folder page re-read.
  - profile delete: drop the profile's row and cache.
  - Home: `Shim::hubs` (the same place `catalog_hubs` and Continue Watching are assembled) appends
    collection hub rows; `HomeCatalogPrefs` gains `collection_<collectionId>` row keys so the
    existing order/hidden screen and apply step cover collections. Pinned rows are hoisted before
    the ordered rows exactly as `sortAndFilterRows` does.
  - Routes (fork-owned, beside `/nuvio/streams` and `/nuvio/library`):
    - `GET /nuvio/collections` — the active profile's ordered collection summaries + folder
      metadata for the manager screen.
    - `GET /nuvio/collections/{collection}/{folder}?source=<index>&page=<n>` — paged items for one
      source, plus merged metadata for the All tab and per-source error states.
    - `PUT/POST /nuvio/collections/...` or a control-seam method for manager mutations (see app).
    - art routes for folder art (see §6), so the UI keeps relative server paths.
  - Resolution runs off the frame thread on `pmsshim` workers with bounded concurrency; a folder's
    page is resolved on open (first page only), never for all folders at boot. Cache keys include
    the profile, the source signature and the addon role/set fingerprint; use stale-while-revalidate
    like `CATALOG_CACHE`, and never cache a provider fault as an answer.
- **`plx_plex` / `plx_data`**
  - Extend the hub JSON parsing/models (`plex/src/plex/models.rs`, fork-marked) for a folder hub
    item's collection/folder identity and metadata, and `screens::registry::tile_facts` to convert
    it into the folder tile facts. Home's `HubsStore` then handles landing, ordering and the
    hub-window hold unchanged.
  - New Sans-IO store for folder pages (e.g. `data/src/stores/collection_folders.rs`) following the
    store recipe: `CollectionFoldersCmd { Open, SelectSource, LoadMore, Retry, Close, Reset }`,
    a request with the folder/source/page and client key, a port, and a `StoreJob` body executed by
    the app runner; the step emits jobs and never opens the network. Register it in `Stores`,
    `take_jobs_of`/`has_jobs_of`, the fanning fill lists and the Bridge pump; results land through
    the existing gate. Manager/editor reads and writes go through the same seam (a control trait or
    a store), never from a screen.
- **`plx_screens`**
  - A fork-owned `screens/nuvio_collections/` family: folder page (tabs/rows/follow modes) and the
    Collections manager + editor pages. New `AppArg` variants in `registry.rs` (e.g.
    `NuvioFolder { collection, folder }`, `NuvioCollections`, with editor state carried on the
    screen or a published view model), matching `SCREEN_SHAPES`, the a11y coverage table, dev
    triggers/scenes and `tests/manifest.json`.
  - Home: draw folder items through the shared folder-card path; include them in the hero pool;
    keep focus routing in `FocusEngine` (do not hand-route tabs/cards).
  - Settings entry: Settings > Collections (mirrors the official Smart TV entry) reaching the
    manager; the manager is also reachable without leaving Home's collection rows.
  - A11y: folder cards name their folder (and collection) and open the folder, so they need an id
    and a stable subject identity; tabs are focusable stops with labels. User strings go through
    `locales/` with text-fit tests, as every new screen does.
- **`plx_ui`**
  - Extend the shared card system in place (no per-screen draw code): a folder card/tile variant
    with shape geometry (`POSTER`, `LANDSCAPE`, `SQUARE`), art precedence (cover, collection
    backdrop, emoji/title fallback), `titleLogoUrl` overlay, `hideTitle`, and the shared focus
    glow / animated focus art hooks. Use theme tokens and existing springs/motion; no raw colours,
    sizes or hand-placed text.
- **`plx_screens` input / app**
  - Editor mutations follow the existing fork control pattern (`nuvio::AddonControl`,
    `ProfileControl`): the screen emits an `AppFx`/message, the application calls a boot-registered
    `CollectionsControl` implemented by the shim control seam (write local + bump + queue push) and
    publishes the result; a screen never names `pmsshim`.
  - Profile load/foreground hooks live in `app/boot.rs` / `app/nuvio.rs` next to the existing
    `refresh_account_cloud` and profile-load work; the runner (`app/adapters/stores.rs`) starts the
    new store's jobs like `launch_collection`.
- **Ledger and layering obligations**: `pmsshim` is fork-owned and may hold IO; `screens`/`ui`/
  `data` are scanned machine code, so no new workers, globals, `cfg(test)` forks or wall-clock
  reads in steps; new machines join `ci/machines.ini`; every new `MAX_*` constant gets a
  `ci/list-caps.ini` classification; module references point down per `ci/module-layers.ini`;
  upstream-owned edits carry `Fork Nuvio:` with the reason, and uncommentable edits go in
  `MERGE-AUDIT.md`.

## 4. Source resolution, exactly

### Addon catalog source

1. Candidate addons: enabled installed addons. Match first by manifest id equal to `addonId`, then
   by canonical base URL equal to `addonBaseUrl` (both canonicalised with the addon URL rules).
2. Catalog: exact `catalogId` + `type` on the matched addon; then the catalog id's part before the
   first comma (`catalogId.split(",")[0]`) with the same type on that addon; then scan every
   installed addon for the exact `catalogId` + `type`. The match uses the addon's own catalog
   metadata (its `apiType`/`type`, which can be `movie`, `series`, `all`, `anime`, …).
3. Fetch through the existing addon catalog call, with `skip`/`skipStep` as the catalog's extras
   declare and `genre` as the extra when present and not `"None"`/`"null"`. Tab label is the
   catalog's display name (or source `title`/`catalogName`/`catalogId`) plus ` · <genre>` when one
   is set.
4. Missing addon or catalog is a per-source error ("Addon not found" / catalog not found); the rest
   of the folder still loads. The pack's "install AIOMetadata first" rule falls out of this.
5. **Native TMDB fallback.** When that error is `Addon not found` or `Catalog not found` and the
   source carries an AIO Metadata-shaped catalog id (`tmdb.*`, `trakt.recommendations.*`, `mal.*`),
   the shim resolves the page through the existing TMDB client instead of surfacing the addon
   error: the id's exact AIO discover parameters (provider ids/region/vote floors, release/status
   filters, genre/company/keyword ids, decade/runtime/language/origin-country rules) map onto
   `/discover/{movie|tv}` and `/trending/{movie|tv}/week` with 20-item pages. `trakt.recommendations.*`
   falls back to trending and `mal.*` to anime-filtered TMDB discover; any other catalog still
   reports the addon error.

### TMDB source

All requests use the existing TMDB client (the fork's configured key; collections use it
regardless of any detail-enrichment toggle) and the language setting used for other TMDB reads.

| source type | request | rules |
|---|---|---|
| `LIST` | `GET 3/list/{tmdbId}?language&page` | items may be movie or tv; page from `page`/`total_pages`; sort default `original`; non-original sorts are applied to the page items like the official resolver (vote average, vote count, release date descending) |
| `COLLECTION` | `GET 3/collection/{tmdbId}?language` | movie parts; single page; default `original` |
| `PERSON` / `DIRECTOR` | `GET 3/person/{tmdbId}/combined_credits?language` | filter by `mediaType`; `DIRECTOR` keeps crew with job `Director`, `PERSON` keeps cast; de-duplicate, sort by the source's `sortBy` |
| `COMPANY` | discover movie or tv with `with_companies={tmdbId}` | `mediaType` selects movie/tv |
| `NETWORK` | discover tv (always TV, whatever `mediaType` says) with `with_networks={tmdbId}`, `first_air_date.lte = today`, `with_status = 0\|3\|4` | `sortBy` mapped to tv values |
| `DISCOVER` | discover movie or tv with the filter set | page 20 results; `hasMore` from page < total_pages and non-empty items; `watchRegion` defaults to `US` only when a watch-provider filter is used; `withWatchMonetizationTypes = flatrate\|free\|ads\|rent\|buy` when `withWatchProviders` is set |

Sort values: `original`, `popularity.desc`, `vote_average.desc`, `vote_count.desc`,
`primary_release_date.desc`, `first_air_date.desc`. Movie/tv cross-mapping mirrors the official
resolver (`first_air_date.desc` ↔ `primary_release_date.desc`). Filters are passed only when
non-null — an unset filter is never sent as zero (the Smart TV 1.3.8 fix). Results map to
`tmdb:<id>` previews and allocate/reuse the synthetic TMDB ratingKeys the shim already uses, so
opening one is an ordinary Detail page and Play resolves streams through installed addons.

### Trakt source

Public lists only, with a Trakt client id header (`trakt-api-key`, `trakt-api-version: 2`) and no
user OAuth (private lists are out of scope in the official clients too):

- items: `GET https://api.trakt.tv/lists/{traktListId}/items/{movie|show}?extended=full,images&page={n}&limit=50&sort_by={sortBy}&sort_how={sortHow}`;
  page count from `X-Pagination-Page-Count`; hasMore while page < count and items non-empty;
  `skipStep` 50 / `nextSkip` step only while more pages exist.
- sortBy values `rank`, `added`, `title`, `released`, `runtime`, `popularity`, `percentage`,
  `votes`; sortHow `asc`/`desc`; defaults `rank`/`asc`.
- Preview ids prefer IMDb id, then `tmdb:<n>`, then `trakt:<n>`, then slug fallback
  (`movie:<slug>` / `series:<slug>`); poster = poster else fanart, backdrop = fanart else banner
  else thumb else poster, logo = logo else clearart; Trakt image paths normalize to HTTPS and
  `releaseInfo` is `year` else the first four characters of `released`/`first_aired` (blank title
  or no usable id drops the row; duplicates on `type:id` are skipped in server order).
- 401/403/404 (and a 204 details answer as 404) render `"Trakt list not found or not public"`;
  429 renders `"Trakt rate limit reached"`; other statuses render
  `"Could not load Trakt list ({code})"`; an unset client id logs the reason once and reports
  `"Trakt source is not available"` for only that source.

Editor-only metadata/search endpoints (source titles and covers, TMDB person/company/collection/
keyword/genre search, Trakt list search/trending/popular) use the same clients; they are not on the
Home or folder-page critical path. Client contract and mapping: `TRAKT.md`.

### Folder composition

- Source order is the order in `sources`.
- `TABBED_GRID`: one source per tab; `ROWS`: one horizontal row per source; `FOLLOW_LAYOUT`:
  rendered with the app's current home presentation rules (our equivalent of following the layout
  setting).
- All tab: only when `showAllTab` is true and there are at least two sources. It interleaves the
  sources round-robin (source 1 item 1, source 2 item 1, …), skipping duplicate `type:id`, and
  continues to interleave as further pages arrive. This matches `roundRobinMerge`; it is not a
  concatenation.
- Every source keeps its own page cursor, `hasMore`, loading and error state. One source failing
  never blanks the folder or the other tabs.
- Unknown/uninstalled addons, malformed sources and unsupported providers are skipped with a
  recorded reason (visible in logs; optionally shown in an empty tab), never a crash.

## 5. Screens and behaviour

### Home

- A collection becomes a row only when it has at least one normalised folder; its cards are the
  folders in stored order.
- Ordering matches `sortAndFilterRows`: pinned collection rows first in collection order, then all
  rows (catalogs and unpinned collections) in the saved `HomeCatalogPrefs` order; disabled/hidden
  rows stay hidden. Collection order/pin come from the account JSON; row order/hide are local
  per-profile preferences in the existing redb record, editable from Settings > Home catalogues.
- Card art: card image = `coverImageUrl`, else the collection's `backdropImageUrl`; hero media =
  `heroBackdropUrl`, else cover, else collection backdrop; `titleLogoUrl` is drawn only over the
  folder-page header/hero art, not over Home folder cards (their cover/focus art already carries
  the branding); `coverEmoji` prefixes the title (hidden with the title when `hideTitle` is set,
  which hides only the visible title — the accessible name always keeps it). `tileShape` selects
  the poster, landscape or square folder card. Transparent pack art draws over the shared dark
  card ground, never straight on the page.
- Focus: `focusGlowEnabled` draws the shared focus ring; a focused folder card with
  `focusGifEnabled` and `focusGifUrl` plays the animated focus art (static cover first, then the
  animation, streamed frame by frame so it starts on the first decoded frame and never drops back
  to the static cover for a frame that has not decoded yet); in the hero, a focused/pinned folder
  with `heroVideoUrl` plays a muted loop when the corresponding capability is available, otherwise
  its static hero art stands.
- Home includes folder items in the existing hero candidate pool with their own backdrop/logo/
  title semantics (`heroSource: collection`), so a pinned collection can own the billboard the way
  NuvioSmart's hero does.
- Painting Home needs only the collections JSON and folder metadata: no source resolution runs
  until a folder is opened.

### Folder page

- Header/hero uses the folder's own `heroBackdropUrl`/cover/logo/emoji/hide-title rules (hidden
  title still names the page for accessibility).
- Renders `TABBED_GRID`, `ROWS` or `FOLLOW_LAYOUT` from `collection.viewMode`; the All tab follows
  the `showAllTab` + ≥2-sources rule. Tab/source labels use the official labels (catalog name with
  ` · genre`, TMDB/Trakt source `title` or fallback).
- Paging is per source (and per All tab), with load-more, de-duplication on `type:id`, and
  per-source retry. Loading skeletons and a source error stay inside their tab/row; a folder with
  no resolvable sources shows an empty state.
- Items are ordinary previews: OK/Play uses the existing Detail/Play path, watched marks come from
  the existing watch state, and the folder page participates in the existing focus restore and
  scroll-remember rules. Returning from a folder keeps Home's focus and scroll.
- Refresh: the open folder re-reads when collections change or a source's cached page goes stale; it
  does not rebuild the page on every foreground.

### Collections manager and editor (Smart TV parity)

- Settings > Collections opens the manager: the active profile's collections in order, each row
  offering reorder, edit and delete, plus "New". Push payloads are per profile; switching profile
  switches the visible set.
- The editor mirrors `collectionEditorModel` / `collectionEditorScreen` capabilities:
  - collection: title, view mode (three values), show-all tab, pin to top, focus glow, backdrop URL;
  - folder: title, tile shape, hide title, cover, hero backdrop, logo URL, emoji, focus GIF URL and
    enable, hero video URL; add/edit/reorder/delete folders;
  - sources per folder: add/edit/reorder/remove. Addon picker lists enabled installed addons and
    their catalogs (type, catalog id, optional genre) and writes `addonId`, `type`, `catalogId`,
    `genre`, plus `addonName`/`catalogName` when known. TMDB picker picks the source type, media
    type, sort and nullable filters; ID fields parse a bare number, a TMDB URL or `?id=`; search
    fields use TMDB company/collection/keyword/person/genres endpoints and auto-fill title/cover
    from the import-metadata calls. Trakt picker searches/trends/popular lists or parses a public
    list URL/slug, sets media type, sortBy and sortHow.
  - validation follows Android's `validateCollectionsJson`: non-empty array, collection id/title/
    folders required, folder id/title/sources required, valid tile shapes, addon source required
    fields, TMDB `tmdbSourceType`, Trakt positive numeric `traktListId`; error text names the
    collection/folder/source index. JSON import/export uses the same validation.
- Saving: the typed edit is applied onto the preserved raw JSON (unknown fields survive), written
  to redb and verified; a failed durable write leaves the previous value and reports failure (no
  false "saved"). A successful write bumps the collections revision and queues a debounced push
  (500 ms), with backoff and a durable outbox entry retried on boot/foreground. The push payload is
  the full profile array with `catalogSources` projected alongside `sources`.
- Pull/edit interaction: opening the editor takes a fresh pull if the last one is stale, and a pull
  arriving while the editor is open never replaces the draft being edited; on close/back the saved
  state wins. Cross-device edits remain last-writer-wins at the server (official full-replace
  behaviour); the TV never pushes from a stale read without an explicit save.

## 6. Artwork and motion

- **Art routes.** Folder art (cover, hero backdrop, title logo, focus GIF, hero video) and
  collection backdrops load through stable shim paths such as
  `/nuvio/collections/art/{collection}/{folder}/{role}?v={url-hash}`, not by inlining long or
  `data:` URLs into hub JSON. The shim 302s to the remote HTTPS URL or decodes `data:` URLs itself;
  the poster pipeline resolves the same path through `/photo/:/transcode`, where the shim's photo
  proxy returns remote bytes (the PMS fetch does not follow redirects) with a bounded fetch cap.
  The `v` hash changes when the URL changes;
  same-URL refreshed content (Dynamic Backdrops are regenerated monthly at a fixed URL) relies on
  the existing `imgcache` stale-after-24h refresh lane — do not pin collection art forever.
- **Shapes.** Extend the shared tile geometry for `POSTER`, `LANDSCAPE`, `SQUARE`; the folder-card
  component is shared by Home and the folder page. A card with no art draws the emoji/title
  fallback, never a blank rectangle.
- **Animated focus art (GIF and WebP).** The poster worker decodes GIF (`gif` codec) and animated
  WebP (`image`'s WebP `AnimationDecoder`, backed by `image-webp`) off the frame thread; static
  WebP focus art is accepted as a one-frame image within the RGBA budget. Decode under the shared
  caps (1024 px animated canvas, 180 frames, 16 MiB stored RGBA, 30 s; a longer or malformed
  animation is refused whole). A long animated WebP whose full-resolution frames would exceed the
  budget is stored downscaled to the biggest folder-card box (420×375) and/or smaller so every
  stored frame fits 16 MiB; the card then crops/upscales from that bounded canvas. Animated WebP
  streams frame by frame: the `ANMF` delays/duration and full frame count publish up front while
  `FocusGifInfo::decoded` grows with the decoder, and the card maps elapsed time only onto
  decoded frames (`playable_frame_at`), holding the newest decoded frame and prefetching only the
  next decoded frame — a frame that has not decoded yet never causes a fallback to the static
  cover. Upload frames as they are shown; hold only a two-frame window, stop and release on
  blur/navigation, and show the static cover until frame 0 is ready. Folder covers and animated
  frames sit on the shared sheened `CARD_PLACEHOLDER` card ground because the pack's art is often
  a transparent logo. It runs only while a card is focused (and enabled); the GIF/WebP motion path
  still needs TV evidence, not a sim-only pass.
- **Focus glow.** One shared card focus effect (existing focus-ring/glow machinery plus a theme
  token), gated by `focusGlowEnabled`; no per-screen shader or bespoke draw.
- **Hero video.** `heroVideoUrl` is in scope, gated by a TV feasibility spike before its
  implementation is committed (owner decision, §9). The preferred path is a muted, looping preview
  surface in the hero using the existing Feed/media preview path (hardware decode where available),
  gated to a visible focused/hero card, one at a time, cancelled on blur/navigation, with static
  hero art underneath and on any failure. If the TV cannot composite a hero surface without
  disturbing the UI plane or its frame budget, that spike's result decides the alternative (e.g. a
  bounded preview session); it is not silently dropped.
  **Deferred (owner, 2026-12-22):** slice 7 is not being implemented now. `heroVideoUrl` is still
  stored and round-tripped as a collection field, but there is no hero-video preview surface and no
  slice-7 spike; the hero keeps its static art until the owner reopens the slice (§8, §9). The
  slice 9 audit confirms this is the only open §2 capability.
- **Emoji.** The bundled monochrome Noto Emoji face (`pkg/appfont-emoji.ttf`, astral mirroring in
  `base/src/fontcov.rs`) draws the cover emoji set; monochrome is the settled choice (§9). NuvioSmart
  draws colour emoji in its DOM; a colour glyph atlas is explicitly out of scope.
- **SVG logos.** A `titleLogoUrl` may be an SVG or a PNG/WebP/JPEG; rasterise SVG through the
  existing vector path (`src/svg.c` / the shim's logo conversion) or hide the logo if it cannot
  decode — never draw an empty box.

## 7. Storage, account sync and failure handling

- **Pull**: `POST /rest/v1/rpc/sync_pull_collections {"p_profile_id": n}`; the reply row's
  `collections_json` (or `collectionsJson`) holds the array (accept an array directly too). Empty
  remote does not wipe a non-empty local set; no row means keep local. Merge nothing: collections
  are a per-profile document, replaced whole as the official clients do.
- **Push**: `POST /rest/v1/rpc/sync_push_collections {"p_profile_id": n, "p_collections_json": [...]}`
  (full array, `catalogSources` projected). Never push without a local edit; never push while
  signed out or for a synthetic/signed-out profile; a failed push logs only the status and queues
  in the durable outbox, with backoff, retried at boot and foreground; no response body is logged.
- **Storage**: one compressed row per profile in redb; read-back verified; missing profile reads
  empty; legacy plain JSON is accepted and repacked; profile deletion cleans the row; the durable
  row is exempt from cache shedding. Cover/backdrop/logo URLs may be HTTPS or `data:` URLs (owner
  decision, §9); `data:` values can be large, so the normaliser enforces per-collection/folder/
  source counts and JSON size caps (classified in `ci/list-caps.ini`), refusing an import whole
  rather than truncating.
- **Failure isolation**: a failed addon/TMDB/Trakt source degrades to an error in that source's
  tab/row (cache keeps stale pages while revalidating); a pull failure keeps the durable
  collections and retries; a push failure keeps the local edit and retries via outbox; a missing
  TMDB key or Trakt client id disables only that provider's sources, and the reason is logged.

## 8. Implementation slices and evidence

Owner-set ship order (§9): **Milestone A — viewer** (slices 1–7), then **Milestone B — editor**
(slice 8), then the final parity audit (slice 9). Each slice lands behind working code and its own
evidence; `make check` runs once when the owner asks to push, and the ARM cross-build plus
`make check-nodef` follow the repo rules.

Evidence status (2026-12-22): slices 1–6 and slice 8 are landed (`7c53006fa`, `ab810c043`,
`afa213270`, `9fb386ae8`, `2a74121f6`, slice 6 Trakt provider commit `30d416e66`, slice 8
`099cd07ef`); slice 7 is deferred by the owner (below); slice 9 (final parity audit) is landed in
this tree with the matrix closed below and hero video recorded as the one open capability. `make
check` has not run for the slice series yet; focused unit tests and host/TV evidence are recorded
per slice.

1. **Model, sync, storage (pure + store).** `plx_stremio::collections` normaliser with fixture tests
   over the three real packs; RPC request/response tests in `nuvio`; redb row round-trip, deflate
   migration, missing-profile, delete cleanup. Exit: host unit tests green.
2. **Shim service + addon resolution.** Pull/push workers and hooks; addon lookup chain; folder
   paging API; source cache and error states; `/hubs` collection rows with folder metadata;
   Home catalog prefs keys. Exit: shim tests with a fake backend and the Perfect Collections
   fixture; a 174-source profile boot makes zero source fetches.
3. **Data layer + Home row + folder page.** Hub folder items through `HubsStore`; folder-page store
   with jobs/landings; folder screen modes and All-tab merge; item navigation to Detail/Play,
   watched marks, a11y ids. Exit: sim scenes with screenshots (host loop) and store/replay tests.
4. **Folder card parity and motion.** Shapes, art precedence, emoji/logo/hide title, glow, animated
   focus art (GIF and WebP); hero candidate inclusion; image cache busting/revalidation. Exit: host
   tests plus TV capture of focus GIF/glow and an FPS walk on the real set (animated focus decode
   cannot be proven on the host alone). **Landed (`9fb386ae8`); TV evidence recorded below;
   animated WebP added in the post-audit fix below (host tests only).**
5. **TMDB provider.** Endpoints, sort/filter mapping, search/import metadata, mapping to synthetic
   keys and Detail/Play. Exit: resolver unit tests with recorded TMDB responses and a TMDB-only
   pack scene (mali-king subset) in the host loop. **Landed (`2a74121f6`); evidence in
   `TMDB.md`.**
6. **Trakt provider.** Public-list client and mapping, error states; needs the owner-supplied
   Trakt client id (kept outside tracked files). Exit: unit tests over recorded list payloads and
   a Trakt-source scene. **Landed (2026-12-22); evidence in `TRAKT.md` and below.**
7. **Hero video feasibility spike and implementation.** Run the TV spike once slice 4's hero card
   exists; record frame/memory evidence and choose the surface; then implement muted looping hero
   video with static fallback. Gates Milestone A sign-off. **Deferred by the owner on 2026-12-22;
   not implemented.**
8. **Manager, editor, import/export, push outbox (Milestone B).** Manager and editor screens with
   all fields and pickers, validation, save/rollback/outbox, JSON import/export. Exit: screen/form
   tests, mock account push/pull tests, sim scenes. No real-account writes in tests. **Landed
   (2026-12-22); host evidence below.**
9. **Final parity audit.** Close the matrix in §2 entry by entry with host/sim/TV evidence; update
   `FEATURE.md`, `VALIDATION.md` and this document. **Landed (2026-12-22); matrix closed below;
   hero video remains the one open gap.**

### Parity audit — slice 9 (2026-12-22)

The §2 matrix is closed entry by entry against the tree after slices 1–6, 8 and 9. **Closed**
means the capability and its failure rules are implemented with host unit/mock evidence and, where
listed, host-sim scenes; TV device evidence exists only where slice 4 recorded it, and no TV claim
is made for slices 6, 8 or 9. The visual-system difference in the parity definition stands as the
accepted non-parity.

| §2 capability | status | implementation | evidence |
|---|---|---|---|
| account sync | closed | `plx_stremio::nuvio` pull/push RPCs; shim profile-load, foreground, 500 ms debounced push, durable outbox with 1–30 min backoff, full-replace payload with `catalogSources`; pending outbox blocks pull; a changed set bumps `content_generation` | shim `mock_account_push_and_pull_respect_outbox_and_durable_state`, `local_save_verifies_durable_row_queues_outbox_and_forget_cleans_profile`; `plx_plex nuvio_collections` draft/control tests; host only (loopback mock account) |
| local storage | closed | one deflated `Table::NuvioCollections` row per profile with format byte; write/read-back verify with rollback; legacy plain repack; missing profile empty; corrupt rows error; profile delete/erase cleans row; durable rows exempt from cache shedding | shim round-trip/missing-profile/delete/legacy/corrupt tests; `nuvio-store` budget/durable-row test; host only |
| Home rows | closed | `/hubs` collection rows for non-empty collections; pinned rows first then `HomeCatalogPrefs` order/hidden on `collection_<id>`; Settings > Home catalogues lists collection rows (localized group label fixed in slice 9) | shim `home_rows_order_pinned_collections_first_and_respect_prefs_hidden`, `a_174_source_profile_boot_makes_zero_source_fetches`; scenes `fork-collections-folder`, `fork-collections-rows`; host only |
| folder card | closed | shared `plx_ui::folder_card` used by Home and the folder-page header; `POSTER`/`LANDSCAPE`/`SQUARE`; cover→collection backdrop and hero→cover→backdrop precedence; logo over art; emoji prefix/hidden-title accessible name; card press opens the folder page | `plx_ui` folder shape/art tests; `home` collection-folder hero/a11y tests; shim `folder_metadata_uses_art_precedence_emoji_hide_title_and_focus_fields`; scene `fork-collections-focus-art`; slice 4 TV panel captures (card shapes/rim) |
| focus extras | closed except hero video | focus art (GIF or animated WebP; static WebP as one frame) decodes on the bounded poster worker (1024 px animated canvas, 180 frames, 16 MiB stored RGBA, 30 s, two-frame window; long WebP loops stored downscaled to fit), plays only while focused, releases on blur; shared focus glow gated by `focusGlowEnabled`; `heroVideoUrl` stored/round-tripped only — no hero video surface (slice 7 owner-deferred) | GIF and WebP cap/worker tests (animated WebP fixtures, static WebP, adaptive downscale, over-cap refusal); slice 4 TV six-frame GIF walk, unfocused static cover, focus rim capture and `bench collections-focus` (report-only FPS); **hero video open gap** |
| hero | closed for static hero; hero video deferred | folder cards join the Home hero candidate pool (`nuvio.collection.*` hubs) with hero title/logo/backdrop precedence | `home` collection-folder hero tests; shim metadata precedence test; no hero-video claim (slice 7 deferred) |
| folder page | closed | `TABBED_GRID`, `ROWS`, `FOLLOW_LAYOUT`; All tab only for `showAllTab` + ≥2 sources with round-robin `type:id` de-duplication; per-source loading/error/retry and paging; slice 9 `Reload` re-reads an open folder when collections change while keeping the chosen tab and dropping superseded landings; stale source cache revalidated on request | `plx_screens nuvio_collections` 17/17; `plx_data collection_folders` 4/4 (incl. reload); shim `folder_paging_caches_hits_does_not_cache_faults_and_merges_all_tab`; scenes `fork-collections-folder`, `fork-collections-rows`, `fork-collections-item-detail`; host only |
| items | closed | items are ordinary previews mapped to real/synthetic `ratingKey`s; Detail/Play/watch/scrobble use the existing flow; watch-mark edits reach folder copies in place | shim `folder_items_with_tmdb_ids_get_synthetic_detail_keys`; `plx_data` edit-in-place test; scenes `fork-collections-item-detail`, `fork-collections-tmdb-detail`, `fork-collections-trakt-detail`; host only |
| sources — addon | closed | shared `AddonSet::resolve_collection_catalog` chain (enabled addon id → canonical base URL; exact catalog+type → id before comma → all enabled addons); `skip`/`skipStep` and genre extra (skips `None`/`null`/empty); `all`/`anime` types pass through; per-source not-found errors | `plx_stremio` addon lookup-chain tests; shim paging/fixture tests (8 collections/83 folders/174 sources, zero fetches at boot); scenes `fork-collections-folder`, `fork-collections-rows`; host only |
| sources — TMDB | closed | seven source types over the existing TMDB client/language setting; list/collection/person/director/company/network/discover endpoints; exact sort mapping; network forces TV with status `0\|3\|4` and first-air-date ≤ today; watch-provider defaults and monetization; nullable filters omitted when unset; synthetic TMDB previews | `plx_stremio` TMDB mapping tests; shim `tmdb_sources_resolve_endpoints_filters_and_paging_through_the_client`; scenes `fork-collections-tmdb`, `fork-collections-tmdb-detail`; host only |
| sources — Trakt | closed | public-list-only client with `trakt-api-key`/`trakt-api-version: 2`, 50/page, sort pair, page count from header, exact id/image/fallback/dedup mapping, official 401/403/404/429/error strings, missing-id logged once; no OAuth/private lists | `plx_stremio` `trakt` 7 + collections fixture tests; shim `trakt_sources_resolve_paging_and_error_states_through_the_client`; scenes `fork-collections-trakt`, `fork-collections-trakt-detail`; host only (client id in gitignored local env) |
| manager | closed | Settings > Collections always reachable; active-profile list, new/edit, reorder, delete (with confirmation), JSON import/export; profile switch shows that profile's set | `plx_screens settings::nuvio_collections` 9/9; shim manager CRUD tests; scenes `fork-collections-manager`, `fork-collections-editor`; host only |
| editor | closed | all collection/folder/source fields incl. shapes, hide title, cover/backdrop/logo/emoji/GIF/glow/pin/show-all/view mode; folder/source add/edit/reorder/delete; addon catalog picker; TMDB picker/search/filter/nullable filters/import metadata; Trakt search/trending/popular/URL/slug metadata; strict Android-style validation with index-named errors; unknown fields preserved | screen form-fit/transition/picker/refusal tests; shim manager CRUD + TMDB/Trakt lookup tests; `plx_stremio collections` strict-validator tests; scene `fork-collections-editor`; host only |
| storage of edits | closed | durable write + verify before saved; rollback on failed write; debounced push/outbox; isolated draft; editor-open fresh pull; remote pull refused while outbox/edits in flight; request-sequenced write outcomes keep draft/JSON on error | `plx_plex nuvio_collections` 3/3; shim save/outbox/mock-account tests; screen refusal tests; host only |
| accessibility and text | closed | registry/a11y table covers `NuvioFolder` and `SettingsPage::NuvioCollections`; folder cards name folder + collection; tabs have labels/subject; strings in the catalog (slice 9 fixed folder-page `All`/`Source N` and Home-catalogues `Collections` labels); all shipped-language form-fit test | `the_page_answers_accessibility_ids`, `tabs_are_named_and_copying_the_card_crosses_nothing`, folder a11y conformance; `settings::nuvio_collections::manager_and_editor_forms_fit_every_shipped_language`; `ci/check-localization.py`; host only |

The audit found and fixed three issues before closing the matrix: two remaining folder-page labels
(`All` and the `Source N` fallback, including ROWS headings) bypassed the catalog, and Settings >
Home catalogues showed the shim's bare `Collections` label; all now use existing catalog keys
(`browse_library_all`, `nuvio_collections_source`, `nuvio_collections_title`). The open folder
page also did not re-read when a pull or local edit changed the collections document;
`CollectionFoldersCmd::Reload` now preserves the chosen tab, drops superseded landings and issues a
fresh request (the shim serves a fresh cache hit or revalidates a stale page). Foreground still
leaves an open folder untouched unless account content actually changed.

### Recorded device evidence — slice 4 (2026-12-22)

Owner-approved debug-install run on the physical set (`com.nuvionative.app.debug`, webOS 10.3.1):
`make FLAVOR=debug ARM_PROFILE=release` then
`make FLAVOR=debug ARM_PROFILE=release deploy`; `python3 tools/arm_profile_guard.py --flavor debug`
reports `binary profile: release`. The fixture was staged at
`/tmp/com.nuvionative.app.debug/nuvio-collections-sim.json` and the interactive session booted
with `--trigger nuviocollections=<that path>` (`start` claimed the TV lock and released it on
`stop`). Exact commands and the scene definition are in `TV-LOOP.md` and
`tests/nuvio-tv-collections-scenes.json`.

- **Boot and a11y:** `route=home`, `nuvio: dev collections seeded 2 collection(s) for profile 1`;
  `state` listed `home.shelf.1.card.0` `Movies — Local Collection` and `home.shelf.1.card.1`
  `Fallback Tile — Local Collection`, with the `ROWS` folder shelf on `home.shelf.2.card.0`.
  D-pad travel from the hero through Continue Watching to `home.shelf.1.card.0`, then down to
  `home.shelf.2.card.0` and down again to a normal shelf card, worked on the same boot.
- **Focus GIF:** focusing `home.shelf.1.card.0` and taking six 1920x1080 panel captures
  (`com.webos.service.capture/executeOneShot`) about 120 ms apart, the card centre pixel walked
  srgb(90,50,90) → (110,40,75) → (50,70,120) → (70,60,105) → (90,50,90) → (50,70,120), the four
  frames of the fixture GIF looping on the TV. With focus moved to the next card, the same
  unfocused card showed its static cover at srgb(101,105,174).
- **Focus glow/rise:** comparing the same shelf with card 0 focused vs card 1 focused, the focused
  `SQUARE` card 1 is lifted/enlarged and its rim is lit — left-edge pixel srgb(67,127,127) focused
  vs srgb(36,36,38) in the unfocused capture. Both fixture collections set `focusGlowEnabled: true`.
- **FPS walk:** `bench collections-focus PASS` — route `home`, `loop samples=56, median=58,
  robust_min=53, drift=+2.8`, `fps median=54` (reported, not gated), `worstframe n=61, max=118.2ms`
  and `FRAMEDROP lines=40, worst=118.2ms`; the 118.2 ms sample is the boot/first-mount transient
  before the walk. The two walk legs reported `worst=26.4ms, drops=2, peak=26.4ms` and
  `worst=32.5ms, drops=8, peak=32.5ms`. The scene declares no floor yet (report-only until a
  release baseline); the log is `/tmp/opencode/tv-slice4-bench/bench-collections-focus.log`.
- **Not claimed:** the debug install only, one set/firmware, one walk; no stable-install, hero
  video or other-firmware claim. Panel captures and the scene log are local evidence, not tracked
  binaries.

### Recorded host evidence — slice 6 (2026-12-22)

Focused host evidence on the sealed `nuviolive` simulator (host only, no TV claim):

- `cargo test -p plx_stremio --lib` — 118 passed, 1 ignored (unrelated seedpipe engine test),
  including `trakt` (7) and the new `collections` Trakt helpers/fixture tests.
- `cargo test -p plx_pmsshim --lib shim_collections` — 14 passed, including
  `trakt_sources_resolve_paging_and_error_states_through_the_client` (movie/show pages, paging
  cursors, 401/403/404/429/500 and unconfigured errors, query params).
- `cargo test -p plx_net --lib response_header_tests` — 14 passed, including final-hop bounded
  response-header capture for `X-Pagination-Page-Count`.
- Host scenes `fork-collections-trakt` (ROWS folder resolves both movie and show Trakt sources) and
  `fork-collections-trakt-detail` (a `tmdb:<id>` Trakt item opens the ordinary Detail page) pass
  against `tools/nuvio-trakt-fixture.py`; `make check-nodef` passed after the slice 6 Rust edits.
- No TV device run is claimed for slice 6: the client is plain HTTPS JSON and image URLs, with the
  Trakt fixture driving the host check; the owner's private client id stayed in the gitignored
  local env and no live Trakt request is part of the host loop.

### Recorded host evidence — slice 8 (2026-12-22)

Focused host evidence on the sealed `nuviolive` simulator and host unit suites (host only, no TV
device claim):

- `cargo test -p plx_plex --lib nuvio_collections` — 3 passed: draft isolation across published
  pulls, export `catalogSources` projection and inert control until the app registers it.
- `cargo test -p plx_pmsshim --lib shim_collections` — 17 passed: manager CRUD, strict validation
  errors, unknown-field preservation, addon catalog inventory, TMDB/Trakt loopback picker lookups,
  and mock-account push/pull/outbox backoff over loopback RPC (no real-account writes).
- `cargo test -p plx_screens --lib settings::nuvio_collections` — 9 passed: every manager/editor/
  picker form fits all shipped languages, manager/editor transitions, Back discards the draft,
  folder/source add/edit/reorder/delete, addon/TMDB/Trakt pickers, and refusal paths keep the
  draft/JSON and show their reason.
- `cargo test -p plx_stremio --lib collections` — strict editor validation (non-empty array,
  required collection/folder/source fields, tile shapes, provider fields, index-named errors) and
  unknown-field round-trips pass alongside the provider fixture tests.
- `make check-nodef` passed after the slice 8 Rust edits.
- Host scenes `fork-collections-manager` (seeded manager rows) and `fork-collections-editor`
  (manager → collection → folder rows on the same Settings page) pass on the sealed host loop.
  The scenes boot `settings=collections` and seed through `nuviocollections`; the real push/pull
  path is covered by the loopback mock-account shim tests, never a household account.

### Recorded host evidence — slice 9 (2026-12-22)

Final parity audit on the sealed host loop and focused host unit suites (host only; no new TV
device claim):

- `cargo test -p plx_data --lib collection_folders` — 4 passed, including
  `reload_rebuilds_the_open_page_and_keeps_the_chosen_tab` (reload keeps the selected tab, drops a
  stale-generation landing, reissues the header probe, and is a no-op with no open page).
- `cargo test -p plx_screens --lib nuvio_collections` — 17 passed (9 Settings manager/editor tests
  plus 8 folder-screen tests), including all shipped-language form fit, a11y ids/naming, modes,
  paging and refusal paths after the localization fixes.
- `cargo test -p plx_screens --lib home_catalogues` — 5 passed, including the all-shipped-language
  form fit with a collection row rendering the localized group label.
- `make check-nodef` and `cargo check -p plxnative-modules --features devtriggers` passed after the
  slice 9 edits; `ci/check-localization.py`, `ci/check-language-lists.py`,
  `ci/check-module-layers.py`, `ci/check-list-caps.py`, `ci/check-plex-requests.py`,
  `ci/check-statics.sh`, `tools/fork-file-owner.py --audit` and `git diff --check` passed.
- The §2 audit above closes every matrix row with the host/sim/TV evidence recorded in slices 1–8
  plus the slice 9 fixes. On the final tree the existing host scenes `fork-collections-manager`,
  `fork-collections-editor`, `fork-collections-folder` and `fork-collections-rows` pass 1/1 PASS
  each (no new host scene was added). The one open capability is hero video (`heroVideoUrl` stored
  only, no preview surface or TV spike), recorded as the owner-deferred slice 7 gap.

### Post-audit fix — animated WebP focus art (2026-12-22)

The Perfect Collections community pack's `focusGifUrl` assets are `.webp`: 39 animated loops
(367–1000 px edges, 20–156 frames, 2.0–7.7 s loops) and 44 static focus stills, while the slice 4
focus decoder accepted only GIF (`GIF87a`/`GIF89a`) and failed every WebP metadata decode. The
poster worker's decoder now dispatches GIF or WebP by container:

- Animated WebP decodes every frame through `image`'s `WebPDecoder`/`AnimationDecoder`. Its RIFF
  `ANMF` headers are counted first so over-limit loops are refused before decoding. The frame cap
  is 180 (the pack's longest loop is 156); the existing 16 MiB RGBA budget is kept by storing long
  loops downscaled to the biggest folder-card art box (420×375) and, if needed, smaller — all
  frame timings are preserved, and the card crops/upscales from the bounded stored canvas.
- Static WebP focus art is decoded as a one-frame image under the RGBA budget and stored inside
  the card box, so the pack's static focus stills display instead of falling back to the cover.
- Malformed or over-cap WebP falls back to the static cover. No wire paths changed; the existing
  `focusGifUrl` field and shim art route already serve `.webp`.

Host evidence: `cargo test -p plxnative-modules --lib focus_gif` — 7 passed, including 4×4 and
500×300 two-frame lossless animated WebP fixtures (delays, frame pixels, `FocusGifInfo::frame_at`
wraparound, adaptive downscale to 420×252), static WebP (small and 500×300 downscaled), adaptive
dimension-budget checks for the pack's 90/156/38-frame shapes, and refusal cases (over-cap
dimensions, duration, frame count, malformed input). This is a host decoder result; no new TV
device capture was taken, and the slice 4 TV evidence above remains the fixture GIF walk.

### Post-audit regression fixes — reliability, layout, focus motion (2026-12-22)

After the debug install of `b6a67e1e1` the owner reported a crashed/frozen Home, Home emptying,
a TMDB/source error when opening a folder, landscape card gaps and broken focus GIF/WebP motion.
The fixes below are host-only evidence until a fresh device run; no TV claim is made for them.

- **Addon source resolution (`Addon not found`).** The Perfect Collections pack's sources name
  `addonId: "aio-metadata"` while the installed AIO Metadata manifest id is `com.aio.metadata`;
  `AddonSet::resolve_collection_catalog` returned `AddonNotFound` before trying the cross-addon
  exact catalog scan. The addon lookup is now optional: match the addon by id/base URL and scan its
  catalogs (exact id, then comma-prefix), then scan every enabled addon for the exact
  `catalogId` + `type`. `AddonNotFound` now means the source named an addon the set does not have;
  a matched addon with an unknown catalog reports `CatalogNotFound`. Host: `plx_stremio`
  `collection` 23/23. The owner's "TMDB error" wording was not reproduced from TMDB query
  construction: all 1308 unique fixture discover-parameter combinations returned HTTP 200 against
  the live TMDB API with the configured key, and the device log showed `Addon not found` lines for
  folder sources; the catalog fix is what resolves those failures.
- **Home emptying / 404 retry loop.** Kept collection rows paged their folder cards back through
  `/library/metadata/collection:<collection>:<folder>`; the shim parsed only integer rating keys
  and returned 404, which made the hub source retry and repaint continuously (device log repeated
  `status=404` and `hubs: source 0 FAILED`). `/library/metadata/{rk}` now resolves collection-folder
  tokens (single and CSV, mixed with integer keys) against the active profile's collections.
  Host: shim `kept_collection_folder_cards_resolve_on_the_metadata_route`; `shim_collections` 18/18.
- **Landscape/square sizing and gaps.** Home rows now derive their slot from the uniform
  `tileShape` of their collection-folder cards: `LANDSCAPE` uses a 420×236 slot and `SQUARE` a
  375×375 slot instead of a poster slot with the shape bottom-aligned under dead air; mixed and
  non-folder rows keep `RowStyle::HOME`. The folder-page header uses the folder's actual shape
  (landscape 360×202.5 centered in the header band, square 300×300) and shrinks the text column to
  the remaining width. Host: Home `collection_shelves_choose_their_slot_by_folder_tile_shape`
  (Home 263/263), `nuvio_collections` 17/17, `plx_ui` folder-card 3/3.
- **Focus animation lifecycle and wasted redraws.** Stale metadata-worker completions may only
  update an entry that is still `Pending`: a late `Ready`/`Failed` cannot resurrect a released
  animation or latch a failed card. A metadata worker that is skipped before reaching its own
  result path (client gone/revoked or image-cache generation changed) now resolves the pending
  entry as failed so a focused card falls back to its cover instead of holding the present gate
  awake with `note_wait()` forever. Static one-frame WebP focus art no longer reports decorative
  motion every frame, so it stops keeping the TV awake; animated loops still report decorative
  motion. Static WebP dimensions are checked against the canvas cap before allocation. Host:
  `plxnative-modules` `focus_gif` 8/8, including the stale-worker and failure-resolution tests.
  The pack's 83 focus WebPs (39 animated, 44 static) were decoded in a throwaway probe: every file
  decoded, and declared ANMF count/duration matched decoded frames/delays where declared; the
  probe test was removed after measuring.
- **Keyboard first-raise crash (owner crash log).** The crash immediately after
  `keyboard: start support=1 focus=1` matched the documented LG SDL/Wayland first-raise signature
  (`docs/search.md` trap 4: SIGSEGV in `libwayland-client`, `r0 = "art "`). The existing two
  `SDL_PumpEvents` calls are non-blocking and did not cover a frame callback arriving from the
  animated grid; the webOS shell now also performs a blocking `wl_display_roundtrip` on the captured
  `wl_display` immediately before `SDL_StartTextInput`, ordered behind all prior requests so pending
  frame callbacks are dispatched before SDL queues the keyboard registry. Host:
  `plx_platform_webos` source-order test 1/1; `wl_display_roundtrip` is present in all 14 firmware
  inventories. **Not yet verified on the TV**; requires a fresh device run.

### Post-audit follow-up — focus streaming, card ground and native TMDB fallback (2026-12-22)

Host-only follow-up after the next debug run; no TV claim yet (not deployed).

- **Transparent unfocused cards and focus flicker.** The pack's cover assets are transparent logos
  on 1280×720, so unfocused folder cards exposed the page behind them; `Art::Folder` now paints the
  shared dark card ground under cover and focus frames, and Home folder cards no longer draw the
  `titleLogoUrl` overlay (the folder-page header keeps it). Animated WebP focus loops stream
  frames from the poster worker; previously the card asked for frames before they decoded, blocked
  a worker slot on them and fell back to the transparent static cover on every tick. The UI now
  maps elapsed time only to decoded frames (`FocusGifInfo::decoded` / `playable_frame_at`), holds
  the newest decoded frame, and prefetches only the next decoded frame.
- **Native TMDB fallback for AIO Metadata catalogs.** When an addon source answers `Addon not
  found` / `Catalog not found`, `shim_collections` maps its AIO catalog id (`tmdb.*`,
  `trakt.recommendations.*`, `mal.*`) onto the existing TMDB client, matching the
  `AIOMetadata-All.json` discover parameters (providers/regions/vote floors, genres, companies,
  keywords, decades, runtime, language/origin country, release/status filters) and paging 20 per
  page. `trakt.recommendations.*` uses TMDB trending and `mal.*` anime-filtered discover. Every
  one of the Perfect Collections fixture's 174 addon sources (171 unique catalog ids) has a plan,
  so folders resolve without AIO Metadata installed.
- Host evidence (no new TV claim): `plxnative-modules focus_gif` 10/10, `plx_ui
  focus_gif_playable_frame` 1/1, `plx_ui folder_card` 3/3, `plx_screens nuvio_collections` 17/17,
  `plx_pmsshim shim_collections` 20/20, `make check-nodef`, `cargo check -p plxnative-modules
  --features devtriggers`, and the localization/language-list/module-layer/list-caps/plex-requests/
  statics/fork-file-owner/placeholder/deps gates pass on the edited tree. Device verification of
  the visual and animation fixes is still pending.

**Hero video deferred (2026-12-22).** The owner deferred slice 7 for now; `heroVideoUrl` remains
stored only, and the static hero art path stands. Milestone A sign-off is therefore incomplete
until slice 7 is reopened or the owner closes it in the final audit; the slice 9 audit records it
as the only open §2 capability rather than silently dropping it.

Verification notes: host scenes run through `tools/nuvio-sim.py` (`SIM-LOOP.md`); device evidence
for GIF/video/glow/frame pacing goes through the TV loop and `profile-tv` under the TV lock;
fixtures must never contain a household's real account data (use the public packs or trimmed
excerpts with URLs replaceable). The scene list and manifest updates accompany the slices that
create the screens.

## 9. Owner decisions (settled)

The owner chose these before implementation; they are not reopened without a new decision:

- **Visual parity**: design-system parity (§2). Collection behaviour and fields match
  NuvioSmart; the pages use `plx_ui`/`plx_screens`. Pixel parity with NuvioSmart's modern/classic
  DOM home is out of scope and would be a separate project.
- **Ship order**: viewer first, then editor. Milestone A is slices 1–7 (Home rows, folder pages,
  sources, hero video); Milestone B is slice 8 (manager + editor); the full editor remains required
  for parity and is delivered before the feature is called complete (slice 9 audit). Update
  (2026-12-22): slice 7 (hero video) is deferred for now; slices 8 and 9 are landed and the final
  audit closed the rest of the matrix, leaving hero video as the one recorded open gap.
- **Editor requirement**: full manager + editor — browse, create, edit, reorder, delete,
  folders, sources, all pickers and presentation fields, validation, JSON import/export, push
  outbox — not a read-only viewer-only feature.
- **Hero video**: included in the original scope. A TV feasibility spike runs before its
  implementation is committed (slice 7) and produces the frame/memory evidence; the fallback is
  static hero art if no viable surface exists. It is not dropped silently. **Update (2026-12-22):**
  the owner deferred slice 7 for now ("not important for now, defer it"); no hero-video spike or
  implementation runs in this series. `heroVideoUrl` remains stored and statically ignored; the
  slice 9 final audit closed the rest of the matrix on 2026-12-22 and lists hero video as the one
  open gap unless the owner reopens it.
- **Emoji style**: monochrome bundled Noto Emoji (`pkg/appfont-emoji.ttf`); a colour emoji atlas is
  out of scope.
- **Trakt sources**: public lists only, with a Trakt client id the owner provides privately (the
  owner created the development app and supplied the id on 2026-12-22; it is kept outside tracked
  files in the gitignored local env, same handling as the TMDB key). Private lists stay
  unsupported.
- **TMDB language**: use the app's existing TMDB language/profile setting. Syncing Nuvio's TMDB
  settings blob is a separate change, not part of collections.
- **Cover art input**: HTTPS and `data:` URLs are both accepted, with size/count caps classified
  in `ci/list-caps.ini`; an over-limit import is refused whole, never truncated.
- **Home row extras**: collection rows get order/hide in the existing `HomeCatalogPrefs` only.
  Custom row titles and server-synced home layout are out of scope for this feature.
- **Cross-device conflicts**: match Nuvio's last-writer-wins full-replace semantics, with fresh pull
  on editor open, draft isolation while editing, and no push from a stale read. A client-side merge
  is not attempted; the API offers no merge primitive.

Still owned by implementation (no owner decision needed): exact count/size caps, cache TTLs and
stale-while-revalidate windows, image/GIF decode limits, storage compression details, and the
specific TV implementation chosen for hero video after its spike.
