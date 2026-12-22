# Nuvio Native validation

## Current status

The dated sections below are historical snapshots; this section is maintained against the tree
recorded in `MERGE-AUDIT.md`, not against a future commit. The product branch is `nuvio-native`.
The current upstream merge point, its landing commit and its gate results live in `MERGE-AUDIT.md`.
The earlier 146-step gates — all ok (app 1491, `plx_media` 2501, `plx_screens` 2347, `plx_data`
1667 and `plx_plex` 839; Python harness 753 tests) — and the `ci/test_disk_budget.py` flake an
earlier run hit and a later pass removed are summarised here; the dated sections below record
those runs without repeating every per-crate figure. The current
stable release is v0.1.7 and the shipping engine is vendored seedpipe 1.2.1. A count in a dated
section is evidence for that tree, not for today's — rerun `make check` before claiming a pass.
The stable-install high-bitrate playback and RAM measurements, and the buffer-sizing comparison
that came out of them, are recorded in a dated section below.

### Post-v0.1.7 improvement slices (2026-12-21)

Focused host evidence for these slices (no `make check` run for the whole slice set):

- HLS CMAF/fMP4: `plx_play_feed` `a_cmaf_playlist_attaches_its_map_and_accepts_m4s_segments` 1/0;
  `plx_nuvio_probe` hls 6/0; `plx_pmsshim` `shim_livetv` 29/0 (including the CMAF rewrite and
  clear-key SAMPLE-AES TS tests: SCEP removal, video+AAC segment, HEVC refusal).
- Sidecar subtitle drift/persistence: `plx_plex` subtitle 17/0; `plx_media` subsync 11/0
  (including `a_drifting_sidecar_aligns_with_a_linear_rate_correction`).
- Foreground cloud refresh: `plx_pmsshim` `watch_pull_window_tests` 2/0 and
  `a_foreground_pull_compares_the_rows_it_replaces` 1/0; app `account_content_tests` 2/0.
- Torrent loopback proof: `plx_stremio`
  `a_loopback_peer_serves_payload_through_the_facade` 1/0 (real tracker+BEP peer on loopback,
  exact payload and downloaded counter). Device/memory evidence is still owed on the TV.
- Trailer timings: `plx_pmsshim` trailer 110/0 (1 ignored); the `search_ms`/`press_ms`/
  `fallback_ms`/`walk_ms` fields make the TV fallback latency measurable; the set's latency is
  still unmeasured.
- Cross-machine reproducibility: `ci/build-ffmpeg.sh` normalizes FFmpeg's recorded configure string
  to `/plx-ndk`; rebuilding against a symlinked NDK at a second path produced byte-identical
  shipped shared libraries (sha256 match) and the post-install guard rejects a leaking build.
- Gates: `ci/check-list-caps.py`, `ci/check-module-layers.py`, `ci/check-deps.sh`, `make check-nodef`,
  `python3 -m unittest ci.test_ci_workflows` (107 tests), and `python3 tools/fork-file-owner.py --audit`
  all pass. The owner smoke-tested the deployed stable release build on the TV on 2026-12-21
  (HLS/Live TV playback, subtitle sync, foreground cloud refresh, general use) and reported
  all good. Quantitative TV-only metrics (trailer fallback latency, mid-film `MemAvailable`)
  remain unmeasured.

### Nuvio collections viewer slices (2026-12-22)

Design record: `docs/nuvio/COLLECTIONS.md`. Slices 1–6, slice 8 (manager/editor) and slice 9
(final parity audit) are landed on the working branch (slice 6 Trakt provider landed 2026-12-22
after the owner supplied the client id; slice 9 closed the §2 matrix on 2026-12-22); slice 7
(hero video) remains deferred by the owner and is the one recorded open capability. `make check`
has not been run for the slice series.

- Host scenes pass on the sealed `nuviolive` simulator (1/1 PASS each): `fork-collections-folder`,
  `fork-collections-rows`, `fork-collections-item-detail`, `fork-collections-focus-art`,
  `fork-collections-tmdb`, `fork-collections-tmdb-detail`, `fork-collections-trakt` (ROWS folder
  movie + show Trakt sources through the local Trakt fixture), `fork-collections-trakt-detail`
  (Trakt `tmdb:<id>` item opens the ordinary Detail page), `fork-collections-manager` (seeded
  manager rows) and `fork-collections-editor` (collection → folder navigation on the same page).
  The Trakt scenes need `DISPLAY=:0 SDL_VIDEODRIVER=x11` on this host's shell (the desktop
  session's Xwayland display).
- Slice 5 focused unit filters: `plx_stremio collections` 16/16, `plx_stremio addons_tmdb` 15/15,
  `plx_pmsshim shim_collections` 13/13, account-prefs test 1/1; `make check-nodef` passed after
  the slice 5 Rust edits.
- Slice 6 focused tests on the final tree: `plx_stremio` 118 passed / 1 ignored (unrelated
  seedpipe engine test) including 7 `trakt` and the Trakt `collections` fixture tests;
  `plx_pmsshim shim_collections` 14/14 including the Trakt resolver loopback test; `plx_net`
  `response_header_tests` 14/14 including final-hop bounded response-header capture;
  `make check-nodef` passed after the slice 6 Rust edits. No TV device claim is made for slice 6
  (the client is HTTPS JSON + image URLs, graded host-side against the recorded/locally served
  payloads).
- Slice 8 focused tests on the final tree: `plx_plex nuvio_collections` 3/3,
  `plx_pmsshim shim_collections` 17/17 (manager CRUD/validation, catalog inventory, TMDB/Trakt
  loopback lookups, mock-account push/pull/outbox backoff), `plx_screens
  settings::nuvio_collections` 9/9 (all shipped-language form fit, mode/draft/picker/refusal
  flows) and `plx_stremio collections` strict-validator tests; `make check-nodef` passed after
  the slice 8 Rust edits. No TV device claim is made for slice 8 (host loop + mock account only).
