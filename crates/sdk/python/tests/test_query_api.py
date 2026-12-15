"""SDK-05/06: the canonical typed query API. QueryParams carries query
(required), params, subject, mode (semantic|raw) and explain; invalid
values raise McpError(INVALID_ARGUMENT) client-side (no wire call); a
server whose aikoql schema lacks mode/explain is VERSION_MISMATCH (no
query sent); plain queries never probe list_tools. Subject is the ACL
calling principal only — tenant/roles/agent_id are not exposed."""

import json
import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "python"))

from aikoql import McpClient  # noqa: E402
from aikoql.mcp_client import (McpError, QueryMode, QueryParams,  # noqa: E402
                               build_query_args)
from scripted import ScriptedServer, tool_result  # noqa: E402


def test_query_args_carry_options():
    cases = [
        (QueryParams(query="MATCH x RETURN *"), {"query": "MATCH x RETURN *"}),
        (QueryParams(query="q", params={"who": "ada"}),
         {"query": "q", "params": {"who": "ada"}}),
        (QueryParams(query="q", subject="alice"),
         {"query": "q", "subject": "alice"}),
        (QueryParams(query="q", mode=QueryMode.SEMANTIC),
         {"query": "q", "mode": "semantic"}),
        (QueryParams(query="q", mode=QueryMode.RAW),
         {"query": "q", "mode": "raw"}),
        (QueryParams(query="q", explain=True),
         {"query": "q", "explain": True}),
        (QueryParams(query="q", explain=False), {"query": "q"}),
        (QueryParams(query="q", subject=""), {"query": "q"}),
    ]
    for p, want in cases:
        assert build_query_args(p) == want
    for bad in [
        QueryParams(query=""),
        QueryParams(query="q", mode="SEMANTIC"),
        QueryParams(query="q", mode="other"),
        QueryParams(query="q", mode=1),
        QueryParams(query="q", explain="yes"),
        QueryParams(query="q", params="not-a-dict"),
        QueryParams(query="q", subject=5),
    ]:
        with pytest.raises(McpError) as e:
            build_query_args(bad)
        assert e.value.code == "INVALID_ARGUMENT"


def test_query_options_require_server_schema():
    old_schema = {
        "name": "aikoql", "description": "query",
        "inputSchema": {"type": "object", "properties": {
            "query": {"type": "string"},
            "params": {"type": "object"},
            "subject": {"type": "string"},
        }},
    }
    calls = []

    def respond(req):
        calls.append(req["method"])
        if req.get("method") == "initialize":
            return [{"jsonrpc": "2.0", "id": req["id"],
                     "result": {"serverInfo": {"version": "0.5.2"}}}]
        if req.get("method") == "tools/list":
            return [{"jsonrpc": "2.0", "id": req["id"],
                     "result": {"tools": [old_schema]}}]
        return [{"jsonrpc": "2.0", "id": req["id"],
                 "result": tool_result({"ok": True, "data": {"results": []}})}]

    with ScriptedServer(respond=respond) as srv:
        c = McpClient("127.0.0.1", srv.port).connect()
        try:
            c.initialize()
            with pytest.raises(McpError) as e:
                c.query(QueryParams(query="q", mode=QueryMode.RAW))
            assert e.value.code == "VERSION_MISMATCH"
            assert "tools/call" not in calls
            # a plain query sends no tools/list and runs
            c.query(QueryParams(query="q"))
            assert calls.count("tools/list") == 1
        finally:
            c.close()


def test_real_server_typed_query(mcp_server):
    host_port, _, token = mcp_server
    host, _, port = host_port.partition(":")
    c = McpClient(host, int(port), token).connect()
    try:
        c.initialize()
        c.remember("person", {"name": "ada"})
        explain = c.query(QueryParams(query="MATCH person RETURN *", explain=True))
        assert "semantic" in explain and "results" not in explain
        for mode in (QueryMode.SEMANTIC, QueryMode.RAW):
            typed = c.query(QueryParams(query="MATCH person RETURN *", mode=mode))
            generic = c.call_tool("aikoql", {"query": "MATCH person RETURN *",
                                             "mode": mode.value})
            assert typed == generic
    finally:
        c.close()


@pytest.mark.parametrize("weak", [
    {"type": "object", "properties": {
        "query": {"type": "string"},
        "mode": {"type": "string"}}},           # mode without an enum
    {"type": "object", "properties": {
        "query": {"type": "string"},
        "mode": {"type": "string", "enum": ["semantic"]}}},  # enum without raw
    {"type": "object", "properties": {
        "query": {"type": "string"},
        "explain": {"type": "string"}}},         # explain not boolean
])
def test_query_options_fail_closed_on_weak_schemas(weak):
    calls = []

    def respond(req):
        calls.append(req["method"])
        if req.get("method") == "initialize":
            return [{"jsonrpc": "2.0", "id": req["id"],
                     "result": {"serverInfo": {"version": "0.5.2"}}}]
        if req.get("method") == "tools/list":
            return [{"jsonrpc": "2.0", "id": req["id"],
                     "result": {"tools": [{"name": "aikoql", "description": "q",
                                           "inputSchema": weak}]}}]
        return [{"jsonrpc": "2.0", "id": req["id"],
                 "result": tool_result({"ok": True, "data": {"results": []}})}]

    with ScriptedServer(respond=respond) as srv:
        c = McpClient("127.0.0.1", srv.port).connect()
        try:
            c.initialize()
            with pytest.raises(McpError) as e:
                c.query(QueryParams(query="q", mode=QueryMode.RAW, explain=True))
            assert e.value.code == "VERSION_MISMATCH"
            assert "tools/call" not in calls
        finally:
            c.close()
