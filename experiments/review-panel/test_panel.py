"""Tests for the evidence resolver and the planted-defect check (AB-53).

  cd experiments/review-panel && python3 -m unittest test_panel
"""

import tempfile
import unittest
from pathlib import Path

import corpus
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


# A change that adds lines 3-4 of f.rs (base: a, b, e; tree: a, b, c, d, e).
CHANGE = """diff --git a/f.rs b/f.rs
--- a/f.rs
+++ b/f.rs
@@ -1,3 +1,5 @@
 a
 b
+c
+d
 e
"""
BASE = {"f.rs": "a\nb\ne\n"}


def patch(start, minus, plus):
    body = "".join("-" + x + "\n" for x in minus) + "".join("+" + x + "\n" for x in plus)
    return (f"diff --git a/f.rs b/f.rs\n--- a/f.rs\n+++ b/f.rs\n"
            f"@@ -{start},{len(minus)} +{start},{len(plus)} @@\n{body}")


class PlantedCheck(unittest.TestCase):
    def check(self, defect, start, end, omission=False):
        return corpus.planted_problems(CHANGE, defect, {"file": "f.rs", "start": start,
                                                        "end": end}, omission,
                                       lambda f: BASE.get(f, ""))

    def test_defect_in_added_lines(self):
        # The defect rewrites an added line ("c" was "c0" before planting).
        self.assertEqual(self.check(patch(3, ["c0"], ["c"]), 3, 3), [])

    def test_defect_outside_the_diff(self):
        # The defect is at line 1, which the change does not touch, and its
        # text "a" is also in the base: only the range rule catches it.
        probs = self.check(patch(1, ["a0"], ["a"]), 1, 1)
        self.assertEqual(len(probs), 1)
        self.assertIn("touches no line", probs[0])

    def test_omission_is_exempt_from_the_range_rule(self):
        # The defect drops a guard the change added; the planted line (1) is
        # where the guard belonged, and the diff does not touch it.
        self.assertEqual(self.check(patch(5, ["guard"], []), 1, 1, omission=True), [])
        self.assertEqual(len(self.check(patch(5, ["guard"], []), 1, 1)), 1)

    def test_deleted_lines_that_look_like_headers(self):
        # Deleting an SQL comment ("-- x") or a markdown rule ("---") gives
        # hunk lines starting "--- "; they are deletions, not file headers.
        change = ("diff --git a/q.sql b/q.sql\n--- a/q.sql\n+++ b/q.sql\n"
                  "@@ -1,3 +1,2 @@\n a\n--- note\n b\n"
                  "@@ -9,3 +8,2 @@\n c\n----\n d\n"
                  "@@ -20,2 +19,3 @@\n e\n+++ counter\n f\n")
        self.assertEqual(corpus.diff_lines(change), {"q.sql": ({20}, {2, 9, 20})})

    def test_a_deletion_in_the_diff_counts(self):
        # The change deletes base line 2 ("b"); the defect is that deletion,
        # planted at new-side line 2 where it sits.
        change = ("diff --git a/f.rs b/f.rs\n--- a/f.rs\n+++ b/f.rs\n"
                  "@@ -1,3 +1,2 @@\n a\n-b\n e\n")
        probs = corpus.planted_problems(change, patch(2, ["b"], []),
                                        {"file": "f.rs", "start": 2, "end": 2},
                                        False, lambda f: BASE.get(f, ""))
        self.assertEqual(probs, [])

    def test_restoring_base_text_is_allowed(self):
        # The defect also writes base text ("b") at line 5, which the change
        # does not add: it undoes part of a change, so it is allowed.
        self.assertEqual(self.check(patch(5, ["e"], ["b"]), 3, 5), [])
        # The same edit with text the base lacks is not: the defect's line is
        # neither shown by the diff nor base text.
        probs = self.check(patch(5, ["e"], ["zz"]), 3, 5)
        self.assertEqual(len(probs), 1)
        self.assertIn("defect adds lines the diff does not", probs[0])


if __name__ == "__main__":
    unittest.main()
