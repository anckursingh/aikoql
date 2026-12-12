#!/usr/bin/env python3
"""Tests for Dataset B (benchmarks/ontology/dataset_b): the financial-metric ground truth.

    python3 benchmarks/scripts/test_ontology_dataset_b.py

The truth was reviewed independently by Codex and the advisor before any scoring (D4). Its files are
pinned by a digest: changing data, questions or expected answers fails here until the pin is
updated in the same change, so a reviewed answer never drifts silently.
"""
import hashlib, json, pathlib, subprocess, sys, unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
B = ROOT / "benchmarks" / "ontology" / "dataset_b"
CATEGORIES = {
    "concept_absent", "unmapped", "metric_undefined", "relationship_missing",
    "source_inaccessible", "time_range_unsupported", "ambiguous", "evidence_insufficient",
}
# sha256 over data.json, ontology.json, questions.json, expected.json (in that order)
DIGEST = "fbe3855b19dcc264ff5661f29a5341e6ba29909b2488987ec2011e94c8eb7fdd"


def load(name):
    return json.loads((B / name).read_text())


class DatasetB(unittest.TestCase):
    def test_expected_answers_are_what_the_oracle_computes(self):
        r = subprocess.run([sys.executable, "-I", str(B / "expected.py"), "--check"],
                           capture_output=True, text=True)
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)

    def test_every_question_is_unique_and_answered_or_classified(self):
        q = load("questions.json")
        ids = [x["id"] for k in ("answerable", "unanswerable", "errors") for x in q[k]]
        self.assertEqual(len(ids), len(set(ids)))
        self.assertEqual(sorted(load("expected.json")["answers"]), sorted(a["id"] for a in q["answerable"]))
        for u in q["unanswerable"]:
            self.assertTrue(u["categories"] and set(u["categories"]) <= CATEGORIES, u)
        self.assertEqual(set().union(*(u["categories"] for u in q["unanswerable"])) - CATEGORIES, set())

    def test_questions_name_metrics_and_dimensions_the_ontology_defines(self):
        o, q = load("ontology.json"), load("questions.json")
        metrics = {m["id"] for m in o["metrics"]}
        aliases = {a["name"] for m in o["metrics"] for a in m.get("aliases", [])}
        dims = {d["id"] for d in o["dimensions"]}
        absent = {u["question"]["metric"] for u in q["unanswerable"] if "concept_absent" in u["categories"]}
        for k in ("answerable", "unanswerable", "errors"):
            for x in q[k]:
                name = x["question"]["metric"]
                self.assertTrue(name in metrics or name in aliases or name in absent, name)
        for a in q["answerable"]:
            m = next(m for m in o["metrics"] if m["id"] == a["question"]["metric"])
            for g in a["question"].get("group_by", []):
                self.assertIn(g, set(m["dimensions"]) & dims, (a["id"], g))

    def test_every_reference_in_the_data_resolves(self):
        d = load("data.json")["classes"]
        ids = {c: {r[next(iter(r))] for r in rows} for c, rows in d.items()}
        for o in d["Order"]:
            self.assertIn(o["customer_id"], ids["Customer"])
        for c, key in (("OrderLine", "order_id"), ("Refund", "order_id")):
            for r in d[c]:
                self.assertIn(r[key], ids["Order"])
        for b in d["AccountBalance"] + d["BalanceTie"]:
            self.assertIn(b["customer_id"], ids["Customer"])

    def test_every_money_property_declares_its_decimal_shape_and_currency(self):
        for cls, c in load("ontology.json")["classes"].items():
            for p in c["properties"]:
                if p.get("currency") or p.get("currency_property"):
                    self.assertIsNotNone(p.get("decimal"), (cls, p["name"]))
                    # a decimal shape applies only to a numeric value type (metric_check::property_kind)
                    self.assertIn(p["value_type"], ("Int", "Float"), (cls, p["name"]))
                    self.assertFalse(p.get("currency") and p.get("currency_property"), (cls, p["name"]))

    def test_the_reviewed_files_are_pinned(self):
        h = hashlib.sha256()
        for name in ("data.json", "ontology.json", "questions.json", "expected.json"):
            h.update((B / name).read_bytes())
        self.assertEqual(h.hexdigest(), DIGEST, "Dataset B changed: re-review it, then update DIGEST")


if __name__ == "__main__":
    unittest.main()
