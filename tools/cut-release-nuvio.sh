#!/usr/bin/env bash
# Prepare a Nuvio Native release. Nothing here commits, tags, pushes, builds or deploys.
#
#   ./tools/cut-release-nuvio.sh 0.1.0        (a leading v and a -- are accepted too)
#   ./tools/cut-release-nuvio.sh --replace 0.1.0   (when upstream occupies the gate paths)
#
# What it does: bumps the three version files, scaffolds the fork note and audit from their
# templates under docs/nuvio/, creates the two pointers the packaging gate expects, and runs the
# linters. What is left is printed at the end. That is deliberate: the commit, the tag and the
# GitHub Actions run are decisions, not computation.
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO"

die() { printf 'cut-release: %s\n' "$*" >&2; exit 1; }

replace=0
downgrade=0
while [ $# -gt 0 ]; do
  case "$1" in
    --replace) replace=1; shift ;;
    --downgrade) downgrade=1; shift ;;
    --) shift; break ;;
    *) break ;;
  esac
done
[ $# -ge 1 ] || die 'usage: ./tools/cut-release-nuvio.sh [--replace] [--downgrade] <X.Y.Z>'
raw="$1"
version="${raw#v}"
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "version must be X.Y.Z (got '$raw')"

branch="$(git rev-parse --abbrev-ref HEAD)"
[ "$branch" = nuvio-native ] || die "must be on nuvio-native (on '$branch')"
[ -z "$(git status --porcelain)" ] || die 'working tree is dirty — commit or stash first'

line="$(git status -sb | head -1)"
case "$line" in
  *'[ahead'*|*'[behind'*) die "branch is not in sync with origin — push or fetch first ($line)" ;;
esac

current="$(python3 -c 'import json; print(json.load(open("pkg/appinfo.json"))["version"])')"
newer="$(python3 - "$current" "$version" <<'PY'
import sys
def parts(v): return tuple(int(x) for x in v.split("."))
print("yes" if parts(sys.argv[2]) > parts(sys.argv[1]) else "no")
PY
)"
if [ "$newer" != yes ]; then
  [ "$downgrade" = 1 ] || die "version $version is not newer than $current — use --downgrade only for the deliberate start of the fork line"
  printf '  WARNING: deliberately setting version %s below the tracked %s\n' "$version" "$current" >&2
fi

for path in "docs/release-notes/v$version.md" "docs/release-audits/v$version.md"; do
  if [ -e "$path" ]; then
    [ "$replace" = 1 ] || die "$path already exists — use --replace to point it at the fork document"
    rm "$path"
    printf '  replaced upstream document at %s (original remains in upstream history)\n' "$path" >&2
  fi
done

note="docs/nuvio/release-notes/v$version.md"
audit="docs/nuvio/release-audits/v$version.md"

python3 - "$current" "$version" <<'PY'
import pathlib, re, sys
old, new = sys.argv[1:]
def replace(path, pattern, count=1):
    p = pathlib.Path(path)
    text = p.read_text()
    out, n = re.subn(pattern, lambda m: text[m.start():m.end()].replace(old, new), text, count=count, flags=re.M)
    if n != count:
        raise SystemExit(f"cut-release: expected {count} match(es) of {pattern!r} in {path}, found {n}")
    p.write_text(out)
replace("pkg/appinfo.json", rf'"version": "{re.escape(old)}"')
replace("ipkroot/ctl/control", rf'^Version: {re.escape(old)}$')
replace("rust-modules/Cargo.toml", rf'^version = "{re.escape(old)}"$')
PY

if [ -e "$note" ] || [ -e "$audit" ]; then
  printf '  keeping the already-written note/audit instead of overwriting them with templates\n' >&2
fi
[ -e "$note" ] || cp docs/nuvio/release-notes/TEMPLATE.md "$note"
[ -e "$audit" ] || cp docs/nuvio/release-audits/TEMPLATE.md "$audit"
cp "$note" "docs/release-notes/v$version.md"
cp "$audit" "docs/release-audits/v$version.md"

printf '== scaffolding ==\n'
printf '  bumped %s -> %s in appinfo.json, control, Cargo.toml\n' "$current" "$version"
printf '  wrote %s\n' "$note"
printf '  wrote %s\n' "$audit"
printf '  linked docs/release-notes/v%s.md and docs/release-audits/v%s.md\n' "$version" "$version"

printf '\n== lint ==\n'
python3 ci/check-package.py --lint-note "$note"
python3 ci/check-package.py --lint-audit "$audit"
# The full package gate is deliberately NOT run here: bumping the version makes any IPK left in
# pkg/ stale, so this step would fail on every release for a reason CI never has. build-ipk.yml
# builds the tagged tree and runs check-package.py against that fresh artifact.

printf '\ncut-release: prepared v%s. Next, by hand:\n' "$version"
printf '  1. Fill in %s and %s (delete the template comments).\n' "$note" "$audit"
printf '  2. Record the two symlinks in docs/nuvio/MERGE-AUDIT.md.\n'
printf '  3. git add -A && git commit -m "release: v%s"\n' "$version"
printf '  4. git push origin nuvio-native\n'
printf '  5. git tag v%s && git push origin v%s\n' "$version" "$version"
printf '  6. Watch Actions -> build-ipk, tidy the Release body, install on the stable TV.\n'
