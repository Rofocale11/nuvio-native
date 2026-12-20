# The in-process PMS shim (`plx_pmsshim`)

This document explains how Nuvio Native's shim works end to end: what it is, how it starts, how a
remote is key press turns into a Stremio addon call, and how the answer comes back as something
PlxNative's unchanged UI and player can consume. It was audited against this checkout on
2026-11-29 (branch `nuvio-native`). Claims cite a file and symbol; the `:NN` line anchors were
accurate when written and drift as source moves, so prefer the symbol when an anchor misses. The
owner's device results are identified as such; a source reading is not a device proof.

Related documents: `ARCHITECTURE.md` (system shape), `ID-MANAGEMENT.md` (ratingKeys), `TMDB.md`
(enrichment), `PLAYBACK.md` (decoder contract), `TRAILERS.md`, `WATCH-PROGRESS.md`,
`TORRENT-ENGINE.md`, `MERGE-AUDIT.md`. This document is the end-to-end shim
walkthrough and the place where the current artwork/transport behaviour is stated precisely.

## 1. What "the shim" is

Nuvio Native reuses PlxNative's GPU UI, typed Plex data layer, session/preference layers and native
player. Those layers speak the PMS REST dialect and plex.tv account dialect. Nuvio has no backend
service that speaks either: addon config lives in the Nuvio account (Supabase), and catalogs,
metadata and streams come from Stremio addons over HTTPS (`ARCHITECTURE.md:11-24`).

The shim is the adapter that lets the unchanged client talk to that world. It has **three seams**:

```
  UI / screens / data / player (upstream PlxNative, mostly unchanged)
        │  PMS REST + plex.tv account REST over http://127.0.0.1:<port>
        ▼
  ┌──────────────────── one native process ────────────────────────────┐
  │ plx_pmsshim                                                       │
  │   loopback HTTP/1.1 server  ──► Shim::route ──► shim_pms handlers  │
  │                                      │                           │
  │                    shim_account / shim_profiles / shim_store      │
  │                                      │                           │
  │                         Backend trait (shim_backend.rs)           │
  └──────────────────────────────┬────────────────────────────────────┘
                                 ▼
              plx_stremio::addons::AddonSet ──HTTPS──► Stremio addons
                                                    Nuvio account RPCs
                                 ▼ (synthetic boots)
                         shim_fake::FakeBackend
```

1. **A real loopback HTTP server.** It binds `127.0.0.1:<port>` on a dedicated OS thread
   (`rust-modules/pmsshim/src/shim_core.rs:67-70`, `:99-102`); the Plex data layer dials it through
   the plaintext transport (raw TCP via `plx_net::stream`; libcurl serves https —
   `plex/src/http.rs:10-14`). Inside the shim, dispatch is a direct Rust call
   to `Shim::handle`, not a second network hop (`shim_core.rs:99-101`).
2. **A content seam.** `Backend` (`shim_backend.rs:23-86`) is the only way the shim asks for
   catalogs, metadata, streams and subtitles. The shipping implementation wraps
   `plx_stremio::addons::AddonSet` (`shim_backend.rs:88-104`); `FakeBackend` is the network-free
   version for tests and synthetic boots (`shim_fake.rs:1-8`).
3. **A control seam.** The app also holds `Arc<Shim>` and calls Rust methods directly for the
   prober, reachability, audio caps, addon/P2P controls, warm and watchlist access
   (`rust-modules/src/app/nuvio.rs:307-329`, `:336-388`, `:421`; `app/watchlist_io.rs:37-43`).

The shim is **not** a Plex Media Server, a plex.tv service or a transcoder. It publishes upstream's
wire identifiers unchanged (`X-Plex-*`, `ratingKey`, PMS routes, `plx_plex::plex::identity::PRODUCT`);
rebranding never changes a byte on the wire (`docs/nuvio/AGENTS.md`, "Brand and attribution").

## 2. Boot, address and lifecycle

At boot, `boot.rs` calls `nuvio::boot()` for a normal (non-controlled) boot after
`plx_net::net::global_init()` (`rust-modules/src/app/boot.rs:1047-1053`). `nuvio::boot()` starts the
server on port `32_420`, falling back to any free port (`app/nuvio.rs:29-31`, `:295`), then
publishes three values through `plx_base::local_server::set`:

- the origin `http://127.0.0.1:<port>` (`shim_core.rs:60-65`; `app/nuvio.rs:330-331`),
- the local token (`app/nuvio.rs:330`),
- the stable machine id `nuvionative-pmsshim-0001` (`shim_core.rs:9-10`, re-exported at `lib.rs:44`).

That `OnceLock` (`rust-modules/base/src/local_server.rs:9-28`) redirects the plex.tv client base
(`rust-modules/plex/src/plex/account.rs:44-50`) and Discover reads — person biography/filmography
and the Watchlist (`account.rs:170-190`) — to the loopback origin. PMS discovery is a separate path:
release builds permit plaintext credentials only for the exact registered in-process server —
matching origin, token, machine id and `owned`, with a literal loopback address
(`plex/src/plex/probe.rs:430-458`). **That check is client-side discovery policy; the shim itself
does not validate the token** (`shim_core.rs:26-27`).

Construction opens the key table, watch state and caches and builds the account
(`shim_pms.rs:2840-2904`), self-binds and sets the account origin (`shim_pms.rs:2906-2908`;
`shim_core.rs:82-84`). Unless this is a synthetic boot, Continue Watching is merged from the Nuvio
account at boot and again on profile switch (`shim_core.rs:85-98`; `shim_account.rs:675-703`). The pull is bounded to one per 15 minutes per
profile: a relaunch inside that window reuses the durable watch rows instead of asking the account
again (`WATCH_PULL_TTL` in `shim_pms.rs`). Returning the app to the foreground forces a pull past
that window and starts a background My List revalidation
(`nuvio::refresh_account_cloud()` -> `Shim::refresh_account_cloud`), so edits made on another
device land without waiting out either cache window.

**`Handle::shutdown`** stops accepting connections, drains in-flight HTTP requests, and joins
the listener thread; then it drains the shim's detached workers (pulls, fills, hub builds, warms,
the timeline and facts workers, and the account's profile/library threads, all counted by
`WorkerGuard`) bounded at 5 s — see §15 item 7. Connections otherwise end on close or a 30 s idle
timeout.

## 3. HTTP transport and dispatch

`shim_core::start_on` binds a `TcpListener` and spawns a thread named `pmsshim` running
`shim_http::serve` (`shim_core.rs:73-78`, `:99-102`). `serve` accepts at most 48 live connections,
spawning a `pmsshim-conn` thread per connection with a 1 MiB stack and yielding to the frame thread
after each accept (`shim_http.rs:71-93`). Each connection loops on keep-alive, answering a panic
with 500 (`shim_http.rs:95-111`); requests are parsed with percent-decoding and the last repeated
query key winning (`shim_http.rs:113-165`, `:25-27`, `:160-165`, `:204-229`). Responses write an
HTTP/1.1 status line, `Content-Type`, `Content-Length` and keep-alive, suppressing the body for HEAD
(`shim_http.rs:167-202`). The helpers in `shim_http.rs:43-66` build JSON, byte, redirect and 404
responses; `Response::redirect` is a plain **302** with `Location` (`:60-62`).

`Shim::handle` optionally traces the request under `PMSSHIM_TRACE`, then `Shim::route` splits the
path into segments and matches on `(method, segments)` (`shim_pms.rs:6811-6827`, `:6946-6967`).
`/api/v2/*` is delegated to `Account::handle`, which has its own match (`shim_pms.rs:6977`;
`shim_account.rs:375-389`). The main route families are:

