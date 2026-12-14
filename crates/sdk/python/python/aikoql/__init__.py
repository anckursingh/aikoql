"""Aikoql Python SDK — Agent-first Knowledge Database (MRFC-0040).

Unified interface for AI agents. Supports embedded (PyO3) and server (MCP) modes.

    from aikoql import Agent

    # Embedded mode (in-process); a fresh path creates an aikoql-v2 database:
    db = Agent.connect("./kb")

    # Server mode (talks to aikoql over TCP):
    db = Agent.connect("localhost:9090")

    result = db.remember(type_name="Task", properties={"title": "Fix auth bug"})
    tasks = db.aikoql("MATCH Task WHERE status == 'open' RETURN *")
"""

from aikoql.agent import Agent
from aikoql.mcp_client import McpClient, McpError, QueryMode, QueryParams, \
    SchemaProfile, SchemaTypeInfo, StreamChunk, StreamRow, Transaction, \
    build_query_args, decode_schema_profile, decode_stream_chunk
from aikoql.mcp_client import (CODE_ACCESS_DENIED, CODE_AUTHENTICATION_FAILED,
    CODE_AUTHORIZATION_FAILED, CODE_CANCELLED, CODE_COMPILE_ERROR,
    CODE_CONFLICT, CODE_DATA_CORRUPTION, CODE_FRAME_TOO_LARGE,
    CODE_INTERNAL, CODE_INVALID_ARGUMENT, CODE_INVALID_QUERY,
    CODE_NOT_A_PROGRAM, CODE_NOT_FOUND, CODE_NOT_LEADER,
    CODE_PROTOCOL_ERROR, CODE_RATE_LIMITED, CODE_RESOURCE_EXHAUSTED,
    CODE_RETRYABLE, CODE_TIMEOUT, CODE_UNAVAILABLE, CODE_UNKNOWN_TOOL,
    CODE_UNKNOWN_ONTOLOGY_CONCEPT, CODE_VALIDATION_ERROR,
    CODE_VERSION_CONFLICT, CODE_VERSION_MISMATCH)
from aikoql.pool import Pool, PooledConnection
from aikoql.prepared import PreparedStatement, BoundStatement
from aikoql.adapters.crewai import AikoqlCrewAIMemory
from aikoql.adapters.langgraph import AikoqlLangGraphSaver

# PyO3 native module — may be unavailable in pure-MCP deployments.
try:
    from aikoql._aikoql import aikoql, __version__
except ImportError:
    aikoql = None  # type: ignore

__all__ = [
    "Agent", "McpClient", "McpError", "Transaction", "Pool", "PooledConnection",
    "PreparedStatement", "BoundStatement",
    "aikoql", "AikoqlCrewAIMemory", "AikoqlLangGraphSaver",
]
