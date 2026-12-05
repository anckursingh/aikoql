#!/usr/bin/env python3
"""Tests for ontology_score.py: hand-worked unit cases, seeded metamorphic laws, and a leakage check.

    python3 benchmarks/scripts/test_ontology_score.py
    AIKOQL_FUZZ_ITERS=25000 python3 benchmarks/scripts/test_ontology_score.py
"""
import copy, json, os, subprocess, sys, tempfile, unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from ontology_score import CATEGORIES, ScoreError, redact, score

SHA = "a" * 64
ITERS = int(os.environ.get("AIKOQL_FUZZ_ITERS", "500"))
SCRIPT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "ontology_score.py")


def edge(child, ccols, parent, pcols, **extra):
    return {"child": child, "child_cols": list(ccols), "parent": parent, "parent_cols": list(pcols), **extra}


def truth(*cases):
    return {"dataset": "t", "sha256": SHA, "cases": [{"case": c, "split": s, "edges": e} for c, s, e in cases]}


def preds(*cases, config=None):
    p = {"dataset_sha256": SHA, "cases": [{"case": c, "edges": e} for c, e in cases]}
    if config is not None:
        p["config"] = config
    return p


ORDERS = edge("orders", ["customer_id"], "customers", ["id"])
LINES = edge("lines", ["order_id"], "orders", ["id"])
NOT_LISTS = {"child": "a", "child_cols": "x", "parent": "b", "parent_cols": "y"}


