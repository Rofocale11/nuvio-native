# Nuvio Native handoff

## Current status

Everything from "Build and TV" below is the original 2026-10-10 snapshot, kept as history. The
product branch is `nuvio-native` in https://github.com/Rofocale11/nuvio-native; the authoritative
old fork is https://github.com/Rofocale11/nuvio-native-old (branch `nuvio-native`), pinned in
`MERGE-AUDIT-HISTORY.md`. The current upstream merge point is recorded in `MERGE-AUDIT.md`, and the
deployed 0.10.0 stable build runs the v0.1.5 engine after the reverted v0.1.7 migration. Facts that
supersede the snapshot:

- Version **0.10.0**, app id `com.nuvionative.app` (debug `.debug`); all packaging witnesses
  agree and `requiredPermissions` is empty. IPKs: `pkg/com.nuvionative.app_0.10.0_arm.ipk` and
  `pkg/com.nuvionative.app.debug_0.10.0_arm.ipk`. The 0.8.0 names below are historical.
- Every durable record is in **one `nuvio.redb`** — no DB8, no `plxstorage` helper, no DB8
  permission grant. Self-heal quarantines unreadable canonical records; a 50 MiB soft budget
  sheds only cache rows. References to DB8 restoration below describe the pre-migration builds.
- Torrents run through the **in-process C engine** (`libsbengine.so`, no Node fallback), not a
  separate Stremio-compatible server. Settings > Playback has a P2P switch (absent key means ON)
  and Settings > Addons lists/flips installed addons; Default quality, Direct Play and Playback
  engine rows are hidden, not deleted. A torrent/debrid diagnostics panel replaced the inert
  playback-controller placeholders.
- A 2026-11-25 snapshot added the Catalogs selector in the Movies/TV Shows header, explicit addon
  failures with warm catalog/subtitle caches, a GC fixture flake fix and a documentation-only pass.
  The full `make check` gate passed on each of the first three: **146 steps — all ok** (app 1491,
  `plx_media` 2501, `plx_screens` 2347, `plx_data` 1667, `plx_plex` 839; Python harness 753
  tests). The local stable IPK and deployed set predate that snapshot. The named changes remain in
  `git log`; their hashes are deliberately not repeated here because they drift.
- The deployed 0.10.0 stable build was deployed with `make FLAVOR=stable RELEASE=1 deploy`
  (`verify-deploy: 50 files match`) and the owner confirmed it works.
- On 2026-11-25 the owner confirmed on the `45UR7500PSC` all previously open device items:
  DTS/TrueHD/Opus in-app stereo PCM decode in Auto (no native path on this set), the Catalogs
  selector and capsules, addon failures and catalog/subtitle cache warmth across relaunch,
  the P7 HDR10 fallback, cross-device watch sync on a real account, audio and rating defaults,
  English audio, visible subtitles, redb relaunch/reboot persistence, prime rate and floors,
  hold `reason=time`, the 30 s decision, the Streams picker, the HUD logo, last-played resume
  and the in-app reset. The cold detail open now meets ≤800 ms and the `plx_nuvio_probe`
  sim-probe comparison is done. **Not verified:** replay fixtures need `tools/plxnative-rec
  rerecord` on a macOS simulator before `make check-replay` is trusted.
- Idea, not implemented: the torrent engine's 1 MiB prebuffer only keeps a cold probe from seeing
  a zero-byte URL; it does nothing for playback now that the player holds Play until Starfish has
  three seconds. The safe way to reclaim its ~3.8 s is to skip the wait when the durable probe cache
  already has a content-keyed entry for this torrent+file (`probe-cache.json` in `shim_probe.rs`) —
  on a replay the probe never reads the swarm, so the head start buys nothing. That needs a hint
  from the shim into `sbengine::resolve_stream`.
- Remaining PMS gaps that cannot be closed in this tree: Live TV has no source in Nuvio, so DVRs,
  EPG lineups, airings and tuning stay unanswered. A real SSE push feed needs a streaming HTTP
  response and a live session table the shim does not have — the route is parked with a 404 so the
  client stops reconnecting rather than retrying an empty 200 forever. Transcoding and relay need a
  server that does not exist: parts play direct. A portable `plex://` guid join across servers has
  no meaning for addon content, and the Library's date-band rail is absent because addons supply no
  real `addedAt`. The work done on the closable gaps was verified by host tests only; an owner TV
  pass is still required for on-device behavior.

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
- With the original Nuvio running, import its configuration using
  `node tools/nv-import-nuvio.mjs 10.0.0.73 --appid com.nuvionative.app.debug`
  (use `com.nuvionative.app` for stable). This reads the original app's localStorage.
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
- Initial audio selection prefers compatible English dialogue over a foreign-language
  file default or English commentary. Explicit audio selection still takes precedence.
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

## Verified on debug TV

- Install, launch, Home, real metadata, posters/backdrops, and all four imported
  addons: Nuvio Catalog, OpenSubtitles v3, AIOStreams SELection, BetterPosters.
- AIOStreams 86.4 GB HEVC 3840×2160 at 23.976 fps, DV P8, AC3: Starfish reported
  `hdrType: DolbyVision`; displayed frame counts and play position advanced.
- Pause held the play position; resume advanced it. Multiple seeks returned success
  and resumed playback through CDN range reopens.
