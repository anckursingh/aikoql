"""Pure Python MCP JSON-RPC client for aikoql (MRFC-0040).

Talks to a aikoql server over TCP. No native dependencies.
"""

import dataclasses
import enum
import itertools
import json
import math
import re
import socket
import ssl
import threading
import time
import uuid
from importlib import metadata as _importlib_metadata
from typing import Any, Dict, List, Optional, Tuple, Union

# P5-M12 (ND-12) version contract: the oldest server this SDK will talk to.
# Pinned by tests/test_version_contract.py to the workspace version — a
# workspace bump turns that test RED until this constant follows.
MIN_SERVER_VERSION = "0.5.2"

# §19: a malicious server cannot cause unbounded client memory — an
# unterminated line past this cap is refused mid-accumulation
# (FRAME_TOO_LARGE) and the client latches closed.
MAX_FRAME = 1024 * 1024


def _default_client_version() -> str:
    """The SDK's own version advertised as the default client identity:
    the installed distribution's version (pyproject: dynamic, from the
    Rust crate), or the honest "dev" marker when imported without
    installation metadata (a source-tree checkout, a vendored copy)."""
    try:
        return _importlib_metadata.version("aikoql")
    except Exception:
        return "dev"


def _wire_int(literal: str):
    """An integer literal as the wire parser keeps it: past the interpreter's int-conversion limit
    (4300 digits by default) it is a float (inf), a number no SDK reads exactly, never a ValueError
    that would drop the whole frame as noise."""
    try:
        return int(literal)
    except ValueError:
        return float(literal)


def parse_frame(text: str):
    """One wire line as the request loop parses it (raises ValueError on text that is not JSON).
    The plain parse first; only a line it refuses (an integer past the int-conversion limit) is
    parsed again with the lenient integer hook, so the common frame pays nothing extra."""
    try:
        return json.loads(text)
    except ValueError:
        return json.loads(text, parse_int=_wire_int)


def _f64_number(literal: str):
    """A payload number, refused when f64 cannot hold it (it would read as inf): no SDK hands a
    caller a value it did not send."""
    if math.isinf(float(literal)):
        raise ValueError(f"the payload holds a number outside f64's range ({literal[:20]}...)")
    return float(literal) if any(c in literal for c in ".eE") else int(literal)


def _f64_constant(literal: str):
    """Infinity and NaN are not JSON; the strict SDKs refuse them."""
    raise ValueError(f"the payload holds the non-JSON literal {literal}")


def parse_payload(text: str):
    """A tool's JSON payload (raises ValueError on text that is not JSON, or that holds a number
    outside f64's range)."""
    return json.loads(
        text, parse_int=_f64_number, parse_float=_f64_number, parse_constant=_f64_constant
    )


def _parse_version(v: str) -> Tuple[int, ...]:
    """Dotted-int version tuple; non-numeric segments become -1 (never >=)."""
    parts: List[int] = []
    for seg in v.split("."):
        try:
            parts.append(int(seg))
        except ValueError:
            parts.append(-1)
    return tuple(parts)


def _stream_notify(frame: dict, stream_id: str):
    """The stream loop's notify verdict primitive: the method gate, params
    extraction and stream-id filter in one place (the aikoql_stream loop
    and the §16 corpus pin share it)."""
    if frame.get("method") != "notifications/notify":
        return None
    p = frame.get("params")
    if not isinstance(p, dict):
        return None  # the caller treats an unreadable notify as PROTOCOL_ERROR
    if p.get("stream_id") != stream_id:
        return None
    return p


# SDK-11: the protocol/errors.json taxonomy plus the SDK-local codes,
# each exported as a constant matching its string exactly. Branch on these,
# never on message text.
CODE_AUTHENTICATION_FAILED = "AUTHENTICATION_FAILED"
CODE_AUTHORIZATION_FAILED = "AUTHORIZATION_FAILED"
CODE_NOT_FOUND = "NOT_FOUND"
CODE_INVALID_ARGUMENT = "INVALID_ARGUMENT"
CODE_INVALID_QUERY = "INVALID_QUERY"
CODE_CONFLICT = "CONFLICT"
CODE_VERSION_MISMATCH = "VERSION_MISMATCH"
CODE_TIMEOUT = "TIMEOUT"
CODE_CANCELLED = "CANCELLED"
CODE_RESOURCE_EXHAUSTED = "RESOURCE_EXHAUSTED"
CODE_UNAVAILABLE = "UNAVAILABLE"
CODE_INTERNAL = "INTERNAL"
CODE_PROTOCOL_ERROR = "PROTOCOL_ERROR"
CODE_DATA_CORRUPTION = "DATA_CORRUPTION"
CODE_UNKNOWN_ONTOLOGY_CONCEPT = "UNKNOWN_ONTOLOGY_CONCEPT"
CODE_UNKNOWN_TOOL = "UNKNOWN_TOOL"
CODE_ACCESS_DENIED = "ACCESS_DENIED"
CODE_VALIDATION_ERROR = "VALIDATION_ERROR"
CODE_VERSION_CONFLICT = "VERSION_CONFLICT"
CODE_RATE_LIMITED = "RATE_LIMITED"
CODE_RETRYABLE = "RETRYABLE"
CODE_NOT_LEADER = "NOT_LEADER"
CODE_COMPILE_ERROR = "COMPILE_ERROR"
CODE_NOT_A_PROGRAM = "NOT_A_PROGRAM"
CODE_FRAME_TOO_LARGE = "FRAME_TOO_LARGE"


class StreamRow:
    """SDK-10: one decoded row with its position (chunk order, then row
    order)."""
    __slots__ = ("chunk", "index", "row")

    def __init__(self, chunk: int, index: int, row):
        self.chunk = chunk
        self.index = index
        self.row = row

    def __repr__(self):
        return f"StreamRow(chunk={self.chunk}, index={self.index}, row={self.row!r})"


class StreamChunk:
    """SDK-10: one decoded stream frame."""
    __slots__ = ("stream_id", "chunk", "done", "total_chunks", "results")

    def __init__(self, stream_id: str, chunk: int, done: bool,
                 total_chunks, results: list):
        self.stream_id = stream_id
        self.chunk = chunk
        self.done = done
        self.total_chunks = total_chunks
        self.results = results


