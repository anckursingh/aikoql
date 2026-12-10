#!/usr/bin/env python3
"""Tests for ontology_dataset.py: a fixed held-out split, a dataset hash that covers how the copy was made, stripped
copies plus their truth, and a tuning entry point that never sees a held-out case.

    python3 benchmarks/scripts/test_ontology_dataset.py
"""
import os, pathlib, sqlite3, subprocess, sys, tempfile, unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import ontology_dataset as od
from ontology_score import ScoreError

ARCHIVE = "c" * 64


def make(path, ddl):
    path.parent.mkdir(parents=True, exist_ok=True)
    con = sqlite3.connect(path)
    con.executescript(ddl)
    con.close()


class Split(unittest.TestCase):
    def test_the_split_is_pinned_for_known_ids(self):
        got = {i: od.split_of(i) for i in ("concert_singer", "pets_1", "car_1", "flight_2", "employee_hire_evaluation",
                                            "cre_Doc_Template_Mgt", "course_teach", "museum_visit", "wta_1", "battle_death")}
        self.assertEqual(got, PINNED)

    def test_the_split_does_not_depend_on_the_hash_seed(self):
        code = "import sys; sys.path.insert(0, sys.argv[1]); import ontology_dataset as o; print([o.split_of(f'db{i}') for i in range(50)])"
        here = os.path.dirname(os.path.abspath(__file__))
        outs = {subprocess.run([sys.executable, "-c", code, here], env={**os.environ, "PYTHONHASHSEED": s},
                               capture_output=True, text=True, check=True).stdout for s in ("1", "2", "12345")}
        self.assertEqual(len(outs), 1)

    def test_a_family_of_near_duplicate_databases_never_crosses_the_split(self):
        # flight_1, flight_2 and flight_4 are one schema family: tuning on one would leak into another
        for fam in ("flight", "network", "college", "soccer", "car", "pets", "wta"):
            members = {od.split_of(f"{fam}_{n}") for n in range(1, 8)}
            self.assertEqual(len(members), 1, fam)
        self.assertEqual(od.split_of("flight"), od.split_of("flight_3"))

    def test_about_a_fifth_is_held_out(self):
        held = sum(od.split_of(f"db_{i}") == "heldout" for i in range(2000))
        self.assertTrue(300 < held < 500, held)


class Hash(unittest.TestCase):
    def test_the_dataset_hash_covers_archive_stripper_and_split(self):
        base = od.dataset_sha(ARCHIVE)
        self.assertRegex(base, r"^[0-9a-f]{64}$")
        self.assertNotEqual(base, od.dataset_sha("d" * 64))
        for attr in ("STRIPPER_VERSION", "SPLIT_VERSION"):
            old = getattr(od, attr)
            try:
                setattr(od, attr, old + 1)
                self.assertNotEqual(od.dataset_sha(ARCHIVE), base, attr)
            finally:
                setattr(od, attr, old)


class Prepare(unittest.TestCase):
    def setUp(self):
        self.d = tempfile.TemporaryDirectory()
        self.root = pathlib.Path(self.d.name)
        self.src = self.root / "spider" / "database"
        make(self.src / "shop" / "shop.sqlite", """
            CREATE TABLE c (id INTEGER PRIMARY KEY);
            CREATE TABLE o (id INTEGER PRIMARY KEY, cid INTEGER REFERENCES c(id), g INTEGER REFERENCES ghost(id));""")
        make(self.src / "zoo" / "zoo.sqlite", "CREATE TABLE a (id INTEGER PRIMARY KEY);")
        (self.src / "zoo" / "schema.sql").write_text("-- not a database")

    def tearDown(self):
        self.d.cleanup()

    def test_each_database_gets_a_stripped_copy_its_truth_and_its_dropped_keys(self):
        out = self.root / "prepared"
        truth, dropped = od.prepare("spider", ARCHIVE, self.src, out)
        self.assertEqual(truth["sha256"], od.dataset_sha(ARCHIVE))
        self.assertEqual([c["case"] for c in truth["cases"]], ["shop", "zoo"])
        self.assertEqual(truth["cases"][0]["edges"], [{"child": "o", "child_cols": ["cid"], "parent": "c", "parent_cols": ["id"]}])
        self.assertEqual(truth["cases"][0]["split"], od.split_of("shop"))
        self.assertEqual([(d["case"], d["reason"]) for d in dropped], [("shop", "missing_parent_table")])
        self.assertEqual(sorted(p.name for p in out.iterdir()), ["shop.sqlite", "zoo.sqlite"])
        con = sqlite3.connect(out / "shop.sqlite")
        self.assertEqual(con.execute("PRAGMA foreign_key_list(o)").fetchall(), [])
        con.close()

    def test_a_database_id_that_is_not_a_plain_name_is_refused(self):
        make(self.src / "a b" / "a b.sqlite", "CREATE TABLE t (x);")
        with self.assertRaises(ValueError):
            od.prepare("spider", ARCHIVE, self.src, self.root / "prepared")

    def test_preparing_twice_is_refused_rather_than_mixed(self):
        out = self.root / "prepared"
        od.prepare("spider", ARCHIVE, self.src, out)
        with self.assertRaises(FileExistsError):
            od.prepare("spider", ARCHIVE, self.src, out)


