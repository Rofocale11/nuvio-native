# Nuvio Native upstream merge specification

An upstream merge is valid only when the merged tree contains both:

- every change reachable from the merged upstream commit, and
- every fork behavior present at the pre-merge fork tip, with equivalent observable behavior and
  persisted-state semantics.

A merge that builds or passes its tests while losing fork behavior is invalid.

## Preservation

Every fork behavior, asset, proof, replay fixture, brand/locale override, persisted-state rule
and fork test present before the merge is also present after it. Upstream-owned files retain
their fork edits wherever the fork change is still meaningful; a fork-owned path remains
fork-owned. Where upstream introduces a new shared model for the same concern, the fork behavior
is expressed through that model rather than dropped.

No fork regression test is removed, skipped or weakened. A test may change shape with upstream's
code only when it continues to assert the same fork behavior. A conflict with no valid resolution
that preserves both sides is an owner decision, not an agent decision.

## Conflict resolution

Neither side is taken wholesale for a conflicted file. The result of a conflict is a tree in
which both the upstream change and the fork behavior are verifiable. Intentional removal of a
fork behavior is valid only when explicitly approved by the owner and recorded in the merge
audit.

## Audit

The previous `MERGE-AUDIT.md` is moved to `MERGE-AUDIT-HISTORY.md` before any conflict is
resolved, and a fresh current audit exists at the start of conflict resolution. The finished
audit describes the real merge commit, the actual branch/landing state, the resolutions, and any
owner-approved removals. A discarded attempt's commits, notes and claims are not part of the
finished merge's audit.

## Completion

The merge is complete when its preservation properties are verified by the repository's
ownership audit, fork tests/scenes and full host and target builds, and the audit accurately
describes that verifiable tree.
