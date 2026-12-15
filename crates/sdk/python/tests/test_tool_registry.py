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
    assert art["registry_version"] == 1 and art["api_major"] == 1
    c = McpClient(host, int(port), token).connect()
    try:
        c.initialize()
        tools = c.list_tools()
    finally:
        c.close()
    want = art["tools"]
    got = _canonical(tools)
    assert len(got) == len(want), "artifact tool count differs from the server"
    # the digest: sha256 over the canonical tools list — compact JSON of
    # [{name, description, inputSchema}] sorted by name, each schema
    # serialized with alphabetically sorted keys
    def sorted_keys(v):
        if isinstance(v, dict):
            return {k: sorted_keys(x) for k, x in sorted(v.items())}
        if isinstance(v, list):
            return [sorted_keys(x) for x in v]
        return v

    canonical = [
        {"name": t["name"], "description": t["description"],
         "inputSchema": sorted_keys(t["inputSchema"])}
        for t in sorted(tools, key=lambda t: t["name"])
    ]
    import hashlib
    computed = "sha256:" + hashlib.sha256(
        json.dumps(canonical, separators=(",", ":"), ensure_ascii=False).encode()
    ).hexdigest()
    assert art["digest"] == computed, f"registry digest is stale: {art['digest']} != {computed}"
    for g, w in zip(got, want):
        assert g["name"] == w["name"], f"drift at {g['name']}"
        assert g["description"] == w["description"], f"drift at {g['name']}"
        assert g["inputSchema"] == w["inputSchema"], f"drift at {g['name']}"
