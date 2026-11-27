#!/usr/bin/env python3
"""The doc-comment pattern in code_kb_bench.py: finds the same functions as before, finds an attribute that contains `]`, and cannot be made to backtrack
exponentially (CodeQL flagged the earlier form; AK-2 of docs/ASSESSMENT-CRM-AGENT-MEMORY.md).

    python3 benchmarks/scripts/test_code_kb_bench.py
"""
import os, sys, time, unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from code_kb_bench import DOC


class DocPattern(unittest.TestCase):
    def test_finds_a_documented_function(self):
        self.assertEqual(DOC.search("/// doc\npub async fn run() {}\n").group(2), "run")

    def test_an_attribute_that_contains_a_bracket_does_not_hide_the_function(self):
        src = '/// d\n#[cfg_attr(x, doc = "a[0]")]\npub fn foo() {}\n'
        self.assertEqual(DOC.search(src).group(2), "foo")

    def test_stacked_attributes_on_their_own_lines(self):
        self.assertEqual(DOC.search("/// d\n#[inline]\n#[must_use]\nfn bar() {}\n").group(2), "bar")

    def test_many_attributes_with_no_function_stay_fast(self):
        for n in (22, 2000):
            t0 = time.time()
            self.assertIsNone(DOC.search("/// doc\n" + "#[a]" * n + "x\n"))
            self.assertLess(time.time() - t0, 0.5, f"{n} attributes took {time.time() - t0:.2f}s")

    def test_same_matches_as_the_old_pattern_over_this_repository(self):
        import glob, re
        old = re.compile(r"((?:[ \t]*///[^\n]*\n)+)[ \t]*(?:#\[[^\]\n]*\]\s*)*(?:pub(?:\([a-z]+\))?\s+)?(?:async\s+)?(?:const\s+)?(?:unsafe\s+)?fn\s+([a-zA-Z_][a-zA-Z0-9_]*)")
        root = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", "crates")
        new_only = []
        for f in glob.glob(os.path.join(root, "**", "*.rs"), recursive=True):
            t = open(f, errors="ignore").read()
            o = {m.group(2) for m in old.finditer(t)}
            n = {m.group(2) for m in DOC.finditer(t)}
            self.assertLessEqual(o, n, f"{f}: the new pattern lost {sorted(o - n)}")
            new_only += sorted(n - o)
        # attributes holding a `]` (cfg_attr docs) were invisible to the old pattern; any such function is a gain
        self.assertLess(len(new_only), 50)


if __name__ == "__main__":
    unittest.main()
