#!/usr/bin/env python3
"""Tests for the link metrics of ontology_score.py (scorer v2) and the truth facts of ontology_link_facts.py:
direction, composite edges, cardinality, junction tables and the hard-negative decoy rate.

    python3 benchmarks/scripts/test_ontology_score_links.py
"""
import copy, json, os, random, sqlite3, sys, tempfile, unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from ontology_score import ScoreError, score
from ontology_link_facts import FactsError, link_facts

SHA = "b" * 64
ITERS = int(os.environ.get("AIKOQL_FUZZ_ITERS", "300"))


def edge(child, ccols, parent, pcols, **extra):
    return {"child": child, "child_cols": list(ccols), "parent": parent, "parent_cols": list(pcols), **extra}


def truth(*cases):
    return {"dataset": "t", "sha256": SHA, "cases": [{"case": c, "split": s, "edges": e} for c, s, e in cases]}


def preds(*cases):
    out = {"dataset_sha256": SHA, "cases": []}
    for c in cases:
        name, edges = c[0], c[1]
        case = {"case": name, "edges": edges}
        if len(c) > 2:
            case["junctions"] = c[2]
        out["cases"].append(case)
    return out


def facts(*cases):
    return {"dataset_sha256": SHA, "cases": [{"case": c, "edges": e, "junctions": j} for c, e, j in cases]}


ORDERS = edge("orders", ["customer_id"], "customers", ["id"])
LINES = edge("lines", ["order_id"], "orders", ["id"])
PROFILE = edge("profiles", ["customer_id"], "customers", ["id"])
SHIP = edge("shipments", ["order_id", "line_no"], "lines", ["order_id", "line_no"])
TAG_A = edge("post_tags", ["post_id"], "posts", ["id"])
TAG_B = edge("post_tags", ["tag_id"], "tags", ["id"])


class Direction(unittest.TestCase):
    def test_direction_counts_the_right_way_against_the_reversed_way(self):
        rev = edge("customers", ["id"], "orders", ["customer_id"])
        r = score(truth(("db", "dev", [ORDERS, LINES])), preds(("db", [rev, LINES])))
        d = r["links"]["all"]["direction"]
        self.assertEqual((d["right"], d["reversed"]), (1, 1))
        self.assertEqual(d["accuracy"], 0.5)

    def test_no_pair_found_either_way_is_unknown_never_perfect(self):
        r = score(truth(("db", "dev", [ORDERS])), preds(("db", [])))
        self.assertIsNone(r["links"]["all"]["direction"]["accuracy"])


class Composite(unittest.TestCase):
    def test_composite_edges_are_scored_on_their_own(self):
        r = score(truth(("db", "dev", [ORDERS, SHIP])), preds(("db", [ORDERS])))
        c = r["links"]["all"]["composite"]
        self.assertEqual((c["tp"], c["fp"], c["fn"]), (0, 0, 1))
        r = score(truth(("db", "dev", [ORDERS, SHIP])), preds(("db", [ORDERS, SHIP])))
        self.assertEqual(r["links"]["all"]["composite"]["recall"], 1.0)

    def test_a_predicted_composite_that_is_not_true_is_a_composite_false_positive(self):
        wrong = edge("shipments", ["order_id", "x"], "lines", ["order_id", "line_no"])
        r = score(truth(("db", "dev", [SHIP])), preds(("db", [wrong])))
        self.assertEqual(r["links"]["all"]["composite"]["fp"], 1)


class Cardinality(unittest.TestCase):
    F = facts(("db", [dict(ORDERS, cardinality="many_to_one"), dict(PROFILE, cardinality="one_to_one")], []))

    def test_cardinality_is_scored_on_found_edges_only(self):
        p = preds(("db", [dict(ORDERS, cardinality="many_to_one"), dict(PROFILE, cardinality="many_to_one")]))
        c = score(truth(("db", "dev", [ORDERS, PROFILE])), p, facts=self.F)["links"]["all"]["cardinality"]
        self.assertEqual((c["right"], c["wrong"], c["missing"]), (1, 1, 0))
        self.assertEqual(c["accuracy"], 0.5)

    def test_a_found_edge_without_a_cardinality_is_missing_not_right(self):
        p = preds(("db", [ORDERS]))
        c = score(truth(("db", "dev", [ORDERS, PROFILE])), p, facts=self.F)["links"]["all"]["cardinality"]
        self.assertEqual((c["right"], c["missing"]), (0, 1))
        self.assertEqual(c["accuracy"], 0.0)

    def test_without_facts_there_is_no_cardinality_block(self):
        r = score(truth(("db", "dev", [ORDERS])), preds(("db", [ORDERS])))
        self.assertNotIn("cardinality", r["links"]["all"])

    def test_an_unknown_cardinality_value_is_refused(self):
        p = preds(("db", [dict(ORDERS, cardinality="lots")]))
        with self.assertRaises(ScoreError):
            score(truth(("db", "dev", [ORDERS, PROFILE])), p, facts=self.F)


