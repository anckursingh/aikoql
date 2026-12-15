"""PR 14 red-team attacks (SDK-01/04/05/06/09/10/11).

These assert the shared contracts in docs/DATABASE-API.md,
docs/version-compatibility.md and docs/error-codes.md. A failing test
records a defect with the observed behavior in its message; nothing is
fixed here.
"""

import json
import math
import pathlib
import socket
import sys
import threading
import time

import pytest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[1] / "python"))

import aikoql  # noqa: E402
from aikoql import Pool  # noqa: E402
from aikoql.mcp_client import (  # noqa: E402
    McpError,
    McpClient,
    QueryMode,
    QueryParams,
    decode_schema_profile,
    decode_stream_chunk,
    decode_tool_envelope,
)

VALID_SCHEMA = {
    "name": "aikoql",
    "description": "query",
    "inputSchema": {
        "type": "object",
        "properties": {
            "query": {"type": "string"},
            "mode": {"type": "string", "enum": ["semantic", "raw"]},
            "explain": {"type": "boolean"},
        },
    },
}


def _line(obj):
    return (json.dumps(obj) + "\n").encode()


def _ok_tool(rid, data):
    text = json.dumps(data)
    return _line({"jsonrpc": "2.0", "id": rid,
                  "result": {"content": [{"type": "text", "text": text}], "isError": False}})


def _init(req):
    return [_line({"jsonrpc": "2.0", "id": req["id"],
                   "result": {"serverInfo": {"version": "0.5.2"}}})]


class WireServer:
    """One-connection scripted server. respond(req) returns a list of
    actions: bytes/str (sent as-is), (bytes/str, delay_s), or "CLOSE".
    After the actions the connection is held open (like a stalled server)."""

    def __init__(self, respond):
        self.respond = respond
        self.methods = []
        self.requests = []
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self.sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.sock.bind(("127.0.0.1", 0))
        self.sock.listen(1)
        self.port = self.sock.getsockname()[1]
        self.conn = None
        self.thread = threading.Thread(target=self._run, daemon=True)

    def _run(self):
        conn, _ = self.sock.accept()
        self.conn = conn
        try:
            for line in conn.makefile("rb"):
                if not line.strip():
                    continue
                req = json.loads(line)
                self.methods.append(req.get("method"))
                self.requests.append(req)
                close = False
                for action in self.respond(req):
                    if action == "CLOSE":
                        close = True
                        break
                    if isinstance(action, tuple):
                        data, delay = action
                    else:
                        data, delay = action, 0
                    if delay:
                        time.sleep(delay)
                    if isinstance(data, str):
                        data = data.encode()
                    conn.sendall(data)
                if close:
                    break
        except Exception:
            pass
        finally:
            try:
                conn.close()
            except Exception:
                pass

    def __enter__(self):
        self.thread.start()
        return self

    def __exit__(self, *a):
        try:
            if self.conn is not None:
                self.conn.close()
        except Exception:
            pass
        try:
            self.sock.close()
        except Exception:
            pass
        self.thread.join(timeout=1)


def _query_case(schema, params, tools_error=None, list_response=None, timeout=1.0):
    """Run client.query(params) against a scripted server; returns
    (exception-or-None, methods-after-initialize)."""
    def respond(req):
        m = req.get("method")
        if m == "initialize":
            return _init(req)
        if m == "tools/list":
            if tools_error is not None:
                return [_line({"jsonrpc": "2.0", "id": req["id"], "error": tools_error})]
            if list_response is not None:
                return [_line({"jsonrpc": "2.0", "id": req["id"], "result": list_response})]
            tools = [] if schema is None else [schema]
            return [_line({"jsonrpc": "2.0", "id": req["id"], "result": {"tools": tools}})]
        return [_ok_tool(req["id"], {"results": []})]

    with WireServer(respond) as srv:
        c = McpClient("127.0.0.1", srv.port).connect(timeout=timeout)
        try:
            c.initialize()
            try:
                c.query(params)
                exc = None
            except Exception as e:  # noqa: BLE001 — record the real type
                exc = e
            return exc, [x for x in srv.methods if x != "initialize"]
        finally:
            c.close()


