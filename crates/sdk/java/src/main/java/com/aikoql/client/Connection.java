package com.aikoql.client;

import java.security.SecureRandom;
import java.util.ArrayList;
import java.util.HashSet;
import java.util.HexFormat;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.locks.ReentrantLock;

// One MCP JSON-RPC session to an aikoql server: newline frames, id
// correlation, the tools/call envelope — the frozen §3.3 semantics (a
// smaller id is skipped, a larger id is PROTOCOL_ERROR, deadline/aborted
// reads map to the retryable TIMEOUT, a call on a closed session is
// UNAVAILABLE before the transport is touched). One in-flight call per
// session: calls serialize on a lock, and a stream holds it for its whole
// life. Mirrors crates/sdk/typescript/src/client.ts (the Go and Rust wire
// layers are the same contract). The transport is private to the session:
// the D-15 native protocol replacement touches only Transport.
public final class Connection implements AutoCloseable {
    private static final SecureRandom RNG = new SecureRandom();

    /** The frozen §3.3 correlation verdicts, restated (the Go corr*
     * constants): smaller ids skip, larger ids are PROTOCOL_ERROR, equal
     * ids match. */
    enum Corr { SKIP, PROTOCOL, MATCH }

    /** The frozen §3.3 correlation rules: a smaller id is skipped (id-less,
     * notification, duplicate, or late — never an error), a larger id is
     * PROTOCOL_ERROR, equal ids match. */
    static Corr classifyID(long want, long got) {
        if (got < want) return Corr.SKIP;
        if (got > want) return Corr.PROTOCOL;
        return Corr.MATCH;
    }

    /** Replaced when a NOT_LEADER hint moves the session (MRFC-0080 R5b);
     * always under {@code lock}. */
    Transport transport;
    final ReentrantLock lock = new ReentrantLock();
    /** SDK-07: the session identity the server last reported (initialize, sessionInit). */
    private volatile SessionIdentity identity;
    /** The request id {@code identity} came from, under {@code lock}: an initialize sent sets it
     * (and clears the identity), and a reply to an earlier request is late and never replaces it. */
    private long identityId;
    private int nextId;
    private boolean closed;
    private String token;
    private String name = "aikoql-java";
    private String version = AikoqlClient.VERSION;

    /** The TLS a leader hint is re-dialed with too (null: plaintext). */
    private final javax.net.ssl.SSLContext tls;

    Connection(String addr, javax.net.ssl.SSLContext tls) {
        this.tls = tls;
        this.transport = Transport.connect(addr, AikoqlClient.DIAL_TIMEOUT_MS, tls);
    }

    /** Sends the --tcp-token credential in the initialize handshake
     * (required by every TCP server since P3-M1). */
    public Connection withToken(String token) {
        this.token = token;
        return this;
    }

    /** Sets the MCP client identity advertised at initialize. */
    public Connection withClientInfo(String name, String version) {
        this.name = name;
        this.version = version;
        return this;
    }

    /** Closes the session. Safe to call more than once. */
    @Override
    public void close() {
        lock.lock();
        try {
            closed = true;
            transport.close();
        } finally {
            lock.unlock();
        }
    }

    /** Sends one JSON-RPC request and returns its result frame, skipping
     * pushed notifications by id correlation (§3.3). The lock is held by
     * the caller. */
    private Json.Value request(String method, Map<String, Object> params, Deadline dl)
            throws AikoqlException {
        if (closed) throw AikoqlException.unavailable();
        long id = ++nextId;
        if ("initialize".equals(method)) {
            // a handshake sent replaces the identity: until its reply there is none, and a reply
            // to any earlier request is late
            identity = null;
            identityId = id;
        }
        Map<String, Object> frame = new LinkedHashMap<>();
        frame.put("jsonrpc", "2.0");
        frame.put("id", id);
        frame.put("method", method);
        if (params != null) frame.put("params", params);
        try {
            transport.write(Json.stringify(Json.from(frame)));
        } catch (AikoqlException e) {
            closed = true; // the transport is gone — latch
            throw e;
        }
        try {
            for (;;) {
                String line = transport.readLine(dl);
                if (line == null) {
                    // The server closed (or half-closed): latch — later
                    // calls fail fast with UNAVAILABLE instead of dialing
                    // a dead socket.
                    closed = true;
                    throw AikoqlException.io("connection closed by the server");
                }
                Json.Value resp;
                try {
                    resp = Json.parse(line);
                } catch (AikoqlException e) {
                    continue; // tolerate non-JSON noise frames
                }
                Json.Value ridV = Json.dotGet(resp, "id");
                if (!(ridV instanceof Json.Num n)) continue; // not our numeric correlation
                long rid = (long) n.v();
                switch (classifyID(id, rid)) {
                    // id-less, notification, duplicate, or late — never an error
                    case SKIP -> { continue; }
                    case PROTOCOL -> throw AikoqlException.protocolError(id, rid);
                    case MATCH -> { }
                }
                Json.Value err = Json.dotGet(resp, "error");
                if (isError(err)) throw rpcError(err);
                Json.Value result = Json.dotGet(resp, "result");
                return result == null ? Json.Null.NULL : result;
            }
        } catch (AikoqlException e) {
            if (ErrorCodes.FRAME_TOO_LARGE.equals(e.getCode())) {
                closed = true; // the stream is desynced — latch
            }
            throw e;
        }
    }