| Family | Where |
| --- | --- |
| `/`, `/identity` | `shim_pms.rs:6968-6975` |
| `/api/v2/*` (pins, QR, user, resources, home users, switch, ping, **features**) | `shim_pms.rs:6977`; `Account::handle` in `shim_account.rs` — `/features` grants `intro-markers`/`credits-markers` only, never a Plex Pass |
| `/library/sections`, `…/{k}/all` and the sorts/genres/filters directories | `Shim::section` in `shim_pms.rs`; `unwatched`, `unwatchedLeaves`, `addedAt>=`/`addedAt>>=`, `genre`, `catalog`, title sorting, and filtered `firstCharacter` are applied before paging; `firstCharacter` keys use prefix-summed `X-Plex-Container-Start`, not `firstCharacter=X` |
| `/library/metadata/{rk}` (single or CSV), `…/children`, `…/allLeaves`, `…/related`, `…/extras`, `…/trailer`, `…/subtitles` | `shim_pms.rs`; a single show detail also carries `OnDeck.Metadata` (`shim_on_deck::pick`) |
| `/library/parts` PUT, `/library/parts/{pid}/…`, `/library/streams/{sid}` | `shim_pms.rs:7155-7159` |
| `/library/people/…`, `/library/collections/…` | `shim_pms.rs:7160-7201` |
| `/hubs`, `/hubs/sections/{k}`, `/hubs/search`, `/hubs/nuvio/{i}`, `/hubs/nuvio/list`, Continue Watching | `shim_pms.rs:7203-7333` |
| `/nuvio/library`, `/nuvio/streams`, `/nuvio/select`, `/nuvio/warm`, `/nuvio/profiles`, `/nuvio/avatars`, `/nuvio/profile-pin`, `POST /nuvio/sign-out` | `shim_pms.rs:7313-7471`, `:6832-6943` |
| `/photo/:/transcode` | `shim_pms.rs:7335`, handler `:8126-8352` |
| `/:/timeline`, `/:/progress`, `/:/scrobble`, `/:/unscrobble`, remove-from-CW | `shim_pms.rs:7337-7399` |
| `/playQueues` (POST), `/playQueues/{id}` (windowed GET), `/video/:/transcode/universal/decision`, `start.*` (404), generic `/video/*` (200) | `Shim::play_queue`, `Shim::play_queue_window` — the show-keyed POST selects the requested episode with its predecessors; the GET echoes the same queue id |
| `/library/search` (the typed, paged sibling of `/hubs/search`) | `Shim::typed_search` — `SearchResult[]`, `size`, `totalSize`, `offset`, comma-separated `searchTypes`, and `limit` applied before windowing |
| `/:/eventsource/notifications` | `Shim::route` answers **404**, so the client parks the SSE feed instead of reconnecting forever against an empty 200; there is no live session table. `shim_http::Response::stream` exists for finite streaming bodies (e.g. `proxyHeaders`), but not SSE |

PMS payloads are wrapped by `container()` into `{"MediaContainer": …}` with `size` for `Metadata`,
`Directory`, `Hub`, `SearchResult`, `CreditGroup`, and `Stream`. `Extras.Metadata` is PMS-shaped;
`Extras.Video` is retained as an additive Nuvio alias. An unmatched path is logged and answered with **404**; intentionally
empty known routes remain explicit. Only `Content-Length`/`Connection`, paging
headers (`X-Plex-Container-Start/Size`, via `q_or_header`) and — for byte-proxy requests —
`Range` (§9.7) are read from the request (`shim_http.rs:38-40`, `:148`, `:154`; `shim_pms.rs:935-945`).

## 4. Identity, account and profiles

The shim stands in for PMS *and* plex.tv. Its PMS identity is `machineIdentifier =
nuvionative-pmsshim-0001`, `version = 1.41.0.0000-nuvio`, `friendlyName = Nuvio`, `myPlex=false`
(`shim_core.rs:9-10`; `shim_pms.rs:6968-6975`). Because the plex.tv base is redirected to the shim
origin, the upstream account client's `create_pin`, `poll_pin`, `resources`, `home_users` and
`switch_user` calls all land in `shim_account` (`plex/account.rs:573-577`, `:592-599`, `:611-615`,
`:646-655`, `:669-676`). The QR PNG is generated locally and the screen caption names Nuvio's link
URL (`shim_account.rs:417-423`, `:788-812`; `screens/src/login.rs:1807-1814`).

At a switch request the shim drops the outgoing profile's in-memory catalog rows and holds
catalog/hub reads until the incoming addon set lands and the profile's account watch pull has
finished (`Shim::invalidate_for_profile_switch`; the load worker arms that second condition
through the account's hold-arm hook just before the sink installs, and the pull's finish
releases it), so Home cannot repaint the old profile's shelves during the manifest-fetch window
and the first paint of a switch or sign-in already carries the merged Continue Watching instead
of painting durable rows and repainting when the merge lands. A 30-second, generation-stamped
watchdog releases the hold if the addon sink or the pull never fires.

On QR approval the shim pulls the signed-in account immediately — settings, addons and resume
points through `load_profile(None)`, plus My List through `prime_saved_library()`. A fresh install
has no persisted addon set or library cache and its boot probe ran while signed out, so this is
the one point where the whole account is known and can be pulled before the profile picker. The
approval also fires a shim gate (`SignInGate`) that raises the same Home hold as a profile switch,
so `/hubs` stays in Loading until the account addons land. The PIN response itself is never held —
blocking it made the client time out.

The switch answer stays immediate: a bounded wait on the switch request was tried and reverted
after the client's own switch POST timed out when the account pull was slow. The hold also covers
Continue Watching and My List (`continue_rows`, `my_list_entries`), which are profile-scoped but
were still served from the outgoing profile's state during the fetch window.

Each profile's catalog declarations and durable namespace are snapshotted in the one redb
(`InstallPrefs` keys `profile_ns:<id>` and `profile_catalogs:<id>`) when its addon set lands. A
switch installs the incoming profile's snapshot as an override: `catalog_list()`/`all_catalogs()`
answer its declarations and `catalog_range()` serves its durable rows (marked stale for
background revalidation) without ever touching the still-live outgoing backend. `addons_changed()`
no longer clears the whole durable catalog cache, so another profile's rows survive an addon
change. When no cached shelves exist — or while the armed watch pull is still outstanding —
`/hubs` itself stays in flight for at most 8 s per read so Home shows Loading instead of
`browse.home.empty` or an unmerged Continue Watching; the app's own switch request is never delayed.

Continue Watching and My List now paint from durable per-profile rows too. `continue_rows()` reads
the target profile's `WatchState` (`Table::Watch`, key `state:<id>`) through
`WatchState::in_progress_for` while the hold is up, and My List reads a `profile_library:<id>` mirror
in `InstallPrefs`, marked stale when served so the post-hold read revalidates from the account. A
missing row stays empty rather than showing another profile's data or a stale copy. A normal boot
uses the same row: `saved_library(false)` seeds the in-memory cache from the durable mirror with a
stale stamp and revalidates on a worker, so neither `warm()` nor the Watchlist's `/hubs/nuvio/list`
read blocks Home on the account RPC. A confirmed add/remove bumps a revision that keeps an older
in-flight revalidation from overwriting the new list. On app foreground,
`Account::revalidate_saved_library` forces one background My List pull while preserving the painted
rows until it lands; if the serialized rows differ it bumps `content_generation`, so Home and an
open Watchlist re-read.

`/api/v2/user` always answers a local `Nuvio Native` user carrying the seated profile's `id` and
`uuid` and the shim token, which is what makes upstream's preference-identity check resolve
(`shim_account.rs:472-482`; `plex/account/preferences.rs:13-17`). It also mirrors the five
audio/subtitle preference fields under `profile`, because upstream's playback plan reads them from
this route while Settings reads `/api/v2/user/profile`; answering only the latter left the player's
Subtitles > Search page with no language and it defaulted to English. `/api/v2/resources` advertises
exactly one owned server with the loopback connection (`shim_account.rs::resources`, no signed-in
check and so no fallback); the local roster fallback when signed out (`local_home_users()`) belongs
to `/api/v2/home/users` (`home_users()`), not this route. The real Nuvio roster is projected into Plex-shaped
tiles by pure helpers (`shim_account.rs:558-574`; `shim_profiles.rs:50-72`); `shim_profiles` is the
IO-free uuid↔index/avatar/settings projection layer (`shim_profiles.rs:1-8`, `:13-46`, `:93-101`).

