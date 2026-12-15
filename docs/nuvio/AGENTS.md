# Nuvio Native agent rules

Read this before changing anything in this checkout. The root `AGENTS.md` is upstream PlxNative
guidance; everything below overrides it where the two disagree.

## This is not a Plex client

Nuvio Native browses and plays Stremio addon streams through an in-process PMS-dialect shim.
`plex/`, `session/` and the PMS REST vocabulary in the UI are a compatibility boundary, not the
product. Never reintroduce a plex.tv account flow, a Plex server list, a Play Version disc for a
Nuvio item, or upstream's sign-in copy. Nuvio addon sources belong in the **Streams** menu only.

## Brand and attribution

The product is **Nuvio Native**. No user-facing string may describe it as a Plex client, name a Plex
server/account as something the viewer uses, or print `PlxNative` except as upstream attribution.
Brand copy lives in the fork-owned `nuvio-locales/brand.json`, applied by
`rust-modules/os/build_support/catalog_brand.rs` during the catalog build — never edit an upstream
`locales/<tag>/*.json` file for branding. The About page must keep the exact TMDB notice, the TMDB
mark and the PostersPlus credit, and state that this is a fork of Płyń (formerly PlxNative)
under GPL-3.0-or-later
with upstream's © Gleb Linnik attribution intact. Wire identifiers (`X-Plex-*`, `ratingKey`, PMS
routes, `plx_plex::plex::identity::PRODUCT`) stay upstream's: rebranding must not change a byte on the wire.

## Mark upstream files you touch — and only those

**Ownership is decided by the live upstream tree, not by a directory, an audit label, or who wrote
the code.** A path is upstream-owned exactly when it exists on `upstream/main`; check with
`python3 tools/fork-file-owner.py <path>`, and use `--audit` to find misplaced markers. Only those
paths can conflict on an upstream merge. **Never put `Fork Nuvio:` in a fork-only file** —
`pmsshim/`, `stremio/`, `nuvio-probe/`, `nuvio-store/` and the other fork-only paths never meet
upstream in a merge. Use a plain why-comment there instead; the marker means "a future upstream
merge must re-apply this edit here", and on a fork-only file that message is false.

For any file owned upstream that this fork edits, put the literal string `Fork Nuvio:` in a
comment beside the edit, with a sentence explaining *why*, not just *what*. Examples:

```rust
// Fork Nuvio: the Nuvio account has no plex.tv row, so ...
```

Formats that have no comment syntax (generated lockfiles, JSON, some Markdown prose) cannot carry
the marker inline: record the edit in `docs/nuvio/MERGE-AUDIT.md` instead. Never treat "it's only a
doc" as an exemption. New fork behaviour should land in fork-owned places (`plx_nuvio_probe`,
`plx_nuvio_store`, `plx_nuvio_dash`, `docs/nuvio/`) so an upstream merge cannot reintroduce the
conflict. Where a feature genuinely needs an upstream crate's private helpers — the trailer DASH
demux needs the Feed's AVIO and packet-framing machinery — put it in a NEW file that is a child
module of the upstream file (`play-feed/src/dash.rs` under `ff`), so the diff to the upstream file
is only a `mod` declaration and a routing branch. `MERGE-AUDIT.md` records the exact surface.

## Every feature lives in its own fork crate or file when it can

Put each new fork feature in a fork-owned crate (`plx_nuvio_probe`, `plx_nuvio_store`,
`plx_nuvio_dash`, …) or, when it genuinely needs an upstream crate's private helpers, in a NEW
fork-owned file that is a child module of the upstream file (`appkit/src/more_menu/nuvio_streams.rs`
under `more_menu.rs`, `play-feed/src/dash.rs` under `ff`, `src/app/nuvio_more.rs` under `app`). The
upstream file then changes by only a `mod` declaration and one or two small, marked routing
branches.

This is not tidiness, it is the cost of merging. Every line we edit in an upstream file is a line
someone has to reconcile the next time `upstream/main` moves that file; a fork-owned file never
conflicts, no matter how much upstream changes around it. Before writing a feature, ask "can this
be a new file?" and only touch upstream code when the answer is no. When it is no, keep the edit to
the minimum (a `mod`, a variant, a branch) with a `Fork Nuvio:` marker and a record in
`MERGE-AUDIT.md`. Deleting an upstream feature outright is the expensive way to "remove" it: the
code stays and is simply not offered on fork content, as with the player's quality ladder and the
Nuvio Streams picker.

## One durable store

