# Nuvio Native agent reference

Reference material behind `docs/nuvio/AGENTS.md`: the how-to detail for the rules, the traps that
cost real runs, documents of record, and the commit-hash rules. Read it when working in the area
it covers; the binding rules stay in `AGENTS.md`.

## One durable store — details

Every record lives in one `nuvio.redb` under `<data>/shim/`: session and Settings preferences,
addon config, watch state, key table, account session, local settings, caches and the durable
IMDb→TMDB id map. Add new persisted state as a table in `plx_nuvio_store`, not a new file or DB8
kind. The file has a 50 MiB soft budget: expired rows are purged, an over-budget file is compacted
first (redb copy-on-write pages are not live data), and cache rows are shed expired-envelopes-first
then cheapest-first only if the compacted file is still over budget; in-session enforcement budgets
all live stored bytes (durable plus cache), never the COW file length. Never truncated; durable
records survive an over-budget file. An unreadable
canonical record is quarantined as `<id>.rejected-<millis>` and read as missing so sign-in
recovers without SSH. A synthetic boot installs a private ephemeral redb; host tests use temp
stores. The shim's `data_dir` field is a legacy-migration directory, not a store location
(`PMSSHIM.md` §11). See `ARCHITECTURE.md` for the backend and migration limits.

## Verification and device work — details

- **Focused evidence while iterating:** `make test-crate`, `make test-hostsim`,
  `make check-nodef` after Rust edits, `ci/check-module-layers.py`, `ci/check-list-caps.py`, and
  `make check-scenes` for pinned screens. Run the ARM `make` when the cross-build itself is the
  question; it is required before claiming the target builds.
- **`make check-scenes` is its own target**, not part of `make check`: it builds the
  `sim,devtriggers` simulator and drives `tests/nuvio-fork-scenes.json` through
  `tools/nuvio-sim-scenes.py --gate`; CI runs it from the macOS simulator job. Scenes needing the
  engine or media are hand runs, not gates.
- **Reading upstream state:** `upstream` is `main` at https://github.com/plyn-tv/plyn;
  `upstream/main` is a stale snapshot until fetched. Refresh it, read the last merge point from
  `docs/nuvio/MERGE-AUDIT.md`, measure the delta with
  `git rev-list --count <point>..upstream/main`, and classify paths with
  `tools/fork-file-owner.py` before saying what a merge holds. No commit hashes or dated
  snapshots in standing rules.
- **Host loop (`nuviolive`, `nuvio-sim-loop` skill / `SIM-LOOP.md`):** `make sim-nuvio` (macOS)
  or `make sim-nuvio-linux`, then `python3 tools/nuvio-sim.py --shot home`. Real public addons
  and TMDB key, sealed identity, private store, no sign-in and no owner.
  `plxnative-nuviofake` is only for fixed-content tests.
- **The TV (`nuvio-tv-loop` skill / `TV-LOOP.md`, `tools/nuvio-tv.py`):** standing authorization
  covers the debug install verbs (`start`/`shot`/`state`/`press`/`expect`/`bench`) under the
  self-service contract: sealed `nuviolive`, no account writes, lock arbitration, sound muted;
  `bench` blanks the panel unless the owner keeps it on. Never assume `--guest`/mock works on
  this fork: an ordinary boot needs a stored Nuvio sign-in (`PMSSHIM.md` §4). Playback is the
  only remaining device need and is already verified.

## Gotchas that cost real runs

Root `AGENTS.md` covers trunk/squash merges, module layers, Sans-IO ledgers, TV account-write
danger and target-dir traps. Fork-specific residue:

- **A zero-`test result:` red from `make check`** may be `tools/check-parallel.py` failing fast
  in a python/harness branch before cargo prints. Run `ci/check-list-caps.py`,
  `bash ci/check-deps.sh` and `ci/test_ci_workflows.py` first; re-run one half alone.
- **Wall-clock spellings in `app/`** fail `ci/check-ports.py`; new ports paths ratchet. Use
  `app/clock` on the main thread, `plx_base::clock::vclock_us()` off-step, `dt`/`Tick` in
  machines.
- **The toolchain pin lives only in `rust-modules/rust-toolchain.toml`** (`ToolchainPin` in
  `ci/test_ci_workflows.py` fails a second spelling).
- **A new cap constant needs its `ci/list-caps.ini` classification in the same change.** Sections
  key by (file, enclosing symbol); `ci/list-caps.ini` is upstream-owned (record edits in
  `MERGE-AUDIT.md`).
- **`make test-crate` skips the shim crates.** Run `CARGO_INCREMENTAL=0 cargo test --lib -p
  <crate>` from `rust-modules/` with `PATH="$HOME/.cargo/bin:$PATH"`. `play-feed/` is
  `plx_play_feed`.
