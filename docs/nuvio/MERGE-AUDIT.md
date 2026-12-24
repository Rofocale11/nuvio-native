# Nuvio Native upstream merge audit — current merge

A fresh `MERGE-AUDIT.md` is written for every upstream merge. The previous audit is appended to
`MERGE-AUDIT-HISTORY.md` under a heading naming its exact commit range and kept there for
reference only. This file records the current merge and the fork work layered on it until the next
audit rotation.

**Audit range:** `1fb66a948` (previous upstream merge point / upstream/main) → `afb4b4750`
(upstream release `v0.11.0`, 2026-12-21): 87 upstream commits, 697 files changed, 92,742
insertions and 17,874 deletions. Worktree branch `merge/upstream-v0.11.0`; resolved from the fork
base with a clean redo (the first merge resolution was discarded). Worktree branch pushed to GitHub; product branch: not yet landed.

## Resolution policy applied

Both sides were taken where they could coexist. The fork wins on branding, app identity, the
in-process PMS shim, Nuvio account/watch-state and the Nuvio Streams picker. Upstream's Plex
Companion, Plex profile/roster/avatar, ProductExtension/Store seam and Płyń rebrand were not wired
into the fork.

Fork behavior preserved through the clean merge:

- **Update checks** read the fork's release manifest and allow only fork GitHub/Pages hosts.
  Parser and allowlist tests cover the fork asset.
- **Subtitle style controls** are per-profile and wired in Settings → Audio & Subtitles and in
  the player's Subtitles → Style menu: Font (`Inter`, `LG Display`, `Arimo`), Edge (`None`,
  `Outline`, `Thick Outline`, `Drop Shadow`, `Outline + Shadow`) and Background (`Off`,
  `Translucent`, `Solid`). The synthesized ASS header consumes the selected style, and the
  upstream subtitle-style preview page is present and wired to the fork preferences.
- **Subtitle position** keeps the fork's `Auto` rung and lowered Low/Middle/High presets
  (15 / 135 / 255 px), including the letterbox-aware Auto lift through the HUD band, ASS
  alignment, player overlay, and style preview.
- **Watch Party** is restored and adapted to Nuvio content: OWP protocol plus fork adapter,
  room/join screens, Account menu row, Settings routing, player overlay room panel, room prompts,
  and transport/seek/speed routing through the active room. The Nuvio media resolver maps OWP
  descriptors onto the shim catalogue rows and streams.
- **Subtitle assets** (`pkg/subfont-arimo-bold.ttf`, CA bundle, subtitle background scene images)
  are shipped in the fork package.

## Conflicts and regressions resolved

- Restored fork auth/data behavior and merge test fixtures; dropped unwired upstream feature
  files left by the merge.
- Updated preference census tests for the added subtitle style rows:
  per-profile fallbacks `24 → 27`, descriptors `38 → 41`, with garbage fixtures for
  `subtitle_font`, `subtitle_edge`, `subtitle_background`.
- Updated Settings Audio & Subtitles picker tests for the three new picker kinds.
- Updated the More menu placement expectations after adding the Watch Party row.
- Restored the Arimo font and TLS CA bundle after the full suite exposed missing assets.
- Allowed public Watch Party relays in debug builds after the notice is accepted; the TV logs
  showed relay attempts while the debug build refused them locally. Updated the relay test.
- Fixed hostsim dead-code warnings in `watch_party`.
- Added Font/Edge/Background rows to the player Subtitles → Style page and routed their picks
  through `route::select_subtitle_*`; the Style page height pin moved from 262 to 442.

## Non-commentable fork edits

- `tests/fixtures/replay/ALPHABET.json`: Watch Party accessibility namespaces added.
- `.claude/hooks/outbound-guard.py`: fork guard fingerprint restored.
- `rust-modules/Cargo.lock` and any generated proofs were left to their merged values; no new
  dependency was added by the fork wiring.

## Cherry-picked upstream commits (post-merge)

| upstream | local | subject | note |
|---|---|---|---|
| `282babf9a` | `this commit` | Home: the banner's Play and Info work after its shelf pages on (#1857) | clean 3-way apply; one hunk auto-merged into `app/content.rs` over the fork's surrounding content |
| `a112e3d60` | `this commit` | Focus: a remembered card whose key changed still takes the focus back (#1852) | clean 3-way apply over the fork's screen and focus content |
| `b4c13d892` | `this commit` | Card pages: step a held direction on the frame's clock, at an even pace (#1858) | modify/delete conflict on `app/lifecycle_rig_support.rs` (the fork removed that rig file); kept it deleted. All other files auto-merged |
| `979b12473` | `this commit` | ASS subtitles: an event of zero length is not shown (#1838) | clean 3-way apply, no conflicts |
| `2ccce4b1c` | `this commit` | Match a forced external text subtitle in Forced only (#1853) | conflicts in `route/{decision,decision_memory,plan,decision_track_memory_tests}.rs` and locales; kept fork's `sub_choice_standing`, combined it with upstream's Forced-only/source-ready logic, kept fork's relocated locale keys and applied the upstream copy text there, and kept the fork's `sub_choice` test field. Includes `sidecar::restore_stream` from `484835ac4` (see next row) |
| `484835ac4` | `this commit` | Tizen: carry external text sidecars and remote Auto on URI-only (#1824) | partial pick (dependency of #1853): took only the shared `player::sidecar::restore_stream` helper and its unit test; Tizen-specific changes not taken |
| `96439c4cf` | `this commit` | Deps: bump rust-toolchain and notices in /rust-modules (#1861) | conflicts in `THIRD-PARTY-NOTICES.md` (kept fork-only entries, took upstream libc/rustc rows), `base/src/task.rs` (kept fork's `spawn_off_frame_plan` beside upstream's `spawn_off_frame_sized`), and `route/decision.rs` (used upstream's sized resolve worker); the pinned toolchain was installed locally |

## Known gate state

Full `make check` passed on the amended merge tree: all 160 Python check steps, the 761-test
harness (2 skipped), and the cargo unit suites are green. The final tree also carries the
regenerated fork proof certificates in `ci/fork_proofs/` and the restored `public-roots.pem`
packaging entries. The branch has been pushed to GitHub.
