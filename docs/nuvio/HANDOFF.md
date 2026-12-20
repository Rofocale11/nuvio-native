# Nuvio Native handoff

## Current status

Everything from "Build and TV" below is the original 2026-10-10 snapshot, kept as history. The
product branch is `nuvio-native` in https://github.com/Rofocale11/nuvio-native; the authoritative
old fork is https://github.com/Rofocale11/nuvio-native-old (branch `nuvio-native`), pinned in
`MERGE-AUDIT-HISTORY.md`. The current upstream merge point and its gate results are in
`MERGE-AUDIT.md`. The first public fork release was v0.1.0 and the current release is v0.1.7;
`RELEASE.md` records the runbook. The shipping engine is vendored seedpipe 1.2.1. Facts that
supersede the snapshot:

- Stable builds are **v0.1.7**: `pkg/appinfo.json` and `rust-modules/Cargo.toml` carry it and the
  stable IPK is `pkg/com.nuvionative.app_0.1.7_arm.ipk`. Debug builds emit
  `pkg/com.nuvionative.app.debug_0.1.7_arm.ipk`. App id is `com.nuvionative.app` (debug `.debug`);
  `requiredPermissions` is empty. The 0.8.0 names below are historical.
- Every durable record is in **one `nuvio.redb`** — no DB8, no `plxstorage` helper, no DB8
  permission grant. Self-heal quarantines unreadable canonical records; a 50 MiB soft budget
  sheds only cache rows. References to DB8 restoration below describe the pre-migration builds.
- Torrents run through the **in-process pure-Rust seedpipe engine** (no Node fallback), not a
  separate Stremio-compatible server. See `TORRENT-ENGINE.md` for the TV profile and the
  verification still owed on the set. Settings > Playback has a P2P switch (absent key means ON)
  and Settings > Addons lists/flips installed addons; Default quality, Direct Play and Playback
  engine rows are hidden, not deleted. A torrent/debrid diagnostics panel replaced the inert
  playback-controller placeholders.
- The stable build on the set matches the current tree, installed with
  `make FLAVOR=stable RELEASE=1 deploy` (`verify-deploy: 50 files match`). Playback startup is one
  gate on what Starfish holds — see `PLAYBACK.md`; the owner confirmed it behaves well. Dated
  device confirmations, gate counts and the remaining replay-fixture gap are in `VALIDATION.md`.
- The torrent engine no longer waits on a 1 MiB prebuffer before returning the stream URL: that
  threshold cannot fire before a full piece verifies on 4 MiB-piece torrents and only added up to
  10 s of Preparing. `resolve_open` opens the prebuffer session and serves the loopback URL as soon
  as metadata is in; seedpipe's blocked reads wait for the first piece, and the player's startup
  prime still holds Play. Metadata, stream readiness, probing and refusal still gate play.
- Live TV is served from the installed addon `tv` catalogs (`pmsshim/src/shim_livetv.rs`): each
  catalog item is a channel, its on-now hour is the airing, and a tune opens a session whose HLS
  playlist the shim rewrites onto its own origin and proxies. The proxy decrypts AES-128-CBC
  segments and strips the key tag; for clear-key SAMPLE-AES MPEG-TS it decrypts the per-sample
  H.264 NAL units and AAC/AC-3/E-AC-3 frames in memory before serving clear TS. For CMAF/fMP4 it
  proxies the `#EXT-X-MAP` init segment and media segments separately and serves a combined
  init+media probe URL. The HLS segment reader takes H.264 or HEVC video and AAC, AC-3 or E-AC-3
  audio (`hls_accepts_codecs`, with an HEVC Annex-B framer that caches VPS/SPS/PPS across tuner
  cuts); direct addon HLS also supports MPEG-TS and CMAF/fMP4 (`#EXT-X-MAP`, init segment
  prepended to each media segment). SAMPLE-AES for fMP4, SAMPLE-AES for HEVC, and DRM key formats
  are refused by name; a direct addon playlist carrying `#EXT-X-KEY` is still refused because the
  player reads that playlist itself (the Live TV proxy is where AES-128 and clear-key SAMPLE-AES
  are decrypted). There is no EPG behind an addon, so the guide knows only that synthesized hour,
  and a conversion request is refused.
