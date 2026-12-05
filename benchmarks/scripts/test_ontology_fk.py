#!/usr/bin/env python3
"""Tests for ontology_fk.py: ground truth from declared foreign keys, and copies with every key removed.

    python3 benchmarks/scripts/test_ontology_fk.py
"""
import os, random, sqlite3, sys, tempfile, unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from ontology_fk import extract_keys, extract_truth, strip
from ontology_score import score


def make(path, ddl, rows=()):
    con = sqlite3.connect(path)
    con.executescript(ddl)
    for sql, params in rows:
        con.execute(sql, params)
    con.commit()
    con.close()


def schema(path):
    con = sqlite3.connect(path)
    out = {}
    for (t,) in con.execute("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name"):
        q = '"' + t.replace('"', '""') + '"'
        cols = [tuple(r[1:]) for r in con.execute(f"PRAGMA table_info({q})")]
        rows = sorted(con.execute(f"SELECT * FROM {q}").fetchall(), key=repr)
        fks = con.execute(f"PRAGMA foreign_key_list({q})").fetchall()
        uniq = sorted(tuple(c[2] for c in con.execute(f"PRAGMA index_info(\"{i[1]}\")"))
                      for i in con.execute(f"PRAGMA index_list({q})") if i[2] and i[3] != "pk")
        out[t] = {"cols": cols, "rows": rows, "fks": fks, "unique": uniq}
    sql = " ".join(s or "" for (s,) in con.execute("SELECT sql FROM sqlite_master"))
    con.close()
    return out, sql


SHOP = """
CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT, email TEXT UNIQUE);
CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_id INTEGER REFERENCES customers(id), qty INTEGER NOT NULL DEFAULT 1);
CREATE TABLE stock (wh TEXT, sku TEXT, n INTEGER, PRIMARY KEY (wh, sku));
CREATE TABLE ship (id INTEGER PRIMARY KEY, w TEXT, s TEXT, FOREIGN KEY (w, s) REFERENCES stock (wh, sku));
CREATE TABLE pick (id INTEGER PRIMARY KEY, w TEXT, s TEXT, FOREIGN KEY (s, w) REFERENCES stock);
CREATE TABLE staff (id INTEGER PRIMARY KEY, boss INTEGER REFERENCES staff(id));
CREATE INDEX orders_by_customer ON orders(customer_id);
"""
SHOP_ROWS = [("INSERT INTO customers VALUES (1, 'Ann', 'a@x'), (2, 'Bo', NULL)", ()),
             ("INSERT INTO orders VALUES (10, 1, 3), (11, 2, 1)", ()),
             ("INSERT INTO stock VALUES ('w1', 's1', 5)", ()),
             ("INSERT INTO ship VALUES (1, 'w1', 's1')", ())]


