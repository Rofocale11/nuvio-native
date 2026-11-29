<!--
Copy to docs/nuvio/release-audits/vX.Y.Z.md, fill in the AUTHORED half, and commit it with the fork
release note and the version bump. Delete these comments. The standard is README.md in this
directory; the runbook is docs/nuvio/RELEASE.md. Then add the CI-path pointer the runbook describes.

You are writing the half no command can produce: what a human saw on a television, what somebody
else reported, and what this release deliberately did not do. Everything measurable is generated
into the block at the bottom by ci/gen-release-audit.py during the release run — do not type a
hash, a size, a file list, a DT_NEEDED entry or a firmware verdict anywhere in this file.

Preview the generated half against a previous release at any time:
    gh release download vA.B.C -D /tmp/vA.B.C
    ci/gen-release-audit.py --tag vA.B.C --dist /tmp/vA.B.C

This is a Nuvio Native audit, not an upstream PlxNative one: the television runs the in-process
PMS-dialect shim and public Stremio addons, and the host result is never a device claim.
-->

# Release audit — vX.Y.Z

The evidence behind [the vX.Y.Z release note](https://github.com/Rofocale11/nuvio-native/blob/nuvio-native/docs/nuvio/release-notes/vX.Y.Z.md). Written for a webosbrew reviewer, a contributor auditing an old release, and us in a year. The section at the bottom is generated from the artifact that was published; everything above it was written by a person before the release ran.

## Device test evidence

<The only grade of whether video plays, and the only thing here a machine cannot produce.>

| | |
|---|---|
| television | <model, platform release as the set reports it, what LG markets the generation as> |
| backend | <in-process shim and addon set the suite ran against> |
| scene gate | `tools/nuvio-tv.py gate --scene <name>` — <result, cache state, date, and that it ran with ARM_PROFILE=release> |
| host suite | `tools/nuvio-sim-scenes.py --quick` — <n>/<n> PASS, <date>; host only, no TV verdict |
| by hand | <anything watched on the set by a person that the suites do not cover, with what was seen> |

<One paragraph on anything the runs do not settle: a skipped case and why, a shape the addon set does not contain, a tier structurally blind to what this release changed. Quote `doc.behaviors_with_no_host_scenario` from tests/nuvio-fork-scenes.json rather than inventing the boundary.>

## External compatibility reports known at release time

<Every third-party report this release's compatibility claim rests on: who reported it as a profile link rather than a GitHub mention, which set, which platform release, which version they ran, the date, a link, and what they actually saw. Never generalise one to its neighbours. If there are none, say so — an empty section here is itself a fact about how much is known.>

## Compatibility tiers, and what moved

<Which tier each firmware sits in, and — for anything that changed since the previous release — the single piece of evidence that moved it. One television moves one line. A static check never moves a playback line.>

## Known issues at release, with provenance

<Each defect the note lists, with where it was measured, on what, and whether this release changes it. This is where the measurement lives; the note carries the sentence a user needs. Include a host pin known to be a false positive or only half covered as such, not as a pass.>

## Deliberately not done

<Anything a reviewer might expect and not find: a fix that was proven and not taken, a check that does not run, a claim that was available and was not made. State it here rather than letting it be discovered.>

## Release configuration

| | |
|---|---|
| flavour | `com.nuvionative.app` (stable) — the id users install; the release workflow pins `FLAVOR: stable` |
| cargo features | `RELEASE=1`, which drops the dev-trigger surface |
| built by | GitHub Actions, from the tag, at a path identical on every runner |
| toolchain | webOS NDK <version>, Rust toolchain pinned by the repository |
| engine | Nuvio Engine <version>, pinned in the source tree |

<Anything unusual about this build: a toolchain bump, a dependency change, a new payload file, a new outbound host, a new file written outside the app's own directory. If none, say none — the sentence is what makes the absence checkable.>

<!-- BEGIN GENERATED — ci/gen-release-audit.py. Do not edit by hand. -->

*(This fork's `build-ipk.yml` does not fill this block. After the Release is published, download the asset and run `ci/gen-release-audit.py --tag vX.Y.Z --dist /tmp/vX.Y.Z --write` to fill it from the published bytes, then commit the completed audit here. A placeholder left in place means nobody did that.)*

<!-- END GENERATED -->