class Counts(unittest.TestCase):
    def test_a_perfect_prediction_scores_one(self):
        r = score(truth(("db", "dev", [ORDERS, LINES])), preds(("db", [ORDERS, LINES])))
        self.assertEqual((r["micro"]["tp"], r["micro"]["fp"], r["micro"]["fn"]), (2, 0, 0))
        self.assertEqual((r["micro"]["precision"], r["micro"]["recall"], r["micro"]["f1"]), (1.0, 1.0, 1.0))

    def test_no_predictions_is_recall_zero_and_precision_unknown(self):
        r = score(truth(("db", "dev", [ORDERS])), preds(("db", [])))
        self.assertEqual(r["micro"]["recall"], 0.0)
        self.assertIsNone(r["micro"]["precision"])
        self.assertIsNone(r["micro"]["f1"])

    def test_no_truth_is_precision_zero_and_recall_unknown(self):
        r = score(truth(("db", "hardneg", [])), preds(("db", [ORDERS])))
        self.assertEqual(r["micro"]["precision"], 0.0)
        self.assertIsNone(r["micro"]["recall"])

    def test_nothing_at_all_is_unknown_never_perfect(self):
        r = score(truth(("db", "dev", [])), preds(("db", [])))
        self.assertIsNone(r["micro"]["precision"])
        self.assertIsNone(r["micro"]["recall"])

    def test_a_reversed_edge_is_a_false_positive_and_a_false_negative(self):
        rev = edge("customers", ["id"], "orders", ["customer_id"])
        r = score(truth(("db", "dev", [ORDERS])), preds(("db", [rev])))
        self.assertEqual((r["micro"]["tp"], r["micro"]["fp"], r["micro"]["fn"]), (0, 1, 1))
        self.assertEqual(sorted(e["shape"] for e in r["cases"][0]["errors"]), ["reversed", "reversed"])

    def test_same_tables_other_columns_is_named_wrong_columns(self):
        r = score(truth(("db", "dev", [ORDERS])), preds(("db", [edge("orders", ["seller_id"], "customers", ["id"])])))
        self.assertEqual(sorted(e["shape"] for e in r["cases"][0]["errors"]), ["wrong_columns", "wrong_columns"])

    def test_a_composite_key_matches_in_any_pair_order_but_not_mispaired(self):
        t = edge("ship", ["a", "b"], "stock", ["x", "y"])
        permuted = edge("ship", ["b", "a"], "stock", ["y", "x"])
        mispaired = edge("ship", ["a", "b"], "stock", ["y", "x"])
        self.assertEqual(score(truth(("db", "dev", [t])), preds(("db", [permuted])))["micro"]["tp"], 1)
        self.assertEqual(score(truth(("db", "dev", [t])), preds(("db", [mispaired])))["micro"]["tp"], 0)

    def test_case_and_quoting_do_not_matter(self):
        p = edge('"Orders"', ["`Customer_ID`"], "[CUSTOMERS]", ['"id"'])
        self.assertEqual(score(truth(("db", "dev", [ORDERS])), preds(("db", [p])))["micro"]["tp"], 1)

    def test_a_dotted_name_is_one_identifier_not_two(self):
        t = edge("crm.orders", ["customer_id"], "crm.customers", ["id"])
        p = edge("crm", ["customer_id"], "orders.customers", ["id"])
        self.assertEqual(score(truth(("db", "dev", [t])), preds(("db", [p])))["micro"]["tp"], 0)

    def test_a_duplicate_prediction_counts_once_and_is_reported(self):
        r = score(truth(("db", "dev", [ORDERS])), preds(("db", [ORDERS, copy.deepcopy(ORDERS)])))
        self.assertEqual((r["micro"]["tp"], r["micro"]["fp"]), (1, 0))
        self.assertEqual(r["cases"][0]["duplicates"], 1)

    def test_micro_and_macro_match_a_hand_worked_example(self):
        # case a: 2 truth, 2 right + 2 wrong; case b: 1 truth, 1 right.
        wrong1, wrong2 = edge("x", ["p"], "y", ["q"]), edge("x", ["r"], "y", ["s"])
        r = score(truth(("a", "dev", [ORDERS, LINES]), ("b", "dev", [ORDERS])),
                  preds(("a", [ORDERS, LINES, wrong1, wrong2]), ("b", [ORDERS])))
        self.assertEqual((r["micro"]["tp"], r["micro"]["fp"], r["micro"]["fn"]), (3, 2, 0))
        self.assertAlmostEqual(r["micro"]["precision"], 3 / 5)
        self.assertAlmostEqual(r["macro"]["precision"], (0.5 + 1.0) / 2)
        self.assertEqual(r["macro"]["precision_cases"], 2)
        self.assertAlmostEqual(r["macro"]["recall"], 1.0)

    def test_macro_skips_cases_whose_metric_is_unknown(self):
        r = score(truth(("a", "dev", [ORDERS]), ("b", "dev", [LINES])), preds(("a", [ORDERS]), ("b", [])))
        self.assertAlmostEqual(r["macro"]["precision"], 1.0)
        self.assertEqual(r["macro"]["precision_cases"], 1)

    def test_counts_are_kept_per_split(self):
        r = score(truth(("a", "dev", [ORDERS]), ("b", "heldout", [LINES]), ("c", "hardneg", [])),
                  preds(("a", [ORDERS]), ("b", []), ("c", [LINES])))
        self.assertEqual(r["splits"]["dev"]["tp"], 1)
        self.assertEqual(r["splits"]["heldout"]["fn"], 1)
        self.assertEqual(r["splits"]["hardneg"]["fp"], 1)
        self.assertEqual(r["cases"][0]["split"], "dev")

    def test_a_threshold_drops_low_scores_and_an_unscored_edge_always_counts(self):
        low = dict(ORDERS, score=0.4)
        r = score(truth(("db", "dev", [ORDERS, LINES])), preds(("db", [low, LINES])), threshold=0.5)
        self.assertEqual((r["micro"]["tp"], r["micro"]["fn"]), (1, 1))
        self.assertEqual(r["threshold"], 0.5)

    def test_a_case_the_harness_failed_on_is_all_misses_and_marked_failed(self):
        # the error text stays in the predictions file: it can quote row data, so the results only flag it
        t = truth(("db", "dev", [ORDERS]))
        p = {"dataset_sha256": SHA, "cases": [{"case": "db", "edges": [], "error": "connection refused"}]}
        r = score(t, p)
        self.assertEqual(r["micro"]["fn"], 1)
        self.assertIs(r["cases"][0]["harness_failed"], True)
        self.assertNotIn("connection refused", json.dumps(r))