- Slice 9 final parity audit (host only): the §2 matrix is closed in `COLLECTIONS.md` §8 with the
  evidence above plus three audit fixes — folder-page `All`/`Source N` labels and Settings > Home
  catalogues' collection group label now use the catalog (existing keys, no brand additions), and
  `CollectionFoldersCmd::Reload` re-reads an open folder when collections change while keeping the
  chosen tab and dropping stale landings. `plx_data collection_folders` 4/4 (incl. reload),
  `plx_screens nuvio_collections` 17/17 (9 Settings + 8 folder tests), `plx_screens home_catalogues`
  5/5, `make check-nodef` and `cargo check -p plxnative-modules --features devtriggers` pass;
  localization, language-list,
  module-layer, list-caps, plex-requests, statics and fork-file-owner gates pass; host scenes
  `fork-collections-manager`, `fork-collections-editor`, `fork-collections-folder` and
  `fork-collections-rows` pass 1/1 each on the final tree. Hero video remains the only open §2 gap;
  no new TV device claim is made for slice 9.
- Post-audit focus-art fix (host only): focus decoding now accepts animated WebP as well as GIF,
  because the Perfect Collections pack's 39 animated `focusGifUrl` loops are `.webp` (20–156
  frames); long loops are stored downscaled to fit the existing 16 MiB frame budget while keeping
  all timings, and static `.webp` focus art is accepted as one frame. `plxnative-modules`
  `focus_gif` tests 7/7 pass (real 4×4 and 500×300 two-frame animated WebP fixtures, static WebP,
  adaptive downscale/budget, and WebP over-cap/malformed refusal); no new TV device claim was made
  and the slice 4 TV evidence remains the fixture GIF walk.
- Post-audit regression fixes (host only, no new TV claim): addon source resolution no longer
  requires the pack's legacy `addonId` to equal the installed manifest id before the cross-addon
  exact catalog scan (`plx_stremio collection` 23/23); kept collection-folder cards resolve on
  `/library/metadata/collection:<id>:<folder>` (single/CSV) instead of 404-looping Home
  (`plx_pmsshim shim_collections` 18/18); Home collection shelves take their slot from uniform
  `tileShape` (landscape 420×236, square 375×375) and folder headers center shape-matched art
  (`plx_screens home::tests` 263/263, `nuvio_collections` 17/17, `plx_ui folder_card` 3/3); focus
  workers ignore stale completions, resolve skipped metadata workers as failed, and a one-frame
  static WebP focus asset no longer reports decorative motion (`plxnative-modules focus_gif` 8/8;
  all 83 pack WebPs decoded in a throwaway probe: 39 animated, 44 static). The LG SDL first-raise
  keyboard crash is addressed with a blocking Wayland round trip before `SDL_StartTextInput`
  (`plx_platform_webos` source-order test 1/1; `wl_display_roundtrip` present on all 14 firmware
  inventories) — **pending TV verification**. TMDB query construction was checked live across all
  1308 unique fixture discover combinations (all HTTP 200). `make check-nodef`, `cargo check -p
  plxnative-modules --features devtriggers`, and the localization, language-list, module-layer,
  list-caps, plex-requests, statics, fork-file-owner audit and `git diff --check` gates passed on
  the edited tree (host only; `make check` not run for this follow-up).
- Post-audit focus streaming, card ground and native TMDB fallback (host only, no new TV claim):
  animated WebP focus frames stream frame by frame with `FocusGifInfo::decoded` tracking what is
  available; the card clamps elapsed time to decoded frames (`playable_frame_at`), holds the
  newest decoded frame and prefetches only a decoded next frame so undecoded frames no longer drop
  back to the static cover and flicker; folder cover/focus art draws on the shared dark
  `CARD_PLACEHOLDER` ground and Home folder cards no longer overlay `titleLogoUrl` (the folder
  header keeps it). `shim_collections` falls back to native TMDB when an AIO-shaped catalog source
  reports `Addon not found`/`Catalog not found`, matching the supplied `AIOMetadata-All.json`
  discover params for all 174 addon sources / 171 unique catalog ids in the Perfect Collections
  fixture (providers/regions/votes, genres, companies, keywords, decades, runtime, language/origin
  country, release/status; `trakt.recommendations.*` → trending, `mal.*` → anime discover).
  Focused tests: `plxnative-modules focus_gif` 10/10, `plx_ui focus_gif_playable_frame` 1/1,
  `plx_ui folder_card` 3/3, `plx_screens nuvio_collections` 17/17, `plx_pmsshim shim_collections`
  20/20; `make check-nodef`, `cargo check -p plxnative-modules --features devtriggers`, and the
  localization/language-list/module-layer/list-caps/plex-requests/statics/fork-file-owner/
  placeholder/deps gates pass on the edited tree. The visual/animation fixes await a fresh device
  run; `check-placeholders` needed five existing collections status-form references marked
  placeholder-exempt (same convention as `collection.rs`/`home`/`settings_nuvio_profiles.rs`).
- Slice 4 device evidence (debug install, release-profile
  `make FLAVOR=debug ARM_PROFILE=release deploy`; `arm_profile_guard.py --flavor debug` reports
  `release`): six 1920x1080 panel captures with `home.shelf.1.card.0` focused show the four-frame
  focus GIF animating while the unfocused card holds its static cover; focusing
  `home.shelf.1.card.1` shows the lifted, lit focus rim; `bench collections-focus` PASS (`loop
  samples=56, median=58, robust_min=53`, `fps median=54` reported, walk legs worst 26.4/32.5 ms;
  report-only, no ceiling declared). Exact commands and regression signature: `TV-LOOP.md` and
  `COLLECTIONS.md` §8.

### Agent host loop (2026-11-26, uncommitted)

