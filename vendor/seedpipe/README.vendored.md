# Vendored seedpipe

This tree is a vendored copy of [seedpipe](https://github.com/lieranderl/seedpipe)
1.2.1 (Apache-2.0, see `LICENSE`), taken at upstream commit
2c458d34993fc6c4a6b0dde8f49ffc6e1c9a511b. It is the torrent engine for
Nuvio Native, replacing the C++ `libsbengine.so` (Nuvio Engine/libtorrent):
see `docs/nuvio/TORRENT-ENGINE.md`.

Only the library crates are vendored (`crates/types`, `crates/sched`,
`crates/wire`, `crates/discovery`, `crates/store`, `crates/engine`,
`crates/httpd`) plus seedpipe's three patched librqbit forks under
`vendor/` and the OpenAPI document the httpd build script reads. The
`bin/seedpipe` daemon, the persist-redb module, tests and benches are not
carried. The integration runs the engine in-process with its upstream TV
profile (`EngineConfig::tv()`, burst disabled); the app's one durable
store rule means the engine's own persistence is not used yet. The
workspace manifest here is trimmed to the vendored members; crate sources
are otherwise unmodified except manifest dependency steering: the three
patched forks (and vendored copies of `librqbit-core`,
`librqbit-peer-protocol`, `librqbit-tracker-comms` from the published
9.1.0 crates) are referenced as path dependencies instead of upstream's
`[patch.crates-io]` table, which Cargo ignores outside seedpipe's own
workspace and this repo's readonly proof forbids in its root manifest.
`tools/update-seedpipe.sh` re-applies the steering on update.

## Updating

Run `tools/update-seedpipe.sh <upstream-checkout>` from the repo root with
a seedpipe checkout at the wanted release. It recopies exactly this surface,
re-trims the workspace members, drops upstream test dirs and lockfiles,
restamps the commit and version above, and prints the follow-up gates.
The step-by-step version (lockfile regeneration, tests, budgets/notices
re-checks, ARM build) is `docs/nuvio/TORRENT-ENGINE.md`, "Updating seedpipe".
