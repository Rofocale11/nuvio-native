# Nuvio Native — account watch progress

Continue Watching is the account's, not the device's. The shim already kept a local resume point in
`nuvio.redb`; it now mirrors every timeline report into the Nuvio account's per-profile watch
history and merges what another device wrote back. Nothing about the player, the UI or the PMS
dialect changed: the app still reports `/:timeline` and still reads `/hubs/continueWatching`, with
the account as a second store behind those two endpoints.

## Shape

```
  player ──/:timeline──────────▶ Shim::push_watch_progress ──▶ Account::push_watch_progress
             (existing thread)      identity + throttle         session + profile
                                          │                           │ POST
                                          ▼                           ▼
                                   WatchState (redb)      /rest/v1/rpc/sync_push_watch_progress

  boot / profile switch ──▶ Shim::pull_account_watch ──▶ Account::pull_watch_progress
                              │  newer wins, row first     │ POST
                              ▼                            ▼
                           WatchState::merge_remote   /rest/v1/rpc/sync_pull_watch_progress
```

| piece | file |
|---|---|
| RPC bodies, row parsing, `WatchProgress` | `rust-modules/stremio/src/nuvio.rs` |
| session, profile resolution, watch sink | `rust-modules/pmsshim/src/shim_account.rs` |
| identity mapping, throttle, pull/merge, generation | `rust-modules/pmsshim/src/shim_pms.rs` |
| merge policy, account-key map | `rust-modules/pmsshim/src/shim_store.rs` |
| boot pull and sink installation | `rust-modules/pmsshim/src/shim_core.rs` |
| Home's re-read and deck adoption | `rust-modules/src/app/{nuvio,boot,run}.rs`, `rust-modules/data/src/stores/deck.rs` |

## The RPCs

All are Supabase functions on the same backend as My List, and all take `p_profile_id`, parsed by
the same `library_profile` guard, so a malformed profile is refused before a request is made.
Schemas below are the server API's documented shapes (`docs/server-api` on nuvio.tv); its
examples name content by `tmdb:` ids throughout, so a `tmdb:` string is an opaque content id the
server accepts — the shim still prefers the IMDb form whenever one resolves (see Identity) and
keeps the `tmdb:` fallback identical across every RPC rather than inventing a per-RPC rule.

- `sync_push_watch_progress` takes `p_entries`, at most 50 rows: `content_id`, `content_type`
  (`movie` | `series`), `video_id`, `season`, `episode`, `position`, `duration`, `last_watched`
  (unix **milliseconds**) and `progress_key`. Every id is checked as the batch is built: an unknown
  content type, an empty id, an id over 512 bytes or a control character refuses the whole batch.
- `sync_pull_watch_progress` takes `p_limit` (200) and returns the same rows. Field names are read
  in both `snake_case` and `camelCase` because the function's return type is not pinned to one.
  A reply that is not an array is a parse error, not an empty history — silently calling a backend
  change "nothing watched" would hide it.
- `sync_push_watched_items` takes `p_items`, at most 50 rows (the shim account layer chunks a
  whole-season mark into 50-row calls): `content_id`, `content_type`, `watched_at` (ms), and
  `title`/`season`/`episode` only when they apply. Upsert-only, non-destructive.
- `sync_delete_watched_items` takes `p_keys`: `content_id` plus `season`/`episode` for an episode.
- `sync_delete_watch_progress` takes one `p_progress_key`, or `p_keys` for a batch. This is the
  Continue Watching removal delete — no zero-position row is left behind.
- `sync_pull_watched_items` takes `p_page`/`p_page_size` (500), newest `watched_at` first, and
  returns `content_id`, `content_type`, `title`, `season`, `episode`, `watched_at`. The shim
  pages to a short page (bounded — see the pull section).

No response body is ever logged: these rows are a household's viewing record. A failed push logs
only its status code (`nuvio account: progress push failed status=N`) and changes nothing locally —
the local write already happened.

