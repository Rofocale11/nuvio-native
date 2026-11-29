#!/usr/bin/env python3
"""The fork's release documents are canonical under docs/nuvio/.

`ci/check-package.py` reads the release note and audit from the upstream paths, and
`ci/source_bundle.py` refuses symlinks in tracked files, so those paths carry checked-in copies.
This test is what keeps the copies identical to the canonical files: a release that edits one
without the other fails `make check` instead of publishing a note that differs from the audit
trail. Only versioned documents are mirrored; README/TEMPLATE live under docs/nuvio/ alone.
"""
from pathlib import Path
import unittest

ROOT = Path(__file__).resolve().parent.parent
PAIRS = (
    ("release-notes", "docs/nuvio/release-notes", "docs/release-notes"),
    ("release-audits", "docs/nuvio/release-audits", "docs/release-audits"),
)


class MirroredReleaseDocs(unittest.TestCase):
    def test_every_versioned_document_is_mirrored_identically(self):
        for label, canonical_dir, mirror_dir in PAIRS:
            canonical = ROOT / canonical_dir
            mirror = ROOT / mirror_dir
            for source in sorted(canonical.glob("v[0-9]*.md")):
                target = mirror / source.name
                self.assertTrue(target.is_file(),
                                f"{label}: {source.relative_to(ROOT)} has no mirror at {target.relative_to(ROOT)}")
                self.assertFalse(target.is_symlink(),
                                 f"{label}: {target.relative_to(ROOT)} must be a real file, not a symlink")
                self.assertEqual(source.read_bytes(), target.read_bytes(),
                                 f"{label}: {source.relative_to(ROOT)} differs from its mirror")


if __name__ == "__main__":
    unittest.main()