`plxnative-nuviolive` was exercised on the Linux host with `sim-nuvio-linux`: three public addon
manifests installed (Cinemeta, Torrentio, OpenSubtitles), the dedicated local TMDB key configured,
the boot log proving the sealed private store, five navigation keys driven
through the remote FIFO, and a 1920x1080 PNG written and opened. The Home shot showed real catalog
posters and TMDB hero copy; a cast-card press reached a person page with a real Matt Damon biography
and 227 TMDB filmography credits, proving the shim's person routes need no Discover stand-in. After
`HOST=1 ./ci/build-ffmpeg.sh` and staging the five `pkg/lib*-plx-host.so.*` files (the fork's
libswresample addition was missing from the older local host build), the boot log bound all five
host libraries. A local H.264/AAC file served through `tests/serve_fixtures.py` then played through
`tools/nuvio-sim.py --media`: Range 200/206 requests, `ff: v=#0 codec=h264 2048x872`, AU framing,
and HUD position advancing 1 s → 17 s under `clocksink`, with the player HUD captured. No TV,
Nuvio sign-in, Plex account or household redb was touched. Torrentio's own stream endpoint was read
directly: the bare endpoint returned 433 streams for `tt33764258`, the tracked configured
`qualityfilter=…|limit=2` endpoint 9; with the then-current host engine enabled (at that date
`--host-engine` staged the host `libsbengine.so`; today the same flag arms `nuvioengine` and
starts the compiled-in seedpipe), the live Streams pill showed **Torrentio · 8** for a 2026
movie, and an episode still opened the same picker carrying that episode's ratingKey (the plain
host build correctly drops torrent-only sources when p2p is off). The recipe is
`docs/nuvio/SIM-LOOP.md`. This is host evidence only — no decoder, no video plane, no device claim.
The counts are a **dated live snapshot** of public addons, not a gate: re-running them today can
return different numbers, so treat them as an illustration of the picker, not a release check.

Every durable record now lives in one `nuvio.redb` (no DB8 helper, no permission grant), with
self-heal for unreadable canonical records and a 50 MiB cache-only soft budget. The 0.10.0
stable package built from `84a00aa68` was deployed with `make FLAVOR=stable RELEASE=1 deploy`
(`verify-deploy: 50 files match`) and the owner confirmed it works.

### Age-gated trailer search fallback (2026-12-14, uncommitted)

YouTube's anonymous age gate is permanent per id, so a title whose whole metadata trailer list is
red-band had nothing to play. When the resolve walk refuses every metadata candidate the shim now
searches YouTube for the title (one `youtubei/v1/search` POST through the innertube resolver),
ranks the answer for what each hit is (naming the film and being a trailer first, music videos and
scene clips last), and walks those ids through the same block map, decipher cache, quality scan and
publish gate. Design and device log evidence: `docs/nuvio/TRAILERS.md` §§1, 8.

Host evidence (`make sim-nuvio-linux` + `nuviolive`, three tiles pressed per title, every Part
requested and scored by HTTP status): Showgirls chip 0 keeps its own `wGvXwCU7i10` (1080p), chip 1
substitutes the restored French trailer `n_EiSpPjOFM`, chip 2 `4Ui0mBoIXig` ("Showgirls | Trailer"),
all three `http=200` and three different uploads; Irreversible chips play the 2K-restoration
official trailer, a German dub and a 2019 trailer, all `http=200`; Jigsaw's chips all land on the
one anonymously playable Jigsaw trailer, each `http=200` — YouTube surfaces no other Jigsaw upload,
so the ranking cannot invent a teaser. `plx_pmsshim`'s unit suite includes the fallback walk
(searched id publishes, healthy title never searches, refused tile substitutes on its own key, two
tiles keep different copies, a chip whose copy a sibling shows substitutes, a copy that another chip
plays is reused rather than 404'd, a dead remembered substitute is replaced, a resolved-but-
unpublishable own copy substitutes, ten gated chips reach ten searched copies, synthetic-key query).
The resolver's own payload parsing and ranking are pinned by unit fixtures plus the
`#[ignore]`d live smoke above, not by a stub child.

Device evidence, owner-run: Irreversible's two gated chips play two different videos (confirmed on
the set), and Goodfellas' second and third chips are both refused metadata ids that each substituted
and served their Part as an MPD. The fallback's **latency on the television has never been
measured** — the trailer lines carry `search_ms`, `press_ms`, `fallback_ms` and `walk_ms`, so
a device run can measure it, but the extra resolve time on a gated title is still a host
observation only. Autoplay and full-trailer modes are
still TV-only behaviours for the reasons in `tests/nuvio-fork-scenes.json`.

### Pre-release TV gate (2026-11-27, uncommitted)

`tools/nuvio-tv.py gate --scene home-nav-deep` is a **local owner-run** pre-release check, not a CI
gate: `ci.yml` has no runtime that renders or holds 60 fps, and this loop never touches the stable
install. It boots the debug install with the owner-approved `ARM_PROFILE=release` binary and the
benchmark-only addon, and grades `loop_floor` / `worst_ceiling_ms` / `stall_ceiling_ms` over a strict
majority of boots.

The gate is a **cache-state A/B across boots**: run 1 deletes the debug install's image cache and
`nuvio.redb` before booting, so it is pure cold; run 2 reuses what run 1 created, so it is warm. The
evidence JSON records each run's `cache` label and full grade. `--runs 3` gives one cold and two warm
boots. This replaces the earlier within-walk "cold down / warm up" reading of the words.

The scene is **15 Down @0.5 s, 2 s rest, 15 Up @0.5 s**; each leg is ONE `tv-session.sh keyseq`
call, so the cadence is spaced on the set (the old per-key `key` path cost ~2.5 s per key). An
earlier, pre-reset run of this shape (panel on) passed: `loop robust_min=55`, `fps median=59`, worst
robust-max 30.7 ms, stall peak 162.7 ms over 60 drops, with the down leg at 162.7 ms / 37 drops and
the up leg at 36.8 ms / 23 drops. Log: `/tmp/nuvio-tv-bench-c4zw7nlp/bench-home-nav-deep.log`. The
220/300 ms ceilings are inherited from the old 20-key baselines; the cold/warm gate result supersedes
this single run. `fps=` is reported, never gated: the present gate skips settled frames, so a 60 fps
median is not the contract.

Definitive cold/warm gate run: **2/2 PASS** (`/tmp/nuvio-tv-gate-6tlj7fpi/gate-home-nav-deep.json`).
The reset line confirmed exactly what was erased: the debug install's `-imgcache` directory and
`nuvio.redb`; after boot 2 both existed again.

