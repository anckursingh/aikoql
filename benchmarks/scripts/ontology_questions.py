#!/usr/bin/env python3
"""The device-intelligence questions (scripts/case-device-intelligence) as a scored benchmark.

truth(ch, pg)    every answer computed by SQL on the seeded data (ch and pg run one query and return its text
                 output); never from the server. A seed that lost a fact the questions rely on is refused.
ask(srv, truth)  a fixed query plan against a running server that has published and imported the case.
grade(t, a)      per question: q0 the one device is found; q1 the re-imported change is current and history keeps
                 both values; q2a and q3 precision and recall on a set; q4 whether both sides of the conflict are
                 reachable through links, and whether anything flags it (which side wins is not scored). A query the
                 server refuses (4xx) is "unsupported" and scores zero. The grade holds only booleans and counts.
"""
import hashlib, urllib.error, urllib.parse

Q0_DEVICE = "vis_00003"
SHARED_DEVICE = "vis_00007"
Q1_NEW_RISK = 0.99
QUESTIONS = ("q0", "q1", "q2a", "q3", "q4")
# Bump when a question, its query plan or its grading changes: the hash moves, so old results never mix in.
QUESTIONS_VERSION = 1
# The case seeds 200k bulk visits; the scratch copy seeds this many so a debug server imports them in minutes. The
# truth is computed on the same copy, and the shared device's own visits are seeded apart, so no answer changes kind.
SCRATCH_VISITS = 20_000


class QuestionError(Exception):
    pass


def _lines(text):
    return [x for x in (l.strip() for l in text.splitlines()) if x]


def _one(text, what):
    got = _lines(text)
    if len(got) != 1:
        raise QuestionError(f"the seed has no single {what}")
    return got[0]


def truth(ch, pg):
    for device in (Q0_DEVICE, SHARED_DEVICE):
        if _one(ch(f"SELECT count() FROM devices WHERE visitor_id = '{device}'"), f"count for {device}") == "0":
            raise QuestionError(f"the seed has no device {device}")
    before = round(float(_one(ch(f"SELECT risk_score FROM devices FINAL WHERE visitor_id = '{Q0_DEVICE}'"),
                              "risk score")), 4)
    fh = _one(ch(f"SELECT fingerprint_hash FROM devices FINAL WHERE visitor_id = '{Q0_DEVICE}'"), "fingerprint")
    same = sorted(set(_lines(ch(f"SELECT DISTINCT visitor_id FROM devices FINAL WHERE fingerprint_hash = '{fh}'"))))
    shared = sorted(set(_lines(ch(f"SELECT account_id FROM visits WHERE visitor_id = '{SHARED_DEVICE}' UNION DISTINCT "
                                  f"SELECT account_id FROM risk_decisions WHERE visitor_id = '{SHARED_DEVICE}'"))))
    blocked = sorted(set(_lines(ch("SELECT DISTINCT account_id FROM risk_decisions WHERE decision = 'block'"))))
    if not (same and shared and blocked):
        raise QuestionError("the seed lost the fingerprint, shared-device or block facts")
    ids = ", ".join(f"'{a}'" for a in blocked)
    active = _lines(pg(f"SELECT id FROM accounts WHERE status = 'active' AND id IN ({ids}) ORDER BY id"))
    if not active:
        raise QuestionError("the seed has no active account the risk engine blocks")
    return {"q0": {"device": Q0_DEVICE},
            "q1": {"device": Q0_DEVICE, "before": before, "after": Q1_NEW_RISK},
            "q2a": {"device": Q0_DEVICE, "fingerprint": fh, "devices": same},
            "q3": {"device": SHARED_DEVICE, "accounts": shared},
            "q4": {"account": active[0], "status": "active", "decision": "block"}}


def questions_sha(case_sha):
    return hashlib.sha256(f"{case_sha}\nquestions={QUESTIONS_VERSION}\nvisits={SCRATCH_VISITS}".encode()).hexdigest()


def tally(imports):
    """Linked and dangling totals over import responses (counts only); a truncated import is refused, since its
    missing rows would read as wrong answers."""
    linked = dangling = 0
    for r in imports:
        if r.get("truncated"):
            raise QuestionError(f"an import was truncated: {len(r['truncated'])} container(s)")
        for links in r.get("links", {}).values():
            for n in links.values():
                linked, dangling = linked + n.get("linked", 0), dangling + n.get("dangling", 0)
    return {"linked": linked, "dangling": dangling}