## Identity

**Nuvio names a title by IMDb id** (`tt0133093` for a film, `tt0903747` for a series); `tmdb:` is
its fallback. Its apps match Continue Watching on that form, so a `tmdb:` row they cannot match is
as good as missing. A local `tmdb:` catalog id is resolved through `TmdbClient` before pushing;
`tt…` ids are left untouched, and a title with neither (kitsu, …) does not sync.

`video_id` is the film's own id or the episode's addon id (`tt0903747:1:2`). Nuvio also keys an
episode by `content_id_s{season}e{episode}`, so season and episode are sent as their own fields and
in `progress_key` — without them every episode of the series overwrites the same row.

The same canonicalisation guards the local key table, in both directions: before the pull
interns the canonical (`tt…`) form of a title, it looks for a key already interned under the
other form (`tmdb:…`) whose id canonicalises to the same account id — and reuses that key,
tombstone and all, instead of interning a duplicate stamped 0 that would bypass the scrobbled
key's stamp. The scan runs only on a canonical miss, reads a snapshot (no lock held while ids
resolve through TMDB), and never rewrites a stored Keys row — it only declines to intern.
Where neither form resolves to the other (no TMDB answer), the duplicate can still be
interned; that needs a TMDB verdict by construction, not a guess.

A row from another Nuvio client may name its episode synthetically
(`__nuvio_episode__:S:E`) when the playback carried no addon episode id. The pull places it through
the series meta's season/episode, so it lands on the addon's real episode instead of a key no addon
can answer; a season/episode the series does not list is skipped rather than stored rowless.

`account_keys` is part of the same redb watch record: `"content_id|video_id" → ratingKey`, written
when this device pushes and when a pulled row actually merges. It is durable because the two sides
can name one episode differently, and rebuilding identity alone can intern a second ratingKey for
one episode. Rebuilding remains the fallback for a row no device here pushed; a pull that loses to
local state does not grow the map. A legacy `tmdb:` row is canonicalised to IMDb on the way back, so
an id written once as `tmdb:N` and once as `tt…` is one local card.

A season row and a whole-series row report nothing: neither has a single position of its own.

## Push

The timeline thread already wrote local progress off the reporting request. It now also calls
`push_watch_progress` after that write, so the account never sees a report the local state did not.
`watch_push_due` allows one landed push per item per 60 s while `state=playing`, and lets
`paused` or `stopped` through at once — that is the position a person returns to and the last
report of a session. The throttle map is capped at 512 items and cleared wholesale on overflow.

`removeFromContinueWatching` deletes the account row outright
(`sync_delete_watch_progress`, keyed by the same `progress_key` the push used) and stamps a
local tombstone (see Scrobble stamps below), so the card cannot come back even if that delete
fails or a pre-removal pull is already in flight. The local clear stands regardless of the
delete's outcome; a failed delete queues in the watch outbox below, like the progress push.

A manual scrobble is pushed to the account's watched history from exactly the identity the
progress push binds: mark-watched upserts `sync_push_watched_items`, mark-unwatched deletes
(`sync_delete_watched_items`), one row per leaf key a whole show/season mark expands to. The
watched-history rows carry no position, so they never touch Continue Watching directly — they
drive the per-title watched flag the pull below merges back. Either mark also deletes the
account's resume row for the leaf (`sync_delete_watch_progress`): the local scrobble clears the
resume point in both directions, and leaving the server row in place made the next pull its
only defence — a stamp comparison across clocks that a skewed stamp lost, resurrecting the
card or the resume point after relaunch. A timeline report past the ≥90% watched rule deletes
the account resume row the same way instead of pushing it; a failed delete queues in the
outbox and the tombstone floor below still beats the pre-mark row meanwhile.

