<!-- Fork Nuvio: the repository landing page must present Nuvio Native, not upstream's Plex client; this root file is kept from docs/nuvio/README.md at every upstream merge. Source of truth: docs/nuvio/README.md; keep the two in sync. Upstream's original is in git history. -->

# Nuvio Native

Your addons. Your TV. One native app.

[Latest release](https://github.com/Rofocale11/nuvio-native/releases) · [LG webOS TV](docs/nuvio/COMPATIBILITY.md) · `GPL-3.0-or-later`

Nuvio Native is an unofficial, free, open-source Nuvio client for LG webOS televisions. It
brings your Nuvio and Stremio-compatible addons together in one native interface — browsing,
search and playback all happen on the television itself. There's no separate server to set up,
and no computer that has to stay switched on.

## Get started

There are just three steps, and you don't need a rooted TV.

1. **Install the app.** Turn on **Developer Mode** on the TV, then either add this repository in
   Homebrew Channel — **Settings → Add repository**, then enter
   `https://rofocale11.github.io/nuvio-native/repo.json` — or install the `.ipk` from
   [Releases](https://github.com/Rofocale11/nuvio-native/releases) with
   [Dev Manager](https://github.com/webosbrew/dev-manager-desktop).
2. **Sign in once.** Open Nuvio Native and sign in with your Nuvio account. Your addons and
   profiles come across on their own — there's nothing else to set up on a computer.
3. **Find something to watch.** Browse Home, search, or open your Watchlist. Pressing a title
   shows its details first; Play picks a stream, and you can always choose a different source
   from the Streams menu.

One thing worth knowing: Developer Mode sessions expire after a while (that's LG's rule). If a
session lapses, apps installed through it are removed — renew it, reinstall, and sign in again.
Your watch progress lives in your account, so you'll pick up where you left off.

## What it does

- **Your addons, one library.** Movies, series, catalogues and search from the addons you
  already use — no setting everything up again by hand.
- **Playback without a server.** A torrent engine built into the app streams directly on the
  TV, inside a bounded memory window. The stream picker shows resolution, codec, HDR, size and
  bitrate before you choose, so you know what you're getting.
- **Detail pages with the extras.** Cast and crew, trailers, collections and person pages, with
  TMDB metadata and PostersPlus artwork. Skip-intro and skip-credits buttons show up when
  timings exist for that file. Not every title has them — when they don't, nothing is hidden
  about that.
- **Live TV from your addons.** Channel catalogues from your addons become a Live TV lineup you
  can browse like any other part of the app.
- **Profiles, watchlist and resume.** Up to six profiles with optional TV PINs, plus Watchlist
  sync, watch progress, Continue Watching and Up Next — all kept in sync with your account.
- **See why a stream stalls.** Peers, delivery rate and buffer health in one panel while it
  plays. If something stalls, the reason is right there — handy for you, and handy to include
  in a bug report.

## See it on a television

![Nuvio Native home page](docs/nuvio/screenshot/home-page.png)

<table align="center" cellpadding="8" style="width: 1152px; margin: 0 auto;">
<tr>
<td align="center" width="560" style="width: 560px;"><img src="docs/nuvio/screenshot/detail-page.png" width="560" style="width: 560px;" alt="Detail page"><br><strong>Detail page</strong></td>
<td align="center" width="560" style="width: 560px;"><img src="docs/nuvio/screenshot/watchlist.png" width="560" style="width: 560px;" alt="Watchlist"><br><strong>Watchlist</strong></td>
</tr>
<tr>
<td align="center" width="560" style="width: 560px;"><img src="docs/nuvio/screenshot/whos-watching.png" width="560" style="width: 560px;" alt="Profile picker"><br><strong>Profiles</strong></td>
<td align="center" width="560" style="width: 560px;"><img src="docs/nuvio/screenshot/detail-enrichment.png" width="560" style="width: 560px;" alt="Cast and extras"><br><strong>Cast &amp; extras</strong></td>
</tr>
<tr>
<td align="center" width="560" style="width: 560px;"><img src="docs/nuvio/screenshot/settings.png" width="560" style="width: 560px;" alt="Settings"><br><strong>Settings</strong></td>
<td align="center" width="560" style="width: 560px;"><img src="docs/nuvio/screenshot/search.png?v=2" width="560" style="width: 560px;" alt="Search"><br><strong>Search</strong></td>
</tr>
</table>

Screenshots from the stable app on an LG webOS TV with real addon data. Posters and clips belong
to their owners; metadata comes from TMDB and the installed addons.

## Good to know

- **Which TVs work?** Nuvio Native is built for LG webOS TVs and verified on an LG 45UR7500PSC
  (webOS 10.3.1 ponytail-papikonda). Other models and firmware may work — startup is checked
  against a wide firmware matrix — but playback is only proven where it's actually been watched.
  The full record is in [Compatibility](docs/nuvio/COMPATIBILITY.md), and a report from another set, either
  way, genuinely helps.
- **Your data stays yours.** Everything — sign-in, addons, profiles, watch state — lives in one
  local store on the TV. There's no Nuvio Native account to create and no analytics; the app
  only talks to the addons and services signed into.
- **Maintained by one person.** I build and maintain Nuvio Native openly, in my spare time.
  Updates land when they're finished and tested, support replies may take a while, and I can't
  promise dates I can't keep. Release notes say plainly what changed — and what still isn't
  perfect.

<details>
<summary>Documentation</summary>

Technical documentation, in reading order:

- [Architecture](docs/nuvio/ARCHITECTURE.md) — components, storage and identity
- [Playback](docs/nuvio/PLAYBACK.md) — how a stream gets from an addon to the screen
- [Torrent engine](docs/nuvio/TORRENT-ENGINE.md) — budgets and stream resolution
- [TMDB](docs/nuvio/TMDB.md) — where enrichment is used, and where it isn't
- [Homebrew Channel repository](docs/nuvio/HOMEBREW.md) — how the feed is published

Pull requests are welcome. For anything larger than a small fix, please open an issue first so
the direction can be agreed before code is written.

</details>

## Attribution

Nuvio Native is a fork of Płyń, formerly PlxNative (GPL-3.0-or-later); upstream © Gleb Linnik and
contributors.

This product uses the TMDB API but is not endorsed or certified by TMDB. Posters by
PostersPlus. Torrent playback is powered by
[seedpipe](https://github.com/lieranderl/seedpipe) (Apache-2.0), a pure-Rust BitTorrent
engine vendored in this repository; third-party notices ship with each release.
<!-- Fork Nuvio: the torrent engine changed from Nuvio Engine/libtorrent (libsbengine.so)
to vendored seedpipe; attribution follows the engine that actually ships. -->

Independent and unofficial; not affiliated with Plex, Inc., LG Electronics Inc., Stremio or Nuvio.

Upstream project: [PlxNative README](https://github.com/plxnative/plx-native/blob/main/README.md).
