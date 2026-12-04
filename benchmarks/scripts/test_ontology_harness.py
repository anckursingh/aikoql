#!/usr/bin/env python3
"""Tests for ontology_harness.py. The parsing tests run anywhere; the real-binary tests need AIKOQL_BIN.

    python3 benchmarks/scripts/test_ontology_harness.py
    AIKOQL_BIN=target/debug/aikoql python3 benchmarks/scripts/test_ontology_harness.py
"""
import json, os, pathlib, sqlite3, subprocess, sys, tempfile, unittest, urllib.error

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import ontology_harness as H
from ontology_score import score

BIN = os.environ.get("AIKOQL_BIN")


class Parse(unittest.TestCase):
    def test_a_link_becomes_an_edge_without_the_source_prefix(self):
        e = H.to_edge({"from": "db.orders.customer_id", "to": "db.customers.id", "confidence": 0.7},
                      "db", {"orders", "customers"}, qualified=False)
        self.assertEqual(e, {"child": "orders", "child_cols": ["customer_id"], "parent": "customers",
                             "parent_cols": ["id"], "score": 0.7})

    def test_a_qualified_edge_keeps_the_source_and_a_nested_field_stays_whole(self):
        e = H.to_edge({"from": "events.activity.customer.id", "to": "crm.accounts.account_id", "confidence": 0.7},
                      "events", {"events.activity", "crm.accounts"}, qualified=True)
        self.assertEqual((e["child"], e["child_cols"], e["parent"], e["parent_cols"]),
                         ("events.activity", ["customer.id"], "crm.accounts", ["account_id"]))

    def test_a_dotted_table_name_is_matched_whole(self):
        e = H.to_edge({"from": "db.x.y.col", "to": "db.x.k", "confidence": 0.5}, "db", {"x", "x.y"}, qualified=False)
        self.assertEqual((e["child"], e["child_cols"], e["parent"]), ("x.y", ["col"], "x"))

    def test_a_link_naming_an_unknown_container_is_an_error_not_a_guess(self):
        with self.assertRaises(H.HarnessError):
            H.to_edge({"from": "db.ghost.c", "to": "db.t.id", "confidence": 0.7}, "db", {"t"}, qualified=False)

    def test_the_config_names_each_source_by_env_and_never_holds_a_path(self):
        text = H.config_toml([("shop_1", "sqlite", "OB_0"), ("crm", "postgres", "OB_1")])
        self.assertIn('name = "shop_1"', text)
        self.assertIn('url_env = "OB_1"', text)
        self.assertNotIn("/", text)

    def test_the_config_lifts_the_rest_rate_limit_for_the_one_client(self):
        self.assertIn("[rate_limit]\nmax_calls_per_minute = 1000000", H.config_toml([("a", "sqlite", "OB_0")]))

    def test_throttling_stops_the_run_and_never_becomes_misses(self):
        class Fake:
            def __init__(self, code):
                self.code = code

            def call(self, path, body):
                raise urllib.error.HTTPError("u", self.code, "x", {}, None)
        with self.assertRaises(H.HarnessError) as cm:
            H.predict_case(Fake(429), "db", {"t"})
        self.assertIn("rate", str(cm.exception))
        self.assertEqual(H.predict_case(Fake(500), "db", {"t"}), {"case": "db", "edges": [], "error": "HTTP 500"})

    def test_a_source_name_that_is_not_plain_is_refused(self):
        for bad in ('a"b', "a\nb", "", "x" * 65):
            with self.assertRaises(H.HarnessError):
                H.config_toml([(bad, "sqlite", "OB_0")])


def make(path, ddl):
    con = sqlite3.connect(path)
    con.executescript(ddl)
    con.close()


SHOP = """CREATE TABLE customers (id INTEGER PRIMARY KEY, email TEXT);
CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_id INTEGER, total REAL);
INSERT INTO customers VALUES (1, 'a@x'); INSERT INTO orders VALUES (1, 1, 2.5);"""