    /** A dead transport poisons the session: every later call fails fast
     * with UNAVAILABLE before the wire is touched (§19). Package-private
     * for ResultSet, which owns the stream read path. */
    void latchClosed() {
        closed = true;
    }

    /** An RPC-level error keeps only code/message; codes normalize to
     * their string form (string-encoded and numeric codes both occur). A
     * data.code string is the server's application code (SDK-012) and wins
     * over the protocol number. */
    static AikoqlException rpcError(Json.Value e) {
        String code = "";
        String rpc = "";
        String message = "";
        if (e instanceof Json.Obj o) {
            rpc = protocolNumber(o.fields.get("code"));
            code = rpc;
            message = o.fields.get("message") instanceof Json.Str m ? m.v() : "";
            if (Json.dotGet(o, "data.code") instanceof Json.Str app && !app.v().isEmpty()) {
                code = app.v();
            }
        }
        return new AikoqlException(code.isEmpty() ? ErrorCodes.INTERNAL : code, message).withRpcCode(rpc);
    }

    /** error.code as the protocol number, in decimal: only a JSON integer literal (no fraction,
     * no exponent, not a string) within ±(2^53-1), the range every SDK reads exactly; otherwise ""
     * (no number). */
    static String protocolNumber(Json.Value code) {
        if (!(code instanceof Json.Num n) || n.literal() == null
                || !n.literal().matches("-?(0|[1-9][0-9]*)")) {
            return "";
        }
        try {
            long v = Long.parseLong(n.literal());
            // a range test, not Math.abs: Math.abs(Long.MIN_VALUE) is still negative
            long max = (1L << 53) - 1;
            return v >= -max && v <= max ? Long.toString(v) : "";
        } catch (NumberFormatException outOfRange) {
            return "";
        }
    }

    /** A response's error member makes it a failure unless it is absent or null (any other shape
     * is a failure: a non-object error is INTERNAL, never skipped). */
    static boolean isError(Json.Value err) {
        return err != null && !(err instanceof Json.Null);
    }

    /** Mirrors the Go SDK's dotted-int tuple: non-numeric segments become
     * -1 (never >=). */
    static int[] parseVersion(String v) {
        String[] parts = v.split("\\.");
        int[] out = new int[parts.length];
        for (int i = 0; i < parts.length; i++) {
            try {
                out[i] = Integer.parseInt(parts[i]);
            } catch (NumberFormatException e) {
                out[i] = -1;
            }
        }
        return out;
    }

    /** Compares two dotted version tuples segment by segment. */
    static boolean versionLess(int[] a, int[] b) {
        for (int i = 0; i < Math.min(a.length, b.length); i++) {
            if (a[i] != b[i]) return a[i] < b[i];
        }
        return a.length < b.length;
    }

    /** Performs the MCP handshake (protocol version, client info, token)
     * and enforces the ND-12 version contract: a server older than
     * MIN_SERVER_VERSION fails fast with VERSION_MISMATCH. */
    public void initialize(Deadline dl) throws AikoqlException {
        Map<String, Object> params = new LinkedHashMap<>();
        params.put("protocolVersion", "2024-11-05");
        params.put("capabilities", new LinkedHashMap<String, Object>());
        Map<String, Object> ci = new LinkedHashMap<>();
        ci.put("name", name);
        ci.put("version", version);
        params.put("clientInfo", ci);
        if (token != null) params.put("token", token);
        Json.Value raw;
        long sent;
        identity = null; // a handshake replaces the identity: until it succeeds there is none
        lock.lock();
        try {
            raw = request("initialize", params, dl);
            sent = nextId; // this request's id: no other request runs while the lock is held
        } finally {
            lock.unlock();
        }
        String server = Json.jsonStr(Json.dotGet(raw, "serverInfo.version"));
        if (versionLess(parseVersion(server), parseVersion(AikoqlClient.MIN_SERVER_VERSION))) {
            throw AikoqlException.versionMismatch(server);
        }
        rememberIdentity(raw, sent);
    }

    /** Keeps the identity a successful handshake result reports (none leaves none), unless the
     * reply is late: its request (id) was sent before the one the current identity came from, or
     * before the latest initialize. */
    void rememberIdentity(Json.Value raw, long id) {
        SessionIdentity reported = decodeSessionIdentity(raw);
        lock.lock();
        try {
            if (id >= identityId) {
                identity = reported;
                identityId = id;
            }
        } finally {
            lock.unlock();
        }
    }

    /** Every tool the server lists for this session, following nextCursor (SDK-02). A server
     * without tools/list throws AikoqlException with rpc code -32601, never an empty list. On a
     * server running the core tool profile, a tool outside the listed groups is not listed. */
    public List<ToolInfo> listTools(Deadline dl) throws AikoqlException {
        List<ToolInfo> tools = new ArrayList<>();
        Set<String> seen = new HashSet<>();
        String cursor = null;
        lock.lock();
        try {
            for (int pages = 1; ; pages++) {
                ToolsPage page = decodeToolsPage(
                        request("tools/list", cursor == null ? null : Map.of("cursor", cursor), dl));
                tools.addAll(page.tools());
                if (page.next() == null) return List.copyOf(tools);
                if (!seen.add(page.next())) {
                    throw new AikoqlException(ErrorCodes.INTERNAL,
                            "tools/list repeated the cursor \"" + page.next() + "\"");
                }
                if (pages >= MAX_TOOL_PAGES) {
                    throw new AikoqlException(ErrorCodes.INTERNAL,
                            "tools/list sent more than " + MAX_TOOL_PAGES + " pages");
                }
                cursor = page.next();
            }
        } finally {
            lock.unlock();
        }
    }

