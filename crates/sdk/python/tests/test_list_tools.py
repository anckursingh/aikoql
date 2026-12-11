"""SDK-02: list_tools follows the server's pages, refuses a cursor that repeats, tells an old
server (-32601) from an empty list, and preflight only lists — it calls no tool."""

import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "python"))

from aikoql import McpClient  # noqa: E402
from aikoql.mcp_client import McpError  # noqa: E402
from scripted import ScriptedServer  # noqa: E402


def _page(req, names, nxt=None):
    page = {"tools": [{"name": n, "description": n, "inputSchema": {"type": "object"}}
                      for n in names]}
    if nxt:
        page["nextCursor"] = nxt
    return [{"jsonrpc": "2.0", "id": req["id"], "result": page}]


def test_list_tools_follows_pages_and_preflight_calls_no_tool():
    saw = []

    def respond(req):
        cursor = (req.get("params") or {}).get("cursor", "")
        saw.append(f"{req['method']}:{cursor}")
        return _page(req, ["health", "remember"], "c2") if not cursor else _page(req, ["get"])

    with ScriptedServer(respond=respond) as srv:
        c = McpClient("127.0.0.1", srv.port).connect()
        try:
            tools = c.list_tools()
            assert [t["name"] for t in tools] == ["health", "remember", "get"]
            assert tools[0]["inputSchema"] == {"type": "object"}
            assert c.preflight(["remember", "no_such_tool", "get"]) == ["no_such_tool"]
        finally:
            c.close()
    assert set(saw) <= {"tools/list:", "tools/list:c2"}, f"preflight must only list: {saw}"


def test_list_tools_refuses_a_repeated_cursor():
    with ScriptedServer(respond=lambda req: _page(req, ["health"], "same")) as srv:
        c = McpClient("127.0.0.1", srv.port).connect()
        try:
            with pytest.raises(McpError) as e:
                c.list_tools()
            assert e.value.code == "INTERNAL"
        finally:
            c.close()


def test_an_old_server_is_method_not_found_not_an_empty_list():
    def respond(req):
        return [{"jsonrpc": "2.0", "id": req["id"],
                 "error": {"code": -32601, "message": "method not found"}}]

    with ScriptedServer(respond=respond) as srv:
        c = McpClient("127.0.0.1", srv.port).connect()
        try:
            with pytest.raises(McpError) as e:
                c.list_tools()
            assert e.value.rpc_code == -32601
        finally:
            c.close()