@unittest.skipUnless(BIN, "set AIKOQL_BIN to run the real binary")
class RealBinary(unittest.TestCase):
    def setUp(self):
        self.d = tempfile.TemporaryDirectory()
        self.root = pathlib.Path(self.d.name)
        (self.root / "dbs").mkdir()

    def tearDown(self):
        self.d.cleanup()

    def truth(self, cases):
        return {"dataset": "t", "sha256": "s", "cases": [{"case": c, "split": "dev", "edges": e} for c, e in cases]}

    def test_the_name_rule_finds_the_link_and_it_scores(self):
        make(self.root / "dbs" / "shop.sqlite", SHOP)
        edge = {"child": "orders", "child_cols": ["customer_id"], "parent": "customers", "parent_cols": ["id"]}
        truth = self.truth([("shop", [edge])])
        preds = H.run_sqlite(BIN, self.root / "dbs", truth, self.root / "work")
        self.assertEqual(preds["cases"][0]["edges"][0]["score"], 0.7)
        self.assertEqual(score(truth, preds)["micro"]["tp"], 1)
        self.assertIn("binary", preds["config"])

    def test_a_database_that_still_declares_keys_is_refused(self):
        make(self.root / "dbs" / "shop.sqlite", SHOP.replace("customer_id INTEGER", "customer_id INTEGER REFERENCES customers(id)"))
        with self.assertRaises(H.HarnessError) as cm:
            H.run_sqlite(BIN, self.root / "dbs", self.truth([("shop", [])]), self.root / "work")
        self.assertIn("declares", str(cm.exception))

    def test_cases_are_scored_apart_and_no_server_is_left_running(self):
        make(self.root / "dbs" / "a.sqlite", SHOP)
        make(self.root / "dbs" / "b.sqlite", "CREATE TABLE things (id INTEGER PRIMARY KEY, customers_id INTEGER);")
        preds = H.run_sqlite(BIN, self.root / "dbs", self.truth([("a", []), ("b", [])]), self.root / "work")
        b = next(c for c in preds["cases"] if c["case"] == "b")
        self.assertFalse(any(e["parent"] == "customers" for e in b["edges"]), b)
        self.assertNotIn(str(self.root), subprocess.run(["ps", "-ax", "-o", "command"], capture_output=True, text=True).stdout)

    def test_the_server_log_and_predictions_hold_no_row_value(self):
        make(self.root / "dbs" / "shop.sqlite", SHOP.replace("'a@x'", "'CANARYROW'"))
        preds = H.run_sqlite(BIN, self.root / "dbs", self.truth([("shop", [])]), self.root / "work")
        self.assertNotIn("CANARYROW", json.dumps(preds))
        self.assertNotIn(b"CANARYROW", (self.root / "work" / "server.log").read_bytes())

    def test_sources_together_link_across_sources_and_publish_what_was_suggested(self):
        make(self.root / "dbs" / "crm.sqlite", "CREATE TABLE customers (id INTEGER PRIMARY KEY, email TEXT);"
                                                "INSERT INTO customers VALUES (1, 'CANARYROW');")
        make(self.root / "dbs" / "shop.sqlite", "CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_id INTEGER);"
                                                "INSERT INTO orders VALUES (1, 1);")
        edge = {"child": "shop.orders", "child_cols": ["customer_id"], "parent": "crm.customers", "parent_cols": ["id"]}
        truth = {"dataset": "x", "sha256": "s", "cases": [{"case": "both", "split": "dev", "edges": [edge]}]}
        sources = [{"name": n, "kind": "sqlite", "url": str(self.root / "dbs" / f"{n}.sqlite")} for n in ("crm", "shop")]
        preds, published = H.run_sources(BIN, sources, {"crm.customers", "shop.orders"}, truth, self.root / "work",
                                         publish=True)
        self.assertEqual(score(truth, preds)["micro"]["tp"], 1)
        self.assertTrue(published["mappings"] and any(m.get("links") for m in published["mappings"]), published)
        self.assertNotIn("CANARYROW", json.dumps(published))
        self.assertNotIn(str(self.root), (self.root / "work" / "aikoql.toml").read_text())

    def tenant_run(self, other_url):
        make(self.root / "dbs" / "shop.sqlite", SHOP)
        make(self.root / "dbs" / "zz.sqlite", "CREATE TABLE zz_beta_only (id INTEGER PRIMARY KEY, customer_id INTEGER);")
        truth = {"dataset": "x", "sha256": "s", "cases": [{"case": "t", "split": "dev", "edges": []}]}
        sources = [{"name": "shop", "kind": "sqlite", "url": str(self.root / "dbs" / "shop.sqlite")},
                   {"name": "other", "kind": "sqlite", "url": other_url, "tenant": "beta"}]
        return H.run_sources(BIN, sources, {"shop.customers", "shop.orders"}, truth, self.root / "work")

    def test_another_tenants_source_loads_for_it_and_looks_missing_to_the_run(self):
        preds = self.tenant_run(str(self.root / "dbs" / "zz.sqlite"))
        iso = json.loads((self.root / "work" / "isolation.json").read_text())
        self.assertEqual(iso, {"other": {"tenant": "beta", "its_own_tenant_sees": 1,
                                         "this_run_sees": "the same as a missing source"}})
        self.assertNotIn("zz_beta_only", json.dumps(preds))

    def test_another_tenants_source_that_does_not_load_stops_the_run(self):
        with self.assertRaises(H.HarnessError) as cm:
            self.tenant_run(str(self.root / "dbs" / "gone.sqlite"))
        self.assertIn("isolation", str(cm.exception))

    def test_a_source_database_is_written_to_the_config(self):
        text = H.config_toml([("olap", "clickhouse", "OB_0", "device_intel")])
        self.assertIn('database = "device_intel"', text)


if __name__ == "__main__":
    unittest.main()