- **Shim host tests share one process-wide test store.** Scope durability assertions to your
  instance or serialise.
- **redb: opening stamps; deletions don't shrink.** Assert rows/length, not byte equality.
  Constants in `nuvio-store/src/lib.rs` (`ENFORCE_PUT_INTERVAL`, compaction thresholds).
- **The TV log file is untimed** unless the caller embeds a time; instrument first. Make host
  timing claims only in `nuviolive` and say they are host (arm `clocksink` for host-sink demux,
  as `tools/nuvio-sim.py --media` does).
- **Never run `cargo fmt`.** Every file is hand-formatted and a fmt pass reflows thousands of
  untouched lines. Match surrounding style; judge by content, not formatting churn.
- **Detail pages dial only; they never pull.** Warm a torrent (open, no priorities/payload) but
  never read payload through the engine at detail time; play resolve sweeps other open torrents
  at the head for the same reason. A leading-stream pre-probe must skip torrent markers even when
  a cached URL makes it look loopback.
- **Debounced savers name their loss class.** Snapshot under lock, write outside under a save
  mutex, recheck generation before committing. Debounced is lossy in-window (drop flushes, kill
  loses); scrobble/bind/watched flush synchronously. New state states its window and drop-flush.

## Documents of record

- `ARCHITECTURE.md` — components, storage, identity.
- `ID-MANAGEMENT.md` — numeric `ratingKey`s, key table and synthetic ranges; read with `TMDB.md`.
- `TMDB.md` — client contract and where TMDB is allowed (detail page and children only; never a
  hub-row image). Shipped artwork behavior is in `PMSSHIM.md` §7–8.
- `TRAKT.md` — Trakt public-list client, collection source mapping, error strings and fixtures.
- `PLAYBACK.md` — probe, route and shim playback contract.
- `PMSSHIM.md` — end-to-end shim walkthrough: boot, HTTP, identity, catalog, artwork, playback,
  trailers, store, synthetic mode, tests.
- `TRAILERS.md` — trailer ids, innertube resolve, MPD/Feed demux, autoplay, held-play supersede.
- `TORRENT-ENGINE.md` — seedpipe engine: TV profile, budgets, stream resolve, warm, settings.
- `DETAIL-LATENCY.md` — detail-page timings, measured and still over target.
- `COLLECTIONS.md` — Nuvio collections design record: schema, source resolution (addon/TMDB/Trakt),
  Home/folder screens, manager/editor, artwork/motion and the full NuvioTVSmart parity matrix.
- `WATCH-PROGRESS.md` — account mirror: IMDb identity, push/pull RPCs, Home refresh.
- `VALIDATION.md` — what is and is not verified; early sections are dated snapshots, current
  status at the top.
- `COMPATIBILITY.md` — verified television record. Never link upstream's `docs/compatibility.md`
  from fork docs (it is Plex sign-in/PMS evidence).
- `RELEASE.md` — fork release runbook, mirrored note/audit paths, gates, honest-scope boundary.
  "release vX.Y.Z" means follow it; the TV deploy is not part of that instruction.
- `release-notes/`, `release-audits/` — fork note/audit standards and published docs. Upstream's
  directories remain upstream's.
- `tests/nuvio-fork-scenes.json` — reproducible host-loop scenes for fork behavior with pass
  evidence, regression signature and the honest-scope list of unpinned behavior. Start here when
  confirming a regression.
- `HANDOFF.md` — delivery history and known limitations; opens with current status, below is the
  2026-10-10 snapshot.
- `MERGE-AUDIT.md` — CURRENT merge only: conflicts, regressions, non-commentable fork edits and
  cherry-picked upstream commits. Rotate it to `MERGE-AUDIT-HISTORY.md` at the next merge, under
  `## <previous upstream merge point>..<new upstream head> — <date>..<date>` plus the landing
  commit; a merge is not finished until that rotation happens and a fresh `MERGE-AUDIT.md`
  exists. History is archive, never current policy.

## Commit hashes in fork documentation

- **No commit hash or "snapshot audited <date>" in a currently-true claim** ("Current status",
  "Current tree", or "landed at <hash>"): it goes stale the moment the branch moves. Say "the
  current merge point and gate results are in `MERGE-AUDIT.md`" and name the change in words; a
  reader can recover hashes from `git log`. When a fact stops being current, move it to a dated
  history section (`HANDOFF.md`/`VALIDATION.md`); gate counts may keep their numbers, the
  identifying hash belongs in the archive.
- **Hashes are allowed in dated archives and immutable identities** (`MERGE-AUDIT.md`,
  `MERGE-AUDIT-HISTORY.md`, `release-notes/`, `release-audits/`, dated snapshot sections, the
  root import, pinned third-party versions). Scene JSON `doc` prose is documentation too: no
  current-state hash or first-parent count, keep the `git log` command that regenerates the
  inventory.
