#!/usr/bin/env python3
"""Offline tests for ontology_fetch.py: a pinned hash or nothing, never a partial file, never a path outside the cache.

    python3 benchmarks/scripts/test_ontology_fetch.py
"""
import hashlib, os, pathlib, stat, sys, tempfile, unittest, zipfile
from unittest import mock

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import ontology_fetch
from ontology_fetch import DATASETS, FetchError, extract, fetch


def sha(b):
    return hashlib.sha256(b).hexdigest()


class Fetch(unittest.TestCase):
    def setUp(self):
        self.d = tempfile.TemporaryDirectory()
        self.root = pathlib.Path(self.d.name)
        self.src = self.root / "remote.zip"
        self.src.write_bytes(b"payload" * 1000)
        self.url = self.src.as_uri()
        self.dest = self.root / "cache" / "a.zip"

    def tearDown(self):
        self.d.cleanup()

    def leftovers(self):
        return sorted(p.name for p in self.dest.parent.iterdir()) if self.dest.parent.exists() else []

    def test_a_matching_hash_lands_in_the_cache(self):
        self.assertEqual(fetch(self.url, sha(self.src.read_bytes()), self.dest), self.dest)
        self.assertEqual(self.dest.read_bytes(), self.src.read_bytes())
        self.assertEqual(self.leftovers(), ["a.zip"])

    def test_a_wrong_hash_is_refused_and_leaves_nothing(self):
        with self.assertRaises(FetchError) as cm:
            fetch(self.url, "0" * 64, self.dest)
        self.assertIn("sha256", str(cm.exception))
        self.assertEqual(self.leftovers(), [])

    def test_a_download_cut_off_midway_leaves_nothing(self):
        real = ontology_fetch._copy

        def broken(r, f, h):
            f.write(r.read(10))
            raise OSError("connection reset")
        with mock.patch.object(ontology_fetch, "_copy", broken):
            with self.assertRaises(OSError):
                fetch(self.url, sha(self.src.read_bytes()), self.dest)
        self.assertEqual(self.leftovers(), [])
        self.assertIs(ontology_fetch._copy, real)

    def test_a_cached_file_with_the_right_hash_is_not_fetched_again(self):
        good = sha(self.src.read_bytes())
        fetch(self.url, good, self.dest)
        self.src.unlink()
        self.assertEqual(fetch(self.url, good, self.dest), self.dest)

    def test_a_tampered_cached_file_is_refused_not_trusted(self):
        good = sha(self.src.read_bytes())
        fetch(self.url, good, self.dest)
        self.dest.write_bytes(b"tampered")
        with self.assertRaises(FetchError):
            fetch(self.url, good, self.dest)

    def test_a_malformed_pin_is_refused_before_any_download(self):
        for bad in ("", "abc", "G" * 64, sha(b"x").upper() + "0"):
            with self.assertRaises(FetchError):
                fetch(self.url, bad, self.dest)
        self.assertEqual(self.leftovers(), [])

    def test_only_https_or_a_local_file_is_fetched(self):
        with self.assertRaises(FetchError):
            fetch("http://example.invalid/a.zip", "0" * 64, self.dest)

    def test_every_pinned_dataset_has_https_a_full_hash_and_a_licence(self):
        for name, d in DATASETS.items():
            self.assertTrue(d["url"].startswith("https://"), name)
            self.assertRegex(d["sha256"], r"^[0-9a-f]{64}$", name)
            self.assertTrue(d["licence"], name)


class Extract(unittest.TestCase):
    def setUp(self):
        self.d = tempfile.TemporaryDirectory()
        self.root = pathlib.Path(self.d.name)
        self.zip = self.root / "x.zip"
        self.out = self.root / "out"

    def tearDown(self):
        self.d.cleanup()

    def build(self, members):
        with zipfile.ZipFile(self.zip, "w") as z:
            for name, data, mode in members:
                info = zipfile.ZipInfo(name)
                if mode:
                    info.external_attr = mode << 16
                z.writestr(info, data)

    def test_a_clean_archive_extracts(self):
        self.build([("db/a/a.sqlite", b"x", 0), ("tables.json", b"[]", 0)])
        self.assertEqual(extract(self.zip, self.out), self.out)
        self.assertEqual((self.out / "db/a/a.sqlite").read_bytes(), b"x")

    def test_a_path_escaping_the_target_is_refused_and_nothing_is_left(self):
        for evil in ("../evil", "a/../../evil", "/abs/evil", "C:/evil", "a\\..\\..\\evil"):
            self.build([("ok.txt", b"x", 0), (evil, b"x", 0)])
            with self.assertRaises(FetchError, msg=evil):
                extract(self.zip, self.out)
            self.assertFalse(self.out.exists(), evil)
            self.assertEqual(sorted(p.name for p in self.root.iterdir()), ["x.zip"], evil)

    def test_a_symlink_member_is_refused(self):
        self.build([("link", b"/etc/passwd", stat.S_IFLNK | 0o777)])
        with self.assertRaises(FetchError):
            extract(self.zip, self.out)
        self.assertFalse(self.out.exists())

    def test_an_existing_target_is_reused_not_overwritten(self):
        self.build([("a", b"new", 0)])
        self.out.mkdir()
        (self.out / "a").write_bytes(b"old")
        extract(self.zip, self.out)
        self.assertEqual((self.out / "a").read_bytes(), b"old")


class Main(unittest.TestCase):
    def test_a_nested_archive_unpacks_to_its_database_folder(self):
        with tempfile.TemporaryDirectory() as d:
            root = pathlib.Path(d)
            inner = root / "inner.zip"
            with zipfile.ZipFile(inner, "w") as z:
                z.writestr("dbs/shop/shop.sqlite", b"db")
            outer = root / "outer.zip"
            with zipfile.ZipFile(outer, "w") as z:
                z.write(inner, "rel/dbs.zip")
            entry = {"url": outer.as_uri(), "sha256": sha(outer.read_bytes()), "licence": "x",
                     "inner": "rel/dbs.zip", "databases": "dbs"}
            with mock.patch.dict(DATASETS, {"t": entry}, clear=True), \
                 mock.patch.dict(os.environ, {"AIKOQL_BENCH_CACHE": str(root / "cache")}):
                self.assertEqual(ontology_fetch.main(["t"]), 0)
                self.assertEqual(ontology_fetch.databases("t"), root / "cache" / "t_inner" / "dbs")
                self.assertEqual((ontology_fetch.databases("t") / "shop" / "shop.sqlite").read_bytes(), b"db")

    def test_an_unknown_dataset_is_a_usage_error(self):
        self.assertEqual(ontology_fetch.main(["nope"]), 2)

    def test_spider_and_bird_dev_are_pinned(self):
        self.assertEqual(DATASETS["spider"]["sha256"], "00636695dabed6b5f4b8328a16b13e069a2f16591d5efcce57660669c85b121b")
        self.assertEqual(DATASETS["bird_dev"]["sha256"], "cdd6d19faeb45a23970b98d3ef6c40a87987c95459c2cf12076897a60cf5a630")


if __name__ == "__main__":
    unittest.main()
