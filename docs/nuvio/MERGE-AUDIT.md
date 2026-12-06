# Nuvio Native upstream merge audit — current merge

A fresh `MERGE-AUDIT.md` is written for every upstream merge. The previous audit is appended to
`MERGE-AUDIT-HISTORY.md` under a heading naming its exact commit range and kept there for
reference only. This file records the current merge and the fork work layered on it until the next
audit rotation.

**Audit range:** `efc05f025` (previous upstream merge point, 2026-11-26) → `00b0e631d`
(upstream head, 2026-12-04): 79 upstream commits, 654 files changed, 41 conflicting files.
Worktree branch `merge/upstream-2026-12-04`, merge commit `4bd5c3392`. Product-branch landing
commit: not yet recorded — the work has not been pushed or squashed into `main`.

## Resolution policy applied

Both sides were kept wherever they coexist. The fork wins only where the two are semantically
incompatible: app identity and brand, the in-process PMS shim, Nuvio account/watch-state, and the
fork's Streams picker. Upstream's Plex-account, Live-TV, Tizen, Watch Party, media-delete and
theme-music features remain in the code but are not offered on Nuvio content. Every edit to an
upstream-owned file carries a `Fork Nuvio:` why-comment; `python3 tools/fork-file-owner.py --audit`
reports no misplaced markers.

## Semantic resolutions

- **Player More menu**: upstream's `plx_ui::menu` refactor was adopted in full
  (`MoreMenuState { core, menu }`, `step(Event)`, `menu()`, `a11y`, `action_at`, `a11y_elems`).
  The fork's Nuvio Streams feature was ported onto it in `more_menu.rs` and its fork-owned child
  `more_menu/nuvio_streams.rs`: `MoreRow::OpenStreams/OpenAddon`, `Action::NuvioStream` /
  `NuvioRetryStreams`, `MorePage::Streams/Addon`, `nuvio_rev` refresh through `Event::Refresh`,
  and all request/retry/land public seams kept source-compatible.
- **Poster scheduler**: upstream's `f4cae332d` worker-side owned `Decoded` + derived art was
  ported onto the fork's scheduler. `Pslot::px` (raw pointer) is now `decoded: Option<Decoded>`;
  `owned_px`/`take_owned_px`/`free_pixels` and all C-allocator handoffs are removed; the worker
  decodes with `img_decode_owned`, applies the fork's oversized-art cap, and runs
  `art_fit::attach_derived` before `drain_decoded`. `tex::Source`'s `derive` argument is now
  honoured, with upstream's slot-identity match. **Kept from the fork**: `PT_CAP = 96` (not
  upstream's 64), `POSTER_WORKERS = 4`, the token-excluded FNV art hash (`art`/`same_art_h`),
  the `cap_dims`/`downscale` cap, and cache/grant identity.
- **Player overlay / tracks**: upstream's `overlay.rs` and shared track-row API are taken as-is;
  the fork's `detail`, `home`, `library` and `settings` screens keep their Nuvio seams.
- **Up Next**: upstream's synthesized tail is now `TAIL_WINDOW_MS = 10_000`, matching the fork's
  `COUNTDOWN_MS = 10_000`. The fork's real credits-chapter and SkipDB layers remain the preferred
  answers, with this aligned tail as the last fallback.