Every Nuvio Native record lives in a single `nuvio.redb` under `<data>/shim/`: canonical session
and Settings preferences, addon config, install preferences, Nuvio account preferences, watch
state, key table, account session, local settings, the metadata/enrichment caches and the durable
IMDb→TMDB id map. There is no DB8 record and no `plxstorage` helper in the package. Add new
persisted state as a table in `plx_nuvio_store`, not a new file or a new DB8 kind. The file has a
50 MiB soft budget: expired and oldest TTL cache rows are shed and the file is compacted at boot,
never truncated; durable records are kept even if the budget is exceeded. An unreadable canonical
record is quarantined as `<id>.rejected-<millis>` and read as missing so sign-in recovers without
SSH. This is the normal-boot rule: a synthetic boot installs a private ephemeral redb and host tests
use temp stores; the shim's `data_dir` field is only a legacy-migration directory, not a store
location (`PMSSHIM.md` §11). See `ARCHITECTURE.md` for the in-process backend and the migration
limits.

## Verification and device work

- **Do not run `make check` per slice.** Iterate with focused evidence only: `cargo test -p <crate> --lib <filter>`, `make test-crate`, `make test-hostsim`, `make check-nodef` when the shipping feature set matters, `python3 ci/check-module-layers.py`, `python3 ci/check-list-caps.py`, and `make check-scenes` for anything that moves a screen the fork's scene inventory pins; run the ARM `make` only when the cross-build itself is the question. Run `make check` only when the owner explicitly says to push. Never run it per slice or off a commit approval.
- **`make check-scenes` is its own target, never a branch of `make check`.** It builds the
  `sim,devtriggers` simulator and drives it, which is not what the host unit gate is for. It runs
  `tests/nuvio-fork-scenes.json` through `tools/nuvio-sim-scenes.py --gate`, which selects the
  behavior scenes whose pass evidence is a log line or an a11y id and deliberately excludes the
  three things the tree cannot decide on its own: the optional host torrent engine, the downloaded
  fixture MP4, and every fps/loop floor (those measure the machine). CI runs the same target from
  the macOS simulator job, which already builds that binary; no Linux `make check-*` target does.
  Adding a scene is still adding it to the file; a scene that needs the engine or media is a hand
  run and a release-audit number, not a gate.
- **Before answering anything about upstream state, read the live remote, not the local tracking ref.** `upstream` is `main` at https://github.com/plxnative/plx-native, and `upstream/main` here is only a snapshot that goes stale between fetches; reading it has produced confident but wrong "nothing to merge" answers. Run `git ls-remote upstream refs/heads/main` for the current head (or `git fetch upstream main` to refresh the ref), take the last-merged upstream point from `docs/nuvio/MERGE-AUDIT.md`, measure the real delta with `git rev-list --count <last-merged-point>..upstream/main`, and classify the changed paths with `python3 tools/fork-file-owner.py <paths>` before characterising a merge. Never put a commit hash or a dated snapshot into a standing rule — it is stale the next day.
- Prefer focused host gates over repeated full `make check` loops. After Rust edits also run
  `make check-nodef`; an ARM cross-build is required before claiming the target still builds.
- **The default agent host loop is `nuviolive`, not upstream's mock and not the TV.** Load the
  `nuvio-sim-loop` skill (or read `SIM-LOOP.md`) first: `make sim-nuvio` (or `make sim-nuvio-linux`) once, then
  `python3 tools/nuvio-sim.py --shot home`. It boots the real app with real public addons and the
  dedicated TMDB key from the gitignored `nuvio.local.env`, with a sealed identity and private
  store; no sign-in and no owner involvement. Use `plxnative-nuviofake` only for fixed-content
  deterministic tests.
  The device twin is the `nuvio-tv-loop` skill; its runbook is `docs/nuvio/TV-LOOP.md` and its tool
  is `tools/nuvio-tv.py` — same live profile on the TV, with a persistent session and one lease.
  Keep `SIM-LOOP.md` host-only.
- Standing owner authorization (2026-11-27): an agent may drive the **debug** install through
  `tools/nuvio-tv.py` (`start`/`shot`/`state`/`press`/`expect`/`bench`) without asking per action,
  under the self-service contract in `TV-LOOP.md`: sealed `nuviolive`, no account writes, lock
  arbitration, sound muted; `bench` blanks the panel, but the owner may leave it on for an
  interactive session (explicit override 2026-11-27). This is the permission the device verbs need. It does **not**
  extend to the stable install, to any deploy, or to `PLX_TV_IN_USE_OK=1` — those still need the
  owner in that session. `ARM_PROFILE=release` only for a graded timing scene.
