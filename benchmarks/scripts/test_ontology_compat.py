#!/usr/bin/env python3
"""Tests for ontology_compat.py's comparison. The checks themselves need a real binary and store.

    python3 benchmarks/scripts/test_ontology_compat.py
"""
import os, sys, unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import ontology_compat as C  # noqa: E402
from ontology_compat import FUTURE, diff, with_future_keys


class Diff(unittest.TestCase):
    def test_equal_values_have_no_difference(self):
        self.assertEqual(diff({"a": [1, {"b": None}]}, {"a": [1, {"b": None}]}), [])

    def test_a_type_change_is_a_difference_even_when_python_calls_it_equal(self):
        for a, b in ((1, 1.0), (1, True), (0, False), ("1", 1)):
            self.assertEqual(diff({"k": a}, {"k": b}), ["$.k"], (a, b))

    def test_a_missing_key_a_longer_list_and_a_nested_change_are_named(self):
        self.assertEqual(diff({"a": 1, "b": 2}, {"a": 1}), ["$.b"])
        self.assertEqual(diff({"l": [1]}, {"l": [1, 2]}), ["$.l"])
        self.assertEqual(diff({"c": [{"x": 1}]}, {"c": [{"x": 2}]}), ["$.c[0].x"])


class FutureKeys(unittest.TestCase):
    def test_future_keys_land_at_the_top_and_in_a_class_without_touching_the_input(self):
        props = {"classes": [{"name": "A"}]}
        got = with_future_keys(props)
        self.assertEqual((got["x_future_section"], got["classes"][0]["x_future_class"]), (FUTURE, FUTURE))
        self.assertEqual(props, {"classes": [{"name": "A"}]})


class DiscoveryGolden(unittest.TestCase):
    def test_the_seeded_documents_are_fixed_and_hold_nulls_absent_fields_mixed_types_and_nesting(self):
        docs = C.golden_docs()
        self.assertEqual(docs, C.golden_docs())
        self.assertEqual(len({d["_id"] for d in docs}), len(docs))
        self.assertTrue(any(d["age"] is None for d in docs))
        self.assertTrue(any("email" not in d for d in docs) and any("email" in d for d in docs))
        self.assertEqual({type(d["score"]) for d in docs}, {float, str})
        self.assertTrue(any(isinstance(d.get("address"), dict) for d in docs))

    def test_the_seeded_graph_is_rebuilt_from_scratch_with_an_optional_property(self):
        cypher = C.golden_cypher()
        self.assertTrue(cypher.startswith(f"MATCH (n:{C.GOLDEN_LABEL}) DETACH DELETE n;"))
        self.assertIn("nick:", cypher)
        self.assertIn(":KNOWS", cypher)


if __name__ == "__main__":
    unittest.main()