class Truth(unittest.TestCase):
    def setUp(self):
        self.d = tempfile.TemporaryDirectory()
        self.db = os.path.join(self.d.name, "shop.sqlite")

    def tearDown(self):
        self.d.cleanup()

    def edges(self, ddl):
        make(self.db, ddl)
        return extract_truth(self.db)

    def test_single_composite_null_target_and_self_references(self):
        edges, dropped = self.edges(SHOP)
        self.assertEqual(dropped, [])
        self.assertEqual(sorted((e["child"], tuple(e["child_cols"]), e["parent"], tuple(e["parent_cols"])) for e in edges), [
            ("orders", ("customer_id",), "customers", ("id",)),
            ("pick", ("s", "w"), "stock", ("wh", "sku")),
            ("ship", ("w", "s"), "stock", ("wh", "sku")),
            ("staff", ("boss",), "staff", ("id",)),
        ])

    def test_a_null_target_follows_the_parent_key_order_not_the_column_order(self):
        edges, _ = self.edges("""
            CREATE TABLE p (b TEXT, a TEXT, PRIMARY KEY (a, b));
            CREATE TABLE c (x TEXT, y TEXT, FOREIGN KEY (x, y) REFERENCES p);""")
        self.assertEqual(edges, [{"child": "c", "child_cols": ["x", "y"], "parent": "p", "parent_cols": ["a", "b"]}])

    def test_a_case_mismatched_reference_resolves_to_the_stored_names(self):
        edges, dropped = self.edges("""
            CREATE TABLE Customers (Id INTEGER PRIMARY KEY);
            CREATE TABLE orders (cid INTEGER REFERENCES customers(ID));""")
        self.assertEqual((edges, dropped), ([{"child": "orders", "child_cols": ["cid"], "parent": "Customers", "parent_cols": ["Id"]}], []))

    def test_a_broken_reference_is_listed_with_its_reason_never_silently_lost(self):
        edges, dropped = self.edges("""
            CREATE TABLE p (id INTEGER PRIMARY KEY, k TEXT);
            CREATE TABLE nokey (v TEXT);
            CREATE TABLE c (a INTEGER REFERENCES ghost(id), b INTEGER REFERENCES p(nope), d INTEGER REFERENCES nokey,
                            e TEXT, f TEXT, g INTEGER REFERENCES p(id), FOREIGN KEY (e, f) REFERENCES p);""")
        self.assertEqual(edges, [{"child": "c", "child_cols": ["g"], "parent": "p", "parent_cols": ["id"]}])
        self.assertEqual(sorted(x["reason"] for x in dropped),
                         ["key_length_mismatch", "missing_parent_column", "missing_parent_table", "parent_has_no_key"])
        self.assertTrue(all(x["child"] == "c" for x in dropped))

    def test_the_same_reference_declared_twice_is_one_edge(self):
        edges, _ = self.edges("""
            CREATE TABLE p (id INTEGER PRIMARY KEY);
            CREATE TABLE c (a INTEGER REFERENCES p(id), FOREIGN KEY (a) REFERENCES p(id));""")
        self.assertEqual(len(edges), 1)

    def test_hostile_names_survive(self):
        edges, dropped = self.edges("""
            CREATE TABLE "we""ird t" ("i d" INTEGER PRIMARY KEY);
            CREATE TABLE "naïve.x" ("名前" INTEGER REFERENCES "we""ird t"("i d"));""")
        self.assertEqual((edges, dropped), ([{"child": "naïve.x", "child_cols": ["名前"], "parent": 'we"ird t', "parent_cols": ["i d"]}], []))


class Strip(unittest.TestCase):
    def setUp(self):
        self.d = tempfile.TemporaryDirectory()
        self.src, self.dst = (os.path.join(self.d.name, n) for n in ("src.sqlite", "dst.sqlite"))

    def tearDown(self):
        self.d.cleanup()

    def test_no_key_survives_and_everything_else_does(self):
        make(self.src, SHOP, SHOP_ROWS)
        strip(self.src, self.dst)
        before, _ = schema(self.src)
        after, sql = schema(self.dst)
        self.assertEqual(sorted(after), sorted(before))
        for t in before:
            self.assertEqual(after[t]["fks"], [], t)
            self.assertEqual(after[t]["cols"], before[t]["cols"], t)
            self.assertEqual(after[t]["rows"], before[t]["rows"], t)
            self.assertEqual(after[t]["unique"], before[t]["unique"], t)
        self.assertNotIn("references", sql.lower())
        self.assertEqual(extract_truth(self.dst), ([], []))

    def test_hostile_names_strip_cleanly(self):
        make(self.src, """CREATE TABLE "we""ird t" ("i d" INTEGER PRIMARY KEY, "sel ect" TEXT);
                          CREATE TABLE "naïve.x" ("名前" INTEGER REFERENCES "we""ird t"("i d"));""",
             [("INSERT INTO \"we\"\"ird t\" VALUES (1, 'x')", ()), ("INSERT INTO \"naïve.x\" VALUES (1)", ())])
        strip(self.src, self.dst)
        before, _ = schema(self.src)
        after, sql = schema(self.dst)
        self.assertEqual({t: {**v, "fks": []} for t, v in before.items()}, after)
        self.assertNotIn("references", sql.lower())

    def test_the_source_is_never_written(self):
        make(self.src, SHOP, SHOP_ROWS)
        with open(self.src, "rb") as f:
            raw = f.read()
        strip(self.src, self.dst)
        with open(self.src, "rb") as f:
            self.assertEqual(f.read(), raw)

    def test_an_existing_destination_is_refused(self):
        make(self.src, SHOP)
        make(self.dst, "CREATE TABLE keep (x)")
        with self.assertRaises(FileExistsError):
            strip(self.src, self.dst)
        self.assertIn("keep", schema(self.dst)[0])