- The owner tests the TV, and only with explicit permission in the session. Acquire the TV lock for
  any device command; release it immediately after. Never boot with a real account for screenshots.
  Upstream's `--guest`/mock cannot do this on this fork: the in-process shim short-circuits its
  identity and an **ordinary** boot needs a stored Nuvio sign-in to reach Home (`PMSSHIM.md` §4).
  A synthetic boot is the deliberate exception. Playback is the only remaining device need and is
  already verified; a simulator result is never a device claim.
## Commit and push

- The product branch is `nuvio-native`; fork product work lands there by owner-approved pushes. No GitHub PRs for fork product work. `main` is a pristine reference only: never work on it or push product changes to it, and never use stale local/`origin` `main` as upstream truth — upstream state comes from the live `upstream` remote.
- Green, standing: read/search, focused tests, `check-nodef`/layer/caps/deps checks, and the sealed `nuviolive` sim and debug-TV verbs above. **Commits are not standing:** never make any commit without the owner's approval in that session, and make per-slice commits only when the owner has explicitly told you to commit slices. A local commit is a checkpoint, not published history; do not commit an incomplete or red slice as done.
- At feature start, record a manifest: feature id, base commit, included slices and out-of-scope work, done criteria, and the evidence tier (host / sim / TV). Keep slices inside that boundary, but do not commit them as they land unless the owner has explicitly told you to make slice commits. If unrelated work intervenes, give it its own boundary — a branch/worktree, or its own commit only with the owner's approval — never let it drift into the feature range.
- A feature is ready to fold only when every manifest done criterion is green, including the owner look where the criteria require one, and the owner has approved the commit. If the boundary is unclear, do not squash: list the exact `<base>..HEAD` range for the owner instead.
- Before a feature’s first push, with the owner's approval to commit, fold its unpublished slices by that explicit range into one thematic commit by default. Split only at independently testable/revertible layers; keep unrelated fixes separate. Verify the folded tree equals the pre-fold tree and rerun the focused evidence. Never squash or amend pushed commits — a follow-up is a new commit, and it too needs the owner's approval.
- **Every upstream cherry-pick must be recorded in `docs/nuvio/MERGE-AUDIT.md` in the same commit** (or the commit that adds it): upstream sha, subject, local sha, and any adaptation or surrounding-divergence note, under a `Cherry-picked upstream commits` section. Git does not mark a picked sha as merged, so the next upstream merge replays the change; only this record tells that merge whether the local text is upstream's or an intentional fork adaptation. At each merge, check every row and update the note.
- Push only on the owner's explicit instruction in that session (that instruction also approves the one commit being pushed; if the tree is dirty, commit it first): confirm a clean tree, run `make check` once, report the `test result:` lines; if it is red, fix and amend every fix into that same unpublished commit, then re-run; push only when green.
- Red, explicit per action: any commit without the owner's approval, any per-slice commit the owner has not explicitly asked for, stable install/deploy/release, `PLX_TV_IN_USE_OK=1`, real-account or Watchlist-live writes, force-push or rewriting pushed history.

## Gotchas that cost real runs

Standing traps from fork sessions. The root `AGENTS.md` already covers trunk/squash merges,
module layers, the Sans-IO ledgers in general, TV account-write danger and target-dir traps;
this is only the fork- and session-specific residue.

- **`make check` can stop cargo having printed no test lines.** Cargo and python run as sibling
  branches (`tools/check-parallel.py`, fail-fast and buffered): a python/harness failure prints
  that branch whole and stops cargo. Run `python3 ci/check-list-caps.py`, `bash ci/check-deps.sh`
  and `python3 ci/test_ci_workflows.py` first; re-run a zero-`test result:` red as one half alone.
- **Wall-clock spellings in `app/` fail the wall gate.** `Instant::now`/`SystemTime::now`/`.elapsed()`
  under `rust-modules/src/app/` outside the exact `ci/ports.ini` files fails `ci/check-ports.py`, and
  any new ports path is ratchet growth vs the base. Use `app/clock` on the main thread,
  `plx_base::clock::vclock_us()` for differenced stamps off-step, handed `dt`/`Tick` in machines.
- **Two literals never leave their one home.** The pinned toolchain release is spelled only in
  `rust-modules/rust-toolchain.toml` — a second spelling anywhere fails `ToolchainPin`
  (`ci/test_ci_workflows.py`); read the pin from the file, never copy it. Commit hashes and dates
  in current-state claims are barred by "Commit hashes in fork documentation" below.