def decode_stream_chunk(payload) -> StreamChunk:
    """Decode one head/notify frame strictly: malformed raises
    McpError(PROTOCOL_ERROR), never skipped."""
    if not isinstance(payload, dict):
        raise McpError(code=CODE_PROTOCOL_ERROR,
                       message="aikoql: stream frame is not an object")
    sid = payload.get("stream_id")
    if sid is None or not isinstance(sid, str) or sid == "":
        raise McpError(code=CODE_PROTOCOL_ERROR,
                       message="aikoql: stream frame stream_id is not a non-empty string")
    chunk = payload.get("chunk")
    if chunk is None or isinstance(chunk, bool) or not isinstance(chunk, int) or chunk < 0:
        raise McpError(code=CODE_PROTOCOL_ERROR,
                       message="aikoql: stream frame chunk is not a non-negative integer")
    if "results" not in payload:
        raise McpError(code=CODE_PROTOCOL_ERROR,
                       message="aikoql: stream frame has no results")
    results = payload["results"]
    if results is None or not isinstance(results, list):
        raise McpError(code=CODE_PROTOCOL_ERROR,
                       message="aikoql: stream frame results is not an array")
    done = payload.get("done", False)
    if done is None or not isinstance(done, bool):
        raise McpError(code=CODE_PROTOCOL_ERROR,
                       message="aikoql: stream frame done is not a boolean")
    total = payload.get("total_chunks")
    if "total_chunks" in payload and (total is None or isinstance(total, bool)
                                      or not isinstance(total, int) or total < 0):
        raise McpError(code=CODE_PROTOCOL_ERROR,
                       message="aikoql: stream frame total_chunks is not a non-negative integer")
    return StreamChunk(stream_id=sid, chunk=chunk, done=done,
                       total_chunks=total, results=results)


class QueryMode(enum.Enum):
    """SDK-05: the query projection — semantic (canonical names) or raw
    (physical names)."""
    SEMANTIC = "semantic"
    RAW = "raw"


@dataclasses.dataclass
class QueryParams:
    """SDK-05/06: one typed query. ``None`` values are omitted on the wire."""
    query: str
    params: Optional[Dict[str, Any]] = None
    subject: Optional[str] = None
    mode: Optional[QueryMode] = None
    explain: bool = False


def build_query_args(p: QueryParams) -> Dict[str, Any]:
    """Render the wire arguments for one query; an invalid value raises
    McpError(INVALID_ARGUMENT) before any wire call."""
    if not isinstance(p, QueryParams) or not isinstance(p.query, str) or not p.query:
        raise McpError(code=CODE_INVALID_ARGUMENT,
                       message="aikoql: query must be a non-empty string")
    if p.params is not None and not isinstance(p.params, dict):
        raise McpError(code=CODE_INVALID_ARGUMENT,
                       message="aikoql: params must be an object")
    if p.subject is not None and not isinstance(p.subject, str):
        raise McpError(code=CODE_INVALID_ARGUMENT,
                       message="aikoql: subject must be a string")
    if p.mode is not None and p.mode not in (QueryMode.SEMANTIC, QueryMode.RAW):
        raise McpError(code=CODE_INVALID_ARGUMENT,
                       message="aikoql: mode must be QueryMode.SEMANTIC or QueryMode.RAW")
    if not isinstance(p.explain, bool):
        raise McpError(code=CODE_INVALID_ARGUMENT,
                       message="aikoql: explain must be a bool")
    args: Dict[str, Any] = {"query": p.query}
    if p.params is not None:
        args["params"] = p.params
    if p.subject:
        args["subject"] = p.subject
    if p.mode is not None:
        args["mode"] = p.mode.value
    if p.explain:
        args["explain"] = True
    return args


class SchemaTypeInfo:
    """SDK-04: one type_info entry — the stored row count."""

    def __init__(self, count: int):
        self.count = count

    def __eq__(self, other):
        return isinstance(other, SchemaTypeInfo) and self.count == other.count

    def __repr__(self):
        return f"SchemaTypeInfo(count={self.count})"


class SchemaProfile:
    """SDK-04: the typed discover_schema answer.

    The server shape is {types, type_info?: {type: {count}},
    total_types?}; absent type_info means empty, absent total_types means
    len(types), and unknown fields stay reachable only through raw.
    """

    def __init__(self, types, type_info, total_types, raw):
        self.types = types
        self.type_info = type_info
        self.total_types = total_types
        self.raw = raw

    def __repr__(self):
        return (f"SchemaProfile(types={self.types!r}, "
                f"type_info={self.type_info!r}, total_types={self.total_types})")


def decode_schema_profile(payload):
    """Decode the server shape strictly: a malformed payload raises
    McpError(INTERNAL), never a partial or empty success."""
    if not isinstance(payload, dict):
        raise McpError(CODE_INTERNAL,
                       "discover_schema answered a malformed payload: not an object")
    if "types" not in payload:
        raise McpError(CODE_INTERNAL,
                       "discover_schema answered a malformed payload: types is missing")
    types = payload["types"]
    if types is None or not isinstance(types, list) or not all(isinstance(t, str) for t in types):
        raise McpError(CODE_INTERNAL,
                       "discover_schema answered a malformed payload: types is not an array of strings")
    type_info = {}
    if "type_info" in payload:
        ti = payload["type_info"]
        if ti is None:
            raise McpError(CODE_INTERNAL,
                           "discover_schema answered a malformed payload: type_info is null")
        if not isinstance(ti, dict):
            raise McpError(CODE_INTERNAL,
                           "discover_schema answered a malformed payload: type_info is not an object")
        for name, entry in ti.items():
            if not isinstance(entry, dict) or not isinstance(entry.get("count"), int) \
                    or isinstance(entry.get("count"), bool) or entry.get("count") < 0:
                raise McpError(
                    CODE_INTERNAL,
                    "discover_schema answered a malformed payload: a type_info count is not a non-negative integer")
            type_info[name] = SchemaTypeInfo(count=entry["count"])
    if "total_types" in payload:
        tt = payload["total_types"]
        if tt is None:
            raise McpError(CODE_INTERNAL,
                           "discover_schema answered a malformed payload: total_types is null")
        if (isinstance(tt, bool) or not isinstance(tt, int) or tt < 0):
            raise McpError(
                CODE_INTERNAL,
                "discover_schema answered a malformed payload: total_types is not a non-negative integer")
        total_types = tt
    else:
        total_types = len(types)
    return SchemaProfile(types=types, type_info=type_info,
                         total_types=total_types, raw=payload)


