# Nuvio Native agent rules

Read this before changing anything in this checkout. The root `AGENTS.md` is upstream Płyń
(formerly PlxNative) guidance; everything below overrides it where the two disagree. Keep this
file short: a rule a test or check can enforce belongs in `ci/check-python-steps.txt`, not in
prose here.

## This is not a Plex client

Nuvio Native browses and plays Stremio addon streams through an in-process PMS-dialect shim.
`plex/`, `session/` and the PMS REST vocabulary are a compatibility boundary, not the product.
Never reintroduce a plex.tv account flow, a Plex server list, a Play Version disc for a Nuvio
item, or upstream's sign-in copy. Nuvio addon sources belong in the **Streams** menu only.

## Brand and attribution

The product is **Nuvio Native**. No user-facing string may describe it as a Plex client, name a
Plex server/account as the viewer's, or print the old `PlxNative` name except when recording history or upstream attribution. Brand
copy lives in `nuvio-locales/brand.json`, applied by
`rust-modules/os/build_support/catalog_brand.rs` during the catalog build — do not edit an
upstream `locales/<tag>/*.json` file for branding. The About page keeps the exact TMDB notice,
TMDB mark and PostersPlus credit, and states this is a fork of Płyń (formerly PlxNative) under
GPL-3.0-or-later with upstream's © Gleb Linnik attribution intact. Wire identifiers (`X-Plex-*`,
`ratingKey`, PMS routes, `plx_plex::plex::identity::PRODUCT`) stay upstream's: rebranding changes
no byte on the wire.

## Mark upstream files you touch — and only those

Ownership is decided by the live upstream tree: a path is upstream-owned exactly when it exists
on `upstream/main`. Check with `python3 tools/fork-file-owner.py <path>`; `--audit` finds
misplaced markers. Only upstream-owned paths can conflict on a merge.

- An edit to an upstream-owned file gets the literal `Fork Nuvio:` in a comment beside it, with
  a *why*: `// Fork Nuvio: the Nuvio account has no plex.tv row, so ...`.
- Never put `Fork Nuvio:` in a fork-only file (`pmsshim/`, `stremio/`, `nuvio-probe/`,
  `nuvio-store/`, …); use a plain why-comment there.
- Formats with no comment syntax (generated lockfiles, JSON, some Markdown) cannot hold the
  marker: record the edit in `docs/nuvio/MERGE-AUDIT.md` instead.
- Prefer a new fork-owned file or crate over editing an upstream one. When an upstream crate's
  private helpers are truly needed, put the feature in a new child module of that file
  (`play-feed/src/dash.rs` under `ff`, `appkit/src/more_menu/nuvio_streams.rs` under
  `more_menu.rs`, `src/app/nuvio_more.rs` under `app`), so the upstream diff is only a `mod`
  declaration and a small marked branch.
- Do not delete an upstream feature outright. Keep its code and decline to offer it on fork
  content, as with the player's quality ladder and the Nuvio Streams picker.

## Upstream merges

The acceptance specification for an upstream merge is `docs/nuvio/MERGE-POLICY.md`.

## One durable store

All persisted Nuvio Native state lives in the single `nuvio.redb` under `<data>/shim/`, as
tables in `plx_nuvio_store` — no separate files, no DB8 record, no `plxstorage` helper. Budget,
compaction, quarantine and legacy-migration details are in `AGENTS-REFERENCE.md`.

## Verification and device work

- **Do not run `make check` per slice.** Iterate with focused evidence; run `make check` once
  when the owner says to push. Commands, `make check-scenes`, and the ARM-cross-build rule are
  in `AGENTS-REFERENCE.md`.
- **Upstream state comes from the live remote, never a stale local ref.** Measurement steps are
  in `AGENTS-REFERENCE.md`.
- **The default loop is `nuviolive` on the host** (`nuvio-sim-loop` skill / `SIM-LOOP.md`); the
  device twin is `nuvio-tv-loop` / `TV-LOOP.md`. A simulator result is never a device claim.
- **The one TV.** Standing authorization: an agent may drive the **debug** install through
  `tools/nuvio-tv.py` under `TV-LOOP.md` (sealed `nuviolive`, no account writes, lock
  arbitration, sound muted). The stable install, any deploy, `PLX_TV_IN_USE_OK=1`,
  `ARM_PROFILE=release` outside a graded scene, and real-account or Watchlist-live writes need
  the owner in that session. The owner tests the TV unless they gave permission in the session;
  never boot a real account for screenshots. Details in `AGENTS-REFERENCE.md`.

## Commit and push

- The product branch is `nuvio-native`; no GitHub PRs for fork product work. `main` is a
  pristine reference only: never work on it, push product changes to it, or treat a stale local
  `main` as upstream truth.
- **Commits are not standing.** Never commit without the owner's approval in that session, and
  only make per-slice commits when the owner explicitly asked for them. A local commit is a
  checkpoint, not published history.
- Push only on the owner's explicit instruction in that session. Then: confirm a clean tree, run
  `make check` once, report the `test result:` lines, fix any red and amend into the same
  unpublished commit, and push only when green.
- Before a feature's first push with commit approval, fold its unpublished slices (by explicit
  range) into one thematic commit; split only at independently testable/revertible layers.
  Verify the folded tree equals the pre-fold tree. Never squash or amend pushed commits.
- **Every upstream cherry-pick is recorded in `docs/nuvio/MERGE-AUDIT.md` in the same commit**:
  upstream sha, subject, local sha, and any adaptation or surrounding divergence, under
  `Cherry-picked upstream commits`. At each merge, check every row and update the note.
- Red, explicit per action: any commit without approval, an unrequested per-slice commit, stable
  install/deploy/release, `PLX_TV_IN_USE_OK=1`, real-account or Watchlist-live writes, force-push
  or rewriting pushed history.

## Reference

- `docs/nuvio/AGENTS-REFERENCE.md` — traps that cost real runs, documents of record, and commit-hash rules for fork documentation.