    /** The names in {@code required} the server does not list; empty when all are there. Calls
     * none of them (SDK-02). */
    public List<String> preflight(List<String> required, Deadline dl) throws AikoqlException {
        return missingTools(listTools(dl), required);
    }

    /** Bounds one listing: a server that never stops sending new cursors gets INTERNAL, not
     * unbounded work (SDK-02). */
    static final int MAX_TOOL_PAGES = 256;

    /** One tools/list result page: its tools and the next page's cursor (null on the last). */
    record ToolsPage(List<ToolInfo> tools, String next) {}

    /** One MCP tools/list result page (an entry without a string name is skipped); a page
     * without a tools array throws INTERNAL. (corpus surface tools_page) */
    static ToolsPage decodeToolsPage(Json.Value result) throws AikoqlException {
        if (!(Json.dotGet(result, "tools") instanceof Json.Arr list)) {
            throw new AikoqlException(ErrorCodes.INTERNAL, "tools/list answered without a tools list");
        }
        List<ToolInfo> tools = new ArrayList<>();
        for (Json.Value t : list.items) {
            if (!(t instanceof Json.Obj o) || !(o.fields.get("name") instanceof Json.Str name)
                    || name.v().isEmpty()) {
                continue;
            }
            Json.Value schema = o.fields.get("inputSchema");
            tools.add(new ToolInfo(name.v(), text(o, "description", ""),
                    schema == null ? Json.parse("{}") : schema));
        }
        Json.Value cursor = Json.dotGet(result, "nextCursor");
        if (cursor != null && !(cursor instanceof Json.Null) && !(cursor instanceof Json.Str)) {
            // a cursor that is not a string is malformed: ending the listing there would hide tools
            throw new AikoqlException(ErrorCodes.INTERNAL,
                    "tools/list answered with a nextCursor that is not a string");
        }
        String next = cursor instanceof Json.Str c && !c.v().isEmpty() ? c.v() : null;
        return new ToolsPage(List.copyOf(tools), next);
    }

    /** The names in {@code required} the listing lacks, in the order asked, each once. */
    static List<String> missingTools(List<ToolInfo> listed, List<String> required) {
        Set<String> have = new HashSet<>();
        for (ToolInfo t : listed) have.add(t.name());
        List<String> missing = new ArrayList<>();
        for (String name : required) {
            if (have.add(name)) missing.add(name); // absent: name it, once
        }
        return List.copyOf(missing);
    }

    /** The session identity the server last reported (initialize, sessionInit); null before the
     * handshake. Makes no request (SDK-07). */
    public SessionIdentity identity() {
        return identity;
    }

    /** Establishes session identity (MRFC-0040); subsequent calls inherit
     * it. On TCP the identity is server-assigned by --tcp-token, so
     * agent_id must be omitted there — only run_id is per-session. */
    public void sessionInit(String agentId, String runId, String tenant, List<String> roles,
                            Deadline dl) throws AikoqlException {
        Map<String, Object> args = new LinkedHashMap<>();
        if (agentId != null) args.put("agent_id", agentId);
        if (runId != null) args.put("run_id", runId);
        if (tenant != null) args.put("tenant", tenant);
        if (roles != null) args.put("roles", roles);
        lock.lock();
        try {
            rememberIdentity(request("session/init", args, dl), nextId);
        } finally {
            lock.unlock();
        }
    }

    /** Calls any registered MCP tool by name and returns its data payload —
     * the escape hatch for tools without a typed wrapper here.
     *
     * <p>MRFC-0080 R5b: refused with NOT_LEADER and a leader hint, the
     * session reconnects to that leader, re-runs {@link #initialize} and
     * retries the call once; it then stays on the leader. Session identity
     * from {@link #sessionInit} is not replayed. */
    public Json.Value callTool(String name, Map<String, Object> args, Deadline dl)
            throws AikoqlException {
        try {
            return callToolOnce(name, args, dl);
        } catch (AikoqlException e) {
            String leader = e.getLeader();
            if (!"NOT_LEADER".equals(e.getCode()) || leader == null) throw e;
            follow(leader, dl);
            return callToolOnce(name, args, dl);
        }
    }

    /** Replaces the transport with one to the leader at {@code addr} and
     * re-runs the handshake. */
    private void follow(String addr, Deadline dl) throws AikoqlException {
        Transport next = Transport.connect(addr, AikoqlClient.DIAL_TIMEOUT_MS, tls);
        lock.lock();
        try {
            transport.close();
            transport = next;
            closed = false;
        } finally {
            lock.unlock();
        }
        initialize(dl);
        // the new leader may list a different aikoql schema (SDK-06)
        queryFeaturesChecked = false;
        queryFeaturesSchema = null;
    }