A failed account push is no longer log-only. Each of the three pushes
(`sync_push_watch_progress`, the watched push/delete, and both progress deletes) keeps its
immediate RPC exactly as before, but on failure the op is queued in a durable watch outbox in
the same `nuvio.redb` (`Table::WatchOutbox`, typed in `shim_store.rs`): one pending op per
(family, profile, progress/leaf key), latest-wins — a progress upsert and a progress delete
for one key coalesce to the newer, while the watched op for the same leaf is a separate row
because a scrobble issues both RPCs. The 60-second playing throttle is now stamped only on a
landed push, so a failed report may retry sooner through drain rather than waiting out a
window earned by a call that never landed. Drain runs on worker threads only — at the head of
`pull_account_watch`'s `pmsshim-watch` thread and in a bounded batch after each successful
timeline push — replaying the queued payload through the same account calls (same
synthetic/signed-out refusal, same wire shapes), removing the row on success and backing off
(60 s doubling to an hour) on failure; ops drop after 24 hours from first enqueue or 8
attempts, the oldest drop past 512 pending ops, a queued progress upsert whose scrobble
generation has moved is dropped unreplayed, and a landed immediate push clears the pending op
it superseded. This is best-effort convergence, not a new correctness leg: the
`remote_stamps` tombstone floor below remains the backstop for anything the outbox drops.

## Pull

`pull_account_watch` runs on its own `pmsshim-watch` thread from three places: at boot, right after the
sink is installed (`shim_core::start_on`), whenever a profile is selected (a profile's history
is its own), and when the app returns to the foreground (`DidForeground` ->
`nuvio::refresh_account_cloud()` -> `Shim::refresh_account_cloud`), which forces the pull past the
15-minute window. That same foreground call starts `Account::revalidate_saved_library`: it pulls
My List in the background while preserving the painted rows, and if the rows changed it bumps
`content_generation` so Home and an open Watchlist re-read (the app re-reads a mounted Watchlist
page when that generation moves). The RPC has no "changed since" parameter, so a successful pull stamps
`account_watch_pulled_at:<profile>` in `InstallPrefs` — only after its merge has landed (stamping
before the row snapshots were collected meant a kill in that window left the stamp claiming a pull
whose rows never landed, and Continue Watching stayed missing until the window expired); a relaunch
inside the 15-minute window paints the already-durable watch rows and skips the pull, while a longer
gap re-pulls as before. A failed pull leaves the stamp alone so the next launch retries. A pull
fetched for one profile lands only in that profile's watch file: the merge re-checks the seated
slot under the watch lock, so a fast switch inside the pull window drops the rows (and the stamp)
instead of carrying one viewer's progress into another's shelf.

**The profile's addons are installed before that pull fires** (`Account::load_profile`). The pull
builds each resume point's row through the addon backend (`Shim::row`), and `WatchState::in_progress`
drops an entry whose row snapshot is missing. `load_profile` also drops the `library` guard before
firing the sink: the pull resolves its profile through that same lock, and holding it across the
call deadlocked on the first switch. A superseded load still installs neither addons nor history.

