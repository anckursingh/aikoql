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


def test_an_endless_listing_stops_at_the_page_cap():
    from aikoql.mcp_client import MAX_TOOL_PAGES
    pages = []

    def respond(req):
        pages.append(1)
        if len(pages) > 2000:  # an uncapped client: stop it with a non-INTERNAL error
            return [{"jsonrpc": "2.0", "id": req["id"], "error": {"code": -32000, "message": "x"}}]
        return _page(req, ["health"], f"c{len(pages)}")  # a new cursor every page

    with ScriptedServer(respond=respond) as srv:
        c = McpClient("127.0.0.1", srv.port).connect()
        try:
            with pytest.raises(McpError) as e:
                c.list_tools()
            assert e.value.code == "INTERNAL"
        finally:
            c.close()
    assert len(pages) == MAX_TOOL_PAGES


def _random_json(r, depth, keys=("tools", "nextCursor", "name", "description", "inputSchema", "x")):
    k = r.randrange(8)
    if k == 0:
        return None
    if k == 1:
        return r.random() < 0.5
    if k == 2:
        return r.uniform(-100, 100)
    if k == 3:
        return r.choice(["", "c", "health", "\u0000", "é"])
    if k <= 5 and depth > 0:
        return [_random_json(r, depth - 1, keys) for _ in range(r.randrange(4))]
    if depth > 0:
        return {r.choice(keys): _random_json(r, depth - 1, keys) for _ in range(r.randrange(4))}
    return "s"


def test_decode_tools_page_seeded_fuzz():
    """Any page decodes to tools with non-empty string names, or raises McpError INTERNAL."""
    import json as _json
    import random

    from aikoql.mcp_client import decode_tools_page

    r = random.Random(20261211)
    for _ in range(5000):
        page = _random_json(r, 3)
        if isinstance(page, dict) and r.random() < 0.5:
            page["tools"] = [_random_json(r, 2) for _ in range(r.randrange(5))]
        page = _json.loads(_json.dumps(page))  # the wire form
        try:
            tools, nxt = decode_tools_page(page)
        except McpError as e:
            assert e.code == "INTERNAL", page
            continue
        assert all(isinstance(t["name"], str) and t["name"] for t in tools), page
        assert nxt is None or (isinstance(nxt, str) and nxt), page


LONG = "x" * 10000


@pytest.mark.parametrize("name,nxt,tools,sent", [
    ("exactly the cap", lambda p: f"c{p}" if p < 256 else None, 256, None),
    ("a repeated cursor", lambda p: "same", None, ["", "same"]),
    ("an empty cursor ends", lambda p: "", 1, [""]),
    ("cursors go back verbatim", lambda p: {1: " ", 2: LONG}.get(p), 3, ["", " ", LONG]),
])
def test_list_tools_paging_edges_and_request_counts(name, nxt, tools, sent):
    """Exactly MAX_TOOL_PAGES pages end well; a repeated cursor is caught before another request;
    an empty nextCursor ends the listing; any other cursor is sent back verbatim."""
    from aikoql.mcp_client import MAX_TOOL_PAGES
    assert MAX_TOOL_PAGES == 256
    got = []

    def respond(req):
        got.append((req.get("params") or {}).get("cursor", ""))
        page = {"tools": [{"name": f"t{len(got)}"}]}
        c = nxt(len(got))
        if c is not None:
            page["nextCursor"] = c
        return [{"id": req["id"], "result": page}]

    with ScriptedServer(respond=respond) as srv:
        c = McpClient("127.0.0.1", srv.port).connect(timeout=10)
        try:
            if tools is None:
                with pytest.raises(McpError) as e:
                    c.list_tools()
                assert e.value.code == "INTERNAL"
            else:
                assert len(c.list_tools()) == tools
        finally:
            c.close()
    assert got == (sent if sent is not None else [""] + [f"c{p}" for p in range(1, 256)]), name
