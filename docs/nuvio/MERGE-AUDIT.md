# Nuvio Native upstream merge audit — current merge

A fresh `MERGE-AUDIT.md` is written for every upstream merge. The previous audit is appended to
`MERGE-AUDIT-HISTORY.md` under a heading naming its exact commit range and kept there for
reference only. This file records the current merge and the fork work layered on it until the next
audit rotation.

**Audit range:** `00b0e631d` (previous upstream merge point, 2026-12-04) → `1fb66a948`
(upstream head, 2026-12-07): 39 upstream commits, 452 files changed, 303 conflicting files.
Worktree branch `merge/upstream-2026-12-07`, merge commit `efe626363`. Product-branch landing
commit: `0cdbe4697` (the squash), with `9fb67a843` recording upstream as an ancestor.

## Cherry-picked upstream commits (post-merge)

Upstream fixes pulled in individually between merges, recorded per the fork rule in
`docs/nuvio/AGENTS.md`. `upstream/main` has not been merged into this branch: git does not mark
a picked sha as merged, so the next upstream merge replays these changes. Identical changes merge
silently; conflicts are expected only where a pick was adapted or the surrounding fork content
diverged. At that merge, check each row below and replace the note with what actually happened.

| upstream | local | subject | note |
|---|---|---|---|
| `e62d1bd22` | `44ce0b7e9` | gfx: optimize hot Mali-T820 shaders (#1723) | clean pick; every changed file matches upstream's blob |
| `2e30bc15e` | `a1ba40b5e` | Offer no skip marker until the player has reported a position (#1744) | clean 3-way apply, no pick adaptation; local blobs differ from upstream's in the changed files because the fork's surrounding content (and its `Fork Nuvio:` markers) was kept |
| `e2528ac01` | `5b7d54e67` | fix(webos): end LG callback_forceQuit shutdown crash race (#1731) | clean 3-way apply, no pick adaptation, message upstream's verbatim; 10 changed files differ from upstream's blobs for the same reason — the fork already carries `2e30bc15e`, the trailer work and the `torrentengine` rename there |
| `a031fef76` | `f8a73580e` | Player: a Pause the startup takes before the first Play shows a frame (#1729) | 3-way apply with a temporary adaptation: the startup gate still existed at this commit, so the pause tests carried a fork-only `fill_deep_lanes` helper. `c85494e91` deleted it and restored upstream's `fill_both_lanes`; at HEAD no pick-specific adaptation remains, only the fork's pre-existing surrounding divergence (and one extra blank line in `media/src/player/startup_pause_tests.rs`) |
| `9e0b8a09c` | `bd71b79d7` | Playback: keep learned native audio refusals in memory only (#1734) | conflicts in `pump.rs` (kept `clear_learned_audio_refusals`, dropped upstream's `side_reader::set_active_for_test` call — that test API is not in this tree), `session/prefs.rs` (dropped `NativeAudioRefusal` and upstream's `SubtitleFont` import, which comes from the untaken #1650; kept the fork's `AudioConversion`), `session/prefs_tests.rs` (25 Setting rows incl. the fork's `AudioConversion`, 5 list rows); upstream's `media/src/player/AGENTS.md` doc edit applied to the fork's `media/src/player/CLAUDE.md` instead |
| `c53d41bf1` | `this commit` | Tune gradient overlay on Home and Details pages (#1633) | conflicts in `ui/src/hero_logo.rs` (kept the fork's ink-box `fit_ink`/`tex_uv` path, with upstream's `theme::hero::INK_PRIMARY` ink) and `screens/src/home/hero_shade_tests.rs` (kept the fork's pager-drift comment on the renamed test); this tune is followed in this tree by `98fb66173` (#1705) and `e83919b6f` (#1709). The local sha cannot name its own commit; `git log --grep=c53d41bf1` resolves it |
| `98fb66173` | `this commit` | Restore airy hero vignette on Home and Detail and fix backdrop reveal (#1705) | clean 3-way apply over the fork's hero work, no conflicts; supersedes `c53d41bf1`'s tune. The local sha cannot name its own commit; `git log --grep=98fb66173` resolves it |
| `e83919b6f` | `this commit` | Use pure black ink (theme::scrim_black) for Home and Detail hero vignette (#1709) | clean 3-way apply over the fork's hero work, no conflicts. The local sha cannot name its own commit; `git log --grep=e83919b6f` resolves it |

## Seedpipe torrent engine (current tree, uncommitted)

Fork work layered on the merge: the C++ `libsbengine.so` engine is replaced by the vendored
pure-Rust seedpipe behind the existing `plx_stremio::torrentengine` facade (TV profile verbatim,
burst off, update check off, in-memory store; `docs/nuvio/TORRENT-ENGINE.md` is the contract).
Fork-owned surfaces: `vendor/seedpipe/` (new vendored tree — seedpipe's library crates and
its three patched librqbit forks, Apache-2.0; provenance in its `README.vendored.md`),
`rust-modules/stremio/src/torrentengine.rs` (facade rewrite onto seedpipe + tokio),
`rust-modules/stremio/Cargo.toml` (the two seedpipe path deps and tokio), the pmsshim
comment/host-test updates, `tools/nuvio-sim.py` (`--host-engine` arms `nuvioengine` instead
of staging an old `.so`; plain host boots still keep the engine off), and the docs named in
TORRENT-ENGINE.md §8. The facade module was then renamed
`sbengine` → `torrentengine` throughout (module, file, log prefix, boot/run/diagnostics
callers, layer and list-caps keys, scene expectations); `tools/update-seedpipe.sh` now
refreshes the vendored tree from an upstream checkout in one command (TORRENT-ENGINE.md
§9), and the About open-source credit names seedpipe (non-commentable:
`nuvio-locales/brand.json` English body and `tests/nuvio-fork-scenes.json` S3/S11, recorded
here; root `README.md` carries an HTML-comment marker).
Upstream-owned surfaces a merge must re-apply, each carrying a `Fork Nuvio:` marker beside
the edit: `rust-modules/Cargo.toml` — no patch table (the readonly proof rejects source
overrides); seedpipe's librqbit forks are path dependencies inside the vendored
manifests, with `librqbit-core`/`peer-protocol`/`tracker-comms` vendored alongside so
their fork-facing deps steer to the forks, exactly reproducing upstream's patched
resolution; the fork proof certificates in `ci/fork_proofs` were regenerated for the
new lockfile (serde_json 1.0.157) and re-pinned, and the readonly test fixtures now
derive the locked serde_json version from the certificate instead of hardcoding
1.0.154; `ci/list-caps.ini` — the
`DEFAULT_WINDOW_BYTES` section removed with the C++ window and the `files_into` reason
rebased 256 → 4096; `src/app/boot.rs` — the seedpipe log lines inside the existing fork
engine block; `THIRD-PARTY-NOTICES.md` §2.9 — rewritten from libsbengine to the vendored
seedpipe.
Non-commentable fork files carrying the change, recorded here because they cannot hold a
`Fork Nuvio:` marker: `rust-modules/Cargo.lock` — regenerated for the vendored dependencies
(shared crates moved where seedpipe's exact-version workspace requirements forced them, e.g.
serde's floor and url/idna). Done in the same commit: classification of the ~180 new lockfile crates in
`ci/third-party-crates.json` (shipping rows by licence group with copyrights harvested from
registry LICENSE files; `gen-third-party-notices --check --verify-graph` green) and the
`ci/build-budgets.json` raises (stripped binary measured 33,071,316 -> limit 36,000,000;
packages 263 -> 266; duplicates 10 -> 13). Since then (uncommitted on top): `Engine::restore` is wired — seedpipe starts on a
`MetaStore` backed by a new `torrent_engine` table in `nuvio.redb` (`plx_nuvio_store`
`Table::TorrentEngine`, the one upstream-owned surface a merge must re-apply is the
`[stremio]` -> `nuvio_store` layer edge in `ci/module-layers.ini`, marked; `ci/list-caps.ini` gained the seedpipe decoder-bound and
`MAX_STORED_TORRENTS` sections), with
`MemStore` fallback when no app store is installed. Removed in the follow-up cleanup commit: the retired engine's remaining tree
(`vendor/engine-sources`, `ci/build-sbengine.sh`, `ci/build-openssl.sh`,
`ci/cmake-toolchains/webos-arm.cmake`, `tools/host-engine-check.sh`,
`tools/host_engine_seed.cpp`, the OpenSSL pin in `ci/dependencies.json`, dead licence
texts). Still owed: the host loopback-seeder fixture TORRENT-ENGINE.md §8 lists (on-TV
verification is done: the owner ran five titles through this build with no resolve
failures). The TOML `Cargo.toml`
in `vendor/seedpipe/` is vendored upstream text, trimmed only in its workspace member list;
it is not an upstream-owned path of this repo (it does not exist on `upstream/main`), so it
carries no marker — see `vendor/seedpipe/README.vendored.md`.

## PostersPlus posters and CW covers (current tree)

Fork work layered on the merge, all in fork-owned shim code (`pmsshim/src/shim_backend.rs`,
`pmsshim/src/shim_pms.rs`): hub/detail posters are rendered by the public PostersPlus instance
instead of BetterPosters — `AddonBackend::poster` and `Shim::poster_url` build
`postersplus.cc/poster` portrait URLs (IMDb and TMDB forms) with the whole BetterPosters-like
parameter set pinned in `POSTERSPLUS_PORTRAIT_PARAMS` (owner-chosen Clean mode, weighted
score, no sash pill, `Genre ★ score` line), and the shim answers the Discover cover read the Continue
Watching deck's poster worker makes (`GET /library/metadata/{NVIO hex}`) with an `Image[]`
`coverArt` entry holding the PostersPlus landscape URL, so CW cards draw that render directly
instead of the app-side backdrop+clearLogo stamp (the composite stays as the fallback rung).
Non-commentable fork files carrying the provider change, recorded here because they cannot
hold a `Fork Nuvio:` marker: `nuvio-locales/brand.json` (About, privacy and trademarks credit
in every shipped language), `TRADEMARKS.md` (attribution section), and
`tests/nuvio-fork-scenes.json` (the S8 expected About copy and the fork inventory rows). The
one upstream-owned surface a merge must re-apply, carrying a `Fork Nuvio:` marker:
`screens/src/legal.rs` — the privacy test's provider assertion now expects PostersPlus; and
`src/app/adapters/poster/cover.rs` (+ its `cover/tests.rs` pin) — `COVER_KIND`/`COVER_NONE_KIND`
reset to `.1` for the fork's covers: the shim's previous 404 answers persisted `.1` no-cover
markers that would suppress the new `coverArt` for up to `REFRESH_AFTER` (24 h) per title, and
the briefly deployed `.2` entries are wiped with the owner's imgcache clear, so `.1` names a
fresh cache on that install. On an install that never wiped, those markers resurface and delay
the new covers by at most `REFRESH_AFTER` per title before the refresh lane rebakes them — a
bounded delay accepted over a kind bump. (No further bump for the sash-pill removal, for the
same wipe.) (A doubled CW baked box was tried and reverted at the owner's direction, so
the deck bakes at the upstream 420x236 again; the baked identity names the box dims, so
the revert needs no kind bump either.)

## Related dedup-before-cap, Cast 20, trailer kinds (current tree)

Fork work layered on the merge, all in fork-owned shim code (`pmsshim/src/shim_pms.rs`,
`pmsshim/src/shim_store.rs`): the More Like This hub removes the page's own collection
members (and the page itself) from TMDB's recommendations before its up-to-ten cap, on both
the persisted-enrichment and fresh paths, so franchise titles fill the shelf (a movie shelf
page 1 still leaves short tops up from TMDB recommendations pages 2–3 via the fork-only
`TmdbClient::recommendations_page` in `stremio/src/addons_tmdb.rs`, persisted back on the
cached path by `EnrichCache::remember_related_movies`; shows have no top-up, and a failed
collection or page fetch degrades to a shorter shelf); TMDB cast is kept at twenty billed
names on both row builders, with `Enrichment::cast_wide` joining `is_complete` so rows
persisted at the old ten-cap refresh once, and `synthetic_cached_row` declining a narrow
record so synthetic opens converge too; addon-supplied trailer entries are held to
Trailer/Teaser when they name a `type` (`addon_video_wanted`), closing the Clip leak the
TMDB list never had; and, from the device logs that followed, the decipher child's visitor
token is refreshed on a 30 s TTL instead of living for the child's life, with no permanent
no-curl latch in the same child (a long-lived child's mints degraded to prefix-only grants
without answering LOGIN_REQUIRED — trailers failed, teasers played, reboot recovered; token
age is the best-supported cause, but a fresh child also reset the curl latch, so the two were
confounded in that evidence and both are tightened). The one upstream-owned surface a merge must re-apply (recorded here):
`ci/list-caps.ini` — the `related_hub`, `set_roles` and `tmdb_details_row` reach-cap reasons
updated to the dedup-before-cap up-to-ten and the twenty-credit cast.

## Home catalogues (current tree)

Fork work layered on the merge: Settings > Home catalogues shows or hides each addon
catalogue on Home and orders them, per Nuvio profile. The feature itself is fork-owned
(`pmsshim/src/shim_catalog_prefs.rs` and its `Shim` methods in `shim_pms.rs`, the
`catalog_hubs` presentation-order parameter there, `plex/src/plex/nuvio.rs`'s
`AddonControl` catalogue methods, `src/app/nuvio_addons.rs`'s cached view and worker
write, the new `screens/src/settings_home_catalogues.rs` page modelled on Library
order's move mode, and the `settings.home_catalogues.*` strings in the fork-owned
`nuvio-locales/brand.json`). The upstream-owned surface a merge must re-apply, each
edit carrying a `Fork Nuvio:` marker beside it:

- `screens/src/settings.rs`: the `RootId::HomeCatalogues` row (key 22) in `root_form`'s
  Libraries section above Under posters (it stood in the fork Addons section until the
  rearrangement in "Settings root" below), its `sentence_for` arm, the two `RootInputs` fields
  and their gathering in the root rebuild, the `mount_page` arm, and the `mod`
  declaration for the fork page.
- `screens/src/family.rs`: the `SettingsPage::HomeCatalogues` variant, ScreenId 127,
  the canonical-state write and probe arms, and its entry in the own-ScreenId test.
- `screens/src/registry.rs`: the `home-catalogues` route word, the a11y coverage arm,
  the every-arm census (57 → 58) and its list entry.
- `screens/src/settings_v2_tests.rs`: the new row in the root-anatomy expectation and
  the scroll-to-About pin (one more row pitch); `settings_text_fit_tests.rs`,
  `settings_root_navigation_tests.rs` and `settings_under_posters_tests.rs`: the two
  new `RootInputs` fields in their base constructors;
  `settings_nav_structure_tests.rs`: the no-door structural test for the new page.
- `tests/fixtures/replay/ALPHABET.json` (non-commentable JSON, recorded here):
  `home-catalogues` added to the accessibility-id namespace pattern, alphabetically
  after `home`.
- `ci/module-layers.ini`: `shim_catalog_prefs` placed in the shim layer's members
  (with its `Fork Nuvio:` placement note), which the layer gate requires of any new
  shim module.
- `src/dev/scenarios.rs`: the `home-catalogues` boot target in `settings_boot_page`,
  so the sealed sim/TV loops (whose signed-out root never shows the row) can still
  boot straight to the page.

## Settings scenes (current tree)

Fork work layered on the merge: the Settings surfaces that had no host pin now have scenes in
`tests/nuvio-fork-scenes.json` (`fork-settings-home-catalogues`, `fork-settings-addons`). Two of
the four intended surfaces — Playback's Audio Conversion picker and Who's watching? — need a
seated profile and a roster, which the sealed loop does not have, so they are not pinned yet. The
sealed loop reaches the other two through boot targets, because their root rows stand only on a
signed-in root. The upstream-owned surface a merge must re-apply is one file:

- `src/dev/scenarios.rs`: the `addons` and `nuvio-profiles` boot targets in `settings_boot_page`,
  each carrying a `Fork Nuvio:` marker beside it. `nuvio-profiles` is the door an account-seeded
  scene will use; nothing walks through it today.
- `src/app/boot.rs`: the `/tmp/plxnative-nuvioaccount[=<name>]` seed arm — when armed on a sealed
  boot it points the captured session at one synthetic profile whose server is the in-process shim,
  boots as an `Account` authority, and skips the dev bootstrap so the stored-session arm seats it.
  The per-profile Settings surfaces (Playback's picks) are read-only while nobody is seated, so
  without this no host scene can open the Audio Conversion picker. Nothing is persisted and the
  shim's own account stays signed out.
- `src/dev/scenarios.rs` again: `seeded_account_name` and `seed_synthetic_account`, the two helpers
  that arm reads.

## Settings root: library rows hidden, Account first (current tree)

Fork work layered on the merge: the Settings root no longer offers Favorite libraries or
Library order. The shim serves exactly two synthetic sections (Movies, TV Shows) from its
one in-process server, so there is no set of real Plex libraries to choose among or order
(that copy still names the viewer's servers). The pages, the pins and the order record stay
dormant underneath — both sections remain favourite in shim order — and the catalogue choice
that is real in the fork lives in Home catalogues (above) and the Library header's Catalogs
selector. In the same rearrangement the signed-in root gained an Account section first,
holding the Who's watching? (Nuvio profiles) row — its heading reuses the shipped
`settings.account.title` word, so no new string was needed — and Home catalogues moved from
the fork Addons section into Libraries, above Under posters, leaving the Addons section with
only the addon inventory row. The signed-in order is now Account, Libraries (Home catalogues,
Under posters), Playback, Addons, System, Unencrypted connections when present, Support.
The Detail page autoplay picker likewise no longer offers Theme music (the shim serves no
theme fetch for it to play), and its description no longer claims it. The upstream-owned
surface a merge must re-apply, each edit carrying a `Fork Nuvio:` marker beside it:

- `screens/src/settings.rs`: the Favorite libraries and Library order rows in `root_form`'s
  Libraries section gated with `item_if(false, …)` (their values are still gathered, so
  restoring the rows is ungating them); the new Account section (Who's watching?) first in
  the `Form::new()` assembly; the Home catalogues row in Libraries above Under posters; the
  Home catalogues and profiles rows out of the Addons section; the stored-ThemeMusic-to-Off
  mapping at the root gather and its landed-compare, and the mount/Tick/draw comment updates
  that name the new arrangement.
- `screens/src/family.rs`: the Home catalogues arm's `Fork Nuvio:` comment now names the
  Libraries section (the arm itself unchanged).
- `screens/src/preferences.rs`: Theme music out of the Detail page autoplay picker's
  options (the mode stays in the record and its label); a stored ThemeMusic resolves to the
  offered Off through `offered_detail_autoplay` at the picker resolve, so row, sentence and
  picker check agree (the disk record stays ThemeMusic until the viewer picks a mode). The
  picker's and the root row's shared description
  (`settings.detail_autoplay.detail`) is corrected fork-side in the fork-only
  `nuvio-locales/brand.json` whole-value override — “Play trailers automatically on a title
  page.” in every shipped language, upstream phrasing minus the theme-music clause — so no
  upstream locale file moves.
- `screens/src/settings_v2_tests.rs`: the signed-in root-anatomy expectation in the new
  order, the scroll-to-About pin (550 → 496, two rows out, one section header in), and the
  poster-ask test focusing Under posters itself (the root now opens on Who's watching?);
  `settings_root_navigation_tests.rs`: Favorite libraries out of the back-from-each-door
  list, and Under posters as the vanished-row example in the rebuild-identity test;
  `settings_library_order_tests.rs`: the root-row test rewritten to pin the hiding;
  `settings_under_posters_tests.rs`: Playback as the neighbouring row that asks for no poster;
  `settings_composed_tests.rs`: the root walk to Audio & subtitles by row key instead of by
  counting DOWNs, and its detail-autoplay picker test retargeted from ThemeMusic to Off;
  `preferences/picker_tests.rs`: the detail-autoplay picker lists two modes (Off checked at
  index 1), the pick drives Off, and a stored ThemeMusic pins to checked-Off;
  `settings_draw_and_lifecycle_tests.rs`: the signed-in root's row count (14 → 12).

## Browse Catalogs menu refresh on addon toggle (current tree)

Fork fix: disabling an addon in Settings > Addons now refreshes the Movies/TV
Shows Catalogs dropdown (and its sort menu) in the same run, instead of only
after an app restart. The behavior itself lives in the fork-owned
`data/src/browse/catalog.rs`: `land_catalogs` clears list and choice on a
`Some` empty landing (the server answering with no catalogues), and
`BrowseState::addon_set_changed` forgets catalog sections' sort menus (with
the sort index and genre menu), owes their shelves a fresh read, drops any
page in flight for the old set by generation, and re-lists them when the
captured addon generation moves. The upstream-owned surface a merge must
re-apply, each edit carrying a `Fork Nuvio:` marker beside it:

- `data/src/browse/mod.rs`: the `addon_gen` field on `BrowseRosterInput` and on
  `BrowseState` (with its `Default` and `reset_with` baseline), the move
  detector in `sync_roster_owned` that calls `addon_set_changed`, the
  `fetch_listing_page` catalog extraction now yielding `Some` empty (meta
  answered, no catalogues advertised) distinct from `None` (no meta), and
  `addon_gen: None` at the two literals in its own cfg(test) helpers
  (`ensure_sections_with`, `queue_discovery_for_owner_test`).
- `data/src/browse/section_hubs.rs`: `SecHubs::owe_after_addon_change`, owing
  a shelf re-read (committed shelves held until it lands) on an addon-set move.
- `src/app/bridge.rs`: `BrowseContext`'s `addon_gen` field, captured from
  `super::nuvio::addon_generation()` beside the roster and handed through
  `BrowseContext::input`; the controlled-home literal there gains
  `addon_gen: None` with a marker.
- Every other `BrowseRosterInput` literal gains `addon_gen: None` with a
  marker: only the Bridge capture carries the real generation, exactly as the
  Live TV input's field is filled. The sites are the test/test-support files
  `data/src/browse/{browse_discovery_lifecycle_tests,
  browse_home_and_tabs_tests,browse_library_order_tests,browse_test_support,
  listing_jobs_tests,roster_input_tests,section_hubs,
  section_hubs_job_tests,view_roster_tests}.rs`,
  `data/src/stores/{browse,mod}.rs`, `screens/src/onboard.rs`, and
  `src/app/{adapters/stores,bootstrap/tests,hubs_dump_tests,
  library_switch_route_tests,session_dispatch_tests}.rs`.

## HLS from addon streams and Live TV (current tree)

The fork plays two HLS shapes the bundled FFmpeg cannot open by itself (it ships no `hls`
demuxer, and `--disable-network`):

- **A normal item whose addon stream is a `.m3u8`.** `nuvio-probe/src/hls.rs` (fork-owned) reads
  the manifest with the private curl transport, takes the highest-bandwidth variant and probes
  its first media segment; for CMAF/fMP4 it resolves `#EXT-X-MAP`, fetches the bounded init
  segment and probes init+media bytes together. `shim_probe.rs` publishes the Part with the probed
  extension, and `media/src/route/plan.rs`'s `part_is_streamable` accepts it so the route takes
  the Feed's segmented-HLS demux instead of asking the shim for a `start.mkv`. The Feed's
  relaxations — `Resource::resolve_foreign`, `parse_master_foreign`/`parse_media_foreign`, the
  unknown-tag tolerance and the off-origin TLS landing in `net/src/stream_redirect.rs` — let the
  player fetch the CDN's own variant and segment URLs; `plex/nuvio_stream_url.rs` keeps a portless
  https URL on 443 rather than the PMS 32400. MPEG-TS HLS reads with H.264 or HEVC video and AAC,
  AC-3 or E-AC-3 audio (`hls_accepts_codecs`, fork relaxation; the HEVC framer caches VPS/SPS/PPS
  like the H.264 one caches SPS/PPS). CMAF/fMP4 HLS likewise: `#EXT-X-MAP` init bytes are cached
  per origin+path and prepended to each media segment's AVIO, and length-prefixed NALs are framed
  from the init segment's extradata. Limits: byte-range maps/segments are refused by name, an
  encrypted playlist carrying `#EXT-X-KEY` is refused on this direct path (the player reads the
  CDN's playlist itself), and a plaintext hop to another origin is still refused.
- **Live TV.** `pmsshim/src/shim_livetv.rs` (fork-owned) serves the Plex Live TV routes
  (`/media/providers`, the DVR, lineup and guide) from the installed addon `tv` catalogs: one
  catalog item is one channel, the item on now is its airing. A tune opens a session whose
  playlist the shim rewrites onto its own origin and whose segments it proxies, so the app's
  existing PMS live-TV HLS path plays it with no upstream edit. Because the shim already proxies
  every segment, it reads `#EXT-X-KEY`, decrypts AES-128-CBC segments (PKCS#7, the tag's IV or the
  media sequence) and clear-key SAMPLE-AES MPEG-TS (per-sample H.264 NAL units and AAC/AC-3/
  E-AC-3 frames via `shim_livetv_sample_aes.rs`), and never forwards the key tag. For CMAF/fMP4 it
  rewrites `#EXT-X-MAP` onto a shim map route, caches init and media segments separately, and
  serves a combined init+media probe URL; SAMPLE-AES over fMP4 and SAMPLE-AES with HEVC are
  refused by name, as are non-identity key formats and DRM. A live playlist is re-read from its
  resolved URL once its copy is a second old, because a source slides one segment per target
  duration and a stale copy no longer holds the sequence the demuxer expects next. Channels carry
  no EPG beyond the synthesized on-now hour, and a conversion request is refused because no
  encoder backs an addon stream.
- **Recorded fd4 upstream surface (audit fix, 2026-12-11):** `play-feed/src/feed_pump.rs`
  (`NATIVE_CLOCK_BUFFERED_MAX_MS` and the buffered-depth clause in `native_clock_stopped`)
  shipped in the restore with no `Fork Nuvio:` marker and no record here; the audit fix
  commit adds the markers beside both edits. `media/src/ff_stall_guard_tests.rs` gains
  `pms_playlist: true` fills (test-only; recorded here because a struct fill cannot carry
  a marker). `Makefile` `RUST_INPUTS` and `ci/test_no_host_staticlib.py` `WORKSPACE_FILES`
  add the `nuvio-hls` crate beside the pre-existing comment justifying `nuvio-ffmpeg`, and
  the restore's `ci/list-caps.ini` sections live in that file's classifications. Generated
  `Cargo.lock` / `ci/third-party-crates.json` / `THIRD-PARTY-NOTICES.md` edits ride along
  unmarked by nature.
- **The upstream live-decision tests follow the reader.** `media/src/route/decision_timeline_tests.rs`
  is upstream-owned; two of its cases asserted that an HLS channel with AC-3 audio, or HEVC video,
  must be converted because the reader took neither. The reader takes both now, so those two tests
  assert the direct play they are given (`Fork Nuvio:` markers in each) and the forced-play loop
  drops its h264+AC-3 row, which is no longer a refused cut. The mpeg2video cases keep the
  conversion contract under test.

Host evidence (`nuvio-sim-loop`, clock sink, 2026-12-08): the public mux test master
(`https://test-streams.mux.dev/x36xhzz/x36xhzz.m3u8`) direct-played through the shim's 302 and
tls landing, `hls: master one-variant bandwidth=6221600`, `refresh new=64 … end=true`, segments
0–2 demuxed at 1920x1080 (600 video / 431 audio AUs), HUD `pos=0s`→`13s`; a hermetic `tv` addon's
two channels appeared in the guide, the tune produced `livetv: warm … playlist=ok` and a probed
decision (h264/aac 1280x720), and the player advanced 1 s per second on proxied segments. With
the public USA TV Next addon (168 channels), CNBC, PBS, ABC, BBC News and Fox each tuned and
advanced continuously, the AES-128 ones through the decrypting proxy; CNN's addon source listed
segments that already answered 404, so that channel is a dead source, not a shim failure. These
are host results: no decoder runs and the picture is black by design.

## Trailer DASH range chunking (current tree)

Fork work, not a merge edit: googlevideo paces one large open-ended response to roughly the
rendition bitrate (host measurements 2026-12-10 in `TRAILERS.md` §5), so every trailer
(autoplay preview and full play alike, one `dash_demux`) could never pull ahead of realtime.
Trailer tracks now fetch as sequential finite 8 MiB ranges through an opt-in chunked mode of
the curl transport: `chunk_len` on `CurlSource`, `open_reserved_chunked` on
`CurlSource`/`RangeFactory` (default impl keeps the old open for every other reader), finite
reopens in `start_until`/`reopen_until`, rollover at clean chunk ends in `read_until`, and
`body_complete`/`body_receipt.finished` held false while chunks remain — all in upstream-owned
`rust-modules/net/src/curlio.rs`, each hunk carrying a `Fork Nuvio:` why-marker, with a local
test server mode (`HonourFinite`) and rollover test beside them. `play-feed/src/dash.rs`
(fork-only) opts its two tracks in with `DASH_RANGE_CHUNK_BYTES`. The non-commentable edit is
the new `[play-feed/src/dash.rs::DASH_RANGE_CHUNK_BYTES]` (`class = work`) section in
upstream-owned `ci/list-caps.ini`. The muxed 360p fallback deliberately keeps the ordinary
progressive open. Host evidence: `plx_net` 353 passed (incl. the rollover test),
`plx_play_feed` 460 passed, `make check-nodef` and the layer/caps/deps gates green; no device
run yet, so the on-TV pull rate is unverified.

Follow-up on the same device evidence (Shawshank trailer, 2026-12-10: the unbounded publish
probe measured 8594 ms and froze autoplay's Fetching phase; the full-play demux then crawled
at ~86 kbps with 75 s holds despite chunking, because one connection's edge dripped for its
whole chunk):

- **Bounded head probe.** `plx_nuvio_probe::probe_url_bounded` (fork-only crate) caps
  `find_stream_info` at 16 KiB / 250 ms via `av_opt_set`, falling back to the full probe when
  the bounded window cannot identify a video stream. `ProbeCache` gains a separate head-prober
  slot + `probe_head` (single-flight, 60 s verdict cache storing the run's elapsed, never in
  the durable movie cache); boot installs it beside the full prober with the shared conversion
  (`src/app/nuvio.rs`, fork-only). The trailer gate (DASH and muxed) now probes through it.
- **Rate demotion.** `TRAILER_PROBE_SLOW_MS` (3000 ms): a pair whose stored head elapsed
  exceeds it is walked past like a refusal in `publish_trailer`.
- **Chunk abandonment** (upstream-owned `net/src/curlio.rs`, `Fork Nuvio:` markers): a chunked
  source whose pace stays under 2 Mb/s (0.25 MB/s) past a 10 s age writes the chunk off and reopens at the
  same byte (max 3 per position, reset on seek/rollover/reopen). Local-server test mode
  `ChunkDripFirst` pins it.
- Non-commentable edits: `ci/list-caps.ini` gains `[net/src/curlio.rs::MAX_CHUNK_ABANDONS]`
  (`class = work`) and the `[nuvio-probe/src/lib.rs::probe_url]` section is re-keyed to
  `probe_url_inner` for the refactor above.
Host evidence after: `plx_net` 354 passed, `plx_pmsshim` 414 passed, `plx_nuvio_probe` 10
passed, `make check-nodef` and the layer/caps/deps gates green. Still no device run with
these: the publish-fast/playback-crawl case is covered by abandonment in principle, but the
on-TV pull rate remains unverified until the owner replays the Shawshank trailer.

Second follow-up, same device session read further (2026-12-10, 26,873-line log): the fixes
above work on the set (Shawshank probe 2383 ms bounded, chunk abandon fired twice at
~0.7–0.8 Mbps pace), but autoplay still failed three other ways:

- **`CYCLE_BUDGET` 14 → 100** (`media/src/player/preview.rs`, upstream-owned, `Fork Nuvio:`
  markers): exactly 14 admissions played, then 11 `BudgetSpent` blocks — including titles
  whose publish completed fine in the background. Process-lifetime, so warm/cold alike.
- **Dwell waits for the shelf** (`screens/src/detail/mod.rs`, upstream-owned, marker beside
  the gate): dwell no longer accumulates until a playable trailer extra has landed, so a cold
  open cannot fire the doomed `PreviewStart` (empty part) that recorded `NoExtra` against the
  parent rk — ×16 such blocks in the log, including warm revisits blocked until the shelf
  landed. No machine change: the fact cache and its 64-entry FIFO are untouched.
- **Tail-gate deadline 6 s → 3 s** (`pmsshim/src/shim_trailer.rs`, fork-only): 7 reach
  timeouts in the log, each costing a full walk iteration beside the probe.
Host evidence after: `plx_media` preview tests, `plx_screens` detail tests (436) and
`plx_pmsshim` trailer tests green, `make check-nodef` and the layer/caps/deps gates green.
The remaining cold-open latency is structural (extras → 2 s dwell → publish already warmed →
Load), and one title's walk still dragged (every pair slow/failing, probes to 15 s): no
device run with these three yet.

Third follow-up (owner-reported on the device build above, 2026-12-10): after a first
autoplay, scrolling to the very bottom and back to the very top sat for 2 s and never
refired. Cause was the Fork's focus-halt play-once marking (`note_preview_halted` on the
leave-hero arm, added to avoid a second Load / plane BOUND edge): it occupied
`preview_played_for` for the whole visit. **Leaving the hero now re-arms instead**
(`screens/src/detail/mod.rs`, upstream-owned, `Fork Nuvio:` markers; the dwell-wait-for-shelf
and budget edits above are unchanged): `preview_tick` clears both the play-once slot and the
captured start identity on any tick where the hero is inactive and the trailer is not
promoted, whether or not a preview still occupies the engine, so every return to the top is
a fresh dwell that fires after `DWELL_S` — including a trailer that ended or was
BACK-dismissed during the previous sitting. Two suppressions survive within one sitting at
the hero: natural EOS, and BACK-dismiss of a background preview (still
`note_preview_halted`, now BACK-only), so a trailer neither loops on EOS nor restarts under
the viewer who just dismissed it while they stay put. The Fork test pinning the old
never-refire rule is inverted to pin the re-arm, with a new pin for the BACK exception.
Host evidence after: `plx_screens` preview/play-once tests green, `make check-nodef` and
the layer/caps/deps gates green. Device-verified the same evening (2026-12-10): 13 preview
starts with the same trailer re-firing across hero returns, 0 `BudgetSpent`.

Fourth follow-up (owner-reported 2026-12-11, uncommitted for device test at audit
writing): two trailer defects on the device build above. (a) Titles whose first two
YouTube candidates decipher-refuse (bot-walled `formats=0`) stranded autoplay and the
manual tile with "This title is no longer available from your addons." — `best_row`'s scan
budget counted ATTEMPTS. It now counts RESOLVED candidates
(`TRAILER_QUALITY_SCAN`), with decipher attempts past dead ids bounded by the fork-only
`DECIPHER_TRIES` in `shim_trailer.rs`; decipher stays sequential behind the existing
process-wide gate (concurrent spawns are what throttles the TV IP into `formats=0`).
(b) The single dwell timer (`DWELL_S`/`DWELL_RETURN_S`, both removed) becomes the
`docs/trailer-ux-plan.md` §2.1 two-timer: `COMMIT_S` (0.3 s) starts the fetch, its landing
held app-side (`preview::Machine::landing_held`, gate in `src/app/run.rs` before
`pump_play` consumes the slot, session still preview-owned), and `REVEAL_S`/`REVEAL_RETURN_S`
(0.8/0.5 s, warm per the third follow-up's key plus `PUBLISH_AGE_S`) admits it via the new
`ContentReq::PreviewReveal` (`screens/src/registry.rs`, upstream-owned, marked; arm in
`src/app/content.rs`, upstream-owned, marked; name in `src/app/content.rs` and JSON in
`src/app/bootstrap/effects.rs`). Abandoning between commit and reveal spends no cycle
(budget counts at admit). Host evidence: pmsshim dead-head pin, media held-landing pin,
screens reveal pins, app preview subset green; device test pending. Post-implementation audit
(same day) found the first cut's hold never engaged — the run-loop predicate read
`route::is_preview`, which installs `ps.preview` only at landing, false throughout Fetching —
and the reveal emit sat inside the `!occupies()` dwell gate its own commit broke, so it could
never fire; both fixed before commit (predicate now also reads the in-flight
`route::request_is_preview`; dwell accumulates outside the occupies term; committed flags
self-clear when the machine no longer tracks them, e.g. after a cover-halt; machine/screen
warm now mark at admit/picture, not at commit). Regression pins: tick-driven
commit→Fetching→reveal sequence in detail tests, request_is_preview premise in the run-loop
preview test.

Fifth follow-up (owner request, 2026-12-11, uncommitted for device test at audit writing):
detail-page BACK walks up one level instead of leaving from anywhere
(`screens/src/detail/mod.rs`, upstream-owned, `Fork Nuvio:` markers on the `Key::Back` arm
and the new `back_to_hero` helper). Below the hero (focus off the hero row, or scrolled off
it by target) BACK seats the hero's Play control and scrolls to the top, through the existing
return-restore spot (`restore()` with a section-0 spot — the mechanism a return-from-player
already uses, so no new focus door); at the hero it leaves the page as before, with the
trailer stages unchanged in front of it (full-trailer collapse ungated as before, then the
background-preview dismiss, now hero-only). A page with no item landed (loading or the failed
read-out) has no hero and BACK leaves it as before. Non-commentable edit recorded here:
`docs/agent-reference.md`'s recorded-route prose ("Detail's `back` leaves the page from
wherever it is scrolled") now says the two-stage walk. Pins:
`back_below_the_hero_seats_the_hero_play_instead_of_leaving_the_page`,
`back_at_the_hero_leaves_the_page`, scrolled-off/unfocused/no-item edges in detail tests,
and `back_below_the_hero_seats_the_first_hero_stop_without_a_driver` in no-driver tests;
full `plx_screens` suite and the app detail subset green; `make check-nodef` green.
Post-implementation audit (same day) found the no-driver hole in the first cut — Play owns
no stop there, so the spot resolved through the page default below the hero and BACK would
loop without ever leaving; `back_to_hero` now spots the row's first stop when Play is not
focusable — plus the `scroll.pos` glide dead-press (now keyed on `scroll_target`), a stale
`free` flag, and the prose above; all fixed before commit.

Sixth follow-up (owner-reported 2026-12-11, uncommitted for device test at audit writing):
Live TV sections vanished after switching to a profile whose addons carry TV catalogs, until
relaunch (stable log: two `mapped=0` discoveries during the switch, over the incoming
profile's correct seed, then silence after its addons installed). Two halves. Shim
(fork-only `pmsshim`, plain why-comments): `shim_livetv::entries` now takes catalog
declarations from the hold-aware `catalog_list` instead of the still-outgoing backend, and
the lineup route refuses (503) rather than answering a definitive empty while a
profile-switch hold is up with nothing cached for the incoming profile; `Shim` gains an
`addon_generation` bumped only when the roles fingerprint actually moves in
`addons_changed`. App/data (upstream-owned `data/src/livetv.rs`, its tests +
recent-tests literals, and `src/app/bridge.rs` / `src/app/livetv_routing_tests.rs`,
`Fork Nuvio:` markers): `LiveTvInput` carries that generation as a captured input and a
move flips every source back to incomplete, so the next pump re-discovers — presence and
guides held until the answer lands. Pins:
`an_addon_set_change_re_discovers_a_lineup_latched_absent_by_a_raced_empty` (data),
`a_lineup_read_during_a_switch_hold_without_a_snapshot_is_not_a_definitive_empty` and
`the_hold_serves_the_incoming_profiles_live_tv_lineup_from_its_snapshot` (pmsshim),
`the_addon_generation_moves_only_when_the_addon_roles_move` (pmsshim). Host evidence:
`plx_data` livetv 64/0, `plx_pmsshim` shim_livetv 24/0 + profile_switch 12/0, app
`live_tv` routing subset (sim+play-feed) 12/0, `make check-nodef` green,
fork-file-owner/module-layers/list-caps green.
Post-implementation audit (same day) verified the reported switch path is closed by
construction (hold raised before the switch, activation Reset, snapshot/503 answers) and
found, all fixed before commit: the in-flight straddle on non-Reset paths (a pre-move
answer landing after the flip overwrote it — requests are now epoch-tagged at claim and
superseded answers dropped), the flip not clearing retry backoff (a hold of 503s could
delay re-discovery thousands of frames — the flip clears `retry_cd` like `LiveTvCmd::Retry`),
no pin on the bridge capture itself (added:
`an_addon_install_re_asks_live_tv_discovery_through_the_bridge`, driving a real shim
handle installed by a test-only installer in the fork-only `app/nuvio.rs`), a tune during
the hold walking outgoing streams (now refused 503, pinned), and the missing
straddle/backoff/reverse-switch pins (added in data tests). Accepted from the audit: the
30 s hold watchdog can release before a slow sink lands, after which recovery rides the
same flip when the set does install (pre-existing watchdog semantics, shared with hubs);
manifest-content-only changes under unchanged URLs move no role and share the catalog
list's TTL staleness (also pre-existing, shared with hubs).

Seventh follow-up (owner request, 2026-12-11, uncommitted for device test at writing):
cold trailer publish on the television took >3 s while the same steps measure ~0.9 s
median on the host. Leg split measured on host: one resolve was a Node spawn, a whole
~960 KB youtube.com homepage fetch (for `visitorData`), the player POST and two
googlevideo tail requests — then `best_row` runs resolves sequentially, so 1080p-first
titles pay it twice. Fork-only files only (`pmsshim/src/shim_trailer.rs`,
`js-service/trailer-decipher.js`, plain why-comments, no markers): the decipher is now
ONE persistent Node child spawned lazily on first resolve (line-delimited
request/response with echoed ids; 10 s per-request timeout kills + respawns, a write to
a just-died child retries once, a desync kills), the visitor token comes from a
741-byte no-identity player POST's `responseContext` and is cached in the child
(homepage fetch kept only as fallback; the probe POST's playability is deliberately
not noted, it would flag every normal video age-gated), player POSTs ride one
keep-alive agent. (Per-leg timing instrumentation — `legs` in the child answer,
`publish walk_ms=`, `best_row total_ms=` — was added for the device attribution
quoted below and removed again once measured, at the owner's request; the figures
are from that log. Median cold publish on the set went 3.4s → 2.3s with the child
surviving the session and the barrier gone.) Pacing/gates/cache/TTLs and the
VISIONOS+IOS+ANDROID parallel attempts are unchanged. Pin:
`persistent_child_reuses_one_process_and_respawns_after_a_timeout` (stub-script
protocol test: same process answers twice, hung request times out, fresh child
answers). Host evidence: `plx_pmsshim` trailer subset 48/0; live persistent harness
against the real script: first resolve 317 ms, subsequent 177/214 ms (spawn-per-
resolve baseline measured 517/749/464 ms on the same titles). TV gain is the
measurement the deployed build's leg log lines will give; the homepage + spawn legs
removed are exactly the ones ARM/WiFi inflate most. The first device log (same day,
instrumented build, 10 titles: median cold publish 3.3 s) proved two more terms, both
fixed in this tree before commit: the child died between titles (`PR_SET_PDEATHSIG`
fires on the spawning THREAD's death and resolves run on transient warm threads —
10 spawns / 9 broken pipes in one session, retry-on-write masking it; child life is
now bounded by the stdin pipe), and the `Promise.all` branch barrier (a slow
IOS/ANDROID branch gating a ready VISIONOS dash; first-resolve residual over its own
legs reached 3.3 s) — `handleOne` now answers on the VISIONOS dash with a 400 ms
grace race for the Android muxed attach, and the age-gate flag is threaded
per-request so abandoned branches cannot flag later titles. What remains dominant
on the television is the publish walk itself (936–1910 ms, mostly the head probe).
Post-implementation audit (same day) found no blockers/majors; fixed before commit:
a stale visitor token could falsely age-gate an id for 6h (the first attempt's
playability is now noted into a sub-state, only the retry's counts), child lifetime
on drop made explicit (stdin-close exit in the child + kill/reap `Drop`), id-less
answer lines now read as desync, the dead `out.ms` wire field removed, stale
spawn-per-resolve prose corrected here and in PMSSHIM/ARCHITECTURE, and the
spawning-thread-death regression pinned with the stub
(`persistent_child_survives_its_spawning_thread`).

Eighth follow-up (owner request, 2026-12-11, uncommitted for device test at writing):
HDR trailers were a list-order lottery. Measured on host with the production client:
most official trailers carry no HDR renditions at all (YouTube only transcodes HDR
when the upload is an HDR master — Dune: Part Two, Oppenheimer, Blade Runner 2049,
Top Gun: Maverick and John Wick: Chapter 4 first trailers have 2160p SDR and zero
HDR itags), but where HDR exists the picker discarded it: `pickDashPairs` de-duped
per codec+height (first listed wins — VP9 HDR 337 behind SDR 313) with a height-only
score, and `fmtDash` did not carry the `qualityLabel` HDR mark at all. Fork-only
files (`js-service/trailer-decipher.js`, `pmsshim/src/shim_trailer.rs` +
`shim_pms.rs` test fixtures, plain why-comments): `fmtDash` now carries `hdr`,
de-dup is per codec+height+HDR, ranking is height → HDR → codec (score 100/px,
10 HDR, 1/codec-step), `DashInfo.hdr` carries the flag into the shim, and `best_row`'s
rank gains the HDR tiebreak for already-resolved candidates (ceiling early-break
unchanged, so no extra resolve is ever bought). Pins:
`parse_dash_pair_carries_the_hdr_flag` and
`an_hdr_twin_beats_equal_height_sdr_when_both_resolve`. Live host check: Shawshank
now ranks 701 AV1 HDR > 337 VP9 HDR > 313 VP9 SDR (337 previously de-duped away).
Host evidence: `plx_pmsshim` trailer subset 50/0. Supply is unchanged — titles
without HDR uploads still autoplay SDR; this stops the ones with HDR from depending
on API list order.

Ninth follow-up (owner request, 2026-12-11, uncommitted at writing): the last
`check-deps` failure on HEAD — the `dt` rule banning per-frame delta accumulation
(`+= dt`) outside `motion.rs` — was `screens/detail/mod.rs`'s trailer-extra age
accumulator. Fixed by replacing the accumulated `preview_extra_age: f32` with an
absolute `preview_extra_since: u32` Tick.ms stamp; age derives as
`now.wrapping_sub(since)` at the warm check, so covered time now counts toward
presence (the publish warm runs regardless). Upstream-owned `screens/src/detail/`
(mod + three test literals, `Fork Nuvio:` markers). `bash ci/check-deps.sh` is now
all-gates-green; `plx_screens` preview subset 51/0; `make check-nodef` green.

Tenth follow-up (owner request, 2026-12-11, uncommitted at writing): the shim's
server-side clearLogo crop (`crop_ink`/`logo_png`/`logo_cached` + the `logo-ink-v1`
baked cache + photo-route pre-check in fork-only `pmsshim/src/shim_pms.rs`) is
deleted — upstream never crops logo pixels; it sizes Hero/Compact logos by the
texture and only Channel logos by a worker-derived ink box (`Derive::INK` +
`fit_ink`). The fork app now uses that upstream mechanism for hero logos too:
`tex::logo_src` carries the `InkBox`, the logo slot claims `Some(Derive::INK)`
(warm and draw), `HeroLogo::draw`/`painted` size and UV-window via `fit_ink`,
the fork HUD logo (`appkit/.../nuvio_logo.rs`, fork-only) does the same, and
the deck-card baker ink-crops its decoded logo source in memory before
composing (`poster/card.rs`). Upstream-owned `ui/src/tex.rs`, `ui/src/hero_logo.rs`,
`src/app/adapters/poster.rs` (+ `poster/card.rs` and its tests), `Fork Nuvio:`
markers beside each edit. Cache compatibility: bytes an older install cached
under the transcode key were shim-cropped, so their ink box is the whole canvas
and `fit_ink` reproduces the old draw modulo `INK_UPSCALE`'s anti-smear cap on
very small sources; the orphaned `logo-ink-v1` entries age out of the LRU.
Near-identical, not pixel-identical: the app ink threshold is >16 where the
shim crop used >=8, so faint fringe texels beyond the >16 box plus `fit_ink`'s
2-texel feather can clip where the old crop included them. Also corrected here: the episode-still comment in
`sized_image_url` still described downscaling into a 1280 box — both hero boxes
are 1920×1080 now and TMDB episode-still originals are 1920×1080 (measured), so
the backdrop path fetches the original at exactly box size and `cap_dims`
correctly does nothing. Host evidence and simulator confirmation recorded in
the commit message when this lands.

Eleventh follow-up (owner request, 2026-12-11, uncommitted at writing): a Cast
panel in the player HUD — a third toggleable section beside Chapters and Info,
showing the playing leaf's cast (owner choice via rendered form, with the
fork-owned-crates constraint). The cards component is a NEW fork-only file
(`appkit/src/player_hud/cast_panel.rs`, no marker — it cannot conflict); the
section machinery seams are upstream-owned and marked: `hud_format/schema.rs`
(`cast` in the toggle_section enum, `panel.cast`/`cast.present` conditions,
`cast` strip bind + catalogue, `label.cast` + `label.cast_crew`, `agreement`
builtin icon),
`hud_format/compile.rs` (`OPEN_CAST` bit, `StateKey.cast`, `Named.cast`,
`tab_cast`/`tab_cast_crew` labels, `DrawOp::Strip.cast`), `hud_format/reach.rs` (cast valuation
axis, `panel.cast`/`cast.present` holds, cast fold + presence guards, walk
`seen` sized 8 slots), `hud_format/lint.rs` (`state_name` spells cast/no-cast),
`hud_format/lint_cost.rs` (fourth class `ThreeSections`; ceilings raised to
host-computed cast maxima with `gpu: 0.0` fork pairs — no HWCNT figure exists for
the cast states; the owner accepted the host-computed ceilings as the fork's cast
calibration basis after TV-testing the panel, so no re-measure is tracked; the original seven pairs' television figures survive only in the lint_cost module
doc's history table — `EARLIER` holds four PR8 runs at the `,no-cast` states),
`player_hud/command.rs` (`Section::Cast`, tab 2, a11y word, enabled on
`model.cast`), `player_hud/state.rs` (`ELEM_CAST_BASE` 0xE000_0000, control
range ends there), `player_hud/motion.rs` (third appear spring, cast Shelf),
`player_hud/geometry.rs` (`GROUP_CAST` 7, `HUD_TABS` 3, cast axis through
frame_state/geometry/row_len), `player_hud/travel.rs` (cast stop + page span),
`player_hud/classic.rs` (cast tab label/slot), `player_hud/model.rs`
(`HudModel.cast`), `player_hud/render.rs` (cast axis in state lookup, Agreement
glyph for the cast disc, the third appear spring in the layer tables —
`moves_of`/`lift`/leaving walk weigh the cast-open state too, or a cast-only
frame fades the tabs row under the panel out entirely), `player_hud/sections.rs` (cast strip paint routing,
`label.cast`/`label.cast_crew`), `player_hud/mod.rs` (mod decl), `chapters_panel.rs`
(`cast()`/`has_cast()`), `more_menu.rs` (fold key 37, append-only), the four
HUD packages + site copies + regenerated `.plxhud` bundles and site schemas
(JSON cannot carry markers; cast disc/pill gated `cast.present`, cast band
gated `panel.cast` — in reference/tabs also `!panel.info` so the three-open
stack stays inside SAFE; cast↔info are exclusive at runtime in
`screens/player/input.rs` `toggled()`; the Cast band presents as the Info
panel's own place (owner-approved mockup v2, replacing v1's chapters-style
floating strip): classic puts the circular-headshot strip inside the same
filled rect as Info (no heading: the Cast tab names the panel), the other
packages likewise in their Info band — the circle diameter is sized by
each package so the reserved name+role lines below it always clear the
picture (the template's role leading reserves the glyph extent, not the
credit label's full line box, so classic's bottom pad matches its top pad
optically), and the cast strip's paint is scissor-clipped to its panel rect in
`sections::strip` so the row's tail never paints past the panel), `screens/src/player/mod.rs` (cast
source/stops/seat/neighbour/place/a11y/event-stepping mirrors of the chapter strip's),
`data/src/metadata.rs` (`PlayingItem.cast` via shared `convert_cast`,
`playing_cast()`), `src/app/run.rs` (`HudModel.cast` from `has_cast`),
`locales/*/widgets.json` (`widgets.player.cast` in all 14 locales),
`ci/list-caps.ini` (three-section ceiling + `ELEM_CAST_BASE` classifications). Mechanical
call-site updates riding along (pointer/range shifts from the cast axis, no behavior
change): the `lint_menus`/`lint_safe`/`lint_size`/`lint_travel` pointer pins and
`loaded.rs`'s enumeration (marked there). `src/app/bridge.rs` carries one test-only
harden from the v1 pass (the p2p publication test toggles through whichever live path
exists and retries across a parallel handle install; no behavior change).
Fork-only shim half: episode leaf rows carry the show meta cast as `Role[]`
(`shim_pms.rs`), so a cold episode resume has cast data; and the play read
(`item_probed_warm` with `probe_index.is_some()`) sync-fills TMDB roles onto
a names-only leaf via `fill_play_roles` → `enrich_row` (episodes under the
show's key), so a cold resume/direct play that never opened detail no longer
shows blank headshots — a cache hit is free, a miss pays the one details call
a detail open pays anyway, then caches. A cast card press does nothing in v1
(no person page from inside playback). Host evidence and simulator
confirmation recorded in the commit message when this lands.

## Resolution policy applied

Both sides were kept wherever they coexist. The fork wins only where the two are semantically
incompatible: app identity and brand, the in-process PMS shim, Nuvio account/watch-state, and the
fork's Streams picker. Upstream's Plex-account, Live-TV, Watch Party and companion/remote-control
surfaces land as code and stay unoffered on Nuvio content, so wiring them later is a switch, not a
port. Every edit to an upstream-owned file carries a `Fork Nuvio:` why-comment;
`python3 tools/fork-file-owner.py --audit` reports no misplaced markers.

## Semantic resolutions

- **Security wave (20 upstream commits)**: credential scoping, trusted dev triggers, owner-only
  runtime dirs and FIFOs, dir-fd pinning in the image cache, HLS redirect origin confinement, path
  traversal in the build/build-gc tooling, and TV host-key verification. Taken as shipped; the
  fork's own runtime-root and trigger rules were already stricter and were kept alongside.
- **Both sides' mechanisms in one place**: `curlio`'s request-header opener now also takes
  `permitted_origin`; `keypin` keeps the fork's per-host public-roots reader beside upstream's
  `wss://` retry (one shared file reader); `connect_only` keeps the cancel-polled dial inside
  upstream's `attempt()`/`Failure` retry; `imgcache` takes upstream's dir-fd pinning and drops the
  fork's duplicate `private_dir`.
- **DASH track opens — the resolution this merge got wrong, and its correction.** The merge
  confined DASH track opens to the feed origin "like HLS". That cannot hold for a trailer by
  construction: the MPD is served by the in-process shim over plaintext loopback, and every BaseURL
  in it is a signed `https://*.googlevideo.com/videoplayback` URL (`shim_trailer.rs` passes no
  BaseURL overrides; `TrailerProxy::dash_urls` has no production caller). Confinement therefore
  refused the first track open with `OpenErr::Local` for **every** trailer — `dash: video track open
  failed: Local`, `dash: demux failed: DASH track open failed`, `open recovery: no rung left for
  source failed` — observed on the television and fixed in `fcba05ab1`, which restores the
  unconfined `open_reserved` the fork used before the merge. HLS keeps its confinement, where the
  URL carries a Plex token and is the exposure the guard exists for. Pinned by `b49bccc0b` /
  `a1427581f`: scene `sc-s15-trailer-dash` requires `dash: demux start` and refuses
  `track open failed: Local` — the refusal a reinstated confinement produces before it dials
  anything. It does NOT prove the tracks open: the host preview is superseded within the second, so
  `Aborted` (and any other later failure) stays green. It was proved both ways on the host: red on
  the unfixed `dash.rs`, green with the fix.
- **Account credential scoping — the second resolution this merge got wrong, and its correction.**
  Upstream #1686 (`574969336`) scoped `AccountClient` credentials to `plex.tv`,
  `discover.provider.plex.tv` and `clients.plex.tv`, permitting loopback only under
  `devtriggers`. This fork has no plex.tv: `plex_tv()` returns the in-process shim's loopback
  origin, and the shim answers the account surface. A `RELEASE` build has no `devtriggers`, so a
  stable install refused every account call — `account: credential refused outside Plex services`
  repeatedly, `settings.audio` stuck on "Could not reach Nuvio. Check your connection and retry.",
  and `marker-grants: seat=owner unavailable` — while a debug install, which keeps the loopback
  allowance, looked healthy. `97c6776a9` approves exactly the **registered** shim origin (never
  arbitrary loopback, never a look-alike host or port) with the real credential, and pins the
  comparison in a host test. Observed on the television from the merge tree; the release-only
  nature is why no host gate saw it.
- **Window title**: upstream's rename set the platform window's title to `Plyn`; the fork keeps the
  lowercase process name (`plxnative`) that its logging, pidof recipes and skills look for, with
  `app/boot.rs` renaming only the simulator's window, which a person actually sees.
- **Settings / companion**: `RemoteControl` joins the fork's Playback rows beside `RatingSource` at
  focus key 21 (20 is the fork's `P2pToggle`), and its ROW is then hidden the way Quality, Direct
  Play and Playback Engine are. Hiding the row is not enough on its own: upstream defaults the
  preference to `On`, so a fresh profile bound the LAN discovery and HTTP listener while giving the
  viewer no way to stop it. The fork's default is therefore **`Off`** — a profile that stores `On`
  still gets the receiver, which is how the loopback suites drive it — so nothing starts unless
  something writes the preference, and the machine, wire code and picker all stay for the day the
  surface ships.
- **About attribution**: `settings.about.body` names the upstream project by its post-rename name —
  "a fork of Płyń (formerly PlxNative) under GPL-3.0-or-later" — in English, and `Płyń` in the other
  eleven locales, which is the fork's own rule now that upstream is Płyń. The TMDB notice and
  upstream's © Gleb Linnik line are unchanged; the poster credit has since moved from
  BetterPosters to PostersPlus (see "PostersPlus posters and CW covers" above).
- **Brand**: the transform follows upstream's rename — `brand.json` maps `plyn-tv`/`plyn`,
  `plyn.tv` and `Płyń`/`Plyn` to the fork's URLs and name, and the catalog scan fails on a
  surviving upstream brand.
- **Streams picker morph + clearer glass (owner-approved on TV)**: the hero Alt pill
  path threads its already-computed opener into the picker (the morph's `…`-button animation
  via `detail_layout::hero_host`, byte-identical) and the hero-grown panel wears a clearer
  frost face (`theme::MENU_GLASS_CLEAR_TOP`/`BOT`, .24/.30 against the shipped .36/.44,
  through a default-off `menu::Menu::clearer_glass` opt-in in `ui`). The player's in-popover
  picker (`Host::Video`) is untouched.
  Episode paths, final shape after three owner TV rounds (earlier iterations — consumed
  episode opener, then static-card decoupling — are superseded and removed): the STILL press
  morphs from the card's exact rect on the clearer glass (`Morph::FromRect` +
  `popover::panel_at_opener`: panel sized by its rows like a sheet's, no opener-size floors —
  `cover_opener`'s pill-height floor reserved a blank void under short content) with the
  pressed still as TRACKED opener but `consume: false`: while OPEN there is no lift target
  (`Screen::opener_lifts` reads false) — no page-pass leave-out, no alpha consume, card and
  synopsis stay drawn dimmed while the glass grows from the card's LIVE rect (dispatcher
  `opener_track` hand-off + `Menu::track_opener`). On BACK it lifts only while closing
  (`opener_lifts` reads the menu's closing state): the lift copy — the opener ROW only
  (`episodes::draw_focused` skips the other row) — fades in over the re-forming blob as the
  slab drains onto the card art, hero-style landing instead of a frost-only silhouette
  popping out at hand-back (owner TV/appearance bugs, fixed; the row-granular leave-out
  returns for exactly this, so the synopsis stays dimmed in the page pass and never
  sharpens in as part of the landing copy). Accepted consequence (owner, digest
  streams-hold-menu): the row-granular lift is global, so the episode HOLD (item) menu's
  labels likewise stay dimmed in the page pass instead of lifting sharp with the card — the
  held-still test contract states exactly that. The static morph carries NO opener fill
  (`grows_host(…, fill: None)`): the hero host's accent fill tinted the re-forming drain blob
  blank white over the card art, blinking out at hand-back (owner TV bug, fixed). Follow-up
  round (owner TV report: Back from the episode picker showed a glob, then the art blinked
  in): `Morph::FromRect` now carries the still's own corner (`theme::STILL_RADIUS`) through
  `Menu` → `Popover::opener_radius` → `Morph::set_opener_radius`, and on CLOSE ONLY (blended
  by the morph's own close factor, so the open is unchanged) the blob and slab take that
  radius instead of the lens capsule, and the landing copy's alpha tracks the blob's
  re-form instead of the fold's tail — a pill opener never sets it and keeps the fitted
  capsule close. Pinned in `popover_morph` and `alt_sources` tests. Second round (owner TV
  verdict on the first: "morphing but not animating to the card shape" — frame tables
  through the real Menu path showed the slab travelling panel → the drain rect below the
  card and folding there, the right corner at the wrong destination): the FromRect close
  now targets the opener rect ITSELF — slab rect interpolates panel → card and stays there
  through the fold (which completes blob/alpha underneath the landing art), corner travels
  panel → card corner, landing alpha tracks the travel; pills untouched. Pinned by
  destination/convergence assertions in `popover_morph`, `menu_tests` and `alt_sources`. The TEXT row expands that episode's synopsis IN PLACE:
  the shared About sheet over the episode (`ContentPanel::About{episode: Some(rk)}` →
  `AboutSource::Episode`, synopsis read from the landed show detail) — the fork's reroute of
  this row to the picker (streams-picker restoration) was the owner's reported pre-existing
  bug; non-Nuvio items keep upstream's push to the episode's own page. Arg final shape: `opener` (morph anchor elem, hero+episode),
  `grows:bool`, `consume:bool` (no `clear_y` field — `hero_host` derives the hero keep-clear
  from the anchor); `SCREEN_SHAPES_PIN` recomputed for these (replay anchors still need
  re-recording). The clear face's graded backdrop (mid-shade body passes; capped-ceiling
  remainder ungraded, incl. bright neighbouring stills in the frost) is pinned in
  `popover_glass`'s tests; the no-frost fallback keeps the shipped heavy field face.
  Upstream-owned surface (each edit carries a `Fork Nuvio:` why-comment):
  `screens/src/detail/mod.rs`, `screens/src/detail/episodes.rs`, `screens/src/registry.rs`,
  `screens/src/alt_sources.rs`, `screens/src/about_panel.rs`, `ui/src/theme.rs`,
  `ui/src/popover.rs`, `ui/src/popover_morph.rs`, `ui/src/popover_glass.rs`, `ui/src/widgets.rs`, `ui/src/menu.rs`,
  `ui/src/screen.rs`, `ui/src/dispatch.rs`, `ui/src/detail_layout.rs`, plus fixture/test
  sites in `screens/src/alt_sources_tests.rs`, `screens/src/detail/tests.rs`,
  `ui/src/menu_tests.rs`, `ui/src/popover_host_tests.rs`, `src/app/detail_panel_tests.rs`,
  `src/app/bootstrap/effects.rs` and `src/dev/scenarios.rs`.

## Mechanical resolutions

- `Makefile`, `rust-modules/Cargo.toml`, the lockfile and `.github/workflows/` were touched by the
  merge. The fork's crate superset, module layers and measured budgets were kept; upstream's new
  steps and pins were added. `ci/list-caps.ini`, `ci/module-layers.ini` and `ci/flavor.py` took
  upstream's edits without losing the fork's rows.
- Both fork proof certificates were regenerated against the merged workspace (`owp` is a new
  member) and their SHA pins updated in `ci/fork_proofs/pins.py`; without that,
  `check-machine-shape`, `test_transition_arguments` and both read-only proof suites failed.
- `ci/issue_support.py` keeps upstream #1698's general event-log question in this fork's words, and
  its test asserts the guidance instead of linking a troubleshooting site this fork does not
  publish.

## Non-commentable fork edits (recorded here, no inline marker possible)

- `nuvio-locales/brand.json` — the jail-help pair carries its own `#playback-reports-…` anchor, so
  the mapped URL stays the fork's issues page instead of growing an upstream anchor.
- `ci/fork_proofs/{serde-json-immutable,platform-generated-enums}.json` and `pins.py` — regenerated
  for the merged workspace; the pins are the producers' printed values, not hand-edited ones.
- `docs/nuvio/VALIDATION.md` — reads the toolchain pin instead of spelling it.
- `docs/install-and-verify.md` — the rebuild note now records FFmpeg's configure-string
  normalization to `/plx-ndk` and the remaining two-machine `.ipk` verification caveat.
- `tests/nuvio-fork-scenes.json` — S15's machine check tightened so an origin-confined track open
  can no longer pass (see the DASH resolution above); it does not cover a later failure. S3/S11's
  docs now describe the opt-in host engine and the torrent-only P2P gate control; S14 is split
  into the Home-hero and player-HUD scenes.
- `docs/nuvio/MERGE-AUDIT.md` / `docs/nuvio/MERGE-AUDIT-HISTORY.md` — the previous audit rotated
  under its exact range heading, with the landing commit it never recorded; this file is the
  current one.
- `ci/list-caps.ini` — upstream-owned and its sections carry no inline marker: the fork's
  synthetic-row memo bound is classed `work` (a shed memo row is rebuilt from the cached TMDB
  details answer, so nothing reachable is lost), and the engine file-list cap section is re-keyed
  to the symbol that now holds the 256-entry buffer, keeping its `reach` classification. The
  inbound account-stamp skew bound `MAX_PULL_STAMP_SKEW_SECS` (7 days, `shim_pms.rs`) is classed
  `not-a-list`: it clamps accepted clock skew and truncates no list. The catalog cache's in-memory
  bound (`MAX_CATALOG_ROWS`, 128 pages, oldest-inserted evicted to the durable redb row) and the
  subtitle fault map's bound (`MAX_FAULTS`, 256, oldest dropped) are likewise classed `work`.
  The durable account-watch outbox's bounds (`WATCH_OUTBOX_MAX_OPS`, 512 pending ops with the
  oldest dropped and logged, classed `work`; `WATCH_OUTBOX_MAX_ATTEMPTS`, 8 drain attempts,
  classed `not-a-list` as a retry bound) are classified the same way: a dropped op's item
  stays locally reachable and re-derivable on its next report or scrobble, and the watch
  tombstone floor covers a dropped scrobble op meanwhile. The bounded session maps
  (`TMDB_FALLBACK_MAX` 512, `SUB_URL_MAX` 1024, `RESOLVED_URL_MAX` 512 in `shim_pms.rs`) are
  classed `work` the same way: hits refresh an entry's sequence so the playing item is never
  the eviction victim, and every eviction cost is a rebuild, a re-search, or a re-resolve. The
  age-gate fallback's per-tile candidate bound (`shim_trailer.rs::search_candidates`) is classed
  `work` with the same spelling: it bounds deciphers and probes for one fallback walk, every shelf
  chip stays reachable, and the eight ids it keeps are the nearest-matching uploads of the twelve
  the search answered with.
  Post-merge (trailer resolver port): the title-query text bound
  (`shim_trailer/innertube.rs::clean_query`) is classed `not-a-list` — it cuts a search query to
  120 characters before the POST and truncates no list — and the deleted
  `shim_trailer.rs::log_excerpt` section is removed with the Node child it described.
  The Makefile's `js-service` staging/deploy/verify lines and `js-service/trailer-decipher.js`
  itself are deleted (no marker survives a deletion); the upstream-owned `boot.rs` comment that
  named the removed child now carries a `Fork Nuvio:` marker.
- `ci/module-layers.ini` — upstream-owned: `[pmsshim]` members gains `legacy` and `rating_key`
  (with the why-comment inline, which ini comments allow) because the layer gate fails a new shim
  module that is in no layer; both are pmsshim-internal modules from the quality stack (the
  consolidated pre-redb migration readers and the typed ratingKey with its synthetic ranges).
- `ci/list-caps.ini` — the `MAX_TRAILERS` section is re-keyed from `shim_pms.rs` to
  `rating_key.rs`, keeping its `reach`/`open` classification and reason unchanged, because the
  RatingKey slice moved the constant with the trailer arithmetic it bounds. Later slices add
  sections for the subtitle drift bounds (`DRIFT_MAX_PPM`, `SUBTITLE_RATE_MAX_PPM`, both
  `not-a-list`), the CMAF init-segment fetch cap (`read_init_segment`, `work`), and the SAMPLE-AES
  TS parser cuts (`decrypt_ts`/`pes_header` prefix slices are `format`, `flush` truncation is
  `not-a-list`).
- `play-feed/src/ff.rs` and `play-feed/src/ff_subs.rs` — upstream-owned: every
  `CStr::from_ptr(avcodec_get_name(...))` site now null-checks the name pointer first, because
  this FFmpeg build returns NULL for an id it does not name and `CStr::from_ptr(NULL)` is UB.
  The track-matching scan (`audio_stream_matching`) skips a nameless track instead of
  synthesising a matchable name; the wanted-codec gates (HLS codec acceptance, the DTS/app-decoded/
  declared-audio/native-audio tests) fail closed on `""`, this file's existing no-name spelling;
  and the pure log answers (`ff: v=#0 codec=…`, the PCM refusal line, the no-framing/mismatch
  `ff: v=…` line, and the subtitle `TrackInfo.codec_name`) answer `"unknown"`: the log lines
  are parsed as `codec=\S+` downstream, so a blank token would break their shape, and an
  unrecognised `TrackInfo` name already falls through to the PerPacket/Bitmap defaults. Each
  edit carries a `Fork Nuvio:` why-comment; no struct layout, ABI table or FFI signature changed.
  The already-guarded `av_dict_get` value read in `ff.rs` is unchanged. Unguarded name lookups
  found by the same sweep in `play-feed/src/ff_pcm.rs` and the fork-only `dash.rs` were left for
  their own lanes and are not part of this edit.
- `play-feed/src/ff_pcm.rs` and `media-codecs/src/subtitle_extract.rs` — upstream-owned: the
  remaining `CStr::from_ptr(avcodec_get_name(...))` sites from that sweep now null-check the
  name pointer first, for the same UB reason. `PcmDecoder::open` answers `"unknown"`: it
  misses the app-decoded lookup exactly as `""` would, but keeps the refusal sentences that
  embed the name readable. The subtitle side reader's inventory answers `"unknown"` and still
  pushes the track, because its caller joins decode kinds to tracks by position and any
  unrecognised name already falls through to the Bitmap default (the same answer `ff_subs.rs`
  gives its `TrackInfo`s). Each edit carries a `Fork Nuvio:` why-comment; no struct layout,
  ABI table or FFI signature changed. (The sweep's fork-only `dash.rs` log sites were guarded
  in the same lane with plain why-comments and no marker.)

## Post-merge fork work: TMDB % score and the full ratings row (uncommitted slice)

Owner-approved: show every rating provider together on a Nuvio detail row (IMDb, RT critic when an
addon sends it, TMDB %), with TMDB's vote emitted by the shim and the fork's one-provider
`RatingSource` filter/picker removed. Fork-only: `TmdbMovie`/`TmdbShow.vote_average`
(`stremio/src/addons_tmdb.rs`), the persisted `Enrichment.score`/`score_fetched` + `merge_tmdb_rating`
(`pmsshim/src/shim_store.rs`), its merge into addon-backed and synthetic detail rows and the
cached-row completeness gate (`pmsshim/src/shim_pms.rs`), the addon-supplied RT audience
(popcorn) reader and emission in the same file (its containers are lent whole by
`pmsshim/src/shim_facts.rs`), `rating_source()` accessors
(`plex/src/plex/nuvio.rs`), and the dead `settings.ratings.*` catalog entries
(`nuvio-locales/brand.json`). Upstream-owned edits, each carrying a `Fork Nuvio:` why-comment:
`data/src/metadata.rs` (`shown_ratings` returns all ratings; multi-provider pin),
`plex/src/plex/session.rs` (typed `rating_source`/`RatingSource` removed; a legacy key parses as
ignored opaque data, pinned), `screens/src/family.rs` + `screens/src/preferences.rs` +
`screens/src/preferences/picker.rs` + `screens/src/registry.rs` (picker kind, value, command,
field-list row and options removed), `src/app/preferences.rs` (write arm removed),
`src/dev/scenarios.rs` (`picker-ratings` boot target removed), and the screens test suites that
enumerated the picker (`settings_nav_structure_tests.rs`, `preferences_tests.rs`,
`preferences_text_fit_tests.rs`, plus a full-row painted pin in `detail/tests.rs`). On the next
merge these removals mostly reconcile toward upstream, which never had the picker; re-check that
no upstream change reintroduces a one-provider filter.

## Post-merge fork work: the profile / Who's watching audit fixes

Owner-approved: fix the account/profile audit findings (a stale-roster TV-PIN bypass, seated
profile deletion, slot-keyed local rows surviving deletion, an immortal forgot-PIN arm, a
snapshot-refresh lost wakeup, silent Settings write failures, a custom avatar URL that could
never be replaced by a catalog choice, and app sign-out never reaching the shim) and the
Settings > Profiles / Who's watching UI quality findings, as one separate commit. Fork-only:
the shim routes and account rules (`pmsshim/src/shim_account.rs`, `shim_pms.rs`, `shim_profiles.rs`,
`shim_store.rs`), the profile snapshot and write-outcome machinery
(`plex/src/plex/nuvio_profiles.rs`, including `tv_pin_allows`), the Settings page and the new
avatar picker page (`screens/src/settings_nuvio_profiles.rs`), the catalog strings
(`nuvio-locales/brand.json`) and the replay alphabet (`tests/fixtures/replay/ALPHABET.json`).
Upstream-owned edits, each carrying a `Fork Nuvio:` why-comment beside the edit:
`session/src/auth.rs` (the redb TV-PIN verifier OR-ed into `resumable`,
`may_reuse_seated_profile`, the unprotected-record writer and `offline_activation`),
`session/src/auth/owner/attempt.rs` (the dead-end BACK resume), `session/Cargo.toml`
(test-only dev-dependency on the store crate for the regression tests), `screens/src/profiles.rs`
(the pad decision, the lock badge, the marquee name and the measure-derived title),
`screens/src/family.rs` + `screens/src/settings.rs` + `screens/src/registry.rs` (the
`NuvioAvatarPicker` page variant, mount, heartbeat word and a11y census), and
`src/app/adapters/session.rs` (the erase worker signs the shim out once the upstream clear is
durable), `plex/src/plex/account.rs` (the profile-switch PIN is sent to the shim base as well as
to plex.tv — omitting it made every TV-locked slot reject its correct PIN), and `tests/run.py`
(the dev-route harness cases skip, rather than fail and retry,
when the local config's `PMS_HOST` is a hostname this host cannot pin by origin). On the next
merge, re-check that upstream's roster-cache predicates still consult the
verifier: the whole point of the fix is that two sources of truth must never again be read
one-at-a-time.

Gate results for this slice, on the tree that lands (targeted reruns of each failing gate, not
one end-to-end `make check` — three full runs were spent reaching this point, and the branch
results below are theirs): the full cargo branch **ok** (every workspace crate's unit suite,
including the new stale-roster regression test and the `NuvioAvatarPicker` a11y conformance);
`check-deps` all gates green; `check-module-layers`, `check-placeholders`,
`check-machine-shape`, `test_transition_arguments`, `test_check_machine_shape`,
`test_readonly_dependencies` and `test_readonly_generated` each green after the fixes they
forced (a dev-dependency across a layer boundary, a pure-projection impurity, an unaccounted
loading reference); `make check-nodef` clean. The one red test in the last full run,
`QuietTv.test_the_cli_exposes_panel_with_off_as_default`, is an artifact of editing
`tests/run.py` while that run's harness branch was executing (`inspect.getsource` slices by
stale line numbers); it passes standalone on the final tree, as does a direct probe of the new
skip channel (hostname config skips, dotted-quad config resolves). The dev-route harness scenes
that log `[FAIL] PMS_HOST ... canonical dotted quad` on this host are the same hostname config:
they now skip by design instead of failing and retrying. The ARM cross-build (`make`) links
clean on the same tree. `check-python-rest` then passed in full on this tree; the harness
branch was re-proven by its resolver-covering classes (`MockRouteSideReader`, the
`UriProductRunner` and `UriModeGrading` resolver tests, `QuietTv`) after the absent-define fix
above, rather than by re-running all 760 harness tests — the only branch not re-run wholesale,
and every class that touches the changed resolvers is green.

## Post-merge fork work: hero-first poster scheduling (cold detail art latency)

Owner-directed experiment: on a cold movie/show detail open the page paints at once but
backdrop, clearLogo, cast, trailer thumbnail and episode art pop in over seconds. Three
bounds in `rust-modules/src/app/adapters/poster.rs` (upstream-owned; every edit carries a
`Fork Nuvio:` why-comment) made the hero wait behind ordinary demand:

- The flat worker count becomes `worker_count(cores, mem)`: cores plus two, floored at
  four, capped at twelve, and capped at four under 1 GiB (this TV: four cores, ~1.2 GiB
  → six, the owner's call after measuring eight; a two-core set gets four). The recorded measurement (20 identities, 450–600 ms each,
  mostly the shim's upstream fetch) says the wait is socket reads, not decode CPU, and
  workers park on those reads; the pool also caps concurrent shim `/photo` upstream
  fetches. Workers stay niced below the frame thread and the main-thread upload budget
  (`ui/src/frame/budget.rs`) is untouched — that budget, not the worker count, is what
  admits frame-hitching GPU work.
- A `hero` tag on `Pslot`, stamped by `lookup_art` from the requesting site's verdict:
  `hero_request(path, w)` at the `tex::Source` probe/warm sites (a full-screen box
  `w >= 1280`, which also catches absolute-CDN backdrops, or a whole `art`/`clearLogo`
  path segment) and `true` outright at the logo twins. `next_wanted` ranks drawn hero >
  drawn ordinary > warming hero > warming ordinary, keeping the existing
  newest-frame/LRU order inside each tier.
- `DECODE_BACKLOG_MAX` 8 MiB → 24 MiB: 8 MiB was one 1920×1080 RGBA decode, so one hero
  backdrop landing paused every worker's next claim until its solo upload drained.
  `PREFETCH_OUTSTANDING_MAX` 1 → 4, so speculation uses the larger pool without ever
  outranking visible demand.

`docs/image-cache.md`'s worker/backlog/slot numbers updated to match (recorded here;
Markdown prose carries no inline marker). Host evidence: new tests
`hero_art_is_claimed_before_ordinary_drawn_demand`,
`hero_requests_name_backdrops_and_logos_only`,
`a_hero_probe_stamps_its_slot_and_an_ordinary_one_does_not` and
`worker_count_scales_with_the_set_over_the_measured_floor`,
the prefetch-bound and backlog tests re-based on the new constants; full app-crate suite
1668 passed; `make check-nodef`, `check-list-caps.py` and `check-module-layers.py` green.
Device fps/art-latency verification is the owner's TV test of the deployed build — no
device claim is made from host evidence.

## Post-merge fork work: remove the 1 MiB prebuffer gate

Owner-directed, from the stable device log: on a 4 MiB-piece torrent the
`resolve_open` prebuffer wait never reached 1 MiB (contiguous verified bytes
cannot advance until the whole piece lands), so every cold resolve burned the
full 10 s cap (`prebuffer cap after 10016ms, only 0KiB`) before serving the URL
and the probe/player then waited on the same piece. Fork-only
`stremio/src/torrentengine.rs` now opens the prebuffer session and returns the
loopback URL as soon as metadata is in; the probe-cache `skip_prebuffer` hint
and its plumbing in fork-only `pmsshim/src/shim_pms.rs` are removed. The gate
helpers (`PREBUFFER_BYTES`, `PREBUFFER_MAX_WAIT`, `wait_for_prebuffer`,
`prebuffer_met`, `PrebufferOutcome`) and their tests are deleted.
`ci/list-caps.ini` updated the `[stremio/src/torrentengine.rs::resolve_open]`
classification to drop the removed wait constant and keep the log-hash reason
(upstream-owned; recorded here per the caps rule). `docs/nuvio/{TORRENT-ENGINE,HANDOFF,PLAYBACK}.md` updated to match.
Host evidence: plx_stremio and plx_pmsshim tests plus `make check-nodef`.

## Post-merge fork work: restore the one-gate startup chain (1 MiB prebuffer) (superseded)

The `924ff0274` contract — click a torrent, the engine buffers 1 MiB, the
URL is served — had a bypass in practice (dev-set stable log, 2026-12-11:
`prebuffer skipped (same torrent)` on every restored resume). Fork-owned
`stremio/src/torrentengine.rs` now buffers on every resolve except a
same-hash retry (the probe-cache hint and the restored flag no longer
skip; the 10 s advisory cap is unchanged), and the Dec 15 seedpipe
prebuffer gate polls the session's own `prebuffer_status` until the
1 MiB is contiguous-ready before the URL is served. That prebuffer gate
is the only startup buffering the fork now owns: the second half of this
entry — the 3 s `PrimeProfile::Initial` gate this tree restored on
`feed_pump.rs` — was removed on the owner's direction, so a fresh
progressive load again issues Play at `loadCompleted` exactly as upstream
does and the player's startup prime is upstream's 700/300 ms accepted
depth. `docs/nuvio/TORRENT-ENGINE.md`'s
restored-skip sentence updated to match. Host evidence: plx_play_feed,
plx_stremio, plx_pmsshim and plx_media suites green; device verification
is the owner's TV test of the deployed build.

## Post-merge fork work: the startup gate and the stall-hold time release are removed

Owner-directed, to shrink the upstream merge surface: the old fork's
four-profile startup prime and the three-second progressive stall-hold
release are gone from this tree, and the player, the feed and the route
now take upstream's decisions.

Deleted (all fork-only, so no marker and no upstream conflict):
`play-feed/src/prime_profile.rs` (the policy table and rate sampler),
`playback-contract/src/prime_plan.rs` (the route facts it read), and
`play-feed/src/hold_resume.rs` (the time certificate on a progressive
hold). Upstream surfaces returned to upstream's text:
`play-feed/src/native_executor.rs` (`try_prime`'s gate term and the
Preview arm of `decoder_ready`, the rate sampler, `restart_seek_prime` at
a landing, `prepare_native_open`'s `prime_plan` parameter,
`ProgressiveRelease::Time`, and the `primed:` line's `rate=`/`profile=`
fields), `play-feed/src/feed_pump.rs` (`tick_load`'s `|| Initial` term,
so a fresh progressive load is immediate again), `play-feed/src/feed_state.rs`
(the four Engine fields and `restart_seek_prime`),
`playback-contract/src/feed.rs` (`OpenRequest.prime_plan` replaced by the
`preview` fact the trailer teardown needs), and
`media/src/player/route_start.rs` (the `PrimePlan` construction).
`ci/list-caps.ini` lost the three `prime_profile.rs` classifications with
their constants (upstream-owned; recorded here per the caps rule).

What that costs, stated plainly: a link slower than the file now holds
the progressive stall once, until a queue reaches its byte cap or the
stream ends, instead of releasing on three seconds of playable reserve.
On the fork's torrent sources that is a longer spinner on a slow swarm
than this tree shipped before. The `resolve_open` 1 MiB prebuffer wait was
later removed too (see the section above), leaving the streaming reads and
the player's own prime as the startup path.

Device verification is the owner's TV test of the deployed build.

## Post-merge fork work: dwell touch-probe (one network probe)

A detail read (never a listing read, never a play read) of a resumable torrent
whose decision verdict is already cached now touch-probes in the background
(`touch_remembered_torrent` in fork-only `pmsshim/src/shim_pms.rs`, beside the
warm, plus `ProbeCache::touch_for` in fork-only `pmsshim/src/shim_probe.rs`):
under a 20 s probe deadline it re-reads the container through the engine
loopback so the moov tail and head analyze window are resident in the engine
window before Play, and the player's own demux probe at click time reads local
bytes instead of waiting on swarm delivery. The upstream demuxer still probes
every play — only the byte source changes. Bounded: inflight-claimed per
content key, and the resolve itself is guarded (`sbengine::resolve_stream_guarded`
in fork-only `stremio/src/sbengine.rs`): if another torrent — or another file
of the same torrent — became active during the touch's metadata wait, the
resolve aborts at the `ACTIVE` lock without removing it, so a player switch
always wins; repeats are suppressed for 300 s only while its own stream stays
active (an engine stop clears the window and the next read re-touches, as does
a failed touch on its next read); a failed or aborted touch never replaces the
cached verdict. No upstream-owned source file is touched;
the one non-commentable edit is a classification section for the new bounds
in upstream-owned `ci/list-caps.ini`
(`[pmsshim/src/shim_pms.rs::touch_remembered_torrent]`, class `work`),
recorded here. The same amend re-keys two pre-existing sections of that file
to the renamed enclosing symbols (`resolve_with_sbengine` →
`resolve_with_sbengine_inner`, `remember` → `remember_inner`; reasons
unchanged — the 12-hex log truncations now live in the `_inner` bodies).
Host evidence: plx_pmsshim suite green including the
touch re-probe/claim pins and the guarded-remember pins in `plx_stremio`.
Device verification: the owner TV-tested the deployed pre-amend build
(working, faster; stable log shows `ff: open` at 8–31 ms with touch
window-warmed lines and no crashes); the guarded-resolve amend hardens the
click-during-resolve window that build's log never exercised, and the amended
build's re-verification is the owner's next TV test.

## Meta/enrichment caches: read-through retention, RAM caps raised to 1500

`MetaCache`/`EnrichCache` in fork-only `pmsshim/src/shim_store.rs` no longer
delete durable rows at the in-memory cap: boot loads only the newest rows
into RAM (400→1500 metas, 800→1500 enrichments, owner-directed), `get()`
reads a memory miss through from redb and republishes it, and the store's
50 MiB budget is now the disk retention policy for both tables.
`retain_providers` also scans durable-only rows so a removed addon's metas
cannot read back through; a generation counter bumped by purges stops an
in-flight `get()` snapshot from republishing a purged row, and expired or
undecodable durable rows are deleted only when the stored bytes still match
the ones read. Series episode lists revalidate in the background on every
series open (cached row paints immediately; a landed refresh bumps a
dedicated generation the app polls to re-read an open detail page in place);
the app-side wiring rides the existing account-generation poll shape in
upstream-owned `src/app/run.rs` (Fork Nuvio-marked at the due decision and
loop branch), `src/app/mod.rs` (`meta_gen_seen` field) and `src/app/boot.rs`
(baseline + init), with the accessor in fork-only `src/app/nuvio.rs`. The
non-commentable edit is in upstream-owned
`ci/list-caps.ini`: the `[pmsshim/src/shim_store.rs::META_ROWS]` and
`[pmsshim/src/shim_store.rs::ENRICH_ROWS]` reasons (class `work`, keys
unchanged) now say eviction costs a redb read plus parse, not a refetch.
No commit hash here by design — this entry describes the current tree; the
exact commit is recoverable from `git log`.

## Post-merge fork work: a stop retires the presented-frame facts (the blank resolve)

Owner-reported on the stable install: every feature play or resume showed a
blank panel for the resolve's whole duration, then "Buffering…", then
playback — where a trailer preview still showed "Preparing… → Buffering…".
Cause, from the stable log and the code: the HUD's busy divide
(`src/app/player_presentation.rs`) reads `reported_frame` from the session's
`AttemptView`, which is reset only by `begin_attempt_view` at the next
*physical* start. A logical stop deliberately leaves the last attempt's
evidence standing for the next report tick, so a feature play started right
after a presented frame (the detail page's trailer preview, a previous
movie) found `reported_frame = Some(true)` throughout its resolve and drew
the bare transport spinner instead of the "Preparing…" read-out. A trailer
starting from a clean view was unaffected, which is why it looked normal.

The edit is in upstream-owned `media/src/player/route_start.rs`, Fork
Nuvio-marked at both sites: `mark_attempt_stopped` (engine-less stop) now
clears `reported_frame`/`seen_frame` beside `started`/`ended`, and the live
teardown's terminal facts clear them on a real stop only (`!for_reload` — a
seek's reload keeps its frame facts, so the seek HUD keeps the transport
spinner over the frozen playhead). Report evidence (position, duration,
failure) is retained at both sites; suspend rides the reload arm and is
unchanged. Two pins: `logical_stop_retains_failure_evidence_until_next_attempt`
extended in the same file (engine-less path; presented-frame facts ingested
before the stop must read `None` after it, position retained — red before
the fix), and `a_live_stop_retires_frame_facts_but_a_suspend_keeps_them` in
`media/src/player/pump.rs` over the host-sink rig (live path; mutation-checked:
disabling the live clearing turns it red). `plx_media` full suite green and
`make check-nodef` clean on this tree; the caption itself is device-visible
only, so the owner's next play is the visual check.

## Post-merge fork work: play-start torrent sweep; detail pages dial only, never pull

Owner-reported regression on the stable log: resume torrent movie 1 →
playback → leave player → resume movie 2 → in the middle of Preparing
movie 2, movie 1's torrent was still pulling. Cause: the previous torrent's
release lived in `remember` (only the previously ACTIVE hash, only after
the new metadata landed), while detail-read warms and the dwell touch-probe
opened swarms `remember` cannot see. Two fork-only fixes (the touched trees
`stremio/`, `pmsshim/` and the two docs are fork-only; no inline `Fork
Nuvio:` markers apply): a play resolve now sweeps every other tracked open
torrent at its head (`sweep_others`, with `ACTIVE` cleared if it named a
swept torrent, so no cached engine URL outlives its torrent), and the dwell
touch-probe is removed outright — a detail page warms (dials) only, never
pulls, and its leading-stream pre-probe now skips torrent markers too.
Pins: `a_play_resolve_releases_every_other_open_torrent_at_its_head`
(in `stremio`) and `a_detail_read_warms_the_resume_swarm_but_never_pulls`
(in `pmsshim`). The non-commentable edit is in upstream-owned
`ci/list-caps.ini`: `[stremio/src/sbengine.rs::remember_inner]` re-keyed to
`[stremio/src/sbengine.rs::remember]` (same `min(12)` log truncation, now
in `remember`), `[stremio/src/sbengine.rs::sweep_others]` added (the sweep's
per-torrent log truncation), and `[pmsshim/src/shim_pms.rs::touch_remembered_torrent]`
deleted with the touch. No commit hash here by design — this entry describes
the current tree; the exact commit is recoverable from `git log`.

## Gate results on the merged tree

## Gate results on the merged tree

- `make check` on `aef198b7a` — the tree that fixed the plan worker's stack: **156 steps, all ok**
  (911 s cpu, 417 s wall; cargo 599 s, python 418 s, rest 418 s, harness 377 s). The tree that lands
  differs from it only by `bde1fcb51`: a window-title constant, a comment and this document.
- After that commit, the crate that owns the changed title assertion: `plx_platform_webos` 72
  passed, 0 failed. A full `make check` was not re-run for a string constant, a comment and
  Markdown, and that is the limit of this evidence.
- Per-crate suites on the tree named above: app crate hostsim 1982/0, `plx_screens` 2682/0,
  `plx_plex` 942/0, `plx_play_feed` 444/0.
- ARM cross-build `FLAVOR=stable RELEASE=1`: links and deploys; the binary on the television is
  `51325b80c9fc…`, verified byte-identical against the host build, with the shipping feature set
  (`--no-default-features --features play-uri,play-feed`).
- Scene `sc-s15-trailer-dash` on the host: red on the unfixed `dash.rs`
  (`track open failed: Local`), green with the fix.
- `python3 tools/fork-file-owner.py --audit`: no misplaced markers.
- **Not run**: `fw-compat-reviewer` and `doc-claim-auditor` (both required before a PUSH; this
  landing is local), and `make check-nodef` — the ARM release build above compiles the same
  feature set on the real target.

## Still open before this work is called shipped

- **S15 is not run by CI.** `tests/nuvio-fork-scenes.json` is driven by the manual host loop
  (`tools/nuvio-sim-scenes.py --scenes tests/nuvio-fork-scenes.json`), and no workflow runs it, so a
  tightened pin there is a reader's and a maintainer's check, not a merge gate. The trailer
  regression this merge shipped would still have passed `make check`.
- **The `RELEASE` feature set is only exercised by an ARM release build and a device run.** Both
  regressions this merge shipped were invisible to the host gates for that reason: `make check`
  builds the test profile with `devtriggers` (so the credential scoping kept its loopback
  allowance) and no workflow runs the fork scenes at all.
- **Frame rate and the video plane were not measured.** Trailer playback and direct-play playback
  were verified on the television from this tree, but a host or `route=player` log is not a
  smoothness result; use `ARM_PROFILE=release` and the owner-run `nuvio-tv-loop` for any frame-rate
  claim.
- **No PR was opened**, so no `make build-bench` before/after table exists for the `Makefile`,
  `Cargo.toml`, lockfile and workflow changes this merge carries. One is required if this lands as
  a PR rather than the product branch's own squash.

## Post-merge fork work: Audio Conversion setting and the AC-3 encode lane

Settings > Playback gains **Audio Conversion** (PCM Stereo | AC-3 5.1), directly below Dolby
Vision, and with AC-3 5.1 picked a surround DTS/TrueHD/Opus track at 48 kHz that the app would
decode anyway is encoded to AC-3 5.1 on the TV instead of downmixed to stereo PCM (the fork's
substitute for upstream Auto's server conversion; the shim has no transcoder). The shim's
initial pick also prefers a native track over an app-converted default. Upstream-owned files
edited, each beside a `Fork Nuvio:` marker (the behaviour must be re-applied here on merge):

- `rust-modules/plex/src/plex/session/playback_options.rs` — the `AudioConversion` type.
- `rust-modules/plex/src/plex/session/prefs.rs` — `Preferences::audio_conversion` field, its
  soft-parse, the `AudioConversionPref` row and its descriptor.
- `rust-modules/plex/src/plex/session/prefs/profile_prefs.rs` — the per-profile field, row
  registration and `fill_absent` copy.
- `rust-modules/plex/src/plex/session.rs` — re-exports of the type and marker.
- `rust-modules/media/src/route/prefs.rs` — packed/live cell, `LiveRow`, `Choice` variant,
  getters.
- `rust-modules/media/src/route/plan.rs` — `ResolveEnv::audio_conversion` snapshot and the
  `Plan` carry (five literal sites).
- `rust-modules/media/src/route/decision.rs` — `PlaybackSession::audio_conversion` snapshot
  (+ `RetryContext` carry, `publication()` copy, IDLE), `stream_ac3_encode` gate,
  `stream_pcm` suppression, `audio_decoded_in_app` exclusion, and the new gate test.
- `rust-modules/media/src/player/feed_open.rs` — the capture rewrites the Load codec to `ac3`
  and sets the open's `ac3_encode` on the lane.
- `rust-modules/playback-contract/src/feed.rs` — `OpenStream::ac3_encode`.
- `rust-modules/play-feed/src/open.rs` — `PhysicalOpen::ac3_encode` carry.
- `rust-modules/play-feed/src/native_executor.rs` — `set_ac3_encode` beside `set_pcm_out`
  (never at a playback speed).
- `rust-modules/play-feed/src/ff.rs` — the demuxer's `AC3_ENCODE` gate (app-decode filter,
  native-DTS exclusion, `open_ac3` open, encoder flush at EOF, no PCM batcher/reframe).
- `rust-modules/play-feed/src/ff_pcm.rs` — `PcmDecoder::open_ac3`, `Ac3Enc` (parameters-seeded
  encoder context, 1536-sample accumulator, remap coefficients), layout mapping + tests.
- `rust-modules/play-feed/src/lib.rs` — `set_ac3_encode` export.
- `rust-modules/media-codecs/src/ffi.rs` — `OFF_ACODEC_*` context offsets (proven below).
- `rust-modules/screens/src/preferences.rs` — the picker row below Dolby Vision (stable key
  22, a11y id, options/readout/save arms); `preferences/picker.rs` (local-save arm);
  `family.rs` (`PickerKind::AudioConversion` + parent).
- `rust-modules/src/app/preferences.rs` — the `Choice::AudioConversion` write-door arm.
- `ci/build-ffmpeg.sh` — `--enable-encoder=ac3` for every build (the native encoder, inside
  the existing LGPL libavcodec; the dev-only `mpeg1video` gate is unchanged).
- `ci/ffabi-assert.c` — `OFF_ACODEC_*` asserts on both pointer widths.
- `ci/list-caps.ini` — two `format` classifications for the new encode lane's cap-shaped sites
  (`ac3_channel_names` truncate, `send_block` slice); the file's own header is the record.

Non-commentable edits recorded here instead: `nuvio-locales/brand.json` gains four `add` keys
(`settings.playback.audio_conversion[.copy|.pcm_stereo|.ac3_surround]`, all fourteen languages,
English except the title's es/be/ru/pl) for the row above. Test-file census updates ride along
in the same files (`prefs_tests`, `profile_prefs_tests`, `preferences_tests`,
`decision_resolve_route_tests`, `decision_version_tests`, `ff_pcm_decode_tests`,
`pmsshim/src/shim_pms.rs` fixtures), each beside its edit.

Offsets were proven, not assumed: an offsetof probe compiled against the vendored headers for
host 64-bit and for ARM32 (NDK cross gcc, read back from the object), then the `ffabi-assert.c`
table above compiled clean at both widths (host cc against `vendor/ffmpeg-prefix-host`, cross
cc against the cache ARM build tree — the vendor ARM prefix is a trimmed staging with no
`avformat.h`). The encoder steps (parameters seeding, time_base/sample_fmt/sample_rate/bit_rate/
layout pokes, frame_size 1536 gate, initial_padding 256, packet pts = frame pts − padding) were
exercised against the rebuilt bundled host libraries by a C harness using the same numeric
offsets; the Rust roundtrip test (`a_dts_51_encodes_to_ac3_51_through_the_bundled_encoder`)
runs under `make check-ffmpeg`, whose staging is macOS-only — on this Linux host every
`ff::pcm_decode_tests` case fails identically at the dynlib loader, pre-existing and unrelated.
**Device-tested by the owner 2026-12-12** (debug deploy from this tree, 7500PSC): a TrueHD
track with the pick on took the lane — event log shows `start_bufferfeed: app AC-3 encode on`,
`ff: truehd -> AC-3 encode on`, `ff: ac3 encoder open (delay 256 samples)` — and played
through; the owner reports it works. No AVR format readout or lip-sync measurement was
recorded, and the DTS-HD MA core-shape path (lazy encoder init from the decoded core frame)
has not had a device run. The lane defaults off (PCM Stereo), so no behaviour changes until a
viewer picks AC-3 5.1. Deliberately NOT done: `ui_preferences` in
`src/app/bootstrap.rs` does not capture `audio_conversion` (its 13-field census `SHAPE` would
have to bump and every committed replay recording would refuse; the field serializes absent at
the default, so old recordings still validate). Consequence, accepted for this slice: no
recording/replay can capture `Ac3Surround`, so the lane has no replay coverage until someone
re-records on the simulator with the bumped shape.

## Post-merge fork work: a profile rename/avatar applies without a restart

Settings > Who's watching? writes landed (the account held the new name/avatar, a restart
proved it) but nothing in the running app showed them: the Settings page reloaded its form on
the snapshot tick without presenting a frame, and every other surface reads display identity
from records built at sign-in/switch time — the session's persisted tiles/seated user and the
owner-published profile behind the chip — which no profile save ever refreshed. Three fork
mechanisms now close it, each riding an existing door: the page and avatar picker invalidate
on a landed generation (the root page's landing rule); the profiles snapshot refresh mirrors
its rows into the persisted session records through the queued session update (display fields
only — identity, tokens and the owner-set lock flag are untouched, and an empty fetch syncs
nothing); the chip and the account menu header overlay the seated slot's snapshot row for
display, since the owner-published profile only the session owner may republish. Upstream-owned
files edited, each beside a `Fork Nuvio:` marker (re-apply on merge):

- `rust-modules/src/app/chrome.rs` — `ChromeSnapshot::profiles_generation` watch beside
  `session_watch`; in `refresh_with_profile`'s profile branch the seated slot's snapshot
  name/thumb overlay (identity/credentials stay the published record's).
- `rust-modules/screens/src/account_menu.rs` — the same name overlay in `AccountMenuScreen::build`
  (the menu's logical header string, rebuilt on the visible-session landing the sync raises;
  the drawn head is dropped when it repeats the chip, so the visible surface is the chip).

Fork-only files in the same slice (no marker, no merge surface):
`plex/src/plex/nuvio_profiles.rs` (`profile_for_uuid`, `with_profile_tiles` +
`sync_session_tiles` on the refresh publish, `publish_for_test` seam) and
`screens/src/settings_nuvio_profiles.rs` (the two tick invalidations).

## Post-merge fork work: Share main addons applies (and un-applies) in place

Toggling *Share main addons* on a secondary profile saved account-side but re-resolved
nothing in the running app: the profiles push never reloaded the seated profile, the manual
Sync and boot fingerprint probes reloaded profile 1 (`load_profile(None)` resolves the first
profile) instead of the seated one and re-stamped the fingerprint with the main set, and an
explicit load resolving an empty set installed nothing — so the borrowed set and its
catalogues stayed live after turning share off, until a restart plus a fresh pick
re-resolved the profile. Now the save route, after the push lands, checks the seated
resolution off the request path against the fingerprint the last install remembered and
reloads the seated profile when it moved (renames/avatars fingerprint identically and
reload nothing; the check must not run inline — sequential backend reads held the 200 past
the app's transfer cutoff and a landed save reported as failed); the boot probe and Sync
reload the seated profile through `Account::reload_seated_profile`; and an explicit load
installs even an empty resolved set (the implicit first load keeps the boot set standing,
as before). The profile-load worker's seat (`seat_loaded_prefs`) takes the locks in the
prefs save's order — write lock first, then library held across the seat's
recheck/publish/persist, both dropped before the manifest fetch — where the old order
(library held into the write lock, write lock held across the fetch) deadlocked
same-profile reloads against prefs saves; the host test
`a_profile_seat_and_a_prefs_save_cannot_deadlock_on_lock_order` was observed hanging on the
extracted old order (RED) and pins the fix. The fingerprint stamp lands only after the sink
reports its durable persist succeeded, so a failed file write cannot bless a borrowed
durable set past the next boot probe. All fork-only files, no upstream surface:
`pmsshim/src/shim_account.rs` (`reload_seated_profile`, the `explicit` install rule,
`seat_loaded_prefs`), `pmsshim/src/shim_pms.rs` (`resolution_moved` + the route's async
stored-fingerprint check), `src/app/nuvio.rs` and `src/app/nuvio_addons.rs` (the two
probe/sync callers).

## Post-merge fork work: fast torrent resume (restored gate skip, resume seek floors)

A torrent resume took 5-10 s to first picture on the dev set despite a cached probe and a
restored swarm: the resolve prebuffer gate waited on head-of-file downloads a resume never
plays. A restored swarm skipped the prebuffer gate entirely (and the gate was later removed for
every torrent; see the removal entry above). The Resume prime profile this entry also restored is
gone again with the startup gate (see the removal entry above), so a cold resume primes at
upstream's 700/300 ms accepted floors like any other first play. The Rust files are fork-only (no
`Fork Nuvio:` markers — they never meet upstream). Documented in `TORRENT-ENGINE.md` §5 and
`PLAYBACK.md` (Startup prime).

## Post-merge fork work: the focus warm is removed

Fork work layered on the merge, owner-directed: the Home focus warm (a 750 ms dwell emitting
`MetadataCmd::Warm`, executed as one background shim metadata GET before OK) is deleted
entirely, because the detail open no longer needs the head start — the persisted 30-day
meta/enrichment caches, the parallel `fetch_full` legs, the zero-wait stream slot and the
meta/TMDB single-flights carry a cold open inside its ≤800 ms on-device target without it
(`DETAIL-LATENCY.md`). Deleted: `WarmDwell`/`WARM_DWELL_MS` and its emission site, field and
four tests in `screens/src/home/mod.rs` (plus the unhashed `warm` pattern in the canon
destructure, which changes no replay hash); the `Warm` variant and its inert arms in
`data/src/stores/metadata.rs` and `data/src/metadata.rs` (and `warm_detail_get`); `WarmDedup`,
its tests, the retained field/initializer, `warm_detail` and the `app_effect` pre-check in
`src/app/bridge.rs`; and `launch_detail_warm` in `src/app/adapters/stores.rs`. The shim
single-flights stay (concurrent detail reads still share them); only their comments, which
named the focus prefetch as the second caller, are reworded — and the same sweep drops the
old "dwell probe" name for the hero warm tier in `adapters/poster.rs` and `detail/mod.rs`,
whose actor was Home's dwell-time backdrop probe (its one live caller is now the
return-to-Home re-probe). All five touched code files are
upstream-owned, so this is a pure subtraction from the fork diff: measured against
`upstream/main` at removal time, `data/src/stores/metadata.rs` becomes byte-identical to
upstream (its whole fork diff was the warm), and the fork insertion counts fall in
`home/mod.rs` (351→230), `bridge.rs` (262→177), `adapters/stores.rs` (42→10) and
`data/src/metadata.rs` (343→330) — every other fork hunk in those files is untouched, and
`ci/ports.ini` needs no change (`adapters/stores.rs` keeps its other wall-clock site).
Documented in `ARCHITECTURE.md` (the focus-warm section is gone) and `DETAIL-LATENCY.md`
(stage 1C and its log line removed; the dated November device runs kept as history).

## Post-merge fork work: the per-frame preview-landing log spam

Fork work layered on the merge, found in the stable install's event log
(thousands of `preview: landing discarded phase=Idle` lines per sitting):
`preview::expects_landing()` logs every refusal, and the theme-music sync — which runs every
frame — asked it as a plain predicate, so idle browsing wrote one discard line per frame
although no landing existed to discard. The fix adds the silent poll the sibling
`landing_held()` already establishes (`preview::expecting_landing()` in
`media/src/player/preview.rs`, marked) and points `app/theme_music.rs` at it (marked); the
logging face keeps its one true caller, the run loop's stale-landing discard in
`app/run.rs`. Both files are upstream-owned; the behaviour change is confined to the log.

## Post-merge fork work: the age-gate trailer search fallback

YouTube's anonymous age gate is permanent per id (every client identity answers
`LOGIN_REQUIRED`), so a title whose whole metadata trailer list is red-band used to have nothing to
play. When the resolve walk refuses every metadata candidate the shim searches YouTube for the
title through the existing Node child (`{"search": ...}`, one `youtubei/v1/search`), ranks the
answer for what each hit is, and walks those ids through the same block map, decipher cache,
quality scan and publish gate. Details and device evidence: `docs/nuvio/TRAILERS.md` §1 and §8.

Every touched code path is fork-owned (`pmsshim/` and `js-service/`), so the edits carry plain
why-comments and no `Fork Nuvio:` marker. The two upstream-owned surfaces this slice touches are
non-commentable: `ci/list-caps.ini` gains the `search_candidates` section recorded above, and
`tests/nuvio-fork-scenes.json`'s "behaviors with no host scenario" gains the fallback's entry. The
new shim state (`substitutes`, `played`, `claimed`, `searches`) is bounded with one-entry eviction
and the search seam answers `Option`: `None` is a transport failure (uncached, retried), `Some(empty)`
is an answer with nothing (cached for 60 s). `TrailerResolver::search` therefore returns
`Option<Vec<SearchHit>>`; the test fakes in `shim_pms.rs` were updated with it.

## Post-merge fork work: embedded-reference sidecar subtitle auto-sync

Fork work layered on the merge: an addon/sidecar subtitle whose timings are off can be aligned
once against the file's own embedded text subtitle cues, with no extra container read, network
request or decoding — the main demuxer already observes every embedded text track, so those cue
timespans are collected and the sidecar's ASS cue spans are matched with `alass-core`'s cheapest
constant-shift mode (`align_nosplit`). No embedded text track (or too few cues yet) is a no-op, so
the sidecar draws exactly as before. The applied shift is written into the player's subtitle
timing offset (`player::subtitle_offset_ms`), so the in-player Timing menu displays the automatic
value and the viewer's adjustment composes on top of it. The follow-up drift slice adds a bounded
linear playback-rate correction (`rate_ppm`/`anchor_ms`, ±10%) tried when the constant shift fails
its confidence gate; the complete snapshot is queued by the worker, drained on the app frame loop
and persisted on the item's `SubtitleOffsetEntry` (optional zero-skipped fields), so resume and
retry restore it. A nonzero manual offset or rate suppresses auto-sync; changing to another
sidecar re-arms alignment from the retained reference cues. Full contract and thresholds:
`PLAYBACK.md` (Subtitles).

- Fork-only file (no marker): `rust-modules/media/src/player/subsync.rs` (reference collection,
  bounded recent window, worker, confidence validation, timing-offset publish, tests).
- Upstream-owned files edited, each beside a `Fork Nuvio:` marker: `rust-modules/media/Cargo.toml`
  (`alass-core = "2.0.0"`), `rust-modules/media/src/player/mod.rs` (module declaration and the
  timing-offset doc note), `rust-modules/media/src/player/sidecar.rs` (cue timing parsed once on
  the fetch worker and selection/loaded/deselect/reset hooks), `rust-modules/media/src/player/demux_session.rs`
  (`emit` feeds text cue timings to the reference store).
- Non-commentable fork edits recorded here: `rust-modules/Cargo.lock` (adds `alass-core`),
  `ci/third-party-crates.json` (new `gpl` group row for `alass-core`, GPL-3.0 declared / source
  headers GPL-3.0-or-later, copyright 2017 kaegi, shipping), `THIRD-PARTY-NOTICES.md` (§2.4 GPL
  group alongside the generated tables), `ci/list-caps.ini` (the `ass_time_ms` timestamp-digit
  section, class `not-a-list`).

## Post-merge fork work: instruction-surface hygiene

Two upstream-owned instruction surfaces change, each carrying a `Fork Nuvio:` marker:
`AGENTS.md` gains a one-line HTML-comment pointer to `docs/nuvio/AGENTS.md` at the top, because
root `AGENTS.md` is what the harnesses auto-load (via `CLAUDE.md`) and the fork override was not
referenced from anything they read; `ci/check-python-steps.txt` names the new gate below. The gate
itself is fork-owned: `ci/test_fork_file_owner.py` runs `tools/fork-file-owner.py --audit` (the
`Fork Nuvio:` placement rule was prose with a checker nobody ran) on throwaway repositories and,
where this checkout has an `upstream/main` ref, on the real tree; the tool now enumerates tracked
and untracked non-ignored files instead of shelling out to `rg`, and refuses with exit 2 when no
`upstream/main` ref exists rather than flagging every marker. The wider scan immediately caught
three misplaced markers in fork-only `.github/workflows/build-ipk.yml`, which `rg` had skipped as
hidden; they are plain why-comments now. `docs/nuvio/AGENTS.md` drops its
repeated `make check` loop bullet, its restated root TV-lock sentence and the duplicated
`check-scenes` detail (pointing at the Makefile target and scene file instead); `PMSSHIM.md`
cites `docs/nuvio/AGENTS.md` by section name instead of line numbers that the prune moves.

## Post-merge fork work: Nuvio collection pages (viewer slice 3)

Fork work layered on the merge (design `docs/nuvio/COLLECTIONS.md`): slices 1–2 landed the
canonical model, sync RPCs, durable redb row and shim addon/folder service (all fork-owned); this
slice adds the folder page. The data layer has a Sans-IO `collection_folders` model and store,
`PmsMovie`/`Metadata` carry folder presentation fields, and the shim's collection hub rows survive
Home projection. The app wires a `CollectionFolders` store ordinal, a typed job runner, a
Bridge-owned pump and a folder screen (`screens::nuvio_collections`) with `TABBED_GRID`, `ROWS`,
`FOLLOW_LAYOUT`, All-tab merge, paging/error isolation, shared `Stack` cards and a11y ids. Upstream
host fixtures include `tests/fixtures/nuvio-collections-sim.json` and three host scenes in
`tests/nuvio-fork-scenes.json` (S28).

- Fork-only files (no `Fork Nuvio:` marker): `rust-modules/data/src/collection_folders.rs`,
  `rust-modules/data/src/stores/collection_folders.rs`,
  `rust-modules/screens/src/nuvio_collections.rs`, `rust-modules/plex/src/plex/nuvio.rs`,
  `rust-modules/pmsshim/src/shim_collections.rs`, `rust-modules/src/app/nuvio.rs`,
  `rust-modules/src/app/nuvio/nuvio_debug.rs` (the `nuviocollections` dev trigger).
- Upstream-owned surfaces edited, each beside a `Fork Nuvio:` why-comment:
  `rust-modules/data/src/lib.rs`, `rust-modules/data/src/pms.rs`,
  `rust-modules/data/src/pms/initial.rs`, `rust-modules/data/src/pms/record.rs`,
  `rust-modules/data/src/pms_catalog_commit_tests.rs`, `rust-modules/data/src/stores/mod.rs`,
  `rust-modules/plex/src/plex/models.rs`, `rust-modules/screens/src/home/mod.rs`,
  `rust-modules/screens/src/item_menu.rs`, `rust-modules/screens/src/lib.rs`,
  `rust-modules/screens/src/registry.rs`, `rust-modules/screens/src/registry/tile_facts.rs`,
  `rust-modules/src/app/adapters/stores.rs`, `rust-modules/src/app/bridge.rs`,
  `rust-modules/src/app/input.rs`, `rust-modules/src/app/recorder.rs`,
  `rust-modules/src/app/run.rs`.
- Non-commentable fork edit recorded here: `tests/fixtures/replay/ALPHABET.json` adds the
  `nuvio-folder` namespace to the a11y id grammar (the folder screen's route word and ids).

## Post-merge fork work: foreground cloud refresh and trailer timing

Fork work layered on the merge (2026-12-21):

- **Foreground account refresh.** `DidForeground` calls `nuvio::refresh_account_cloud()` ->
  `Shim::refresh_account_cloud`, which forces `pull_account_watch` past its 15-minute TTL and starts
  `Account::revalidate_saved_library` (background My List pull preserving painted rows; a changed
  serialized row set bumps `content_generation`, and the app re-reads an open Watchlist page).
  Files: `pmsshim/src/shim_pms.rs`, `pmsshim/src/shim_account.rs`, fork-only
  `src/app/nuvio.rs`, and upstream-owned `src/app/run.rs` (marked).
- **Trailer latency fields.** `pmsshim/src/shim_trailer.rs` logs `search_ms`/`press_ms`/`fallback_ms`/
  `walk_ms` on the title-search and pressed-tile paths so a later TV run can measure the age-gate
  fallback; the set's latency remains unmeasured (`TRAILERS.md` §8).


## Post-merge fork work: Nuvio collection folder cards and motion (viewer slice 4)

Fork work layered on the merge (design `docs/nuvio/COLLECTIONS.md`): shim artwork routes and caps,
folder-card shapes/precedence/fallback/logo/glow, Home folder cards and hero-pool inclusion, the
bounded focus-GIF decoder/cache on the poster worker, and strict collections import caps.

- Fork-only files (no `Fork Nuvio:` marker): `rust-modules/ui/src/folder_card.rs`,
  `rust-modules/src/app/adapters/poster/focus_gif.rs`, and the existing fork-owned
  `pmsshim/src/shim_collections.rs`, `pmsshim/src/shim_pms.rs`, `stremio/src/collections.rs`,
  `stremio/src/nuvio.rs`, `screens/src/nuvio_collections.rs`, plus `docs/nuvio/COLLECTIONS.md`.
- Upstream-owned surfaces edited, each beside a `Fork Nuvio:` why-comment:
  `ci/list-caps.ini`, `rust-modules/Cargo.toml`, `rust-modules/data/src/pms.rs`,
  `rust-modules/data/src/pms_hero_pool_tests.rs`, `rust-modules/plex/src/plex/artwork.rs`,
  `rust-modules/screens/src/home/mod.rs`, `rust-modules/screens/src/home/tests.rs`,
  `rust-modules/screens/src/registry/captions.rs`, `rust-modules/screens/src/registry/tile_facts.rs`,
  `rust-modules/src/app/adapters/poster.rs`, `rust-modules/ui/src/card_motion.rs`,
  `rust-modules/ui/src/card_row.rs`, `rust-modules/ui/src/cards/sample_row.rs`,
  `rust-modules/ui/src/lib.rs`, `rust-modules/ui/src/tex.rs`, `rust-modules/ui/src/widgets.rs`.
- Non-commentable fork edit recorded here: `rust-modules/Cargo.lock` (generated lockfile) adds the
  `gif` feature's `color_quant`, `gif`, `weezl` dependencies used by `image` for focus GIFs.
- Fork-only fixtures/scenes: `tests/fixtures/nuvio-collections-sim.json` gains data-URL art/GIF
  cases and `tests/nuvio-fork-scenes.json` adds the `fork-collections-focus-art` host scene.
- TV verification (2026-12-22, owner-approved `make FLAVOR=debug ARM_PROFILE=release deploy` on
  `com.nuvionative.app.debug`): six panel captures show the four-frame focus GIF cycling on a
  focused Home folder card while the unfocused card keeps its static cover; the focused square
  card is lifted with a lit rim; the D-pad reaches the collection shelves; and
  `bench collections-focus` PASS is report-only on route `home` (`loop robust_min=53`, `fps
  median=54`, walk legs worst 26.4/32.5 ms). Runbook and evidence: `docs/nuvio/TV-LOOP.md` and
  `docs/nuvio/COLLECTIONS.md` §8; scene in `tests/nuvio-tv-collections-scenes.json`.
- Owner deferral (2026-12-22): slice 7 (hero video) is not being implemented now; `heroVideoUrl`
  stays stored only and the hero keeps static art (`docs/nuvio/COLLECTIONS.md` §§6, 8, 9).

## Post-merge fork work: Nuvio collection TMDB provider (slice 5)

Fork work layered on the merge (design `docs/nuvio/COLLECTIONS.md`): real TMDB source resolution
for collection folders and the editor's TMDB metadata/search endpoints. The TMDB client gains
`/list/{id}`, `/collection/{id}?language`, `/person/{id}/combined_credits?language`,
`/discover/{movie|tv}`, `/company/{id}`, `/network/{id}`, `/search/{company|collection|keyword}`,
`/genre/{movie|tv}/list` and `/person/{id}?language` calls plus the wire types and a fixed-endpoint
constructor for hermetic tests. Pure helpers in `plx_stremio::collections` own the official
sort/filter/preview mapping, ID parsing and TMDB language normalisation (per-profile setting from
the preserved profile-settings keys). The shim resolves each TMDB source with per-source error
isolation and language-keyed page cache; `tmdb:<id>` collection items map to the shim's existing
synthetic TMDB ratingKeys so Detail/Play/watch state use the ordinary flow. The local TMDB fixture
gains the new endpoints and two fork host scenes drive a TMDB-only trimmed mali-king folder.

- Fork-only files (no `Fork Nuvio:` marker): `rust-modules/stremio/src/addons_tmdb.rs`,
  `rust-modules/stremio/src/collections.rs`, `rust-modules/pmsshim/src/shim_collections.rs`,
  `rust-modules/pmsshim/src/shim_pms.rs`, `rust-modules/pmsshim/src/shim_account.rs`,
  `tools/nuvio-tmdb-fixture.py`, `tests/fixtures/nuvio-collections-tmdb-sim.json`,
  `rust-modules/stremio/tests/fixtures/tmdb_*.json`, `docs/nuvio/TMDB.md`,
  `rust-modules/stremio/tests/fixtures/README.md`, `docs/nuvio/SIM-LOOP.md`.
- Fork-only scenes updated/added: `tests/nuvio-fork-scenes.json` adds `fork-collections-tmdb` and
  `fork-collections-tmdb-detail` (local TMDB fixture, `local_tmdb: true`).
- No upstream-owned source surfaces were edited by this slice.

## Post-merge fork work: Nuvio collection Trakt provider (slice 6)

Fork work layered on the merge (design `docs/nuvio/COLLECTIONS.md`, contract `docs/nuvio/TRAKT.md`):
public-list Trakt source resolution for collection folders plus the editor's list metadata,
search, trending and popular lookups. `plx_stremio::trakt` adds the anonymous public client
(`trakt-api-key` + `trakt-api-version: 2`, no OAuth), wire types, image URL normalization, paging
from `X-Pagination-Page-Count`, fixed-endpoint constructor, redacted `Debug` and runtime-env-first
`TRAKT_CLIENT_ID`/`TRAKT_API_BASE`/`TRAKT_IMAGE_BASE` config. Pure helpers in
`plx_stremio::collections` build the 50-per-page `/lists/{id}/items/{movie|show}` request, parse
list inputs, map previews with the official id/image fallback rules and dedup; the shim resolves
Trakt pages with per-source isolation and maps 401/403/404/429/unconfigured to the official
strings. The shared HTTP seam gains a final-response-header capture path
(`plx_net::net::request_result_with_headers` over the existing single request path and bounded
header callback; `addon_http::request_status_with_headers`) so pagination headers are available
without changing `Resp` for existing callers. `tools/nuvio-trakt-fixture.py` and two host scenes
drive the resolver on loopback; recorded anonymous Trakt responses back the unit tests.

- Fork-only files (no `Fork Nuvio:` marker): `rust-modules/stremio/src/trakt.rs`,
  `rust-modules/stremio/src/addon_http.rs`, `rust-modules/stremio/src/collections.rs`,
  `rust-modules/stremio/src/lib.rs`, `rust-modules/pmsshim/src/shim_collections.rs`,
  `rust-modules/stremio/tests/fixtures/trakt_*.json`,
  `rust-modules/stremio/tests/fixtures/README.md`, `tools/nuvio-trakt-fixture.py`,
  `tools/nuvio-sim.py`, `tools/nuvio-sim-scenes.py`,
  `tests/fixtures/nuvio-collections-trakt-sim.json`, `docs/nuvio/TRAKT.md`,
  `docs/nuvio/SIM-LOOP.md`, `docs/nuvio/VALIDATION.md`, `docs/nuvio/COLLECTIONS.md`.
- Upstream-owned surfaces edited, each beside a `Fork Nuvio:` why-comment: `Makefile` (Trakt client
  id passed to cargo with the TMDB key and folded hashed into the build stamp),
  `rust-modules/net/src/net.rs` (bounded final-hop response header capture and
  `request_result_with_headers`; no new libcurl symbol or option),
  `rust-modules/net/src/net_response_header_tests.rs` (final-hop header capture test),
  `ci/list-caps.ini` (classifications for the slice 4/5 cap sites the registry had missed plus the
  slice 6 header/page bounds), `ci/module-layers.ini` (registers the fork collections modules in
  their existing `data`, `stremio` and `pmsshim` layers: `collection_folders`, `collections`,
  `trakt`, `shim_collections`), `rust-modules/screens/src/registry.rs` (re-exports the shared
  `collection::member_label` through the registry so `screens/src/nuvio_collections.rs` obeys the
  sibling-screen gate; its test host uses the registry's `SettingsPage`/`NoInit` aliases). The
  fork-only `rust-modules/src/app/nuvio.rs` comment lost its literal `/tmp/plxnative-` path so the
  tmppath gate is green.
- Fork-only scenes added: `tests/nuvio-fork-scenes.json` adds `fork-collections-trakt` and
  `fork-collections-trakt-detail` (`local_trakt: true`, `local_tmdb: true` for the detail key).
- No non-commentable tracked-file edits (the client id stays in the gitignored local env; no value
  appears in tracked files or fixtures).

## Post-merge fork work: Nuvio collection manager/editor (slice 8)

Fork work layered on the merge (design `docs/nuvio/COLLECTIONS.md`): the Settings > Collections
manager/editor and its control seam. A fork-owned control module (`plx_plex::plex::nuvio_collections`)
owns the cached snapshot, isolated editor draft, picker lookup cache, write sequence outcomes and
export projection; the app registers a control over the shim's new manager/editor methods; the
settings screen (`screens/src/settings_nuvio_collections.rs`) covers manager CRUD, collection/
folder/source fields, addon/TMDB/Trakt pickers, strict JSON import/export and stale-lookup reset.
The shim adds manager snapshot/save/delete/reorder/import, edit-open fresh pull and TMDB/Trakt
metadata lookups (including TMDB person search), with strict import validation (non-empty array,
required fields, shapes, index-named errors, unknown-field preservation) in `plx_stremio::collections`.
No real-account writes are in tests; push/pull/outbox/backoff run against a loopback mock account.

- Fork-only files (no `Fork Nuvio:` marker): `rust-modules/plex/src/plex/nuvio_collections.rs`,
  `rust-modules/screens/src/settings_nuvio_collections.rs`,
  `rust-modules/src/app/nuvio_collections.rs`, `rust-modules/src/app/nuvio.rs`,
  `rust-modules/stremio/src/collections.rs`, `rust-modules/stremio/src/addons_tmdb.rs`,
  `rust-modules/pmsshim/src/shim_backend.rs`, `rust-modules/pmsshim/src/shim_collections.rs`,
  `rust-modules/pmsshim/src/shim_pms.rs`, `nuvio-locales/brand.json` (132 `nuvio.collections.*`
  add keys in every shipped language), `tests/nuvio-fork-scenes.json` (the manager/editor scenes),
  `docs/nuvio/COLLECTIONS.md`, `docs/nuvio/VALIDATION.md`, `docs/nuvio/SIM-LOOP.md`.
- Upstream-owned surfaces edited, each beside a `Fork Nuvio:` why-comment:
  `rust-modules/plex/src/plex/mod.rs` (module declaration),
  `rust-modules/screens/src/family.rs` (SettingsPage variant, ScreenId 128, state word/class and
  page list), `rust-modules/screens/src/settings.rs` (mount, RootId/row/accessibility id,
  sentence, module declaration), `rust-modules/screens/src/registry.rs` (route word, a11y arm and
  ARMS/arm list), `rust-modules/screens/src/settings_v2_tests.rs`,
  `rust-modules/screens/src/settings_composed_tests.rs`,
  `rust-modules/screens/src/settings_draw_and_lifecycle_tests.rs`,
  `rust-modules/screens/src/settings_root_navigation_tests.rs` (root row counts/navigation
  expectations), `rust-modules/src/app/mod.rs` (control module declaration),
  `rust-modules/src/dev/scenarios.rs` (the `collections` settings boot target),
  `ci/plex-requests.ini` (registers the slice 4 `nuvio.rs::nuvio_collection_folder` bounded page
  request the gate caught, classed by its `page` parameter).
- Non-commentable upstream-owned JSON recorded here: `tests/fixtures/replay/ALPHABET.json` adds
  the `nuvio-collections` accessibility namespace to the id grammar.
- Host scenes added: `tests/nuvio-fork-scenes.json` adds `fork-collections-manager` and
  `fork-collections-editor` (`settings=collections` + `nuviocollections` fixture).

## Post-merge fork work: Nuvio collection final parity audit (slice 9)

Fork work layered on the merge (design `docs/nuvio/COLLECTIONS.md`): the final parity audit closes
the §2 matrix entry by entry, records hero video as the one owner-deferred open capability, and
updates `FEATURE.md`, `VALIDATION.md` and `COLLECTIONS.md`. The audit fixed two remaining
folder-page labels (`All`, `Source N`) and the Settings > Home catalogues collection group label
to use existing catalog keys, and added `CollectionFoldersCmd::Reload` so an open folder page
re-reads when collections change while keeping its chosen tab, dropping superseded landings and
reissuing the request.

- Fork-only files (no `Fork Nuvio:` marker): `rust-modules/data/src/collection_folders.rs`,
  `rust-modules/data/src/stores/collection_folders.rs`,
  `rust-modules/plex/src/plex/nuvio.rs` (`HomeCatalogRow::is_collection` so the screen localizes
  collection rows after the locale is initialized), `rust-modules/screens/src/nuvio_collections.rs`,
  `rust-modules/screens/src/settings_home_catalogues.rs`,
  `docs/nuvio/COLLECTIONS.md`, `docs/nuvio/FEATURE.md`, `docs/nuvio/VALIDATION.md`.
- Upstream-owned surfaces edited, each beside a `Fork Nuvio:` why-comment:
  `rust-modules/src/app/run.rs` (the existing content-generation block now sends
  `CollectionFoldersCmd::Reload` so an open collection folder re-reads when collections change;
  no new imports or symbols).
- No non-commentable tracked-file edits and no new localization keys (existing
  `browse_library_all`, `nuvio_collections_source` and `nuvio_collections_title` keys are reused).
- Host evidence (no new TV claim): `plx_data collection_folders` 4/4, `plx_screens
  nuvio_collections` 17/17, `plx_screens home_catalogues` 5/5, `make check-nodef`, `cargo check
  -p plxnative-modules --features devtriggers`, the localization/language-list/module-layer/caps/
  plex-requests/statics/fork-file-owner lint gates, and host scenes `fork-collections-manager`,
  `fork-collections-editor`, `fork-collections-folder` and `fork-collections-rows` (1/1 PASS each);
  full audit table and evidence in `docs/nuvio/COLLECTIONS.md` §8.

## Post-merge fork work: animated WebP focus art (post-audit fix)

Fork work layered on the merge (design `docs/nuvio/COLLECTIONS.md` §6): the Perfect Collections
community pack's `focusGifUrl` assets are `.webp` (39 animated loops, up to 156 frames, plus static
stills), while slice 4 decoded only GIF. The poster worker's focus-art decoder now handles animated
and static WebP, counts `ANMF` frames up front, raises the frame cap to 180, and stores long loops
downscaled to fit the existing 16 MiB RGBA budget while preserving all timings.

- Fork-only files (no `Fork Nuvio:` marker): `rust-modules/src/app/adapters/poster/focus_gif.rs`,
  `rust-modules/pmsshim/src/shim_collections.rs` (comment-only wording), `docs/nuvio/COLLECTIONS.md`,
  `docs/nuvio/FEATURE.md`, `docs/nuvio/VALIDATION.md`.
- Upstream-owned surfaces edited, beside a `Fork Nuvio:` why-comment:
  `ci/list-caps.ini` (`MAX_GIF_FRAMES` description 48 → 180 and the four focus-art cap reasons
  updated for GIF/WebP and adaptive stored resolution; no cap key added or removed).
- No Cargo.toml/Cargo.lock change: WebP animation uses the existing `image` `webp` feature.
- Host evidence (no new TV claim): `plxnative-modules` `focus_gif` 7/7, `make check-nodef`,
  `cargo check -p plxnative-modules --features devtriggers`, localization/list-caps/module-layer/
  statics/deps/fork-file-owner gates; details in `docs/nuvio/COLLECTIONS.md` §8.

## Post-audit regression fixes (2026-12-22)

Reliability and layout follow-up after the `b6a67e1e1` debug run: cross-addon collection catalog
resolution, collection-folder card keys on `/library/metadata`, shape-matched Home shelves and
folder headers, stale/skipped focus-worker completion handling, static WebP focus stills no longer
keeping the loop awake, and a Wayland round trip before LG's first keyboard raise.

- Fork-only files (no `Fork Nuvio:` marker): `rust-modules/stremio/src/addons.rs`,
  `rust-modules/pmsshim/src/shim_collections.rs`, `rust-modules/pmsshim/src/shim_pms.rs`,
  `rust-modules/screens/src/nuvio_collections.rs`, `rust-modules/src/app/adapters/poster/focus_gif.rs`,
  `docs/nuvio/COLLECTIONS.md`, `docs/nuvio/VALIDATION.md`, `docs/nuvio/FEATURE.md`,
  `docs/search.md`.
- Upstream-owned surfaces edited, each beside a `Fork Nuvio:` why-comment:
  `rust-modules/screens/src/home/mod.rs`, `rust-modules/screens/src/home/tests.rs`,
  `rust-modules/ui/src/card_row.rs`, `rust-modules/ui/src/widgets.rs`,
  `rust-modules/platform-webos/src/port.rs`, `rust-modules/platform-webos/src/system.rs`,
  `rust-modules/src/app/adapters/poster.rs`, `rust-modules/src/textinput.rs`.
- Non-commentable tracked-file edits: none (no JSON/locale/Cargo change).
- Host evidence (no new TV claim): `plx_stremio collection` 23/23, `plx_pmsshim shim_collections`
  18/18, `plx_screens home::tests` 263/263, `plx_screens nuvio_collections` 17/17, `plx_ui
  folder_card` 3/3, `plx_ui card_row::tests` 74/74, `plxnative-modules focus_gif` 8/8,
  `plx_platform_webos` keyboard source-order test 1/1; full host gates recorded in
  `docs/nuvio/VALIDATION.md`. Keyboard crash fix and layout/animation behavior await device
  re-verification.

## Post-audit follow-up: focus streaming, card ground and native TMDB fallback (2026-12-22)

Host-only follow-up to the `f40e7a056` debug build: animated WebP focus art streams frame by frame
and the card maps elapsed time only onto decoded frames (holding the newest decoded frame instead
of flickering back to the transparent static cover), folder cover/focus art draws over the dark
card ground and Home folder cards drop the duplicate `titleLogoUrl` overlay, and collection-source
resolution gains a native TMDB fallback for AIO Metadata catalogue ids (`tmdb.*`,
`trakt.recommendations.*`, `mal.*`) mapped from the supplied `AIOMetadata-All.json` params.

- Fork-only files (no `Fork Nuvio:` marker): `rust-modules/stremio/src/addons_tmdb.rs`,
  `rust-modules/pmsshim/src/shim_collections.rs`,
  `rust-modules/src/app/adapters/poster/focus_gif.rs`, `rust-modules/ui/src/folder_card.rs`,
  `rust-modules/screens/src/nuvio_collections.rs`, `rust-modules/screens/src/settings_nuvio_collections.rs`,
  `docs/nuvio/COLLECTIONS.md`, `docs/nuvio/VALIDATION.md`.
- Upstream-owned surfaces edited, each beside a `Fork Nuvio:` why-comment:
  `rust-modules/src/app/adapters/poster.rs`, `rust-modules/ui/src/tex.rs`,
  `rust-modules/ui/src/widgets.rs`.
- Non-commentable tracked-file edits: none (no Cargo/locale/JSON change).
- Host evidence (no new TV claim): `plxnative-modules focus_gif` 10/10, `plx_ui
  focus_gif_playable_frame` 1/1, `plx_ui folder_card` 3/3, `plx_screens nuvio_collections` 17/17,
  `plx_pmsshim shim_collections` 20/20, `make check-nodef`, `cargo check -p plxnative-modules
  --features devtriggers`, and the localization/language-list/module-layer/list-caps/plex-requests/
  statics/fork-file-owner/placeholder/deps gates pass; details in `docs/nuvio/VALIDATION.md`.