Each row is filtered cheapest-first: a zero position is dropped, the local stamp is compared before
any row snapshot is fetched, and only a merge that lands pays for `me.row(rk)` and a bind.
`WatchState::merge_remote` lets the newer side win, comparing `last_viewed_at` in seconds (the
account's milliseconds divided by 1000). `view_count` is never touched by a progress merge — a
finished title can take a resume point without being un-finished.

**Scrobble stamps.** Merge ties go to the remote side, so a local mark-unwatched or
Continue Watching removal stamps its row strictly newer than the stamp of the resume point it
ends (`max(now, previous_stamp + 1)` — `now` alone ties the push it supersedes when the viewer
acts in the same second). The pre-scrobble push therefore loses on the next pull instead of
resurrecting the card. The stamped row carries no resume point (`offset_ms == 0`), so the stamp
never enters Continue Watching ordering, which sorts only live resume points. A report queued
on the timeline worker before a scrobble is dropped the same way: submitting captures the
watch state's scrobble generation, every resume-point-ending transition bumps it, and the
worker refuses a report whose generation moved.

That floor was not enough on device: account stamps are minted by other clocks (the viewer's
phone/web client), so a tombstone computed from this TV's clock alone could sit *below* a
pre-mark row whose stamp merely came from a clock ahead of the TV's, and the next pull
resurrected it — watched and unwatched marks alike came back after relaunch. The watch record
now keeps `remote_stamps`, the highest account stamp ever pulled for each key (landed or
rejected, in both merges and in the pull loop's cheap gate), and every resume-ending
transition — mark-unwatched, mark-watched, Continue Watching removal, and the ≥90% natural
finish — floors its stamp above that maximum too (`max(now, prev + 1, seen + 1)`), so the
pre-mark row loses by construction whatever clock minted it. A genuinely newer account row
(stamp above the floor) still lands, as before.

**Watched pull.** The same thread first pulls `sync_pull_watched_items` (pages of 500 to a
short page, bounded at 20 pages — newest first, so the bound keeps the rows that matter) and
merges it separately, before the progress pull, each on its own failure: a watched failure
never gates resume points and theirs never gate it. A watched row lands only when its
`watched_at` seconds are **strictly newer** than the local stamp — so a local unwatched
tombstone above beats an older account watched row, while a newer watched row ends a stale
local resume point exactly like the local >=90% rule (`view_count` at least 1, `offset_ms`
cleared). Episodes resolve by season/episode through the series meta (a watched row carries
no video id); a whole-series row names no leaf and is skipped. Episode grouping is unchanged:
a series still surfaces through its newest episode.

**The pull also tells the client when it changed something.** A non-zero merge bumps
`Shim::content_generation`; the app polls that count once per frame and re-reads Home's hubs (and
invalidates library shelves) for each newly observed value. Without the count the merge landed
after Home's first `/hubs` and nothing asked again. A merge before any server is registered (a
first sign-in can do this) stays owed until the roster exists. Its baseline is captured at the top
of `construct`, before `activate_session` issues the first `/hubs`, not when the `App` literal is
built: otherwise a merge landing between the fetch and the literal reads as "already seen".

The re-read alone was not enough — the deck store must also adopt the cards. Home's first answer of
a fresh account is *empty* Continue Watching. `stores::deck::place` seated a source's lane on that
preview and marked it placed; the follow-up answer with rows was skipped as "already placed", so
Home stayed empty until the next launch, whose first answer already held the persisted rows.
`place` now treats a placed-but-empty lane as unplaced when a later preview brings cards.

## Last played source

The account mirror carries only the position. A resume that re-ranked from scratch often picked a
different file: seeders move, addon order moves, and the film's best source on Monday is not the
best source on Friday. The shim therefore keeps — **local to this TV, in the same `nuvio.redb` watch
record** — a stable identity of the stream each resume point last played:

- addon name, and for a torrent the `info_hash` + `file_idx` (the engine selects its file by that
  digest); for a direct/debrid stream the addon, file name, size and height. **Never the signed URL
  and never the arrival index:** debrid links expire on every re-resolution and the arrival index
  shifts as addons answer.
- The identity is written when a stream is actually probed at `/decision` (the play that starts),
  not on a detail read and not on every `/:timeline` tick. A failed probe records nothing.
- On the next play, `ranked()` promotes a still-offered stream matching that identity ahead of the
  best-ranked one. An explicit picker choice in the current slot outranks the memory, and a source
  the addons no longer offer falls back to plain ranking instead of promoting a dead pick. A Part
  id names a stream by arrival index, so the play queue deliberately does **not** re-select here:
  it must serve the file the viewer saw in the picker.
