#!/usr/bin/env python3
"""`tools/fork-file-owner.py --audit`, the only reader of the `Fork Nuvio:` placement rule.

`docs/nuvio/AGENTS.md` ("Mark upstream files you touch — and only those") forbids the marker on a
fork-only path, because only upstream-owned paths can conflict on a merge. That was prose with a
checker nobody ran; this is the gate that runs it (`ci/check-python-steps.txt`). The cases below
plant each verdict on a throwaway repository; the last one audits the real tree only where
`upstream/main` exists, because CI checks out just the fork and the tool classifies against the
live upstream tree rather than guessing.
"""
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parent.parent
TOOL = ROOT / "tools" / "fork-file-owner.py"


def run_tool(cwd):
    return subprocess.run([sys.executable, str(TOOL), "--audit"], cwd=cwd, capture_output=True, text=True)


def git(cwd, *args):
    subprocess.run(["git", "-C", str(cwd), *args], check=True, capture_output=True)


class Audit(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.repo = Path(self.tmp.name)
        git(self.repo, "init", "-q")
        git(self.repo, "config", "user.email", "test@example.invalid")
        git(self.repo, "config", "user.name", "test")
        self.write("src/upstream.rs", "// Fork Nuvio: upstream-owned edit\n")
        self.commit("src/upstream.rs")
        git(self.repo, "update-ref", "refs/remotes/upstream/main", "HEAD")

    def tearDown(self):
        self.tmp.cleanup()

    def write(self, rel, text):
        path = self.repo / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)

    def commit(self, *paths):
        git(self.repo, "add", *paths)
        git(self.repo, "commit", "-qm", "change")

    def test_marker_on_upstream_owned_file_passes(self):
        result = run_tool(self.repo)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_marker_on_fork_only_file_fails_and_names_it(self):
        self.write("src/fork_only.rs", "// Fork Nuvio: should not be here\n")
        self.commit("src/fork_only.rs")
        result = run_tool(self.repo)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("src/fork_only.rs", result.stdout)

    def test_marker_in_hidden_directory_is_audited(self):
        # The tool used to shell out to `rg`, which skips hidden paths: .github/workflows carried
        # three misplaced markers nobody saw. git ls-files sees them.
        self.write(".github/workflows/fork.yml", "# Fork Nuvio: should not be here\n")
        self.commit(".github/workflows/fork.yml")
        result = run_tool(self.repo)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn(".github/workflows/fork.yml", result.stdout)

    def test_marker_in_untracked_non_ignored_file_is_audited(self):
        self.write("src/new.rs", "// Fork Nuvio: untracked\n")
        result = run_tool(self.repo)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("src/new.rs", result.stdout)

    def test_marker_in_ignored_file_is_not_audited(self):
        self.write(".gitignore", "ignored.rs\n")
        self.write("ignored.rs", "// Fork Nuvio: ignored\n")
        self.commit(".gitignore")
        result = run_tool(self.repo)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_marker_in_docs_or_json_is_prose_not_an_edit(self):
        self.write("docs/note.md", "Fork Nuvio: describes the convention\n")
        self.write("map.json", '{"Fork Nuvio:": 1}\n')
        self.commit("docs/note.md", "map.json")
        result = run_tool(self.repo)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_missing_upstream_ref_refuses_instead_of_guessing(self):
        git(self.repo, "update-ref", "-d", "refs/remotes/upstream/main")
        result = run_tool(self.repo)
        self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
        self.assertIn("upstream/main", result.stderr)

    def test_real_tree_audit_passes_where_upstream_main_is_available(self):
        present = subprocess.run(
            ["git", "-C", str(ROOT), "rev-parse", "--verify", "--quiet", "upstream/main^{commit}"],
            capture_output=True,
        ).returncode == 0
        if not present:
            self.skipTest("this checkout has no upstream/main ref; CI checks out only the fork")
        result = run_tool(ROOT)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)


if __name__ == "__main__":
    unittest.main()