def _rows_case(params, stream_respond=None, timeout=0.6, schema=VALID_SCHEMA):
    """Run list(client.query_rows(params)); returns (rows, exception-or-None, methods)."""
    def respond(req):
        m = req.get("method")
        if m == "initialize":
            return _init(req)
        if m == "tools/list":
            tools = [] if schema is None else [schema]
            return [_line({"jsonrpc": "2.0", "id": req["id"], "result": {"tools": tools}})]
        if m == "aikoql/stream":
            if stream_respond is not None:
                return stream_respond(req)
            return [_line({"jsonrpc": "2.0", "id": req["id"],
                           "result": {"stream_id": "s", "chunk": 0, "total_chunks": 0, "results": []}})]
        return [_ok_tool(req["id"], {"results": []})]

    with WireServer(respond) as srv:
        c = McpClient("127.0.0.1", srv.port).connect(timeout=timeout)
        try:
            c.initialize()
            rows = []
            try:
                for row in c.query_rows(params):
                    rows.append(row)
                exc = None
            except Exception as e:  # noqa: BLE001
                exc = e
            return rows, exc, [x for x in srv.methods if x != "initialize"]
        finally:
            c.close()


def _assert_invalid_argument(exc, context):
    assert isinstance(exc, McpError), f"{context}: want McpError INVALID_ARGUMENT, got {type(exc).__name__}: {exc!r}"
    assert exc.code == "INVALID_ARGUMENT", f"{context}: want INVALID_ARGUMENT, got {exc.code}: {exc}"


# ---- Surface 1: pool constructors -------------------------------------

def test_redteam_pool_invalid_configs():
    def valid_factory():
        raise AssertionError("a validated constructor must not dial")

    for bad in [None, "x", 42]:
        with pytest.raises(McpError) as e:
            Pool(bad)
        assert e.value.code == "INVALID_ARGUMENT", e.value
    for kwargs in [
        {"max_connections": 0},
        {"max_connections": -3},
        {"max_connections": True},
        {"min_idle": -1},
        {"min_idle": 11},
        {"max_connections": 2, "min_idle": 3},
        {"acquire_timeout": -1.0},
        {"idle_timeout": -0.1},
        {"max_lifetime": float("nan")},
        {"health_check_interval": float("inf")},
    ]:
        with pytest.raises(McpError) as e:
            Pool(valid_factory, **kwargs)
        assert e.value.code == "INVALID_ARGUMENT", kwargs
    p = Pool(valid_factory)
    assert p.stats() == {"total": 0, "idle": 0}
    p.close()


def test_redteam_pool_nonfinite_bounds():
    accepted = []
    for kwargs in [
        {"max_connections": float("nan")},
        {"max_connections": float("inf")},
        {"min_idle": float("nan")},
        {"max_connections": 2.5},
        {"max_connections": 2, "min_idle": 1.5},
    ]:
        try:
            p = Pool(lambda: None, **kwargs)
            accepted.append((kwargs, p.stats()))
            p.close()
        except McpError as e:
            assert e.code == "INVALID_ARGUMENT", (kwargs, e)
    assert not accepted, f"Pool accepted non-finite/fractional bounds: {accepted}"


# ---- Surface 2: typed query -------------------------------------------

