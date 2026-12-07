#!/usr/bin/env python3
"""Tests for ontology_semtypes.py: the column sample that semantic-type labels are written against, and the
label files' validation and scoring.

    python3 benchmarks/scripts/test_ontology_semtypes.py
"""
import json, os, pathlib, sqlite3, sys, tempfile, unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from ontology_semtypes import VOCABULARY, LabelError, load_labels, sample_columns, score_labels


def make_db(path, ddl, rows):
    con = sqlite3.connect(path)
    con.executescript(ddl)
    for table, vals in rows.items():
        for v in vals:
            con.execute(f"INSERT INTO {table} VALUES ({','.join('?' * len(v))})", v)
    con.commit()
    con.close()


class Sample(unittest.TestCase):
    def setUp(self):
        self.d = tempfile.TemporaryDirectory()
        root = pathlib.Path(self.d.name)
        self.dbs = root / "dbs"
        self.dbs.mkdir()
        long = "x" * 300
        make_db(self.dbs / "shop.sqlite", "CREATE TABLE customers (id INTEGER PRIMARY KEY, email TEXT, note TEXT);",
                {"customers": [(i, f"u{i}@example.com", long if i == 1 else None) for i in range(1, 30)]})
        make_db(self.dbs / "school.sqlite", "CREATE TABLE students (sid INTEGER PRIMARY KEY, country TEXT, born TEXT);",
                {"students": [(i, ["US", "IN", "FR"][i % 3], f"2001-0{1 + i % 9}-1{i % 9}") for i in range(1, 30)]})
        make_db(self.dbs / "zoo.sqlite", "CREATE TABLE animals (aid INTEGER PRIMARY KEY, kind TEXT);",
                {"animals": [(i, "cat") for i in range(1, 5)]})
        self.truth = {"dataset": "t", "cases": [{"case": "shop", "split": "dev", "edges": []},
                                                {"case": "school", "split": "heldout", "edges": []},
                                                {"case": "zoo", "split": "hardneg", "edges": []}]}

    def tearDown(self):
        self.d.cleanup()

    def run_sample(self, per_split=10, seed=7):
        return sample_columns([("t", self.dbs, self.truth)], per_split=per_split, seed=seed)

    def test_the_same_seed_gives_the_same_sample_byte_for_byte(self):
        self.assertEqual(json.dumps(self.run_sample()), json.dumps(self.run_sample()))

    def test_another_seed_orders_differently_but_draws_from_the_same_pool(self):
        a, b = self.run_sample(per_split=2, seed=1), self.run_sample(per_split=2, seed=2)
        pool = {(c["db"], c["table"], c["column"]) for c in self.run_sample(per_split=100)["dev"]}
        self.assertTrue({(c["db"], c["table"], c["column"]) for c in a["dev"] + b["dev"]} <= pool)

    def test_dev_and_heldout_come_from_their_own_databases_and_hardneg_from_none(self):
        s = self.run_sample()
        self.assertEqual({c["db"] for c in s["dev"]}, {"shop"})
        self.assertEqual({c["db"] for c in s["heldout"]}, {"school"})
        self.assertEqual(set(s), {"dev", "heldout"})

    def test_each_column_carries_its_type_counts_and_a_few_distinct_values_cut_to_64(self):
        s = self.run_sample()
        note = next(c for c in s["dev"] if c["column"] == "note")
        self.assertEqual(note["declared"], "TEXT")
        self.assertEqual(note["values"], ["x" * 64])
        self.assertEqual((note["rows"], note["non_null"], note["distinct"]), (29, 1, 1))
        country = next(c for c in s["heldout"] if c["column"] == "country")
        self.assertEqual(country["values"], ["IN", "FR", "US"], "first seen order, by rowid")
        email = next(c for c in s["dev"] if c["column"] == "email")
        self.assertEqual(len(email["values"]), 8, "at most 8 values")

    def test_a_hostile_identifier_is_read_as_a_name_not_as_sql(self):
        make_db(self.dbs / "evil.sqlite", 'CREATE TABLE "t""; DROP TABLE x; --" ("c""x" TEXT);',
                {'"t""; DROP TABLE x; --"': [("v",)]})
        self.truth["cases"].append({"case": "evil", "split": "dev", "edges": []})
        evil = [c for c in self.run_sample()["dev"] if c["db"] == "evil"]
        self.assertEqual([(c["table"], c["column"], c["values"]) for c in evil], [('t"; DROP TABLE x; --', 'c"x', ["v"])])


class Labels(unittest.TestCase):
    def setUp(self):
        self.d = tempfile.TemporaryDirectory()
        self.path = pathlib.Path(self.d.name) / "labels.jsonl"

    def tearDown(self):
        self.d.cleanup()

    def write(self, rows):
        self.path.write_text("".join(json.dumps(r) + "\n" for r in rows))

    def test_the_vocabulary_is_closed_and_names_none(self):
        self.assertIn("none", VOCABULARY)
        self.assertEqual(len(VOCABULARY), len(set(VOCABULARY)))

    def test_a_label_outside_the_vocabulary_is_refused_with_its_line(self):
        self.write([{"dataset": "x", "db": "a", "table": "t", "column": "c", "label": "email"},
                    {"dataset": "x", "db": "a", "table": "t", "column": "d", "label": "e-mail"}])
        with self.assertRaisesRegex(LabelError, "line 2"):
            load_labels(self.path)

    def test_a_column_labelled_twice_is_refused(self):
        self.write([{"dataset": "x", "db": "a", "table": "t", "column": "c", "label": "email"},
                    {"dataset": "x", "db": "a", "table": "t", "column": "c", "label": "none"}])
        with self.assertRaisesRegex(LabelError, "twice"):
            load_labels(self.path)

    def test_the_same_database_name_in_two_datasets_is_two_columns(self):
        # Spider and BIRD both ship a formula_1 database
        self.write([{"dataset": "spider", "db": "formula_1", "table": "races", "column": "name", "label": "none"},
                    {"dataset": "bird_dev", "db": "formula_1", "table": "races", "column": "name", "label": "none"}])
        self.assertEqual(len(load_labels(self.path)), 2)

    def test_a_label_without_its_dataset_is_refused(self):
        self.write([{"db": "a", "table": "t", "column": "c", "label": "email"}])
        with self.assertRaisesRegex(LabelError, "line 1"):
            load_labels(self.path)

    def test_scoring_counts_exact_matches_and_a_missing_prediction_as_wrong(self):
        truth = {("x", "a", "t", "c"): "email", ("x", "a", "t", "d"): "none", ("x", "a", "t", "e"): "date"}
        got = {("x", "a", "t", "c"): "email", ("x", "a", "t", "d"): "phone"}
        r = score_labels(truth, got)
        self.assertEqual((r["total"], r["correct"]), (3, 1))
        self.assertEqual(r["confusion"]["none"]["phone"], 1)
        self.assertEqual(r["confusion"]["date"]["(missing)"], 1)


if __name__ == "__main__":
    unittest.main()
