# Nuvio Native upstream merge audit — current merge

A fresh `MERGE-AUDIT.md` is written for every upstream merge. The previous audit is appended to
`MERGE-AUDIT-HISTORY.md` under a heading naming its exact commit range and kept there for
reference only. This file records the current merge and the fork work layered on it until the next
audit rotation.

**Audit range:** `00b0e631d` (previous upstream merge point, 2026-12-04) → `1fb66a948`
(upstream head, 2026-12-07): 39 upstream commits, 452 files changed, 303 conflicting files.
Worktree branch `merge/upstream-2026-12-07`, merge commit `efe626363`. Product-branch landing
commit: `0cdbe4697` (the squash), with `9fb67a843` recording upstream as an ancestor.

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
  eleven locales, which is the fork's own rule now that upstream is Płyń. The TMDB notice, the
  BetterPosters credit and upstream's © Gleb Linnik line are unchanged.
- **Brand**: the transform follows upstream's rename — `brand.json` maps `plyn-tv`/`plyn`,
  `plyn.tv` and `Płyń`/`Plyn` to the fork's URLs and name, and the catalog scan fails on a
  surviving upstream brand.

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
- `tests/nuvio-fork-scenes.json` — S15's machine check tightened so an origin-confined track open
  can no longer pass (see the DASH resolution above); it does not cover a later failure.
- `docs/nuvio/MERGE-AUDIT.md` / `docs/nuvio/MERGE-AUDIT-HISTORY.md` — the previous audit rotated
  under its exact range heading, with the landing commit it never recorded; this file is the
  current one.
- `ci/list-caps.ini` — upstream-owned and its sections carry no inline marker: the fork's
  synthetic-row memo bound is classed `work` (a shed memo row is rebuilt from the cached TMDB
  details answer, so nothing reachable is lost), and the engine file-list cap section is re-keyed
  to the symbol that now holds the 256-entry buffer, keeping its `reach` classification.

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