| Boot | Cache state | loop robust_min | worst robust-max | stall peak | drops | down / up legs |
|---|---|---|---|---|---|---|
| 1 | cold — imgcache + redb erased | 55 | 44.2 ms | 168.9 ms | 34 | 168.9 ms / 26 drops · 42.9 ms / 8 |
| 2 | warm — reuse of run 1 | 51 | 34.4 ms | 180.9 ms | 71 | 180.9 ms / 49 drops · 34.4 ms / 22 |

The cold boot's down leg carries the cache-fill cost (168.9 ms, 26 drops); the warm boot has few
worst-frame outliers but MORE over-budget frames overall (71 vs 34) and a 180.9 ms stall in its down
leg. Neither is a stable 60 fps result — the gate is a gross-regression gate, not a 60 fps claim.
An earlier cold/warm run (`/tmp/nuvio-tv-gate-ng202vgx/`) passed 2/2 too, with a 278.5 ms stall in
the warm boot — close to the 300 ms ceiling — which is why that ceiling should not be tightened
without more samples. Logs of the definitive run:
`/tmp/nuvio-tv-bench-a0guh_q4/bench-home-nav-deep.log` and
`/tmp/nuvio-tv-bench-ycdr8gsb/bench-home-nav-deep.log`.

#### Smoothness verdict and cause (2026-11-27)

The old 220/300 ms ceilings were too loose to answer "is scrolling smooth". The scene now grades
only the window from the first key: **at most 5 frames over 22 ms and none over 33 ms across the
30-click walk**; the first-mount stall is reported as `boot max=… (informational)`. Re-running the
gate with that contract: **0/2 FAIL** (`/tmp/nuvio-tv-gate-9uqwztww/gate-home-nav-deep.json`) —
cold 28 frames over 22 ms with a 46.1 ms max, warm 87 with a 37.2 ms max. So the build was not smooth
enough by that contract at the time. The old PASS figures above are gross-regression evidence
only; this 5/33 verdict was later superseded by the calibrated 15/40 contract below.

A draw-class A/B on the same walk with the same warm cache isolates where the scroll jank comes
from (one run per mask, walk window only, boot excluded):

| Leg | Frames >22 ms | Max frame |
|---|---|---|
| baseline | 65 | 31.5 ms |
| `plxnative-drawmask=image` | 71 | 30.7 ms |
| `plxnative-drawmask=card` | 14 | 36.5 ms |
| `plxnative-drawmask=glass` | 12 | 31.9 ms |

Removing card or glass drawing removes ~80% of the hitches; removing image drawing does not. The
frame-time breakdown agrees: `results=` (network delivery) is 0.1–0.2 ms in the worst walk frames —
time goes to `draw` (`pagex2`/`src` card and row painting) and `swap`, with occasional `prepare` +
`px=` texture uploads. So the scroll jank is **app drawing workload, not addon fetching**.

This is not purely a TV fault either. `profile-tv` records the T820 at a fixed 672 MHz with no DVFS,
thermal and CPU frequency ruled out, and a GPU-queue floor where late frames wait in `clear` while
the CPU is idle. A near-empty draw mask still misses 0–3 refreshes per 60; a normal Home grid misses
7–15. The hardware sets the budget; the app's card/glass drawing spends more than it. The remaining
12–14 hitches with card/glass off are consistent with that floor. Attribution to GPU queue versus
CPU work for THIS scene still needs a `framecb`/`framering` scheduler trace or HWCNT leg; the A/B
names the drawing classes, not the ultimate wait. Logs:
`/tmp/nuvio-tv-bench-fy2fndey/` (baseline), `y8lh_xwv` (no image), `sbxym7u6` (no card),
`yv5gqoh8` (no glass).

### Device verification on the 7500PSC (owner, 2026-11-25)

The owner confirmed on the LG `45UR7500PSC` (webOS 10.3.1, board `K8LPN_DVB`):

- DTS, TrueHD and Opus tracks each decode in the app to stereo 48 kHz PCM in Auto, because
  this set has no native path for those tracks. This closes the codec item in `PLAYBACK.md`.
  Recorded as an observation on this set, not as a rule that overrides a native decoder.
- The Catalogs selector in the Movies/TV Shows header, its capsule and the Collections
  fallback (`84a00aa68`); explicit addon failures, and catalog/subtitle caches staying warm
  across a TV relaunch (`e0b584c0c`).
- Every previously open device item: the P7 HDR10 base-layer fallback, cross-device watch
  sync on a real account, the new audio default and rating setting, the English audio default
  on a newly started stream, visible subtitle compositing, relaunch/reboot persistence of
  Settings, addons, My List and watch state, the startup-prime 1.2× rate and 3 s floor, the
  3 s progressive hold's `reason=time`, the 30 s deadline-only `/decision`, the two-level
  Streams picker's native playback and slide animation, the HUD logo on device, the
  last-played-source resume, and the in-app reset. (The startup-prime and `reason=time` items
  describe what that build did; both mechanisms were removed afterwards on the owner's
  direction — see `MERGE-AUDIT.md` — so this line is a dated observation, not current policy.)
- The cold first detail open now meets the ≤800 ms target, and the dedicated
  `plx_nuvio_probe` sim-probe comparison is done. No new phase figures were captured in this
  update; the `ms=1439…2061` figures below belong to the earlier snapshot.

**Still not verified:** `make check-replay` against rerecorded fixtures. The replay anchors
need `tools/plxnative-rec rerecord` on a macOS simulator before that gate is trusted — the
Linux host cannot do that step.

**Owner confirmation (2026-11-26):** the other former gaps — fresh cold-detail phase figures,
engine prebuffer and the firmware/vendor unit matrix, release-tag CI gates, multi-hour stability,
and a TV run attributed to the post-extraction probe — are verified. No command or log for them was
attached to this document.

## Debug TV

On the LG CX (`tv`, webOS 5 Developer Mode), the debug app installed and launched,
loaded Home with real metadata, posters and backdrops, and used all four imported Nuvio
addons: Nuvio Catalog, OpenSubtitles v3, AIOStreams SELection and BetterPosters.