def test_redteam_query_validation_before_probe():
    cases = [
        ("empty query with mode", QueryParams(query="", mode=QueryMode.RAW)),
        ("empty query with explain", QueryParams(query="", explain=True)),
        ("invalid mode string", QueryParams(query="q", mode="SEMANTIC")),
        ("invalid mode number", QueryParams(query="q", mode=1)),
        ("non-object params with mode", QueryParams(query="q", params=[1, 2], mode=QueryMode.RAW)),
        ("non-bool explain with mode", QueryParams(query="q", mode=QueryMode.RAW, explain="yes")),
        ("non-bool explain alone", QueryParams(query="q", explain="yes")),
        ("non-string query with mode", QueryParams(query=123, mode=QueryMode.RAW)),
    ]
    failures = []
    for name, p in cases:
        exc, methods = _query_case(VALID_SCHEMA, p)
        if not (isinstance(exc, McpError) and exc.code == "INVALID_ARGUMENT"):
            failures.append(f"{name}: want McpError INVALID_ARGUMENT, got {type(exc).__name__}: {exc!r}; wire={methods}")
        elif methods:
            failures.append(f"{name}: invalid args made wire calls {methods}")
    old_schema = {"name": "aikoql", "description": "query",
                  "inputSchema": {"type": "object", "properties": {"query": {"type": "string"}}}}
    exc, methods = _query_case(old_schema, QueryParams(query="", mode=QueryMode.RAW))
    if not (isinstance(exc, McpError) and exc.code == "INVALID_ARGUMENT"):
        failures.append(f"old server empty query+mode: want INVALID_ARGUMENT before probe, got {type(exc).__name__}: {exc!r}; wire={methods}")
    assert not failures, "\n".join(failures)


def test_redteam_query_non_queryparams():
    failures = []
    for call in [
        ("query(None)", lambda c: c.query(None)),
        ("query(dict)", lambda c: c.query({"query": "q"})),
        ("query_rows(None)", lambda c: list(c.query_rows(None))),
        ("query_rows(dict)", lambda c: list(c.query_rows({"query": "q"}))),
    ]:
        name, fn = call
        def respond(req):
            if req.get("method") == "initialize":
                return _init(req)
            return [_ok_tool(req["id"], {"results": []})]
        with WireServer(respond) as srv:
            c = McpClient("127.0.0.1", srv.port).connect(timeout=1.0)
            try:
                c.initialize()
                try:
                    fn(c)
                    exc = None
                except Exception as e:  # noqa: BLE001
                    exc = e
                if not (isinstance(exc, McpError) and exc.code == "INVALID_ARGUMENT"):
                    failures.append(f"{name}: want McpError INVALID_ARGUMENT, got {type(exc).__name__}: {exc!r}")
            finally:
                c.close()
    assert not failures, "\n".join(failures)


def test_redteam_query_options_schema_strictness():
    def schema(props):
        return {"name": "aikoql", "description": "query",
                "inputSchema": {"type": "object", "properties": props}}
    failures = []
    cases = [
        ("mode property without enum", schema({"query": {"type": "string"}, "mode": {"type": "string"}}),
         QueryParams(query="q", mode=QueryMode.RAW)),
        ("mode enum excludes raw", schema({"query": {"type": "string"}, "mode": {"type": "string", "enum": ["semantic"]}}),
         QueryParams(query="q", mode=QueryMode.RAW)),
        ("explain property not boolean schema", schema({"query": {"type": "string"}, "explain": {"type": "string"}}),
         QueryParams(query="q", explain=True)),
        ("explain property null", schema({"query": {"type": "string"}, "explain": None}),
         QueryParams(query="q", explain=True)),
        ("properties non-object", schema("nope"), QueryParams(query="q", mode=QueryMode.RAW)),
    ]
    for name, sch, p in cases:
        exc, methods = _query_case(sch, p)
        if not (isinstance(exc, McpError) and exc.code == "VERSION_MISMATCH"):
            failures.append(f"{name}: want VERSION_MISMATCH, got {type(exc).__name__}: {exc!r}; wire={methods}")
        elif "tools/call" in methods:
            failures.append(f"{name}: aikoql called despite schema refusal: {methods}")
    # missing aikoql tool and tools/list -32601 must be VERSION_MISMATCH, no aikoql
    exc, methods = _query_case(None, QueryParams(query="q", mode=QueryMode.RAW))
    if not (isinstance(exc, McpError) and exc.code == "VERSION_MISMATCH") or "tools/call" in methods:
        failures.append(f"aikoql tool absent: got {type(exc).__name__}: {exc!r}; wire={methods}")
    exc, methods = _query_case(VALID_SCHEMA, QueryParams(query="q", mode=QueryMode.RAW),
                               tools_error={"code": -32601, "message": "method not found"})
    if not (isinstance(exc, McpError) and exc.code == "VERSION_MISMATCH") or "tools/call" in methods:
        failures.append(f"tools/list -32601: got {type(exc).__name__}: {exc!r}; wire={methods}")
    assert not failures, "\n".join(failures)