    private Json.Value callToolOnce(String name, Map<String, Object> args, Deadline dl)
            throws AikoqlException {
        Map<String, Object> params = new LinkedHashMap<>();
        params.put("name", name);
        if (args != null) params.put("arguments", args);
        Json.Value raw;
        lock.lock();
        try {
            raw = request("tools/call", params, dl);
        } finally {
            lock.unlock();
        }
        return decodeToolEnvelope(name, raw);
    }

    /** The session identity an initialize result (_meta.session) or a session/init result
     * (session) reports; null when it reports none. (corpus surface identity) */
    static SessionIdentity decodeSessionIdentity(Json.Value result) {
        Json.Value s = Json.dotGet(result, "session");
        if (!(s instanceof Json.Obj)) s = Json.dotGet(result, "_meta.session");
        if (!(s instanceof Json.Obj o)) return null;
        List<String> roles = new ArrayList<>();
        if (o.fields.get("roles") instanceof Json.Arr a) {
            for (Json.Value r : a.items) {
                if (r instanceof Json.Str str) roles.add(str.v());
            }
        }
        // each member on its own: a wrong type reads as unset; an empty tenant/run_id is unset
        String run = text(o, "run_id", "");
        String tenant = text(o, "tenant", "");
        return new SessionIdentity(
                text(o, "agent_id", ""), run.isEmpty() ? null : run, tenant.isEmpty() ? null : tenant,
                List.copyOf(roles), text(o, "identity_source", ""));
    }

    private static String text(Json.Obj o, String key, String absent) {
        return o.fields.get(key) instanceof Json.Str s ? s.v() : absent;
    }

    /** The pure tools/call envelope decode. The frame's isError decides failure, never the
     * payload's own field names (SDK-03): true fails; false, absent or null succeeds; any other
     * value is malformed (JSON). The text is the first content element that is an object with a
     * string text (other blocks are skipped; "" when there is none); structuredContent is not read.
     * A success is that text whole; a failure is the server's {ok:false, error:{...}} envelope as
     * the mapped error, each field read on its own, or INTERNAL when the text is not that
     * envelope, the raw text kept exactly either way. */
    static Json.Value decodeToolEnvelope(String toolName, Json.Value raw)
            throws AikoqlException {
        if (!(raw instanceof Json.Obj result)) {
            throw AikoqlException.json("tool " + toolName + " answered a result that is not an object");
        }
        String text = "";
        if (result.fields.get("content") instanceof Json.Arr content) {
            for (Json.Value b : content.items) {
                if (b instanceof Json.Obj o && o.fields.get("text") instanceof Json.Str t) {
                    text = t.v();
                    break;
                }
            }
        }
        Json.Value flag = result.fields.get("isError");
        if (flag instanceof Json.Bool f && f.v()) throw toolFailure(toolName, text);
        if (flag != null && !(flag instanceof Json.Null) && !(flag instanceof Json.Bool)) {
            throw AikoqlException.json("tool " + toolName + " answered isError "
                    + Json.stringify(flag) + ", not a boolean");
        }
        Json.Value payload;
        try {
            payload = Json.parse(text);
        } catch (AikoqlException e) {
            throw AikoqlException.json(e.getMessage());
        }
        if (!finite(payload)) {
            throw AikoqlException.json("tool " + toolName
                    + " payload holds a number outside f64's range");
        }
        return payload;
    }

    /** Every number in the value is one f64 holds (the parser reads one it cannot as infinite). */
    private static boolean finite(Json.Value v) {
        if (v instanceof Json.Num n) return !Double.isInfinite(n.v());
        if (v instanceof Json.Arr a) return a.items.stream().allMatch(Connection::finite);
        if (v instanceof Json.Obj o) return o.fields.values().stream().allMatch(Connection::finite);
        return true;
    }

    /** A failed tool's text as the mapped error: the {ok:false, error:{...}} envelope's fields, each
     * read on its own (code only as a non-empty string, else INTERNAL), or INTERNAL when the text
     * is not that envelope. The raw text is kept exactly. */
    private static AikoqlException toolFailure(String toolName, String text) {
        Json.Value err = null;
        try {
            Json.Value body = Json.parse(text);
            if (Json.dotGet(body, "ok") instanceof Json.Bool ok && !ok.v()) {
                err = Json.dotGet(body, "error");
            }
        } catch (AikoqlException notJson) {
            // not the error envelope: an INTERNAL failure below
        }
        if (!(err instanceof Json.Obj o)) {
            return new AikoqlException(
                    "INTERNAL", "tool " + toolName + " failed without an error envelope")
                    .withRaw(text);
        }
        String code = text(o, "code", "");
        String leader = text(o, "leader", "");
        return new AikoqlException(code.isEmpty() ? ErrorCodes.INTERNAL : code, text(o, "message", ""),
                o.fields.get("retryable") instanceof Json.Bool rb && rb.v(),
                text(o, "suggestion", ""), null, leader.isEmpty() ? null : leader).withRaw(text);
    }

