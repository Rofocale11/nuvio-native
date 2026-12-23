# Writing a Nuvio Native release note

Fork-owned standard, under `docs/nuvio/release-notes/`. The file `vX.Y.Z.md` is the body CI
publishes for a television owner: what changed, whether they must act, whether it works on their
set, and what is still broken. It is short. The evidence belongs in
[`docs/nuvio/release-audits/`](../release-audits/README.md), not here.

Upstream's `docs/release-notes/` holds upstream's Plex release history. Do not edit it and do not
copy its product claims into a fork note. The relevant runbook is [`docs/nuvio/RELEASE.md`](../RELEASE.md).

## Non-negotiable rules

`ci/check-package.py --lint-note <file>` enforces the mechanical half. It is path-agnostic, so a
fork note can and must be graded with it before the version bump.

- **Do not hard-wrap prose.** One source line per paragraph or list item, however long. GitHub
  wraps it. Fenced code and HTML comments are excluded from this check.
- **Links must be absolute.** A release body resolves no repository-relative path. Use
  `https://github.com/Rofocale11/nuvio-native/...` and full external URLs.
- **No emoji.** The em dash, ellipsis and arrow used elsewhere in the repo are fine.
- **No `@mentions`.** GitHub lists mentioned people as release contributors. Write a profile link:
  `[name](https://github.com/name)`.
- **One literal 64-hex sha256 is allowed**: the `__IPK_SHA256__` sentinel. Never type a package
  hash into the tracked note. This fork's workflow does not substitute it; keep the sentinel in the
  file and replace it only when you paste the note into the published GitHub Release description,
  using `pkg/ipk.sha256`. A stray hash in the tracked note is either stale or fabricated, and both
  are defects this standard exists to end.
- **No `webOS N` without evidence in the repo.** One verified television moves one compatibility
  line; a firmware "should work" moves none. The static loader check grades startup, not playback.
- **No audit sections here.** `## Package facts`, `## Source for the bundled FFmpeg`,
  `## Checking what you downloaded` and `## Still the same scope` belong in the audit.

## Shape

Start from [`TEMPLATE.md`](TEMPLATE.md). In order, and delete the sections that do not apply:

1. `# vX.Y.Z — <short theme>` becomes the GitHub Release title when you paste this note into the
   published description. Write it anyway; it makes the file read as a complete document.
2. An action section first, when one fires — titled with the reader's action, not our defect.
3. `## Breaking`, when something stops working for somebody.
4. `## What's new` for user-visible capability, in effects not implementation.
5. `## Fixed` for what the reader would have observed.
6. `## Compatibility`, one line per tier, using only **verified by watching it**, **reported by
   someone else** (with a profile link, set, version and date), or **starts, and nothing further is
   known**. A static check never becomes a playback claim.
7. `## Known issues` for real defects in this version, with where they were measured.
8. `## Help test this release` when hardware nobody here has would change what we know.
9. `## Installing` — always. Same fixed shape, adapted to `com.nuvionative.app_X.Y.Z_arm.ipk`, the
   unsigned-binary sha256 warning, and a link to this fork's audit. Keep the Developer Mode expiry
   note: a renewed Developer Mode removes the apps installed through it.

GitHub appends `**Full Changelog**` after the file. Never type it.

## Fork-specific constraints

- The product is **Nuvio Native**. No user-facing line may call it a Plex client, name a Plex
  server or account the viewer uses, or print the old `PlxNative` name except when recording history or upstream attribution. Brand copy
  lives in `nuvio-locales/brand.json`, not in an upstream locale file.
- The About page must keep the exact TMDB notice, the TMDB mark and the BetterPosters credit, and
  state that this is a fork of Płyń (formerly PlxNative) under GPL-3.0-or-later with upstream's © Gleb Linnik
  attribution intact.
- Wire identifiers (`X-Plex-*`, `ratingKey`, PMS routes, `PRODUCT`) stay upstream's. Rebranding must
  not change a byte on the wire, and a note must not imply otherwise.
- Do not promise Stremio addon sources anywhere except the Streams menu.
- State honestly that addon streams come from public addons and that torrent streams need the
  in-process Nuvio Engine; point at the audit for what was actually measured.