def test_redteam_query_probe_cache_and_plain_query():
    methods = []

    def respond(req):
        methods.append(req.get("method"))
        if req.get("method") == "initialize":
            return _init(req)
        if req.get("method") == "tools/list":
            return [_line({"jsonrpc": "2.0", "id": req["id"], "result": {"tools": [VALID_SCHEMA]}})]
        return [_ok_tool(req["id"], {"results": []})]

    with WireServer(respond) as srv:
        c = McpClient("127.0.0.1", srv.port).connect(timeout=1.0)
        try:
            c.initialize()
            c.query(QueryParams(query="q"))
            assert methods.count("tools/list") == 0, methods
            c.query(QueryParams(query="q", mode=QueryMode.RAW))
            c.query(QueryParams(query="q", explain=True))
            assert methods.count("tools/list") == 1, methods
            assert methods.count("tools/call") == 3, methods
        finally:
            c.close()


def test_redteam_query_identity_fields_unrepresentable():
    captured = {}

    def respond(req):
        if req.get("method") == "initialize":
            return _init(req)
        captured.update(req.get("params", {}).get("arguments", {}))
        return [_ok_tool(req["id"], {"results": []})]

    with WireServer(respond) as srv:
        c = McpClient("127.0.0.1", srv.port).connect(timeout=1.0)
        try:
            c.initialize()
            p = QueryParams(query="q", params={"who": "ada"}, subject="alice")
            p.tenant = "evil"
            p.roles = ["admin"]
            p.agent_id = "spoof"
            c.query(p)
        finally:
            c.close()
    for forbidden in ("tenant", "roles", "agent_id"):
        assert forbidden not in captured, f"forbidden field {forbidden} sent: {captured}"
    assert captured == {"query": "q", "params": {"who": "ada"}, "subject": "alice"}, captured


# ---- Surface 3: typed query rows / streams ----------------------------

def test_redteam_query_rows_validation():
    cases = [
        ("empty query", QueryParams(query="")),
        ("empty query with mode", QueryParams(query="", mode=QueryMode.RAW)),
        ("invalid mode string", QueryParams(query="q", mode="SEMANTIC")),
        ("non-bool explain string", QueryParams(query="q", explain="yes")),
        ("non-bool explain int", QueryParams(query="q", explain=0)),
        ("non-object params", QueryParams(query="q", params=[1, 2])),
        ("wrong-typed subject", QueryParams(query="q", subject=5)),
        ("explain true", QueryParams(query="q", explain=True)),
    ]
    failures = []
    for name, p in cases:
        rows, exc, methods = _rows_case(p)
        ok_err = isinstance(exc, McpError) and exc.code == "INVALID_ARGUMENT"
        if not ok_err:
            failures.append(f"{name}: want McpError INVALID_ARGUMENT, got {type(exc).__name__}: {exc!r}; rows={rows}; wire={methods}")
        elif methods:
            failures.append(f"{name}: invalid args made wire calls {methods}")
    assert not failures, "\n".join(failures)


def test_redteam_query_rows_forwards_options():
    captured = {}

    def stream_respond(req):
        captured.update(req.get("params", {}))
        return [_line({"jsonrpc": "2.0", "id": req["id"],
                       "result": {"stream_id": "s", "chunk": 0, "total_chunks": 0, "results": []}})]

    rows, exc, methods = _rows_case(
        QueryParams(query="q", params={"who": "ada"}, subject="alice", mode=QueryMode.RAW),
        stream_respond=stream_respond)
    assert exc is None, exc
    assert rows == []
    assert captured.get("mode") == "raw" and captured.get("subject") == "alice", captured
    assert captured.get("params") == {"who": "ada"}, captured
    assert methods.count("tools/list") == 1, methods