class McpError(Exception):
    """Structured error from the MCP server (MRFC-0040 error codes)."""

    def __init__(self, code: str, message: str, retryable: bool = False, suggestion: str = "",
                 leader: Optional[str] = None):
        self.code = code
        self.message = message
        self.retryable = retryable
        self.suggestion = suggestion
        # MRFC-0080 R4d: the leader's client address on a NOT_LEADER refusal
        self.leader = leader
        # SDK-11: the JSON-RPC error number of a protocol-level refusal; 0 for a tool failure
        self.rpc_code = 0
        # SDK-03: a failed tool's answer text exactly as sent; None for any other error
        self.raw: Optional[str] = None
        super().__init__(f"[{code}] {message}")

    @classmethod
    def from_rpc_error(cls, err: dict) -> "McpError":
        """A JSON-RPC error frame's ``error`` object as McpError (SDK-11). ``error.code`` is the
        protocol number only when it is a JSON integer (no fraction, no exponent, not a string or
        a boolean) within ±(2**53-1), the range every SDK reads exactly; ``rpc_code`` keeps it (0 otherwise). The code is
        ``data.code`` when it is a non-empty string, else the number as a string, else INTERNAL —
        always a string, as in the other SDKs. An error member that is not an object is
        INTERNAL."""
        if not isinstance(err, dict):
            return cls(code=CODE_INTERNAL, message="")
        code = err.get("code")
        number = code if type(code) is int and abs(code) <= 2**53 - 1 else None
        data = err.get("data")
        app = data.get("code") if isinstance(data, dict) else None
        e = cls(code=app if isinstance(app, str) and app else (CODE_INTERNAL if number is None else str(number)),
                message=err.get("message") if isinstance(err.get("message"), str) else "")
        e.rpc_code = 0 if number is None else number
        return e

    @classmethod
    def from_response(cls, err: dict) -> "McpError":
        return cls(
            code=err.get("code", CODE_INTERNAL),
            message=err.get("message", "unknown error"),
            retryable=err.get("retryable", False),
            suggestion=err.get("suggestion", ""),
            leader=err.get("leader"),
        )


class Transaction:
    """A staged write handle (§3.5): begin on the connection, execute
    stages ops, commit or rollback closes it. The txn_id is a first-class
    attribute — it never leaks as a bare tool argument.
    """

    def __init__(self, client: "McpClient", txn_id: str):
        self._client = client
        self.txn_id = txn_id
        self._done = False

    def _guard(self):
        if self._done:
            raise McpError(
                code=CODE_INVALID_ARGUMENT,
                message=f"transaction {self.txn_id} is closed",
                suggestion="Begin a new transaction.",
            )

    def execute(self, action: str, type_name: Optional[str] = None,
                koid: Optional[str] = None,
                properties: Optional[dict] = None) -> dict:
        """Stage one write: action is "create" or "update"."""
        self._guard()
        op: Dict[str, Any] = {"action": action}
        if type_name is not None:
            op["type_name"] = type_name
        if koid is not None:
            op["koid"] = koid
        if properties is not None:
            op["properties"] = properties
        return self._client.call_tool(
            "txn_stage", {"txn_id": self.txn_id, "op": op})

    def commit(self) -> dict:
        """Apply the staged writes and close the handle."""
        self._guard()
        result = self._client.call_tool(
            "txn_commit", {"txn_id": self.txn_id})
        self._done = True
        return result

    def rollback(self) -> dict:
        """Discard the staged writes and close the handle."""
        self._guard()
        result = self._client.call_tool(
            "txn_rollback", {"txn_id": self.txn_id})
        self._done = True
        return result


# Bounds one listing: a server that never stops sending new cursors gets INTERNAL, not unbounded
# work (SDK-02).
MAX_TOOL_PAGES = 256


def decode_tools_page(result: dict):
    """One MCP tools/list result page (SDK-02): ``(tools, next_cursor)`` — each tool a dict with
    name, description and inputSchema (an entry without a string name is skipped); next_cursor
    is None on the last page. A page without a tools list raises McpError INTERNAL."""
    tools = result.get("tools") if isinstance(result, dict) else None
    if not isinstance(tools, list):
        raise McpError(CODE_INTERNAL, "tools/list answered without a tools list")
    nxt = result.get("nextCursor")
    if nxt is not None and not isinstance(nxt, str):
        # a cursor that is not a string is malformed: ending the listing there would hide tools
        raise McpError(CODE_INTERNAL, "tools/list answered with a nextCursor that is not a string")
    page = [
        {"name": t["name"],
         "description": t["description"] if isinstance(t.get("description"), str) else "",
         "inputSchema": t["inputSchema"] if "inputSchema" in t else {}}
        for t in tools
        if isinstance(t, dict) and isinstance(t.get("name"), str) and t["name"]
    ]
    return page, (nxt or None)


def missing_tools(listed, required):
    """The names in ``required`` the listing lacks, in the order asked, each once."""
    have = {t["name"] for t in listed}
    missing = []
    for name in required:
        if name not in have:
            missing.append(name)
            have.add(name)  # each name once
    return missing


_SOURCE_TYPED = ("name", "kind", "connection", "tenant", "database", "expected_version")


