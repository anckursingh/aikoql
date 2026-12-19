"""The §16 pin: the cross-language golden corpus spec exists at
sdk-fuzz-corpus/corpus.json and this SDK's column holds for every case.

Removing a case id is a detected coverage loss; a column mismatch is a
wire-behavior drift (or an undocumented divergence — document it in the
spec's note and re-stamp). Where a real primitive exists the pin calls it
(_parse_version, McpError.from_response, _stream_notify); the request
verdicts are restated inline at the exact source lines, because the real
code reads sockets (_recv_response).
"""

import importlib.util
import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[4]
_MODULE = ROOT / "crates" / "sdk" / "python" / "python" / "aikoql" / "mcp_client.py"

# `import aikoql` resolves to the INSTALLED site-packages snapshot (the
# package __init__ pulls the compiled Rust extension), which would pin the
# installed snapshot instead of this repo's source — a repo drift would
# never redden the pin. Load the source file directly instead: it is
# stdlib-only (json/socket/time/uuid/typing), so the file import is viable.
_spec = importlib.util.spec_from_file_location("aikoql_mcp_client_under_test", _MODULE)
_mcp = importlib.util.module_from_spec(_spec)
sys.modules[_spec.name] = _mcp
_spec.loader.exec_module(_mcp)
McpError = _mcp.McpError
_parse_version = _mcp._parse_version
_stream_notify = _mcp._stream_notify
_decode_tool_envelope = _mcp.decode_tool_envelope
_decode_session_identity = _mcp.decode_session_identity
_decode_tools_page = _mcp.decode_tools_page
decode_schema_profile = _mcp.decode_schema_profile
_decode_stream_chunk = _mcp.decode_stream_chunk
_query_params = _mcp.QueryParams
_query_mode = _mcp.QueryMode
_build_query_args = _mcp.build_query_args
_missing_tools = _mcp.missing_tools
_parse_frame = _mcp.parse_frame
_source_args = _mcp.source_args

CORPUS = ROOT / "sdk-fuzz-corpus" / "corpus.json"

CASE_IDS = [
    "corp-b01", "corp-b02", "corp-b03", "corp-b04", "corp-b05", "corp-b06",
    "corp-b07", "corp-b08", "corp-b09", "corp-b10", "corp-c01", "corp-c02",
    "corp-c03", "corp-c04", "corp-d01", "corp-d02", "corp-d03", "corp-d04",
    "corp-d05", "corp-d06", "corp-d07", "corp-d08", "corp-d09", "corp-d10",
    "corp-e01", "corp-e02", "corp-e03", "corp-e04", "corp-e05", "corp-e06",
    "corp-f01", "corp-f02", "corp-f03", "corp-i01", "corp-i02", "corp-i03",
    "corp-i04", "corp-i05", "corp-i06", "corp-i07", "corp-i08", "corp-k01",
    "corp-k02", "corp-k03", "corp-k04", "corp-k05", "corp-k06", "corp-k07",
    "corp-k08", "corp-k09", "corp-k10", "corp-k11", "corp-k12", "corp-k13",
    "corp-k14", "corp-k15", "corp-k16", "corp-k17", "corp-k18", "corp-k19",
    "corp-k20", "corp-k21", "corp-k22", "corp-k23", "corp-k24", "corp-k25",
    "corp-k26", "corp-k27", "corp-k28", "corp-k29", "corp-k30", "corp-k31",
    "corp-k32", "corp-n01", "corp-p01", "corp-p02", "corp-p03", "corp-p04",
    "corp-p05", "corp-p06", "corp-p07", "corp-p08", "corp-p09", "corp-p10",
    "corp-p11", "corp-p12", "corp-p13", "corp-p14", "corp-p15", "corp-p16",
    "corp-p17", "corp-q01", "corp-q02", "corp-q03", "corp-q04", "corp-q05",
    "corp-q06", "corp-q07", "corp-q08", "corp-q09", "corp-q10", "corp-q11",
    "corp-q12", "corp-r01", "corp-r02", "corp-s01", "corp-s02", "corp-s03",
    "corp-t01", "corp-t02", "corp-t03", "corp-t04", "corp-t05", "corp-t06",
    "corp-t07", "corp-t08", "corp-t09", "corp-t10", "corp-t11", "corp-t12",
    "corp-t13", "corp-t14", "corp-t15", "corp-t16", "corp-t17", "corp-t18",
    "corp-t19", "corp-t20", "corp-t21", "corp-t22", "corp-t23", "corp-t24",
    "corp-t25", "corp-t26", "corp-t27", "corp-t28", "corp-t29", "corp-t30",
    "corp-t31", "corp-t32", "corp-t33", "corp-t34", "corp-t35", "corp-t36",
    "corp-v01", "corp-v02", "corp-v03", "corp-v04", "corp-v05", "corp-w01",
    "corp-w02", "corp-w03", "corp-w04", "corp-w05", "corp-w06", "corp-w07",
    "corp-w08", "corp-w09", "corp-w10", "corp-w11", "corp-w12",
    "corp-g01", "corp-g02", "corp-g03", "corp-g04", "corp-g05", "corp-g06",
    "corp-g07", "corp-g08", "corp-g09", "corp-g10", "corp-g11", "corp-g12",
    "corp-g13", "corp-g14", "corp-g15", "corp-g16", "corp-g17", "corp-g18",
    "corp-g19",
]
SURFACES = ["version", "rpc_error", "response_id", "nonfinite", "notify", "correlation",
            "tool_envelope", "rpc_codes", "identity",
            "tools_page", "preflight", "schema_profile", "query_args", "stream_rows", "source_args"]


