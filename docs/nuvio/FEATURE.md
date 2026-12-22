# Nuvio Native features (since the fork)

Nuvio Native is a fork of PlxNative (GPL-3.0-or-later) that browses and plays streams from the
addons in a viewer's Nuvio account and from other Stremio-compatible addons, while keeping
PlxNative's GPU-rendered UI and native Starfish/ACB video pipeline on LG webOS TVs. It is not a
Plex client: the PMS REST vocabulary in the app is an internal compatibility boundary, not a
product surface.

This file catalogues **viewer-facing** additions. Tests, simulators, deploy scripts and merge
audits are listed separately at the end — they are developer tooling, not features. The design
detail lives in `ARCHITECTURE.md`, `PMSSHIM.md`, `TMDB.md`, `PLAYBACK.md`, `TORRENT-ENGINE.md`,
`WATCH-PROGRESS.md` and `TRAILERS.md`. Claims here describe the shipping `nuvio-native` tree and
were checked against it on 2026-11-29; the dated documents remain the authority for verification
evidence. Features inherited from upstream — including playback speed and app-side FLAC/ALAC/LPCM
decode — are named in the last section and are not counted as fork additions.

## Addon backend (Stremio → Plex dialect, in-process)

- An in-process PMS-dialect loopback shim (`plx_pmsshim`) serves catalogs, metadata, streams,
  search and images to the unchanged PlxNative UI, stores and player. There is no separate server
  process and no second app.
- `plx_stremio` is the addon client: manifests, catalogs, metas, stream classification and torrent
  resolution. Catalogs become PMS library sections and Home hubs; metas become movie/show/season/
  episode items; streams become the item's `Media[]` with resolution, codec, HDR, size and bitrate.
- **Catalogs selector in Movies/TV Shows.** The header's catalog control names the catalog in force
  and opens the Library Type menu; choosing one lists only that catalog. Genres come from the addon
  when declared and are matched in memory otherwise; Popularity keeps the catalog's own order.
  Real PMS servers and failed addon loads keep the original Type menu as a fallback.
- The Library tab is grid-only; Home shelves are unaffected. On the Nuvio shim the Sort menu
  offers whatever the catalog section advertises — Popularity, Rating, Release Date and Title
  for ordinary addons, but only Popularity and Rating for the builtin Cinemeta — with TMDB's
  genre list merged into the filter. On the
  Nuvio shim, Date Added is hidden because addons provide no real added-at date; a local first-seen
  timestamp would not be meaningful to viewers.
- **Streams instead of "Play Version".** A two-level picker — addon, then that addon's streams —
  is shared by the detail page's Streams pill, the player's `…` menu and Home hero Play. Back walks
  one level at a time. Source rows are grouped by addon; the upstream quality ladder is not used.
- Torrents are resolved and played by an **in-process pure-Rust seedpipe engine** behind the
  `torrentengine` facade, linked into the app itself. It is the only streaming engine: there is no
  Node `server.js` and no separate webOS service. If the engine cannot start, torrents are
  unavailable on that install rather than silently falling back. Debrid-resolved HTTP URLs
  play directly.
- Settings > Playback has a P2P switch (on when the key is absent) and settings for the engine;
  no server-address row is needed. Settings > Addons lists installed addons and lets the viewer
  enable or disable them. Upstream's Quality, Direct Play and Playback engine rows are hidden,
  not deleted, so older stored preferences still read back.
- Addon configuration and every durable record live in **one `nuvio.redb`** under the app's data
  directory. There is no DB8 record, no `plxstorage` helper and no database/keymanager permission
  grant in the package. Unreadable canonical records are quarantined and read as missing.

## Catalog metadata, enrichment and identity

- TMDB enriches detail pages with cast, recommendations, title logos, person pages and
  collection/franchise shelves. One `append_to_response` request per title is cached for 15 minutes;
  a missing key disables enrichment gracefully.
- Synthetic numeric rating keys are allocated for TMDB-only items (related titles, people,
  collections) through a key table, so the UI and the shim can address them like library items.