`shim_account` owns the device login and Nuvio backend session (token storage/refresh), PIN state,
preferences/profile cache, account watch push/pull, My List and addon fetch/sink
(`shim_account.rs:34-55`, `:96-136`, `:241-263`, `:297-352`, `:655-703`). The account session is a
redb row, not the legacy `nuvio-session.json`, despite stale comments in that file
(`shim_account.rs:84-94`, `:1110-1143`). TV PINs are PBKDF2-HMAC-SHA-256 verifiers in `ProfilePins`
(`nuvio-store/src/pins.rs:15-32`, `:96-110`). A **Sign out** in the app now clears every verifier in
that table through the session layer's `clear_for_erase` (`plex/session.rs:5565-5571`,
`session/nuvio_signout.rs:1-46`), but only after the canonical credential clear is confirmed durable —
so a failed sign-out cannot let a remote-holder drop a profile lock. The same erase worker then
calls the shim's own `sign_out`, so the in-memory account session, preferences and armed PIN reset
go with it in the same verdict. Re-signing in with the phone as
the same account is the documented recovery for a forgotten PIN; PINs cannot be recovered from a
sign-out alone.

Normal boots keep the **Account** authority so a stored Nuvio sign-in seats a profile
(`boot.rs:609-621`, `:1222-1225`, `:1275-1280`); only synthetic boots take the dev-PMS identity path
to Home with nobody seated (`boot.rs:1217-1221`, `:1280-1317`). The ordinary-boot rule in
`docs/nuvio/AGENTS.md` ("Verification and device work") holds for normal boots; synthetic boots
are the deliberate exception (`nuvio_debug.rs:28-39`).

## 5. Catalogs, sections, hubs and search

Fork-owned `addedAt`: Stremio has no reliable source add time. The shim persists **local first-seen
Unix seconds** for a stable title identity in `nuvio.redb` (`nuvio-store::added_at`), emits it as
PMS `addedAt`, and answers `addedAt>=...` filters before paging. But it does **not** advertise
`sort=addedAt` as a viewer-facing Date Added sort or Library date-band family on Nuvio addon
content; a local first-seen timestamp is not meaningful source recency. `updatedAt` remains `0`.
`CatalogSort::AddedAt` still accepts explicit `addedAt:asc|desc` requests in the PMS dialect, but
it is not offered in the UI.

The only content source for a normal boot is the addon set: `Backend::{catalogs, all_catalogs,
catalog_page, search, meta, streams, subtitles}` (`shim_backend.rs:23-86`). The default set is
Cinemeta + OpenSubtitles (`stremio/src/addons.rs:553-558`). A catalog page is a Stremio
`GET /catalog/{type}/{id}[/{extra}].json` with `skip`/genre (`addons.rs:694-709`;
`shim_backend.rs:144-150`). TMDB is not called while a hub is filled
(`shim_pms.rs:3333-3425`, `:6674-6705`).

- **Sections:** exactly two PMS libraries — Movies `1`, TV Shows `2` (`shim_pms.rs:58-59`,
  `:6980-6983`).
- **Home `/hubs`:** Continue Watching first, then the Home-eligible catalogs taken from the *full
  browse list* so a hub index names the catalog the row came from (`shim_pms.rs:7203-7234`,
  `:6732-6751`). Each catalog gets a 4 s window (`shim_pms.rs:38-42`, `:7228`); a late fill keeps
  writing the cache and a finished warm bumps `content_gen` (`:6792-6806`). Empty hubs are dropped
  (`:6780-6789`).
- **Recommended `/hubs/sections/{k}`** lists every browseable catalog of that type, including
  catalogs hidden from Home (`shim_pms.rs:7277-7291`); `/hubs/nuvio/{i}` indexes the same list
  (`:7322-7329`). This is the old-fork behavior pinned by
  `recommended_rows_show_the_full_browse_list_not_only_home_catalogs` (`:2259`).
- **Listings** select a named catalog or map the client's sort to Cinemeta's `top`/`imdbRating`,
  forward declared genres to the addon and filter TMDB-baseline genres in memory
  (`shim_pms.rs:7581-7662`). A sorted or genre-filtered read needs the whole catalog; otherwise it
  fetches only `[start, start+size)` (`:3379-3388`). One background filler walks up to 20 pages,
  dedupes by id and never holds the row lock across a fetch (`:3429-3477`, `:3498-3578`).
  `totalSize` is fetched rows plus `MORE_HINT = 50` while not exhausted (`:51-53`, `:3423`);
  this is a Nuvio paging hint, not strict-PMS `totalSize`, and is not emitted when the catalog is exhausted.
- **Rows:** `preview_row` publishes a numeric `ratingKey`, `key=/library/metadata/{rk}` for leaves,
  `key=/library/metadata/{rk}/children` for shows/seasons, `guid=nuvio://{type}/{id}`,
  title/summary, `titleSort`, `thumb` (poster), `art` (addon background),
  `Genre`, `UltraBlurColors`, addon `clearLogo`, year, IMDb/RT scores and watch fields, and
  remembers the card for CSV listings (`shim_pms.rs:4056-4116`, `:4118-4127`, `:7063-7082`).
  The addon's `runtime` becomes `duration` and its `certification` (or Nuvio's `ageRating`) becomes
  `contentRating` when the catalog entry carries them — the row's only source for the Under posters
  Length and Age rating lines. A thin entry borrows them from the title's cached `meta` (a cache
  read only); when a fact is still missing, the title is queued for `shim_facts` and ONE background
  worker fills it (bounded queue, deduped per process), writing the answer into the same `MetaCache`
  a detail open reads and bumping `content_gen` every 12 titles so Home repaints. A meta that names a
  runtime but **no certificate** (Cinemeta answers exactly that) is followed by one
  `Backend::meta_and_rated` pass, which asks the remaining providers for the first rating — Nuvio
  Catalog's `ageRating` is the one that answers. The merged row is built on the **first**
  provider's meta (the cached row if there is one, else the first answer): the rated answer lends
  only the certificate and any field the base lacks, never overwriting a non-empty base field, so
  the first provider keeps its art and `provider` and a fill landing after first paint cannot flip
  a backdrop between providers. Rows cached wholesale-rated by an older build are not rewritten
  (a rated cache row short-circuits the fill) and converge only at TTL expiry or an addon change.
  One pass asks a provider at most once: the installed walk and the baked fallback walk share a
  tried set keyed on manifest id or canonical transport URL, so a Cinemeta-only install asks
  Cinemeta installed, then Nuvio Catalog baked — never Cinemeta twice (distinct addons still
  each get asked, and the Cinemeta-before-Nuvio order for `tt…` is unchanged). A completed pass
  whose answers gained neither fact — the cert-less title TMDB has no `ageRating` for — stamps
  the attempt in `MetaCache` (a small row beside the meta row, pruned after seven days) and the
  next fill inside that window makes no backend call at all; the meta row's own TTL clock is
  untouched, a gain write (or an addon change) clears the stamp, and a pass with no answer at
  all is never stamped, so provider failures still retry at the next encounter. An addon
  that sent neither fact leaves both off rather than drawing a zero. A **meta** role change drops
  only the cached rows whose provider is gone (a row is stamped with the transport URL that answered
  it, and the baked providers always count as reachable) and resets the process dedupe set, so the
  new providers are asked in the same session instead of only after a restart. A stream, subtitle or
  catalog toggle does not touch `MetaCache` at all.
  `meta_row` adds dates, roles, duration and show child/leaf counts (`:4129-4165`).

## 6. Identities: real ratingKeys and synthetic ranges

PlxNative parses `ratingKey` as `i64`; Stremio and TMDB speak string ids. `Keys` maps every distinct
`Ident::{Title,Season,Episode}` to a number `FIRST_KEY + N` (`FIRST_KEY = 10_000`) in one JSON row
in the store (`shim_store.rs:15-17`, `:30-95`). TMDB-derived rows get bounded synthetic ranges
(`shim_pms.rs:64-78`, `:92-120`):