KEYED = """
CREATE TABLE a (id INTEGER PRIMARY KEY, x TEXT);
CREATE TABLE b (p INTEGER, q INTEGER, v TEXT, PRIMARY KEY (q, p));
CREATE TABLE c (x TEXT);
CREATE TABLE d (code TEXT UNIQUE, y TEXT);
CREATE TABLE e (u1 TEXT UNIQUE, u2 TEXT UNIQUE);
CREATE TABLE f (k TEXT PRIMARY KEY, v TEXT) WITHOUT ROWID;
CREATE TABLE g (z INTEGER, w INTEGER);
CREATE UNIQUE INDEX g_z ON g (z);
CREATE INDEX g_w ON g (w);
CREATE TABLE h (z INTEGER, live INTEGER);
CREATE UNIQUE INDEX h_live ON h (z) WHERE live = 1;
"""
KEYED_ROWS = [("INSERT INTO a VALUES (7, 'x'), (9, 'y')", ()), ("INSERT INTO b VALUES (1, 2, 'v')", ()),
              ("INSERT INTO d VALUES ('c1', 'y')", ()), ("INSERT INTO f VALUES ('k1', 'v')", ()),
              ("INSERT INTO g VALUES (1, 5), (2, 5)", ()), ("INSERT INTO h VALUES (1, 1), (1, 0)", ())]


class Keys(unittest.TestCase):
    def setUp(self):
        self.d = tempfile.TemporaryDirectory()
        self.src, self.dst = (os.path.join(self.d.name, n) for n in ("src.sqlite", "dst.sqlite"))
        make(self.src, KEYED, KEYED_ROWS)

    def tearDown(self):
        self.d.cleanup()

    def test_a_tables_key_is_its_primary_key_else_its_only_unique_one_and_two_candidates_are_ambiguous(self):
        keys, ambiguous = extract_keys(self.src)
        self.assertEqual(keys, {"a": ["id"], "b": ["q", "p"], "c": [], "d": ["code"], "f": ["k"], "g": ["z"], "h": []})
        self.assertEqual(ambiguous, ["e"])

    def test_stripping_keys_removes_every_declared_key_and_keeps_rows_columns_and_plain_indexes(self):
        strip(self.src, self.dst, keys=True)
        before, _ = schema(self.src)
        after, sql = schema(self.dst)
        self.assertEqual(sorted(after), sorted(before))
        for t in before:
            self.assertEqual(after[t]["rows"], before[t]["rows"], t)
            self.assertEqual([c[:4] for c in after[t]["cols"]], [c[:4] for c in before[t]["cols"]], t)
            self.assertTrue(all(c[4] == 0 for c in after[t]["cols"]), t)
            self.assertEqual(after[t]["unique"], [], t)
        self.assertIn("g_w", sql)
        self.assertNotIn("unique", sql.lower())
        self.assertNotIn("primary key", sql.lower())
        self.assertEqual(extract_keys(self.dst), ({t: [] for t in before}, []))

    def test_a_rowid_alias_keeps_its_values_once_it_is_a_plain_column(self):
        strip(self.src, self.dst, keys=True)
        con = sqlite3.connect(self.dst)
        self.assertEqual(con.execute("SELECT id FROM a ORDER BY id").fetchall(), [(7,), (9,)])
        con.close()

    def test_the_default_strip_still_keeps_keys(self):
        strip(self.src, self.dst)
        self.assertEqual(extract_keys(self.dst), extract_keys(self.src))


