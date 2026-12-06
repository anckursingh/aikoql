#!/usr/bin/env python3
"""Tests for ontology_terms.py: BIRD's column descriptions read as term truth, and scoring.

    python3 benchmarks/scripts/test_ontology_terms.py
"""
import os, pathlib, sys, tempfile, unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from ontology_terms import load_truth, score_terms, words


class Terms(unittest.TestCase):
    def setUp(self):
        self.d = tempfile.TemporaryDirectory()
        desc = pathlib.Path(self.d.name) / "shop" / "database_description"
        desc.mkdir(parents=True)
        # BOM, quoted multi-line value description, a blank readable name
        (desc / "orders.csv").write_bytes(
            "﻿original_column_name,column_name,column_description,data_format,value_description\n"
            'cust_id,customer id,who ordered,integer,\n'
            'qty,Quantity,how many,integer,"one\nper line"\n'
            'note,,free text,text,\n'.encode("utf-8"))
        (pathlib.Path(self.d.name) / "other" / "database_description").mkdir(parents=True)

    def tearDown(self):
        self.d.cleanup()

    def test_words_are_lower_case_and_split_on_anything_not_a_letter_or_digit(self):
        self.assertEqual(words("Customer  ID-no."), "customer id no")

    def test_truth_keeps_only_the_named_databases_and_rows_with_a_readable_name(self):
        t = load_truth(self.d.name, {"shop"})
        self.assertEqual(t, {("shop", "orders", "cust_id"): "customer id", ("shop", "orders", "qty"): "quantity"})
        self.assertEqual(load_truth(self.d.name, {"other"}), {})

    def test_scoring_counts_exact_terms_and_how_often_an_expansion_was_right(self):
        truth = {("s", "t", "a"): "customer id", ("s", "t", "b"): "quantity", ("s", "t", "c"): "status"}
        pred = {("s", "t", "a"): ("customer id", True), ("s", "t", "b"): ("qty", False),
                ("s", "t", "c"): ("state", True)}
        r = score_terms(truth, pred)
        self.assertEqual((r["total"], r["exact"]), (3, 1))
        self.assertEqual((r["expanded"], r["expanded_right"]), (2, 1))


if __name__ == "__main__":
    unittest.main()
