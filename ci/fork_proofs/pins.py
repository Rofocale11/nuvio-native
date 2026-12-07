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
GENERATED_SHA256 = '05093769de6f461aba42e09f528ddc9623284ae903b3e00ad7007aa5cf4f7252'
DEPS_SHA256 = '4fa959bcb5e138a576db6cf270c05a62c1f510286b7bf8f2714352822c756621'


def apply(dependencies, generated=None):
    """Route upstream's proof modules to the fork's reviewed certificates."""
    dependencies.CERTIFICATE_PATH = DEPS_CERT
    dependencies.CERTIFICATE_SHA256 = DEPS_SHA256
    if generated is not None:
        generated.CERTIFICATE_PATH = GENERATED_CERT
        generated.CERTIFICATE_SHA256 = GENERATED_SHA256
