"""The PR #75 follow-up wire contracts, on a scripted server (no aikoql binary)."""

import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "python"))

from aikoql import McpClient  # noqa: E402
from aikoql.mcp_client import McpError  # noqa: E402
from scripted import ScriptedServer, tool_result  # noqa: E402


@pytest.mark.parametrize("err,code,rpc", [
    ({"code": -32602, "message": "bad args", "data": {"code": 17}}, -32602, -32602),
    ({"code": -32602, "message": "bad args", "data": "unexpected"}, -32602, -32602),
    ("boom", "INTERNAL", 0),
])
def test_a_malformed_error_member_is_still_the_answer(err, code, rpc):
    """data.code counts only as a non-empty string; a non-object error is INTERNAL."""
    with ScriptedServer(respond=lambda req: [{"id": req["id"], "error": err}]) as srv:
        c = McpClient("127.0.0.1", srv.port).connect()
        try:
            with pytest.raises(McpError) as e:
                c.call_tool("health")
            assert (e.value.code, e.value.rpc_code, e.value.raw) == (code, rpc, None)
        finally:
            c.close()


def test_a_null_error_member_is_no_error():
    def respond(req):
        return [{"id": req["id"], "result": tool_result({"ok": True, "data": {"up": True}}),
                 "error": None}]

    with ScriptedServer(respond=respond) as srv:
        c = McpClient("127.0.0.1", srv.port).connect()
        try:
            assert c.call_tool("health") == {"up": True}
        finally:
            c.close()
