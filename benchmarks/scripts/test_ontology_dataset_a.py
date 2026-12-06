#!/usr/bin/env python3
"""Tests for ontology_dataset_a.py: a seeded CRM and commerce fixture across Postgres, SQLite and MongoDB.

    python3 benchmarks/scripts/test_ontology_dataset_a.py
"""
import json, os, pathlib, sqlite3, sys, tempfile, unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import ontology_dataset_a as A
from ontology_score import score


def edge_set(truth):
    return {(e["child"], tuple(e["child_cols"]), e["parent"], tuple(e["parent_cols"])) for c in truth["cases"] for e in c["edges"]}


def table(ds, qualified):
    src, name = qualified.split(".", 1)
    return ds["sources"][src]["tables"][name]


def column(ds, qualified, col):
    t = table(ds, qualified)
    if ds["sources"][qualified.split(".")[0]]["kind"] == "mongodb":
        out = []
        for doc in t["rows"]:
            v = doc
            for part in col.split("."):
                v = v.get(part) if isinstance(v, dict) else None
            out.append(v)
        return out
    i = [c[0] for c in t["columns"]].index(col)
    return [r[i] for r in t["rows"]]


class Generator(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.ds = A.generate(seed=7, accounts=120)

    def test_the_same_seed_gives_byte_identical_output_and_another_seed_differs(self):
        a, b, c = A.generate(7, 120), A.generate(7, 120), A.generate(8, 120)
        self.assertEqual(json.dumps(a, sort_keys=True), json.dumps(b, sort_keys=True))
        self.assertEqual(A.postgres_sql(a["sources"]["crm"]), A.postgres_sql(b["sources"]["crm"]))
        self.assertEqual(A.mongo_json(a["sources"]["events"]), A.mongo_json(b["sources"]["events"]))
        self.assertNotEqual(json.dumps(a, sort_keys=True), json.dumps(c, sort_keys=True))

    def test_the_truth_hash_is_the_hash_of_the_data(self):
        self.assertEqual(self.ds["truth"]["sha256"], A.generate(7, 120)["truth"]["sha256"])
        self.assertNotEqual(self.ds["truth"]["sha256"], A.generate(8, 120)["truth"]["sha256"])

    def test_a_second_seed_can_be_generated_as_held_out(self):
        self.assertEqual(self.ds["truth"]["cases"][0]["split"], "dev")
        self.assertEqual(A.generate(8, 40, split="heldout")["truth"]["cases"][0]["split"], "heldout")

    def test_the_held_out_split_shares_no_alias_name_with_dev(self):
        controls = {"account_id", "order_id", "line_no"}  # names that match their target, kept as a control
        names = lambda ds: {c for e in ds["truth"]["cases"][0]["edges"] for c in e["child_cols"]} - controls
        dev = names(self.ds)
        held = [names(A.generate(seed, 40, split="heldout")) for seed in range(8, 16)]
        for h in held:
            self.assertEqual(len(h), len(dev))
            self.assertFalse(h & dev, h & dev)
        self.assertGreater(len({frozenset(h) for h in held}), 1, "held-out names never vary by seed")

    def test_three_copies_of_the_same_people_are_the_true_merges_and_the_legacy_table_is_not(self):
        self.assertEqual(self.ds["truth"]["cases"][0]["merges"], [["crm.accounts", "events.profiles"],
                         ["crm.accounts", "shop.customers"], ["events.profiles", "shop.customers"]])
        cust = table(self.ds, "shop.customers")
        emails = {e.lower() for e in column(self.ds, "crm.accounts", "email")}
        mine = [c[0] for c in cust["columns"]]
        got = [r[mine.index("email")] for r in cust["rows"]]
        self.assertTrue(got and all(e.lower() in emails for e in got))
        ids = set(column(self.ds, "crm.accounts", "account_id"))
        self.assertFalse(ids & {r[0] for r in cust["rows"]}, "customer numbers must not overlap account ids")

    def test_both_splits_give_the_merge_the_same_shape_and_share_only_the_one_exact_name(self):
        acc = lambda ds: {c[0] for c in table(ds, "crm.accounts")["columns"]}
        cust = lambda ds: {c[0] for c in table(ds, "shop.customers")["columns"]}
        prof = lambda ds: set().union(*(d.keys() for d in table(ds, "events.profiles")["rows"])) - {"_id"}
        dev = self.ds
        for ds in [dev] + [A.generate(seed, 40, split="heldout") for seed in range(8, 12)]:
            self.assertEqual(cust(ds) & acc(ds), {"email"})
            self.assertFalse(prof(ds) & (acc(ds) | cust(ds)))
            if ds is not dev:
                self.assertEqual(cust(ds) & cust(dev), {"email"})
                self.assertFalse(prof(ds) & prof(dev))

    def test_the_same_seed_in_another_split_draws_other_rows(self):
        held = A.generate(7, 120, split="heldout")
        self.assertNotEqual(table(held, "crm.accounts")["rows"], table(self.ds, "crm.accounts")["rows"])

    def test_a_merge_column_name_is_used_by_no_other_table(self):
        roles = ("cust_no", "cust_name", "cust_phone", "prof_mail", "prof_name")
        for ds in (self.ds, A.generate(8, 40, split="heldout")):
            mine = {"shop.customers", "events.profiles"}
            others = set()
            for src, s in ds["sources"].items():
                for t, tb in s["tables"].items():
                    if f"{src}.{t}" not in mine:
                        others |= {c[0] for c in tb.get("columns", [])} | set().union(*(d.keys() for d in tb["rows"]
                                                                                        if isinstance(d, dict)))
            names = {c[0] for c in table(ds, "shop.customers")["columns"]} - {"email"}
            names |= set().union(*(d.keys() for d in table(ds, "events.profiles")["rows"])) - {"_id"}
            self.assertFalse(names & others, names & others)

    def test_the_hash_covers_the_generator_version(self):
        old = A.GENERATOR_VERSION
        try:
            A.GENERATOR_VERSION = old + 1
            moved = A.generate(7, 120)["truth"]["sha256"]
        finally:
            A.GENERATOR_VERSION = old
        self.assertNotEqual(moved, self.ds["truth"]["sha256"])

    def test_three_sources_of_three_kinds(self):
        self.assertEqual({k: v["kind"] for k, v in self.ds["sources"].items()},
                         {"crm": "postgres", "shop": "sqlite", "events": "mongodb"})

    def test_every_name_variant_points_at_the_account_key(self):
        acc = ("crm.accounts", ("account_id",))
        got = {(c, cols[0]) for c, cols, p, pc in edge_set(self.ds["truth"]) if (p, pc) == acc}
        for want in [("shop.orders", "buyer_id"), ("crm.subscriptions", "client_key"), ("shop.invoices", "payer_no"),
                     ("crm.tickets", "account_holder"), ("events.activity", "customer.id"), ("crm.contacts", "account_id")]:
            self.assertIn(want, got)

    def test_a_composite_key_and_a_many_to_many_bridge(self):
        e = edge_set(self.ds["truth"])
        self.assertIn(("shop.shipments", ("order_no", "line_no"), "shop.order_lines", ("order_no", "line_no")), e)
        self.assertIn(("shop.order_products", ("order_id",), "shop.orders", ("id",)), e)
        self.assertIn(("shop.order_products", ("product_sku",), "shop.products", ("sku",)), e)

    def test_every_truth_edge_joins_on_the_data_and_every_column_exists(self):
        for c, cols, p, pcols in edge_set(self.ds["truth"]):
            parent = set(zip(*(map(str, column(self.ds, p, x)) for x in pcols)))
            child = list(zip(*(column(self.ds, c, x) for x in cols)))
            present = [tuple(map(str, v)) for v in child if None not in v]
            self.assertTrue(present, (c, cols))
            self.assertTrue(set(present) <= parent, (c, cols, p))

    def test_some_keys_are_missing_and_some_are_stored_as_text(self):
        self.assertIn(None, column(self.ds, "shop.orders", "buyer_id"))
        self.assertIn(None, column(self.ds, "events.activity", "customer.id"))
        self.assertTrue(all(isinstance(v, str) for v in column(self.ds, "shop.invoices", "payer_no") if v is not None))

    def test_formats_are_inconsistent(self):
        emails = column(self.ds, "crm.accounts", "email")
        self.assertTrue(any(e != e.lower() for e in emails if e))
        dates = column(self.ds, "crm.accounts", "created_at")
        self.assertTrue(len({("-" in d, "/" in d) for d in dates}) > 1)

    def test_a_legacy_table_overlaps_the_account_ids_and_links_to_nothing(self):
        legacy = set(column(self.ds, "shop.legacy_customers", "id"))
        self.assertTrue(legacy & set(column(self.ds, "crm.accounts", "account_id")))
        self.assertFalse([e for e in edge_set(self.ds["truth"]) if "shop.legacy_customers" in (e[0], e[2])])

    def test_the_canary_is_in_the_data_and_never_in_the_truth_or_an_identifier(self):
        canary = self.ds["canary"]
        self.assertIn(canary, A.postgres_sql(self.ds["sources"]["crm"]))
        self.assertIn(canary, A.mongo_json(self.ds["sources"]["events"]))
        self.assertNotIn(canary, json.dumps(self.ds["truth"]))
        for s in self.ds["sources"].values():
            for name, t in s["tables"].items():
                self.assertNotIn(canary, name)
                self.assertNotIn(canary, json.dumps(t.get("columns", [])))

    def test_every_column_and_document_path_has_one_semantic_type_from_the_vocabulary(self):
        from ontology_semtypes import VOCABULARY

        def paths(doc, prefix=""):
            for k, v in doc.items():
                yield prefix + k
                if isinstance(v, dict):
                    yield from paths(v, prefix + k + ".")

        for seed, split in ((7, "dev"), (8, "heldout")):
            g = A.generate(seed, accounts=40, split=split)
            sem = g["truth"]["cases"][0]["semtypes"]
            want = set()
            for src, s in g["sources"].items():
                for t, tab in s["tables"].items():
                    if "columns" in tab:
                        want |= {f"{src}.{t}.{c}" for c, _ in tab["columns"]}
                    else:
                        want |= {f"{src}.{t}.{p}" for doc in tab["rows"] for p in paths(doc)}
            self.assertEqual(set(sem), want, split)
            self.assertLessEqual(set(sem.values()), set(VOCABULARY))
            n = A._names(seed, split)
            for col, label in (("crm.accounts.email", "email"), ("crm.accounts.phone", "phone"),
                               ("crm.accounts.created_at", "date"), ("crm.subscriptions.plan", "enumeration"),
                               ("crm.subscriptions.amount", "none"), ("shop.shipments.carrier", "enumeration"),
                               (f"shop.customers.{n['cust_phone']}", "phone"), (f"events.profiles.{n['prof_mail']}", "email"),
                               ("events.activity." + ".".join(n["customer"]), "identifier"),
                               ("events.activity." + n["customer"][0], "none"), (f"shop.invoices.{n['payer']}", "identifier")):
                self.assertEqual(sem[col], label, (split, col))

    def test_the_truth_scores_perfectly_against_itself(self):
        t = self.ds["truth"]
        p = {"dataset_sha256": t["sha256"], "cases": [{"case": c["case"], "edges": c["edges"]} for c in t["cases"]]}
        m = score(t, p)["micro"]
        self.assertEqual((m["fp"], m["fn"], m["precision"], m["recall"]), (0, 0, 1.0, 1.0))


class Render(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.ds = A.generate(seed=3, accounts=40)

    def test_the_postgres_script_round_trips_every_row_through_a_sql_engine(self):
        # the script sticks to INTEGER, TEXT and NUMERIC so SQLite can check the quoting of every value
        src = self.ds["sources"]["crm"]
        con = sqlite3.connect(":memory:")
        con.executescript(A.postgres_sql(src))
        for name, t in src["tables"].items():
            got = con.execute(f'SELECT * FROM "{name}"').fetchall()
            self.assertEqual(got, [tuple(r) for r in t["rows"]], name)
        con.close()

    def test_the_sqlite_file_holds_every_row(self):
        src = self.ds["sources"]["shop"]
        with tempfile.TemporaryDirectory() as d:
            path = pathlib.Path(d) / "shop.sqlite"
            A.write_sqlite(src, path)
            con = sqlite3.connect(path)
            for name, t in src["tables"].items():
                self.assertEqual(con.execute(f'SELECT * FROM "{name}"').fetchall(), [tuple(r) for r in t["rows"]], name)
            con.close()
            with self.assertRaises(FileExistsError):
                A.write_sqlite(src, path)

    def test_the_mongo_export_is_one_json_document_per_line(self):
        text = A.mongo_json(self.ds["sources"]["events"])
        docs = [json.loads(line) for line in text.splitlines()]
        self.assertEqual(len(docs), sum(len(t["rows"]) for t in self.ds["sources"]["events"]["tables"].values()))
        self.assertTrue(all("_collection" in d for d in docs))


class Laws(unittest.TestCase):
    def test_every_seed_and_size_keeps_the_invariants(self):
        iters = max(1, int(os.environ.get("AIKOQL_FUZZ_ITERS", "500")) // 25)
        for seed in range(iters):
            n = 2 + seed % 37
            ds = A.generate(seed, n, split="heldout" if seed % 2 else "dev")
            try:
                for src in ds["sources"].values():
                    for name, t in src["tables"].items():
                        keys = [tuple(d.get(k) for k in t["pk"]) for d in t["rows"]] if src["kind"] == "mongodb" else \
                            [tuple(r[[c[0] for c in t["columns"]].index(k)] for k in t["pk"]) for r in t["rows"]]
                        self.assertEqual(len(keys), len(set(keys)), name)
                        self.assertNotIn(ds["canary"], name + json.dumps(t.get("columns", [])))
                for c, cols, p, pcols in edge_set(ds["truth"]):
                    parent = set(zip(*(map(str, column(ds, p, x)) for x in pcols)))
                    child = [tuple(map(str, v)) for v in zip(*(column(ds, c, x) for x in cols)) if None not in v]
                    self.assertTrue(set(child) <= parent, (c, cols))
                con = sqlite3.connect(":memory:")
                con.executescript(A.postgres_sql(ds["sources"]["crm"]))
                con.close()
                self.assertNotIn(ds["canary"], json.dumps(ds["truth"]))
            except AssertionError as e:
                raise AssertionError(f"seed {seed} accounts {n}: {e}") from None


if __name__ == "__main__":
    unittest.main()
