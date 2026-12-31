# Nuvio Native upstream merge audit — current merge

A fresh `MERGE-AUDIT.md` is written for every upstream merge. The previous audit is appended to
`MERGE-AUDIT-HISTORY.md` under a heading naming its exact commit range and kept there for
reference only. This file records the current merge and the fork work layered on it until the next
audit rotation.

**Audit range:** `afb4b4750` (upstream release `v0.11.0`, 2026-12-21) → `v0.11.1` tag
`1e4be9a9b` (upstream release `v0.11.1`, 2026-12-31): 14 release-line commits, 80 files changed,
5,206 insertions and 582 deletions. Branch `merge/upstream-v0.11.1` cut from `nuvio-native`
(`284ec8dc9`) in the main checkout at the owner's direction (no worktree). The merged upstream
head is the release tag, not `upstream/main`; the equivalent `main` PRs for several v0.11.1 fixes
were already cherry-picked into the fork before and after the v0.11.0 merge (see the cherry-pick
tables in `MERGE-AUDIT-HISTORY.md`), so the merge's net-new content is smaller than the raw tag
diff. The release-line backport SHAs differ from the `main` originals the fork picked, so git
performs a content merge against base `afb4b4750`, not a patch-id match.

Archive note: the history entry headed `00b0e631d..afb4b4750 … merge commit 60efc962d` contains
the older `00b0e631d..1fb66a948` audit and its living cherry-pick table; the actual v0.11.0 audit
(range `1fb66a948..afb4b4750`, landing merge `3973da84c`) was appended verbatim to
`MERGE-AUDIT-HISTORY.md` under its own heading during this merge's rotation.

## Resolution policy applied

Both sides were taken where they can coexist. The fork wins on branding, app identity, the
in-process PMS shim, Nuvio account/watch-state, the Nuvio Streams picker and the fork's own
playback/network machinery (chunked curl source, seedpipe/torrent engine, subtitle standing).
Upstream's Plex-only surfaces (Live TV, transcode-refusal UX, Plex catalog search lane, store
vendor identity) keep their code but are not offered on Nuvio content. Every edit to an
upstream-owned file carries a `Fork Nuvio:` why-comment; fork-only files use plain comments.

## Conflicts and regressions resolved

Eleven files conflicted; every resolution keeps both the v0.11.1 change and the fork behavior.

- `pkg/appinfo.json`, `ipkroot/ctl/control`, `rust-modules/Cargo.toml`, `rust-modules/Cargo.lock`:
  version/identity only. Kept the fork's `com.nuvionative.app` id and `0.1.9` version; upstream's
  `0.11.1`/`com.beb.plxnative` values were not taken. The merged Cargo manifest/lock are byte-identical
  to the pre-merge fork files (v0.11.1 changed only the workspace version), so no proof re-seal was
  needed (`test_readonly_generated.py` 26 OK, `test_readonly_dependencies.py` 68 OK).
- `ci/test_storage_service_package.py`: kept the fork's intentionally empty file (the DB8 storage
  helper/package test was neutralized when the fork moved to the single redb store; the Makefile
  target still runs the empty file). Upstream's storage-service changes do not ship in the fork.
- `docs/image-cache.md`: merged the fork's 96-slot / 24 MiB backlog tuning with upstream's
  nice/fadvise/motion-pause/low-RAM-tier prose; the paragraph now describes the tiered gate the
  merged code actually has.
- `rust-modules/src/app/input.rs`: one struct literal — kept the fork's `miss_label: "deeplink"`
  field and added upstream's `view: None` (#1899 cancelled-show Play).
- `rust-modules/media/src/route/plan.rs` and `decision.rs` (the fork's most-adapted subtitle path,
  9 + 5 hunks): adopted upstream's #1908 explicit-Off model (`subtitle_override_explicit_off`,
  `plan.sub_explicit_off`/`cur_sub_explicit_off`, `start_explicit_subtitle_off`,
  `encode_start_subtitle_selection`, `put_subtitle_of`/`session_put_subtitle`, `Option<i64>` PUTs)
  while preserving the fork's Forced-only/external-stream behavior:
  - the `preserve_external`/`put_audio_selection` audio-only PUTs (W5) remain ahead of the
    explicit-Off encoding at both the remux-probe and transcode-start PUT sites;
  - `hides_selection` (`automatic_forced || preserve_external`) still forces subtitle id 0 for the
    remux probe;
  - the fork's richer enhancement-refusal subtitle expression (adds the `automatic_forced` arm)
    was kept;
  - the removed upstream `client_subtitles` bool/parameter was NOT restored: under the merged
    transcoder, `subtitle_stream_id == 0` already emits `subtitles=none`, which is the same wire
    suppression the fork bool produced; the fork's `suppress_server_subtitles` local was therefore
    deleted as redundant;
  - `queue_session_selection` now combines both: W5 external-derived landings PUT audio alone,
    otherwise it uses `session_put_subtitle(ps)`;
  - the long subtitle-wire doc was merged to the #1908 wording plus the fork's Forced-only note.
  Two post-resolution compile fixes: `put_selection`'s wrapper passes the already-`Option` sub
  through (no double `Some`), and a third `transcode_spec_carrying_burn` call lost its stale `true`.