def test_redteam_decode_stream_chunk_strict():
    ch = decode_stream_chunk({"stream_id": "s", "chunk": 0, "total_chunks": 2,
                              "results": [{"a": 1}], "future": 1})
    assert (ch.stream_id, ch.chunk, ch.done, ch.total_chunks) == ("s", 0, False, 2)
    bad = [
        None, [], "x", 123,
        {"chunk": 0, "total_chunks": 1, "results": []},
        {"stream_id": "", "chunk": 0, "total_chunks": 1, "results": []},
        {"stream_id": 5, "chunk": 0, "total_chunks": 1, "results": []},
        {"stream_id": "s", "chunk": "0", "total_chunks": 1, "results": []},
        {"stream_id": "s", "chunk": -1, "total_chunks": 1, "results": []},
        {"stream_id": "s", "chunk": 1.5, "total_chunks": 1, "results": []},
        {"stream_id": "s", "chunk": True, "total_chunks": 1, "results": []},
        {"stream_id": "s", "chunk": None, "total_chunks": 1, "results": []},
        {"stream_id": "s", "chunk": 0, "total_chunks": 1, "results": None},
        {"stream_id": "s", "chunk": 0, "total_chunks": 1, "results": "x"},
        {"stream_id": "s", "chunk": 0, "total_chunks": 1, "results": {}},
        {"stream_id": "s", "chunk": 0, "done": "yes", "results": []},
        {"stream_id": "s", "chunk": 0, "done": 1, "results": []},
        {"stream_id": "s", "chunk": 0, "done": None, "results": []},
        {"stream_id": "s", "chunk": 0, "total_chunks": -1, "results": []},
        {"stream_id": "s", "chunk": 0, "total_chunks": "2", "results": []},
        {"stream_id": "s", "chunk": 0, "total_chunks": 1.5, "results": []},
        {"stream_id": "s", "chunk": 0, "total_chunks": None, "results": []},
    ]
    accepted = []
    for payload in bad:
        try:
            decode_stream_chunk(payload)
            accepted.append(payload)
        except McpError as e:
            assert e.code == "PROTOCOL_ERROR", (payload, e.code)
    assert not accepted, f"malformed stream frames accepted: {accepted}"


def test_redteam_schema_profile_strict():
    raw = {"types": ["t"], "type_info": {"t": {"count": 2, "future": 1}},
           "total_types": 1, "future": True}
    p = decode_schema_profile(raw)
    assert p.types == ["t"] and p.type_info["t"].count == 2 and p.total_types == 1
    assert p.raw.get("future") is True and p.raw["type_info"]["t"].get("future") == 1
    bad = [
        None, [], "x", 123, {},
        {"types": None},
        {"types": "t"},
        {"types": [1]},
        {"types": [None]},
        {"types": ["t"], "type_info": None},
        {"types": ["t"], "type_info": []},
        {"types": ["t"], "type_info": {"t": None}},
        {"types": ["t"], "type_info": {"t": {"count": "5"}}},
        {"types": ["t"], "type_info": {"t": {"count": 1.5}}},
        {"types": ["t"], "type_info": {"t": {"count": -1}}},
        {"types": ["t"], "type_info": {"t": {"count": None}}},
        {"types": ["t"], "type_info": {"t": {"count": True}}},
        {"types": ["t"], "type_info": {"t": {}}},
        {"types": ["t"], "total_types": "5"},
        {"types": ["t"], "total_types": None},
        {"types": ["t"], "total_types": 1.5},
        {"types": ["t"], "total_types": -1},
        {"types": ["t"], "total_types": True},
    ]
    accepted = []
    for payload in bad:
        try:
            decode_schema_profile(payload)
            accepted.append(payload)
        except McpError as e:
            assert e.code == "INTERNAL", (payload, e.code)
    assert not accepted, f"malformed schema payloads accepted: {accepted}"


def _stream_result(stream_frames, params=None, timeout=0.6):
    p = params or QueryParams(query="q")

    def stream_respond(req):
        out = []
        for item in stream_frames(req):
            out.append(item)
        return out

    return _rows_case(p, stream_respond=stream_respond, timeout=timeout)