An AIOStreams 86.4 GB HEVC 3840×2160 source at 23.976 fps, Dolby Vision P8 with AC3,
played through Starfish with its decoder reporting `hdrType: DolbyVision`. Displayed
frames and play position advanced; pause held the position, resume advanced it, and
multiple seeks succeeded, resuming through CDN range reopens. Audio switched from AC3
to EAC3. The Streams overlay selected another 4K Dolby Vision source (3832×1600), which
played and sought. Selected embedded subtitles returned HTTP 200 and emitted nonempty
timed cues (dialogue is never logged); an external addon subtitle also fetched
successfully (2,047 parsed cues ready). These are native event-log observations. UI-plane
screenshots cannot prove video-plane appearance or visible subtitle compositing.

Addon configuration restored from DB8 after reinstall/relaunch (DB8 at this snapshot; the
single redb replaced it on 2026-11-22). Stable import testing
exposed a sticky-`/tmp` unlink failure; the handoff now uses a group-writable directory
so a verified import is consumed rather than replayed on each launch. The original Nuvio
app was read only for addon import and was not modified.

## Host checks

The detail Play regression and unprobed decision refusal tests failed before their
fixes and passed afterward. Storage tests cover opaque addon persistence separately
from session state, restart, readback verification and rejected writes. Shim tests
cover image passthrough, actual HEVC/DV/track metadata and decision refusal.