class Refusals(unittest.TestCase):
    def refused(self, t, p, word, **kw):
        with self.assertRaises(ScoreError) as cm:
            score(t, p, **kw)
        self.assertIn(word, str(cm.exception))

    def test_a_dataset_hash_mismatch_is_refused(self):
        p = preds(("db", [ORDERS]))
        p["dataset_sha256"] = "b" * 64
        self.refused(truth(("db", "dev", [ORDERS])), p, "sha256")

    def test_unequal_composite_lengths_are_refused(self):
        self.refused(truth(("db", "dev", [ORDERS])), preds(("db", [edge("a", ["x", "y"], "b", ["z"])])), "child_cols")

    def test_empty_columns_are_refused(self):
        self.refused(truth(("db", "dev", [edge("a", [], "b", [])])), preds(("db", [])), "child_cols")

    def test_a_missing_field_is_refused(self):
        bad = {"child": "a", "child_cols": ["x"], "parent_cols": ["y"]}
        self.refused(truth(("db", "dev", [ORDERS])), preds(("db", [bad])), "parent")

    def test_non_list_columns_are_refused(self):
        self.refused(truth(("db", "dev", [ORDERS])), preds(("db", [NOT_LISTS])), "child_cols")

    def test_a_non_text_identifier_is_refused(self):
        self.refused(truth(("db", "dev", [edge("a", [1], "b", ["y"])])), preds(("db", [])), "child_cols")

    def test_an_unknown_split_is_refused(self):
        self.refused(truth(("db", "test", [ORDERS])), preds(("db", [])), "split")

    def test_a_case_missing_from_the_predictions_is_refused(self):
        self.refused(truth(("a", "dev", [ORDERS]), ("b", "dev", [])), preds(("a", [ORDERS])), "b")

    def test_a_case_not_in_the_truth_is_refused(self):
        self.refused(truth(("a", "dev", [ORDERS])), preds(("a", [ORDERS]), ("zzz", [])), "zzz")

    def test_a_repeated_case_is_refused(self):
        self.refused(truth(("a", "dev", [ORDERS]), ("a", "dev", [])), preds(("a", [ORDERS])), "a")

    def test_a_score_outside_zero_to_one_or_not_a_number_is_refused(self):
        for bad in (1.5, -0.1, "0.9", True, float("nan")):
            self.refused(truth(("db", "dev", [ORDERS])), preds(("db", [dict(ORDERS, score=bad)])), "score")

    def test_an_unknown_category_is_refused_not_filed_as_other(self):
        p = preds(("db", []))
        p["annotations"] = [{"case": "db", "edge": ORDERS, "category": "other"}]
        self.refused(truth(("db", "dev", [ORDERS])), p, "category")

    def test_an_annotation_for_an_edge_that_is_no_error_is_refused(self):
        p = preds(("db", [ORDERS]))
        p["annotations"] = [{"case": "db", "edge": ORDERS, "category": "lexical_ambiguity"}]
        self.refused(truth(("db", "dev", [ORDERS])), p, "annotation")

    def test_a_known_category_lands_on_its_error(self):
        p = preds(("db", []))
        p["annotations"] = [{"case": "db", "edge": ORDERS, "category": "lexical_ambiguity"}]
        r = score(truth(("db", "dev", [ORDERS])), p)
        self.assertEqual(r["cases"][0]["errors"][0]["category"], "lexical_ambiguity")

    def test_the_categories_are_the_twelve_of_the_taxonomy(self):
        self.assertEqual(len(CATEGORIES), 12)
        self.assertIn("ground_truth_ambiguity", CATEGORIES)