    /** Runs a streaming query. Yields the response frame (the first data
     * chunk — for total_chunks == 1 there is no notify at all), then each
     * notify chunk until its done flag. Closing the set (or an abort
     * mid-read) cancels the read and releases the session — the session
     * must not be shared while the stream is open (the Go SDK's caveat,
     * inherited). */
    public ResultSet queryStream(String query, String subject, Deadline dl)
            throws AikoqlException {
        Map<String, Object> params = new LinkedHashMap<>();
        params.put("query", query);
        if (!subject.isEmpty()) params.put("subject", subject);
        return streamWithArgs(params, dl);
    }

    /** The stream pump over explicit wire arguments (SDK-10: queryRows
     * carries params/mode through this). */
    private ResultSet streamWithArgs(Map<String, Object> params, Deadline dl)
            throws AikoqlException {
        lock.lock();
        try {
            if (closed) throw AikoqlException.unavailable();
            long id = ++nextId;
            Map<String, Object> frame = new LinkedHashMap<>();
            frame.put("jsonrpc", "2.0");
            frame.put("id", id);
            frame.put("method", "aikoql/stream");
            frame.put("params", params);
            try {
                transport.write(Json.stringify(Json.from(frame)));
            } catch (AikoqlException e) {
                closed = true; // the transport is gone — latch
                throw e;
            }
            return new ResultSet(this, id, dl);
        } catch (RuntimeException e) {
            lock.unlock();
            throw e;
        }
    }

    // — Typed wrappers — the canonical Database API surface over the MCP
    // tools (crates/sdk/go/tools.go is the schema source).

    /** Commits a knowledge object (or a new version of one). */
    public Json.Value remember(String typeName, String koid, Map<String, Object> properties,
                               Deadline dl) throws AikoqlException {
        Map<String, Object> args = new LinkedHashMap<>();
        args.put("type_name", typeName);
        if (koid != null) args.put("koid", koid);
        if (properties != null) args.put("properties", properties);
        return callTool("remember", args, dl);
    }

    /** Fetches a knowledge object by KOID. */
    public Json.Value get(String koid, String subject, Deadline dl) throws AikoqlException {
        Map<String, Object> args = new LinkedHashMap<>();
        args.put("koid", koid);
        if (!subject.isEmpty()) args.put("subject", subject);
        return callTool("get", args, dl);
    }

    /** Tombstones ("tombstone") or legally erases ("erase") a knowledge
     * object, audit-preserving. */
    public Json.Value forget(String koid, String mode, String subject, Deadline dl)
            throws AikoqlException {
        Map<String, Object> args = new LinkedHashMap<>();
        args.put("koid", koid);
        args.put("mode", mode);
        if (!subject.isEmpty()) args.put("subject", subject);
        return callTool("forget", args, dl);
    }

    /** Runs hybrid recall and returns the scored hits. */
    public Json.Value findSimilar(String text, Long waitForFreshnessMs, Deadline dl)
            throws AikoqlException {
        Map<String, Object> args = new LinkedHashMap<>();
        if (text != null) args.put("text", text);
        if (waitForFreshnessMs != null) args.put("wait_for_freshness_ms", waitForFreshnessMs);
        Json.Value raw = callTool("find_similar", args, dl);
        Json.Value results = Json.dotGet(raw, "results");
        return results == null ? new Json.Arr() : results;
    }

    /** Runs an AikoQL query and returns the raw result rows. */
    public Json.Value aikoql(String query, String subject, Deadline dl) throws AikoqlException {
        return aikoql(query, subject, null, dl);
    }

    /** Runs a query whose ":name" placeholders the server binds from params
     * (a value is data: the server refuses one that would change the query). */
    public Json.Value aikoql(String query, String subject, Map<String, Object> params, Deadline dl)
            throws AikoqlException {
        Map<String, Object> args = new LinkedHashMap<>();
        args.put("query", query);
        if (!subject.isEmpty()) args.put("subject", subject);
        if (params != null) args.put("params", params);
        return callTool("aikoql", args, dl);
    }

    /** Links two knowledge objects. */
    public Json.Value relate(String from, String to, String relType, String subject, Deadline dl)
            throws AikoqlException {
        Map<String, Object> args = new LinkedHashMap<>();
        args.put("from", from);
        args.put("to", to);
        args.put("rel_type", relType);
        if (!subject.isEmpty()) args.put("subject", subject);
        return callTool("relate", args, dl);
    }

    /** Walks the relationship graph from a KOID. */
    public Json.Value traverse(String koid, String relType, String subject, long depth,
                               Deadline dl) throws AikoqlException {
        Map<String, Object> args = new LinkedHashMap<>();
        args.put("koid", koid);
        args.put("depth", depth);
        if (!relType.isEmpty()) args.put("rel_type", relType);
        if (!subject.isEmpty()) args.put("subject", subject);
        return callTool("traverse", args, dl);
    }

    /** Returns the server health payload. */
    public Json.Value health(Deadline dl) throws AikoqlException {
        return callTool("health", null, dl);
    }

    /** SDK-10: one typed query as decoded StreamRow(chunk, index, row)
     * values, iterated lazily in chunk order. Explain is refused
     * client-side. */
    public StreamRows queryRows(QueryParams p, Deadline dl) throws AikoqlException {
        if (p == null) {
            throw AikoqlException.invalidArgument("aikoql: queryRows requires QueryParams");
        }
        if (p.explain()) {
            throw AikoqlException.invalidArgument("aikoql: queryRows does not accept explain");
        }
        Map<String, Object> args = buildQueryArgs(p); // validation before the probe
        ensureQueryFeatures(p.mode(), false, dl);
        ResultSet rs = streamWithArgs(args, dl);
        return new StreamRows(rs);
    }

