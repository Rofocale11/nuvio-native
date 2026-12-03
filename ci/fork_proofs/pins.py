"""fork-owned certificate pins for the two readonly proofs.

Upstream's proof scripts and their `ci/proofs/*.json` certificates stay
byte-for-byte upstream so an upstream merge never conflicts on them. They
cannot certify this tree as-is: the certificates enumerate the workspace's
crate manifests and lockfile, and Nuvio Native adds crates upstream has no
concept of. Keep the fork's reviewed certificates here instead; the two fork
test files route the upstream modules to these pins before running.

Regenerate both certificates in this directory whenever the workspace member
set or Cargo.lock changes (an upstream merge always does both):

    python3 ci/readonly_dependencies.py --produce <verified serde_json 1.0.154 crate> \
        --root rust-modules --output ci/fork_proofs/serde-json-immutable.json
    python3 - <<'PY'  # from ci/
    import json
    from pathlib import Path
    import readonly_generated as g
    cert = g.produce_certificate(Path('../rust-modules').resolve())
    Path('fork_proofs/platform-generated-enums.json').write_text(
        json.dumps(cert, sort_keys=True, separators=(',', ':'), ensure_ascii=True) + '\n', encoding='utf-8')
    PY

Then update the two SHA constants below with the producer's printed pins.
"""
from pathlib import Path

HERE = Path(__file__).resolve().parent
GENERATED_CERT = HERE / 'platform-generated-enums.json'
DEPS_CERT = HERE / 'serde-json-immutable.json'
GENERATED_SHA256 = 'a96554efca9286bfa4aaad574b6fa05a3ba263cce8058b1b44f4e45bea615b76'
DEPS_SHA256 = '889e6ddbf88aff026326401137309871f398d7db066e4220b6e4bd9514f246fa'


def apply(dependencies, generated=None):
    """Route upstream's proof modules to the fork's reviewed certificates."""
    dependencies.CERTIFICATE_PATH = DEPS_CERT
    dependencies.CERTIFICATE_SHA256 = DEPS_SHA256
    if generated is not None:
        generated.CERTIFICATE_PATH = GENERATED_CERT
        generated.CERTIFICATE_SHA256 = GENERATED_SHA256