- Related shelf rows are built from the recommending title's cached TMDB response, never one
  request per linked title; opening a related card's own page is one cached TMDB read for that card.
- PostersPlus weighted-score posters, WebP poster decode, and an RT/IMDb rating-source
  preference. The ambient background wash follows the focused poster.

## Playback

- Part URLs answer **302** to the real stream URL; seeks reopen with `Range`. A stream with
  `behaviorHints.proxyHeaders` uses a shared `CurlSource` media byte proxy, preserving `Range`
  and applying declared `proxyHeaders` request/response headers. External sidecars use the shim's local subtitle
  endpoint. Credentials never cross origin.
- TLS roots-mode fallback: addon/debrid hosts are verified against the TV store first and retried
  once against bundled Mozilla roots on a missing-issuer failure.
- Cold media streams get a first-byte grace period; a torrent resolve waits for metadata, starts
  the prebuffer session and hands back the loopback URL immediately (no byte-threshold wait). The
  durable content-keyed probe cache still saves the container/tail probe across relaunches.
  Startup priming and a
  progressive hold smooth the first frames, and the Nuvio `/decision` uses a 30-second deadline
  with no silence watchdog so a cold engine has the full window to answer.
- Resume plays from the saved position and promotes the still-offered source last played at that
  position. The local identity is addon plus `info_hash`/`file_idx` for a torrent, or addon, file
  name, size and height for a direct/debrid stream; an explicit picker choice wins, and a source
  the addons no longer offer is ignored. A season pack is addressed by `(hash, file_idx)`, so Next
  opens the following file rather than a stale URL.
- Up Next resolves its boundary in four layers: a named credits chapter in the container, then an
  IntroDB `outro` keyed by IMDb id and aired-order season/episode, then a SkipDB `outro`, then the
  10-second synthesized tail. A short named opening chapter — starting in the first tenth and ending
  within the first quarter, or ten minutes — is published as an `intro` marker for Skip Intro;
  IntroDB's `intro` fills the same slot when the file has no named opening, and its `recap` ("previously on") is published as its own `recap` marker with a distinct "Skip Recap" pill alongside the intro. Generic
  `Chapter N` titles are not boundaries. Both crowd-sourced readers warm off the metadata path and
  cache the answer, and every answer travels as an ordinary PMS marker, so the app's existing chain
  handles them.
- Torrent payload is bounded: a 32 MiB streaming window plus an 8 MiB verified-piece cache, held
  in RAM-backed tmpfs as a sparse file. Fetching is limited, upload is capped, and inactive or
  warm torrents have no timeout — the app decides when a stream ends.
- Subtitle search is answered from the builtin OpenSubtitles v3 addon and the account's own
  subtitle addons, filtered to the chosen language. Subtitles are drawn by the app on its logical
  1920×1080 canvas, with viewer size, tone and position preferences.
- Audio and subtitle language preferences, auto-selection and forced-subtitle choices are stored
  in the fork's single durable store and applied at the first launch of the day without a network
  round trip. `nuvio-session.json` is read only as a one-time legacy migration input when no
  redb session doc exists; nothing writes it, and local per-install overrides live in that same
  redb row.
- Codec handling: where the TV has no native path, the app converts DTS, TrueHD and Opus to
  stereo 48 kHz PCM in Auto. The Nuvio probe marks those tracks decodable so the shim does not
  refuse them; a TV that can decode a codec natively keeps using its own decoder. Dolby Vision
  P8 and P5 direct play **when the TV reports DV support**; on a set that reports DV unsupported,
  playback falls back to the HDR10 base layer automatically — confirmed on the owner's set in the
  2026-11-29 stable log (`dv: capability=unsupported presentation=base-layer`). For a P7 remux
  with an HDR10-compatible base (`bl_compat` 6 or 1) the shim omits the DOVI keys; the same log
  also shows FFmpeg arming a `P7 -> P8.1` conversion with the enhancement layer dropped. This was
  confirmed on the 7500PSC, not on the CX.