| Kind | Formula |
| --- | --- |
| Related movie | `1_000_000_000 + TMDB_ID` |
| Related show | `2_000_000_000 + TMDB_ID` |
| Person (a `personId`, not a `ratingKey`) | `3_000_000_000 + TMDB_PERSON_ID` |
| Collection | `4_000_000_000 + TMDB_COLLECTION_ID` |
| Trailer clip | `5_000_000_000 + parent + index * 10_000_000_000`, `index < 12` |

Each decoder is bounded above by the next base so a key cannot decode as two kinds (`shim_pms.rs:92-165`).
The trailer stride is **10 billion**, not a plain `+ index`; see `ID-MANAGEMENT.md` for the full
table. `translate_to_stremio_id` turns a related key back into `tmdb:<id>` before **both** addon
fetches — streams and subtitles (`shim_pms.rs:501-506`, `:3736-3742`, `:7981-7988`). A real item
whose own id is `tmdb:<n>` is upgraded to an IMDb id by `addon_id_for` (`:3688-3698`).

The durable `IMDB_TMDB` table holds only `tt… → u64` TMDB ids, with no TTL and no negatives
(`shim_tmdb_ids.rs:9-10`, `:24-43`). The opposite `tmdb:<n> → tt…` direction is a bounded in-memory
`Shim::imdb_ids` map (512 entries, negative answers cached) used for account identity/watch
mirroring and addon id translation (`shim_pms.rs:721-723`, `:2929-2948`, `:3704-3733`).

## 7. Detail metadata and TMDB