def source_args(op: str, fields: dict):
    """The tool and arguments a typed source_* call sends (AIKOQL-001; corpus surface
    source_args). A connection is a reference, env:NAME or file:/path: a literal is refused
    INVALID_ARGUMENT here, before anything is sent, and the error does not repeat it."""
    def bad(why):
        return McpError(code="INVALID_ARGUMENT", message=f"source_{op}: {why}",
                        suggestion="Name the secret by reference: env:NAME or file:/path.")
    if op not in ("register", "update", "remove", "list"):
        raise bad("unknown operation")
    f = {k: v for k, v in fields.items() if v is not None and v != ""}
    clear = bool(f.pop("clear_database", False))
    if clear and op != "update":
        raise bad("clear_database is for update only")
    if clear and "database" in f:
        raise bad("set database or clear_database, not both")
    if op != "list" and not f.get("name"):
        raise bad("name is required")
    if op == "register" and not (f.get("kind") and f.get("connection")):
        raise bad("kind and connection are required")
    conn = f.get("connection")
    if conn is not None and not (isinstance(conn, str) and conn.startswith(("env:", "file:"))):
        raise bad("connection must be a reference, env:NAME or file:/path; a literal is not sent")
    options = f.get("options") or {}
    if options and op in ("remove", "list"):
        raise bad("takes no options")
    for k in options:
        if k in _SOURCE_TYPED or k == "clear_database":
            raise bad(f"options may not set {k}")
    keep = {"register": _SOURCE_TYPED[:5], "update": _SOURCE_TYPED,
            "remove": ("name", "tenant"), "list": ("tenant",)}[op]
    args = {k: f[k] for k in keep if k in f}
    if clear:
        args["database"] = None
    args.update(options)
    return f"source_{op}", args


def decode_session_identity(result: dict) -> Optional[dict]:
    """The session identity an initialize result (``_meta.session``) or a session/init result
    (``session``) reports — agent_id, run_id, tenant, roles, identity_source (SDK-07); None when
    it reports none."""
    if not isinstance(result, dict):
        return None
    s = result.get("session")
    if not isinstance(s, dict):
        meta = result.get("_meta")
        s = meta.get("session") if isinstance(meta, dict) else None
    if not isinstance(s, dict):
        return None

    def text(k):
        return s[k] if isinstance(s.get(k), str) else ""

    roles = s.get("roles")
    # each member on its own: a wrong type reads as unset; an empty tenant/run_id is unset
    return {
        "agent_id": text("agent_id"),
        "run_id": text("run_id") or None,
        "tenant": text("tenant") or None,
        "roles": [r for r in roles if isinstance(r, str)] if isinstance(roles, list) else [],
        "identity_source": text("identity_source"),
    }


def decode_tool_envelope(result: dict, name: str = "t"):
    """The tools/call result frame's payload. The frame's isError decides failure, never the
    payload's own field names (SDK-03): True fails; False, absent or None succeeds; any other value
    is malformed (ValueError). The text is the first content element that is a dict with a str
    ``text`` (other blocks are skipped; "" when there is none); structuredContent is not read. A
    success is that text whole (ValueError when it is not JSON); a failure is the server's
    {ok: false, error: {...}} envelope as McpError, each field read on its own, or INTERNAL when the
    text is not that envelope. The failed text is kept exactly as ``McpError.raw``."""
    if not isinstance(result, dict):
        raise ValueError(f"tool {name} answered a result that is not an object")
    content = result.get("content")
    text = next((b["text"] for b in content if isinstance(b, dict) and isinstance(b.get("text"), str)),
                "") if isinstance(content, list) else ""
    failed = result.get("isError")
    if failed is True:
        raise _tool_failure(name, text)
    if failed is not None and failed is not False:  # identity: 0 == False, but 0 is not a boolean
        raise ValueError(f"tool {name} answered isError {failed!r}, not a boolean")
    return parse_payload(text)


def _tool_failure(name: str, text: str) -> McpError:
    """A failed tool's text as McpError: the {ok: false, error: {...}} envelope's fields, each read on
    its own (code only as a non-empty str, else INTERNAL), or INTERNAL when the text is not that
    envelope. ``raw`` is the text exactly."""
    try:
        body = json.loads(text)
    except ValueError:
        body = None
    err = body.get("error") if isinstance(body, dict) and body.get("ok") is False else None
    if isinstance(err, dict):
        def s(k):
            return err[k] if isinstance(err.get(k), str) else ""
        e = McpError(s("code") or CODE_INTERNAL, s("message"), err.get("retryable") is True,
                     s("suggestion"), s("leader") or None)
    else:
        e = McpError(CODE_INTERNAL, f"tool {name} failed without an error envelope")
    e.raw = text
    return e


