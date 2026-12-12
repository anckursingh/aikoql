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


def test_decode_tool_envelope_seeded_fuzz():
    """Any tools/call result decodes to data, McpError or ValueError — never another exception. A
    failure is exactly isError True, its raw the first text block's text; an isError that is
    neither boolean nor None is malformed."""
    import json
    import random

    from aikoql.mcp_client import decode_tool_envelope
    from test_list_tools import _random_json

    keys = ("content", "isError", "type", "text", "structuredContent", "ok", "error", "code")
    r = random.Random(20261212)
    for _ in range(5000):
        result = _random_json(r, 3, keys)
        if isinstance(result, dict) and r.random() < 0.5:
            result["content"] = [
                r.choice([_random_json(r, 1, keys),
                          {"type": "text",
                           "text": json.dumps(_random_json(r, 2, ("ok", "error", "code", "message")))}])
                for _ in range(r.randrange(1, 4))]
        result = json.loads(json.dumps(result))  # the wire form
        content = result.get("content") if isinstance(result, dict) else None
        want = next((b["text"] for b in content
                     if isinstance(b, dict) and isinstance(b.get("text"), str)), "") \
            if isinstance(content, list) else ""
        flag = result.get("isError") if isinstance(result, dict) else None
        try:
            decode_tool_envelope(result)
        except McpError as e:
            assert flag is True and e.code and e.raw == want, result
            continue
        except ValueError:
            assert flag is not True, result
            continue
        assert flag in (None, False), result
