# Homebrew Channel repository

Nuvio Native publishes its own Homebrew Channel repository so a TV can find and update the app
without a direct `.ipk` install. It is an **unofficial** repository maintained in this fork only:
Nuvio Native is not in the default webosbrew catalogue and is not submitted there. Users add this
repository URL once in Homebrew Channel.

## Status

The feed is published from this repository's own GitHub Pages site at
`https://<owner>.github.io/<repo>/repo.json` — for this fork,
`https://rofocale11.github.io/nuvio-native/repo.json`. Pages must be enabled in the repository
settings with **GitHub Actions** as the source; until that is done, install from
[Releases](https://github.com/Rofocale11/nuvio-native/releases) with
[webOS Dev Manager](https://github.com/webosbrew/dev-manager-desktop) as the README describes.
No custom domain is used: the upstream `site/CNAME` (`plxnative.com`) was removed, and the feed
workflow never stages it.

## Install from the TV

1. Open **Homebrew Channel → Settings → Add repository** and enter the `repo.json` URL above.
2. Go back to **Browse**, open **Nuvio Native** and choose **Install**.
3. Sign in with your Nuvio account in the app so it can import addons and profiles and sync
   watch progress.

No root access is needed: the app runs jailed under Developer Mode. Developer Mode sessions
expire, and apps installed through them are removed when that happens — renew the session or
reinstall.

If the set already carries a higher-numbered manual Nuvio Native build, remove it first. The
fork's own release line starts at 0.1.x, so Homebrew Channel compares version strings and will not
offer 0.1.1 as an update to a 0.10.0 install.

## How it is produced

- `build-ipk.yml` runs `webosbrew-gen-manifest` for every tagged release and attaches
  `com.nuvionative.app.manifest.json` beside the `.ipk` and `ipk.sha256`.
- `.github/workflows/homebrew-repo.yml` reads the newest release after it is published, validates
  the manifest against its IPK (id, version, SHA256, size, root requirement) and writes
  `repo.json`, the manifest, a short description page and a small index into the Pages artifact.
  A release that predates the manifest is handled by generating one locally from the published
  IPK, so older releases can still be served without editing the release itself.
- `ci/nuvio_homebrew.py` is the generator and validator. `python3 ci/nuvio_homebrew.py --selftest`
  is a `make check` gate. The Homebrew Channel verifies the SHA256 on the television; a manifest
  that disagrees with its IPK is refused here rather than served.
- Every new release keeps the manifest as a stable release asset, so the feed needs no catalogue
  entry. NOTE on triggering: a `release: published` event does NOT fire for a release created by
  `build-ipk.yml`, because GitHub never starts a workflow from an event caused by `GITHUB_TOKEN`.
  The feed is therefore chained on `workflow_run`: it runs when `build-ipk` completes successfully
  on a `v*` tag push. There is no `push` trigger: editing this workflow,
  `ci/nuvio_homebrew.py`, `ci/dependencies.json` or `ci/check-python-steps.txt` does not rebuild
  the feed — only a successful `v*` `build-ipk` run or a manual dispatch does. Manual re-run
  (and checking `https://rofocale11.github.io/nuvio-native/com.nuvionative.app.manifest.json`
  serves the new version with matching sha256) stays available:
  `gh workflow run homebrew-repo.yml -R Rofocale11/nuvio-native`.