def test_redteam_stream_coalesced_and_split_frames():
    def frames(req):
        head = json.dumps({"jsonrpc": "2.0", "id": req["id"],
                           "result": {"stream_id": "s", "chunk": 0, "total_chunks": 2,
                                      "results": [{"a": 1}]}}).encode() + b"\n"
        note = json.dumps({"jsonrpc": "2.0", "method": "notifications/notify",
                           "params": {"stream_id": "s", "chunk": 1, "done": True,
                                      "results": [{"b": 2}]}}).encode() + b"\n"
        # split the head across two writes, coalesce the notify after its tail
        return [(head[:11], 0), (head[11:] + note[:5], 0.02), (note[5:], 0.02)]

    rows, exc, _ = _stream_result(frames, timeout=2.0)
    assert exc is None, exc
    assert [(r.chunk, r.index, r.row) for r in rows] == [(0, 0, {"a": 1}), (1, 0, {"b": 2})]


def test_redteam_stream_empty():
    def frames(req):
        return [_line({"jsonrpc": "2.0", "id": req["id"],
                       "result": {"stream_id": "s", "chunk": 0, "total_chunks": 0, "results": []}})]
    rows, exc, _ = _stream_result(frames)
    assert exc is None and rows == [], (rows, exc)


def test_redteam_stream_head_ordering():
    def nonzero(req):
        return [_line({"jsonrpc": "2.0", "id": req["id"],
                       "result": {"stream_id": "s", "chunk": 5, "total_chunks": 0, "results": [{"a": 1}]}})]

    rows, exc, _ = _stream_result(nonzero)
    assert isinstance(exc, McpError) and exc.code == "PROTOCOL_ERROR", \
        f"head starting at chunk 5 must be PROTOCOL_ERROR, got rows={rows} exc={exc!r}"

    def out_of_order(req):
        return [
            _line({"jsonrpc": "2.0", "id": req["id"],
                   "result": {"stream_id": "s", "chunk": 0, "total_chunks": 2, "results": []}}),
            _line({"jsonrpc": "2.0", "method": "notifications/notify",
                   "params": {"stream_id": "s", "chunk": 2, "done": True, "results": []}}),
        ]

    rows, exc, _ = _stream_result(out_of_order)
    assert isinstance(exc, McpError) and exc.code == "PROTOCOL_ERROR", \
        f"chunk 0 then 2 must be PROTOCOL_ERROR, got rows={rows} exc={exc!r}"


def test_redteam_stream_malformed_notify_and_nonjson():
    def head(req):
        return _line({"jsonrpc": "2.0", "id": req["id"],
                      "result": {"stream_id": "s", "chunk": 0, "total_chunks": 2, "results": []}})

    cases = [
        ("done non-bool", lambda req: [
            head(req),
            _line({"jsonrpc": "2.0", "method": "notifications/notify",
                   "params": {"stream_id": "s", "chunk": 1, "results": [{"a": 1}], "done": "yes"}}),
        ]),
        ("params null", lambda req: [
            head(req),
            _line({"jsonrpc": "2.0", "method": "notifications/notify", "params": None}),
            _line({"jsonrpc": "2.0", "method": "notifications/notify",
                   "params": {"stream_id": "s", "chunk": 1, "done": True, "results": [{"a": 1}]}}),
        ]),
        ("non-JSON while streaming", lambda req: [
            head(req),
            b"GARBAGE\n",
            _line({"jsonrpc": "2.0", "method": "notifications/notify",
                   "params": {"stream_id": "s", "chunk": 1, "done": True, "results": [{"a": 1}]}}),
        ]),
        ("results null", lambda req: [
            head(req),
            _line({"jsonrpc": "2.0", "method": "notifications/notify",
                   "params": {"stream_id": "s", "chunk": 1, "done": True, "results": None}}),
        ]),
    ]
    failures = []
    for name, frames in cases:
        rows, exc, _ = _stream_result(frames, timeout=0.8)
        if not (isinstance(exc, McpError) and exc.code == "PROTOCOL_ERROR"):
            failures.append(f"{name}: want McpError PROTOCOL_ERROR, got rows={rows} exc={type(exc).__name__}: {exc!r}")
    assert not failures, "\n".join(failures)


