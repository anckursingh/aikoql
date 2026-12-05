#!/usr/bin/env python3
"""Tests for ontology_dataset_c.py: the device-intelligence truth, held to the scripts it describes and to what
the repo already pins.

    python3 benchmarks/scripts/test_ontology_dataset_c.py
"""
import os, pathlib, shutil, sys, tempfile, unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import ontology_dataset_c as C
from ontology_score import score

ROOT = pathlib.Path(__file__).resolve().parents[2]


class Truth(unittest.TestCase):
    def test_the_five_edges_over_the_real_tables(self):
        t = C.truth()
        got = sorted((e["child"], e["child_cols"][0], e["parent"]) for e in t["cases"][0]["edges"])
        self.assertEqual(got, [
            ("device-intel.device_activity", "visitor_id", "device-intel.devices"),
            ("device-intel.risk_decisions", "account_id", "crm.accounts"),
            ("device-intel.risk_decisions", "visitor_id", "device-intel.devices"),
            ("device-intel.visits", "account_id", "crm.accounts"),
            ("device-intel.visits", "visitor_id", "device-intel.devices"),
        ])
        self.assertEqual(t["cases"][0]["split"], "heldout")

    def test_source_names_are_whatever_the_harness_configures(self):
        names = {e["child"].split(".")[0] for e in C.truth("olap", "pg")["cases"][0]["edges"]}
        self.assertEqual(names, {"olap"})
        self.assertTrue(all(e["parent"].split(".")[0] in ("olap", "pg") for e in C.truth("olap", "pg")["cases"][0]["edges"]))

    def test_the_fixture_only_table_gets_no_edge(self):
        self.assertNotIn("device_accounts", str(C.truth()))

    def test_every_truth_column_exists_in_the_scripts(self):
        cols = C.script_columns()
        self.assertIn("device_activity", cols)
        for e in C.truth("s", "s")["cases"][0]["edges"]:
            for side, names in (("child", e["child_cols"]), ("parent", e["parent_cols"])):
                table = e[side].split(".", 1)[1]
                for n in names:
                    self.assertIn(n, cols.get(table, []), (table, n))

    def test_the_column_parser_handles_nested_parentheses(self):
        cols = C.script_columns()
        self.assertEqual(cols["accounts"], ["id", "email", "status", "plan", "country", "created_at"])
        self.assertIn("browser", cols["devices"])
        self.assertEqual(cols["device_activity"], ["visitor_id", "first_visit", "last_visit", "visit_count",
                                                   "distinct_ips", "distinct_accounts"])

    def test_every_edge_cites_text_that_still_exists(self):
        self.assertEqual(len(C.CITATIONS), 5)
        for edge, cites in C.CITATIONS.items():
            self.assertTrue(cites, edge)
            for path, phrase in cites:
                self.assertIn(phrase, (ROOT / path).read_text(encoding="utf-8"), (edge, path))

    def test_the_hash_is_the_hash_of_both_scripts(self):
        base = C.truth()["sha256"]
        with tempfile.TemporaryDirectory() as d:
            for name in ("clickhouse.sql", "postgres.sql"):
                shutil.copy(C.SCRIPTS / name, pathlib.Path(d) / name)
            self.assertEqual(C.truth(scripts=pathlib.Path(d))["sha256"], base)
            with open(pathlib.Path(d) / "postgres.sql", "a") as f:
                f.write("-- edited\n")
            self.assertNotEqual(C.truth(scripts=pathlib.Path(d))["sha256"], base)

    def test_the_truth_scores_perfectly_against_itself(self):
        t = C.truth()
        p = {"dataset_sha256": t["sha256"], "cases": [{"case": c["case"], "edges": c["edges"]} for c in t["cases"]]}
        self.assertEqual(score(t, p)["micro"]["f1"], 1.0)


if __name__ == "__main__":
    unittest.main()
