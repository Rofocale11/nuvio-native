<!-- Fork Nuvio: the repository landing page must present Nuvio Native, not upstream's Plex client; this root file is kept from docs/nuvio/README.md at every upstream merge. Source of truth: docs/nuvio/README.md; keep the two in sync. Upstream's original is in git history. -->

# Nuvio Native

**A native Nuvio client for LG webOS TVs.** Addon catalogs, torrent playback and TMDB
enrichment — one app, no separate server.

[LG webOS (compatibility)](docs/nuvio/COMPATIBILITY.md) · `GPL-3.0-or-later` · [Stable build](https://github.com/Rofocale11/nuvio-native/releases) · A fork of Płyń (formerly PlxNative)

Nuvio Native browses and plays streams from Nuvio or Stremio-compatible addons. It keeps
PlxNative's GPU-rendered UI and native Starfish/ACB video pipeline, but the Plex REST
vocabulary behind it is an internal compatibility boundary, not a product surface.

## What you get

- **Addon-powered library** — Movies, Shows, catalogs and search from the addons you install.
- **Native torrent playback** — an in-process C++ engine with a bounded 32 MiB window; no Node
  server and no companion service.
- **Rich detail pages** — cast & crew, trailers, collections and person pages from TMDB, with
  artwork from BetterPosters.
- **Streams picker** — choose the addon, then the stream, with resolution, codec, HDR, size and
  bitrate shown up front.
- **Account features** — Watchlist sync, watch progress, up to six profiles with local TV PINs,
  resume and Up Next.
- **Real diagnostics** — live peers, delivery rate, buffer and engine statistics in one panel.

## Screenshots

From the stable install on an LG webOS TV, shown with real addon data. Posters and film frames remain the property of their owners; metadata and plot text come from TMDB, Rotten Tomatoes posters from BetterPosters, and catalog and stream entries from the installed addons.

![Nuvio Native home page](docs/nuvio/screenshot/home-page.png)

<table align="center" cellpadding="8" style="width: 1152px; margin: 0 auto;">
<tr>
<td align="center" width="560" style="width: 560px;"><img src="docs/nuvio/screenshot/detail-page.png" width="560" style="width: 560px;" alt="Detail page"><br><strong>Detail page</strong></td>
<td align="center" width="560" style="width: 560px;"><img src="docs/nuvio/screenshot/detail-enrichment.png" width="560" style="width: 560px;" alt="TMDB enrichment"><br><strong>Cast &amp; extras</strong></td>
</tr>
<tr>
<td align="center" width="560" style="width: 560px;"><img src="docs/nuvio/screenshot/person.png" width="560" style="width: 560px;" alt="Person page"><br><strong>Person page</strong></td>
<td align="center" width="560" style="width: 560px;"><img src="docs/nuvio/screenshot/search.png" width="560" style="width: 560px;" alt="Search"><br><strong>Search</strong></td>
</tr>
<tr>
<td align="center" width="560" style="width: 560px;"><img src="docs/nuvio/screenshot/catalogs.png" width="560" style="width: 560px;" alt="Catalogs"><br><strong>Catalogs</strong></td>
<td align="center" width="560" style="width: 560px;"><img src="docs/nuvio/screenshot/watchlist.png" width="560" style="width: 560px;" alt="Watchlist"><br><strong>Watchlist</strong></td>
</tr>
<tr>
<td align="center" width="560" style="width: 560px;"><img src="docs/nuvio/screenshot/settings.png" width="560" style="width: 560px;" alt="Settings"><br><strong>Settings</strong></td>
<td align="center" width="560" style="width: 560px;"><img src="docs/nuvio/screenshot/whos-watching.png" width="560" style="width: 560px;" alt="Profile picker"><br><strong>Profiles</strong></td>
</tr>
</table>

## Get started

### Install

Enable **Developer Mode** on the TV first. Then pick one install path:

- **Homebrew Channel:** under **Settings → Add repository**, enter
  `https://rofocale11.github.io/nuvio-native/repo.json`. Go back to **Browse**, open
  **Nuvio Native** and choose **Install**.
- **Direct install:** download the `.ipk` from
  [Releases](https://github.com/Rofocale11/nuvio-native/releases) and install it with
  [webOS Dev Manager](https://github.com/webosbrew/dev-manager-desktop).

Root access is not required. Keep the Developer Mode session renewed, or apps installed through
it will be removed.

### Sign in

Open the app and sign in with your Nuvio account to import your addons and profiles.

Everything runs inside the app: catalogs, the loopback shim, the playback engine and the single
local `nuvio.redb` store. There is no separate server or companion service; a short-lived Node
helper is used only to resolve trailer URLs.

## Known Limitations

- Live TV is not supported yet.
- [May not work on some TV models](docs/nuvio/COMPATIBILITY.md).
- Narrow scope—built around my own workflows rather than broad use cases.

## Documentation

- [Architecture](docs/nuvio/ARCHITECTURE.md) — components, storage and identity.
- [Playback](docs/nuvio/PLAYBACK.md) — probe, route and shim playback contract.
- [Torrent engine](docs/nuvio/TORRENT-ENGINE.md) — engine layers, budgets and stream resolution.
- [TMDB](docs/nuvio/TMDB.md) — the metadata contract and where enrichment is used.
- [Watch progress](docs/nuvio/WATCH-PROGRESS.md) — account mirror and Home refresh.
- [Homebrew Channel repository](docs/nuvio/HOMEBREW.md) — add our repository and install from the TV.

## Attribution

**Nuvio Native** — a fork of Płyń, formerly PlxNative (GPL-3.0-or-later); upstream © Gleb Linnik and
contributors.

This product uses the TMDB API but is not endorsed or certified by TMDB. · www.themoviedb.org

Posters by BetterPosters (btttr.cc); Rotten Tomatoes scores come from that addon.

Torrent playback is powered by [Nuvio Engine](https://github.com/NuvioMedia/nuvio-engine)
(GPL-3.0-or-later), built on libtorrent; its third-party notices ship with each release.

Independent and unofficial; not affiliated with Plex, Inc., LG Electronics Inc., Stremio or Nuvio

Upstream project: [PlxNative README](https://github.com/plxnative/plx-native/blob/main/README.md).