- `merge_remote` does not touch it: a position pulled from the account says where a viewer stopped,
  not which file this TV should prefer. A finished title, a scrobble or a Continue Watching removal
  clears it. Each episode is its own ratingKey, so an episode's *position* cannot bleed into
  another; the remembered **source** is deliberately per-series (`shim_source_memory.rs`), so a
  still-offered pick carries to the next episode of that series unless the viewer chooses a
  different source in the current slot.

## What is not covered

- The local watch state and account-key map live in `nuvio.redb` under the shim's data directory;
  a TV reboot keeps them only when `nuvio_data_dir()` resolves to a persistent path (the last
  fallback is `/tmp`). The boot pull still refreshes positions from the account.
- A row whose identity no local addon can resolve to a meta has no row snapshot and stays off
  Continue Watching.
- A zero-position progress row from another client is ignored on pull (it is not a tombstone
  the shim wrote — removals are real deletes now, see Push).
- Delta/cursor pull variants (`sync_pull_*_delta`, delta cursors), `get_sync_overview` and the
  home-catalog-settings and collections syncs are not wired; the snapshot pulls above cover
  bootstrap and the 15-minute re-pull window.
- Nothing is pushed while signed out. Host tests validate the RPC shapes; the push/pull contract
  follows Nuvio's own clients (WebOS `js/core/profile/watchProgressSyncService.js`, Android
  `core/sync/WatchProgressSyncService.kt`). Later (2026-11-25): owner verified it against a live
  account on the 7500PSC in both directions; see `VALIDATION.md`.

## Verification

Host tests (`cargo test --lib -p plx_pmsshim` from `rust-modules/`, on the pinned toolchain — `make test-crate` does not accept that crate — `C=plx_stremio`, `C=plx_data` via `make test-crate`, plus the app crate):

- `nuvio::progress_tests` — push body shape and profile scoping, `content_id_sNe` episode keys,
  the 50-row cap, validation before any request, row parsing from both field spellings.
- `shim_store::tests::merge_remote_takes_only_the_newer_side` (the never-binds-a-key half is
  `merge_remote`'s code path — it never calls `bind_account_key` — not a separate test).
- `shim_store::tests::an_unwatched_tombstone_beats_the_pre_scrobble_push_at_the_same_stamp`,
  `..._in_the_batch_merge`, `a_watched_scrobble_keeps_existing_merge_semantics_for_newer_rows`,
  `a_cleared_resume_point_beats_its_pre_removal_push_at_the_same_stamp` and
  `a_remote_watched_row_needs_a_strictly_newer_stamp_to_land` — the tombstone stamps and the
  watched-merge guard.
- `shim_pms::account_progress_tests::a_pulled_row_in_the_other_id_form_reuses_the_scrobbled_key`
  (both id-form directions), `a_timeline_report_queued_before_a_scrobble_does_not_reapply`,
  and `a_watched_row_resolves_to_the_canonical_local_key`.
- `nuvio::progress_tests` also pins the watched push/delete and progress-delete body shapes,
  batch refusal, and watched-row parsing.
- `shim_pms::account_progress_tests` — IMDb naming for a film and an episode, the throttle,
  synthetic-episode placement through season/episode, and bumping only on a real merge.
- `shim_account::tests::a_profile_load_installs_its_addons_before_it_pulls_watch`.
- `stores::deck::tests::a_lane_placed_on_an_empty_preview_adopts_the_cards_it_gets_later`.
- `shim_store::tests::last_stream_survives_a_reopen_and_clears_with_the_resume_point` — the pick is
  durable, an empty identity records nothing, and a finished title clears it.
- `shim_pms::account_progress_tests::a_remembered_torrent_promotes_even_when_ranking_demotes_it`
  and `a_missing_source_and_an_explicit_pick_steer_randomly_differently`.
- `app::run::account_content_tests` — a merge is owed once and only after a server exists.

**Verified on the 7500PSC (owner, 2026-11-25)** against a real account, in both directions: play
past a few minutes on the TV, then open the same title in the Nuvio webOS app and confirm the
position carried, and the reverse. See `VALIDATION.md`.
