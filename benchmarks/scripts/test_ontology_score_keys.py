#!/usr/bin/env python3
"""Tests for score_keys in ontology_score.py: each table's key scored as a column set.

    python3 benchmarks/scripts/test_ontology_score_keys.py
    AIKOQL_FUZZ_ITERS=25000 python3 benchmarks/scripts/test_ontology_score_keys.py
"""
import json, os, random, sys, unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from ontology_score import ScoreError, score_keys

SHA = "b" * 64
ITERS = int(os.environ.get("AIKOQL_FUZZ_ITERS", "500"))


def truth(*cases):
    return {"dataset": "k", "sha256": SHA, "cases": [{"case": c, "split": s, "keys": k} for c, s, k in cases]}


def preds(*cases, **extra):
    return {"dataset_sha256": SHA, "cases": [{"case": c, "keys": k} for c, k in cases], **extra}


def counts(r, at="micro"):
    m = r[at] if at == "micro" else r["splits"][at]
    return m["tp"], m["fp"], m["fn"]


T = {"orders": ["id"], "lines": ["order_id", "line_no"], "log": []}


class Counts(unittest.TestCase):
    def test_every_key_found_scores_one(self):
        r = score_keys(truth(("db", "dev", T)), preds(("db", {"orders": ["id"], "lines": ["line_no", "order_id"]})))
        self.assertEqual(counts(r), (2, 0, 0))
        self.assertEqual(r["micro"]["precision"], 1.0)

    def test_a_key_on_a_keyless_table_is_a_false_positive(self):
        r = score_keys(truth(("db", "dev", T)), preds(("db", {**T, "log": ["ts"]})))
        self.assertEqual(counts(r), (2, 1, 0))
        self.assertEqual([(e["kind"], e["table"], e["shape"]) for e in r["cases"][0]["errors"]], [("fp", "log", "keyless")])

    def test_a_wrong_key_is_a_false_positive_and_a_miss(self):
        r = score_keys(truth(("db", "dev", T)), preds(("db", {**T, "lines": ["order_id"]})))
        self.assertEqual(counts(r), (1, 1, 1))
        self.assertEqual({(e["kind"], e["shape"]) for e in r["cases"][0]["errors"]},
                         {("fp", "wrong_columns"), ("fn", "wrong_columns")})

    def test_an_omitted_or_empty_prediction_is_a_miss_where_a_key_exists(self):
        for p in ({"orders": ["id"]}, {"orders": ["id"], "lines": [], "log": []}):
            r = score_keys(truth(("db", "dev", T)), preds(("db", p)))
            self.assertEqual(counts(r), (1, 0, 1))
            self.assertEqual([(e["kind"], e["shape"]) for e in r["cases"][0]["errors"]], [("fn", "missed")])

    def test_quotes_case_and_column_order_do_not_matter(self):
        r = score_keys(truth(("db", "dev", T)), preds(("db", {'"Orders"': ["`ID`"], "[lines]": ["LINE_NO", "'order_id'"]})))
        self.assertEqual(counts(r), (2, 0, 0))

    def test_no_keys_at_all_gives_null_metrics_not_zero(self):
        r = score_keys(truth(("db", "dev", {"log": []})), preds(("db", {})))
        self.assertEqual(counts(r), (0, 0, 0))
        self.assertIsNone(r["micro"]["precision"])
        self.assertIsNone(r["micro"]["recall"])

    def test_splits_are_scored_apart(self):
        r = score_keys(truth(("a", "dev", T), ("b", "heldout", T)), preds(("a", T), ("b", {})))
        self.assertEqual(counts(r, "dev"), (2, 0, 0))
        self.assertEqual(counts(r, "heldout"), (0, 0, 2))

    def test_a_prediction_on_a_table_the_truth_calls_ambiguous_is_ignored(self):
        t = truth(("db", "dev", T))
        t["cases"][0]["ambiguous"] = ["Two"]
        r = score_keys(t, preds(("db", {**T, '"two"': ["a"]})))
        self.assertEqual(counts(r), (2, 0, 0))
        with self.assertRaises(ScoreError):
            score_keys(t, preds(("db", {**T, "three": ["a"]})))

    def test_a_harness_failure_is_flagged_and_its_text_never_copied(self):
        p = preds(("db", {}))
        p["cases"][0]["error"] = "postgres://u:hunter2@h/db refused"
        r = score_keys(truth(("db", "dev", T)), p)
        self.assertTrue(r["cases"][0]["harness_failed"])
        self.assertNotIn("hunter2", json.dumps(r))


class Refusals(unittest.TestCase):
    def refuse(self, t, p, needle):
        with self.assertRaises(ScoreError) as cm:
            score_keys(t, p)
        self.assertIn(needle, str(cm.exception))

    def test_bad_input_is_a_named_error(self):
        good = truth(("db", "dev", T))
        self.refuse(good, {**preds(("db", T)), "dataset_sha256": "c" * 64}, "sha256")
        self.refuse(good, preds(("db", {"nope": ["id"]})), "nope")
        self.refuse(good, preds(("db", {"orders": "id"})), "list")
        self.refuse(good, preds(("db", {"orders": ["id", "ID"]})), "twice")
        self.refuse(good, preds(("db", {"orders": ["id"], '"ORDERS"': ["id"]})), "twice")
        self.refuse(truth(("db", "dev", {"a": [], "A": []})), preds(("db", {})), "twice")
        self.refuse(good, preds(("other", T)), "other")
        self.refuse(good, preds(), "missing")
        self.refuse(truth(("db", "test", T)), preds(("db", T)), "split")
        self.refuse(good, preds(("db", {"orders": [7]})), "text")


class Leakage(unittest.TestCase):
    def test_results_hold_only_identifiers_counts_and_a_redacted_config(self):
        p = preds(("db", T), config={"url": "postgres://u:hunter2@h/db", "token": "t0k"})
        p["cases"][0]["rows"] = ["CANARYROW"]
        text = json.dumps(score_keys(truth(("db", "dev", T)), p))
        for secret in ("hunter2", "t0k", "CANARYROW"):
            self.assertNotIn(secret, text)


class Laws(unittest.TestCase):
    def test_counts_equal_a_brute_force_counter_and_survive_reordering_and_quoting(self):
        rng = random.Random("keys")
        cols = ["id", "a", "b", "c", "d"]
        for _ in range(ITERS):
            tables = [f"t{i}" for i in range(rng.randint(1, 6))]
            tk = {t: rng.sample(cols, rng.randint(0, 3)) for t in tables}
            pk = {t: rng.sample(cols, rng.randint(0, 3)) for t in tables if rng.random() < 0.8}
            want = [0, 0, 0]
            for t in tables:
                a, b = set(tk[t]), set(pk.get(t, []))
                if b and a == b:
                    want[0] += 1
                if b and a != b:
                    want[1] += 1
                if a and a != b:
                    want[2] += 1
            r = score_keys(truth(("db", "dev", tk)), preds(("db", pk)))
            self.assertEqual(counts(r), tuple(want), (tk, pk))
            shuffled = {f'"{t.upper()}"': rng.sample(c, len(c)) for t, c in reversed(list(pk.items()))}
            self.assertEqual(counts(score_keys(truth(("db", "dev", tk)), preds(("db", shuffled)))), tuple(want))


if __name__ == "__main__":
    unittest.main()
