"""SDK-01: the versioned tool-registry artifact (protocol/tools.json) —
the live server's full-profile tools/list must match it name,
description and inputSchema for every tool; a stale artifact is RED."""

import json
from pathlib import Path

import pytest

sys = __import__("sys")
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "python"))


def _canonical(tools):
    return sorted(
        [{"name": t["name"], "description": t["description"],
          "inputSchema": t["inputSchema"]} for t in tools],
        key=lambda t: t["name"],
    )


def test_registry_artifact_matches_live_list_tools(mcp_server):
    host_port, _, token = mcp_server
    host, _, port = host_port.partition(":")
    from aikoql import McpClient

    art_path = Path(__file__).parents[4] / "protocol" / "tools.json"
    assert art_path.is_file(), "protocol/tools.json is missing — regenerate it"
    art = json.loads(art_path.read_text())
    c = McpClient(host, int(port), token).connect()
    try:
        c.initialize()
        tools = c.list_tools()
    finally:
        c.close()
    want = art["tools"]
    got = _canonical(tools)
    assert len(got) == len(want), "artifact tool count differs from the server"
    for g, w in zip(got, want):
        assert g["name"] == w["name"], f"drift at {g['name']}"
        assert g["description"] == w["description"], f"drift at {g['name']}"
        assert g["inputSchema"] == w["inputSchema"], f"drift at {g['name']}"