class Output(unittest.TestCase):
    def run_cli(self, t, p, *args):
        with tempfile.TemporaryDirectory() as d:
            tp, pp, out = (os.path.join(d, n) for n in ("t.json", "p.json", "out.json"))
            for path, obj in ((tp, t), (pp, p)):
                with open(path, "w") as f:
                    json.dump(obj, f)
            proc = subprocess.run([sys.executable, "-I", SCRIPT, "--truth", tp, "--predictions", pp, "--out", out, *args],
                                  capture_output=True, text=True)
            body = b""
            if os.path.exists(out):
                with open(out, "rb") as f:
                    body = f.read()
            return proc, body

    def test_two_runs_write_byte_identical_results(self):
        t, p = truth(("b", "dev", [ORDERS]), ("a", "dev", [LINES])), preds(("a", [LINES]), ("b", []))
        (p1, b1), (p2, b2) = self.run_cli(t, p), self.run_cli(t, p)
        self.assertEqual((p1.returncode, p2.returncode), (0, 0), p1.stderr)
        self.assertEqual(b1, b2)
        self.assertTrue(b1)

    def test_bad_input_exits_nonzero_with_a_named_error_and_writes_nothing(self):
        p = preds(("db", [NOT_LISTS]))
        proc, body = self.run_cli(truth(("db", "dev", [ORDERS])), p)
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("child_cols", proc.stderr)
        self.assertEqual(body, b"")

    def test_no_secret_or_data_value_reaches_the_results_file(self):
        cfg = {"source": "postgres://u:CANARYPW@h:5432/db", "api_key": "CANARYKEY",
               "nested": [{"password": "CANARYNEST"}], "dsn": "mysql://CANARYUSER:CANARYPW2@h/db"}
        leaky = dict(ORDERS, evidence={"sample": ["CANARYROW"]}, note="CANARYNOTE")
        p = preds(("db", [leaky]), config=cfg)
        p["cases"][0]["error"] = "row CANARYERR failed"
        proc, body = self.run_cli(truth(("db", "dev", [LINES])), p)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertNotIn(b"CANARY", body.replace(b"CANARYUSER", b""), body.decode())
        self.assertIn(b"postgres://u:***@h:5432/db", body)

    def test_redact_hides_every_common_dsn_password_form(self):
        for dsn in ("postgres://u:p@ssCANARY@h/db", "postgres://u:ab/CANARY@h/db", "postgres://u:CANARY@h/db",
                    "host=h user=u password=CANARY dbname=d", "host=h password='CAN ARY' dbname=d",
                    "postgres://h/db?password=CANARY", "postgres://h/db?sslmode=x&sslpassword=CANARY&a=b",
                    "Server=h;Pwd=CANARY;Database=d", "PASSWD=CANARY"):
            out = json.dumps(redact({"source": dsn}))
            self.assertNotIn("CANARY", out, dsn)
            self.assertNotIn("ARY", out, dsn)

    def test_redact_hides_passwords_in_urls_and_secret_keys(self):
        r = redact({"url": "https://a:b@x/y", "plain": "https://x/y", "Token": "t", "client_secret": "s", "n": 3})
        self.assertEqual(r, {"url": "https://a:***@x/y", "plain": "https://x/y", "Token": "***",
                             "client_secret": "***", "n": 3})


# ---- seeded metamorphic laws ------------------------------------------------------------------------------------

class Rng:
    def __init__(self, seed):
        self.s = seed or 1

    def next(self):
        x = self.s
        x ^= (x << 13) & 0xFFFFFFFFFFFFFFFF
        x ^= x >> 7
        x ^= (x << 17) & 0xFFFFFFFFFFFFFFFF
        self.s = x & 0xFFFFFFFFFFFFFFFF
        return self.s

    def below(self, n):
        return self.next() % n

    def pick(self, xs):
        return xs[self.below(len(xs))]