class McpClient:
    """JSON-RPC 2.0 client for aikoql over TCP."""

    def __init__(self, host: str = "127.0.0.1", port: int = 9090, token: Optional[str] = None,
                 tls: Optional[ssl.SSLContext] = None):
        self._query_features_lock = threading.Lock()
        self._query_features_checked = False
        self._query_features_schema = None
        self.host = host
        self.port = port
        # SDK-07: the session identity the server last reported (initialize, session_init)
        self._identity: Optional[dict] = None
        # the request id _identity came from: an initialize sent sets it (and clears _identity),
        # and a reply to an earlier request is late and never replaces it
        self._identity_id = 0
        # P3-M1 servers require a --tcp-token: it rides initialize params.
        self.token = token
        # A server started with --tls-cert/--tls-key: the context's trust
        # anchors verify its certificate for `host` before the token is sent
        # (ssl.create_default_context() for public CAs, cafile= for a private
        # one). Kept for the NOT_LEADER re-dial. Its floor is raised to TLS 1.2
        # (never lowered): Python 3.9's default context can still allow 1.0/1.1.
        if tls is not None and tls.minimum_version < ssl.TLSVersion.TLSv1_2:
            tls.minimum_version = ssl.TLSVersion.TLSv1_2
        self.tls = tls
        self._sock: Optional[socket.socket] = None
        self._buf = b""
        # The transport died (EOF / over-cap frame / write failure): a
        # later call fails fast with UNAVAILABLE instead of dialing a dead
        # socket (§7 principle 11). A fresh connect() clears it.
        self._dead = False
        self._next_id = 0
        # replayed when a NOT_LEADER hint moves the client (MRFC-0080 R5b)
        self._timeout = 5.0
        self._init_args = ("aikoql-py", None)

    def connect(self, timeout: float = 5.0) -> "McpClient":
        self._timeout = timeout
        sock = socket.create_connection((self.host, self.port), timeout=timeout)
        if self.tls is not None:
            try:
                sock = self.tls.wrap_socket(sock, server_hostname=self.host)
            except BaseException:
                sock.close()
                raise
        self._sock = sock
        self._sock.settimeout(timeout)
        self._dead = False
        return self

    def close(self):
        if self._sock:
            try:
                self._sock.close()
            except OSError:
                pass
            self._sock = None

    def __enter__(self):
        return self.connect()

    def __exit__(self, *args):
        self.close()

    # -- JSON-RPC core --------------------------------------------------

    def _send(self, payload: dict):
        frame = json.dumps(payload, default=str) + "\n"
        self._sock.sendall(frame.encode("utf-8"))

    def _recv(self, strict: bool = False) -> dict:
        while True:
            # Check if we already have a full line in buffer.
            if b"\n" in self._buf:
                line, self._buf = self._buf.split(b"\n", 1)
                text = line.decode("utf-8").strip()
                if not text:
                    continue
                frame = parse_frame(text)
                if not isinstance(frame, dict):
                    if strict:
                        # a valid-JSON non-object while a stream is open is a
                        # protocol violation, never noise
                        raise McpError(code=CODE_PROTOCOL_ERROR,
                                       message="aikoql: non-object frame while streaming")
                    # valid JSON but not an object (a number, string, array,
                    # null): malformed — never a response, never a notify
                    continue
                return frame
            chunk = self._sock.recv(4096)
            if not chunk:
                # EOF: the server (or the fault proxy) closed — latch so a
                # later call fails fast instead of reading a dead socket.
                self._dead = True
                raise McpError(
                    code=CODE_UNAVAILABLE,
                    message="the server closed the connection",
                    suggestion="Connect again.",
                )
            self._buf += chunk
            if len(self._buf) > MAX_FRAME:
                # §19: the cap trips mid-accumulation, before an
                # unterminated line can grow the buffer past the bound.
                # The stream is desynced — latch.
                self._dead = True
                raise McpError(
                    code=CODE_FRAME_TOO_LARGE,
                    message="response frame exceeds the 1 MiB cap",
                    suggestion="The server sent an over-cap frame; reconnect.",
                )

    def _rpc(self, method: str, params: Optional[dict] = None,
             timeout: Optional[float] = None) -> dict:
        return self._rpc_id(method, params, timeout)[0]

    def _rpc_id(self, method: str, params: Optional[dict] = None,
                timeout: Optional[float] = None) -> Tuple[dict, int]:
        """_rpc, also returning the request's id (ids are assigned in send order)."""
        if self._sock is None or self._dead:
            # A call on a closed (or transport-failed) client fails
            # observably (§7 principle 11: a dead connection never
            # deadlocks the caller) and a fresh connect() recovers it.
            raise McpError(
                code=CODE_UNAVAILABLE,
                message="the client is closed",
                suggestion="Connect again.",
            )
        self._next_id += 1
        rid = self._next_id
        if method == "initialize":
            # a handshake sent replaces the identity: until its reply there is none, and a reply
            # to any earlier request is late
            self._identity, self._identity_id = None, rid
        req = {"jsonrpc": "2.0", "id": rid, "method": method}
        if params is not None:
            req["params"] = params
        self._send(req)
        resp = self._recv_response(rid, timeout)
        if resp.get("error") is not None:  # a null error is no error
            raise McpError.from_rpc_error(resp["error"])
        return resp.get("result", resp), rid

    def _remember_identity(self, result: dict, request_id: int) -> None:
        """Keep the identity a successful handshake result reports (none leaves none), unless
        the reply is late: its request was sent before the one the current identity came from,
        or before the latest initialize."""
        if request_id >= self._identity_id:
            self._identity, self._identity_id = decode_session_identity(result), request_id

    @staticmethod
    def _deadline_error(expected_id: int, timeout: float) -> McpError:
        return McpError(
            code=CODE_TIMEOUT,
            message=f"no response for request {expected_id} within {timeout}s",
            retryable=True,
            suggestion="Retry with backoff; the request may have "
                       "committed.",
        )

    def _recv_response(self, expected_id: int,
                       timeout: Optional[float] = None) -> dict:
        """Read frames until the response for expected_id arrives.

        Serialized-but-ID-based (§3.3): a notification or id-less frame is
        never a response, a stale id (duplicate or late, < expected) is
        skipped, an impossible response (id > expected, or non-numeric) is
        a protocol violation, and a malformed frame is never misread as
        the response. A missing response is TIMEOUT (retryable).
        """
        deadline = None if timeout is None else time.monotonic() + timeout
        while True:
            if deadline is not None and time.monotonic() >= deadline:
                raise self._deadline_error(expected_id, timeout)
            try:
                frame = self._recv()
            except socket.timeout:
                if deadline is None:
                    raise
                continue  # bounded by the deadline check above
            except ValueError:
                continue  # malformed frame — never a response
            if deadline is not None and time.monotonic() >= deadline:
                # The frame arrived after the deadline: as good as missing
                # — the frozen TIMEOUT, never a late delivery (the socket
                # timeout is not per-call, so the check rides the frame).
                raise self._deadline_error(expected_id, timeout)
            rid = frame.get("id")
            if rid is None:
                continue  # notification / id-less frame
            if not isinstance(rid, int):
                raise McpError(
                    code=CODE_PROTOCOL_ERROR,
                    message=f"response id {rid!r} is not an integer",
                    suggestion="Check SDK/server version pairing.",
                )
            if rid < expected_id:
                continue  # stale: duplicate or late response
            if rid > expected_id:
                raise McpError(
                    code=CODE_PROTOCOL_ERROR,
                    message=f"response id {rid} does not match request "
                            f"{expected_id}",
                    suggestion="Check SDK/server version pairing.",
                )
            return frame

    # -- MCP protocol ---------------------------------------------------

    def initialize(self, client_name: str = "aikoql-py", client_version: Optional[str] = None):
        self._init_args = (client_name, client_version)
        if client_version is None:
            client_version = _default_client_version()
        params = {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": client_name, "version": client_version},
        }
        if self.token:
            params["token"] = self.token
        # a handshake replaces the identity: until it succeeds there is none
        self._identity = None
        result, rid = self._rpc_id("initialize", params)
        # P5-M12 (ND-12): fail fast on a server older than the contract
        # minimum (docs/version-compatibility.md). A newer server is fine —
        # forward-compatible optimism, no upper bound.
        server_version = (
            result.get("serverInfo", {}) or {}
        ).get("version", "")
        if _parse_version(server_version) < _parse_version(MIN_SERVER_VERSION):
            raise McpError(
                code=CODE_VERSION_MISMATCH,
                message=(
                    f"server version {server_version!r} is older than the SDK "
                    f"minimum {MIN_SERVER_VERSION}"
                ),
                retryable=False,
                suggestion="Upgrade the aikoql server to a supported version",
            )
        self._remember_identity(result, rid)
        return result

    def list_tools(self) -> list:
        """Every tool the server lists for this session, following nextCursor (SDK-02). A server
        without tools/list raises McpError with ``rpc_code`` -32601, never an empty list. On a
        server running the core tool profile, a tool outside the listed groups is not listed."""
        tools, seen, cursor = [], set(), None
        for pages in itertools.count(1):
            page, nxt = decode_tools_page(
                self._rpc("tools/list", {"cursor": cursor} if cursor else None))
            tools.extend(page)
            if nxt is None:
                return tools
            if nxt in seen:
                raise McpError(CODE_INTERNAL, f"tools/list repeated the cursor {nxt!r}")
            if pages >= MAX_TOOL_PAGES:
                raise McpError(CODE_INTERNAL, f"tools/list sent more than {MAX_TOOL_PAGES} pages")
            seen.add(nxt)
            cursor = nxt

    def preflight(self, required) -> list:
        """The names in ``required`` the server does not list; empty when all are there. Calls
        none of them (SDK-02)."""
        return missing_tools(self.list_tools(), required)

    def identity(self) -> Optional[dict]:
        """The session identity the server last reported (initialize, session_init): agent_id,
        run_id, tenant, roles and identity_source — "token" when the server assigned it from
        --tcp-token (TCP; a client cannot change it), "client" when it is the stdio caller's own.
        None before the handshake. Makes no request (SDK-07)."""
        me = self._identity  # read once: initialize may clear it from another thread meanwhile
        return None if me is None else dict(me, roles=list(me["roles"]))

    def session_init(self, agent_id: Optional[str] = None, run_id: Optional[str] = None,
                     tenant: Optional[str] = None, roles: Optional[List[str]] = None):
        """Establish session identity (MRFC-0040). Subsequent calls inherit it.

        P3-M1: on TCP the identity is server-assigned by --tcp-token, so
        agent_id must be omitted there (only run_id is per-session).
        """
        params: Dict[str, Any] = {}
        if agent_id:
            params["agent_id"] = agent_id
        if run_id:
            params["run_id"] = run_id
        if tenant:
            params["tenant"] = tenant
        if roles:
            params["roles"] = roles
        result, rid = self._rpc_id("session/init", params)
        self._remember_identity(result, rid)
        return result

    def call_tool(self, name: str, arguments: Optional[dict] = None) -> dict:
        """Call an MCP tool. Returns the parsed data payload.

        MRFC-0080 R5b: refused with NOT_LEADER and a leader hint, the client
        reconnects to that leader, re-runs initialize and retries the call
        once; it then stays on the leader. session_init identity is not
        replayed.
        """
        try:
            return self._call_tool_once(name, arguments)
        except McpError as e:
            if e.code != CODE_NOT_LEADER or not e.leader:
                raise
            self._follow(e.leader)
            return self._call_tool_once(name, arguments)

    def _follow(self, leader: str):
        host, _, port = leader.rpartition(":")
        self.close()
        self.host, self.port = host.strip("[]"), int(port)
        self.connect(self._timeout)
        self.initialize(*self._init_args)
        # the new leader may list a different aikoql schema (SDK-06)
        self._query_features_checked = False
        self._query_features_schema = None

    def _call_tool_once(self, name: str, arguments: Optional[dict] = None) -> dict:
        params: Dict[str, Any] = {"name": name}
        if arguments:
            params["arguments"] = arguments
        return decode_tool_envelope(self._rpc("tools/call", params), name)

    # -- Tool wrappers (high-level API) ---------------------------------

    def begin(self, txn_id: Optional[str] = None) -> "Transaction":
        """Open a transaction (§3.5). A generated 32-hex id by default;
        pass one to retry the same begin idempotently (P5-M20).
        """
        if txn_id is None:
            txn_id = uuid.uuid4().hex
        self.call_tool("txn_begin", {"txn_id": txn_id})
        return Transaction(self, txn_id)

    def remember(self, type_name: str, properties: Optional[dict] = None,
                 koid: Optional[str] = None, subject: Optional[str] = None,
                 note: Optional[str] = None, idempotency_key: Optional[str] = None,
                 embed: bool = False, **kwargs) -> dict:
        args: Dict[str, Any] = {"type_name": type_name}
        if properties:
            args["properties"] = properties
        if koid:
            args["koid"] = koid
        if subject:
            args["subject"] = subject
        if note:
            args["note"] = note
        if idempotency_key:
            args["idempotency_key"] = idempotency_key
        if embed:
            args["embed"] = True
        args.update(kwargs)
        return self.call_tool("remember", args)

    def get(self, koid: str, subject: Optional[str] = None) -> dict:
        args: Dict[str, Any] = {"koid": koid}
        if subject:
            args["subject"] = subject
        return self.call_tool("get", args)

    def forget(self, koid: str, mode: str = "tombstone", subject: Optional[str] = None) -> dict:
        args: Dict[str, Any] = {"koid": koid, "mode": mode}
        if subject:
            args["subject"] = subject
        return self.call_tool("forget", args)

    def find_similar(self, text: Optional[str] = None, vector: Optional[List[float]] = None,
                     type_name: Optional[str] = None, k: int = 10,
                     fusion: Optional[str] = None, subject: Optional[str] = None,
                     wait_for_freshness_ms: Optional[int] = None,
                     embedding_model: Optional[str] = None, *, route: Optional[str] = None,
                     linked_entities: Optional[List[str]] = None, rel_type: Optional[str] = None,
                     direction: Optional[str] = None, max_hops: Optional[int] = None) -> dict:
        args: Dict[str, Any] = {}
        if text:
            args["text"] = text
        if vector:
            args["vector"] = vector
        if type_name:
            args["type_name"] = type_name
        args["k"] = k
        if fusion:
            args["fusion"] = fusion
        if subject:
            args["subject"] = subject
        if wait_for_freshness_ms is not None:
            args["wait_for_freshness_ms"] = wait_for_freshness_ms
        if embedding_model is not None:
            args["embedding_model"] = embedding_model
        if route is not None:
            args["route"] = route
        if linked_entities is not None:
            args["linked_entities"] = linked_entities
        if rel_type is not None:
            args["rel_type"] = rel_type
        if direction is not None:
            args["direction"] = direction
        if max_hops is not None:
            args["max_hops"] = max_hops
        return self.call_tool("find_similar", args)

    def aikoql(self, query: str, subject: Optional[str] = None,
               params: Optional[Dict[str, Any]] = None) -> dict:
        """Deprecated: use query(QueryParams(...)) (SDK-05)."""
        return self.query(QueryParams(query=query, subject=subject, params=params))

    def query(self, p: QueryParams) -> dict:
        """Run one typed query (SDK-05): canonical semantic rows by
        default, raw rows with mode=QueryMode.RAW, a plan-only answer with
        explain=True."""
        args = build_query_args(p)  # client-side validation runs before the probe
        self._ensure_query_features(p.mode, p.explain)
        return self.call_tool("aikoql", args)

    def _ensure_query_features(self, mode, explain):
        """SDK-06: once per client, verify the server's aikoql tool
        declares the requested option fields. An old server (-32601) or a
        missing tool/property/schema is VERSION_MISMATCH and no query is
        sent. Plain queries never probe."""
        if mode is None and not explain:
            return
        with self._query_features_lock:
            if self._query_features_checked:
                schema = self._query_features_schema
            else:
                try:
                    tools = self.list_tools()
                except McpError as e:
                    # a transport failure is not a schema mismatch — it
                    # must surface as itself, never as VERSION_MISMATCH
                    if e.code in ("IO", CODE_TIMEOUT, CODE_UNAVAILABLE):
                        raise
                    raise McpError(
                        code=CODE_VERSION_MISMATCH,
                        message=f"tools/list failed, so the aikoql options cannot be verified: {e.message}")
                schema = None
                for tool in tools:
                    if tool.get("name") == "aikoql":
                        schema = tool.get("inputSchema")
                        break
                if schema is None:
                    raise McpError(code=CODE_VERSION_MISMATCH,
                                   message="the server does not list the aikoql tool — the options cannot be verified")
                self._query_features_schema = schema
                self._query_features_checked = True
        if not isinstance(schema, dict) or not isinstance(schema.get("properties"), dict):
            raise McpError(code=CODE_VERSION_MISMATCH,
                           message="the server's aikoql inputSchema declares no properties — the options cannot be verified")
        props = schema["properties"]
        if mode is not None:
            m = props.get("mode")
            if not isinstance(m, dict):
                raise McpError(code=CODE_VERSION_MISMATCH,
                               message="the server's aikoql tool has no mode option — upgrade the server or omit the mode")
            enum_values = m.get("enum")
            if not isinstance(enum_values, list) or mode.value not in enum_values:
                raise McpError(code=CODE_VERSION_MISMATCH,
                               message=f"the server's aikoql tool has no {mode.value!r} in its mode enum")
        if explain:
            e = props.get("explain")
            if not isinstance(e, dict) or e.get("type") != "boolean":
                raise McpError(code=CODE_VERSION_MISMATCH,
                               message="the server's aikoql tool declares no boolean explain option — upgrade the server or omit explain")

    def prepare(self, query: str) -> "PreparedStatement":
        """Prepare a statement (§3.6): validates the query client-side and
        extracts its :name placeholders. Compiles on every execute until a
        native prepare protocol lands."""
        from aikoql.prepared import PreparedStatement, _PLACEHOLDER

        if not query.strip():
            raise McpError(
                code=CODE_INVALID_ARGUMENT,
                message="prepared statement query is empty",
                suggestion="Pass a non-empty AikoQL query.",
            )
        params = []
        seen = set()
        for m in _PLACEHOLDER.finditer(query):
            if m.group(1) and m.group(1) not in seen:
                seen.add(m.group(1))
                params.append(m.group(1))
        return PreparedStatement(self, query, tuple(params))

    def relate(self, from_koid: str, to_koid: str, rel_type: str,
               subject: Optional[str] = None) -> dict:
        args = {"from": from_koid, "to": to_koid, "rel_type": rel_type}
        if subject:
            args["subject"] = subject
        return self.call_tool("relate", args)

    def traverse(self, koid: str, rel_type: Optional[str] = None, depth: int = 1,
                 subject: Optional[str] = None) -> dict:
        args: Dict[str, Any] = {"koid": koid, "depth": depth}
        if rel_type:
            args["rel_type"] = rel_type
        if subject:
            args["subject"] = subject
        return self.call_tool("traverse", args)

    def batch(self, operations: List[dict]) -> dict:
        return self.call_tool("batch", {"operations": operations})

    def health(self) -> dict:
        return self.call_tool("health", {})

    def discover_schema(self):
        """SDK-04: the typed discover_schema profile; the raw payload
        stays reachable through ``raw``."""
        return decode_schema_profile(self.call_tool("discover_schema", {}))

    def source_register(self, name: str, kind: str, connection: str,
                        tenant: Optional[str] = None, database: Optional[str] = None,
                        **options) -> dict:
        """Register a source at runtime (admin only). ``connection`` is env:NAME or file:/path;
        the server tests it before storing anything. ``options``: sample_limit, max_containers,
        timeout_secs, import_max_rows, profile_max_bytes, exclude, reveal."""
        return self.call_tool(*source_args("register", {
            "name": name, "kind": kind, "connection": connection, "tenant": tenant,
            "database": database, "options": options}))

    def source_update(self, name: str, connection: Optional[str] = None,
                      tenant: Optional[str] = None, database: Optional[str] = None,
                      expected_version: Optional[int] = None, clear_database: bool = False,
                      **options) -> dict:
        """Change a registered source; ``expected_version`` makes a stale update a conflict and
        ``clear_database`` clears the stored database."""
        return self.call_tool(*source_args("update", {
            "name": name, "connection": connection, "tenant": tenant, "database": database,
            "expected_version": expected_version, "clear_database": clear_database,
            "options": options}))

    def source_remove(self, name: str, tenant: Optional[str] = None) -> dict:
        """Remove a registered source; one an ontology still maps is refused FAILED_PRECONDITION."""
        return self.call_tool(*source_args("remove", {"name": name, "tenant": tenant}))

    def source_list(self, tenant: Optional[str] = None) -> dict:
        """The scope's sources, configured and registered, without their secrets."""
        return self.call_tool(*source_args("list", {"tenant": tenant}))

    def decide(self, koid: str, decision: str, rationale: str = "",
               confidence: float = 1.0) -> dict:
        return self.call_tool("decide", {
            "koid": koid, "decision": decision,
            "rationale": rationale, "confidence": confidence,
        })

    def agent_memory(self, agent_id: str, key: Optional[str] = None,
                     value: Any = None, ttl: int = 3600) -> dict:
        args: Dict[str, Any] = {"agent_id": agent_id}
        if key is not None:
            args["key"] = key
        if value is not None:
            args["value"] = value
        args["ttl"] = ttl
        return self.call_tool("agent_memory", args)

    def metrics(self) -> dict:
        return self.call_tool("metrics", {})

    def trace(self, koid: str, subject: Optional[str] = None) -> dict:
        args: Dict[str, Any] = {"koid": koid}
        if subject:
            args["subject"] = subject
        return self.call_tool("trace", args)

    def explain(self, koid: str, version: Optional[int] = None,
                subject: Optional[str] = None) -> dict:
        args: Dict[str, Any] = {"koid": koid}
        if version is not None:
            args["version"] = version
        if subject:
            args["subject"] = subject
        return self.call_tool("explain", args)

    def query_rows(self, p: QueryParams):
        """SDK-10: one typed query as decoded StreamRow(chunk, index, row)
        values, yielded lazily in chunk order. Explain is refused
        client-side."""
        if not isinstance(p, QueryParams):
            raise McpError(code=CODE_INVALID_ARGUMENT,
                           message="aikoql: query_rows requires QueryParams")
        args = build_query_args(p)  # validation before the probe
        if p.explain:
            raise McpError(code=CODE_INVALID_ARGUMENT,
                           message="aikoql: query_rows does not accept explain")
        self._ensure_query_features(p.mode, False)
        resp = self._rpc("aikoql/stream", args)
        head = decode_stream_chunk(resp)
        if head.chunk != 0:
            raise McpError(code=CODE_PROTOCOL_ERROR,
                           message="aikoql: the stream's first chunk is not 0")
        if head.total_chunks is None:
            raise McpError(code=CODE_PROTOCOL_ERROR,
                           message="aikoql: the stream head has no total_chunks")
        expected = 1
        received = 1
        for i, row in enumerate(head.results):
            yield StreamRow(chunk=head.chunk, index=i, row=row)
        if head.total_chunks <= 1:
            return
        while received < head.total_chunks:
            try:
                frame = self._recv(strict=True)
            except socket.timeout:
                raise McpError(code=CODE_TIMEOUT,
                               message="no response within the deadline",
                               retryable=True,
                               suggestion="Retry with backoff; the request may have committed.")
            except (ValueError, json.JSONDecodeError):
                raise McpError(code=CODE_PROTOCOL_ERROR,
                               message="aikoql: non-JSON frame while streaming")
            if frame.get("method") != "notifications/notify":
                continue  # an unrelated event while streaming is never an error
            p = frame.get("params")
            if not isinstance(p, dict):
                raise McpError(code=CODE_PROTOCOL_ERROR,
                               message="aikoql: malformed notify while streaming")
            ch = decode_stream_chunk(p)
            if ch.stream_id != head.stream_id:
                continue  # another stream's frame — not ours
            if ch.chunk != expected:
                raise McpError(code=CODE_PROTOCOL_ERROR,
                               message="aikoql: stream chunk out of order")
            expected += 1
            received += 1
            for i, row in enumerate(ch.results):
                yield StreamRow(chunk=ch.chunk, index=i, row=row)
            if ch.done:
                break

    def aikoql_stream(self, query: str, subject: Optional[str] = None):
        """Streaming query — yields result chunks incrementally (MRFC-0040 #5).

        Usage:
            for chunk in client.aikoql_stream("MATCH Task RETURN *"):
                for row in chunk["results"]:
                    process(row)
        """
        params: Dict[str, Any] = {"query": query}
        if subject:
            params["subject"] = subject

        resp = self._rpc("aikoql/stream", params)
        stream_id = resp["stream_id"]
        yield resp  # first chunk

        # Read subsequent notification frames until done.
        total = resp.get("total_chunks", 1)
        received = 1
        while received < total:
            try:
                frame = self._recv(strict=True)
            except socket.timeout:
                raise McpError(code=CODE_TIMEOUT,
                               message="no response within the deadline",
                               retryable=True,
                               suggestion="Retry with backoff; the request may have committed.")
            except (ValueError, json.JSONDecodeError):
                raise McpError(code=CODE_PROTOCOL_ERROR,
                               message="aikoql: non-JSON frame while streaming")
            p = _stream_notify(frame, stream_id)
            if p is None:
                continue
            yield p
            received += 1
            if p.get("done"):
                break