- `rust-modules/play-feed/src/ff.rs` (2 hunks): kept the fork's Opus continuous-clock stamp and
  the AC-3 encode direct-push/EOF flush, and routed the ordinary PCM batch AU through upstream's
  new `push_progressive_audio_au` (#1896: headroom accounting, `FirstAudioPts`, tail effect). The
  old inline HBR/PCM EOF tail loop was dropped because the auto-merged
  `flush_progressive_audio_eof` call now owns it; the fork's AC-3 `flush_ac3` tail stays after it.
- `rust-modules/src/app/adapters/poster.rs` (4 hunks):
  - kept the fork's measured `worker_count` pool (cores+2, floor 4, cap 12, default 6, sub-1 GiB
    cap 4) and its owner-measured test; upstream's 2/3 `workers_for`/`WORKERS_*` pool was not taken
    (its constants/function removed as unused; the fork shim-fetch workload is network-bound);
  - adopted upstream's low-RAM machinery wholesale: `LOW_RAM_MEM_KIB` (1.5 GiB), `is_low_ram`,
    `DECODE_BACKLOG_LOW_RAM_MAX` (4 MiB), `decode_backlog_for`, the store's `low_ram`/
    `decode_backlog_max` fields, init wiring and the richer boot log;
  - kept the fork's `DECODE_BACKLOG_MAX = 24 MiB` standard tier (upstream's 8 MiB was the base);
  - kept the fork's `yield_to_frame_thread()` and added upstream's `lower_priority(10)`;
  - **tuning watch item:** on a `<1.5 GiB` set the backlog now tightens to upstream's 4 MiB. The
    fork's 24 MiB value was its measured fix for hero-art stop-start waves on its ~1.2 GiB TV
    class; if the TV loop shows those waves return under the low tier, raise
    `DECODE_BACKLOG_LOW_RAM_MAX` from a device measurement. The worker pool is unaffected.

## Non-commentable fork edits

- `rust-modules/Cargo.lock` / `Cargo.toml`: conflict resolved to the pre-merge fork bytes (version
  line only); no dependency added or changed by the tag, so the fork proof pins and
  `ci/fork_proofs/` stay valid.
- `pkg/appinfo.json`, `ipkroot/ctl/control`: fork identity/version JSON and control fields cannot
  carry `Fork Nuvio:` comments; recorded here.
- `docs/image-cache.md`: Markdown cannot carry code markers; the merged tuning paragraph is the
  record.
