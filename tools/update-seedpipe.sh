#!/usr/bin/env bash
# Refresh the vendored seedpipe tree (vendor/seedpipe) from an upstream checkout.
#
# Usage: tools/update-seedpipe.sh <seedpipe-checkout>
#
# The checkout should be at the release/commit you want to vendor (clone
# https://github.com/lieranderl/seedpipe and check out the tag there first).
# This script copies exactly the surface vendor/seedpipe/README.vendored.md
# describes — the library crates, seedpipe's three patched librqbit forks,
# the OpenAPI document its httpd build script reads, and the licence — then
# trims the workspace manifest to those members, drops upstream tests and
# lockfiles, and stamps the new upstream commit/version into the vendored
# README. It does NOT touch Cargo.lock, the facade, or any app code: after
# it runs, regenerate the lockfile and run the gates listed at the end
# (docs/nuvio/TORRENT-ENGINE.md, "Updating seedpipe").
set -euo pipefail

SRC_ARG="${1:-}"
if [ -z "$SRC_ARG" ]; then
  echo "usage: $0 <seedpipe-checkout>" >&2
  exit 2
fi
SRC="$(cd "$SRC_ARG" && pwd)"
REPO="$(cd "$(dirname "$0")/.." && pwd)"
DEST="$REPO/vendor/seedpipe"

for need in crates/engine crates/httpd crates/types vendor/librqbit-bencode docs/openapi.yaml LICENSE Cargo.toml; do
  if [ ! -e "$SRC/$need" ]; then
    echo "update-seedpipe: $SRC does not look like a seedpipe checkout (missing $need)" >&2
    exit 2
  fi
done
case "$SRC" in
  "$DEST"|"$DEST"/*)
    echo "update-seedpipe: source is the vendored tree itself; point it at an upstream checkout" >&2
    exit 2
    ;;
esac

COMMIT="unknown"
if git -C "$SRC" rev-parse HEAD >/dev/null 2>&1; then
  COMMIT="$(git -C "$SRC" rev-parse HEAD)"
fi
VERSION="$(awk '/^\[workspace\.package\]/{f=1} f&&/^version[[:space:]]*=/{gsub(/[" ]/,"",$3); print $3; exit}' "$SRC/Cargo.toml")"

rm -rf "$DEST/crates" "$DEST/vendor"
rm -f "$DEST/Cargo.toml" "$DEST/LICENSE" "$DEST/docs/openapi.yaml"
mkdir -p "$DEST/crates" "$DEST/vendor" "$DEST/docs"
cp "$SRC/LICENSE" "$DEST/LICENSE"
cp "$SRC/Cargo.toml" "$DEST/Cargo.toml"
cp "$SRC/docs/openapi.yaml" "$DEST/docs/openapi.yaml"
for crate in types sched wire discovery store engine httpd; do
  cp -r "$SRC/crates/$crate" "$DEST/crates/$crate"
done
for fork in librqbit-bencode librqbit-dht librqbit-dualstack-sockets; do
  cp -r "$SRC/vendor/$fork" "$DEST/vendor/$fork"
done

# The vendored workspace carries only the library crates (no daemon, no
# persist module, no testkit): trim the member list to match, exactly as
# README.vendored.md describes.
python3 - "$DEST/Cargo.toml" <<'PY'
import re, sys, pathlib
p = pathlib.Path(sys.argv[1])
s = p.read_text()
s2 = re.sub(r'^members = .*$',
            'members = ["crates/types", "crates/sched", "crates/wire", "crates/discovery", "crates/store", "crates/engine", "crates/httpd"]',
            s, count=1, flags=re.M)
assert s2 != s, "workspace members line not found"
p.write_text(s2)
PY

# Upstream integration-test dirs and lockfiles are not vendored (the app's
# one Cargo.lock governs); inline #[cfg(test)] modules under src/ stay, as
# in the original vendoring. Neither is any build output.
rm -rf "$DEST"/crates/*/tests "$DEST"/vendor/*/tests
find "$DEST" -type d -name target -prune -exec rm -rf {} +
find "$DEST" -name Cargo.lock -delete

# Stamp provenance.
if [ "$COMMIT" != "unknown" ]; then
  sed -i -E "s/[0-9a-f]{40}/$COMMIT/" "$DEST/README.vendored.md"
fi
if [ -n "$VERSION" ]; then
  sed -i -E "s/seedpipe [0-9]+\.[0-9]+\.[0-9]+ \(Apache-2\.0\)/seedpipe $VERSION (Apache-2.0)/" "$DEST/README.vendored.md"
fi

echo "update-seedpipe: vendored seedpipe $VERSION at $COMMIT into vendor/seedpipe"
echo "next, in order:"
echo "  1. cd rust-modules && CARGO_INCREMENTAL=0 cargo metadata --format-version 1 >/dev/null   # regenerate Cargo.lock"
echo "  2. cargo test --lib -p plx_stremio (from rust-modules/, PATH=\$HOME/.cargo/bin:\$PATH)"
echo "  3. make check-nodef && python3 ci/check-list-caps.py && python3 ci/gen-third-party-notices.py --check"
echo "  4. make ARM_PROFILE=release        # the cross-build is the real gate"
echo "  5. re-check ci/build-budgets.json measurements if the dependency graph moved"
