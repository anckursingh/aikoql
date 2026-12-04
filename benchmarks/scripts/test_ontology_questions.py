#!/usr/bin/env python3
"""Tests for ontology_questions.py: the device-intelligence questions, their truth from SQL, and their grading.

    python3 benchmarks/scripts/test_ontology_questions.py
    AIKOQL_BIN=... AIKOQL_BENCH_CH_URL=... AIKOQL_BENCH_PG_URL=... python3 benchmarks/scripts/test_ontology_questions.py
"""
import json, os, random, sys, unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import ontology_questions as Q

BIN = os.environ.get("AIKOQL_BIN")
CH, PG = os.environ.get("AIKOQL_BENCH_CH_URL"), os.environ.get("AIKOQL_BENCH_PG_URL")
CH_BOX = os.environ.get("AIKOQL_BENCH_CH_CONTAINER", "onto2bench-clickhouse-1")
PG_BOX = os.environ.get("AIKOQL_BENCH_PG_CONTAINER", "onto2bench-postgres-1")
ITERS = int(os.environ.get("AIKOQL_FUZZ_ITERS", "500"))


def fake_ch(sql):
    if "fingerprint_hash =" in sql:
        return "vis_00003\nvis_00423\nvis_00843"
    if "SELECT fingerprint_hash" in sql:
        return "F24A"
    if "SELECT risk_score" in sql:
        return "0.03"
    if "FROM visits" in sql or "FROM risk_decisions WHERE visitor_id" in sql:
        return "acct_0001\nacct_0002\nacct_0002"
    if "decision = 'block'" in sql:
        return "acct_0077\nacct_0002"
    if "count()" in sql:
        return "1"
    raise AssertionError(sql)


def fake_pg(sql):
    if "status = 'active'" in sql:
        return "acct_0077"
    raise AssertionError(sql)


TRUTH = Q.truth(fake_ch, fake_pg)
PERFECT = {
    "q0": {"devices": ["vis_00003"]},
    "q1": {"current": [0.99], "history": [0.03, 0.99]},
    "q2a": {"devices": ["vis_00003", "vis_00423", "vis_00843"]},
    "q3": {"accounts": ["acct_0001", "acct_0002"]},
    "q4": {"status": ["active"], "decisions": ["block"], "flagged": True},
}


class Truth(unittest.TestCase):
    def test_every_answer_comes_from_the_sql_runners(self):
        self.assertEqual(TRUTH["q0"], {"device": "vis_00003"})
        self.assertEqual(TRUTH["q1"], {"device": "vis_00003", "before": 0.03, "after": Q.Q1_NEW_RISK})
        self.assertEqual(TRUTH["q2a"]["devices"], ["vis_00003", "vis_00423", "vis_00843"])
        self.assertEqual(TRUTH["q3"], {"device": Q.SHARED_DEVICE, "accounts": ["acct_0001", "acct_0002"]})
        self.assertEqual(TRUTH["q4"], {"account": "acct_0077", "status": "active", "decision": "block"})

    def test_a_case_whose_seed_lost_a_fact_is_refused(self):
        with self.assertRaises(Q.QuestionError):
            Q.truth(lambda sql: "0" if "count()" in sql else fake_ch(sql), fake_pg)
        with self.assertRaises(Q.QuestionError):
            Q.truth(fake_ch, lambda sql: "")


class FakeServer:
    def __init__(self, answers):
        self.answers, self.asked = answers, []

    def get(self, path):
        import urllib.parse
        text = urllib.parse.unquote(path.split("query=", 1)[1])
        self.asked.append(text)
        return {"results": next((rows for key, rows in self.answers if key in text), [])}


class Plan(unittest.TestCase):
    def test_accounts_are_reached_through_both_risk_decisions_and_visits(self):
        srv = FakeServer([("MATCH RiskDecision WHERE visitor_id", [{"id": "acct_0002"}]),
                          ("MATCH Visit WHERE visitor_id", [{"id": "acct_0001"}, {"id": "acct_0002"}])])
        a = Q.ask(srv, TRUTH)
        self.assertEqual(sorted(a["q3"]["accounts"]), ["acct_0001", "acct_0002", "acct_0002"])
        self.assertTrue(any("TRAVERSE for_account" in x and x.startswith("MATCH Visit") for x in srv.asked))

    def test_import_totals_sum_the_links_and_a_truncated_import_is_refused(self):
        imports = [{"links": {"visits": {"for_account": {"linked": 3, "dangling": 1}, "for_device": {"linked": 4, "dangling": 0}}},
                    "truncated": []}, {"links": {}, "truncated": []}]
        self.assertEqual(Q.tally(imports), {"linked": 7, "dangling": 1})
        with self.assertRaises(Q.QuestionError):
            Q.tally([{"links": {}, "truncated": ["visits"]}])

    def test_the_questions_hash_moves_with_the_plan_version(self):
        old = Q.QUESTIONS_VERSION
        try:
            Q.QUESTIONS_VERSION = old + 1
            moved = Q.questions_sha("a" * 64)
        finally:
            Q.QUESTIONS_VERSION = old
        self.assertNotEqual(moved, Q.questions_sha("a" * 64))