## Trailers

- A title's detail page lists trailers from TMDB videos, with Cinemeta as fallback, as clip rows
  with deterministic DASH Part keys. No YouTube round-trip is on the detail page's critical path.
- The in-process innertube resolver (through the platform's libcurl) resolves the YouTube DASH
  video/audio pair; the adaptive stream is then
  demuxed by fork-owned Rust (`plx_nuvio_dash` and the play-feed DASH demux) from a static manifest.
  A muxed 360p row remains as fallback. An age-gated trailer cannot be played anonymously on any
  client, so when every id a title's metadata names is refused the resolver searches YouTube for the
  title and the walk continues over those ids — off the detail page's critical path, in the resolve
  that the preview or the press already pays.
- Trailer results are cached with one-at-a-time eviction and a reach gate; autoplay and full-trailer
  modes are available from the player.

## Account, My List and watch progress

- Nuvio sign-in on the TV imports the account-synced addon list, because the original web app's
  localStorage is unreadable from another app in Developer Mode.
- My List uses the account's library RPCs, one title and active profile per write, with a
  read cache and confirmed-write refresh. Library shelves page through the shim and refresh Home
  after a confirmed reply.
- Watch progress mirrors to the account: pushed on timeline, pulled and merged on boot or profile
  switch after that profile's addons are installed. Home refreshes when the merge lands.
- TMDB↔IMDb id translation covers My List sync, related items and addon-facing subtitle/stream
  requests for TMDB-only titles.
- **Up to six profiles per Nuvio account (the API's 1–6 range).** Everything account-backed is
  keyed by `profile_id`, and local watch state and preferences are keyed by profile slot in the
  same `nuvio.redb` (older flat rows migrate as profile 1). Content caches and the ratingKey table
  stay shared.
- **Who's watching?** is both the boot picker and a fork-owned Settings page. The picker shows the
  account's circular avatars; a known, seated previous profile skips it only with Auto Sign In
  on — with Auto Sign In off, a multi-profile account still opens the picker — while a
  TV-locked profile or an unloaded snapshot always opens it. Settings > Who's
  watching? adds, renames and deletes slots, picks an avatar, shares profile 1's main addons with
  a child profile, and sets or clears a TV PIN. Slot 1 and the profile in use cannot be deleted,
  and a delete asks for confirmation first. Writes send the complete
  roster with `p_client_max_profiles: 6`; a refresh keeps the row under the cursor, an affected
  row shows a spinner until the new snapshot lands, and a refused write is reported on the page.
- **TV PINs lock this television, not the account.** The account's `pin_enabled` flag is read-only
  and advisory; a tile is locked only when a PBKDF2 verifier exists locally. The first PIN is set
  without a gate, and changing or clearing one requires the current PIN. **Forgot PIN? Scan QR**
  arms a one-shot reset that completes only when the same account approves the existing QR
  sign-in; signing out also clears the verifiers. Auto Sign In never skips a locked profile.
- The shim's `/api/v2/user` answers the seated profile's `id`/`uuid`, so upstream's account-preference
  identity check resolves. Rating source and audio defaults are per profile, and Settings > Audio &
  subtitles reads the seated profile's own values.

## Nuvio collections

- **Settings > Collections** is a manager and editor for the account's Nuvio collections: list,
  create, edit, reorder and delete collections; add/edit/reorder/delete folders and sources; edit
  every presentation field (view mode, show-all tab, pin, focus glow, tiles/shapes, hide title,
  cover/backdrop/logo/emoji, focus GIF/WebP and enable, hero video URL) with validation matching the
  Android editor, unknown fields preserved, and JSON import/export. Addon catalogs, TMDB sources
  and public Trakt lists have their own pickers/search and metadata fill. A refused write or
  invalid import keeps the draft or JSON and reports why.
- **Home rows.** Each non-empty collection becomes a row of folder cards on Home; pinned
  collections come first and the rest follow Settings > Home catalogues order/hidden prefs.
  Folder cards support poster/landscape/square shapes (Home shelves and folder headers size to the
  folder's shape), cover/backdrop/logo/emoji/hide-title rules and focus GIF/animated WebP plus glow,
  and also join Home's hero candidate pool.
- **Folder pages.** Opening a folder card shows `TABBED_GRID`, `ROWS` or `FOLLOW_LAYOUT` with an
  All tab (round-robin merge when enabled and at least two sources), per-source paging, retry and
  error isolation, and ordinary Detail/Play/watch-state items.
- **Sources.** Addon catalog sources resolve against enabled installed addons (manifest id or
  canonical base URL, exact/base-id/cross-addon catalog lookup, genre and paging extras); TMDB
  sources cover list, collection, person, director, company, network and discover with official
  sort/filter rules; Trakt sources read public lists only over the shared HTTPS client.
- **Durable per-profile sync.** Collections are stored deflated per profile in `nuvio.redb`,
  pulled at boot/profile switch/foreground and pushed full-replace after a debounced edit through
  a durable outbox with backoff; drafts stay isolated from background pulls, and signed-out or
  synthetic boots never push. `data:` artwork is accepted within size/count caps, with over-limit
  imports refused whole.
- **Open gap (2026-12-22):** hero-video preview (`heroVideoUrl`) is deferred by owner decision:
  the field is stored and round-tripped, but the billboard keeps static art until the slice-7
  feasibility work is reopened. The rest of the NuvioTVSmart collections parity matrix is closed
  in `docs/nuvio/COLLECTIONS.md` §8.

## Settings and UI polish

- Settings > Addons and Settings > Playback are fork-owned pages; inert upstream playback rows are
  hidden. A torrent/debrid diagnostics panel replaced the inert playback-controller placeholders,
  showing delivery, network, buffer and engine statistics.
- Focus-engine dispatch corrections keep focus on the table and the More menu cursor on its row.
- Hold and selection menus, detail-page latency work, plot text on Home, a clear player logo and a
  dissolve flip are part of the fork's UI refinements.
- Movie collection and franchise shelves remain on Home. The Collections page itself still works
  when opened by command, restored view or script; the library header now hosts the Catalogs
  selector in place of upstream's fabricated Collections count and ellipsis menu.

## Developer tooling — not viewer features

These exist to build, verify and drive the app; none of them is a product feature:

- Account-free host boots `plxnative-nuviolive` and the fixed-catalog `plxnative-nuviofake`, driven
  by `tools/nuvio-sim.py` and `tools/a11y.py` (`SIM-LOOP.md`).
- The device loop `tools/nuvio-tv.py` and the lock/helpers `tv-lock.sh`, `tv-session.sh`,
  `wake-tv.sh`; the addon importer `tools/nv-import-nuvio.mjs`.
- The single stable IPK workflow, CI registries, replay fixtures, merge audits and validation
  records under `docs/nuvio/`.

## Corrections to the old fork's FEATURE.md

The previous fork's file described an earlier tree. The following are no longer true here:
addon configuration in a DB8 kind via the authenticated storage helper (now one `nuvio.redb`, no
permissions); a P2P webOS service or Node streaming server (both retired, in-process C++ engine
only); trailer demuxing by upstream's demuxer (now fork-owned Rust, with the YouTube pair
resolved in-process); runtime knobs from `/media/developer/plxnative-fork.conf` (no longer
referenced); 50 MiB video / 4 MiB audio decode buffers (current engine budgets are 32 MiB window
plus 8 MiB cache); and a Collections count with an ellipsis menu in the library header (the header
now has a Catalogs selector, while the Collections page remains openable by command, restored view
or script).

Upstream PlxNative features — 60 fps GPU UI, QR sign-in, direct play, resume/seek/chapters,
Skip Intro/Credits and Up Next, playback speed at 0.5×–2× with time-stretched PCM, and app-side
FLAC/ALAC/LPCM decode — are inherited and are not listed as fork additions. The fork adds the
Nuvio-specific boundaries and source selection described above.