def _load():
    if not CORPUS.is_file():
        raise AssertionError(
            "the §16 corpus is absent "
            f"({CORPUS.relative_to(ROOT)}): the D-16 golden-corpus slice is missing"
        )
    return json.loads(CORPUS.read_text(encoding="utf-8"))


def _classify(surface, inp):
    if surface == "version":
        return list(_parse_version(inp))
    if surface == "rpc_error":
        frame = _parse_frame(inp)
        err = frame.get("error")
        # McpError.from_response (mcp_client.py) — the real error renderer.
        e = McpError.from_rpc_error(err)
        return {"code": e.code, "message": e.message}
    if surface == "tools_page":
        try:
            tools, nxt = _decode_tools_page(_parse_frame(inp))
        except McpError:
            return "malformed"
        return {"names": [t["name"] for t in tools], "next": nxt,
                "schemas": [t["inputSchema"] for t in tools]}
    if surface == "source_args":
        # source_args (mcp_client.py) — what the typed source_* methods send
        try:
            tool, args = _source_args(inp["op"], inp["fields"])
        except McpError as e:
            return {"error": e.code}
        return {"tool": tool, "arguments": args}
    if surface == "preflight":
        return _missing_tools([{"name": n} for n in inp["listed"]], inp["required"])
    if surface == "identity":
        # decode_session_identity (mcp_client.py) — what McpClient.identity() returns
        return _decode_session_identity(_parse_frame(inp))
    if surface == "rpc_codes":
        # McpError.from_rpc_error (mcp_client.py) — what _rpc raises; a null error is no error
        frame = _parse_frame(inp)
        if frame.get("error") is None:
            return "reject"
        e = McpError.from_rpc_error(frame["error"])
        return {"code": e.code, "rpc_code": e.rpc_code}
    if surface in ("response_id", "nonfinite"):
        try:
            frame = _parse_frame(inp)
            rid = frame.get("id")
        except AttributeError:
            # corp-n01: the bare 1e999 token parses to float inf; the real
            # _recv_response's frame.get raises and the error escapes the
            # loop — classification is undefined.
            return "unclassified"
        # _recv_response's verdict, restated (mcp_client.py ~:240-258, want=1).
        if rid is None:
            return "skip"
        if not isinstance(rid, int):
            return "protocol"  # "response id ... is not an integer"
        if rid < 1:
            return "skip"
        if rid > 1:
            return "protocol"
        return "match"
    if surface == "notify":
        frame = _parse_frame(inp)
        # The real primitive: _stream_notify (mcp_client.py) — the same
        # verdict the aikoql_stream loop runs; python yields the raw params
        # dict as-is.
        p = _stream_notify(frame, "s1")
        if p is None:
            return {"verdict": "skip", "pair": None}
        return {"verdict": "yield", "pair": p}
    if surface == "correlation":
        want, got = inp["want"], inp["got"]
        # The correlation contract (aikoql.py): skip on smaller, protocol on
        # larger, match on equal.
        if got < want:
            return "skip"
        if got > want:
            return "protocol"
        return "match"
    if surface == "tool_envelope":
        # decode_tool_envelope (mcp_client.py) — the real tools/call decoder
        try:
            data = _decode_tool_envelope(_parse_frame(inp))
        except McpError as e:
            return {"verdict": "error", "code": e.code, "raw": e.raw}
        except ValueError:
            # malformed is a ValueError (json.JSONDecodeError for a non-JSON success); any other
            # exception is a crash and fails the pin
            return {"verdict": "malformed"}
        return {"verdict": "ok", "data": data}
    if surface == "stream_rows":
        try:
            ch = _decode_stream_chunk(inp)
        except McpError:
            return "error"
        out = {"stream_id": ch.stream_id, "chunk": ch.chunk, "done": ch.done,
               "rows": len(ch.results)}
        if ch.total_chunks is not None:
            out["total_chunks"] = ch.total_chunks
        return out
    if surface == "query_args":
        try:
            p = _query_params(**inp) if isinstance(inp, dict) else None
            if p is None:
                return "error"
            if p.mode is not None:
                mode = _query_mode(p.mode) if isinstance(p.mode, str) else None
                if mode is None:
                    return "error"
                p.mode = mode
            return _build_query_args(p)
        except (McpError, ValueError, TypeError):
            return "error"
    if surface == "schema_profile":
        try:
            p = decode_schema_profile(inp)
        except McpError:
            return "error"
        return {"types": p.types,
                "type_info": {k: {"count": v.count} for k, v in p.type_info.items()},
                "total_types": p.total_types}
    raise AssertionError(f"unknown surface {surface}")


