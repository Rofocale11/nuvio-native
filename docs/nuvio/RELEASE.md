# Releasing Nuvio Native

The short version, written for this fork's actual workflow. You do **not** use upstream's
`release.yml`. Everything you need is `.github/workflows/build-ipk.yml`, already fork-owned.

**CI** just means "GitHub runs a build for you on a cloud machine when something happens." For you,
that something is either pressing a button or pushing a `v*` tag. The recipe is `build-ipk.yml`;
the machine is a free ARM runner; the result is the `.ipk` file plus a GitHub Release.

## What your workflow already does

`.github/workflows/build-ipk.yml`:

- **Manual run** (Actions → build-ipk → Run workflow, pick `stable`): builds the ARM package and
  uploads it as an artifact. No release is created. Use this to check a build first.
- **Push a tag like `v0.1.0`**: builds the same package, then runs the tagged-release gates (ELF
  check, binary size, font hinting, webosbrew compatibility, firmware load matrix) and attaches the
  `.ipk` and `ipk.sha256` to a GitHub Release.
- Before either build it runs `ci/check-package.py`, which checks that the three version files
  agree and that both release documents exist. After packaging it runs it again on the real bytes.
- The tag must equal the version in the files, or the build stops.

So the heavy lifting is done. Your job is to choose the version, have the note/audit ready, tag,
and confirm the workflow result. Installing on the TV is a separate, explicitly authorised
action (see the prompt contract below), not part of saying "release vX.Y.Z".

## Versioning: the fork's own 0.1.x line

The first public fork release is **v0.1.0**. The version files inherited 0.10.0 from the upstream
merge; the release bumps them down to 0.1.0 to start the fork's own line. The tooling accepts only
`X.Y.Z`, so the format stays upstream's even though the lineage is now the fork's.

- **Downgrade.** 0.1.0 is lower than the manual 0.10.0 stable build already on the TV. The TV may
  refuse to install it over that build, so the note tells anyone upgrading to remove the old app
  first. This is a deliberate cost of starting a clean fork line; do not silently reuse it.
- **Occupied gate paths.** Upstream's first Plex release left `docs/release-notes/v0.1.0.md` and
  `docs/release-audits/v0.1.0.md` in the tree. Those two files must be replaced by mirrored
  copies of the fork's documents under `docs/nuvio/`, and that replacement recorded in
  `MERGE-AUDIT.md`. The
  originals remain recoverable from upstream's repository and this fork's history.
- **Lineage is recorded, not numbered.** `MERGE-AUDIT.md` names the exact upstream merge and what
  was kept. The app's identity comes from `com.nuvionative.app`, the product name and the About
  attribution, not from sharing upstream's version number.
- Later releases increment this fork's own line: 0.1.1, 0.2.0, and so on. The tag always equals the
  three version files, and the two mirrored copies move with each release.

## What the owner says, and what the agent does

An owner who says **"release vX.Y.Z"** has authorised preparation, the commit, pushing the branch,
creating the tag and pushing it, and watching the workflow. It does **not** authorise a TV deploy,
a stable install, a force-push, a hand-made GitHub Release, or a different version number. The
agent reads this file and follows it; nothing is left to memory.

1. Confirm the tree is clean, on `nuvio-native`, and in sync with origin. Run
   `./tools/cut-release-nuvio.sh [--replace] X.Y.Z`. It bumps the three version files, scaffolds the
   note and audit, adds the two mirrored copies and runs the linters. `--replace` is only needed when
   upstream already occupies a gate path, as it does for v0.1.0.
2. Fill the note. For the first fork release, `docs/nuvio/FEATURE.md` is the source for `What's new`:
   the whole fork is new. For later releases, use `git log v<previous>..HEAD` and write only
   user-visible changes since that tag. The note is the published body: it carries no
   device-verification caveats and no draft or "do not publish" lines. Status and evidence belong
   in the audit.
3. Fill the audit with the gate results actually observed, the device evidence that exists (or its
   absence), the honest-scope list from `tests/nuvio-fork-scenes.json`, and known issues. Leave the
   generated block alone.
4. Run the gates on that exact tree: `make check`, `make check-nodef`, the scene suite with its
   visual PNGs opened, and `ci/check-package.py`. Record the results; a pass on an earlier tree is
   not evidence for this one.
5. Commit as `release: vX.Y.Z`, push the branch, then tag and push the tag. Watch Actions →
   build-ipk and report each job's conclusion and the asset uploaders.
6. Stop. Tell the owner the Release is up; installing it on the TV is a separate, explicitly
   authorised action under the TV lock.

Later releases advance the fork's own line: 0.1.1, 0.1.2, 0.2.0. The script, the two mirrored
copies and the tag always carry the same number.

