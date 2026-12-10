#!/usr/bin/env python3
"""Tests for ontology_harness.py. The parsing tests run anywhere; the real-binary tests need AIKOQL_BIN.

    python3 benchmarks/scripts/test_ontology_harness.py
    AIKOQL_BIN=target/debug/aikoql python3 benchmarks/scripts/test_ontology_harness.py
"""
import json, os, pathlib, socket, sqlite3, subprocess, sys, tempfile, threading, unittest, urllib.error, urllib.parse
from unittest import mock

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import ontology_harness as H
from ontology_score import score, score_keys

BIN = os.environ.get("AIKOQL_BIN")
PG = os.environ.get("AIKOQL_BENCH_PG_URL")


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

    def test_a_merge_suggestion_becomes_a_pair_of_known_containers(self):
        got = H.to_merges([{"a": "crm.accounts", "b": "shop.customers", "confidence": 0.9}],
                          {"crm.accounts", "shop.customers"})
        self.assertEqual(got, [["crm.accounts", "shop.customers"]])
        with self.assertRaises(H.HarnessError):
            H.to_merges([{"a": "crm.accounts", "b": "shop.nope"}], {"crm.accounts"})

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

    def test_a_cut_short_discovery_stops_the_run_and_never_becomes_misses(self):
        class Fake:
            def call(self, path, body):
                if path.endswith("/discover"):
                    return {"containers": 3, "references": 0, "truncated": True}
                return {"links": []}
        for mode in ("schema", "profile"):
            with self.assertRaises(H.HarnessError) as cm:
                H.predict_case(Fake(), "db", {"t"}, mode=mode)
            self.assertIn("truncated", str(cm.exception))

    def test_a_composite_join_becomes_one_edge_with_its_cardinality(self):
        link = {"from": "db.ship.order_id", "to": "db.lines.order_id", "confidence": 0.9,
                "join": {"from": ["db.ship.order_id", "db.ship.line_no"], "to": ["db.lines.order_id", "db.lines.line_no"],
                         "cardinality": "many_to_one", "direction": "child_to_parent"}}
        e = H.to_edge(link, "db", {"ship", "lines"}, qualified=False)
        self.assertEqual((e["child_cols"], e["parent_cols"], e["cardinality"]),
                         (["order_id", "line_no"], ["order_id", "line_no"], "many_to_one"))

    def test_a_join_whose_ends_leave_their_container_is_an_error(self):
        link = {"from": "db.ship.order_id", "to": "db.lines.order_id", "confidence": 0.9,
                "join": {"from": ["db.ship.order_id", "db.other.x"], "to": ["db.lines.order_id", "db.lines.y"]}}
        with self.assertRaises(H.HarnessError):
            H.to_edge(link, "db", {"ship", "lines", "other"}, qualified=False)

    def test_profile_mode_asks_for_a_profile_and_schema_mode_sends_the_baseline_request(self):
        class Fake:
            def __init__(self):
                self.calls = []

            def call(self, path, body):
                self.calls.append((path, body))
                if path.endswith("/discover"):
                    return {}
                return {"links": [], "junctions": ["db.post_tags"]}
        f = Fake()
        got = H.predict_case(f, "db", {"post_tags"}, mode="profile")
        self.assertEqual(f.calls[0], ("/api/v1/sources/discover", {"source": "db", "mode": "profile"}))
        self.assertEqual(got["junctions"], ["post_tags"])
        f = Fake()
        got = H.predict_case(f, "db", {"post_tags"})
        self.assertEqual(f.calls[0], ("/api/v1/sources/discover", {"source": "db"}))
        self.assertNotIn("junctions", got)

    def test_a_composite_link_shown_apart_is_still_predicted(self):
        comp = {"from": "db.ship.order_id", "to": "db.lines.order_id", "confidence": 0.9,
                "join": {"from": ["db.ship.order_id", "db.ship.line_no"], "to": ["db.lines.order_id", "db.lines.line_no"],
                         "cardinality": "many_to_one"}}

        class Fake:
            def call(self, path, body):
                return {} if path.endswith("/discover") else {"links": [], "composite_links": [comp]}
        got = H.predict_case(Fake(), "db", {"ship", "lines"}, mode="profile")
        self.assertEqual([e["child_cols"] for e in got["edges"]], [["order_id", "line_no"]])

    def test_a_profile_case_keeps_the_link_check_counts_and_nothing_else(self):
        check = {"verified": 1, "unverified": 1, "rejected": 1, "probes": 2, "probes_cut": 0, "kept_cut": 0}
        link = {"from": "db.a.b_id", "to": "db.b.id", "confidence": 0.7,
                "verification": {"status": "unverified", "reason": "budget", "checked": 3}}
        gone = {"from": "db.c.b_id", "to": "db.b.id", "verification": {"status": "rejected", "reason": "dangling"}}

        class Fake:
            def call(self, path, body):
                if path.endswith("/discover"):
                    return {"links": check}
                return {"links": [link], "rejected_links": [gone]}
        got = H.predict_case(Fake(), "db", {"a", "b", "c"}, mode="profile")
        self.assertEqual(got["link_check"], {**check, "reasons": {"budget": 1, "dangling": 1}})
        # schema mode sends and keeps what the baseline did
        self.assertNotIn("link_check", H.predict_case(Fake(), "db", {"a", "b", "c"}))

    def test_the_policy_label_names_the_mode(self):
        self.assertEqual(H.policy_label("schema"), "name rule (suggest_links)")
        self.assertIn("profile", H.policy_label("profile"))
        with self.assertRaises(H.HarnessError):
            H.policy_label("sample")

    def test_an_import_row_limit_is_written_only_where_set(self):
        text = H.config_toml([("big", "clickhouse", "OB_0", "db", None, 1000000), ("small", "sqlite", "OB_1")])
        self.assertEqual(text.count("import_max_rows"), 1)
        self.assertIn("import_max_rows = 1000000", text.split("[[sources]]")[1])
        with self.assertRaises(H.HarnessError):
            H.config_toml([("big", "clickhouse", "OB_0", None, None, "1; x")])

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

    def test_keys_are_read_from_the_identities_the_server_guesses(self):
        make(self.root / "dbs" / "shop.sqlite", """CREATE TABLE customers (customer_id INTEGER, name TEXT);
            CREATE TABLE orders (id INTEGER, customer_id INTEGER); CREATE TABLE notes (body TEXT);
            INSERT INTO customers VALUES (1, 'CANARYROW'); INSERT INTO orders VALUES (1, 1);""")
        truth = {"dataset": "k", "sha256": "s", "cases": [{"case": "shop", "split": "dev",
                 "keys": {"customers": ["customer_id"], "orders": ["id"], "notes": []}}]}
        preds = H.run_sqlite(BIN, self.root / "dbs", truth, self.root / "work", keys=True)
        self.assertEqual(preds["cases"], [{"case": "shop", "keys": {"customers": ["customer_id"], "orders": ["id"]}}])
        self.assertIn("suggest_identities", preds["config"]["policy"])
        self.assertEqual(score_keys(truth, preds)["micro"]["tp"], 2)
        self.assertNotIn("CANARYROW", json.dumps(preds))

    def test_a_key_the_source_still_declares_is_refused(self):
        make(self.root / "dbs" / "shop.sqlite", SHOP)
        truth = {"dataset": "k", "sha256": "s", "cases": [{"case": "shop", "split": "dev", "keys": {}}]}
        with self.assertRaises(H.HarnessError) as cm:
            H.run_sqlite(BIN, self.root / "dbs", truth, self.root / "work", keys=True)
        self.assertIn("declares", str(cm.exception))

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

    def test_a_server_that_dies_during_the_preview_is_named_down_not_a_raw_socket_error(self):
        make(self.root / "dbs" / "shop.sqlite", SHOP)
        real = H.Server.call

        def call(srv, path, body):
            if path.endswith("/ontology"):
                srv.proc.kill()
                srv.proc.wait()
            return real(srv, path, body)

        truth = {"dataset": "x", "sha256": "s", "cases": [{"case": "t", "split": "dev", "edges": []}]}
        sources = [{"name": "shop", "kind": "sqlite", "url": str(self.root / "dbs" / "shop.sqlite")}]
        with mock.patch.object(H.Server, "call", call), self.assertRaises(H.HarnessError) as cm:
            H.run_sources(BIN, sources, {"shop.customers", "shop.orders"}, truth, self.root / "work")
        self.assertIn("the server went down", str(cm.exception))

    def test_a_source_database_is_written_to_the_config(self):
        text = H.config_toml([("olap", "clickhouse", "OB_0", "device_intel")])
        self.assertIn('database = "device_intel"', text)