def test_redteam_stream_count_ends_without_done():
    def frames(req):
        return [
            _line({"jsonrpc": "2.0", "id": req["id"],
                   "result": {"stream_id": "s", "chunk": 0, "total_chunks": 2, "results": []}}),
            _line({"jsonrpc": "2.0", "method": "notifications/notify",
                   "params": {"stream_id": "s", "chunk": 1, "results": [{"a": 1}]}}),
        ]

    rows, exc, _ = _stream_result(frames, timeout=0.5)
    assert exc is None, f"total_chunks=2 count must end the stream without done; got exc={type(exc).__name__}: {exc!r}, rows={rows}"
    assert [(r.chunk, r.row) for r in rows] == [(1, {"a": 1})], rows


def test_redteam_stream_head_malformed_typed_error():
    heads = [
        ("non-object result", []),
        ("bad stream_id", {"stream_id": 5, "chunk": 0, "total_chunks": 1, "results": []}),
        ("bad total_chunks", {"stream_id": "s", "chunk": 0, "total_chunks": "two", "results": []}),
    ]
    failures = []
    for name, result in heads:
        def frames(req, result=result):
            return [_line({"jsonrpc": "2.0", "id": req["id"], "result": result})]
        rows, exc, _ = _stream_result(frames)
        if not (isinstance(exc, McpError) and exc.code == "PROTOCOL_ERROR"):
            failures.append(f"{name}: want McpError PROTOCOL_ERROR, got rows={rows} exc={type(exc).__name__}: {exc!r}")
    assert not failures, "\n".join(failures)


# ---- Surface 5: error constants, unknown codes, rpc_code --------------

def test_redteam_error_constants_and_unknown_codes():
    names = [
        "AUTHENTICATION_FAILED", "AUTHORIZATION_FAILED", "NOT_FOUND", "INVALID_ARGUMENT",
        "INVALID_QUERY", "CONFLICT", "VERSION_MISMATCH", "TIMEOUT", "CANCELLED",
        "RESOURCE_EXHAUSTED", "UNAVAILABLE", "INTERNAL", "PROTOCOL_ERROR",
        "DATA_CORRUPTION", "UNKNOWN_ONTOLOGY_CONCEPT", "UNKNOWN_TOOL", "ACCESS_DENIED",
        "VALIDATION_ERROR", "VERSION_CONFLICT", "RATE_LIMITED", "RETRYABLE",
        "NOT_LEADER", "COMPILE_ERROR", "NOT_A_PROGRAM", "FRAME_TOO_LARGE",
    ]
    for name in names:
        assert getattr(aikoql, "CODE_" + name) == name, name
    doc = json.loads((pathlib.Path(__file__).parents[4] / "protocol" / "errors.json").read_text())
    for entry in doc["codes"]:
        assert getattr(aikoql, "CODE_" + entry["code"]) == entry["code"], entry
        assert isinstance(entry["retryable"], bool)

    e = McpError.from_rpc_error({"code": -32602, "message": "m", "data": {"code": "FUTURE_X"}})
    assert e.code == "FUTURE_X" and e.rpc_code == -32602, (e.code, e.rpc_code)
    e = McpError.from_rpc_error({"code": -32077, "message": "m"})
    assert e.code == "-32077" and e.rpc_code == -32077, (e.code, e.rpc_code)
    e = McpError.from_rpc_error("not-an-object")
    assert e.code == "INTERNAL" and e.rpc_code == 0, (e.code, e.rpc_code)

    text = ' { "ok" : false, "error" : {"code":"FUTURE_Y","message":"m","retryable":true,"suggestion":"s"} } '
    result = {"content": [{"type": "text", "text": text}], "isError": True}
    try:
        decode_tool_envelope(result, "t")
        raise AssertionError("expected tool failure")
    except McpError as e:
        assert e.code == "FUTURE_Y" and e.rpc_code == 0 and e.retryable and e.suggestion == "s"
        assert e.raw == text, repr(e.raw)