class RoundTrip(unittest.TestCase):
    def test_the_truth_scored_against_itself_is_perfect(self):
        with tempfile.TemporaryDirectory() as d:
            db = os.path.join(d, "shop.sqlite")
            make(db, SHOP)
            edges, _ = extract_truth(db)
        t = {"dataset": "x", "sha256": "s", "cases": [{"case": "shop", "split": "dev", "edges": edges}]}
        p = {"dataset_sha256": "s", "cases": [{"case": "shop", "edges": edges}]}
        m = score(t, p)["micro"]
        self.assertEqual((m["tp"], m["fp"], m["fn"], m["precision"], m["recall"]), (4, 0, 0, 1.0, 1.0))


NAMES = ["a", "Orders", "naïve", "名前", "sp ace", 'dq"x', "o'r", "x.y", "select", "Ω"]


class Laws(unittest.TestCase):
    """Random schemas: the extractor finds exactly the keys declared, and stripping keeps everything else."""

    def test_random_schemas(self):
        iters = int(os.environ.get("AIKOQL_FUZZ_ITERS", "500")) // 10 or 1
        for seed in range(1, iters + 1):
            rng = random.Random(seed)
            n = rng.randint(1, 5)
            tables = [f"{rng.choice(NAMES)}_{i}" for i in range(n)]
            keys = {t: [f"{rng.choice(NAMES)}k{j}" for j in range(rng.randint(1, 2))] for t in tables}
            want, ddl = set(), []
            for i, t in enumerate(tables):
                cols = [f"{c} INTEGER" for c in keys[t]] + [f"{rng.choice(NAMES)}v{j} TEXT" for j in range(rng.randint(0, 2))]
                cons = []
                for j, parent in enumerate(rng.sample(tables, rng.randint(0, n))):
                    pk = keys[parent]
                    child_cols = [f"f{j}_{x}" for x in range(len(pk))]
                    cols += [f"{c} INTEGER" for c in child_cols]
                    target = "" if rng.random() < 0.5 else "(" + ", ".join(map(q, pk)) + ")"
                    cons.append(f"FOREIGN KEY ({', '.join(map(q, child_cols))}) REFERENCES {q(parent)}{target}")
                    want.add((t, tuple(child_cols), parent, tuple(pk)))
                body = [q_def(c) for c in cols] + ["PRIMARY KEY (" + ", ".join(map(q, keys[t])) + ")"] + cons
                ddl.append(f"CREATE TABLE {q(t)} ({', '.join(body)});")
            with tempfile.TemporaryDirectory() as d:
                src, dst = os.path.join(d, "s.sqlite"), os.path.join(d, "d.sqlite")
                make(src, "\n".join(ddl))
                con = sqlite3.connect(src)
                for t in tables:
                    width = len(con.execute(f"PRAGMA table_info({q(t)})").fetchall())
                    for r in range(rng.randint(0, 4)):
                        vals = [r] + [rng.choice([None, rng.randint(-9, 9), "CANARY é'\""]) for _ in range(width - 1)]
                        con.execute(f"INSERT OR IGNORE INTO {q(t)} VALUES ({', '.join('?' * width)})", vals)
                con.commit()
                con.close()
                edges, dropped = extract_truth(src)
                got = {(e["child"], tuple(e["child_cols"]), e["parent"], tuple(e["parent_cols"])) for e in edges}
                self.assertEqual((got, dropped), (want, []), f"seed {seed}")
                strip(src, dst)
                before, after = schema(src)[0], schema(dst)
                self.assertEqual({t: {**v, "fks": []} for t, v in before.items()}, after[0], f"seed {seed}")
                self.assertNotIn("references", after[1].lower(), f"seed {seed}")
                self.assertEqual(extract_keys(src), ({t: keys[t] for t in tables}, []), f"seed {seed}")
                bare = os.path.join(d, "k.sqlite")
                strip(src, bare, keys=True)
                self.assertEqual(extract_keys(bare), ({t: [] for t in tables}, []), f"seed {seed}")
                self.assertEqual({t: v["rows"] for t, v in schema(bare)[0].items()},
                                 {t: v["rows"] for t, v in before.items()}, f"seed {seed}")


def q(name):
    return '"' + name.replace('"', '""') + '"'


def q_def(col):
    name, typ = col.rsplit(" ", 1)
    return f"{q(name)} {typ}"


if __name__ == "__main__":
    unittest.main()