- **Playback**: upstream's relative clock-debt settle window (deep seek no false Buffering), the
  Opus parser enable in `ci/build-ffmpeg.sh` (fork's parser list lacked `opus`), and the DV C1
  capability simplification were taken. The fork's parked-preview demux, P7 base-layer fallback,
  shim-first `/decision` route and Auto in-app DTS/TrueHD/Opus conversion survived.
- **Shape pins re-pinned for the combined tree**: `SCREEN_SHAPES_PIN = 0x428a_1620_ac5d_1b05`,
  `ARMS = 56`, and the V13 producer census `state_fp() = 0x605b_01eb_05f6_7ff0`. Fork root keys
  moved clear of upstream's: Settings `Addons`/`NuvioProfiles` are now 20/21 and their `ScreenId`s
  124/125 (upstream took 13 and 122).
- **Toolchain**: the upstream pin bump was taken and installed locally. Both fork proof
  certificates were regenerated for the new workspace/lockfile and their SHA pins updated in
  `ci/fork_proofs/pins.py`.

## Mechanical resolutions

- `Makefile`, CI ledgers and budgets: fork's crate superset and measured budgets kept, upstream's
  new steps/constants added. `ci/build-budgets.json` keeps the fork's 22,000,000-byte limit and
  105-package counts; upstream's lower numbers were not applied.
- `ci/check-deps.sh`: `menudoors` is zero-allowlist. The fork's two-level Streams picker
  (`alt_sources`) was migrated off hand-built `PageStack` + `PanelMotion` + `set_title` onto shared
  `plx_ui::menu::Menu` (`P = usize`, one pushed page naming the addon's lead ranked index,
  `Class::Picker`, `Host::Sheet`, `Menu::on_screen` + `menu_screen_methods!`); the one-screen
  exception is removed; zero hits, no allowlist. Nuvio two-level picker, pure Sans-IO and replay
  canon (`LogicalState::write`, `SHAPE`) are unchanged.
- `ci/list-caps.ini`: fork ledgers kept; upstream's theme-PCM constants added; the fork's
  `MAX_LIBRARY_PILLS` cap got a `work` classification.
- `ci/fork_proofs/`: upstream's proof files and scripts stay byte-identical; the fork's reviewed
  certificates are regenerated in place, so an upstream merge cannot conflict on them.
- `THIRD-PARTY-NOTICES.md`: fork opening, `com.nuvionative.app`, FFmpeg 9.1 row with
  `libswresample-plx.so.7`, §2.9 `libsbengine.so` and added licenses preserved; upstream's
  toolchain §2.4 regeneration and Tizen/`libesplusplayer` text merged in.
- Replay fixtures keep the fork's vocabulary (`addons`, `nuvio-profiles`, `livetv`) plus
  upstream's new names. No hash was invented.

## Non-commentable fork edits (recorded here, no inline marker possible)

- `pkg/resources/sq/appinfo.json` — upstream's new Albanian store listing said `PlxNative` and
  "unofficial Plex client"; replaced with `Nuvio Native` and an addon-client description. The
  `ci/check-package.py` no-Plex gate would otherwise fail the package.
- `nuvio-locales/brand.json` (fork-owned JSON) — all 37 fork-added strings gained an `sq` value
  (English fallback convention); `settings.language.restart_hint` gained a short `sq` override
  so the Albanian narrative column fits. Without these the catalog build fails with
  "no value for sq".
- `locales/sq/library_header.json` — removed upstream's stale `library_header.collections` key;
  this fork ships Catalogs, not Collections (the same fix as `hr` in the previous merge).
- `rust-modules/appkit/src/player_hud/failure_readout.golden` — branded the runtime copy
  (`Nuvio Native`, this repository's issue URL) so the golden matches the catalog transform.
- `docs/nuvio/MERGE-AUDIT.md` / `docs/nuvio/MERGE-AUDIT-HISTORY.md` — previous audit rotated under
  its exact range heading; this file is the current one.
- Test-only parity relaxations on the fork's picker and header preview are marked in place with
  `Fork Nuvio:` comments in `alt_sources_tests.rs`, `widgets_glass_budget_tests.rs` and
  `library/header_tests.rs`.
- `locales/<tag>/settings.json` (all 14 shipped tags) — one added key each,
  `settings.playback.subtitle_position.auto`, naming the fork's Auto subtitle-position rung;
  each language reuses its own `settings.resolution.auto` word. JSON carries no comment syntax,
  so there is no inline marker; on an upstream merge re-apply the key beside `...position.high`
  if upstream's catalog rewrite drops it. The Rust surface of the same change (enum rung,
  geometry, band/model plumbing, captures) is marked `Fork Nuvio:` in place in `session.rs`,
  `text_style.rs`, `player_hud/{mod,model,motion,caption_rise}.rs`, `track_menu.rs`,
  `screens/src/player/{mod,ass_subtitles}.rs`, `app/run.rs` and the `lint_band` fixture lift.

## Gate results on the merged tree

- `make check`: **155 steps — all ok** (797 s cpu, 365 s wall; cargo suites all green).
- `make check-nodef`: clean; shipping feature set compiles.
- ARM cross-build `make -j4`: links successfully; `pkg/plxnative` is a 32-bit ARM ELF.
- `python3 tools/fork-file-owner.py --audit`: no misplaced markers.
- Fork proof suites: generated 26/26, dependency 68/68, `test_ci_split` 16/16,
  `test_step_scope` 4/4.

Gates ran after the post-merge fixes; they are evidence for this tree, not for a later commit.

## Fork feature work on this branch

- **`menudoors`**: `alt_sources` uses shared `plx_ui::menu::Menu`, including the two-level Streams picker; `ci/check-deps.sh` has no screen exception. The `alt_sources` → `Menu` migration removed hand-built `PageStack` + `PanelMotion` + `set_title`.

- **`addedAt` first-seen**: `plx_nuvio_store::added_at` adds a durable `added_at` table in
  `nuvio.redb`; `shim_pms::preview_row` emits local first-seen Unix seconds and `CatalogSort`
  accepts `addedAt`. Viewer-facing Date Added is hidden on Nuvio addon content because addons
  provide no real added-at date; `updatedAt` remains `0`. The table is included in privacy erase.
- **Unmatched shim routes**: `_ => Response::not_found()` instead of `ok_empty()`; known
  intentionally-empty routes remain explicit.
- **Checked sign-out**: `Account::sign_out` returns `Result`, clears memory + TV PINs +
  preferences + canonical `nuvio.redb` session, and is exposed as `POST /nuvio/sign-out`. Separate
  application-level `plx_plex::plex::session::clear_for_erase` is unchanged.
- **Shim shutdown**: `shim_http::serve_handle` / `Server::shutdown` and `Handle::shutdown` stop
  accepting connections, drain in-flight HTTP requests, and join the listener. Inner workers remain
  detached; no claim of full worker draining.
- **`proxyHeaders`**: normal parts remain redirects; when a stream declares
  `behaviorHints.proxyHeaders`, `shim_pms::part_req` streams via shared `plx_net::range_io::CurlSource`,
  applies `request` headers to original origin only, forwards `Range`, emits `Content-Range` /
  `Accept-Ranges`, adds `response` headers, filters transport headers, and keeps `shim_http::Response`
  streaming. `plx_net::range_io` gained `open_with_headers` + `content_range`. No transcoder.
- **Shim shutdown scope**: inner shim workers remain detached; shutdown drains HTTP only.

## Still open before this work is called shipped

- **Replay fixtures**: shape pins changed, so recorded scenarios need `tools/plxnative-rec rerecord`
  on a **macOS simulator** before `make check-replay` is trusted. The Linux host cannot do that
  step. Do not claim replay coverage until it is done.
- **Device verification**: frame rate, LG text rasterization, the video plane and native playback
  are unverified on the television. The upstream perf commits were measured on the same m16p3
  webOS 4.5 / Mali-T820 board, but a host pass is not a device result; use the owner-run
  `nuvio-tv-loop` with an `ARM_PROFILE=release` build for any smoothness claim.
- **PR body**: the toolchain/lockfile change requires a before/after `make build-bench` table
  when a PR is opened (the tool takes all `make check` slots, so it waits for running checks).
- No push, PR, squash or deploy has been made; the work is on the worktree branch only.
