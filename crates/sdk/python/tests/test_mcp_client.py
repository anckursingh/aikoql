"""Integration tests for the Aikoql Python MCP Client (MRFC-0040).

Requires: aikoql binary built (cargo build -p aikoql).
Run: pytest tests/test_mcp_client.py -v
"""

import sys
from pathlib import Path

import pytest

# Ensure the package is importable.
sys.path.insert(0, str(Path(__file__).parent.parent / "python"))
from aikoql import Agent, McpClient, McpError


class TestMcpClient:
    """Test the low-level MCP client."""

    def test_connect_and_initialize(self, mcp_server):
        host_port, _, token = mcp_server
        host, _, port = host_port.partition(":")
        c = McpClient(host, int(port), token).connect()
        try:
            result = c.initialize()
            assert result["protocolVersion"] == "2024-11-05"
            assert result["serverInfo"]["name"] == "aikoql-mcp"
        finally:
            c.close()

    def test_remember_and_get(self, mcp_server):
        host_port, _, token = mcp_server
        host, _, port = host_port.partition(":")
        c = McpClient(host, int(port), token).connect()
        try:
            c.initialize()
            r = c.remember("Task", {"title": "Fix login bug", "priority": 1},
                           subject="alice", note="test")
            assert "koid" in r
            assert r["version"] == 1

            ko = c.get(r["koid"], subject="alice")
            assert ko["properties"]["title"] == "Fix login bug"
            assert ko["type_name"] == "Task"
        finally:
            c.close()

    def test_session_identity(self, mcp_server):
        host_port, _, token = mcp_server
        host, _, port = host_port.partition(":")
        c = McpClient(host, int(port), token).connect()
        try:
            c.initialize()
            # P3-M1: TCP identity is server-assigned by --tcp-token
            # (agent_id "tcp-agent", roles from the token); only run_id is
            # per-session client input.
            sess = c.session_init(run_id="run-42")
            assert sess["session"]["agent_id"] == "tcp-agent"
            assert sess["session"]["run_id"] == "run-42"
            assert sess["session"]["roles"] == ["admin"]
            assert sess["established"] is True

            # Create without explicit subject — session identity used.
            r = c.remember("Task", {"title": "From session"})
            assert "koid" in r
        finally:
            c.close()

    def test_health(self, mcp_server):
        host_port, _, token = mcp_server
        host, _, port = host_port.partition(":")
        c = McpClient(host, int(port), token).connect()
        try:
            c.initialize()
            h = c.health()
            assert h["status"] == "healthy"
            assert h["ready"] is True
            assert "journal_lag_ms" in h
            assert "connection_pool" in h
        finally:
            c.close()

    def test_structured_error(self, mcp_server):
        host_port, _, token = mcp_server
        host, _, port = host_port.partition(":")
        c = McpClient(host, int(port), token).connect()
        try:
            c.initialize()
            # Try to get a nonexistent KOID.
            with pytest.raises(McpError) as exc:
                c.get("00000000000000000000000000000000", subject="alice")
            assert exc.value.code == "NOT_FOUND"
            assert not exc.value.retryable
            assert exc.value.suggestion
        finally:
            c.close()


class TestAgentUnified:
    """Test the unified Agent.connect() interface with MCP mode."""

    def test_agent_connect_server_mode(self, mcp_server):
        host_port, db_path, token = mcp_server
        a = Agent.connect(host_port, token=token)
        try:
            assert a.mode == "mcp"
            r = a.remember("Task", {"title": "Unified test"}, subject="alice")
            assert "koid" in r
            ko = a.get(r["koid"], subject="alice")
            assert ko["properties"]["title"] == "Unified test"
        finally:
            a.close()

    def test_agent_health(self, mcp_server):
        host_port, _, token = mcp_server
        a = Agent.connect(host_port, token=token)
        try:
            h = a.health()
            assert h["status"] == "healthy"
        finally:
            a.close()


class TestStreaming:
    """Test aikoql/stream incremental results (MRFC-0040 #5)."""

    def test_aikoql_stream(self, mcp_server):
        host_port, _, token = mcp_server
        host, _, port = host_port.partition(":")
        c = McpClient(host, int(port), token).connect()
        try:
            c.initialize()

            # Create 50 objects (single chunk).
            for i in range(50):
                c.remember("Item", {"idx": i, "label": f"item-{i}"}, subject="alice")

            # Stream query.
            chunks = list(c.aikoql_stream("MATCH Item RETURN *", subject="alice"))
            assert len(chunks) >= 1, f"Expected at least 1 chunk, got {len(chunks)}"

            all_results = []
            for chunk in chunks:
                results = chunk.get("results", [])
                all_results.extend(results)

            assert len(all_results) == 50
            koids = {r["koid"] for r in all_results}
            assert len(koids) == 50, "All results should have unique KOIDs"
        finally:
            c.close()


def test_list_tools_and_preflight_on_a_real_server(mcp_server):
    """SDK-02: the server's own tool list, with schemas; preflight names what is missing and
    calls nothing."""
    host_port, _, token = mcp_server
    host, _, port = host_port.partition(":")
    c = McpClient(host, int(port), token).connect()
    try:
        c.initialize()
        tools = c.list_tools()
        names = [t["name"] for t in tools]
        assert len(names) >= 50 and len(set(names)) == len(names)
        assert all(t["inputSchema"].get("type") == "object" and t["description"] for t in tools)
        assert c.preflight(["health", "remember", "no_such_tool_sdk02"]) == ["no_such_tool_sdk02"]
        ident = c.identity()
        assert ident["identity_source"] == "token" and ident["roles"] == ["admin"]
    finally:
        c.close()


def test_source_calls_reach_the_source_tools_on_a_real_server(mcp_server):
    """AIKOQL-001: the typed source_* calls reach the server's tools. The test server has no
    [source_registration] allow-list, so a registration is refused there by design; a literal
    connection never leaves the client."""
    host_port, _, token = mcp_server
    host, _, port = host_port.partition(":")
    c = McpClient(host, int(port), token).connect()
    try:
        c.initialize()
        assert isinstance(c.source_list(), list)
        with pytest.raises(McpError) as e:
            c.source_register("crm", "sqlite", "env:SDK_SOURCE_CRM")
        assert e.value.code == "VALIDATION_ERROR", e.value
        with pytest.raises(McpError) as e:
            c.source_remove("no_such_source")
        assert e.value.code == "NOT_FOUND", e.value
        with pytest.raises(McpError) as e:
            c.source_register("crm", "postgres", "postgres://u:pw@h/x")
        assert e.value.code == "INVALID_ARGUMENT" and "pw@h" not in str(e.value)
    finally:
        c.close()
