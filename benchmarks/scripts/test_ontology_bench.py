#!/usr/bin/env python3
"""End-to-end test of ontology_bench.py: a pinned archive through fetch, strip, hard negatives, the real binary,
the scorer and the summary. Needs AIKOQL_BIN.

    AIKOQL_BIN=target/debug/aikoql python3 benchmarks/scripts/test_ontology_bench.py
"""
import hashlib, json, os, pathlib, sqlite3, sys, tempfile, unittest, zipfile
from unittest import mock

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import ontology_bench as B
import ontology_fetch as F

SV = B.od.SPLIT_VERSION  # prepared folders are named <name>-<variant>.<split version>

BIN = os.environ.get("AIKOQL_BIN")
SHOP = """CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT);
CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_id INTEGER REFERENCES customers(id), total REAL);"""


@unittest.skipUnless(BIN, "set AIKOQL_BIN to run the real binary")
class EndToEnd(unittest.TestCase):
    def setUp(self):
        self.d = tempfile.TemporaryDirectory()
        root = self.root = pathlib.Path(self.d.name)
        dbs = root / "src" / "database"
        # shop_g draws held-out under split v2, so the fixture has both splits
        for name in ("shop_a", "shop_b", "shop_c", "shop_d", "shop_e", "shop_g"):
            (dbs / name).mkdir(parents=True)
            con = sqlite3.connect(dbs / name / f"{name}.sqlite")
            con.executescript(SHOP)
            con.executemany("INSERT INTO customers VALUES (?, ?)", [(i, f"c{i}") for i in range(1, 9)])
            con.executemany("INSERT INTO orders VALUES (?, ?, ?)", [(i, 1 + i % 8, 2.0) for i in range(1, 20)])
            con.commit()
            con.close()
        archive = root / "t.zip"
        with zipfile.ZipFile(archive, "w") as z:
            for p in sorted((root / "src").rglob("*.sqlite")):
                z.write(p, p.relative_to(root / "src").as_posix())
        sha = hashlib.sha256(archive.read_bytes()).hexdigest()
        self.entry = {"url": archive.as_uri(), "sha256": sha, "licence": "test", "databases": "database"}

    def tearDown(self):
        self.d.cleanup()

    def run_bench(self, hardneg, keys=False, **kw):
        with mock.patch.dict(F.DATASETS, {"t": self.entry}, clear=True), \
             mock.patch.dict(os.environ, {"AIKOQL_BENCH_CACHE": str(self.root / "cache")}):
            return B.run("t", BIN, hardneg=hardneg, label="test", keys=keys, **kw)

    def test_a_run_reports_the_link_metrics_with_the_truth_facts(self):
        s = self.run_bench(False)
        self.assertEqual(s["scorer_version"], 2)
        self.assertEqual(s["config"]["mode"], "schema")
        self.assertEqual(s["links"]["all"]["cardinality"]["right"] + s["links"]["all"]["cardinality"]["missing"]
                         + s["links"]["all"]["cardinality"]["wrong"], s["micro"]["tp"])
        self.assertTrue((self.root / "cache" / "prepared" / f"t-v1.{SV}" / "facts.json").is_file())

    def test_the_hardneg_run_reports_the_decoy_rate(self):
        s = self.run_bench(True)
        self.assertGreater(s["links"]["all"]["decoys"]["total"], 0)

    def test_a_fresh_hardneg_seed_builds_its_own_set_and_never_reuses_the_tuning_set(self):
        a, b = self.run_bench(True), self.run_bench(True, hardneg_seed="v2")
        self.assertNotEqual(a["dataset_sha256"], b["dataset_sha256"])
        names = [p.name for p in (self.root / "cache" / "prepared" / f"t-v1.{SV}").iterdir()]
        self.assertIn("hardneg-v1-v1", names)
        self.assertIn("hardneg-v1-v2", names)

    def test_a_dev_only_run_never_reads_or_scores_held_out_cases(self):
        full = self.run_bench(False)
        self.assertIn("heldout", full["splits"])  # the test data has both splits
        s = self.run_bench(False, split="dev")
        self.assertEqual(list(s["splits"]), ["dev"])
        self.assertEqual(set(s["links"]), {"all", "dev"})
        self.assertEqual(s["splits"]["dev"], full["splits"]["dev"])
        self.assertEqual(s["config"]["split"], "dev")

    def test_profile_mode_is_named_in_the_config(self):
        s = self.run_bench(False, mode="profile")
        self.assertEqual(s["config"]["mode"], "profile")

    def test_the_key_run_scores_the_keys_it_stripped_in_its_own_folder(self):
        s = self.run_bench(False, keys=True)
        self.assertEqual(s["dataset"], "t_keys")
        self.assertEqual(s["micro"]["tp"] + s["micro"]["fn"], 12)
        self.assertEqual(s["harness_failures"], 0)
        self.assertIn(f"t-keys-v1.{SV}", [p.name for p in (self.root / "cache" / "prepared").iterdir()])

    def test_keys_and_hard_negatives_together_are_refused(self):
        with self.assertRaises(B.BenchError):
            self.run_bench(True, keys=True)

    def test_the_pipeline_scores_the_declared_keys_it_stripped(self):
        s = self.run_bench(False)
        self.assertEqual(s["micro"]["tp"] + s["micro"]["fn"], 6)
        self.assertEqual(s["micro"]["tp"], 6)
        self.assertEqual(s["harness_failures"], 0)
        self.assertNotIn("cases", s)

    def test_a_second_run_reuses_the_prepared_copies_and_gives_the_same_scores(self):
        a, b = self.run_bench(False), self.run_bench(False)
        self.assertEqual((a["micro"], a["dataset_sha256"]), (b["micro"], b["dataset_sha256"]))

    def test_the_hardneg_run_scores_only_dev_cases_against_decoys(self):
        s = self.run_bench(True)
        self.assertEqual(list(s["splits"]), ["hardneg"])
        self.assertGreaterEqual(s["micro"]["fp"], 0)
        self.assertEqual(s["dataset"], "t_hardneg")

    def test_a_new_stripper_version_never_reuses_old_copies(self):
        a = self.run_bench(False)
        with mock.patch.object(B.od, "STRIPPER_VERSION", 99):
            b = self.run_bench(False)
        self.assertNotEqual(a["dataset_sha256"], b["dataset_sha256"])
        self.assertEqual(sorted(p.name for p in (self.root / "cache" / "prepared").iterdir()), [f"t-v1.{SV}", f"t-v99.{SV}"])

    def test_a_prepared_truth_whose_hash_no_longer_matches_is_refused(self):
        self.run_bench(False)
        truth = self.root / "cache" / "prepared" / f"t-v1.{SV}" / "truth.json"
        truth.write_text(truth.read_text().replace('"sha256": "', '"sha256": "0'))
        with self.assertRaises(B.BenchError):
            self.run_bench(False)