- **A new cap constant needs its classification in the same change.** `check-list-caps.py` keys
  sections by (file, enclosing symbol): rename without re-keying and it fails stale + unclassified.
  A definition is a hit only with an integer `CONST_TYPES` type and cap-worded name, so a `&CStr`
  FFmpeg constant alone is no cap site. `ci/list-caps.ini` is upstream-owned: record edits in `MERGE-AUDIT.md`.
- **`make test-crate` refuses the shim crates.** `plx_pmsshim`/`plx_nuvio_store` are absent from
  `UNIT_SUITE`. Run `CARGO_INCREMENTAL=0 cargo test --lib -p <crate>` from `rust-modules/` with
  `PATH="$HOME/.cargo/bin:$PATH"`; its toolchain file applies. Package names come from `Cargo.toml`
  (`play-feed/` is `plx_play_feed`, and that one *is* in the suite).
- **Slice commits only when the owner has explicitly told you to — and then commit each slice as
  it lands, before stacking the next.** Without that explicit instruction, leave slices uncommitted
  for the owner's approval. Sequential slices on one dirty tree interleave hunks in shared files
  (`shim_pms.rs`, `shim_store.rs`); afterwards per-slice commits cannot be recovered, and
  reconstructing them creates intermediates nobody tested — the tested tree was the dirty one.
- **Shim host tests share one process-wide test store.** `install_test_store()` installs one store
  per process; parallel tests claiming `ratingKey`s from separate `Keys` snapshots can clobber each
  other's durable rows (see the concurrent-key test in `shim_store.rs`). Scope durability
  assertions to your instance or serialise; the bar is isolated + full-suite passing.
- **redb: opening stamps; deletions don't shrink.** Opening stamps the session token, so
  skip-compaction tests assert length/rows, not byte equality. Deletions only free pages for reuse;
  compaction alone returns space, so enforcement is throttled (`ENFORCE_PUT_INTERVAL` = 128 puts)
  and boot compaction gates on freed rows, still-over-budget, or `fragmented_bytes` >= 1 MiB and
  >= 25% of the file (dropped write txn). Verify constants in `nuvio-store/src/lib.rs`.
- **The TV log file is untimed unless the caller embeds a time.** `eventlog::log` appends the
  caller's line as-is (the lab ring's records carry `t_ms`; the file does not), so probe, demux
  and detail lines give order only and most timing questions are undecidable from logs alone.
  Instrument first; make host timing claims in the `nuviolive` sim and say they are host, not TV
  (host-sink demux needs the `clocksink` trigger armed, as `tools/nuvio-sim.py --media` does).
- **Never run `cargo fmt` anywhere in this project.** Every file is hand-formatted and nothing
  gates the tree with rustfmt (no `rustfmt.toml`, no fmt invocation in `Makefile`/`ci/`):
  `cargo fmt -p plx_pmsshim` alone reflowed 25 files and ~13k lines of untouched code. Match the
  surrounding style by hand instead, and judge a slice by content, not formatting churn.
- **Detail pages dial only; they never pull.** A detail read may warm a remembered torrent
  (open it so peers dial — cheap, no priorities, no payload), but must never read payload
  through the engine: the dwell touch-probe that pulled moov/head bytes at detail time kept
  the previous title downloading under Home/detail and through the next title's Preparing
  (owner regression on the stable log). The play resolve sweeps every other open torrent at
  its head for the same reason; probing (decision and demux) belongs to Play. Watch for the
  indirect paths too: a leading-stream pre-probe must skip torrent markers even when a cached
  engine URL makes the resolved URL loopback.
- **Debounced savers must name their loss class.** Watch/probe pattern (`shim_store.rs`,
  `shim_probe.rs`): snapshot under lock, serialise/write outside under a save mutex, recheck
  generation before committing. Debounced is lossy in-window (positions, probe cache; drop
  flushes, kill loses); scrobble/bind/watched flush synchronously. New debounced state states
  its loss window and drop-flush behaviour.

## Documents of record

- `docs/nuvio/ARCHITECTURE.md` — current components, storage, identity.
- `docs/nuvio/ID-MANAGEMENT.md` — numeric `ratingKey`s, the key table and the five synthetic key
  ranges; read with `TMDB.md`.
