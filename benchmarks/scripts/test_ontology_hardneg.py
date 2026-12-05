#!/usr/bin/env python3
"""Tests for ontology_hardneg.py: decoy columns that look like keys and are not, and truth that never lists them.

    python3 benchmarks/scripts/test_ontology_hardneg.py
"""
import os, pathlib, sqlite3, sys, tempfile, unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from ontology_hardneg import build_hardneg, hardneg_sha, make_hardneg
from ontology_score import score

SHOP = """
CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT);
CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_id INTEGER, total REAL);
CREATE TABLE notes (body TEXT);
"""
EDGES = [{"child": "orders", "child_cols": ["customer_id"], "parent": "customers", "parent_cols": ["id"]}]


def dump(path):
    con = sqlite3.connect(path)
    out = list(con.iterdump())
    con.close()
    return out


class HardNeg(unittest.TestCase):
    def setUp(self):
        self.d = tempfile.TemporaryDirectory()
        self.root = pathlib.Path(self.d.name)
        self.db = self.root / "shop.sqlite"
        con = sqlite3.connect(self.db)
        con.executescript(SHOP)
        con.executemany("INSERT INTO customers VALUES (?, ?)", [(i, f"c{i}") for i in range(1, 21)])
        con.executemany("INSERT INTO orders VALUES (?, ?, ?)", [(i, 1 + i % 20, i * 1.5) for i in range(1, 61)])
        con.execute("INSERT INTO notes VALUES ('x')")
        con.commit()
        con.close()
        self.case = {"case": "shop", "split": "dev", "edges": EDGES}

    def tearDown(self):
        self.d.cleanup()

    def build(self, name="out.sqlite", seed="s"):
        out = self.root / name
        return out, make_hardneg(self.db, self.case, out, seed)

    def test_the_case_is_hardneg_keeps_the_genuine_edges_and_lists_its_decoys(self):
        out, (case, decoys) = self.build()
        self.assertEqual((case["case"], case["split"], case["edges"]), ("shop__hardneg", "hardneg", EDGES))
        self.assertTrue(decoys)
        self.assertTrue({"small_int", "id_collision"} <= {d["kind"] for d in decoys})

    def test_small_int_decoys_fall_inside_the_parent_id_range(self):
        out, (_, decoys) = self.build()
        con = sqlite3.connect(out)
        for d in (d for d in decoys if d["kind"] == "small_int"):
            lo, hi = con.execute(f'SELECT MIN(id), MAX(id) FROM "{d["mimics"]}"').fetchone()
            vals = [v for (v,) in con.execute(f'SELECT "{d["column"]}" FROM "{d["table"]}"')]
            self.assertTrue(vals and all(lo <= v <= hi for v in vals), d)
        con.close()

    def test_an_id_collision_is_named_for_the_parent_with_values_outside_its_range(self):
        out, (_, decoys) = self.build()
        con = sqlite3.connect(out)
        for d in (d for d in decoys if d["kind"] == "id_collision"):
            self.assertEqual(d["column"], f'{d["mimics"]}_id')
            ids = {v for (v,) in con.execute(f'SELECT id FROM "{d["mimics"]}"')}
            vals = [v for (v,) in con.execute(f'SELECT "{d["column"]}" FROM "{d["table"]}"')]
            self.assertTrue(vals and not ids & set(vals), d)
        con.close()

    def test_no_existing_column_or_row_changes(self):
        before = sqlite3.connect(self.db)
        want = {t: before.execute(f'SELECT * FROM "{t}" ORDER BY rowid').fetchall() for t in ("customers", "orders", "notes")}
        before.close()
        out, (_, decoys) = self.build()
        con = sqlite3.connect(out)
        for t, rows in want.items():
            n = len(rows[0]) if rows else 0
            got = [r[:n] for r in con.execute(f'SELECT * FROM "{t}" ORDER BY rowid')]
            self.assertEqual(got, rows, t)
        con.close()

    def test_a_predicted_decoy_is_a_false_positive_and_the_genuine_edge_still_scores(self):
        _, (case, decoys) = self.build()
        d = next(d for d in decoys if d["kind"] == "id_collision")
        decoy_edge = {"child": d["table"], "child_cols": [d["column"]], "parent": d["mimics"], "parent_cols": ["id"]}
        t = {"dataset": "x", "sha256": "s", "cases": [case]}
        p = {"dataset_sha256": "s", "cases": [{"case": case["case"], "edges": EDGES + [decoy_edge]}]}
        m = score(t, p)["splits"]["hardneg"]
        self.assertEqual((m["tp"], m["fp"], m["fn"]), (1, 1, 0))

    def test_the_same_seed_builds_the_same_database_and_another_seed_differs(self):
        a, (ca, da) = self.build("a.sqlite", "s")
        b, (cb, db) = self.build("b.sqlite", "s")
        c, _ = self.build("c.sqlite", "other")
        self.assertEqual((dump(a), ca, da), (dump(b), cb, db))
        self.assertNotEqual(dump(a), dump(c))

    def test_the_source_is_never_written_and_an_existing_output_is_refused(self):
        raw = self.db.read_bytes()
        out, _ = self.build()
        self.assertEqual(self.db.read_bytes(), raw)
        with self.assertRaises(FileExistsError):
            make_hardneg(self.db, self.case, out, "s")

    def test_a_database_with_no_keyed_table_gets_no_decoys(self):
        con = sqlite3.connect(self.root / "bare.sqlite")
        con.execute("CREATE TABLE t (x TEXT)")
        con.close()
        case, decoys = make_hardneg(self.root / "bare.sqlite", {"case": "bare", "split": "dev", "edges": []},
                                    self.root / "bare_out.sqlite", "s")
        self.assertEqual((decoys, case["edges"]), ([], []))