- HLS gaps that cannot be closed in this tree: **DRM**. A playlist whose `#EXT-X-KEY` names
  `com.apple.streamingkeydelivery` (FairPlay) or a Widevine/CENC key format releases its key only
  to a DRM module the television is not licensed to expose; there is no key material a client can
  fetch, so no lawful or possible decrypt exists. Those channels refuse by name and stay
  unplayable here. The remaining clear-key combinations are refused with their feature's own name
  rather than a principle: SAMPLE-AES over fMP4 and SAMPLE-AES with HEVC over MPEG-TS are not
  implemented, and encrypted direct addon HLS playlists still take the player's own path rather
  than the Live TV proxy's decrypt path. Remaining PMS
  gaps that cannot be closed in this tree: a real SSE push feed needs a live session table
  the shim does not have; `shim_http::Response::stream` exists for finite streaming bodies, but the
  route is parked with a 404 so the client stops reconnecting rather than retrying an empty 200
  forever. Transcoding and relay need a server that does not exist: parts play direct. A portable
  `plex://` guid join across servers has no meaning for addon content. Addons supply no real source
  `addedAt`; the shim persists local first-seen `addedAt` in `nuvio.redb` for PMS compatibility
  but hides viewer-facing Date Added on Nuvio content because a cache timestamp is not source
  recency. The closable gaps
  have host regression pins, and the IntroDB marker path was also confirmed on the owner's set; their
  device evidence is in `release-audits/v0.1.1.md` (and `v0.1.2.md`), not `VALIDATION.md`.

Repo / current fork: https://github.com/Rofocale11/nuvio-native. Commit as
`Rofocale11 <131918567+Rofocale11@users.noreply.github.com>` with no AI
attribution lines. Never modify the installed `space.nuvio.webos` app. Never print
or commit addon URLs or `rust-modules/stremio/nuvio.local.env`.

Read `ARCHITECTURE.md` and `PLAYBACK.md` for the system and decoder contracts, and `PMSSHIM.md`
for the end-to-end shim walkthrough and the current artwork behavior.

---

## 2026-10-10 snapshot

## Build and TV

- Debug: `source ~/.cargo/env; make ipk` → `pkg/com.nuvionative.app.debug_0.8.0_arm.ipk`.
- Stable: `source ~/.cargo/env; make FLAVOR=stable RELEASE=1 ipk` →
  `pkg/com.nuvionative.app_0.8.0_arm.ipk`.
- TV (at this snapshot): ares device `tv`, LG CX, webOS 5, Developer Mode, not rooted. Use
  `tools/nv-tv.py` under `NV_DEVICE=tv tools/tv-lock.sh with …`. Later verification used an LG
  `45UR7500PSC` (webOS 10.3.1, board `K8LPN_DVB`) reached over SSH by `make deploy`; hold
  `tools/tv-lock.sh` either way and release it as soon as the device work pauses.
- Debug UI captures require the `capture` trigger at launch. `shot --frames 6`
  while navigating skips cached frames. Captures exclude the hardware video plane.
  Stable releases have no capture listener or remote FIFO; use the physical remote.

## Completed work

- Play now uses the loaded detail item when the catalog selection has no Part.
  Before creating the playback plan, the route asks the shim for its probed
  decision and consumes that response's codecs, frame rate, tracks and DV fields.
  Unprobed or unsupported media is refused, rather than loaded with guessed codecs.
- The refused curl connections were optional torrent-server scans at
  `127.0.0.1:2710–2714`, not the shim's own loopback port (now 8911 debug / 8910 stable;
  32420 appears only in the old log fixtures). Automatic scans now require
  `enableTorrents: true`; HTTP/debrid playback works without them.
- The photo endpoint resolves relative metadata images and proxies image bytes;
  supported CDN sizing avoids decoding unnecessarily large posters.
- TV addon configuration, the canonical session and every Settings preference now live in ONE
  `nuvio.redb` under `<data>/shim/`, with upstream's storage backend running in process against
  that file. No DB8 helper is packaged or activated; legacy/import files are removed only after
  verified redb persistence. The importer still uses a group-writable handoff directory so the
  native UID can unlink its dev-owned file. Host configuration remains file-backed.
- The Streams overlay lists the shim's ranked choices, with codec, HDR/DV,
  resolution, size and bitrate, and selects through `/nuvio/select` before refreshing
  detail metadata. It waits for discovery so indices do not shift under a selection.