- `docs/nuvio/TMDB.md` — the TMDB client contract and where TMDB is allowed (detail page and its
  children only; no TMDB image is used for a hub row). Artwork behavior as actually shipped is in
  `PMSSHIM.md` §7–8.
- `docs/nuvio/PLAYBACK.md` — probe, route and shim playback contract.
- `docs/nuvio/PMSSHIM.md` — end-to-end shim walkthrough: boot, HTTP, identity, catalog, artwork,
  playback, trailers, store, synthetic mode, tests and open code decisions.
- `docs/nuvio/TRAILERS.md` — trailer ids, innertube resolve, MPD/Feed demux, autoplay and full-trailer
  modes, and the held-play supersede rule.
- `docs/nuvio/TORRENT-ENGINE.md` — the seedpipe torrent engine: TV profile, budgets, stream
  resolve, warm and settings.
- `docs/nuvio/DETAIL-LATENCY.md` — detail-page phase timings, what is measured on TV and what is
  still over target.
- `docs/nuvio/WATCH-PROGRESS.md` — account mirror: IMDb identity, push/pull RPCs and Home refresh.
- `docs/nuvio/VALIDATION.md` — what has and has not been verified. Its early sections are dated
  snapshots; the current status is at the top.
- `docs/nuvio/COMPATIBILITY.md` — the fork's verified television record. Upstream's
  `docs/compatibility.md` is Plex sign-in/PMS evidence and must not be linked from fork docs.
- `docs/nuvio/RELEASE.md` — fork-owned release runbook: where the version and evidence live, the
  mirrored copies at CI's hardcoded note/audit paths, the gates, and the honest-scope boundary.
  An owner saying "release vX.Y.Z" means: follow this file, including its prompt contract; the
  TV deploy is deliberately not part of that instruction.
- `docs/nuvio/release-notes/` and `docs/nuvio/release-audits/` — the fork's note/audit standards,
  templates and published documents. Upstream's `docs/release-notes/` and `docs/release-audits/`
  remain upstream's; do not write fork claims into them.
- `tests/nuvio-fork-scenes.json` — reproducible host-loop scenes for fork-specific behaviors, with
  the pass evidence and regression signature of each in `note`/`doc`, plus the fork inventory and the
  honest-scope list of behaviors with no host pin under `doc`. An agent confirming a regression
  starts here.
- `docs/nuvio/HANDOFF.md` — delivery history and known limitations. It opens with the current
  status; everything below the first section is the 2026-10-10 snapshot.
- `docs/nuvio/MERGE-AUDIT.md` — the CURRENT merge only: its conflicts, regressions and non-commentable fork edits, plus the cherry-picked upstream commits taken between merges. A fresh file is written at the start of every upstream merge, after rotating the previous one into history.
- `docs/nuvio/MERGE-AUDIT-HISTORY.md` — completed audits, reference only, never current policy. Every entry MUST be headed with its exact commit range, `## <previous upstream merge point>..<new upstream head> — <date>..<date>`, plus the product-branch merge commit once it lands, so a reader can tell precisely which upstream commits that audit resolved. A merge is not finished until the old audit is appended under that marker and a fresh `MERGE-AUDIT.md` exists. This is the archive exception to the rule below.

## Commit hashes in fork documentation

- **A commit hash must never appear in a claim that is meant to be currently true.** Sections headed "Current status", "Current tree" or "Current state", and any prose saying a thing "landed at" or "was built from" a hash, go stale the moment the branch moves. Write "the current upstream merge point and its gate results are in `MERGE-AUDIT.md`" and name the change in words; a reader can recover the exact hash from `git log`. Do not write "snapshot audited <date>" into a current section either — a date there is the same stale anchor.
- **Hashes are allowed only in dated archives and for immutable identities.** `MERGE-AUDIT.md`, `MERGE-AUDIT-HISTORY.md`, `docs/nuvio/release-notes/`, `docs/nuvio/release-audits/` and explicitly dated snapshot sections pin what was true at that point, by design. The fork's root import and a pinned third-party version are fixed identities, not moving pointers; keep them and say so.
- **When a fact stops being current, move it into a dated history section** (`HANDOFF.md` or `VALIDATION.md`) rather than leaving a stale "current" section behind. Gate counts keep their numbers — the number is evidence for the tree that produced it — but the hash that identified that tree belongs in the archive, not in the current prose.
- **Scene JSON and other non-commentable fork files follow the same rule.** Their `doc` prose is documentation, not code: no current-state hash or first-parent count in it; keep the `git log` command that regenerates the inventory.
