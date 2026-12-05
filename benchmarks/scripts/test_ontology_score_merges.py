#!/usr/bin/env python3
"""Tests for score_merges in ontology_score.py: "these two containers are one concept", scored as unordered pairs.

    python3 benchmarks/scripts/test_ontology_score_merges.py
    AIKOQL_FUZZ_ITERS=25000 python3 benchmarks/scripts/test_ontology_score_merges.py
"""
import json, os, random, sys, unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from ontology_score import ScoreError, score_merges

SHA = "c" * 64
ITERS = int(os.environ.get("AIKOQL_FUZZ_ITERS", "500"))
PAIR = ["crm.accounts", "shop.customers"]


def truth(*cases):
    return {"dataset": "m", "sha256": SHA, "cases": [{"case": c, "split": s, "merges": m} for c, s, m in cases]}


def preds(*cases, **extra):
    return {"dataset_sha256": SHA, "cases": [{"case": c, "merges": m} for c, m in cases], **extra}


def counts(r, at="micro"):
    m = r[at] if at == "micro" else r["splits"][at]
    return m["tp"], m["fp"], m["fn"]


class Counts(unittest.TestCase):
    def test_the_pair_found_in_either_order_is_a_hit(self):
        for p in (PAIR, PAIR[::-1]):
            self.assertEqual(counts(score_merges(truth(("a", "dev", [PAIR])), preds(("a", [p])))), (1, 0, 0))

    def test_a_wrong_pair_is_a_false_positive_and_the_true_one_a_miss(self):
        r = score_merges(truth(("a", "dev", [PAIR])), preds(("a", [["crm.accounts", "shop.legacy_customers"]])))
        self.assertEqual(counts(r), (0, 1, 1))
        self.assertEqual([(e["kind"], e["shape"], e["pair"]) for e in r["cases"][0]["errors"]],
                         [("fn", "missed", PAIR), ("fp", "unmatched", ["crm.accounts", "shop.legacy_customers"])])

    def test_a_pair_predicted_twice_counts_once_and_names_are_normalized(self):
        r = score_merges(truth(("a", "dev", [PAIR])), preds(("a", [PAIR, ['"CRM.Accounts"', "[shop.customers]"]])))
        self.assertEqual(counts(r), (1, 0, 0))
        self.assertEqual(r["cases"][0]["duplicates"], 1)

    def test_no_merge_anywhere_gives_null_metrics(self):
        r = score_merges(truth(("a", "dev", [])), preds(("a", [])))
        self.assertIsNone(r["micro"]["precision"])

    def test_splits_are_scored_apart_and_a_failure_is_flagged_without_its_text(self):
        p = preds(("a", [PAIR]), ("b", []))
        p["cases"][1]["error"] = "pwd=hunter2"
        r = score_merges(truth(("a", "dev", [PAIR]), ("b", "heldout", [PAIR])), p)
        self.assertEqual((counts(r, "dev"), counts(r, "heldout")), ((1, 0, 0), (0, 0, 1)))
        self.assertTrue(r["cases"][1]["harness_failed"])
        self.assertNotIn("hunter2", json.dumps(r))


class Refusals(unittest.TestCase):
    def refuse(self, t, p, needle):
        with self.assertRaises(ScoreError) as cm:
            score_merges(t, p)
        self.assertIn(needle, str(cm.exception))

    def test_bad_input_is_a_named_error(self):
        good = truth(("a", "dev", [PAIR]))
        self.refuse(good, {**preds(("a", [])), "dataset_sha256": "d" * 64}, "sha256")
        self.refuse(good, preds(("a", [["crm.accounts"]])), "two")
        self.refuse(good, preds(("a", [["crm.accounts", "CRM.accounts"]])), "itself")
        self.refuse(good, preds(("a", ["crm.accounts"])), "two")
        self.refuse(good, preds(("a", [["crm.accounts", 3]])), "text")
        self.refuse(truth(("a", "dev", [[PAIR[0], PAIR[0]]])), preds(("a", [])), "itself")
        self.refuse(good, preds(("z", [])), "z")


class Laws(unittest.TestCase):
    def test_counts_equal_a_brute_force_counter_under_reordering(self):
        rng = random.Random("merges")
        names = [f"s{i}.t{j}" for i in range(3) for j in range(3)]
        for _ in range(ITERS):
            def pairs():
                return [rng.sample(names, 2) for _ in range(rng.randint(0, 5))]
            t, p = pairs(), pairs()
            ts, ps = {frozenset(x) for x in t}, {frozenset(x) for x in p}
            want = (len(ts & ps), len(ps - ts), len(ts - ps))
            self.assertEqual(counts(score_merges(truth(("a", "dev", t)), preds(("a", p)))), want, (t, p))
            flipped = [x[::-1] for x in reversed(p)]
            self.assertEqual(counts(score_merges(truth(("a", "dev", t)), preds(("a", flipped)))), want)


if __name__ == "__main__":
    unittest.main()
