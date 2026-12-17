#!/usr/bin/env python3
"""Say whether a path is upstream-owned or fork-only.

Ownership is defined by the LIVE upstream tree, not by a directory convention or
by what an audit document once said: a path is upstream-owned exactly when it
exists on `upstream/main`. That is also the set of paths that can conflict on an
upstream merge, so `Fork Nuvio:` belongs on edits to those files only. A
fork-only file can never conflict and must use a plain why-comment instead.

Refresh the bookmark first (`git fetch upstream`) when the printed date is old.
"""

import argparse
import pathlib
import subprocess
import sys


MARKER = "Fork Nuvio:"


def git(*args):
    return subprocess.run(["git", *args], capture_output=True, text=True)


def normalize(path):
    return str(pathlib.PurePosixPath(path))


def upstream_available():
    return git("rev-parse", "--verify", "--quiet", "upstream/main^{commit}").returncode == 0


def upstream_has(path):
    path = normalize(path)
    if git("cat-file", "-e", f"upstream/main:{path}").returncode == 0:
        return True
    # A directory: upstream owns it if it has any file under that prefix.
    return bool(git("ls-tree", "-r", "--name-only", "upstream/main", "--", path).stdout.strip())


def ref_line():
    short = git("rev-parse", "--short", "upstream/main").stdout.strip()
    date = git("log", "-1", "--format=%ad", "--date=short", "upstream/main").stdout.strip()
    return f"upstream/main = {short} ({date}) — refresh with `git fetch upstream` if stale"


def tracked_files():
    """Every path git would commit here: tracked files plus untracked non-ignored ones."""
    out = subprocess.run(
        ["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard"],
        capture_output=True, check=True,
    )
    return [normalize(p) for p in out.stdout.decode().split("\0") if p]


def audit():
    # Docs and JSON carry prose ABOUT the convention, not markers on edits.
    wrong = []
    for path in tracked_files():
        if path.startswith("docs/") or path.endswith(".json"):
            continue  # prose ABOUT the convention, not markers on edits
        if path in ("tools/fork-file-owner.py", "ci/test_fork_file_owner.py"):
            continue  # these hold the marker string as data (and plant it), not on an edit
        try:
            n = pathlib.Path(path).read_text(errors="replace").count(MARKER)
        except OSError:
            continue
        if n and not upstream_has(path):
            wrong.append((path, n))
    if not wrong:
        print("No misplaced markers: every marker in code is on an upstream-owned path.")
        return 0
    print("Fork-only files carrying a merge marker (they cannot conflict):")
    for path, n in sorted(wrong, key=lambda item: -item[1]):
        print(f"{n:4}  {path}")
    return 1


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("paths", nargs="*", help="workspace-relative paths to classify")
    ap.add_argument(
        "--audit", action="store_true", help="list fork-only files that carry the marker"
    )
    args = ap.parse_args()
    if not upstream_available():
        print(
            "no upstream/main ref in this repository: run `git fetch upstream main` to "
            "classify paths against the live upstream tree",
            file=sys.stderr,
        )
        return 2
    print(ref_line())
    if args.audit:
        return audit()
    if not args.paths:
        ap.error("give at least one path, or --audit")
    for path in args.paths:
        p = normalize(path)
        print(f"{'upstream-owned' if upstream_has(p) else 'fork-only':15} {p}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