class Junctions(unittest.TestCase):
    F = facts(("db", [dict(TAG_A, cardinality="many_to_one"), dict(TAG_B, cardinality="many_to_one")], ["post_tags"]))

    def test_junction_tables_are_scored_as_a_set(self):
        t = truth(("db", "dev", [TAG_A, TAG_B]))
        j = score(t, preds(("db", [TAG_A, TAG_B], ["post_tags"])), facts=self.F)["links"]["all"]["junctions"]
        self.assertEqual((j["tp"], j["fp"], j["fn"]), (1, 0, 0))
        j = score(t, preds(("db", [TAG_A, TAG_B], ["posts"])), facts=self.F)["links"]["all"]["junctions"]
        self.assertEqual((j["tp"], j["fp"], j["fn"]), (0, 1, 1))
        j = score(t, preds(("db", [TAG_A, TAG_B])), facts=self.F)["links"]["all"]["junctions"]
        self.assertEqual((j["tp"], j["fp"], j["fn"]), (0, 0, 1))


class Facts(unittest.TestCase):
    def test_facts_for_another_dataset_are_refused(self):
        f = copy.deepcopy(Cardinality.F)
        f["dataset_sha256"] = "c" * 64
        with self.assertRaises(ScoreError) as e:
            score(truth(("db", "dev", [ORDERS, PROFILE])), preds(("db", [ORDERS])), facts=f)
        self.assertIn("sha256", str(e.exception))

    def test_facts_that_disagree_with_the_truth_edges_are_refused(self):
        f = facts(("db", [dict(LINES, cardinality="many_to_one")], []))
        with self.assertRaises(ScoreError):
            score(truth(("db", "dev", [ORDERS])), preds(("db", [ORDERS])), facts=f)


class Decoys(unittest.TestCase):
    D = {"db": [{"kind": "small_int", "table": "Orders", "column": "Quantity", "mimics": "customers"},
                {"kind": "id_collision", "table": "lines", "column": "customers_id", "mimics": "customers"}]}

    def test_a_decoy_named_as_a_child_column_is_a_decoy_false_positive(self):
        bad = edge("orders", ["quantity"], "customers", ["id"])
        d = score(truth(("db", "hardneg", [ORDERS])), preds(("db", [ORDERS, bad])), decoys=self.D)["links"]["all"]["decoys"]
        self.assertEqual((d["total"], d["predicted"]), (2, 1))
        self.assertEqual(d["fp_rate"], 0.5)
        self.assertEqual(d["by_kind"], {"id_collision": {"total": 1, "predicted": 0},
                                        "small_int": {"total": 1, "predicted": 1}})

    def test_decoys_for_a_case_not_in_the_truth_are_refused(self):
        with self.assertRaises(ScoreError):
            score(truth(("db", "hardneg", [ORDERS])), preds(("db", [ORDERS])), decoys={"nope": []})


class Compatibility(unittest.TestCase):
    def test_v2_keeps_every_v1_number(self):
        t = truth(("a", "dev", [ORDERS, LINES]), ("b", "heldout", [SHIP]))
        p = preds(("a", [ORDERS, edge("x", ["y"], "z", ["w"])]), ("b", [SHIP]))
        r = score(t, p)
        self.assertEqual(r["scorer_version"], 2)
        self.assertEqual((r["micro"]["tp"], r["micro"]["fp"], r["micro"]["fn"]), (2, 1, 1))
        self.assertEqual(r["splits"]["heldout"]["f1"], 1.0)
        self.assertEqual(set(r["links"]), {"all", "dev", "heldout"})

    def test_link_metrics_follow_the_threshold(self):
        t = truth(("db", "dev", [ORDERS]))
        rev = edge("customers", ["id"], "orders", ["customer_id"], score=0.1)
        r = score(t, preds(("db", [dict(ORDERS, score=0.9), rev])), threshold=0.5)
        self.assertEqual(r["links"]["all"]["direction"]["reversed"], 0)

    def test_seeded_metamorphic_laws(self):
        rng = random.Random(20261207)
        names = ["a", "b", "c", "d"]
        for _ in range(ITERS):
            edges = []
            for _ in range(rng.randint(0, 5)):
                n = rng.randint(1, 2)
                edges.append(edge(rng.choice(names), rng.sample(["x", "y", "z"], n), rng.choice(names),
                                  rng.sample(["p", "q", "r"], n)))
            got = [e for e in edges if rng.random() < 0.6] + [dict(edge(e["parent"], e["parent_cols"], e["child"],
                                                                        e["child_cols"])) for e in edges if rng.random() < 0.2]
            r = score(truth(("db", "dev", edges)), preds(("db", got)))
            links = r["links"]["all"]
            # every found pair is either way round, so right + reversed never exceeds what was predicted
            self.assertLessEqual(links["direction"]["right"] + links["direction"]["reversed"], len(got))
            self.assertEqual(links["direction"]["right"], r["micro"]["tp"])
            self.assertLessEqual(links["composite"]["tp"], r["micro"]["tp"])
            shuffled = preds(("db", rng.sample(got, len(got))))
            self.assertEqual(score(truth(("db", "dev", edges)), shuffled)["links"], r["links"])


