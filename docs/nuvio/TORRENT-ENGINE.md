# The torrent engine: seedpipe behind the torrentengine facade

What actually downloads a Stremio torrent on the TV, how the app talks to it,
and where the bytes live. The engine is now **seedpipe** (pure Rust,
Apache-2.0), vendored at `vendor/seedpipe` and run in-process; the old C++
`libsbengine.so` (Nuvio Engine/libtorrent, `vendor/engine-sources`) is no
longer loaded by anything. The Rust facade the shim codes against kept its
name and its shape — `plx_stremio::torrentengine` — so the swap is contained in
that one module plus its build inputs.

```
plx_pmsshim (shim_media / shim_pms)
        ↓  torrentengine::{resolve_stream_with_season, warm, stats, …}
plx_stremio::torrentengine          facade: resolve/warm/stop semantics, stats block
        ↓  one tokio runtime owned by the facade
seedpipe-engine (vendored)     EngineConfig::tv(), RAM slab pool, no disk payload
seedpipe-httpd (vendored)      loopback byte-range server, /stream/{ih}/{file}
        ↓
127.0.0.1:<ephemeral> stream URL   consumed as a PMS Part redirect by the Feed demuxer
```

## 1. Build, loading and firmware posture

Seedpipe is vendored, not fetched: `vendor/seedpipe/README.vendored.md`
records the upstream commit and what was trimmed (library crates plus
seedpipe's three patched librqbit forks; no daemon binary, no persist
module, no tests). `plx_stremio` depends on `seedpipe-engine` (with its
`mse` feature, seedpipe's shipped default: protocol encryption preferred)
and `seedpipe-httpd` with no optional surfaces — no web UI, API docs,
DLNA or Lampa, only the byte-range stream routes. One deviation from a
plain path dependency is structural: upstream seedpipe resolves its three
patched librqbit forks through a `[patch.crates-io]` table in its own
workspace root, which Cargo ignores once seedpipe is a dependency of this
workspace, and our root manifest may not carry patch sections (the readonly
locked-source proof rejects source overrides). The vendored manifests
therefore refer to the forks — and to vendored `librqbit-core`,
`librqbit-peer-protocol` and `librqbit-tracker-comms`, whose own fork-facing
dependencies are steered the same way — as ordinary path dependencies, which
reproduces upstream's patched resolution exactly, registry originals
nowhere in the fork chain (only `librqbit-utp`'s dualstack-sockets remains
registry-sourced, byte-identical behaviour on Linux). `tools/update-seedpipe.sh`
re-applies this steering on every update.

There is no `dlopen` and therefore no firmware grading story any more:
the engine is compiled into the app like every other crate, and the
`fwcompat` question collapses to "does the ARM staticlib link", which the
cross-build answers directly. `torrentengine::available()` is the old gate's
replacement: on the television (where the engine is compiled in) it is
true before `start_engine` runs and false only after a failed start; on a
host build it is false until something calls `start_engine`, which keeps
host tests and the simulator in the old "no engine library" posture
unless a test opts in. Where `available()` is false, `torrent_server()`
returns `None` and `shim_media::rank` drops every torrent/magnet stream.
There is deliberately **no working Node fallback**, exactly as before.

Upgrading seedpipe is a vendor-tree replacement (`vendor/seedpipe/` plus
the lockfile), reviewed like any dependency change; upstream pins its
crates to exact versions in its workspace manifest, so a vendor bump can
move shared crates in `Cargo.lock` (serde's floor, url, syn did on the
initial import).

## 2. Boot lifecycle and directories

`app::boot::start_p2p_service()` runs only on ARM, non-hostsim, non-test:
it parks a thread that calls `torrentengine::start_engine(state, cache)`. The
two directory arguments are retained for the call site's sake and
**ignored** — boot still creates the `nuvio-p2p/payload` and state
directories, but seedpipe keeps no payload files and, in this build, no
state at all (see §3). A future slice can delete the directory plumbing
from boot; nothing reads those directories now.

`start_engine` builds one multi-thread tokio runtime, starts the engine
on it, binds seedpipe's HTTP server to an ephemeral loopback port, and
parks the handles in the facade's state. A failed runtime or bind latches
the facade into its unavailable state for the process. A parked stats
thread in boot keeps logging the same
`torrentengine: peers=… seeds=… down=…KB/s …` line every 10 s while something
moves; the fields are seedpipe counters mapped onto the old stats block
(§4). `stop_engine()` (boot teardown) sends the HTTP server its shutdown,
awaits `Engine::shutdown`, and drops the runtime.

## 3. Configuration: the upstream TV profile, burst off

The engine runs upstream's measured small-host profile verbatim —
`EngineConfig::tv()` is the single source: 32 MiB payload cache, 40 peers
per torrent, 16 concurrent dials, 3 replacement dials, one hash thread,
and `SchedConfig::tv()` (including the 4 MiB read-ahead gate after
open-range seeks, which matters because our demuxer seeks the way players
do). Discovery defaults are upstream's: DHT, public trackers and local
discovery on, an ephemeral all-interfaces peer port with UPnP/NAT-PMP
mapping, MSE preferred. Two embedder overrides, both "less than
upstream", complete the configuration (`torrentengine::tv_config`):

| Field | TV profile | Here | Why |
|---|---|---|---|
| `cache_bytes` | 32 MiB | 32 MiB | the payload bound, RAM slabs |
| `cache_burst_bytes` | 128 MiB | **0 (off)** | burst only grows as far as an allowance the embedder grants after measuring free memory; mid-film this set has none to grant, and 0 makes the ceiling itself deny growth |
| `update_check` | true | **false** | the daemon's daily GitHub check; an embedded engine does not do it |
| `encryption` | Prefer (with `mse`) | Prefer | explicit, same value |

Two upstream rules are deliberately **not** patched, because they are the
bound's honesty mechanism rather than tuning knobs:

- **Effective cap.** The payload cap is raised to 4 pieces of the
  largest-piece torrent loaded, up to upstream's 256 MiB ceiling. At the
  32 MiB cache, ordinary torrents (pieces up to 8 MiB) hold at 32 MiB;
  the rare 16 MiB-piece torrent raises the effective cap to 64 MiB while
  it is loaded (plus at most one emergency piece transiently) and the
  cap drops back when it unloads. No torrent is refused for its piece
  size below a 64 MiB piece.
- **Persistence via `Engine::restore`, in the one store.** The engine
  starts with `Engine::start_with_store` over a `MetaStore` backed by a
  `torrent_engine` table in `nuvio.redb` (records, info dictionaries and
  named values; record format ported from upstream persist-redb), falling
  back to upstream's in-memory `MemStore` when no app store is installed
  (host tests). `restore()` registers stored records unloaded at start;
  `add_link` loads them on demand, so a torrent present at exit comes back
  with metadata and saved peers instead of a cold fetch. Player-leave and
  source switches *retire* torrents rather than removing them: the engine's
  idle sweeper unloads idle actors back to their records (`idle_unload` is
  zero in the TV config — slept, peer-disconnected, pool charge freed,
  record kept), so the next play and the next launch both restore instead
  of fetching cold. Only an explicit `remove` deletes a record. Payload
  pieces themselves are never persisted (RAM pool only).

Upload is capped at 2 MiB/s (`torrentengine::limits`, applied by
`resume_foreground` at every play head); download is unlimited there.
`torrentengine::setting` (the old libtorrent knob door) always answers false:
seedpipe's budgets are `EngineConfig` fields fixed at start.

## 4. The facade mapping

| Facade call | Seedpipe behaviour underneath |
|---|---|
| `open(magnet, ih)` | spawns `Engine::add_link` on the runtime and returns at once; duplicate opens join the same in-flight add. A failed add is recorded by hash for `files_into`/`error`. |
| `warm(ih)` | `open` with a synthesized bare magnet. No prebuffer session, no reader: the swarm dials and metadata resolves, the scheduler has nothing to pull. Dial-only, as the resume contract requires. |
| `files_into(ih, buf)` | the handle's file list, padding files filtered out, paths `/`-joined. `Ok(0)` while metadata is in flight, `Err` once the add failed or the actor did. |
| `stream(ih, idx, url)` | `http://127.0.0.1:<port>/stream/{hash}/{real_idx}` the moment metadata exists (`real_idx` maps the filtered list back over padding). There is no prepared-stream state: reads block per piece in the engine. |
| `resolve_open` prebuffer | opens a seedpipe prebuffer session on the picked file, then waits on the session's own `prebuffer_status` for 1 MiB ready (§5). The session is what makes the scheduler fetch; a bare URL fetches nothing. |
| `remove(ih)` / `remove_all()` | `Engine::remove`, run to completion (bounded 5 s) from non-runtime threads so the next resolve's baseline cannot count the removed torrent's last bytes. |
| `stats()` | per-torrent counters summed; pool stats converted from 64 KiB slabs to bytes (`window`/`mem_cache_used` both read the one charged-payload figure — seedpipe keeps a single copy); `scheduled` counts pieces left in the active stream's range; rates are sampled from counter deltas. |
| `error(ih)` | the recorded add failure, else the handle's actor failure, else empty. |
| stored records | kept newest-first by `added_at`, bounded (`MAX_STORED_TORRENTS`); removal deletes a record, retirement (player-leave/switch) keeps it. |

`pick_file`, the `(hash, file_idx)` active-stream identity, `remember`,
and the play-head sweep are unchanged pure logic and keep their tests.

## 5. From a stream to a playable URL

`shim_media::playable_url` turns a torrent stream into the marker
`torrent:<info hash>` and marks its PMS `Media` row `p2p: true`. At play
time:

1. `Shim::open_url` returns an HTTP URL unchanged; a marker goes through
   `cached_open_url` first.
2. `torrent_server()` is checked **before** the engine branch, so
   turning P2P off drops every torrent even though the engine is running.
3. `resolve_with_torrentengine_inner` takes the lowercase hash from
   `torrent::info_hash` and builds the magnet (the stream's own, else
   trackers from `peer_sources`, else a bare DHT magnet); `file_idx` is
   the preferred file; season/episode feed the facade's file pick.
4. `torrentengine::resolve_stream_with_season(…, 30_000)`:
   - `reset_session_download()` and `resume_foreground()` (download
     unlimited, upload 2 MiB/s);
   - `sweep_others(ih)` retires every OTHER torrent this facade has open
     — the previous title and every swarm warmed while browsing — before
     the metadata wait, so nothing else pulls through Preparing;
   - `open()` starts (or joins) the add; poll `files_into` every 100 ms
     until metadata arrives or the 30 s deadline;
   - pick the file (explicit index, else season/episode name match, else
     largest), `remember()` it (removing the previously active torrent
     on a hash switch), open its prebuffer session;
   - take the loopback URL, then the prebuffer gate: poll the session's
     `prebuffer_status` until **1 MiB contiguous-ready** (or its whole
     target), capped at 10 s and the resolve deadline — except a
     same-hash retry, which
     skips it. Advisory, never a gate on playback: a slow swarm still
     gets its URL as soon as the immutable info arrives, and the player's
     own startup prime (upstream's accepted-depth gate) is what holds the
     first frame. The gate is deliberately small because seedpipe reads
     block per piece, so the player's own buffering can start while the
     lookahead is still in flight;
   - one `torrentengine: <hash12> metadata …ms (n files, index …) -> url …ms
     -> prebuffer … -> resolve …ms` line per stream, plus
     `torrentengine: serving … via engine (file …)` from the shim.

**Cached URLs are torrent-scoped**, as they were under the C++ engine:
`remember` retires the old torrent (actor unloaded to its stored record) and its `/stream/{ih}/{file}` then
answers 404. `engine_url_is_current` compares the marker's hash with
`torrentengine::active_hash()` and drops a stale cached URL so the caller
resolves again. Note the port is ephemeral per engine start, so a cached
URL also dies at a restart — the active-hash check covers that too
(`stop_background` clears the active hash).

Fork Nuvio: a **season pack is one hash with many file indexes**; the
active identity is `(hash, file_idx)`. A file switch needs no cleanup
step here: the URL names the file index, the next episode's reads open
their own reader, the previous file's prebuffer session leases out, and
the shared pool evicts pieces nobody is reading. (Under the C++ engine,
explicitly stopping the old stream or removing the torrent both broke
this handoff on the stable set; seedpipe has no per-file stream object
to stop.) The shim still retries a failed resolve once — re-open, wait
700 ms, same 30 s budget — which under seedpipe simply rejoins the
in-flight add.

## 6. Warming a resume before Play

`Shim::warm_remembered_torrent(rk)` stays as it was: best-effort, silent,
on a `p2p-warm` thread, requiring P2P on, a positive watch offset and a
remembered `last_stream` with a 40-hex `info_hash`. It calls
`torrentengine::warm(ih)` — swarm open, dial-only, no payload (see §4) — so
the peers are connected and metadata known before Play is pressed. The
record persists in `nuvio.redb`, so across a restart the warm finds
metadata and saved peers restored (loaded on demand); within a session the
swarm is already dialling. Either way the warm only primes the next Play. A detail read must never do more than this
(detail pages dial; they never pull payload through the engine).

## 7. Stopping, source changes and settings

`torrentengine::stop_background()` (when the player leaves) untracks every
torrent and clears `active_hash()`, but keeps their stored records: with no
reader, seedpipe sleeps the torrent (peers disconnect) and its idle sweeper
unloads it back to the record (`idle_unload` grace in `tv_config`), freeing the pool charge
without deleting metadata/peers. That replaces the old remove-everything
stop, which existed because libtorrent kept pulling its window at any cap
and stuttered Home; seedpipe's demand-driven pull needs no removal.
`resume_foreground()` runs at the head of every resolve and when the player
page appears.

The P2P switch lives in the one `nuvio.redb` store (`LocalSettings`, key
`settings`, camelCase `p2pEnabled`), defaults **ON**, applies live, and
is read by screens as `ScreenInputs::p2p_enabled` — never from the engine.

Diagnostics (`app/diagnostics/diagnostics_nuvio.rs`) reads the same
`EngineStats` block: swarm rows from the summed counters, refetch from
failed pieces, delivered from reader-served bytes.

## 8. Verification status

- Host: `plx_stremio` unit tests cover the TV-profile configuration
  (32 MiB cache, burst 0, update check off), the file pick, the
  switch/sweep rules and the prebuffer gate sizing; `plx_pmsshim`
  compiles and its marker/rank tests pass against the facade. An ignored
  facade smoke test (`the_engine_starts_stops_and_times_out_a_peerless_magnet`)
  starts the real engine on a host, checks the 32 MiB pool cap through
  `stats()`, times out a peerless magnet inside the caller's deadline,
  and stops cleanly.
- ARM: plain `make` (tvdev) and `make ARM_PROFILE=release` both link
  the armv7 binary with seedpipe compiled in (no `libsbengine` in its
  `NEEDED`). Budgets were raised in this change from the measured
  numbers (`ci/build-budgets.json`): stripped binary 33,071,316 bytes
  (limit 36,000,000; baseline was 23,570,672 against 26,000,000),
  packages 263 (limit 266), duplicate-version names 10 (limit 13);
  the growth is the vendored engine, its HTTP surface and their
  transitive crates, and removing the retired `.so` from packaging
  does not offset it. One local-only wart: `make ipk` on a developer
  machine fails `check-package.py`'s build-path scan on aws-lc's
  `__FILE__` strings (`/home/<user>/…`); CI's `/home/runner/…` paths
  are explicitly allowed by that checker, so the CI package job is
  unaffected.
- **Not yet proven:** payload through the facade against a loopback
  seeder (needs a tracker fixture so a magnet can reach a local seeder —
  the old host-seeder harness was C++-/libtorrent-shaped and retired
  with the engine), the binary running on the television, and
  `MemAvailable` mid-film on the set. Until the device run happens, no
  TV claim is made for this engine: seedpipe's own published TV evidence
  is an Android TV box, not webOS.
- Retired with the swap and removed in the follow-up cleanup:
  `vendor/engine-sources`, `ci/build-sbengine.sh`, `ci/build-openssl.sh`,
  `ci/cmake-toolchains/webos-arm.cmake`, `tools/host-engine-check.sh`,
  `tools/host_engine_seed.cpp`, the OpenSSL pin in
  `ci/dependencies.json`, and the libtorrent/Boost/OpenSSL licence
  texts. Neither the Makefile's `ipk`/`deploy` recipes nor the fork's
  CI package workflow builds or stages `libsbengine.so` any more (the
  workflow asserts its absence; the upstream `build-package.yml` is
  not this fork's to maintain), and `deploy` deletes a stale copy
  from the install directory.


## 9. Updating seedpipe from upstream

The vendored tree is a snapshot, not a submodule: updating it is one
scripted copy plus the usual dependency gates, and the facade in
`rust-modules/stremio/src/torrentengine.rs` is the only place that knows
seedpipe's API, so an upstream API change lands there and nowhere else.

1. Clone seedpipe (https://github.com/lieranderl/seedpipe) anywhere and
   check out the release tag or commit you want.
2. Run `tools/update-seedpipe.sh <checkout>`. It recopies the exact
   vendored surface (library crates, the three librqbit forks,
   `docs/openapi.yaml`, `LICENSE`), re-trims the workspace member list,
   vendors `librqbit-core`/`peer-protocol`/`tracker-comms` from the
   registry cache, steers every fork-facing dependency to the vendored
   paths (§1), drops upstream test dirs and lockfiles, and restamps the
   commit and version in `vendor/seedpipe/README.vendored.md`. Our only
   standing deltas from upstream in the tree are that member trim, the
   dropped test dirs, and the manifest steering — crate sources are
   otherwise unmodified, so a plain `diff` against the upstream checkout
   shows upstream's own changes and ours.
3. Regenerate the lockfile from `rust-modules/`
   (`CARGO_INCREMENTAL=0 cargo metadata --format-version 1 >/dev/null`).
   If upstream moved shared crates, the lockfile diff is the review
   surface. Then regenerate the fork proof certificates
   (`ci/fork_proofs/pins.py` has the exact commands) and re-pin their
   SHAs — a lockfile change invalidates both, and the machine-shape
   proof resolves types through them.
4. Run the gates: stremio and pmsshim tests, `make check-nodef`,
   `python3 ci/check-list-caps.py`, `python3 ci/check-module-layers.py`,
   `python3 ci/gen-third-party-notices.py --check` (classify any new
   crates in `ci/third-party-crates.json`), and re-measure
   `ci/build-budgets.json` if the graph moved.
5. `make ARM_PROFILE=release` — the cross-build is the real gate, as
   seedpipe pins a newer Rust than some of its edition/let-chains and MSRV require and
   its `Cargo.lock` is not carried.
