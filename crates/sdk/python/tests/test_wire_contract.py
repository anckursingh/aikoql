"""The PR #75 follow-up wire contracts, on a scripted server (no aikoql binary)."""

import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "python"))

from aikoql import McpClient  # noqa: E402
from aikoql.mcp_client import McpError  # noqa: E402
from scripted import ScriptedServer, tool_result  # noqa: E402


@pytest.mark.parametrize("err,code,rpc", [
    ({"code": -32602, "message": "bad args", "data": {"code": 17}}, "-32602", -32602),
    ({"code": -32602, "message": "bad args", "data": "unexpected"}, "-32602", -32602),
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


def test_an_error_code_past_any_integer_limit_is_still_the_answer():
    """A 5000-digit error.code is past Python's int-conversion limit (4300 digits): the frame is still
    the answer to its request, read by the one error-code rule (data.code here), never dropped as noise
    that leaves the call waiting for its deadline (corpus corp-k29, corp-k30)."""
    digits = "9" * 5000

    def respond(req):
        return ['{"jsonrpc":"2.0","id":%d,"error":{"code":%s,"message":"m","data":{"code":"INVALID_ARGUMENT"}}}'
                % (req["id"], digits)]

    with ScriptedServer(respond=respond) as srv:
        c = McpClient("127.0.0.1", srv.port).connect(timeout=2.0)
        try:
            with pytest.raises(McpError) as e:
                c.call_tool("health")
            assert (e.value.code, e.value.rpc_code) == ("INVALID_ARGUMENT", 0)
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


# -- SDK-07: identity lifecycle -------------------------------------------------------------------

def _session(agent, run=None, tenant="A"):
    return {"agent_id": agent, "run_id": run, "tenant": tenant, "roles": ["viewer"],
            "identity_source": "token"}


def _init_reply(req, version, session=None):
    from aikoql.mcp_client import MIN_SERVER_VERSION
    result = {"serverInfo": {"name": "aikoql-mcp", "version": version or MIN_SERVER_VERSION}}
    if session is not None:
        result["_meta"] = {"session": session}
    return {"id": req["id"], "result": result}


def _session_reply(req, agent="tok"):
    run = (req.get("params") or {}).get("run_id")
    return {"id": req["id"], "result": {"session": _session(agent, run), "established": True}}


def test_identity_follows_every_handshake_and_a_failed_one_clears_it():
    inits = []

    def respond(req):
        if req["method"] == "session/init":
            return [_session_reply(req)]
        inits.append(1)
        return [{1: _init_reply(req, None, _session("tok")),
                 2: _init_reply(req, None),
                 3: _init_reply(req, "0.0.1", _session("old"))}[len(inits)]]

    with ScriptedServer(respond=respond) as srv:
        c = McpClient("127.0.0.1", srv.port).connect(timeout=5)
        try:
            assert c.identity() is None
            c.initialize()
            assert c.identity() == _session("tok")
            for run in ("r1", "r2"):  # a repeated session/init replaces the identity
                c.session_init(run_id=run)
                assert c.identity() == _session("tok", run)
            c.initialize()
            assert c.identity() is None, "an initialize reporting no session"
            c.session_init(run_id="r3")
            assert c.identity() == _session("tok", "r3")
            with pytest.raises(McpError) as e:
                c.initialize()
            assert e.value.code == "VERSION_MISMATCH"
            assert c.identity() is None, "a failed initialize clears the identity"
        finally:
            c.close()


def test_a_late_identity_reply_never_replaces_a_newer_one():
    """A reply lands after a newer handshake: an identity is kept only from a request sent no
    earlier than the one the current identity came from, and an initialize sent clears it. The
    request id is the clock. The late replies are applied directly (a scripted server cannot time
    the gap between a reply and its remember step)."""
    inits = []

    def respond(req):
        if req["method"] == "session/init":
            return [_session_reply(req)]
        inits.append(1)
        return [_init_reply(req, "0.0.1" if len(inits) == 3 else None, _session("tok"))]

    with ScriptedServer(respond=respond) as srv:
        c = McpClient("127.0.0.1", srv.port).connect(timeout=5)
        try:
            c.initialize()  # request 1
            assert c.identity() == _session("tok")
            c.session_init(run_id="r1")  # request 2
            c.initialize()  # request 3
            c._remember_identity({"session": _session("tok", "stale")}, 2)
            assert c.identity() == _session("tok"), "a session/init reply after a newer initialize"
            c.session_init(run_id="r2")  # request 4
            c._remember_identity({"_meta": {"session": _session("late")}}, 3)
            assert c.identity() == _session("tok", "r2"), \
                "an initialize reply after a newer session/init"
            with pytest.raises(McpError):
                c.initialize()  # request 5, refused: the third handshake fails
            c._remember_identity({"session": _session("tok", "r2")}, 4)
            assert c.identity() is None, "a session/init reply after a failed initialize"
        finally:
            c.close()


def test_a_leader_redirect_shows_the_leaders_identity():
    def lead(req):
        if req["method"] == "initialize":
            return [_init_reply(req, None, _session("tok"))]
        return [{"id": req["id"], "result": tool_result({"ok": True, "data": {"koid": "ko-1"}})}]

    with ScriptedServer(respond=lead) as leader:
        hint = f"127.0.0.1:{leader.port}"

        def fenced(req):
            if req["method"] == "initialize":
                return [_init_reply(req, None, _session("tok"))]
            if req["method"] == "session/init":
                return [_session_reply(req)]
            err = {"code": "NOT_LEADER", "message": "not leader", "retryable": True, "leader": hint}
            return [{"id": req["id"], "result": tool_result({"ok": False, "error": err})}]

        with ScriptedServer(respond=fenced) as f:
            c = McpClient("127.0.0.1", f.port, "t").connect(timeout=5)
            try:
                c.initialize()
                c.session_init(run_id="r1")
                assert c.identity()["run_id"] == "r1"
                c.call_tool("remember", {"type_name": "note"})
                # the leader's report; the run_id set on the old server is not replayed
                assert c.identity() == _session("tok")
                snap = c.identity()
                snap["roles"].append("admin")
                assert c.identity()["roles"] == ["viewer"], "identity() is a snapshot"
            finally:
                c.close()


def test_identity_reads_are_snapshots_while_handshakes_run():
    """identity() may be read from any thread while initialize (which clears it first) and
    session_init run: each read is None or a whole identity, never an exception, and the copy's
    roles can be changed without touching the cache."""
    import threading

    def respond(req):
        if req["method"] == "session/init":
            return [_session_reply(req)]
        return [_init_reply(req, None, _session("tok"))]

    old = sys.getswitchinterval()
    sys.setswitchinterval(1e-6)  # switch threads as often as possible
    errors, stop = [], threading.Event()
    with ScriptedServer(respond=respond) as srv:
        c = McpClient("127.0.0.1", srv.port).connect(timeout=5)

        def read():
            while not stop.is_set():
                try:
                    me = c.identity()
                    if me is not None:
                        assert me["agent_id"] == "tok" and me["roles"] == ["viewer"], me
                        me["roles"].append("admin")
                except Exception as e:  # noqa: BLE001 - any failure of a read is the finding
                    errors.append(repr(e))
                    return

        readers = [threading.Thread(target=read) for _ in range(4)]
        try:
            for t in readers:
                t.start()
            for i in range(200):
                c.initialize()
                c.session_init(run_id=f"r{i}")
        finally:
            stop.set()
            for t in readers:
                t.join()
            sys.setswitchinterval(old)
            c.close()
    assert errors == [], errors[:3]


def test_decode_session_identity_seeded_fuzz():
    """Any handshake result decodes to None or an identity whose members have their declared
    types — never an exception."""
    import random

    from aikoql.mcp_client import decode_session_identity
    from test_list_tools import _random_json

    keys = ("session", "_meta", "agent_id", "run_id", "tenant", "roles", "identity_source")
    r = random.Random(20261212)
    for _ in range(5000):
        result = _random_json(r, 4, keys)
        s = decode_session_identity(result)
        if s is None:
            continue
        assert isinstance(s["agent_id"], str) and isinstance(s["identity_source"], str), result
        assert all(isinstance(x, str) for x in s["roles"]), result
        assert s["tenant"] is None or (isinstance(s["tenant"], str) and s["tenant"]), result
        assert s["run_id"] is None or (isinstance(s["run_id"], str) and s["run_id"]), result
