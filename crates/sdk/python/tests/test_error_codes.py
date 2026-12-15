"""SDK-11: exported CODE_* constants match protocol/errors.json exactly."""

import json
import pathlib

import pytest

import aikoql


def test_exported_constants_match_protocol_errors_json():
    doc = json.loads(
        (pathlib.Path(__file__).parents[4] / "protocol" / "errors.json").read_text()
    )
    by_name = {
        "AUTHENTICATION_FAILED": aikoql.CODE_AUTHENTICATION_FAILED,
        "AUTHORIZATION_FAILED": aikoql.CODE_AUTHORIZATION_FAILED,
        "NOT_FOUND": aikoql.CODE_NOT_FOUND,
        "INVALID_ARGUMENT": aikoql.CODE_INVALID_ARGUMENT,
        "INVALID_QUERY": aikoql.CODE_INVALID_QUERY,
        "CONFLICT": aikoql.CODE_CONFLICT,
        "VERSION_MISMATCH": aikoql.CODE_VERSION_MISMATCH,
        "TIMEOUT": aikoql.CODE_TIMEOUT,
        "CANCELLED": aikoql.CODE_CANCELLED,
        "RESOURCE_EXHAUSTED": aikoql.CODE_RESOURCE_EXHAUSTED,
        "UNAVAILABLE": aikoql.CODE_UNAVAILABLE,
        "INTERNAL": aikoql.CODE_INTERNAL,
        "PROTOCOL_ERROR": aikoql.CODE_PROTOCOL_ERROR,
        "DATA_CORRUPTION": aikoql.CODE_DATA_CORRUPTION,
        "UNKNOWN_ONTOLOGY_CONCEPT": aikoql.CODE_UNKNOWN_ONTOLOGY_CONCEPT,
    }
    assert len(doc["codes"]) == len(by_name)
    for entry in doc["codes"]:
        assert by_name[entry["code"]] == entry["code"]
    assert aikoql.CODE_UNKNOWN_TOOL == "UNKNOWN_TOOL"
    assert aikoql.CODE_NOT_A_PROGRAM == "NOT_A_PROGRAM"
    assert aikoql.CODE_FRAME_TOO_LARGE == "FRAME_TOO_LARGE"


def test_real_server_unknown_tool_is_typed(mcp_server):
    """The real server's refusal of an unknown tool surfaces as
    McpError(UNKNOWN_TOOL) with the protocol rpc_code, branching on the
    constant — never on message text."""
    host_port, _, token = mcp_server
    host, _, port = host_port.partition(":")
    from aikoql import McpClient
    from aikoql.mcp_client import McpError

    c = McpClient(host, int(port), token).connect()
    try:
        c.initialize()
        with pytest.raises(McpError) as e:
            c.call_tool("no_such_tool_at_all", {})
        assert e.value.code == "UNKNOWN_TOOL"
        assert e.value.rpc_code == -32602
    finally:
        c.close()
