"""SDK-04: the discover_schema answer decodes into a typed SchemaProfile —
the server shape {types, type_info:{type:{count}}, total_types} — with the
exact payload kept in raw. Malformed payloads fail closed."""

import json

import pytest

from aikoql.mcp_client import (McpError, SchemaProfile, SchemaTypeInfo,
                               decode_schema_profile)


def test_decodes_server_shape_and_keeps_raw():
    raw = {"types": ["t"], "type_info": {"t": {"count": 2, "future": 1}},
           "total_types": 1, "future": True}
    p = decode_schema_profile(raw)
    assert isinstance(p, SchemaProfile)
    assert p.types == ["t"]
    assert p.type_info == {"t": SchemaTypeInfo(count=2)}
    assert p.total_types == 1
    assert p.raw == raw
    # empty schema, absent optionals
    p = decode_schema_profile({"types": []})
    assert p.types == [] and p.type_info == {} and p.total_types == 0
    # absent total_types = len(types); unknown fields ignored
    p = decode_schema_profile({"types": ["a", "b"], "future": 1})
    assert p.total_types == 2


def test_malformed_profile_rejected():
    for bad in [
        [1, 2],
        "x",
        {"types": "t"},
        {"types": [1]},
        {"types": ["t"], "type_info": {"t": {"count": -1}}},
        {"types": ["t"], "type_info": {"t": {"count": 1.5}}},
        {"types": ["t"], "type_info": {"t": {}}},
        {"types": ["t"], "type_info": "x"},
        {"types": ["t"], "total_types": "x"},
        {"types": ["t"], "total_types": -1},
    ]:
        with pytest.raises(McpError):
            decode_schema_profile(bad)


def test_real_server_typed_discover_schema(mcp_server):
    host_port, _, token = mcp_server
    host, _, port = host_port.partition(":")
    from aikoql import McpClient

    c = McpClient(host, int(port), token).connect()
    try:
        c.initialize()
        empty = c.discover_schema()
        assert isinstance(empty, SchemaProfile)
        assert empty.types == []
        assert empty.raw
        c.remember("sp_type", {"name": "ada"})
        p = c.discover_schema()
        assert "sp_type" in p.types
        assert p.type_info["sp_type"].count == 1
        assert p.raw
    finally:
        c.close()


def test_null_fields_rejected():
    from aikoql.mcp_client import decode_schema_profile
    for bad in [
        {"types": None},
        {"types": ["t"], "type_info": None},
        {"types": ["t"], "total_types": None},
    ]:
        with pytest.raises(McpError):
            decode_schema_profile(bad)
