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

BIN = os.environ.get("AIKOQL_BIN")
SHOP = """CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT);
CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_id INTEGER REFERENCES customers(id), total REAL);"""


@unittest.skipUnless(BIN, "set AIKOQL_BIN to run the real binary")
class EndToEnd(unittest.TestCase):
    def setUp(self):
        self.d = tempfile.TemporaryDirectory()
        root = self.root = pathlib.Path(self.d.name)
        dbs = root / "src" / "database"
        for name in ("shop_a", "shop_b", "shop_c", "shop_d", "shop_e", "shop_f"):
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

    def run_bench(self, hardneg):
        with mock.patch.dict(F.DATASETS, {"t": self.entry}, clear=True), \
             mock.patch.dict(os.environ, {"AIKOQL_BENCH_CACHE": str(self.root / "cache")}):
            return B.run("t", BIN, hardneg=hardneg, label="test")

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
        self.assertEqual(sorted(p.name for p in (self.root / "cache" / "prepared").iterdir()), ["t-v1.1", "t-v99.1"])

    def test_a_prepared_truth_whose_hash_no_longer_matches_is_refused(self):
        self.run_bench(False)
        truth = self.root / "cache" / "prepared" / "t-v1.1" / "truth.json"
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


if __name__ == "__main__":
    unittest.main()