class PrepareKeys(unittest.TestCase):
    setUp, tearDown = Prepare.setUp, Prepare.tearDown

    def test_the_key_variant_has_its_own_hash_truth_and_keyless_copies(self):
        make(self.src / "amb" / "amb.sqlite", "CREATE TABLE t (a TEXT UNIQUE, b TEXT UNIQUE); CREATE TABLE u (x);")
        out = self.root / "keys"
        truth, dropped = od.prepare("spider", ARCHIVE, self.src, out, keys=True)
        self.assertEqual((truth["dataset"], truth["sha256"]), ("spider_keys", od.keys_sha(ARCHIVE)))
        self.assertNotEqual(od.keys_sha(ARCHIVE), od.dataset_sha(ARCHIVE))
        self.assertEqual({c["case"]: c["keys"] for c in truth["cases"]},
                         {"amb": {"u": []}, "shop": {"c": ["id"], "o": ["id"]}, "zoo": {"a": ["id"]}})
        self.assertEqual({c["case"]: c["split"] for c in truth["cases"]}, {c: od.split_of(c) for c in ("amb", "shop", "zoo")})
        self.assertEqual(dropped, [{"case": "amb", "table": "t", "reason": "ambiguous_key"}])
        self.assertEqual({c["case"]: c["ambiguous"] for c in truth["cases"]}, {"amb": ["t"], "shop": [], "zoo": []})
        con = sqlite3.connect(out / "shop.sqlite")
        self.assertEqual([r[5] for r in con.execute("PRAGMA table_info(o)")], [0, 0, 0])
        self.assertEqual(con.execute("PRAGMA foreign_key_list(o)").fetchall(), [])
        con.close()

    def test_the_key_hash_covers_the_key_stripper_version(self):
        old = od.KEY_STRIPPER_VERSION
        try:
            od.KEY_STRIPPER_VERSION = old + 1
            moved = od.keys_sha(ARCHIVE)
        finally:
            od.KEY_STRIPPER_VERSION = old
        self.assertNotEqual(moved, od.keys_sha(ARCHIVE))


class TuningGuard(unittest.TestCase):
    def doc(self, split):
        e = {"child": "o", "child_cols": ["cid"], "parent": "c", "parent_cols": ["id"]}
        t = {"dataset": "x", "sha256": "s", "cases": [{"case": "a", "split": "dev", "edges": [e]},
                                                       {"case": "b", "split": split, "edges": [e]}]}
        p = {"dataset_sha256": "s", "cases": [{"case": "a", "edges": [dict(e, score=0.8)]},
                                              {"case": "b", "edges": [dict(e, score=0.3)]}]}
        return t, p

    def test_tuning_entrypoint_refuses_heldout(self):
        t, p = self.doc("heldout")
        with self.assertRaises(ScoreError) as cm:
            od.sweep(t, p, [0.5])
        self.assertIn("heldout", str(cm.exception))

    def test_the_sweep_scores_each_threshold_on_the_rest(self):
        t, p = self.doc("hardneg")
        rows = od.sweep(t, p, [0.2, 0.5])
        self.assertEqual([(r["threshold"], r["micro"]["tp"]) for r in rows], [(0.2, 2), (0.5, 1)])


# frozen: a change here moves cases between dev and heldout, so it must come with a SPLIT_VERSION bump
PINNED = {"concert_singer": "dev", "pets_1": "dev", "car_1": "dev", "flight_2": "heldout", "employee_hire_evaluation": "dev",
          "cre_Doc_Template_Mgt": "dev", "course_teach": "heldout", "museum_visit": "dev", "wta_1": "heldout",
          "battle_death": "dev"}

if __name__ == "__main__":
    unittest.main()