## The five steps

1. **Version.** Bump all three together: `pkg/appinfo.json`, `ipkroot/ctl/control`,
   `rust-modules/Cargo.toml`. The tree is at **0.1.2**; later releases increment this fork's own
   0.1.x line. The owner decided on 2026-11-29 that the line starts at 0.1.0; the upstream lineage
   is recorded in `MERGE-AUDIT.md`, not in the version string. For v0.1.0 the number was **lower**
   than the installed manual 0.10.0 build, so its note told upgraders to remove it first; and
   upstream's Plex v0.1.0 note and audit occupied the two gate paths, so that release's preparation
   replaced them with mirrored copies and recorded it in `MERGE-AUDIT.md`.
2. **Write the documents.** Copy the templates in `docs/nuvio/release-notes/` and
   `docs/nuvio/release-audits/` to `vX.Y.Z.md`, fill them in, and keep them under `docs/nuvio/`.
   Run the two linters before committing:
   `python3 ci/check-package.py --lint-note docs/nuvio/release-notes/vX.Y.Z.md` and
   `python3 ci/check-package.py --lint-audit docs/nuvio/release-audits/vX.Y.Z.md`.
3. **Mirror the two documents.** `ci/check-package.py` looks for the note and audit at
   `docs/release-notes/vX.Y.Z.md` and `docs/release-audits/vX.Y.Z.md`, hardcoded, and
   `ci/source_bundle.py` refuses symlinks in tracked files. The canonical docs stay under
   `docs/nuvio/`; the preparation script copies them to the two gate paths. `ci/test_nuvio_release_docs.py`
   fails `make check` if a mirror is missing or differs. For v0.1.0 upstream's Plex documents
   already sat at those paths, so the preparation used `--replace` and recorded it in
   `MERGE-AUDIT.md`.
4. **Commit, push, tag.** Commit the version bump, documents and mirrors together. Push the branch.
   Then `git tag vX.Y.Z` and `git push origin vX.Y.Z`. Watch Actions → build-ipk. If the run is
   red, fix it and make a new tag — a public stable tag is never deleted or reused.
5. **Publish and install.** The workflow attaches the `.ipk`, `ipk.sha256` and the Homebrew
   Channel manifest `com.nuvionative.app.manifest.json` to the Release. Its body is rendered by
   CI from the committed note at the gate path (`dist/body.md`: leading heading stripped,
   `__IPK_SHA256__` already substituted with the built `.ipk` hash; `generate_release_notes: true`
   only appends GitHub's generated notes after it), so no manual Release-body edit is needed.
   **Install only under a separate explicit authorisation** (the prompt contract above does not
   include it): download the real `.ipk`, install it on the stable TV under the TV lock, and
   confirm the event log's first line says the stable id and `features=release`. Hash comparison
   alone cannot tell the two installs apart, since both
   binaries are named `plxnative`.

After publication, `.github/workflows/homebrew-repo.yml` serves the release through the fork's own
Homebrew Channel repository. See `HOMEBREW.md` for the feed URL, the TV-side install steps and the
Pages prerequisite; do not describe the feed as live before Pages is enabled and a deployment has
succeeded. The manifest must stay a release asset: the feed serves that asset from a stable URL, and
users add the repository manually rather than through the default catalogue.

Oracle for this fork: `docs/nuvio/HANDOFF.md` records how earlier stable builds were made
(`make FLAVOR=stable RELEASE=1 ipk`). The workflow does that same build, on a clean machine, with
the gates attached — which is why a hand-run `make` is fine for testing but not the thing to ship.

## Gates you still own

The workflow cannot put the app on your television or watch it. Before calling the release good:

- `make check` and `make check-nodef` on the exact commit you tagged.
- `python3 tools/nuvio-sim-scenes.py --scenes tests/nuvio-fork-scenes.json --quick`, and **open the
  PNGs** for the visual pins — the runner grades logs and a11y ids, not pixels. Two known gaps are
  recorded there: `sc-s11-p2p-gate` is a false positive against the HTTP fixture, and S14 has no
  player shot.
- Device confirmation on the stable install, under the TV lock, for what this release changed.

## The honest boundary

A host simulator pass proves navigation, log lines and ordering. It does **not** prove LG decoding,
text rasterization, video-plane composition, frame rate, account writes or durability reboots. The
exact list of behaviors with no host pin is in `tests/nuvio-fork-scenes.json` under
`doc.behaviors_with_no_host_scenario`. Quote it in the audit; do not claim across it. One television
moves one compatibility line, and a static loader check never becomes a playback claim.

A published note gets **errata, not edits**: append a dated correction if something turns out
wrong, because somebody may already have acted on it. Never delete a public stable tag.