Fresh synthetic UI anchors pass Targets and Resolve (six replays, zero differences).
The shipping Rust feature set passes `make check-nodef` (the `rust-modules/rust-toolchain.toml` pin,
`--no-default-features --features play-uri,play-feed`; a bare `--no-default-features` drops the
playback backends).
The complete `make check` gate passed: all 79 auxiliary steps and the 443-test Python
harness at this snapshot (146 steps and a 753-test harness at that time), plus the
default and hostsim Rust suites and lint checks. Representative
unit-test result lines (the gate retains every crate's result):

```
test result: ok. 493 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;
test result: ok. 1165 passed; 0 failed; 7 ignored; 0 measured; 0 filtered out;
test result: ok. 1205 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;
```

The ignored media cases require the native host FFmpeg/libass integration harness;
the other ignored case requires a breadcrumb capsule produced on the TV. The shim and Stremio addon suites also passed:

```
test result: ok. 15 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;
test result: ok. 37 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;
```

The release discovery regression first failed under `HttpsOnly` and then passed.
It covers the registered shim plus rejected absent registration, wrong token, wrong
machine identity, wrong port, unowned resource and a falsely registered LAN server.
English audio tests cover a foreign default and English commentary. Rating tests
cover the canonical preference (DB8 at this snapshot; the redb session record now) and
switching a cached detail without
substituting IMDb when RT is absent. The picker was inspected in the simulator;
all three fresh synthetic fixtures passed both replay modes with zero differences.

## Stable release

Historical 0.8.0 package (the release line is now at v0.1.2) built with
`source ~/.cargo/env; make FLAVOR=stable RELEASE=1 ipk`.

Install `com.nuvionative.app` with `tools/nv-tv.py`, import the same addons into that
app ID, and launch it. Verify the installed binary against the packaged binary and
the event log's `features=release` identity. Check Home, then use the physical remote
to play a 4K Dolby Vision source, seek, pause/resume and enable subtitles. Collect
native decoder, timeline and subtitle-cue evidence alongside the viewer's observations.
The release disables injected remote keys and UI capture, so visible playback/subtitle
checks require the physical remote. Addon restoration should be checked by relaunching
with the consumed import file absent.

## Stable observations

The user confirmed Home, 4K Dolby Vision playback, seek, pause/resume and visible
English subtitles on the initial stable build. The follow-up release installed and
launched, restored four addons from DB8 (the store in use at that time), and its payload
hash matched the installed binary; the boot identity reported `features=release`.

A fresh QR approval then logged `authorized — discovering server`, reached the
registered Nuvio server, installed its PMS client and loaded the account's addons.
The previous `discovery_insecure_only` failure no longer occurred. A newly selected
source probed as HEVC 3840×1604, 23.976 fps, Dolby Vision, two audio tracks and three
embedded subtitles. That probe alone does not establish playback or English audio. Later (2026-11-25) the owner
confirmed the new audio default and rating setting, playback and English audio on the 7500PSC;
see the device verification section above.

## High-bitrate direct play, buffer sizing and app RAM (2026-11-30, 7500PSC, stable)

A viewer on an LG BX reported that this build plays most Stremio/debrid remuxes but stutters on a
few well-known high-bitrate files, and separately asked for a "Bottom" subtitle position. The
subtitle request was set aside by the owner: it applies to text `.srt` captions only, and no
subtitle code was changed. This section records the buffer investigation. **No code, manifest,
constant, package or deploy was changed by it; no gate was run.** All device evidence below is
read-only (`tools/tv-session.sh --flavor stable log` and `/proc` reads over `tools/tv-ssh`), while
the owner was playing; no device command drove or rebooted the set and no TV lock was taken.

### Why the question was worth checking

For a debrid HTTP(S) link the byte-capped hand-off queue is `AQ_VIDEO_BYTES` = 10 MiB and
`AQ_AUDIO_BYTES` = 1 MiB (`rust-modules/playback-contract/src/feed.rs`), paired with Starfish's
`srcBufferLevelVideo.maximum` = 8 MiB in the Load payload (`rust-modules/play-feed/src/lib.rs`)
and a 1.6 s feed-ahead throttle (`MAX_FEED_AHEAD_NS`). The 32 MiB torrent window and 1 MiB
prebuffer are on the P2P path only and do not carry a debrid link. At 90 Mbit/s, 10 MiB holds
about 0.9 s of video, so the reserve is roughly 2.5 s including the feed lead; a dip longer than
that drains it and the progressive rebuffer hold fires. The original 8 MiB was copied from
`srcBufferLevelVideo`, and the 8→10 MiB bump was an ABR plant decision, not a sizing for network
dips (`docs/measurements/p0-plant-sizing.md`): the full ladder was unclimbable at 8 MiB, and
10 MiB was the smallest queue that cleared the guard over a 167 ms noise floor.

### The other fork's change, examined but not adopted

`RichiL10/plx-native` branch `feature/v0.9-route` carries two relevant commits:

- `f828cea3` "96 MiB video / 8 MiB audio AU queues for high-bitrate direct play" (a port of
  `b56c9d45`, itself `8978f73c` on the older fork line): queue caps 10→96 MiB and 1→8 MiB,
  `pkg/appinfo.json requiredMemory` 160→280 MB, with the ABR plant constants, lane-ceiling and
  pre-audio-headroom tests re-derived. Its evidence is one measurement: 2026-09-22, LG B4 /
  webOS 10.3.1, an 89.6 Mbit/s Dolby Vision remux over 5 GHz Wi-Fi with constant rebuffering.
- `a8e59e98` "a full native video sink counts as a primed decoder": Starfish's 8 MiB holds only
  0.5–0.75 s at 90–130 Mbit/s, below `PRIME_NS` (700 ms); with the clock held a Resume could
  wait forever for accepted video. The fix releases Play when the video lane is parked on
  `BufferFull` with something accepted, keeping the audio floor.

Upstream `main` still ships 10 MiB / 1 MiB at 160 MB and has not merged these commits. Neither
was ported here. The second fix is relevant to this tree too (`try_prime` at
`rust-modules/play-feed/src/native_executor.rs:1454-1465` still demands accepted video with no
sink-full escape), but porting it would let Play go while Starfish holds less than the old fork's
three-second accepted floor; that is an owner decision, not an unmarked change.

### Stable-install playback evidence, film A

The log's own identity is `install: id=com.nuvionative.app … features=release`; boot `devcaps`
reports `firmware="ponytail-papikonda" build="10.3.1-3001"`, matching the compatibility row.

- `playing item: rk=10002`; probe `hevc 3840x2160 23.976 dovi=P8 level=6 bl_compat=1 rpu=1
  el=0 bl=1`, `dur_ns=10606944000000` (10 606.944 s ≈ 2 h 57 m). The owner described the file as
  90 GB, which is ~68 Mbit/s average at that duration; an earlier ~110 Mbit/s estimate used the
  owner's "2 hr" shorthand and is wrong.
- `decision: … -> DIRECT PLAY`; `load: v=H265 a="AC3 PLUS" fps=23.976 dv=present:1 P8/1 el:0
  atmos:0 max=3840x2160@60`; `primed: v=2502ms a=4001ms runway=0ms rate=0ms/s profile=Resume
  -> Play`. The zero rate reading is the sampler going blind with the queue full, not a starved
  source.
- `webos-caps: key=tv.config.supportDolbyHDRContents answer=unsupported` and the pipeline's
  `hdrType:"HDR10"`: the single-layer P8 plays as HDR10 because this set does not declare Dolby
  Vision support.
- `feed v#… qbytes=` stayed at ~10.5–11.1 MB across 27 sampled lines; two sampled `reply=B`
  lines are Starfish backpressure, not a network shortfall. Over the whole log: **zero**
  `progressive rebuffer` holds, **zero** `sink: dropped` lines, zero heartbeat lines with
  `dropped>0`, `play=1000pm` (1x), position advancing one second per wall second and
  `sink: displayed=4–5` per 200 ms (~23.976 fps). The feed log samples every 100th AU, so these
  are sample counts, not a frame-by-frame census.

At 3962 s the owner picked audio track 3: `switch_audio_native: audio_idx=3`, then `pcm: dts
decoded in-app -> 48000Hz 16-bit 2ch` and `ff: dts -> PCM decoding on (core only)`; reload
`load: v=H265 a="PCM" …`, `pcm: audio sink pts +0ms (stack other, not measured on this chip)`.
The sink reported `PCMMC` and `audio/x-raw … 48.000000 2 … raw`. Why: `devcaps: gstcool
dropped=["dts"]` removes the TV's native DTS path while `app lossy decode Measured: enabled
[dts]` permits the in-app stereo core decode. The reload cost `teardown spans: reload
total=451.2 … sf_unload=352.8` ms; after it, still zero holds and zero dropped frames. Audio AUs
were 2048 B with a few KB queued, so this path is not a buffer consumer.

### Stable-install playback evidence, film B

- `playing item: rk=10163 audio=5 subs=44`; probe `hevc 3840x2160 23.976 dovi=P7 level=6
  bl_compat=6 rpu=1 el=1 bl=1`, `dur_ns=9654048000000` (9654.048 s ≈ 2 h 41 m).
- First Load `v=H265 a="AC3 PLUS" … dv=present:0 P0/0 el:0`: the DOVI keys are deliberately
  omitted for a P7 with an HDR10 base layer, and the sink again reports `hdrType:"HDR10"`.
- `pcm: truehd decoded in-app -> 48000Hz 16-bit 2ch`, `ff: truehd -> PCM decoding on`, reload
  `load: v=H265 a="PCM" … dv=present:0`; `primed: v=2585ms a=3494ms runway=0ms rate=1751ms/s
  profile=Seek -> Play`. The earlier film logged `ff: PCM resampler 48000->48000Hz: 5223424
  frames, 0 clipped, peak 0.2609`.
- Audio AUs were 1920 B with a few KB queued; video `qbytes=` again near 10 MiB; zero
  `progressive rebuffer` holds and zero dropped-frame lines so far in this film.

### What the diagnostic panel's "Buffer" row shows here

The panel's Buffer row is `playable_buffer_ms` from `rust-modules/play-feed/src/readout.rs`:
`min(video_tail, audio_tail) - playpos`, with `display_base_ns` added for offset streams. It is not
a count of bytes and it is not independent of the queue caps. The model's reachable ceiling for
that value is `rust-modules/media/src/abr/plant.rs:356-359`:

```text
B_max = min(1.6 s + video_queue_bits / R_v , 3.6 s + audio_queue_bits / R_a)
```

At the shipped 10 MiB / 1 MiB caps and the 1.6 s / 3.6 s leads, the video term binds:

| Video elementary rate | Video-bound ceiling |
|---:|---:|
| 24 Mbit/s | ~5.1 s |
| 40 Mbit/s | ~3.7 s |
| 68 Mbit/s (film A's average) | ~2.8 s |
| 90 Mbit/s | ~2.5 s |

The audio term is far above those numbers (EAC3 at ~448 kbps ≈ 22 s; 48 kHz 16-bit stereo PCM at
1.536 Mbit/s ≈ 9 s), so it never sets the value. The owner read a **steady 2–4 s** on this panel
during the heavy films and reported no Wi-Fi dips. That reading is the cap sitting at its own
ceiling, not a large spare cushion beyond it: at 68 Mbit/s the 10 MiB queue can hold about 1.2 s
of video and the 1.6 s feed lead adds the rest. A steady 8–10 s would imply a materially larger
queue than this build has.

The evidence that 10/1 is not the cause on this set is therefore the combination — queue parked
at its cap, panel value steady at the ceiling, zero `progressive rebuffer` holds, zero dropped
frames, position advancing at 1x and no link dip — not the 2–4 s figure on its own. Nothing here
transfers to the BX, whose panel, bitrate, dip history and decoder logs were not collected.

### RAM while film B was playing

| Snapshot | Value |
|---|---|
| System `MemTotal` | 1 252 016 kB (~1.22 GiB) |
| `MemFree` / `MemAvailable` | ~30 MB / **86–132 MB** across three samples |
| `Cached` / `SwapFree` | ~110–133 MB / ~493 MB |
| App PID 5375 `VmRSS` | **105 016 kB** (`RssAnon` 92 264 kB, `RssFile` 12 716 kB) |
| App `VmSwap` / `VmSize` / threads | **66 984 kB** / 792 256 kB / 64 |
| `smaps_rollup` | Rss 107 540 kB, Pss 103 737 kB |

These are snapshots during playback, not a peak measurement, and the engine may not have been
active (`sbengine: engine stopped (player left)` appears in the same window), so they describe
this debrid path rather than a torrent-plus-debrid worst case. Even so, at the current 10 MiB
cap the app is already ~100 MB resident with ~67 MB swapped out and under ~130 MB available.
Adding the other fork's +86 MiB video and +7 MiB audio would roughly double the resident
footprint on this set. That is the concrete reason not to copy 96/8 here; the B4 evidence is from
the same firmware generation as this set, not from the BX.

### What this establishes and what it does not

It establishes that on the 7500PSC a steady debrid link keeps the 10 MiB queue parked at its cap
with no holds and no dropped frames on two heavy 4K remuxes, including one with the in-app DTS
and TrueHD stereo PCM reloads. The cap is a cushion for dips, not a throughput ceiling; the
owner's rare buffering on Wi-Fi drops is exactly that cushion being spent. It does **not**
establish anything about the BX: that set is webOS 5 on older silicon and no log from it was
collected. Before changing any constant, the comparison needed is that set's `primed:`,
`progressive rebuffer … qv=…B / resume … reason=…`, `sink: displayed=/dropped=`, `type=18` and
devcaps lines for one of the failing files, plus its Diagnostics Rate/Headroom row, to separate a
link dip from a decoder limit. The cheap sink-full prime fix remains the candidate to evaluate
first, subject to the owner's ruling above.

### BX follow-up (same day)

The reporter then said that after restarting the TV the heavy remuxes no longer buffer, guessing
that the restart "cleared the ram". Taken at face value that rules out the two deterministic
theories still open: a reboot does not change the compiled 10 MiB / 1 MiB caps, so a steady-state
throughput ceiling cannot be the cause, and it does not add decoder capability, so a hard codec
limit is unlikely either. What a restart does clear is accumulated device state — OS cache and
memory pressure, a degraded Wi-Fi driver, or a set that cooled down while off. Given the RAM
snapshot above, memory pressure is the most plausible of those, but the report carries no log,
panel reading, bitrate or devcaps line, so the specific mechanism remains unmeasured. No constant
change is justified; the BX item drops to transient device state, to be revisited only if it
returns.

## Single redb store, no DB8 helper (2026-11-22)

The fork now keeps every durable record in one `nuvio.redb` under `<data>/shim/`: canonical session
and Settings preferences, addon config, install-wide preferences, Nuvio account audio/subtitle
picks, watch state, key table, Nuvio backend session and local settings. Upstream's storage backend
runs in process against that file (`plx_os::storage::redb_backend`), with DB8-shaped objects and
Keymanager3 AES-256-GCM envelopes as two more tables. The `plxstorage` helper is no longer built,
packaged, activated or verified; the ipk declares no service.

Evidence on this tree:

- ARM cross-build `make pkg/plxnative`: pass; `make check-nodef`: pass.
- `check-deps` and `check-module-layers`: green (24 layers, new `nuvio_store` layer).
- Host tests: app 1486/1486, screens 2325/2325, os 424/424 (three new redb/keymanager tests),
  pmsshim 18/18; rewritten no-service package tests 4/4.
- Simulator rebuilt and booted twice from a fresh runtime: `state/nuvio/shim/nuvio.redb` created,
  no errors.
- Debug build deployed to `com.nuvionative.app.debug` on the set with the owner's HDMI override;
  `verify-deploy` matched 47 files. **Not launched or driven after that deploy** — later debug
  and stable builds were launched and driven; the 2026-11-25 confirmation is in the device
  verification section above.

Three known limits, not claimed as verified:

- DB8 records are not migrated (no helper can read them); legacy on-disk files are migrated once.
- Reboot durability depends on which `nuvio_data_dir()` candidate the set grants; the last fallback
  is `/tmp`.
- `plx_plex` had three pre-existing `transcoder.rs` failures at that time (the fork had added
  `opus` to the codec list without updating those expectations). The later `make check` alignment
  pass fixed the expectations: `plx_plex` was 826/0 at `eef501647`, and a later gate recorded
  839/0. The hash names that tree, not today's.

At that time the owner still needed to check relaunch persistence of a Settings pick, and that
addons, My List and watch state load after the switch. Later (2026-11-25) the owner confirmed
all four on the 7500PSC; see the device verification section above.

## Limitations

<!-- Fork Nuvio: DTS/TrueHD conversion was listed here as follow-up work; it is now
     implemented for Auto (in-app stereo PCM) and must be re-checked on every merge. -->
Watch state/key table and account backend session persistence across TV reboot and the P7 HDR10
fallback were confirmed on the 7500PSC on 2026-11-25 (see the device verification section above).
The configured torrent service from this snapshot has been replaced by the in-process C engine with
a Settings P2P switch (default ON). RT scores require metadata supplied by an addon; MDBList was not
configured or tested here.


## BetterPosters and My List follow-up (historical snapshot)

The public BetterPosters configure page generates the IMDb poster URL pattern and
advertises uppercase `RT` as its Rotten Tomatoes source. A live Matrix poster fetch
returned HTTP 200 WebP with a visible 83% score. Its addon metadata did not include
an independent Rotten Tomatoes number. The user chose poster ratings for now.

The deployed Nuvio OpenAPI schema confirmed the profile-scoped library item/delta
RPCs. A temporary single-title add/remove on profile 1 was followed by fresh pulls:
the added title appeared, the existing saved title remained, and removal restored
the original key set. No original-app state was written.

Host coverage includes provider fallback, identity validation, single-item RPC
payloads, failed sync presentation, login routing and translated action-row fit.
Fresh synthetic recordings (shorter settled key cadence on a 120 Hz host) pass
all six Targets/Resolve replays with zero differences. The default recording
cadence exceeded the parser's decoded-memory budget; the budget was retained.
The debug package was installed with its payload hash checked. Native detail Add
changed to Remove only after the backend confirmed the saved title; Remove restored
the original library. The button layout was inspected on the TV. The broad `make
check` follow-up was stopped at the user's request to prioritize delivery; the
focused screen/shim/addon suites, six replays and shipping compile had passed.
Continue Watching now refreshes stored artwork through the same poster policy.
The first TV poster check exposed `WebP is not supported` decode failures:
BetterPosters serves WebP even for `.jpg` paths. Both image dependency declarations
now enable the pure Rust WebP decoder, retaining the existing allocation limits.
The shipping compile passed after enabling it. On the refreshed debug TV build,
Continue Watching displayed BetterPosters artwork with RT percentages and Home's
My List shelf displayed the existing saved title; the decode failures stopped.

The final stable package was built from `6e9c2acc` with `FLAVOR=stable RELEASE=1`.
Its package/ELF assertions passed, installation payload hash matched, launch logged
`features=release`, four addons restored from DB8, and Home loaded 41 shelves.
The stable library endpoint reported the original one saved title. No fresh physical
playback/subtitle check was run on that artwork/list follow-up at the time; the earlier stable
viewer confirmation and login observations above remained the playback evidence until the
owner's 7500PSC confirmation on 2026-11-25 (see the device verification section above).

## Home scroll smoothness — recovered old-fork poster path (2026-11-27, local only)

The old fork's `204ad687f` (in the `3c4bfd60..41cf768f` push) fixed three measured render-thread
costs, two of which were missing from this tree: the per-slot identity hash and moving the decoded
pixel copy off the render thread onto the worker. Both are now ported into
`rust-modules/src/app/adapters/poster.rs` with a hash regression test. The oversized-art cap from
that commit was already present, and the 750 ms focus dwell from the companion `41cf768f` was
present as `WARM_DWELL_MS` (since removed with the focus warm; see `MERGE-AUDIT.md`); the
companion's off-band shelf cull was restored separately in
`1dbb472aa` and is in `ui/src/cards/shelf.rs`.

Simulator, uncapped mode (the only mode where late frames are rare enough to resolve), same
15-down/15-up walk with the 41-catalog addon: `frame_gt16` totals **61 baseline vs 4 on two fixed
runs**, median 1.5 -> 0, FRAMEDROP 7 -> 4. Host coverage: 1537 application tests, `check-nodef`
and an ARM release build pass.

On the debug TV (ARM release, benchmark addon, panel on, 15 down @0.5 s / pause / 15 up @0.5 s)
the ported fix graded **2/2 PASS**
(`/tmp/nuvio-tv-gate-dow45l6n/gate-home-nav-deep.json`: cold 12 frames over 22 ms, max 35.6 ms;
warm 11, max 32.3 ms, against the calibrated 15/40 contract). The first gate after the port graded
1/2 on one 47.8 ms cold spike with a second run at 38.7 ms, so the max is variable by ~10 ms on
this set; the repeat above is the clean result. The earlier stricter 5/33 contract does not pass
— it was calibrated as unattainable on this set. The owner reports a later run that did not pass
the graded gate, with a small hitch most viewers would not notice; no JSON for that run was
attached. Frame pacing is TV- and firmware-specific, so the same build grades differently across
sets: the 2/2 PASS above is the last recorded artifact for the set it ran on, not a claim that
every run or every TV passes.

### 2026-11-28: the gate's blanked panel is a 48 Hz measurement, not a jank regression

Two clean ARM release/debug builds (HEAD, then HEAD + the contained poster/backdrop wins below)
were graded with `nuvio-tv.py gate --scene home-nav-deep --runs 2`. Both runs of both builds
reported `loop=`/`fps=` medians of **48**, with 114–117 frames over 22 ms on the cold walk and
87–96 on the warm walk — versus **60/60** and 12/11 drops in the panel-on gate above. The bench
blanks the panel by default; this set composites at 48 Hz while blanked, so nearly every frame
trips a 22 ms threshold. Those FAILs are a measurement artifact and say nothing about browsing
smoothness. Per-frame medians on late frames did move as designed (`draw` 9.0 → 6.9 ms, `src`
3.0 → 2.6, `disc` 1.1 → 0.7) while `swap` rose 11.2 → 13.5 ms and `total` stayed ~23 ms: saving
CPU work only parks longer at the fixed compositor fence. No panel-on A/B was run, so the contained
wins are **not** claimed to improve the smoothness grade, and these numbers must not be compared
with the panel-on 15/40 evidence.