def _db(path, ddl, rows):
    con = sqlite3.connect(path)
    con.executescript(ddl)
    for table, values in rows.items():
        for v in values:
            con.execute(f"INSERT INTO {table} VALUES ({','.join('?' * len(v))})", v)
    con.commit()
    con.close()


class Builder(unittest.TestCase):
    DDL = """
        CREATE TABLE customers (id INTEGER PRIMARY KEY);
        CREATE TABLE profiles (customer_id INTEGER);
        CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_id INTEGER);
        CREATE TABLE posts (id INTEGER PRIMARY KEY);
        CREATE TABLE tags (id INTEGER PRIMARY KEY);
        CREATE TABLE post_tags (post_id INTEGER, tag_id INTEGER, PRIMARY KEY (post_id, tag_id));
        CREATE TABLE notes (id INTEGER PRIMARY KEY, post_id INTEGER, tag_id INTEGER);
    """
    ROWS = {"customers": [(1,), (2,), (3,)], "profiles": [(1,), (2,), (None,), (None,)],
            "orders": [(1, 1), (2, 1), (3, 2)], "posts": [(1,), (2,)], "tags": [(1,), (2,)],
            "post_tags": [(1, 1), (1, 2), (2, 1)], "notes": [(1, 1, 1), (2, 2, 2)]}
    EDGES = [edge("profiles", ["customer_id"], "customers", ["id"]),
             edge("orders", ["customer_id"], "customers", ["id"]),
             edge("post_tags", ["post_id"], "posts", ["id"]),
             edge("post_tags", ["tag_id"], "tags", ["id"]),
             edge("notes", ["post_id"], "posts", ["id"]),
             edge("notes", ["tag_id"], "tags", ["id"])]

    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        _db(os.path.join(self.dir.name, "db.sqlite"), self.DDL, self.ROWS)
        self.truth = truth(("db", "dev", self.EDGES))

    def tearDown(self):
        self.dir.cleanup()

    def test_cardinality_comes_from_the_child_rows_and_nulls_do_not_repeat(self):
        f = link_facts(self.truth, self.dir.name)
        card = {(e["child"], e["child_cols"][0]): e["cardinality"] for e in f["cases"][0]["edges"]}
        self.assertEqual(card[("profiles", "customer_id")], "one_to_one")
        self.assertEqual(card[("orders", "customer_id")], "many_to_one")
        self.assertEqual(card[("post_tags", "post_id")], "many_to_one")

    def test_a_junction_is_a_table_whose_key_is_made_of_two_or_more_reference_groups(self):
        f = link_facts(self.truth, self.dir.name)
        # notes references posts and tags too, but its key is its own id
        self.assertEqual(f["cases"][0]["junctions"], ["post_tags"])

    def test_facts_name_the_truth_they_were_built_from_and_hold_no_values(self):
        f = link_facts(self.truth, self.dir.name)
        self.assertEqual(f["dataset_sha256"], SHA)
        text = json.dumps(f)
        for e in self.EDGES:
            self.assertIn(e["child"], text)
        self.assertNotIn('"values"', text)
        # the facts are accepted by the scorer as they are
        score(self.truth, preds(("db", self.EDGES)), facts=f)

    def test_a_missing_database_is_an_error_not_an_empty_case(self):
        t = truth(("db", "dev", self.EDGES), ("other", "dev", []))
        with self.assertRaises(FactsError):
            link_facts(t, self.dir.name)


if __name__ == "__main__":
    unittest.main()