    /** SDK-05: runs one typed query — canonical semantic rows by default,
     * raw rows with QueryMode.RAW, a plan-only answer with explain. */
    public Json.Value query(QueryParams p, Deadline dl) throws AikoqlException {
        Map<String, Object> args = buildQueryArgs(p); // validation before the probe
        ensureQueryFeatures(p.mode(), p.explain(), dl);
        return callTool("aikoql", args, dl);
    }

    /** Renders the wire arguments for one query; an invalid value is
     * INVALID_ARGUMENT before any wire call. */
    public static Map<String, Object> buildQueryArgs(QueryParams p) throws AikoqlException {
        if (p == null || p.query() == null || p.query().isEmpty()) {
            throw AikoqlException.invalidArgument("aikoql: query must be a non-empty string");
        }
        if (p.subject() != null && !(p.subject() instanceof String)) {
            throw AikoqlException.invalidArgument("aikoql: subject must be a string");
        }
        Map<String, Object> args = new java.util.LinkedHashMap<>();
        args.put("query", p.query());
        if (p.params() != null) args.put("params", p.params());
        if (p.subject() != null && !p.subject().isEmpty()) args.put("subject", p.subject());
        if (p.mode() != null) args.put("mode", p.mode().wire);
        if (p.explain()) args.put("explain", true);
        return args;
    }

    /** SDK-06: once per connection, verify the server's aikoql tool
     * declares the requested option fields. An old server (-32601) or a
     * missing tool/property/schema is VERSION_MISMATCH and no query is
     * sent. Plain queries never probe. */
    private void ensureQueryFeatures(QueryMode mode, boolean explain, Deadline dl)
            throws AikoqlException {
        if (mode == null && !explain) return;
        synchronized (queryFeaturesLock) {
            if (!queryFeaturesChecked) {
                try {
                    for (ToolInfo tool : listTools(dl)) {
                        if (tool.name().equals("aikoql")) {
                            queryFeaturesSchema = tool.inputSchema();
                            break;
                        }
                    }
                } catch (AikoqlException e) {
                    // a transport failure is not a schema mismatch — it
                    // must surface as itself, never as VERSION_MISMATCH
                    if (e.getCode().equals("IO") || e.getCode().equals(ErrorCodes.TIMEOUT)
                            || e.getCode().equals(ErrorCodes.UNAVAILABLE)) {
                        throw e;
                    }
                    throw new AikoqlException(ErrorCodes.VERSION_MISMATCH,
                            "tools/list failed, so the aikoql options cannot be verified: "
                                    + e.getMessage());
                }
                if (queryFeaturesSchema == null) {
                    throw new AikoqlException(ErrorCodes.VERSION_MISMATCH,
                            "the server does not list the aikoql tool — the options cannot be verified");
                }
                queryFeaturesChecked = true;
            }
        }
        Json.Value props = Json.dotGet(queryFeaturesSchema, "properties");
        if (!(props instanceof Json.Obj propsObj)) {
            throw new AikoqlException(ErrorCodes.VERSION_MISMATCH,
                    "the server's aikoql inputSchema declares no properties — the options cannot be verified");
        }
        if (mode != null) {
            Json.Value m = propsObj.fields.get("mode");
            if (!(m instanceof Json.Obj modeObj)) {
                throw new AikoqlException(ErrorCodes.VERSION_MISMATCH,
                        "the server's aikoql tool has no mode option — upgrade the server or omit the mode");
            }
            Json.Value enumV = modeObj.fields.get("enum");
            boolean found = false;
            if (enumV instanceof Json.Arr arr) {
                for (Json.Value v : arr.items) {
                    if (v instanceof Json.Str vs && vs.v().equals(mode.wire)) {
                        found = true;
                        break;
                    }
                }
            }
            if (!found) {
                throw new AikoqlException(ErrorCodes.VERSION_MISMATCH,
                        "the server's aikoql tool has no \"" + mode.wire + "\" in its mode enum");
            }
        }
        if (explain) {
            Json.Value e = propsObj.fields.get("explain");
            boolean isBoolean = false;
            if (e instanceof Json.Obj eObj) {
                Json.Value t = eObj.fields.get("type");
                if (t instanceof Json.Str ts && ts.v().equals("boolean")) isBoolean = true;
            }
            if (!isBoolean) {
                throw new AikoqlException(ErrorCodes.VERSION_MISMATCH,
                        "the server's aikoql tool declares no boolean explain option — upgrade the server or omit explain");
            }
        }
    }

    private final Object queryFeaturesLock = new Object();
    private boolean queryFeaturesChecked = false;
    private Json.Value queryFeaturesSchema = null;

