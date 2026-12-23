import importlib.util
import math
from pathlib import Path
import unittest

path=Path(__file__).resolve().parents[1]/'python/aikoql/procedure_sufficiency.py'
spec=importlib.util.spec_from_file_location('procedure_sufficiency',path)
module=importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)


class ProcedureSufficiencyTest(unittest.TestCase):
    def test_threshold_is_inclusive(self):
        self.assertTrue(module.decide_sufficiency(4.99,5).should_abstain)
        self.assertFalse(module.decide_sufficiency(5,5).should_abstain)
        self.assertFalse(module.decide_sufficiency(6,5).should_abstain)

    def test_missing_and_invalid_scores_abstain(self):
        for margin in (None,math.nan,math.inf,-math.inf):
            self.assertTrue(module.decide_sufficiency(margin,5).should_abstain)
        with self.assertRaises(ValueError):
            module.decide_sufficiency(5,math.nan)

    def test_only_context_tokens_are_scored(self):
        start=[2,100,4,8,2];end=[3,100,6,5,50]
        self.assertEqual(module.ProcedureAnswerabilityGate._span_margin(start,end,[None,0,1,1,None],0),8)


if __name__=='__main__':unittest.main()
