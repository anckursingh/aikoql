#!/usr/bin/env python3
"""Tests for ontology_dataset_d.py: scoring schema-file entities, properties, terms and synonyms.

    python3 benchmarks/scripts/test_ontology_dataset_d.py
"""
import io, json, os, sys, tempfile, unittest
from contextlib import redirect_stderr, redirect_stdout

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from ontology_dataset_d import ScoreError, main, score, split_inputs

MANIFEST = {"dev/a.json": {}, "dev/b.rs": {}, "heldout/c.rs": {}}

TRUTH = [
    {"input": "a.json", "kind": "entity", "entity": "Pet"},
    {"input": "a.json", "kind": "entity", "entity": "Owner"},
    {"input": "a.json", "kind": "property", "entity": "Pet", "property": "id"},
    {"input": "a.json", "kind": "property", "entity": "Pet", "property": "tag"},
    {"input": "a.json", "kind": "term", "name": "Pet", "term": "pet"},
    {"input": "a.json", "kind": "term", "name": "lot_ref", "term": "lot reference"},
    {"input": "a.json", "kind": "note", "text": "ignored"},
    {"input": "b.rs|a.json", "kind": "synonym", "a": "Credentials", "b": "RoleCredentials"},
    {"input": "c.rs", "kind": "entity", "entity": "HeldOut"},
]


class Score(unittest.TestCase):
    def test_counts_per_kind_and_ignores_other_splits(self):
        pred = [
            {"input": "a.json", "kind": "entity", "entity": "Pet"},
            {"input": "a.json", "kind": "entity", "entity": "Pets"},
            {"input": "a.json", "kind": "property", "entity": "Pet", "property": "id"},
            {"input": "a.json", "kind": "term", "name": "Pet", "term": "pet"},
            {"input": "a.json", "kind": "term", "name": "lot_ref", "term": "lot ref"},
            # the same pair the other way round is the same synonym
            {"input": "a.json|b.rs", "kind": "synonym", "a": "RoleCredentials", "b": "Credentials"},
            # equal names apart from case and separators are not a synonym
            {"input": "a.json|b.rs", "kind": "synonym", "a": "Role_Credentials", "b": "roleCredentials"},
        ]
        s = score(TRUTH, pred, split_inputs(MANIFEST, "dev"))
        self.assertEqual(s["inputs"], ["a.json", "b.rs"])
        self.assertEqual((s["entity"]["truth"], s["entity"]["matched"], s["entity"]["pred"]), (2, 1, 2))
        self.assertEqual(s["entity"]["f1"], 0.5)
        self.assertEqual(s["entity_misses"], ["a.json:Owner"])
        self.assertEqual(s["entity_extras"], ["a.json:Pets"])
        self.assertEqual((s["property"]["recall"], s["property"]["precision"]), (0.5, 1.0))
        self.assertEqual((s["term"]["exact"], s["term"]["truth"], s["term"]["missing"]), (1, 2, 0))
        self.assertEqual(len(s["term"]["wrong"]), 1)
        self.assertEqual(len(s["synonym"]["found"]), 1)
        self.assertEqual(s["synonym"]["extra"], [])

    def test_a_prediction_outside_the_split_is_refused(self):
        pred = [{"input": "c.rs", "kind": "entity", "entity": "HeldOut"}]
        with self.assertRaises(ScoreError):
            score(TRUTH, pred, split_inputs(MANIFEST, "dev"))
        with self.assertRaises(ScoreError):
            score(TRUTH, [{"input": "a.json|c.rs", "kind": "synonym", "a": "x", "b": "y"}],
                  split_inputs(MANIFEST, "dev"))

    def test_empty_prediction_scores_zero_without_dividing_by_zero(self):
        s = score(TRUTH, [], split_inputs(MANIFEST, "dev"))
        self.assertEqual((s["entity"]["f1"], s["term"]["accuracy"], s["term"]["missing"]), (0.0, 0.0, 2))

    def test_cli_reports_bad_input_as_an_error(self):
        with tempfile.TemporaryDirectory() as d:
            paths = {n: os.path.join(d, n) for n in ("m.json", "t.jsonl", "p.jsonl")}
            with open(paths["m.json"], "w") as f:
                json.dump(MANIFEST, f)
            with open(paths["t.jsonl"], "w") as f:
                f.write("\n".join(json.dumps(r) for r in TRUTH))
            with open(paths["p.jsonl"], "w") as f:
                f.write("{not json\n")
            args = ["score", "--truth", paths["t.jsonl"], "--pred", paths["p.jsonl"], "--manifest",
                    paths["m.json"], "--split", "dev"]
            err = io.StringIO()
            with redirect_stderr(err):
                self.assertEqual(main(args), 2)
            self.assertIn("not JSON", err.getvalue())
            with open(paths["p.jsonl"], "w") as f:
                f.write(json.dumps({"input": "a.json", "kind": "entity", "entity": "Pet"}) + "\n")
            out = io.StringIO()
            with redirect_stdout(out):
                self.assertEqual(main(args), 0)
            self.assertEqual(json.loads(out.getvalue())["entity"]["matched"], 1)


if __name__ == "__main__":
    unittest.main()