A detail read is built from addon metadata plus an optional TMDB enrichment: `MetaCache` holds one
row per `(type,id)` (both kept 30 d, 1500 in-memory rows; every series open spawns a background
episode-list revalidation — serve cached now, land fresh in place via the refresh generation;
an unchanged payload is not rewritten, only renewed once past half its 30-day clock, and its
in-memory success stamp keeps `series_refresh_due` satisfied — with the
cached row as fallback while a failed fetch's stamp is inside its window) and `EnrichCache` holds cast,
extras, videos, related and collection rows for 30 d with 1500 in-memory rows
(`shim_store.rs` `META_ROWS`/`ENRICH_ROWS`). Both are read-through: the RAM cap bounds the
hot tier only, rows past it stay in redb under the store's 50 MiB budget and `get()` reads
them back (republishing into RAM) instead of refetching; boot loads only the newest rows into
RAM (`MetaCache::open_with_store`/`EnrichCache::open_with_store`, `get()` read-through guarded
by a purge generation so an in-flight snapshot cannot resurrect a purged row). Enrichment is refreshed if an older
row lacks the related shelf, the raw videos, the TMDB vote, or a wide-cast keep
(`Enrichment::is_complete`: a row written before the vote was kept has `score_fetched` false
and refreshes once, a row written while cast was capped at ten has `cast_wide` false and
refreshes once, while a fetched-without-vote row is complete and never refetches per open).
Cast is kept at twenty billed names (`set_roles`; the synthetic detail row applies the same
cap, and the addon-only `tags` path was already twenty). A narrow persisted record also does
not answer a synthetic open — `synthetic_cached_row` declines `cast_wide: false` records so
the live branch rebuilds them wide — and the play-read cast fill takes the budgeted fetch
path for one. Single-flight gates prevent concurrent detail reads (the item, related and
extras legs of one open) from issuing two addon/TMDB fetches for one title (`shim_flight.rs`;
`shim_pms.rs::meta`; `addons_tmdb.rs::cached_json`). TMDB is used **only** on detail pages and
their children: cast, title logo, landscape `art`, trailers, More Like This, franchise
collections and the audience score
(`TMDB.md:83-101`).

The Related shelf holds **up to ten titles after de-duplication**: the page's own collection
members (and the page itself) are removed from TMDB's recommendations before the ten-cap, on
both the persisted-enrichment path and the fresh path, so a franchise title does not shrink to
the handful of non-members that happened to land in TMDB's first ten. Page 1 alone can still
leave a movie shelf short (14 of Casino Royale's first 20 recommendations are Bond films), so
it tops up from TMDB's recommendations pages 2–3 (`top_up_related_movies`,
`TmdbClient::recommendations_page`); fetched pages are remembered in the persisted related
list on the cached path (the fresh path runs before any row exists to append to, so a
first-ever open can pay pages 2–3 twice). Still short when TMDB's first sixty recommendations
hold fewer than ten non-members, when a page fetch fails (the walk stops there rather than
erroring), when TMDB is unconfigured, or when the collection itself could not be fetched and
only the page itself is excluded. Shows get the own-title exclusion before the cap but no
top-up. (The app's `related_rows` still dedups by ratingKey as a second belt.)

Related and franchise-shelf cards are rendered from **TMDB alone**: `tmdb_recommendation_row` /
`tmdb_show_recommendation_row` build each card from the TMDB answer the route already holds and never
ask an addon for the card's `tmdb:<id>` meta. Those ids are served by whichever addon declares `tmdb:`
prefixes (PenguPlay does; Cinemeta declares only `tt`), so asking per card turned a cold related shelf
into ten sequential addon round trips — measured on the set at 15–23 s inside `GET
/library/metadata/{rk}/related`, past the app's own deadline, which left the shelf empty and the detail
page waiting out a timeout. `person_credit_rows` already applied the same rule for the same reason. A
click on a card opens its synthetic detail, which fetches the full metadata then.

**When no installed addon serves `meta`, the backend falls back to two builtin providers**
(`shim_backend.rs::fallback_set`), tried only after every enabled addon failed for that id: the baked
Cinemeta manifest for `tt…` ids (no manifest fetch, and it names `moviedb_id`, so the TMDB id costs no
`/find`) and the baked Nuvio Catalog manifest for `tmdb:…` ids (Cinemeta answers 404 there). Without
this, an install whose addons are catalog-only (Global Catalogs and friends declare `catalog` and no
`meta` at all) failed every detail page with an empty `Metadata: []`. The providers are NEVER members
of the user's set — Cinemeta's manifest declares catalogs, so inserting it would put shelves on Home
and an entry in Settings > Addons nobody installed; this is the same outside-the-set pattern
`opensubtitles_candidates` uses. The first fallback answer logs one line (`meta: no installed addon
served …`) so a device log explains it. A user with any `meta` addon never reaches the fallback.

**Search falls back to the same set** (`AddonBackend::search`): `AddonSet::search` drops empty answers,
so an empty result means no installed catalog served the query — either it declares no `search` extra
at all (Global Catalogs declares none of its 56) or every one of them failed. The backend then queries
the fallback set, where Cinemeta's two `top` catalogs (movie and series) answer, and logs
`search: no installed catalog served this query …` once. The query itself is never logged — it is the
viewer's own text.

The TMDB enrichment asks for what the addon's meta cannot fill — `credits`, `recommendations` and
`videos` always (an addon names one trailer; TMDB names a set), `images` only when it supplied no
wordmark — and fills the fields the addon left blank (`tmdb_fill`), writing them back into
the meta cache. The same completed answer's `vote_average` is kept in the enrichment row and
merged into the detail row's `Rating[]` as the `themoviedb://image.rating` audience entry
(`merge_tmdb_rating`), beside the IMDb entry and any addon-supplied Rotten Tomatoes critic entry
`preview_row` emitted — never instead of them, and never on a hub row. Synthetic TMDB detail rows
carry the vote the same way. No setting picks one provider: the detail ratings row (`shown_ratings`)
shows every provider the row carries, like upstream, and there is no rating-source preference or
picker. Rotten Tomatoes data is only ever what an addon sent: the critic score from
`rottenTomatoesRating`, `mdbListRatings["tomatoes"]`, or a `ratings[]` tomatoes entry, and the
audience (popcorn) score from `mdbListRatings["popcorn"]`/`["tomatoesaudience"]` or a typed/
aliased audience `ratings[]` entry, emitted as the upright bucket at 60% and above and the spilled
bucket below it, beside the critic and IMDb entries — an audience-typed entry is never also read
as the critic score. No addon in the default set sends an audience score today, so that path is
fixture-pinned, not live-proven. TMDB publishes no RT data and no RT score is derived from the
TMDB vote. `TMDB.md` states the contract.

This is the actual artwork behavior in the shipped code, which is narrower than some older prose:

- A row's `thumb` is `poster_url(type, id, original)` in `shim_pms.rs`. It passes the
  item's **own** id to `Backend::poster`; `AddonBackend::poster` rewrites a literal `tt…` id
  with at least seven digits to the PostersPlus IMDb form
  `https://postersplus.cc/poster?imdb_id={id}&{POSTERSPLUS_PORTRAIT_PARAMS}`, and `poster_url`
  itself rewrites a `tmdb:<n>` id to the TMDB form
  `https://postersplus.cc/poster?tmdb_id={n}&type={movie|series}&{POSTERSPLUS_PORTRAIT_PARAMS}`
  (`shim_backend.rs` `postersplus_portrait_*_url`) — PostersPlus selects artwork and metadata
  by TMDB id server-side, so a synthetic related/collection/detail card's poster needs no
  IMDb pairing lookup and no network call to build, cold or warm; the URL is stable for the
  title's life and the URL-keyed image cache reuses the one fetched image. The parameter set
  is pinned in the URL (owner-chosen, expanded long names: no sash pill, Clean display mode
  with a regular-weight `Genre ★ score` line, a poster-tinted fade top and bottom, the logo
  low with a strong shadow, and PostersPlus' weighted score — Letterboxd-heavy movies,
  Trakt/RT TV — instead of Rotten Tomatoes alone), so the public instance's operator settings
  cannot drift the look. Every other id keeps the
  addon's original. Either rewrite registers the original as the `/photo` fallback
  (`register_poster_fallback`). `imdb_base` is **not** on this path. Tests:
  `postersplus_applies_to_titles_from_other_catalogs` and `postersplus_url_builders_pin_both_shapes`
  (`shim_backend.rs` poster tests) and `the_items_own_id_is_the_poster_lookup_identity` plus the
  canonical-card pins in `poster_provider_tests` (`shim_pms.rs`).
- The Continue Watching deck's first art rung is the Plex cover, read from Discover — and in
  this fork the Discover base is this shim. `discover_cover` (`shim_pms.rs`) answers
  `GET /library/metadata/{hex}` for an NVIO catalog hex with an `Image[]` `coverArt` entry
  holding the title's PostersPlus landscape URL (`postersplus_landscape_url` in
  `shim_backend.rs`: the dedicated 16:9 render with the logo already composited, RT-only
  score). A deck card therefore draws that render directly instead of the app-side stamp of
  its clearLogo over the backdrop; the composite remains the fallback rung when the cover
  read or the render fails. Test: `a_discover_cover_read_answers_the_postersplus_landscape`
  (`poster_provider_tests`).
- `art` and `clearLogo` are built from the addon's `background` and `logo` verbatim
  (`preview_row`, `episode_row`); enrichment does not overwrite them. TMDB backdrops/logos are
  written only on **synthetic TMDB detail rows** (`tmdb_details_row`/`tmdb_show_details_row` via
  `tmdb_image`/`tmdb_logo`). There is no linear "TMDB first, then PostersPlus, then metahub"
  selector. One exception is format, not source: the app's poster decoder ships JPEG/PNG/WebP
  only, so a vector (`.svg`) wordmark is treated as absent at row build, in the TMDB logo pick,
  in the enrichment backfill and at `/photo` (`drawable_logo`), and the title's raster wordmark
  replaces it when any source has one. TMDB lists a vector ahead of the PNG on many films, which
  is why this rule exists.
- **The two surfaces a viewer names the same title across name ONE art identity.** A Continue
  Watching row and a single-key `/library/metadata/{rk}` response are stamped, response copy only,
  by `speak_pms_art`: `art`/`clearLogo`/`Image[]` become
  `/library/metadata/{title_rk}/art|clearLogo/{fnv1a(source URL)}`, hashed from the item's CURRENT
  in-memory meta (never a fetch, and never a stale watch snapshot), with the show's key for an
  episode or season; a synthetic-keyed row has no meta lookup, so its logo hashes from the
  canonical record's header (the wordmark the synthetic detail row draws). A real PMS gives every surface that one shape; without it the detail page
  re-keyed its backdrop and clear logo when the item landed. `/photo` still resolves the row's
  absolute values, so serving is unchanged, and `thumb` (posters) stays the addon URL.
- `UltraBlurColors` is derived from the poster actually chosen (`shim_pms.rs:4080`).
- A missing TMDB logo on a synthetic row falls back to the same title's cached addon-meta
  wordmark (the synthetic item leg fetches that one meta when TMDB named none and the IMDb
  identity is known); with neither source the row omits `clearLogo` instead of substituting
  the poster. A synthetic `/photo` clearLogo ask that arrives before any meta for the title
  was seen answers retryable 503 rather than a latching 404. (`tmdb_logo`, `cached_meta_logo`,
  `fill_synthetic_row_logo`, `synthetic_logo_unresolved` in `shim_pms.rs`.)

The remaining PMS-shaped fields the client reads are answered from shim-owned state; fields that cannot be
known from an addon are omitted rather than replaced with fake source data where possible. Known
PMS-compatible shim state is used for:

- A show's detail row carries `OnDeck.Metadata` (a single object, as `de_on_deck` accepts).
  `shim_on_deck::pick` prefers the most recent resume point of one of that show's episodes, else the
  first unwatched episode after the last watched one; a show never started has no on-deck row and
  the client's "open season 1" fallback stands. The row is built with `episode_row`, so it costs no
  addon or TMDB fetch on the detail path; the client re-reads the episode later for its `Media` and
  versions.
- `season_row` emits `parentGuid` and `episode_row` emits `grandparentGuid` as
  `nuvio://show/<addon id>`. Upstream's fork-patched `catalog_hex_of_item` already turns that plus a
  ratingKey into the same 12 bytes a `plex://show/<hex>` id would occupy, which gives an episode the
  show cover key and the Watchlist "Show" face. No fabricated `plex://` id is written on the wire.
  The client's `stores::deck_group` only groups across servers (it returns early with one server),
  so `continue_rows` itself keeps one card per show — the most recently viewed episode — as a real
  PMS hub does.
- `/hubs/search` remains the search page's preview. Its paged "see more" tail uses
  `/library/search`, which echoes the requested `X-Plex-Container-*` window as `offset`; an answer
  without that echo makes `data/search/tail.rs` retry forever.

## 8. `/photo` — how image bytes are actually served

`GET /photo/:/transcode` accepts a `url` that may itself be a local metadata path such as
`/library/metadata/{rk}/thumb`, `art` or `clearLogo`; those are resolved from the shim's row,
rebuilding a synthetic row from TMDB if needed (`shim_pms.rs:7335`, `:8126-8159`). A row that has
not landed yet answers **503 (retryable)**, not a latched 404 (`:8126-8159`; test `:9793`).
Non-http(s) URLs get 404 (`:8161-8163`).

The proxy tries the sized URL first (`shim_pms.rs:8170`, `:8310-8352`), then the original registered
by `poster_url` in `poster_fallbacks` (up to 4096 entries) (`:6386-6399`, `:8171-8183`). **Any**
non-ok or empty response advances to the next candidate; if none succeeds it answers 502
(`:8184-8209`; test `a_failed_poster_provider_falls_back_to_the_original_artwork` at `:8945`).
CDN URLs are rewritten to a size near the card box: TMDB images use the
`w185/w342/w500/w780/w1280/w1920/original` ladder (`:8310-8326`; test `:10096`), MetaHub images the
`small/medium/large` ladder (`:8327-8350`; test `:10068`). `w1920` is the rung that matters for the
hero and the detail backdrop: they ask a 1920×1080 box, TMDB's published `backdrop_sizes` stop at
`w1280`, and the CDN nevertheless answers `w1920` with exactly 1920×1080 (measured 310–664 KB
against 823 KB–3.1 MB for `original`). Because that tier is unpublished, the un-rewritten source URL
is kept as the last candidate (`photo_candidates`): a tier that vanishes costs one full-size
download, never a blank tile. Logo bytes are served exactly as they came — there is no
shim-side crop, re-encode or baked crop cache. Ink handling is app-side, upstream's own
mechanism: the logo request asks `Derive::INK`, the poster worker finds the ink box at
decode, and `hero_logo::fit_ink` sizes/windows the mark by it (heroes and the player HUD
alike); the deck-card baker ink-crops its decoded logo source in memory before composing.

## 9. Playback, end to end

1. **Slot creation.** `stream_target()` maps the ratingKey to an addon `(type,id)`
   (`shim_pms.rs:3679-3686`). `slot()` starts one background `pmsshim-streams` thread per item,
   calling `Backend::streams_fetch` with batching, plus a `pmsshim-subs` thread
   (`shim_pms.rs:3736-3850`; `shim_backend.rs:169-185`).
2. **Discovery and rank.** `ranked()` waits up to `stream_deadline` (60 s) and `stream_grace`
   (2.5 s) after the first playable stream (`shim_core.rs:43-50`) when subtitles are honored;
   the play/decision read passes `honor_subs=false`, so it returns as soon as a playable stream
   exists and late sidecars/markers land in the playing item through the player's background
   `/nuvio/streams` poll instead of holding the open. It then ranks by
   `playable_url`, direct-first, resolution, audio-bad, seeders, HDR and size, capped at 200
   (`shim_media.rs:9-13`, `:25-49`, `:72-97`, `:3873-4038`). `ranked()` also promotes a
   still-offered source remembered from the last played position, including per-series carry for
   episode picks (`shim_source_memory.rs`); the decision endpoint records that identity. A detail
   read does not block on this.
3. **Media/Part/Stream rows.** Each ranked stream becomes one `Media` with
   `id = ratingKey*1000 + index` and a `Part` whose `key` is `/library/parts/<pid>/…` and whose
   `file` is the release filename (not a filesystem path) (`shim_media.rs:334-416`, `:411`).
   Label guesses fill codec/resolution fields (`:353-393`); there are no addon-supplied chapter/intro/credit
   markers and no `protocol` field in those rows. Fork Nuvio: a stream whose CONTAINER has a named opening or final credits chapter (common in BluRay REMUXes) contributes a PMS `Marker` row (Skip Intro / Up Next); whichever kind the chapter names did not supply is filled from IntroDB's public `/segments` reply (intro → intro, recap → its own `recap` marker with a "Skip Recap" pill, outro → credits), keyed by IMDb id + aired-order season/episode (`shim_introdb.rs`), then from SkipDB's outro as the last crowd-sourced fallback. Both crowd-sourced reads are warm-on-miss and cached off the metadata path, the play read publishes cache hits only, and a still-warming answer is appended to the playing item by the player's poll — so the first read never waits and a file's own chapter still wins. The whole chapter list is also published as PMS `Chapter[]` rows, so the player's Chapters strip works for files that carry them — generic `Chapter N` titles do NOT become markers. The 10-second synthesized tail remains the last fallback of all.
4. **Real probe.** The app installs `prober()` (`app/nuvio.rs:303-329`, `:485-546`) backed by
   `plx_nuvio_probe::probe_url`, which opens a private curl transfer at byte 0, wraps it in AVIO and
   calls libavformat (`nuvio-probe/src/lib.rs:291-354`). There is no HEAD request.
   `shim_probe::apply_with` replaces the guesses with container, duration, size, frame rate, color
   primaries/space/transfer, all DOVI keys together, audio tracks in file order and embedded
   subtitles in file order. It also marks the audio track the viewer asked for as `selected`: a named
   language folds to the probe's code, while everything else — explicit Original **and a viewer who
   never set a language** — keeps the container's default (original) track instead of stamping an
   English dub (`Account::audio_language`, `shim_probe::AudioLanguage`).
   `ProbeCache` keys by scheme+host+path with query stripped (torrents by
   content+file): URL-keyed verdicts expire after 30 min, content-keyed ones never expire, and a
   failure is cached under a URL key (except googlevideo) but never under a content key
   (`:92-103`, `:241-248`, `:300-311`). A detail read pre-probes the leading stream in the
   background (`shim_pms.rs:6228-6249`).
5. **Decision.** `GET /video/:/transcode/universal/decision` parses `path`/`mediaIndex`, calls
   `item_probed(rk, Some(index))`, answers `generalDecisionCode:1000` with
   `Part.decision="directplay"` and `Stream.decision="copy"` when video and a decodable audio track
   are known, or `2000` with `transcodeDecisionText` when not (`shim_pms.rs:6305-6382`;
   `shim_probe.rs:369-379`). The app asks this **before** queueing playback, forces Original quality
   and shadows its item with the probed Media (`media/src/route/plan.rs:1815-1822`, `:1853-1913`).
   For a Nuvio server it uses a 30 s deadline-only read (`plex/src/plex/transcoder.rs:545-617`).
6. **Part open.** `GET <Part.key>` decodes `pid = rk*1000 + idx`, resolves a stale index from the
   remembered stream identity, resolves torrent markers through the C++ engine and answers a **302**
   to the stream URL, or 502 if it cannot resolve one (`shim_pms.rs:7918-7969`, `:5884-6018`).
   The media transports follow that hop and confine credentials to the shim origin
   (`net/src/stream_redirect.rs:1-33`, `:46-56`). A seek reopens the Part URL, so the 302 is reissued
   per seek (`PLAYBACK.md:18-22`). A stream with `behaviorHints.proxyHeaders` instead uses the
   byte proxy described in item 7.
7. **Proxy only when requested; no transcode.** Normal parts answer 302. If a stream has
   `behaviorHints.proxyHeaders` (`request` and/or `response`), `part_req` uses shared `CurlSource`
   streaming, forwards request headers to original origin only, forwards `Range`, preserves response
   headers except transport headers, emits `Content-Range`/`Accept-Ranges`, and adds declared
   `proxyHeaders.response`. `start.*` answers 404 `"no transcoder: streams play direct"`
   (`shim_pms.rs:7403-7408`). `PUT /library/parts/{pid}` now commits the **same pick** as
   `/nuvio/select`: a Part id is `ratingKey*1000 + arrival index`, so the route resolves that slot
   and sets its selected stream (`:7155`, `:7881-7897`); `/nuvio/select` addresses the same slot by
   key and index (`:7447-7469`), and a successful decision probe can remember a source
   (`:6262-6264`). Trailer Parts keep their harmless 200 without touching a slot.
8. **Progress.** `GET /:/timeline`, scrobble/unscrobble and remove-from-CW are answered and fed to
   the same redb watch table (`shim_pms.rs:7337-7399`, `:7832-7873`); when signed in they are also
   mirrored to the Nuvio account (`WATCH-PROGRESS.md`).
9. **PlayQueue.** `Shim::play_queue` answers both forms. The episode-only `continuous=1` POST
   returns the chosen episode plus up to 20 successors; the show-keyed POST (`uri` names the show,
   `key` the episode) returns the show's episodes in order with `playQueueSelectedItemID` on the
   requested one and `playQueueSelectedItemOffset` counting its predecessors — otherwise upstream's
   `PlayQueueResult::selects` rejects the answer and Previous has no rows. A `GET /playQueues/{id}`
   reads the queue the POST just stored, so the windowed predecessor read sees the same id and
   selected row. Queue ids are stable at 1 for the one active play.
10. **Subtitles.** External sidecars are type-3 rows with `key:/library/streams/<id>.srt`
   (`shim_media.rs:386-393`). The shim fetches the addon URL itself (4 MiB limit) and answers 200
   `text/plain; charset=utf-8` after gunzip/BOM/cp1252 handling (`shim_pms.rs:8097-8124`;
   `shim_subs.rs:6-39`). Search/install use
   `GET|PUT /library/metadata/<rk>/subtitles` (`:7977-8095`). Faults are never cached as "no
   subtitles" (`shim_subtitle_cache.rs:25-34`, `:103-186`).

## 10. Trailers

Trailer candidates come from cached TMDB `videos` (trailers before teasers, YouTube only), then
Cinemeta meta, then an IMDb-keyed fallback (`shim_pms.rs:4280-4446`), capped at 12. A clip's own key
is `5B + parent + index*10B`, with DASH part `clip*1000+998` and muxed `+999` (`:78`, `:127-198`).

Resolving a clip asks the in-process innertube resolver (`shim_trailer/innertube.rs`, primed at
boot with the visitor token on a background thread; one 10 s deadline per resolve, ≥300 ms pacing
behind the process-wide gate) and accepts
only `https://` URLs from the player answer
(`shim_trailer.rs:128-206`, `:209-291`, `:436-543`). `LOGIN_REQUIRED` marks an id blocked for 6 h
(`:270-315`). Results are cached for 30 min positive (evicted early when a publish fails entirely on open
errors — dead signed URLs remint on the next attempt) / 60 s negative (protocol refusals only —
transport failures are transient and uncached) with single-flight
(`:545-625`). `publish_trailer` probes the DASH video in parallel with a ranged reachability check
on both tracks (served verdicts cached 60 s, refusals never cached); a bad DASH pair falls back to a verified muxed row
(`shim_pms.rs:4526-4655`, `:4921-4990`). `dash_manifest()` emits a static SegmentBase MPD whose
BaseURLs are the signed googlevideo URLs (`:1141-1238`), which `plx_nuvio_dash` parses and
`play-feed/src/dash.rs` demuxes as two seekable fMP4 sources (`nuvio-dash/src/lib.rs:1-20`;
`play-feed/src/dash.rs:21-93`, `:235-261`). The Part handler serves the MPD with 200 and the muxed
row with 302 (`shim_pms.rs:7879-7917`). Shelf rows are built without a resolve; autoplay resolves at
most two candidates and publishes the tallest DASH at index 0, while the clicked index is resolved
on demand (`:4471-4524`, `:4847-4919`). `TRAILERS.md` has the id, mode and supersede contract.

## 11. The one durable store

All shim state is in the fork-owned `nuvio.redb` under `<data>/shim/` (`nuvio-store/src/lib.rs:33`,
`:150-151`; `base/src/paths.rs:1434-1465`). `plx_nuvio_store` is a schema-free byte store; the shim
owns the encoding, keys and TTL policy (`nuvio-store/src/lib.rs:1-9`, `:213-247`).

| Table | Written by | Key / value |
| --- | --- | --- |
| `Keys` | `shim_store.rs` | one `"ids"` row: JSON-encoded `Ident` list; line N ⇒ key `10_000+N` (`:15-17`, `:30-95`) |
| `Watch` | `shim_store.rs` | `"state:{index}"` for profile slots 1–6, JSON resume/watch rows (`:116-233`) |
| `MetaCache` | `shim_store.rs` | `"{type}\t{id}"`, TTL envelope + JSON `MetaRow { type, id, at, meta }` (`:390-399`, `:416-505`) |
| `EnrichCache` | `shim_store.rs` | `"{type}\t{id}"`, TTL envelope + JSON `EnrichRow { …at, enrich }` (`:512-660`) |
| `AccountSession`, `InstallPrefs`, `ProfilePins` | `shim_account.rs` | session JSON, addon fingerprint, PBKDF2 verifiers (`:84-94`, `:765-766`; `pins.rs:51-68`) |
| `ImdbTmdb` | `shim_tmdb_ids.rs` | `movie:{tt…}`/`show:{tt…}` → plain 8-byte BE `u64`, no TTL (`:9-10`, `:24-43`) |
| `CatalogCache` | `shim_catalog_cache.rs` | stale-while-revalidate envelope + `CachedCatalog`: 15 min freshness hint, 30-day durable window, served at any age, namespaced by the addon set's catalog role and the manifests |
| `SubtitleCache` | `shim_subtitle_cache.rs` | TTL envelope + candidates, 6 h / real empty 10 min, never a fault (`:61-186`) |

**Privacy erase.** Settings ▸ Privacy & data ▸ *Delete all local data* revokes the account first
(`session.rs::clear_for_erase`), then `plx_nuvio_store::erase::erase()` clears every table in the
file and unlinks this install's data paths (`nuvio-store/src/erase.rs`, enumerated in
`base/src/paths/nuvio_erase.rs`): the data root (`<data>/shim/` with `nuvio.redb`, `addons.json`,
`settings.json`), the poster cache, torrent swarm state and probe verdict, installed HUD packages
and the dev-shell import handoff. Every path is keyed by `app_id()`, so one flavour's erase cannot
reach another's data. Clearing the tables before unlinking is deliberate: a jail that mounts a
data rung read-only cannot be unlinked, but an empty table set leaves no record for the next boot.
A synthetic boot only clears its private store; it never unlinks a real install's file.