class Build(unittest.TestCase):
    def setUp(self):
        self.d = tempfile.TemporaryDirectory()
        self.root = pathlib.Path(self.d.name)
        (self.root / "prep").mkdir()
        for name in ("shop", "zoo"):
            con = sqlite3.connect(self.root / "prep" / f"{name}.sqlite")
            con.executescript(SHOP)
            con.executemany("INSERT INTO customers VALUES (?, ?)", [(i, f"c{i}") for i in range(1, 6)])
            con.executemany("INSERT INTO orders VALUES (?, ?, ?)", [(i, i, 1.0) for i in range(1, 6)])
            con.commit()
            con.close()
        self.truth = {"dataset": "x", "sha256": "b" * 64, "cases": [
            {"case": "shop", "split": "dev", "edges": EDGES}, {"case": "zoo", "split": "heldout", "edges": EDGES}]}

    def tearDown(self):
        self.d.cleanup()

    def test_only_dev_cases_get_hard_negatives_named_for_their_case(self):
        t, decoys = build_hardneg(self.truth, self.root / "prep", self.root / "hn", "v1")
        self.assertEqual([c["case"] for c in t["cases"]], ["shop__hardneg"])
        self.assertEqual(sorted(p.name for p in (self.root / "hn").iterdir()), ["shop__hardneg.sqlite"])
        self.assertEqual(t["dataset"], "x_hardneg")
        self.assertTrue(decoys["shop__hardneg"])

    def test_the_hash_covers_the_base_the_version_the_seed_and_the_decoy_count(self):
        import ontology_hardneg as hn
        base = hardneg_sha("b" * 64, "v1")
        self.assertNotEqual(base, hardneg_sha("c" * 64, "v1"))
        self.assertNotEqual(base, hardneg_sha("b" * 64, "v2"))
        for attr in ("HARDNEG_VERSION", "DECOYS_PER_KIND"):
            old = getattr(hn, attr)
            try:
                setattr(hn, attr, old + 1)
                self.assertNotEqual(hardneg_sha("b" * 64, "v1"), base, attr)
            finally:
                setattr(hn, attr, old)
        t, _ = build_hardneg(self.truth, self.root / "prep", self.root / "hn", "v1")
        self.assertEqual(t["sha256"], base)


if __name__ == "__main__":
    unittest.main()