def _list(a, field, q):
    v = a.get(field)
    if not isinstance(v, list):
        raise QuestionError(f"answer {q}.{field} must be a list")
    return v


def _sets(want, got):
    want, got = set(want), set(got)
    tp, fp, fn = len(want & got), len(got - want), len(want - got)
    p = tp / (tp + fp) if tp + fp else None
    r = tp / (tp + fn) if tp + fn else None
    return {"tp": tp, "fp": fp, "fn": fn, "precision": p, "recall": r}


def grade(t, answers):
    out = {}
    for q in QUESTIONS:
        a = answers.get(q)
        if not isinstance(a, dict):
            raise QuestionError(f"no answer for {q}")
        u = bool(a.get("unsupported"))
        if q == "q0":
            out[q] = {"correct": not u and _list(a, "devices", q) == [t[q]["device"]]}
        elif q == "q1":
            r4 = lambda xs: [round(float(x), 4) for x in xs]
            cur, hist = ([], []) if u else (r4(_list(a, "current", q)), r4(_list(a, "history", q)))
            out[q] = {"current_updated": cur == [t[q]["after"]],
                      "history_has_both": t[q]["before"] in hist and t[q]["after"] in hist}
        elif q in ("q2a", "q3"):
            field = "devices" if q == "q2a" else "accounts"
            out[q] = _sets(t[q][field], [] if u else _list(a, field, q))  # truth sets are never empty
        else:
            reach = not u and t[q]["status"] in _list(a, "status", q) and t[q]["decision"] in _list(a, "decisions", q)
            out[q] = {"both_reachable": reach, "flagged": not u and a.get("flagged") is True}
        out[q]["unsupported"] = u
    return out


# ---- the fixed query plan ----------------------------------------------------------------------------------------

def _query(srv, text):
    """Result rows, or None when the server refuses the query (4xx): unsupported, not a harness failure."""
    try:
        return srv.get("/api/aikoql?query=" + urllib.parse.quote(text)).get("results", [])
    except urllib.error.HTTPError as e:
        e.close()
        if 400 <= e.code < 500 and e.code != 429:
            return None
        raise


def _props(rows, field):
    return [r.get("properties", r).get(field) for r in rows]


def _flagged(rows):
    """Any field named for a conflict on a returned row or its properties."""
    keys = [k for r in rows for k in [*r, *r.get("properties", {})]]
    return any(w in k.lower() for k in keys for w in ("conflict", "contradict"))


def ask(srv, t):
    """The questions, asked the way a user of the query language would; the inputs come from the truth."""
    def plan(*queries, build):
        rows = [_query(srv, x) for x in queries]
        return {"unsupported": True} if any(r is None for r in rows) else build(*rows)

    d, fh, acct = t["q0"]["device"], t["q2a"]["fingerprint"], t["q4"]["account"]
    return {
        "q0": plan(f'MATCH Device WHERE visitor_id == "{d}" RETURN *',
                   build=lambda r: {"devices": _props(r, "visitor_id")}),
        "q1": plan(f'MATCH Device WHERE visitor_id == "{d}" RETURN *',
                   f'MATCH Device WHERE visitor_id == "{d}" HISTORICAL RETURN *',
                   build=lambda now, hist: {"current": _props(now, "risk_score"), "history": _props(hist, "risk_score")}),
        "q2a": plan(f'MATCH Device WHERE fingerprint_hash == "{fh}" RETURN *',
                    build=lambda r: {"devices": _props(r, "visitor_id")}),
        "q3": plan(f'MATCH RiskDecision WHERE visitor_id == "{t["q3"]["device"]}" TRAVERSE for_account RETURN id',
                   f'MATCH Visit WHERE visitor_id == "{t["q3"]["device"]}" TRAVERSE for_account RETURN id',
                   build=lambda dec, vis: {"accounts": _props(dec, "id") + _props(vis, "id")}),
        "q4": plan(f'MATCH RiskDecision WHERE account_id == "{acct}" RETURN *',
                   f'MATCH RiskDecision WHERE account_id == "{acct}" TRAVERSE for_account RETURN status',
                   build=lambda dec, acc: {"decisions": _props(dec, "decision"), "status": _props(acc, "status"),
                                           "flagged": _flagged(dec + acc)}),
    }
