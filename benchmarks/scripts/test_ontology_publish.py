#!/usr/bin/env python3
"""Tests for ontology_publish.py: what may be committed from a run, and the scan that guards benchmarks/results.

    python3 benchmarks/scripts/test_ontology_publish.py
"""
import json, os, pathlib, sys, tempfile, unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from ontology_publish import PublishError, scan, summarize
from ontology_score import score

ROOT = pathlib.Path(__file__).resolve().parents[2]
E = {"child": "orders", "child_cols": ["customer_id"], "parent": "customers", "parent_cols": ["id"]}


def results(config=None):
    t = {"dataset": "spider", "sha256": "a" * 64, "cases": [{"case": "shop", "split": "dev", "edges": [E]}]}
    p = {"dataset_sha256": "a" * 64, "cases": [{"case": "shop", "edges": [E]}], "config": config or {"binary": "aikoql 0.6"}}
    return score(t, p)


class Summary(unittest.TestCase):
    def test_a_summary_keeps_the_aggregates_and_drops_every_case(self):
        s = summarize(results(), label="baseline")
        self.assertEqual(s["micro"]["tp"], 1)
        self.assertEqual((s["label"], s["dataset"], s["dataset_sha256"]), ("baseline", "spider", "a" * 64))
        self.assertNotIn("cases", s)
        self.assertNotIn("shop", json.dumps(s))
        self.assertNotIn("customer_id", json.dumps(s))

    def test_a_summary_keeps_the_link_metrics(self):
        r = results()
        r["links"] = {"all": {"direction": {"right": 1, "reversed": 0, "accuracy": 1.0}}}
        self.assertEqual(summarize(r, label="x")["links"], r["links"])

    def test_the_failure_mix_is_kept_as_counts_only(self):
        s = summarize(results(), label="x")
        self.assertEqual(s["error_shapes"], {})
        self.assertEqual(s["cases_total"], 1)

    def test_a_summary_that_would_leak_is_refused(self):
        for cfg in ({"source": "postgres://u:pw@h/db", "note": "CANARY-1"}, {"cwd": "/Users/someone/x"},
                    {"cwd": "/home/someone/x"}, {"cwd": "C:\\Users\\someone"}):
            with self.assertRaises(PublishError, msg=cfg):
                summarize(results(cfg), label="x")


class Scan(unittest.TestCase):
    def test_a_clean_folder_passes_and_each_leak_is_named(self):
        with tempfile.TemporaryDirectory() as d:
            root = pathlib.Path(d)
            (root / "ok.json").write_text(json.dumps(summarize(results(), label="x")))
            self.assertEqual(scan(root), [])
            (root / "bad.json").write_text('{"note": "CANARY-7-abc", "dsn": "mysql://u:secret@h/x", "cases": []}')
            problems = scan(root)
            self.assertTrue(any("canary" in p for p in problems), problems)
            self.assertTrue(any("password" in p for p in problems), problems)
            self.assertTrue(any("per-case" in p for p in problems), problems)

    def test_the_committed_ontology_results_are_clean(self):
        folder = ROOT / "benchmarks" / "results" / "ontology"
        if folder.exists():
            self.assertEqual(scan(folder), [])


if __name__ == "__main__":
    unittest.main()