def test_corpus_pin():
    spec = _load()
    cases = spec["cases"]
    by_id = {c["id"]: c for c in cases}
    for cid in CASE_IDS:
        assert cid in by_id, f"case {cid} is gone from the §16 corpus — a removed case is a coverage loss"
    have_surfaces = {c["surface"] for c in cases}
    for s in SURFACES:
        assert s in have_surfaces, f"surface {s} has no cases in the §16 corpus"
    for c in cases:
        assert "python" in c["expected"], f"case {c['id']} has no python column in the §16 corpus"
        got = _classify(c["surface"], c["input"])
        want = c["expected"]["python"]
        assert got == want, (
            f"case {c['id']} ({c['surface']}): python column drift — "
            f"got {got!r}, want {want!r}"
        )


def test_source_args_seeded_fuzz():
    """AIKOQL-001: source_args either refuses INVALID_ARGUMENT without repeating the connection,
    or sends source_<op> with a reference connection and no typed key from options."""
    import random
    r = random.Random(1)
    ops = ["register", "update", "remove", "list", "drop", ""]
    conns = ["", "env:X", "file:/s/x", "postgres://u:SECRETCANARY@h/x", "password=SECRETCANARY",
             " env:X", "ENV:X", "env:", "SECRETCANARY", None, 7]
    for _ in range(5000):
        op = r.choice(ops)
        fields = {"name": r.choice(["", "crm", None]), "kind": r.choice(["", "sqlite"]),
                  "connection": r.choice(conns), "tenant": r.choice([None, "acme"])}
        if r.random() < 0.3:
            fields["options"] = {r.choice(["sample_limit", "connection", "name", "x"]): r.randrange(9)}
        try:
            tool, args = _source_args(op, fields)
        except McpError as e:
            assert e.code == "INVALID_ARGUMENT" and "SECRETCANARY" not in str(e) + e.message, (op, fields)
            continue
        assert tool == f"source_{op}"
        c = args.get("connection")
        assert c is None or c.startswith(("env:", "file:")), (op, c)
        assert not set(fields.get("options") or {}) & set(_mcp._SOURCE_TYPED)