`Store::open` runs maintenance when the file exists: purge expired TTL-envelope rows (the
`MetaCache` table is exempt — its boot pass owns expiry by the row's own clock and re-envelopes
legacy short envelopes to `at + hard TTL`, so purge-on-envelope alone cannot delete a live
30-day series row at boot), compact first when the raw file is over the 50 MiB soft budget so
redb's copy-on-write free pages are not mistaken for live data, then — only if the compacted
file is still over budget — shed expired-envelope rows first (including `MetaCache` rows exempt
from `purge_expired`), then live cache rows by far-cheapest-first priority (trailer, subtitles,
series metas, movie metas, then enrichment and catalogs) and compact again; durable rows are
never shed and an over-budget durable-only file is logged and left intact. Mid-session
`enforce_budget` budgets all live stored bytes (durable plus cache) rather than the COW file
length, so page churn cannot evict live rows while durable data still counts toward the same
50 MiB budget (`nuvio-store/src/lib.rs:30-35`, `:260-287`, `:405-420`, `:465-520`, `:552-628`). Unreadable canonical DB8-shaped records are quarantined as
`<id>.rejected-<millis>` and read as missing (`os/src/storage/redb_backend.rs:86-120`, `:186-199`).
Legacy `keys.tsv`, `watch.json`, `meta-cache.jsonl`, `enrich-cache.jsonl` and `nuvio-session.json`
are one-time migration inputs only (`shim_store.rs:69-77`, `:192-199`, `:425-436`, `:577-587`;
`shim_account.rs:97-117`).