NAMES = ["a", "b", "orders", "Customer", "crm.accounts", "naïve", "名前", "sp ace", "dq\"x", "o'r", "x.y.z", "AB"]
HOSTILE = ["ü", "名", "a b", "q\"", "dot.", "'s", "[x", "Ω"]


def rand_edge(rng):
    n = 1 + rng.below(3)
    e = edge(rng.pick(NAMES), [rng.pick(NAMES) for _ in range(n)], rng.pick(NAMES), [rng.pick(NAMES) for _ in range(n)])
    if rng.below(3) == 0:
        e["score"] = rng.below(101) / 100
    return e


def rand_dataset(rng):
    cases_t, cases_p = [], []
    for i in range(1 + rng.below(4)):
        tr = [rand_edge(rng) for _ in range(rng.below(5))]
        pr = [copy.deepcopy(rng.pick(tr)) if tr and rng.below(2) else rand_edge(rng) for _ in range(rng.below(6))]
        cases_t.append((f"c{i}", rng.pick(["dev", "heldout", "hardneg"]), [{k: v for k, v in e.items() if k != "score"} for e in tr]))
        cases_p.append((f"c{i}", pr))
    return truth(*cases_t), preds(*cases_p)


def counts(r):
    return r["micro"]["tp"], r["micro"]["fp"], r["micro"]["fn"]


def norm(s):
    s = s.strip().lower()
    while len(s) >= 2 and (s[0], s[-1]) in (('"', '"'), ("`", "`"), ("[", "]"), ("'", "'")):
        s = s[1:-1].strip()
    return s


def brute(t, p, threshold=None):
    """An independent counter: compare every truth edge with every prediction by hand."""
    def key(e):
        return (norm(e["child"]), norm(e["parent"]), sorted(zip(map(norm, e["child_cols"]), map(norm, e["parent_cols"]))))
    tp = fp = fn = 0
    for tc, pc in zip(t["cases"], p["cases"]):
        tk, pk = [], []
        for e in tc["edges"]:
            if key(e) not in tk:
                tk.append(key(e))
        for e in pc["edges"]:
            if (threshold is None or e.get("score", 1.0) >= threshold) and key(e) not in pk:
                pk.append(key(e))
        tp += sum(1 for k in pk if k in tk)
        fp += sum(1 for k in pk if k not in tk)
        fn += sum(1 for k in tk if k not in pk)
    return tp, fp, fn


