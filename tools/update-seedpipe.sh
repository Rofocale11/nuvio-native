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

# Upstream resolves its three patched forks through a [patch.crates-io] table in its
# own workspace root — invisible once seedpipe is a path dependency of our workspace,
# and our root manifest may not carry patch sections (the readonly locked-source proof
# rejects source overrides). So the forks become ordinary path dependencies inside the
# vendored manifests, and the three registry crates that depend on them
# (librqbit-core, librqbit-peer-protocol, librqbit-tracker-comms, librqbit-utp) are vendored too,
# with their fork-facing dependencies steered to the sibling paths. Fetch upstream
# first so the registry cache holds those exact versions.
(cd "$SRC" && cargo fetch --quiet)
for crate in librqbit-core librqbit-peer-protocol librqbit-tracker-comms librqbit-utp; do
  ver="$(grep -E "^$crate = " "$SRC/Cargo.toml" | grep -oE '"=[0-9]+\.[0-9]+\.[0-9]+"' | head -n 1 | tr -d '"=')"
  if [ -z "$ver" ]; then
    ver="$(grep -E "^$crate = " "$DEST/Cargo.toml" | grep -oE '"[0-9]+\.[0-9]+\.[0-9]+"' | head -n 1 | tr -d '"')"
  fi
  src_dir="$(ls -d "${CARGO_HOME:-$HOME/.cargo}"/registry/src/*/"$crate-$ver" 2>/dev/null | head -n 1)"
  if [ -z "$src_dir" ]; then
    echo "update-seedpipe: $crate $ver not found in the cargo registry cache (run cargo fetch in $SRC first)" >&2
    exit 2
  fi
  mkdir -p "$DEST/vendor/$crate"
  cp -r "$src_dir/src" "$DEST/vendor/$crate/src"
  cp "$src_dir/Cargo.toml" "$src_dir/Cargo.toml.orig" "$src_dir/README.md" "$DEST/vendor/$crate/"
  for lic in "$src_dir"/LICENSE*; do [ -f "$lic" ] && cp "$lic" "$DEST/vendor/$crate/"; done
done

# Steer every fork-facing dependency to the vendored paths (idempotent).
python3 - "$DEST" <<'PY'
import pathlib, re, sys
dest = pathlib.Path(sys.argv[1])

def sub_file(path, pairs):
    s = path.read_text()
    for a, b in pairs:
        if a in s:
            s = s.replace(a, b, 1)
    path.write_text(s)

ws = dest / "Cargo.toml"
sub_file(ws, [
    ('librqbit-dualstack-sockets = "=0.7.0"', 'librqbit-dualstack-sockets = { path = "vendor/librqbit-dualstack-sockets" }'),
    ('librqbit-dht = "=9.1.0"', 'librqbit-dht = { path = "vendor/librqbit-dht" }'),
    ('librqbit-core = { version = "=9.1.0"', 'librqbit-core = { path = "vendor/librqbit-core"'),
])
s = ws.read_text()
head, sep, tail = s.partition("[patch.crates-io]")
if "librqbit-bencode = { path" not in head:
    head = head.replace('librqbit-dht = { path = "vendor/librqbit-dht" }',
                        'librqbit-dht = { path = "vendor/librqbit-dht" }\nlibrqbit-bencode = { path = "vendor/librqbit-bencode" }', 1)
    s = head + sep + tail
for name in ("librqbit-peer-protocol", "librqbit-tracker-comms", "librqbit-utp"):
    s2 = re.sub(rf'^{re.escape(name)} = "=.*$', f'{name} = {{ path = "vendor/{name}" }}', s, count=1, flags=re.M)
    s = s2
s = s.replace('exclude = ["vendor/librqbit-bencode", "vendor/librqbit-dht", "vendor/librqbit-dualstack-sockets"]',
              'exclude = ["vendor/librqbit-bencode", "vendor/librqbit-core", "vendor/librqbit-dht", "vendor/librqbit-dualstack-sockets", "vendor/librqbit-peer-protocol", "vendor/librqbit-tracker-comms", "vendor/librqbit-utp"]')
ws.write_text(s)

for crate in ("engine", "httpd"):
    sub_file(dest / "crates" / crate / "Cargo.toml", [
        ('librqbit-bencode = "9.1.0"', 'librqbit-bencode.workspace = true'),
    ])

# librqbit-dht fork internals
p = dest / "vendor/librqbit-dht/Cargo.toml"; s = p.read_text()
s = s.replace('[dependencies.bencode]\nversion = "9.1.0"', '[dependencies.bencode]\npath = "../librqbit-bencode"', 1)
s = s.replace('[dependencies.librqbit-dualstack-sockets]\nversion = "0.7"', '[dependencies.librqbit-dualstack-sockets]\npath = "../librqbit-dualstack-sockets"', 1)
s = s.replace('[dependencies.librqbit-core]\nversion = "9.1.0"', '[dependencies.librqbit-core]\npath = "../librqbit-core"', 1)
p.write_text(s)
# vendored registry crates: fork-facing deps -> sibling paths
for crate in ("librqbit-core", "librqbit-peer-protocol", "librqbit-tracker-comms", "librqbit-utp"):
    p = dest / "vendor" / crate / "Cargo.toml"; s = p.read_text()
    s = s.replace('[dependencies.bencode]\nversion = "9.1.0"', '[dependencies.bencode]\npath = "../librqbit-bencode"', 1)
    s = s.replace('[dependencies.librqbit-core]\nversion = "9.1.0"', '[dependencies.librqbit-core]\npath = "../librqbit-core"', 1)
    s = s.replace('[dependencies.librqbit-dualstack-sockets]\nversion = "0.7"', '[dependencies.librqbit-dualstack-sockets]\npath = "../librqbit-dualstack-sockets"', 1)
    s = s.replace('[dependencies.librqbit-dualstack-sockets]\nversion = "0.7.0"', '[dependencies.librqbit-dualstack-sockets]\npath = "../librqbit-dualstack-sockets"', 1)
    p.write_text(s)
PY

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
  # The README wraps the link and the version onto two lines.
  sed -i -E "s/^[0-9]+\.[0-9]+\.[0-9]+ \(Apache-2\.0, see/$VERSION (Apache-2.0, see/" "$DEST/README.vendored.md"
fi

echo "update-seedpipe: vendored seedpipe $VERSION at $COMMIT into vendor/seedpipe"
echo "next, in order:"
echo "  1. cd rust-modules && CARGO_INCREMENTAL=0 cargo metadata --format-version 1 >/dev/null   # regenerate Cargo.lock"
echo "  2. cargo test --lib -p plx_stremio (from rust-modules/, PATH=\$HOME/.cargo/bin:\$PATH)"
echo "  3. make check-nodef && python3 ci/check-list-caps.py && python3 ci/gen-third-party-notices.py --check"
echo "  4. make ARM_PROFILE=release        # the cross-build is the real gate"
echo "  5. re-check ci/build-budgets.json measurements if the dependency graph moved"
