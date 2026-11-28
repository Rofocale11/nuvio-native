# Nuvio Native features (since the fork)

Nuvio Native is a fork of PlxNative (GPL-3.0-or-later) that browses and plays content from
Stremio addons — Cinemeta, Torrentio, AIOStreams and others — while keeping PlxNative's GPU-rendered
UI and native Starfish/ACB video pipeline on LG webOS TVs. It is not a Plex client: the PMS REST
vocabulary in the app is an internal compatibility boundary, not a product surface.

This file catalogues **viewer-facing** additions. Tests, simulators, deploy scripts and merge
audits are listed separately at the end — they are developer tooling, not features. The design
detail lives in `ARCHITECTURE.md`, `PMSSHIM.md`, `TMDB.md`, `PLAYBACK.md`, `TORRENT-ENGINE.md`,
`WATCH-PROGRESS.md` and `TRAILERS.md`. Claims here describe the shipping `nuvio-native` tree;
the dated documents remain the authority for verification evidence.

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
- The Library tab is grid-only; Home shelves are unaffected. The Sort menu always offers
  Popularity, Rating, Release Date and Title, with TMDB's genre list merged into the filter.
- **Streams instead of "Play Version".** A two-level picker — addon, then that addon's streams —
  is shared by the detail page's Streams pill, the player's `…` menu and Home hero Play. Back walks
  one level at a time. Source rows are grouped by addon; the upstream quality ladder is not used.
- Torrents are resolved and played by an **in-process C engine** (`libsbengine.so`) loaded by the
  app itself. It is the only streaming engine: there is no Node `server.js` and no separate webOS
  service. If the library cannot load, torrents are unavailable on that install rather than
  silently falling back. Debrid-resolved HTTP URLs play directly.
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
- Infinite related-title drill-down with the single-request optimization; ClearArt margins are
  auto-cropped so the OSD logo is not offset.
- BetterPosters Rotten Tomatoes posters, WebP poster decode, and an RT/IMDb rating-source
  preference. The ambient background wash follows the focused poster.

## Playback

- Part URLs answer **302** to the real stream URL; seeks reopen with `Range`. When an addon
  requires request headers, the shim fetches the addon URL itself and serves it locally instead.
  Credentials never cross origin.
- TLS roots-mode fallback: addon/debrid hosts are verified against the TV store first and retried
  once against bundled Mozilla roots on a missing-issuer failure.
- Cold media streams get a first-byte grace period; torrent resolves wait for a short prebuffer
  before handing back the loopback URL. Startup priming and a progressive hold smooth the first
  frames; the shim's decision request has a fixed deadline.
- Resume plays immediately from the saved position, and the shim re-selects the source that the
  position last played. A season pack remembers the played file index per series, so Next reaches
  the following episode instead of a stale URL.
- Up Next and Skip Intro use **real boundaries**: a named credits chapter in the container, a
  SkipDB `outro`, then the original 30-second tail as a fallback. Both are published as ordinary
  PMS markers, so the app's existing chain handles them.
- Torrent payload is bounded: a 32 MiB streaming window plus an 8 MiB verified-piece cache, held
  in RAM-backed tmpfs as a sparse file. Fetching is limited, upload is capped, and inactive or
  warm torrents have no timeout — the app decides when a stream ends.
- Subtitle search is answered from the builtin OpenSubtitles v3 addon and the account's own
  subtitle addons, filtered to the chosen language. Subtitles render at video resolution with
  thicker outlines.
- Audio and subtitle language preferences, auto-selection and forced-subtitle choices are stored
  in the fork's single durable store and applied at the first launch of the day without a network
  round trip. `nuvio-session.json` remains only for local per-install overrides.
- Codec handling: DTS and TrueHD route through in-app lanes, Opus decodes natively, lossless PCM
  has an app lane, and DTS-HD cores above the ceiling are handled in-app. Dolby Vision P8 and P5
  direct play; a P7 file with an HDR10-compatible base layer falls back to that base layer.
  Playback speed from 0.5× to 2× is done in the app with time-stretched PCM.

## Trailers

- A title's detail page lists trailers from TMDB videos, with Cinemeta as fallback, as clip rows
  with deterministic DASH Part keys. No YouTube round-trip is on the detail page's critical path.
- A short-lived Node child resolves the YouTube DASH video/audio pair; the adaptive stream is then
  demuxed by fork-owned Rust (`plx_nuvio_dash` and the play-feed DASH demux) from a static manifest.
  A muxed 360p row remains as fallback, and age-restricted trailers are filtered out.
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
- Multiple profiles are managed on the TV with PIN protection. Rating source and audio defaults
  are per profile.

## Settings and UI polish

- Settings > Addons and Settings > Playback are fork-owned pages; inert upstream playback rows are
  hidden. A torrent/debrid diagnostics panel replaced the inert playback-controller placeholders,
  showing delivery, network, buffer and engine statistics.
- Focus-engine dispatch corrections keep focus on the table and the More menu cursor on its row.
- Hold and selection menus, detail-page latency work, plot text on Home, a clear player logo and a
  dissolve flip are part of the fork's UI refinements.
- Movie collection and franchise shelves remain on Home, with a Collections fallback in the
  library header's menu.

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
permissions); a P2P webOS service or Node streaming server (both retired, in-process C engine
only); trailer demuxing by upstream's demuxer (now fork-owned Rust, though the Node resolver for
the YouTube pair remains); runtime knobs from `/media/developer/plxnative-fork.conf` (no longer
referenced); 50 MiB video / 4 MiB audio decode buffers (current engine budgets are 32 MiB window
plus 8 MiB cache); and a deleted Collections button (the header now has a Catalogs control with a
Collections fallback).

Upstream PlxNative features — 60 fps GPU UI, QR sign-in, direct play, resume/seek/chapters,
Skip Intro/Credits and Up Next — are inherited and are not listed as fork additions.