Two precise caveats the older prose glosses over:

- `MetaCache`/`EnrichCache` write the store's 8-byte BE-millis TTL envelope around their JSON, so
  the store's `shed_oldest` can reclaim the heaviest rows (`purge_expired` covers only the
  `EnrichCache`/`SubtitleCache`/`CatalogCache` tables; `MetaCache` is exempt there, above).
  `open()` still accepts the pre-envelope raw-JSON rows written by earlier builds (`decode_cached`),
  deletes ones past the hard TTL by the row's own `at`, and rewrites live ones under an envelope
  running to `at + hard TTL` — including enveloped rows whose legacy envelope expires sooner;
  no stored-data migration was needed. The row's own `at` remains authoritative for expiry and
  boot ranking: series rows revalidate their episode list in the background on every open, with
  a failed revalidation stamped (`META_SERIES_REFRESH_AFTER` window) so opens serve stale
  inside the window instead of refetching; an identical revalidation skips the large row
  rewrite until the clock is past half its 30-day TTL (an in-memory success stamp still clears
  `series_refresh_due`), so opening a show no longer churns a ~1 MiB redb write per refresh.
- `SubtitleCache`'s durable `durable_get`/`durable_put` are compiled to no-ops under `#[cfg(test)]`
  (`shim_subtitle_cache.rs:75-101`). `CatalogCache` still no-ops them by default, but a thread-local
  test store (`shim_catalog_cache.rs:20-30`, `:74-103`) lets the one real restart test close and reopen
  the redb and prove a shelf survives (`a_relaunch_reopens_the_store_and_reads_the_catalog_page`,
  `:178-214`). The older test named `a_relaunch_reads_catalog_pages_from_the_durable_window`
  (`shim_pms.rs:2588`) still exercises only the in-memory map. Real relaunch warmth was also
  confirmed on device by the owner (`VALIDATION.md:122-124`).

## 12. Synthetic and fake modes

`FakeBackend` is a fixed, network-free library of four Blender films and one two-season series,
each with a direct MP4 and a fake torrent infohash (`shim_fake.rs:1-8`, `:20-33`, `:96-168`). There
are two ways to use it, plus the live agent profile beside it:

- `pmsshim-serve --fake` (`bin/serve.rs`) is a host-only dev binary. It swaps the backend but
  leaves `Config::synthetic = false`; it injects the private ephemeral redb via `Config.store`
  (deleted at every start), so keys/watch are real redb state for the run and never the household
  file. `--data DIR` is a legacy migration directory, not a durable store location. `--host` chooses the
  bind interface; its advertised origin is still `http://127.0.0.1:{port}`. No TV packaging reference
  for this binary was found in the checkout; its host usage is summarized in `bin/serve.rs`.
- `plxnative-nuviofake` is a full synthetic boot (compiled out of release): a private empty
  `nuvio-synthetic.redb` installed before `session::load`, `Config{synthetic:true, data_dir:None,
  torrent_server:None, p2p_enabled:false}`, `FakeBackend`, no account reads/writes and a dev-PMS
  identity path to Home (`nuvio_debug.rs`; `app/nuvio.rs`; `shim_core.rs:80-98`).
  Arm `plxnative-nuviofake` in the instance root to drive it.
- `plxnative-nuviolive` is the agent host loop, also compiled out of release (`nuvio_debug.rs`'s
  `Mode::Live`). It keeps the sealed identity, private redb and dev-PMS path, but installs the REAL
  `AddonBackend` from a tracked, account-free public addon list and leaves `Config::synthetic=true`
  while keeping the shim's real cache directory. TMDB enrichment runs through the dedicated key in
  the gitignored `nuvio.local.env`. It is the only host mode in which fetch, cache, enrichment and
  UI can be tested as the shipped app behaves without a TV or a Nuvio sign-in; see `SIM-LOOP.md`.

`shim_flight` is unrelated to either mode: it is a generic keyed single-flight registry used for
meta, trailer and subtitle fetches (`shim_flight.rs:1-25`, `:30-99`). Probes have their own
per-key `inflight` map (`shim_probe.rs:194-202`, `:289-318`).

## 13. Tests and evidence

`plx_pmsshim` has 201 `#[test]` functions as of the 2026-11-29 audit, two of them ignored. The modules pin:

- storage and migration (`shim_store.rs:696-911`), account/profile/PIN (`shim_account.rs:855-1083`,
  `shim_profiles.rs:112-182`), id persistence (`shim_tmdb_ids.rs:117-145`);
- hub windows, catalog selection, old-fork poster rules and `/photo` fallbacks (`shim_pms.rs:2259`,
  `:2343`, `:4056-4116`, `:8784-8986`, `:9285`, `:9450-9793`);
- playback refusals, probe fields and remembered-source resume (`shim_pms.rs:8630-9192`,
  `shim_probe.rs:532-774`);
- trailer candidates, DASH/MUXED publication and cache eviction (`shim_pms.rs:10443-11329`,
  `shim_trailer.rs:950-1131`).

Focused host loops: `make test-crate` does not accept `plx_pmsshim`/`plx_nuvio_store`, so run
their suites directly from `rust-modules/` — `cargo test --lib -p plx_pmsshim` and
`-p plx_nuvio_store` (with `PATH` set to the cargo bin; the pinned toolchain in
`rust-modules/rust-toolchain.toml` applies) — plus
`make check-nodef` for the shipping feature set; an ARM `make` is required before claiming the target
still builds (`docs/nuvio/AGENTS.md`, "Verification and device work"). The two ignored engine tests need a loopback seeder fixture (see `TORRENT-ENGINE.md` §8).
Device results belong to the owner and are recorded in
`VALIDATION.md`, `MERGE-AUDIT.md` and `HANDOFF.md`; this document does not add a device claim.

## 14. What the shim deliberately does not do

- No transcoder: `start.*` is 404 and a failing probe is a refusal, never a `transcode` decision.
- Byte proxy only for streams declaring `behaviorHints.proxyHeaders`; no unconditional byte proxy.
- No token check in the server: loopback plus client-side discovery gating is the boundary.
- No LAN server: `start_on` can bind another interface for the host tool, but the advertised origin
  is always `127.0.0.1` (`shim_core.rs:73-84`).
- No plex.tv account of its own: the upstream account routes are a compatibility surface backed by
  the local Nuvio identity and a locally drawn QR (`shim_account.rs:377-389`, `:417-423`).
- No second store in normal boots; the synthetic private store and host test temp stores are the
  documented exceptions (`nuvio-store/src/lib.rs:384-426`).
- No async runtime: work is done with detached OS threads and keyed single-flight gates.

## 15. Resolved code questions and remaining cleanups

These are properties of the current code; resolved items are recorded here so stale "open" readings
are not reused. Remaining cleanup still needs a product call before anyone edits behavior.

1. `MetaCache`/`EnrichCache` stored raw JSON while the store's budget pass expects a TTL envelope
   (§11). **Resolved 2026-11-26 at the owner's direction:** both caches now write the envelope;
   `open()` accepts old raw rows, deletes expired ones and rewrites live ones under an envelope, so
   no stored-data migration was needed. Pinned by two regression tests (`shim_store.rs:753-794`,
   `:894-928`).
2. The durable catalog/subtitle cache I/O is disabled under `cfg(test)`, so the "relaunch" unit tests
   do not reopen a store (§11). **Resolved 2026-11-26:** a thread-local store seam now lets a catalog
   test close and reopen the real redb (`shim_catalog_cache.rs:178-214`); subtitle cache I/O is still
   test-no-op'd, with device warmth as its evidence.
3. `Config::data_dir` was documented as controlling persistence but only names the legacy migration
   directory (§11). **Resolved:** the field comment now says durable state lives in process-wide
   `nuvio.redb`; no rename is required for correctness.
4. `pmsshim-serve --data` installs no store and `--host` still advertises loopback (§12).
   **Resolved:** the binary now opens the private ephemeral store and injects it via
   `Config.store` (§12); `--data` stays documented as legacy migration only, `--host` chooses
   the bind interface, and advertised origin stays `http://127.0.0.1`.
5. `PUT /library/parts` was a no-op 200 while the pick was committed only by `/nuvio/select` (§9).
   **Resolved 2026-11-26:** the PMS route now decodes the Part id's ratingKey and arrival index and
   commits the same slot selection (`shim_pms.rs:7881-7897`), pinned by a regression test.
6. Unmatched paths return 200 with an empty container rather than 404 (§3). **Resolved:** unmatched
   routes now return `Response::not_found()`; intentionally-empty known routes remain explicit.
7. `Handle::shutdown` stops the listener and drains HTTP connections, but inner workers were
   detached threads for process lifetime (§2). **Resolved:** every shim/account spawn now holds a
   `WorkerGuard` on the owner's `WorkerCount`, and shutdown stops the timeline worker, closes the
   facts queue, and waits bounded (5 s) for both counts to drain, logging a timeout instead of
   blocking forever.
8. `Account::sign_out` clears the in-memory account, canonical session, preferences, TV PINs and
   any armed PIN reset. **Resolved:** the application-level sign-out now calls it on the session
   adapter's erase worker once `clear_for_erase` is durable (a shim failure joins the erase
   retry instead of leaving the split-brain behind a complete verdict), so the app and the shim
   sign out together — the checked `POST /nuvio/sign-out` route remains for tests and tooling.

## 16. Corrections made to the other documents

The following older claims were false against this checkout and have been corrected in place; the
history is preserved with dated correction notes in `MERGE-AUDIT-HISTORY.md`:

- artwork selection (`AGENTS.md`, `ARCHITECTURE.md`, `TMDB.md`, `ID-MANAGEMENT.md`, `HANDOFF.md`,
  `MERGE-AUDIT-HISTORY.md`) — see §7 and §8 for the actual behavior;
- the trailer key stride (`ID-MANAGEMENT.md`) — §6;
- `NuvioCache` no longer used by the shim (`ARCHITECTURE.md`, `ID-MANAGEMENT.md`) — §11;
- `Part` proxy, `PUT /library/parts` and the transcode `start.*` response (`PLAYBACK.md`) — §9;
- the shim's own auth and `data_dir` scope (`AGENTS.md`, `ARCHITECTURE.md`) — §2 and §11.