class Laws(unittest.TestCase):
    def each(self, law):
        for seed in range(1, ITERS + 1):
            rng = Rng(seed * 0x9E3779B97F4A7C15 & 0xFFFFFFFFFFFFFFFF)
            t, p = rand_dataset(rng)
            try:
                law(rng, t, p)
            except AssertionError as e:
                raise AssertionError(f"seed {seed}: {e}") from None

    def test_counts_equal_a_brute_force_counter(self):
        self.each(lambda rng, t, p: self.assertEqual(counts(score(t, p)), brute(t, p)))

    def test_shuffling_changes_nothing(self):
        def law(rng, t, p):
            before = score(t, p)
            t2, p2 = copy.deepcopy(t), copy.deepcopy(p)
            for doc in (t2, p2):
                doc["cases"].sort(key=lambda _: rng.next())
                for c in doc["cases"]:
                    c["edges"].sort(key=lambda _: rng.next())
            self.assertEqual(score(t2, p2), before)
        self.each(law)

    def test_renaming_through_a_bijection_keeps_the_scores(self):
        def law(rng, t, p):
            before = score(t, p)
            names = sorted({norm(n) for n in NAMES})
            target = [f"{rng.pick(HOSTILE)}{i}" for i in range(len(names))]
            m = dict(zip(names, target))
            def ren(doc):
                doc = copy.deepcopy(doc)
                for c in doc["cases"]:
                    for e in c["edges"]:
                        e["child"], e["parent"] = m[norm(e["child"])], m[norm(e["parent"])]
                        e["child_cols"] = [m[norm(x)] for x in e["child_cols"]]
                        e["parent_cols"] = [m[norm(x)] for x in e["parent_cols"]]
                return doc
            after = score(ren(t), ren(p))
            self.assertEqual((after["micro"], after["macro"], after["splits"]), (before["micro"], before["macro"], before["splits"]))
        self.each(law)

    def test_a_duplicate_prediction_changes_no_score(self):
        def law(rng, t, p):
            c = rng.pick(p["cases"])
            if not c["edges"]:
                return
            before = score(t, p)
            c["edges"].append(copy.deepcopy(rng.pick(c["edges"])))
            after = score(t, p)
            self.assertEqual((after["micro"], after["macro"]), (before["micro"], before["macro"]))
        self.each(law)

    def test_adding_a_missed_true_edge_moves_one_miss_to_a_hit(self):
        def law(rng, t, p):
            i = rng.below(len(t["cases"]))
            before = score(t, p)
            missed = [e for e in before["cases"][[c["case"] for c in before["cases"]].index(t["cases"][i]["case"])]["errors"]
                      if e["kind"] == "fn"]
            if not missed:
                return
            p["cases"][i]["edges"].append(copy.deepcopy(missed[0]["edge"]))
            after = score(t, p)
            tp, fp, fn = counts(before)
            self.assertEqual(counts(after), (tp + 1, fp, fn - 1))
            self.assertGreaterEqual(after["micro"]["recall"], before["micro"]["recall"])
            if before["micro"]["precision"] is not None:
                self.assertGreaterEqual(after["micro"]["precision"], before["micro"]["precision"])
        self.each(law)

    def test_adding_a_false_edge_adds_one_false_positive(self):
        def law(rng, t, p):
            i = rng.below(len(t["cases"]))
            before = score(t, p)
            p["cases"][i]["edges"].append(edge("never_a_table", ["nope"], "nor_this", ["no"]))
            after = score(t, p)
            tp, fp, fn = counts(before)
            self.assertEqual(counts(after), (tp, fp + 1, fn))
            self.assertEqual(after["micro"]["recall"], before["micro"]["recall"])
            if before["micro"]["precision"] is not None:
                self.assertLessEqual(after["micro"]["precision"], before["micro"]["precision"])
        self.each(law)

    def test_splitting_a_case_keeps_the_micro_counts(self):
        def law(rng, t, p):
            before = counts(score(t, p))
            t2, p2 = copy.deepcopy(t), copy.deepcopy(p)
            for i in range(len(t["cases"])):
                tc, pc = t2["cases"][i], p2["cases"][i]
                # move every edge on one table pair to its own case: no edge changes side
                pairs = sorted({(norm(e["child"]), norm(e["parent"])) for e in tc["edges"] + pc["edges"]})
                if not pairs:
                    continue
                moved = pairs[rng.below(len(pairs))]
                on = lambda e: (norm(e["child"]), norm(e["parent"])) == moved
                t2["cases"].append({"case": tc["case"] + "_split", "split": tc["split"], "edges": [e for e in tc["edges"] if on(e)]})
                p2["cases"].append({"case": tc["case"] + "_split", "edges": [e for e in pc["edges"] if on(e)]})
                tc["edges"] = [e for e in tc["edges"] if not on(e)]
                pc["edges"] = [e for e in pc["edges"] if not on(e)]
            self.assertEqual(counts(score(t2, p2)), before)
        self.each(law)

    def test_raising_the_threshold_never_raises_recall(self):
        def law(rng, t, p):
            lo, hi = sorted((rng.below(101) / 100, rng.below(101) / 100))
            r_lo, r_hi = score(t, p, threshold=lo)["micro"]["recall"], score(t, p, threshold=hi)["micro"]["recall"]
            if r_lo is not None:
                self.assertLessEqual(r_hi, r_lo)
            self.assertEqual(counts(score(t, p, threshold=hi)), brute(t, p, threshold=hi))
        self.each(law)


if __name__ == "__main__":
    unittest.main()