- Audio switch to EAC3, selection of another 4K DV source (3832×1600), and playback
  after that source switch. Selected embedded subtitles returned HTTP 200 and emitted
  nonempty timed subtitle cues (dialogue is never logged).
- Addons restored after app reinstall/relaunch (from DB8 at this snapshot; the single redb
  replaced DB8 on 2026-11-22).

## Device playback verification (upstream merge, 2026-11-22)

The owner deployed the merged debug build to an LG `45UR7500PSC` (webOS 10.3.1,
board `K8LPN_DVB`) and confirmed playback of a probed addon stream. The event log
shows the probe (then `ff::probe`, now `plx_nuvio_probe`) reporting `hevc 3840x2160`,
a DIRECT PLAY decision, `SMP Load ok=1`, the exported window bound to the video plane,
`feed: presented`, `timeline playing` advancing for ~135 s, and a clean stop with the
callback gate reporting `dropped=0`. See `docs/nuvio/MERGE-AUDIT-HISTORY.md` for the exact
evidence and its scope (HDR10, not DV P8; no seek/resume cases in this run). At that
point the extraction itself still needed a sim probe and one TV playback run; later
debug and stable installs shipped it and the owner confirmed the current stable build
works. The dedicated sim-probe comparison was confirmed on the 7500PSC on 2026-11-25
(see Current status).

## Stable TV observation

The user confirmed Home, 4K Dolby Vision playback, seek, pause/resume and visible
English subtitles on the stable build before the audio/login/rating follow-up.
A fresh approval on the follow-up release reached the local server and loaded the
account addons. At that time physical checks of the new audio default and rating setting
remained pending; the stream probe was not proof of playback. Owner confirmed both on the
7500PSC on 2026-11-25 (see Current status).

## BetterPosters / My List delivery

The refreshed debug TV rendered BetterPosters with RT percentages, including
Continue Watching. Add and Remove from My List were confirmed by fresh backend
pulls, and the existing list returned after the test. The final stable package
built from `6e9c2acc` installed with a matching payload hash, launched Home with
`features=release`, restored four DB8 addons and loaded the saved library.
See `VALIDATION.md` for the checks and the intentionally stopped broad host run.

## Known limitations / follow-up

- Watch progress, its account-key map and the shim key table now live in the same `nuvio.redb` as
  the addon config and every preference; they survive a reboot only when `nuvio_data_dir()` resolves
  to a persistent directory (confirm on the set — the last fallback is `/tmp`). The last-played
  source fingerprint lives there too: a resume re-selects the file the viewer actually played while
  addons still offer it, without ever storing a signed URL. The shim now mirrors
  `/:timeline` into the Nuvio account and pulls other devices' resume points back, with IMDb-first
  identity, a 60 s playing throttle and a newer-wins merge. Home re-reads its hubs when a real merge
  bumps the shim's content generation, and a lane seated on an empty first answer adopts the cards
  that arrive later. See `WATCH-PROGRESS.md`; cross-device sync was confirmed on a real account
  on the 7500PSC on 2026-11-25 (see Current status).
- The prior stable QR attempt authenticated but failed discovery with
  `discovery_insecure_only`. A host regression reproduces that failure and passes
  with the registered-shim fix. Fresh stable approval reached the server and loaded
  account addons.
- Rotten Tomatoes on posters comes from BetterPosters. Separate detail scores depend
  on addon metadata. The user chose poster ratings for now; no MDBList key was added.
- The Nuvio account backend session, addon configuration and all native preferences are
  records in the one `nuvio.redb`; none of them is a DB8 record or a separate runtime file.
- Account audio/subtitle preferences are **provided by the shim** on the same
  `/api/v2/user`, `/api/v2/user/profile` surface the mock grades: one Nuvio login is one profile,
  `/user`, the Home roster and switch share its identity, the Settings rows read and PUT through
  that surface, and the values persist in `AccountPrefs` across a restart.
- A Nuvio boot no longer takes upstream's dev-bootstrap path: the shim token is a PMS credential,
  not a dev identity, so the boot keeps the account authority, resumes the stored Nuvio sign-in
  and publishes its one profile. That seat is what makes the Settings rows editable. A fresh
  install with no stored sign-in now opens the Nuvio QR sign-in instead of dropping straight into
  Home.
- At this snapshot, torrents required a configured Stremio-compatible server or explicit
  local scanning, and the user's P2P-disabled setup was tested with HTTP/debrid streams.
  Superseded: the current tree runs the in-process C engine (`libsbengine.so`) and offers
  torrent picks when Settings > Playback P2P is ON (default ON); HTTP/debrid streams need
  no engine.
- <!-- Fork Rofocale11: was "No DTS/TrueHD audio conversion. A compatible AAC/AC3/EAC3 track is required." -->
  In Auto the app now converts DTS, TrueHD and Opus to stereo 48 kHz PCM when the TV has no native path; a compatible AAC/AC3/EAC3 track is no longer required for those.
- P7 enhancement-layer playback is unsupported (dual-layer streams are refused). The HDR10
  base-layer fallback was confirmed on the 7500PSC on 2026-11-25; it has not been tried on the
  CX, where P8 Dolby Vision was tested.
- Some upstream images/logos are absent; the proxy cannot manufacture missing images.

The stable verification procedure is in `VALIDATION.md`; the final task report records
its observed results.
