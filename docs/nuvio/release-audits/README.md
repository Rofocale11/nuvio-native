# Writing a Nuvio Native release audit

Fork-owned standard, under `docs/nuvio/release-audits/`. This is the evidence behind the
owner-facing note in [`docs/nuvio/release-notes/`](../release-notes/README.md): what was actually
in the package, what was verified on which television, which third-party reports the compatibility
claim rests on, and what this release deliberately did not do. The runbook is
[`docs/nuvio/RELEASE.md`](../RELEASE.md).

Upstream's `docs/release-audits/` holds upstream's Plex release history. Do not edit it.

## The split

The audit has two halves and one editing rule:

- **Authored half** — written by a person and committed with the version bump. Device evidence,
  external reports, compatibility movements, known issues with provenance, release configuration,
  deliberate omissions. `ci/check-package.py --lint-audit <file>` grades the mechanical part of it.
- **Generated half** — the block between `<!-- BEGIN GENERATED -->` and
  `<!-- END GENERATED -->` is filled from the bytes of the published `.ipk` by
  `ci/gen-release-audit.py`. This fork's `build-ipk.yml` does **not** do it automatically: after the
  Release, download the asset and run
  `ci/gen-release-audit.py --tag vX.Y.Z --dist /tmp/vX.Y.Z --write`, then commit the completed audit.
  Never type a hash, a size, a file list, a `DT_NEEDED` entry or a firmware verdict anywhere in
  this file. An audit whose generated block is still the template placeholder means nobody filled
  it.

Preview the generated half at any time against a published asset:

```sh
gh release download vA.B.C -D /tmp/vA.B.C
ci/gen-release-audit.py --tag vA.B.C --dist /tmp/vA.B.C
```

## Authored sections

1. **Device test evidence** — the only grade of whether video plays and the only thing here a
   machine cannot produce. Name the television, the backend it ran against, the suite and result,
   and anything watched by hand that the suites do not cover. Say what the runs do not settle.
2. **External compatibility reports known at release time** — every third-party report the claim
   rests on, as a profile link, with set, platform release, version, date and what was seen. Never
   generalise one to its neighbours. If there are none, say so; that is itself a fact.
3. **Compatibility tiers, and what moved** — one television moves one line. A static loader check
   never moves a playback line.
4. **Known issues at release, with provenance** — where each was measured, on what, and whether
   this release changes it. The note carries the sentence a reader needs; this is where the
   measurement lives.
5. **Deliberately not done** — a fix that was proven and not taken, a check that does not run, a
   claim that was available and was not made. State it here rather than letting a reviewer find it.
6. **Release configuration** — stable id, flavour, cargo features, who built it, toolchain, and
   anything unusual. "None" is a claim too; write it.

## Honest scope for this fork

The host loop (`tools/nuvio-sim.py`, `tools/nuvio-sim-scenes.py`) is sealed and deterministic, but it
is a host. It cannot prove LG decoding, text rasterization, video-plane composition, frame rate,
TV timing, account writes or durability reboots. The exact unpinned list lives in
`tests/nuvio-fork-scenes.json` under `doc.behaviors_with_no_host_scenario`; quote it rather than
inventing a boundary.

Two recurring traps:

- A host scene suite PASS includes visual pins the runner grades only on logs and a11y ids. Open the
  PNG. If a pin is a false positive or only half covered, record that here, not as a pass.
- The stable install runs older code than the branch until a release is deployed. Evidence from the
  set belongs to the tree that was on the set, not to the commit being released.

A note is not living documentation and neither is an audit. A correction is a dated erratum in that
release's own file; a later discovery gets a later release.