    /** SDK-10: decodes one stream frame strictly: malformed is
     * PROTOCOL_ERROR, never skipped. */
    public static StreamChunk decodeStreamChunk(Json.Value payload) throws AikoqlException {
        if (!(payload instanceof Json.Obj doc)) {
            throw new AikoqlException(ErrorCodes.PROTOCOL_ERROR,
                    "aikoql: stream frame is not an object");
        }
        Json.Value sidV = doc.fields.get("stream_id");
        if (!(sidV instanceof Json.Str sid) || sid.v().isEmpty()) {
            throw new AikoqlException(ErrorCodes.PROTOCOL_ERROR,
                    "aikoql: stream frame stream_id is not a non-empty string");
        }
        Json.Value chunkV = doc.fields.get("chunk");
        if (!(chunkV instanceof Json.Num num) || !isIntegerLiteral(num) || num.v() < 0
                || num.v() > Integer.MAX_VALUE) {
            throw new AikoqlException(ErrorCodes.PROTOCOL_ERROR,
                    "aikoql: stream frame chunk is not a non-negative integer");
        }
        int chunk = (int) ((Json.Num) chunkV).v();
        Json.Value resultsV = doc.fields.get("results");
        if (!(resultsV instanceof Json.Arr arr)) {
            throw new AikoqlException(ErrorCodes.PROTOCOL_ERROR,
                    "aikoql: stream frame results is not an array");
        }
        boolean done = false;
        Json.Value doneV = doc.fields.get("done");
        if (doneV != null) {
            if (!(doneV instanceof Json.Bool b)) {
                throw new AikoqlException(ErrorCodes.PROTOCOL_ERROR,
                        "aikoql: stream frame done is not a boolean");
            }
            done = b.v();
        }
        Integer total = null;
        Json.Value totalV = doc.fields.get("total_chunks");
        if (totalV != null) {
            if (!(totalV instanceof Json.Num tNum) || !isIntegerLiteral(tNum) || tNum.v() < 0
                    || tNum.v() > Integer.MAX_VALUE) {
                throw new AikoqlException(ErrorCodes.PROTOCOL_ERROR,
                        "aikoql: stream frame total_chunks is not a non-negative integer");
            }
            total = (int) tNum.v();
        }
        return new StreamChunk(sid.v(), chunk, done, total, arr.items);
    }

    /** Returns the typed schema-discovery profile (SDK-04); the raw payload
     * stays reachable through {@link SchemaProfile#raw()}. */
    public SchemaProfile discoverSchema(Deadline dl) throws AikoqlException {
        return decodeSchemaProfile(callTool("discover_schema", null, dl));
    }

    /** Decodes the server shape strictly: a malformed payload is an
     * AikoqlException, never a partial or empty success. */
    public static SchemaProfile decodeSchemaProfile(Json.Value payload) throws AikoqlException {
        if (!(payload instanceof Json.Obj doc)) {
            throw AikoqlException.internal("discover_schema answered a malformed payload: the payload is not an object");
        }
        Json.Value typesV = doc.fields.get("types");
        if (!(typesV instanceof Json.Arr arr) || !arr.items.stream().allMatch(Json.Str.class::isInstance)) {
            throw AikoqlException.internal("discover_schema answered a malformed payload: types is not an array of strings");
        }
        java.util.List<String> types = new java.util.ArrayList<>();
        for (Json.Value item : arr.items) {
            types.add(((Json.Str) item).v());
        }
        java.util.Map<String, SchemaTypeInfo> typeInfo = new java.util.LinkedHashMap<>();
        Json.Value tiV = doc.fields.get("type_info");
        if (tiV != null) {
            if (!(tiV instanceof Json.Obj ti)) {
                throw AikoqlException.internal("discover_schema answered a malformed payload: type_info is not an object");
            }
            for (java.util.Map.Entry<String, Json.Value> e : ti.fields.entrySet()) {
                if (!(e.getValue() instanceof Json.Obj entry)) {
                    throw AikoqlException.internal("discover_schema answered a malformed payload: a type_info entry is not an object");
                }
                Json.Value countV = entry.fields.get("count");
                if (!(countV instanceof Json.Num num) || !isIntegerLiteral(num) || num.v() < 0) {
                    throw AikoqlException.internal("discover_schema answered a malformed payload: a type_info count is not a non-negative integer");
                }
                typeInfo.put(e.getKey(), new SchemaTypeInfo((long) num.v()));
            }
        }
        int totalTypes;
        Json.Value ttV = doc.fields.get("total_types");
        if (ttV != null) {
            if (!(ttV instanceof Json.Num num) || !isIntegerLiteral(num) || num.v() < 0 || num.v() > Integer.MAX_VALUE) {
                throw AikoqlException.internal("discover_schema answered a malformed payload: total_types is not a non-negative integer");
            }
            totalTypes = (int) num.v();
        } else {
            totalTypes = types.size();
        }
        return new SchemaProfile(java.util.List.copyOf(types), typeInfo, totalTypes, payload);
    }

    private static boolean isIntegerLiteral(Json.Num num) {
        if (num.literal() != null) {
            // a wire literal with a fraction, exponent or sign is not an
            // integer, however it rounds; null literal (built in code)
            // falls back to the value check
            return num.literal().matches("[0-9]+");
        }
        return num.v() == Math.rint(num.v()) && !Double.isInfinite(num.v());
    }