class Proxy:
    """A TCP forwarder that can be cut: every open connection is reset and new ones are refused, as when the
    database host goes away."""
    def __init__(self, host, port):
        self.up, self.conns, self.dead = (host, port), [], False
        self.ls = socket.socket()
        self.ls.bind(("127.0.0.1", 0))
        self.ls.listen()
        self.port = self.ls.getsockname()[1]
        threading.Thread(target=self._accept, daemon=True).start()

    def _accept(self):
        while True:
            try:
                c, _ = self.ls.accept()
            except OSError:
                return
            if self.dead:
                c.close()
                continue
            u = socket.create_connection(self.up)
            self.conns += [c, u]
            for a, b in ((c, u), (u, c)):
                threading.Thread(target=self._pipe, args=(a, b), daemon=True).start()

    @staticmethod
    def _pipe(a, b):
        try:
            while d := a.recv(65536):
                b.sendall(d)
        except OSError:
            pass
        for x in (a, b):
            x.close()

    def cut(self):
        self.dead = True
        self.ls.close()
        for x in self.conns:
            try:
                x.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
            x.close()


@unittest.skipUnless(BIN and PG, "set AIKOQL_BIN and AIKOQL_BENCH_PG_URL to cut Postgres mid-run")
class PostgresDrop(unittest.TestCase):
    def setUp(self):
        self.d = tempfile.TemporaryDirectory()
        self.root = pathlib.Path(self.d.name)
        make(self.root / "shop.sqlite", "CREATE TABLE orders (id INTEGER PRIMARY KEY, account_id INTEGER);")
        u = urllib.parse.urlsplit(PG)
        self.proxy = Proxy(u.hostname, u.port or 5432)
        self.addCleanup(self.proxy.cut)
        self.password = u.password
        self.via = lambda proxy: u._replace(netloc=f"{u.username}:{u.password}@127.0.0.1:{proxy.port}").geturl()
        self.url = self.via(self.proxy)

    def tearDown(self):
        self.d.cleanup()

    def run_cut_at(self, route, name="w"):
        real = H.Server.call

        def call(srv, path, body):
            if route and path.endswith(route):
                self.proxy.cut()
            return real(srv, path, body)

        truth = {"dataset": "x", "sha256": "s", "cases": [{"case": "k", "split": "dev", "edges": []}]}
        sources = [{"name": "crm", "kind": "postgres", "url": self.url},
                   {"name": "shop", "kind": "sqlite", "url": str(self.root / "shop.sqlite")}]
        containers = {"crm.accounts", "shop.orders"}
        with mock.patch.object(H.Server, "call", call):
            return H.run_sources(BIN, sources, containers, truth, self.root / name)

    def test_a_drop_before_discovery_stops_the_run_naming_the_source_and_the_server_stays_up(self):
        with self.assertRaises(H.HarnessError) as cm:
            self.run_cut_at("/discover")
        msg = str(cm.exception)
        self.assertIn("crm", msg)
        self.assertIn("the server stayed up", msg)
        self.assertNotIn(self.password, msg)
        self.assertNotIn(self.password.encode(), (self.root / "w" / "server.log").read_bytes())

    def test_a_server_that_dies_during_discovery_is_named_down_not_a_raw_socket_error(self):
        real = H.Server.call

        def call(srv, path, body):
            if path.endswith("/discover"):
                srv.proc.kill()
                srv.proc.wait()
            return real(srv, path, body)

        with mock.patch.object(H.Server, "call", call), self.assertRaises(H.HarnessError) as cm:
            self.run_cut_at(None)
        self.assertIn("crm", str(cm.exception))
        self.assertIn("the server went down", str(cm.exception))

    def test_a_drop_after_discovery_changes_no_prediction(self):
        edges = self.run_cut_at("/ontology")["cases"][0]["edges"]
        self.proxy = Proxy(*self.proxy.up)  # a fresh, uncut path for the undisturbed run
        self.addCleanup(self.proxy.cut)
        self.url = self.via(self.proxy)
        self.assertEqual(edges, self.run_cut_at(None, "w2")["cases"][0]["edges"])
        self.assertTrue(edges)


if __name__ == "__main__":
    unittest.main()