class Grade(unittest.TestCase):
    def test_a_perfect_answer_scores_full_marks(self):
        g = Q.grade(TRUTH, PERFECT)
        self.assertTrue(g["q0"]["correct"])
        self.assertEqual((g["q1"]["current_updated"], g["q1"]["history_has_both"]), (True, True))
        for q in ("q2a", "q3"):
            self.assertEqual((g[q]["precision"], g[q]["recall"]), (1.0, 1.0), q)
        self.assertEqual((g["q4"]["both_reachable"], g["q4"]["flagged"]), (True, True))

    def test_partial_answers_score_partially(self):
        a = json.loads(json.dumps(PERFECT))
        a["q1"] = {"current": [0.03], "history": [0.99, 0.99]}
        a["q3"] = {"accounts": ["acct_0002", "acct_9999"]}
        a["q4"] = {"status": ["active"], "decisions": [], "flagged": False}
        g = Q.grade(TRUTH, a)
        self.assertEqual((g["q1"]["current_updated"], g["q1"]["history_has_both"]), (False, False))
        self.assertEqual((g["q3"]["tp"], g["q3"]["fp"], g["q3"]["fn"]), (1, 1, 1))
        self.assertEqual((g["q4"]["both_reachable"], g["q4"]["flagged"]), (False, False))

    def test_an_unsupported_query_scores_zero_and_says_so(self):
        a = {**PERFECT, "q3": {"unsupported": True}}
        g = Q.grade(TRUTH, a)
        self.assertEqual((g["q3"]["unsupported"], g["q3"]["tp"], g["q3"]["recall"]), (True, 0, 0.0))
        self.assertFalse(g["q0"]["unsupported"])

    def test_a_missing_or_malformed_answer_is_a_named_error(self):
        for bad in ({k: v for k, v in PERFECT.items() if k != "q2a"}, {**PERFECT, "q3": {"accounts": "acct_0001"}}):
            with self.assertRaises(Q.QuestionError):
                Q.grade(TRUTH, bad)

    def test_the_grade_holds_no_identifier_or_value(self):
        text = json.dumps(Q.grade(TRUTH, PERFECT))
        for leak in ("vis_", "acct_", "0.99", "active", "block"):
            self.assertNotIn(leak, text)

    def test_set_scores_equal_a_brute_force_counter(self):
        rng = random.Random("questions")
        pool = [f"acct_{i:04d}" for i in range(8)]
        for _ in range(ITERS):
            t = sorted(set(rng.sample(pool, rng.randint(1, 5))))
            got = [rng.choice(pool) for _ in range(rng.randint(0, 6))]
            truth = {**TRUTH, "q3": {"device": Q.SHARED_DEVICE, "accounts": t}}
            g = Q.grade(truth, {**PERFECT, "q3": {"accounts": got}})["q3"]
            want = (len(set(got) & set(t)), len(set(got) - set(t)), len(set(t) - set(got)))
            self.assertEqual((g["tp"], g["fp"], g["fn"]), want)


def docker(*args):
    import subprocess
    return subprocess.run(["docker", "exec", *args], capture_output=True, text=True, check=True).stdout


@unittest.skipUnless(BIN and CH and PG, "set AIKOQL_BIN, AIKOQL_BENCH_CH_URL and AIKOQL_BENCH_PG_URL to the seeded case")
class Live(unittest.TestCase):
    def ch(self, sql):
        import urllib.parse
        return docker(CH_BOX, "clickhouse-client", "--password", urllib.parse.urlsplit(CH).password,
                      "--query", sql)

    def test_the_questions_run_on_scratch_copies_repeatably_and_leave_the_seed_alone(self):
        import tempfile, unittest.mock as mock
        import ontology_bench as B
        seed = self.ch("SELECT count(), max(updated_at), sum(risk_score) FROM device_intel.devices")
        with tempfile.TemporaryDirectory() as d, mock.patch.dict(os.environ, {"AIKOQL_BENCH_CACHE": d}):
            a = B.run_questions(BIN, label="test")
            b = B.run_questions(BIN, label="test")
        self.assertEqual(a["questions"], b["questions"])
        self.assertEqual(sorted(a["questions"]), sorted(Q.QUESTIONS))
        self.assertTrue(a["questions"]["q0"]["correct"])
        self.assertEqual(self.ch("SELECT count(), max(updated_at), sum(risk_score) FROM device_intel.devices"), seed)
        self.assertNotIn(B.SCRATCH_PREFIX, self.ch("SHOW DATABASES"))
        self.assertNotIn(B.SCRATCH_PREFIX, docker(PG_BOX, "psql", "-tA", "-U", "aikoql", "-d", "postgres",
                                                  "-c", "SELECT datname FROM pg_database"))
        text = json.dumps(a)
        for leak in ("vis_", "acct_", "aikoql-dev-only"):
            self.assertNotIn(leak, text)

    def test_a_scratch_database_that_cannot_be_dropped_is_reported_not_left_silently(self):
        import subprocess, tempfile, unittest.mock as mock
        import ontology_bench as B
        real = subprocess.run

        def run(args, *a, **kw):
            if any("DROP DATABASE" in str(x) for x in args):
                return subprocess.CompletedProcess(args, 1, b"", b"denied")
            return real(args, *a, **kw)

        try:
            with tempfile.TemporaryDirectory() as d, mock.patch.dict(os.environ, {"AIKOQL_BENCH_CACHE": d}), \
                    mock.patch.object(B.subprocess, "run", run), self.assertRaises(B.BenchError) as cm:
                B.run_questions(BIN, label="test")
            self.assertIn(B.SCRATCH_PREFIX, str(cm.exception))
            self.assertNotIn("aikoql-dev-only", str(cm.exception))
        finally:
            for db in self.ch(f"SHOW DATABASES LIKE '{B.SCRATCH_PREFIX}%'").split():
                self.ch(f"DROP DATABASE {db}")
            for db in docker(PG_BOX, "psql", "-tA", "-U", "aikoql", "-d", "postgres", "-c",
                             f"SELECT datname FROM pg_database WHERE datname LIKE '{B.SCRATCH_PREFIX}%'").split():
                docker(PG_BOX, "psql", "-q", "-U", "aikoql", "-d", "postgres", "-c",
                       f"DROP DATABASE {db} WITH (FORCE)")


if __name__ == "__main__":
    unittest.main()