- Login copy is branded Nuvio in all three supplied locales. Release discovery now
  admits the exact registered in-process shim (matching origin, token and machine
  identity); unregistered loopback and remote HTTP candidates retain the release policy.
- Initial audio selection defaults to **Original** for every viewer: with no named language the
  shim selects the container's decodable default track, and an English dub is no longer stamped
  `selected` just for being English. A named language selects a decodable track matching that code.
  An explicit player choice still wins. See `PLAYBACK.md`, "Audio".
- Settings → Playback → Rating source offers IMDb or Rotten Tomatoes. The preference
  uses the canonical session record in the single redb file and updates cached detail presentation. Rotten
  Tomatoes detail scores must be supplied by a metadata addon; absent scores remain absent.
- **Superseded (2026-11-26; see `PMSSHIM.md` §7–8):** this snapshot said BetterPosters supplied
  posters for resolved IMDb ids, `tmdb:` catalog items and synthetic rows. The shipped code passes
  the item's **own** id to `Backend::poster`, so only a literal `tt…` id of ≥7 digits becomes a
  BetterPosters URL (`?rs=RT`); `tmdb:` rows keep their addon poster. The proxy falls back to the
  original on **any** non-ok/empty response, not just 404.
- **Superseded (2026-11-26; see `PMSSHIM.md` §7–8):** this snapshot said TMDB was the primary source
  of landscape art and clear logos everywhere. Real rows publish the addon's `background`/`logo`
  as `art`/`clearLogo` — including Continue Watching and enrichment — and TMDB backdrops/logos are
  written only on synthetic TMDB detail rows. A missing TMDB logo omits `clearLogo` on those rows.
- Movie/show details have Add to My List / Remove from My List. The active Nuvio
  account profile owns the list; individual item RPCs preserve other devices' titles.
  A fresh pull confirms each mutation before the button updates. Home has a paged
  My List shelf. Signed-out users can open login from the button; errors offer Retry.
- Diagnostic redirect logs omit private URL paths, and the TV helper redacts URLs.

Device, stable and artwork verification for this snapshot is in `VALIDATION.md`
(`Debug TV`, `Stable observations`, `BetterPosters and My List follow-up`); the
upstream-merge playback log is in `MERGE-AUDIT-HISTORY.md`.

## Known limitations / follow-up

- Watch progress, its account-key map and the shim key table now live in the same `nuvio.redb` as
  the addon config and every preference; they survive a reboot when `nuvio_data_dir()` resolves to a
  persistent directory (the last fallback is `/tmp`; persistence was confirmed on the 7500PSC). The
  last-played source fingerprint lives there too: a resume re-selects the file the viewer actually
  played while addons still offer it, without ever storing a signed URL. The shim now mirrors
  `/:timeline` into the Nuvio account and pulls other devices' resume points back, with IMDb-first
  identity, a 60 s playing throttle and a newer-wins merge. Home re-reads its hubs when a real merge
  bumps the shim's content generation, and a lane seated on an empty first answer adopts the cards
  that arrive later. See `WATCH-PROGRESS.md`; cross-device sync was confirmed on a real account
  on the 7500PSC on 2026-11-25 (see `VALIDATION.md`, device verification section).
- Rotten Tomatoes on posters comes from BetterPosters. Separate detail scores depend
  on addon metadata. The user chose poster ratings for now; no MDBList key was added.
- Account audio/subtitle preferences are **provided by the shim** on the same
  `/api/v2/user`, `/api/v2/user/profile` surface the mock grades: one Nuvio login is one profile,
  `/user`, the Home roster and switch share its identity, the Settings rows read and PUT through
  that surface, and the values persist in `AccountPrefs` across a restart.
- A Nuvio boot no longer takes upstream's dev-bootstrap path: the shim token is a PMS credential,
  not a dev identity, so the boot keeps the account authority, resumes the stored Nuvio sign-in
  and publishes its one profile. That seat is what makes the Settings rows editable. A fresh
  install with no stored sign-in now opens the Nuvio QR sign-in instead of dropping straight into
  Home.
- Some upstream images/logos are absent; the proxy cannot manufacture missing images.

The stable verification procedure is in `VALIDATION.md`; the final task report records
its observed results.
