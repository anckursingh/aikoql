"""SDK-10: the structured stream row decoder and framing. StreamChunk
decodes the head/notify shape {stream_id, chunk, done?, total_chunks?,
results}; malformed raises McpError(PROTOCOL_ERROR), never skipped.
query_rows yields StreamRow(chunk, index, row) lazily in chunk order; an
empty stream completes with zero rows."""

import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "python"))

from aikoql.mcp_client import (McpError, QueryMode, QueryParams,  # noqa: E402
                               StreamChunk, StreamRow, decode_stream_chunk)


def test_decode_stream_chunk_and_malformed():
    ch = decode_stream_chunk({"stream_id": "s", "chunk": 0, "total_chunks": 2,
                              "results": [{"a": 1}], "future": 1})
    assert isinstance(ch, StreamChunk)
    assert (ch.stream_id, ch.chunk, ch.done, ch.total_chunks) == ("s", 0, False, 2)
    assert ch.results == [{"a": 1}]
    for bad in [
        {"chunk": 0, "total_chunks": 1, "results": []},
        {"stream_id": "", "chunk": 0, "total_chunks": 1, "results": []},
        {"stream_id": "s", "chunk": "x", "total_chunks": 1, "results": []},
        {"stream_id": "s", "chunk": -1, "total_chunks": 1, "results": []},
        {"stream_id": "s", "chunk": 0, "total_chunks": 1, "results": "x"},
        {"stream_id": "s", "chunk": 0, "done": "yes", "results": []},
        {"stream_id": "s", "chunk": 0, "total_chunks": -1, "results": []},
    ]:
        with pytest.raises(McpError) as e:
            decode_stream_chunk(bad)
        assert e.value.code == "PROTOCOL_ERROR"


def test_query_rows_empty_stream_ends(mcp_server):
    host_port, _, token = mcp_server
    host, _, port = host_port.partition(":")
    from aikoql import McpClient

    c = McpClient(host, int(port), token).connect()
    try:
        c.initialize()
        c.remember("person", {"name": "ada"})
        rows = c.query_rows(QueryParams(query='MATCH person WHERE name == "nobody" RETURN *'))
        assert list(rows) == []
    finally:
        c.close()


def test_malformed_notify_while_streaming_is_protocol_error():
    from scripted import ScriptedServer

    seq = []

    def respond(req):
        if req.get("method") == "initialize":
            return [{"jsonrpc": "2.0", "id": req["id"],
                     "result": {"serverInfo": {"version": "0.5.2"}}}]
        if req.get("method") == "aikoql/stream":
            seq.append("head")
            return [{"jsonrpc": "2.0", "id": req["id"],
                     "result": {"stream_id": "s", "chunk": 0, "total_chunks": 2,
                                "results": [{"a": 1}]}},
                    # a notify whose params have no stream_id
                    {"jsonrpc": "2.0", "method": "notifications/notify",
                     "params": {"chunk": 1, "done": True, "results": []}}]
        return []

    from aikoql import McpClient

    with ScriptedServer(respond=respond) as srv:
        c = McpClient("127.0.0.1", srv.port).connect()
        try:
            c.initialize()
            with pytest.raises(McpError) as e:
                list(c.query_rows(QueryParams(query="q")))
            assert e.value.code == "PROTOCOL_ERROR"
        finally:
            c.close()