- `ci/list-caps.ini`: auto-merged (fork classifications plus upstream's new cap rows); the
  `check-list-caps` gate reports all 562 sites classed.
- The merged upstream test files (route decision/plan tests, poster tests, subtitle charset tests)
  were taken by the merge; where the fork's subtitle model diverges, the focused media suite is the
  check that fork assertions still hold. No fork test was removed or weakened by hand.

## v0.11.1 content already present from earlier cherry-picks

The v0.11.1 release line backports these `main` PRs. Presence in the fork before this merge:

- `#1838` zero-length ASS events — picked (`c640c7166`).
- `#1857` Home banner Play/Info — picked (`983faafc3`).
- `#1852` remembered-card focus — picked (`9a03be718`).
- `#1858` held-direction card pacing — picked (`e1392eef6`).
- `#1829` unstated-rate 48 kHz encode floor — picked earlier (see history table).
- `#1794` font fallback/negative cache, `#1796` curl EOF/reopen heal, `#1798` HTTP body caps,
  `#1799` chunk overflow/mutex poison, `#1800` demux panic/HLS OOM, `#1793` zune-jpeg bump,
  `#1792` keyboard focus, `#1806` episode-number formatting, `#1790` video-only Live TV,
  `#1634` automatic forced subtitles — all picked earlier (see history table).

Net-new with this merge: low-RAM perf (`#1907`/`#1951`), DTS devcaps/sourceInfo (`#1871`/`#1889`/
`#1944`), subtitle `subtitleStreamID=0` typing (`#1919`), failed-engine seek recovery (`#1874`),
cancelled-show Play (`#1899`), progress-bar clip (`#1898`), TrueHD FirstAudioPts (`#1896`),
Live TV source raster/4K fallback (`#1893`), H.264 mid-GOP startup (`#1897`), plus release
docs/version/CI commits.

## New upstream tests that needed fork resolution

The merged v0.11.1 test files are upstream's. Two new tests failed on the fork; both were
diagnosed as fork divergences, not bad conflict resolution:

- `plan_audio_enhancement_tests::refused_enhancement_on_server_selected_forced_burn_preserves_burn_subtitle`
  initially failed because the fork's pre-#1908 fallback expression selected `burn_sub_sid` only
  for `automatic_forced || burn_for_audio || memory_burn`. The merged `burn_sub_sid` derivation now
  folds the fork's automatic-forced burn in through `automatic_burn`, plus the upstream
  server-forced `force_burn` arm, so the fallback call was simplified to upstream's
  `if client_draws { 0 } else { burn_sub_sid }` (the fork arms are subsumed). Test then passes.
- `decision_timeline_tests::live_4k_planned_conversion_refusal_lowers_to_1080p_on_feed_refusal_video`
  is marked `#[ignore]` with a `Fork Nuvio:` reason. Its stated premise is the old HLS reader
  accepting only H.264/AAC, which forced a 4K HEVC Plex Live channel onto `FEED_PMS_HLS`. The fork
  deliberately widened `hls_accepts_codecs` to HEVC + AC-3/E-AC-3 for addon live channels (pinned
  by `hls_reader_accepts_h264_or_hevc_with_aac_ac3_eac3` in `playback-contract`), so the fixture now
  direct-plays as `FEED_ORIGINAL` and the conversion-refusal ladder never arms. Plex Live TV is not
  a Nuvio surface; the #1893 raster/1080p production code merged unchanged. The ignore is
  revisit-worthy if the HEVC widening is ever gated to shim content.

## Gate state

- `cargo check --workspace --tests` (host, `target-fast`): green after the two post-resolution
  compile fixes (`put_selection` Option pass-through; stale bool arg on a third
  `transcode_spec_carrying_burn` call).
- Python gates: `check-list-caps` (562 sites classed), `check-module-layers` (green),
  `test_readonly_generated` (26 OK) + `test_readonly_dependencies` (68 OK),
  `test_ci_workflows` (121 OK), empty storage-service test file (fork-neutralized) all pass.
- `plx_media` lib suite (`make test-crate C=plx_media`): **2862 passed, 0 failed, 113 ignored**
  after the two test resolutions above (the first run was 2861 passed / 2 failed).
- Application crate (`make test-crate C=plxnative-modules`): **1918 passed, 0 failed, 4 ignored**.
- `plx_play_feed`: **500 passed, 0 failed**. `plx_os`: **455 passed, 0 failed**.
- `make check-nodef` (shipping `play-uri,play-feed` feature set): **green** (33.7 s check).
- Fork scene gate (`make check-scenes`): **19/19 PASS**. The agent shell has no display, so the
  gate was run with `SDL_VIDEODRIVER=offscreen SDL_AUDIODRIVER=dummy`; the first unconfigured run
  failed every boot at `SDL_Init` (environment, not the merge). The fork's own
  `fork-live-tv-tune` scene passes, distinct from the ignored upstream Plex-Live test.
- ARM cross build (`make`, tvdev profile, compile/link only — no deploy): **green** —
  `pkg/plxnative` linked as a 73.2 MB 32-bit ARM EABI5 ELF; the merged `src/main.c` low-RAM
  `mallopt` block compiles under the project's `-Wall -Wextra -Werror` C flags.
- `python3 tools/fork-file-owner.py --audit`: no misplaced markers.
- Known non-merge failure: `ci/check-package.py` exits 1 only because the gitignored stale
  `pkg/com.nuvionative.app_0.1.8_arm.ipk` artifact is present; tracked `appinfo.json`, `control`
  and `Cargo.toml` all agree at `0.1.9`. A fresh package build is the real check.

## Cherry-picked rows from the previous audit

The seven post-v0.11.0 picks recorded in the rotated audit (`#1857`, `#1852`, `#1858`, `#1838`,
`#1853`, `#1824`, `#1861`) were checked against this tag. The v0.11.1 release line carries
backports of `#1838/#1857/#1852/#1858` (in its UI bundle) and `#1829`; the fork already holds the
`main` originals, so the merge content-merged identical intent and no row needed re-picking.
`#1853/#1824/#1861` are not in the v0.11.1 tag and remain fork-only picks. The new explicit-Off
subtitle work (`#1919`) is tag content, not a prior pick, and was merged as described above.
