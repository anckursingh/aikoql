#!/usr/bin/env python3
"""Tests for ontology_fixture.py: plain JSON to the kernel's typed property map, as the server's json_to_value reads it.

    python3 benchmarks/scripts/test_ontology_fixture.py
"""
import json, os, sys, unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from ontology_fixture import typed


class Typed(unittest.TestCase):
    def test_every_json_kind_maps_like_json_to_value(self):
        self.assertEqual(typed(None), "Null")
        self.assertEqual(typed(True), {"Bool": True})
        self.assertEqual(typed(3), {"Int": 3})
        self.assertEqual(typed(-1), {"Int": -1})
        self.assertEqual(typed(1.5), {"Float": 1.5})
        self.assertEqual(typed("x"), {"Text": "x"})
        self.assertEqual(typed([1, "a"]), {"List": [{"Int": 1}, {"Text": "a"}]})
        self.assertEqual(typed({"b": None, "a": [False]}), {"Map": {"a": {"List": [{"Bool": False}]}, "b": "Null"}})

    def test_a_bool_is_never_read_as_an_int(self):
        self.assertEqual(typed(False), {"Bool": False})

    def test_a_property_map_is_typed_per_key_without_a_map_wrapper(self):
        self.assertEqual(typed({"version": "1.0"}, top=True), {"version": {"Text": "1.0"}})

    def test_a_value_json_cannot_carry_is_refused(self):
        for bad in (float("nan"), float("inf"), 2**63, object()):
            with self.assertRaises(ValueError, msg=repr(bad)):
                typed(bad)


if __name__ == "__main__":
    unittest.main()