    /** Registers a source at runtime (admin only): name, kind and connection are required. The
     * server tests the connection before it stores anything (AIKOQL-001). */
    public Json.Value sourceRegister(SourceParams p, Deadline dl) throws AikoqlException {
        SourceCall c = sourceArgs("register", p);
        return callTool(c.tool(), c.arguments(), dl);
    }

    /** Changes a registered source; an expected version makes a stale update a conflict. */
    public Json.Value sourceUpdate(SourceParams p, Deadline dl) throws AikoqlException {
        SourceCall c = sourceArgs("update", p);
        return callTool(c.tool(), c.arguments(), dl);
    }

    /** Removes a registered source; one an ontology still maps is refused FAILED_PRECONDITION. */
    public Json.Value sourceRemove(String name, String tenant, Deadline dl) throws AikoqlException {
        SourceCall c = sourceArgs("remove", new SourceParams().name(name).tenant(tenant));
        return callTool(c.tool(), c.arguments(), dl);
    }

    /** The scope's sources, configured and registered, without their secrets. */
    public Json.Value sourceList(String tenant, Deadline dl) throws AikoqlException {
        SourceCall c = sourceArgs("list", new SourceParams().tenant(tenant));
        return callTool(c.tool(), c.arguments(), dl);
    }

    /** The tool and arguments of a typed source call. */
    record SourceCall(String tool, Map<String, Object> arguments) {}

    private static final List<String> SOURCE_TYPED =
            List.of("name", "kind", "connection", "tenant", "database", "expected_version", "clear_database");

    /** The tool and arguments a typed source call sends. A connection is a reference, env:NAME
     * or file:/path: a literal is refused INVALID_ARGUMENT before anything is sent, and the error
     * does not repeat it. (corpus surface source_args) */
    static SourceCall sourceArgs(String op, SourceParams p) {
        String tool = "source_" + op;
        java.util.function.Function<String, AikoqlException> bad =
                why -> AikoqlException.invalidArgument(tool + ": " + why);
        if (!List.of("register", "update", "remove", "list").contains(op)) {
            throw bad.apply("unknown operation");
        }
        if (!op.equals("list") && !given(p.name)) throw bad.apply("name is required");
        if (op.equals("register") && !(given(p.kind) && given(p.connection))) {
            throw bad.apply("kind and connection are required");
        }
        if (given(p.connection) && !(p.connection.startsWith("env:") || p.connection.startsWith("file:"))) {
            throw bad.apply("connection must be a reference, env:NAME or file:/path; a literal is not sent");
        }
        if (p.clearDatabase && !op.equals("update")) throw bad.apply("clear_database is for update only");
        if (p.clearDatabase && given(p.database)) {
            throw bad.apply("set database or clear_database, not both");
        }
        if (!p.options.isEmpty() && (op.equals("remove") || op.equals("list"))) {
            throw bad.apply("takes no options");
        }
        for (String k : p.options.keySet()) {
            if (SOURCE_TYPED.contains(k)) throw bad.apply("options may not set " + k);
        }
        Map<String, Object> args = new LinkedHashMap<>();
        boolean full = op.equals("register") || op.equals("update");
        if (given(p.name)) args.put("name", p.name);
        if (full && given(p.kind)) args.put("kind", p.kind);
        if (full && given(p.connection)) args.put("connection", p.connection);
        if (given(p.tenant)) args.put("tenant", p.tenant);
        if (full && given(p.database)) args.put("database", p.database);
        else if (p.clearDatabase) args.put("database", null);
        if (op.equals("update") && p.expectedVersion != null) args.put("expected_version", p.expectedVersion);
        if (op.equals("list")) args.remove("name");
        args.putAll(p.options);
        return new SourceCall(tool, args);
    }

    private static boolean given(String s) {
        return s != null && !s.isEmpty();
    }

    /** Returns the server's metrics. */
    public Json.Value metrics(Deadline dl) throws AikoqlException {
        return callTool("metrics", null, dl);
    }

    /** Returns the full lineage of a fact (versions + events). */
    public Json.Value trace(String koid, String subject, Deadline dl) throws AikoqlException {
        Map<String, Object> args = new LinkedHashMap<>();
        args.put("koid", koid);
        if (!subject.isEmpty()) args.put("subject", subject);
        return callTool("trace", args, dl);
    }

    /** Returns the explanation payload for a KO version. */
    public Json.Value explain(String koid, String subject, Long version, Deadline dl)
            throws AikoqlException {
        Map<String, Object> args = new LinkedHashMap<>();
        args.put("koid", koid);
        if (version != null) args.put("version", version);
        if (!subject.isEmpty()) args.put("subject", subject);
        return callTool("explain", args, dl);
    }

    /** Opens a transaction. With no id a random 32-hex id is generated;
     * passing one retries the same begin idempotently (P5-M20). */
    public Transaction begin(String txnId, Deadline dl) throws AikoqlException {
        byte[] raw = new byte[16];
        RNG.nextBytes(raw);
        String id = txnId != null ? txnId : HexFormat.of().formatHex(raw);
        Map<String, Object> args = new LinkedHashMap<>();
        args.put("txn_id", id);
        callTool("txn_begin", args, dl);
        return new Transaction(this, id);
    }

    /** Prepares a query client-side (the §3.6 prepared statement). */
    public PreparedStatement prepare(String query) {
        return new PreparedStatement(this, query);
    }
}