CH, PG = os.environ.get("AIKOQL_BENCH_CH_URL"), os.environ.get("AIKOQL_BENCH_PG_URL")


@unittest.skipUnless(BIN and CH and PG, "set AIKOQL_BIN, AIKOQL_BENCH_CH_URL and AIKOQL_BENCH_PG_URL (seeded device-intel case)")
class DeviceIntel(unittest.TestCase):
    def test_the_case_runs_end_to_end_and_no_secret_reaches_any_output(self):
        with tempfile.TemporaryDirectory() as d:
            fixture = pathlib.Path(d) / "fixture.json"
            with mock.patch.dict(os.environ, {"AIKOQL_BENCH_CACHE": d}):
                s = B.run_device_intel(BIN, label="test", fixture_out=fixture)
            self.assertEqual((s["dataset"], list(s["splits"]), s["harness_failures"]), ("device_intel", ["heldout"], 0))
            self.assertEqual(s["micro"]["tp"] + s["micro"]["fn"], 5)
            secrets = [u.split("@")[0].rsplit(":", 1)[1] for u in (CH, PG)]
            outputs = [json.dumps(s), fixture.read_text()] + [p.read_text(errors="replace") for p in pathlib.Path(d).rglob("*")
                                                              if p.is_file() and p.suffix in (".json", ".toml", ".log")]
            for secret in secrets:
                self.assertFalse(any(secret in o for o in outputs), "a password reached an output")
            self.assertIn('"Text": "Device"', fixture.read_text())


MONGO = os.environ.get("AIKOQL_BENCH_MONGO_URL")


@unittest.skipUnless(BIN and PG and MONGO, "set AIKOQL_BIN, AIKOQL_BENCH_PG_URL and AIKOQL_BENCH_MONGO_URL (compose containers)")
class DatasetA(unittest.TestCase):
    def run_a(self, seed, split):
        d = tempfile.mkdtemp()
        self.addCleanup(lambda: __import__("shutil").rmtree(d, ignore_errors=True))
        with mock.patch.dict(os.environ, {"AIKOQL_BENCH_CACHE": d}):
            return B.run_dataset_a(BIN, seed=seed, split=split, accounts=60, label="test"), pathlib.Path(d)

    def test_three_sources_of_three_kinds_score_the_eleven_edges(self):
        s, _ = self.run_a(7, "dev")
        self.assertEqual((s["dataset"], list(s["splits"]), s["harness_failures"]), ("dataset_a", ["dev"], 0))
        self.assertEqual(s["micro"]["tp"] + s["micro"]["fn"], 11)
        self.assertEqual(s["merges"]["micro"]["tp"] + s["merges"]["micro"]["fn"], 3)

    def test_a_second_seed_is_held_out(self):
        s, _ = self.run_a(8, "heldout")
        self.assertEqual(list(s["splits"]), ["heldout"])

    def test_another_tenants_source_never_reaches_any_output_and_the_canary_stays_in_the_data(self):
        s, cache = self.run_a(7, "dev")
        outputs = [json.dumps(s)] + [p.read_text(errors="replace") for p in cache.rglob("*")
                                     if p.is_file() and p.suffix in (".json", ".toml", ".log")
                                     and "db" not in p.relative_to(cache).parts]  # the server's own store
        self.assertFalse(any(B.OTHER_TENANT_CANARY in o for o in outputs), "another tenant's table reached an output")
        self.assertFalse(any("CANARY-7-" in o for o in outputs), "a Dataset A row value reached an output")
        self.assertFalse(any(u.split("@")[0].rsplit(":", 1)[1] in o for o in outputs for u in (PG,)))
        proof = [json.loads(p.read_text()) for p in cache.rglob("isolation.json")]
        self.assertEqual([list(x) for x in proof], [["other"]], "the other tenant's source was never proved isolated")


if __name__ == "__main__":
    unittest.main()
