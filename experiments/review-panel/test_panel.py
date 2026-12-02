"""Tests for the evidence resolver (AB-53).

  cd experiments/review-panel && python3 -m unittest test_panel
"""

import tempfile
import unittest
from pathlib import Path

import panel


class Resolver(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.tree = Path(self.tmp.name)
        for rel in ("crates/client/src/mcp.rs", "crates/client/tests/guard.rs",
                    "crates/a/src/lib.rs", "crates/b/src/lib.rs"):
            p = self.tree / rel
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text("one\ntwo\nthree\n")
        self.files = panel.tree_files(self.tree)

    def tearDown(self):
        self.tmp.cleanup()

    def cites(self, evidence):
        return panel.cites_evidence(evidence, None, self.tree, self.files)

    def test_root_path(self):
        self.assertEqual(panel.resolve_path("crates/client/src/mcp.rs", self.files),
                         "crates/client/src/mcp.rs")
        self.assertTrue(self.cites("read crates/client/src/mcp.rs:2"))

    def test_unique_suffix(self):
        self.assertEqual(panel.resolve_path("tests/guard.rs", self.files),
                         "crates/client/tests/guard.rs")
        self.assertEqual(panel.resolve_path("mcp.rs", self.files), "crates/client/src/mcp.rs")
        self.assertTrue(self.cites("tests/guard.rs:3 iterates only two tools"))
        # The line must exist in the resolved file.
        self.assertFalse(self.cites("tests/guard.rs:4"))

    def test_ambiguous_suffix(self):
        self.assertIsNone(panel.resolve_path("src/lib.rs", self.files))
        self.assertIsNone(panel.resolve_path("lib.rs", self.files))
        self.assertFalse(self.cites("src/lib.rs:1"))

    def test_missing_file(self):
        self.assertIsNone(panel.resolve_path("src/main.rs", self.files))
        self.assertFalse(self.cites("src/main.rs:1"))
        # A suffix must end at a path separator: "cp.rs" is not "mcp.rs".
        self.assertIsNone(panel.resolve_path("cp.rs", self.files))

    def test_root_rule_is_batch_1_check(self):
        self.assertTrue(panel.cites_evidence("crates/client/src/mcp.rs:1", None, self.tree,
                                             self.files, rule="root"))
        self.assertFalse(panel.cites_evidence("tests/guard.rs:1", None, self.tree,
                                              self.files, rule="root"))


if __name__ == "__main__":
    unittest.main()
