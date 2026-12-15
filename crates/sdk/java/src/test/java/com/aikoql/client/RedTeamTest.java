package com.aikoql.client;

// PR 14 red-team attacks (SDK-01/04/05/06/09/10/11).
// These assert the shared contracts in docs/DATABASE-API.md,
// docs/version-compatibility.md and docs/error-codes.md. A failing test
// records a defect with the observed behavior in its message; nothing is
// fixed here.

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.io.BufferedReader;
import java.io.IOException;
import java.io.InputStreamReader;
import java.io.OutputStream;
import java.net.InetAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CopyOnWriteArrayList;
import org.junit.jupiter.api.Test;

class RedTeamTest {

    interface Responder {
        List<Object> respond(Json.Obj req);
    }

    record Chunk(byte[] data, long delayMs) {}

    static final Object CLOSE = new Object();
    static final String VALID_INPUT_SCHEMA =
            "{\"type\":\"object\",\"properties\":{\"query\":{\"type\":\"string\"},"
            + "\"mode\":{\"type\":\"string\",\"enum\":[\"semantic\",\"raw\"]},"
            + "\"explain\":{\"type\":\"boolean\"}}}";
    static final String VALID_SCHEMA =
            "{\"name\":\"aikoql\",\"description\":\"query\",\"inputSchema\":" + VALID_INPUT_SCHEMA + "}";
    static final String OLD_SCHEMA =
            "{\"name\":\"aikoql\",\"description\":\"query\",\"inputSchema\":"
            + "{\"type\":\"object\",\"properties\":{\"query\":{\"type\":\"string\"}}}}";

    static byte[] bytes(String s) {
        return (s + "\n").getBytes(StandardCharsets.UTF_8);
    }

    static ServerSocket wire(Responder responder, List<String> methods) throws IOException {
        ServerSocket ss = new ServerSocket(0, 50, InetAddress.getByName("127.0.0.1"));
        Thread t = new Thread(() -> {
            try (Socket sock = ss.accept();
                    BufferedReader in = new BufferedReader(
                            new InputStreamReader(sock.getInputStream(), StandardCharsets.UTF_8));
                    OutputStream out = sock.getOutputStream()) {
                String line;
                while ((line = in.readLine()) != null) {
                    Json.Value v;
                    try {
                        v = Json.parse(line);
                    } catch (AikoqlException e) {
                        continue;
                    }
                    if (!(v instanceof Json.Obj req)) continue;
                    if (methods != null) {
                        methods.add(Json.jsonStr(req.fields.get("method")));
                    }
                    boolean close = false;
                    for (Object act : responder.respond(req)) {
                        if (act == CLOSE) {
                            close = true;
                            break;
                        }
                        byte[] data;
                        long delay = 0;
                        if (act instanceof Chunk c) {
                            data = c.data();
                            delay = c.delayMs();
                        } else if (act instanceof byte[] b) {
                            data = b;
                        } else {
                            data = bytes(act.toString());
                        }
                        if (delay > 0) {
                            try {
                                Thread.sleep(delay);
                            } catch (InterruptedException ignored) {
                            }
                        }
                        out.write(data);
                        out.flush();
                    }
                    if (close) break;
                }
            } catch (IOException ignored) {
            }
        }, "redteam-wire");
        t.setDaemon(true);
        t.start();
        return ss;
    }

    static long id(Json.Obj req) {
        return Scripted.num(req.fields.get("id"));
    }

    static String initJson(Json.Obj req) {
        return Scripted.respond(id(req), AikoqlClient.MIN_SERVER_VERSION);
    }

    static String toolSuccess(Json.Obj req, String dataJson) {
        return Scripted.toolResult(id(req), dataJson);
    }

    static String toolsList(Json.Obj req, String... tools) {
        return "{\"jsonrpc\":\"2.0\",\"id\":" + id(req)
                + ",\"result\":{\"tools\":[" + String.join(",", tools) + "]}}";
    }

    static String aikoqlTool(String inputSchemaJson) {
        return "{\"name\":\"aikoql\",\"description\":\"query\",\"inputSchema\":" + inputSchemaJson + "}";
    }

    static String streamHead(Json.Obj req, int chunk, int total, String resultsJson) {
        return "{\"jsonrpc\":\"2.0\",\"id\":" + id(req)
                + ",\"result\":{\"stream_id\":\"s\",\"chunk\":" + chunk
                + ",\"total_chunks\":" + total + ",\"results\":" + resultsJson + "}}";
    }

    static String streamHeadRaw(Json.Obj req, String resultJson) {
        return "{\"jsonrpc\":\"2.0\",\"id\":" + id(req) + ",\"result\":" + resultJson + "}";
    }

    static String notify(int chunk, String resultsJson, String doneJsonOrNull) {
        String done = doneJsonOrNull == null ? "" : ",\"done\":" + doneJsonOrNull;
        return "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/notify\",\"params\":"
                + "{\"stream_id\":\"s\",\"chunk\":" + chunk + ",\"results\":" + resultsJson + done + "}}";
    }

    static Connection dial(ServerSocket srv) {
        return AikoqlClient.dial("127.0.0.1:" + srv.getLocalPort());
    }

    record QueryOutcome(AikoqlException exc, Throwable other, List<String> methods) {}

    static QueryOutcome runQueryCase(String schemaJson, boolean toolAbsent, Json.Value toolsError,
            QueryParams p) throws IOException {
        List<String> methods = new CopyOnWriteArrayList<>();
        try (ServerSocket srv = wire(req -> {
            String m = Json.jsonStr(req.fields.get("method"));
            if ("initialize".equals(m)) {
                return List.of((Object) initJson(req));
            }
            if ("tools/list".equals(m)) {
                if (toolsError != null) {
                    return List.of((Object) ("{\"jsonrpc\":\"2.0\",\"id\":" + id(req)
                            + ",\"error\":" + Json.stringify(toolsError) + "}"));
                }
                if (toolAbsent) return List.of((Object) toolsList(req));
                return List.of((Object) toolsList(req, aikoqlTool(schemaJson)));
            }
            return List.of((Object) toolSuccess(req, "{\"results\":[]}"));
        }, methods)) {
            try (Connection c = dial(srv)) {
                c.initialize(new Deadline());
                try {
                    c.query(p, new Deadline());
                    return new QueryOutcome(null, null, methods);
                } catch (AikoqlException e) {
                    return new QueryOutcome(e, null, methods);
                } catch (Throwable t) {
                    return new QueryOutcome(null, t, methods);
                }
            }
        }
    }

    record RowsOutcome(List<StreamRow> rows, AikoqlException exc, Throwable other,
            List<String> methods, Json.Obj streamParams) {}

    static RowsOutcome runRowsCase(QueryParams p, Responder streamResponder) throws IOException {
        List<String> methods = new CopyOnWriteArrayList<>();
        List<Json.Obj> streamReqs = new CopyOnWriteArrayList<>();
        try (ServerSocket srv = wire(req -> {
            String m = Json.jsonStr(req.fields.get("method"));
            if ("initialize".equals(m)) return List.of((Object) initJson(req));
            if ("tools/list".equals(m)) {
                return List.of((Object) toolsList(req, VALID_SCHEMA));
            }
            if ("aikoql/stream".equals(m)) {
                streamReqs.add(req);
                if (streamResponder != null) return streamResponder.respond(req);
                return List.of((Object) streamHead(req, 0, 0, "[]"));
            }
            return List.of((Object) toolSuccess(req, "{\"results\":[]}"));
        }, methods)) {
            Json.Obj streamParams = null;
            try (Connection c = dial(srv)) {
                c.initialize(new Deadline());
                StreamRows rs = null;
                try {
                    rs = c.queryRows(p, new Deadline());
                    List<StreamRow> rows = new ArrayList<>();
                    while (rs.hasNext()) rows.add(rs.next());
                    if (!streamReqs.isEmpty()) {
                        streamParams = (Json.Obj) Json.dotGet(streamReqs.get(0), "params");
                    }
                    return new RowsOutcome(rows, null, null, methods, streamParams);
                } catch (AikoqlException e) {
                    if (!streamReqs.isEmpty()) {
                        streamParams = (Json.Obj) Json.dotGet(streamReqs.get(0), "params");
                    }
                    return new RowsOutcome(List.of(), e, null, methods, streamParams);
                } catch (Throwable t) {
                    return new RowsOutcome(List.of(), null, t, methods, streamParams);
                } finally {
                    if (rs != null) rs.close();
                }
            }
        }
    }

    static List<String> nonInit(List<String> methods) {
        List<String> out = new ArrayList<>();
        for (String m : methods) if (!"initialize".equals(m)) out.add(m);
        return out;
    }

    // ---- Surface 2: typed query -------------------------------------------

    @Test
    void queryValidatesBeforeProbe() throws Exception {
        List<String> failures = new ArrayList<>();
        Object[][] cases = {
            {"empty query + explain", new QueryParams("", null, null, null, true)},
            {"empty query + mode", new QueryParams("", null, null, QueryMode.RAW, false)},
        };
        for (Object[] tc : cases) {
            QueryOutcome o = runQueryCase(VALID_INPUT_SCHEMA, false, null, (QueryParams) tc[1]);
            List<String> wire = nonInit(o.methods());
            if (o.exc() == null || !ErrorCodes.INVALID_ARGUMENT.equals(o.exc().getCode())) {
                failures.add(tc[0] + ": want INVALID_ARGUMENT, got " + o.exc() + " / " + o.other()
                        + "; wire=" + wire);
            } else if (!wire.isEmpty()) {
                failures.add(tc[0] + ": invalid args made wire calls " + wire);
            }
        }
        QueryOutcome old = runQueryCase(
                "{\"type\":\"object\",\"properties\":{\"query\":{\"type\":\"string\"}}}",
                false, null, new QueryParams("", null, null, null, true));
        if (old.exc() == null || !ErrorCodes.INVALID_ARGUMENT.equals(old.exc().getCode())) {
            failures.add("old server empty query+explain: want INVALID_ARGUMENT before probe, got "
                    + old.exc() + "; wire=" + nonInit(old.methods()));
        }
        assertTrue(failures.isEmpty(), String.join("\n", failures));
    }

    @Test
    void queryNullParamsIsInvalidArgument() throws Exception {
        List<String> failures = new ArrayList<>();
        List<String> methods = new CopyOnWriteArrayList<>();
        try (ServerSocket srv = wire(req -> {
            String m = Json.jsonStr(req.fields.get("method"));
            if ("initialize".equals(m)) return List.of((Object) initJson(req));
            if ("tools/list".equals(m)) {
                return List.of((Object) toolsList(req, VALID_SCHEMA));
            }
            return List.of((Object) toolSuccess(req, "{\"results\":[]}"));
        }, methods)) {
            try (Connection c = dial(srv)) {
                c.initialize(new Deadline());
                for (String name : List.of("query", "queryRows")) {
                    try {
                        if (name.equals("query")) {
                            c.query(null, new Deadline());
                        } else {
                            c.queryRows(null, new Deadline());
                        }
                        failures.add(name + "(null): no exception");
                    } catch (AikoqlException e) {
                        if (!ErrorCodes.INVALID_ARGUMENT.equals(e.getCode())) {
                            failures.add(name + "(null): want INVALID_ARGUMENT, got " + e.getCode());
                        }
                    } catch (Throwable t) {
                        failures.add(name + "(null): want AikoqlException INVALID_ARGUMENT, got "
                                + t.getClass().getName() + ": " + t.getMessage());
                    }
                }
                // buildQueryArgs itself handles null with INVALID_ARGUMENT
                try {
                    Connection.buildQueryArgs(null);
                    failures.add("buildQueryArgs(null): no exception");
                } catch (AikoqlException e) {
                    assertEquals(ErrorCodes.INVALID_ARGUMENT, e.getCode());
                }
            }
        }
        assertTrue(failures.isEmpty(), String.join("\n", failures));
    }

    @Test
    void queryOptionSchemaCheckedStrictly() throws Exception {
        List<String> failures = new ArrayList<>();
        String base = "{\"type\":\"object\",\"properties\":{\"query\":{\"type\":\"string\"},";
        Object[][] cases = {
            {"mode property without enum", base + "\"mode\":{\"type\":\"string\"}}}",
                new QueryParams("q", null, null, QueryMode.RAW, false)},
            {"mode enum excludes raw", base + "\"mode\":{\"type\":\"string\",\"enum\":[\"semantic\"]}}}",
                new QueryParams("q", null, null, QueryMode.RAW, false)},
            {"explain property not boolean schema", base + "\"explain\":{\"type\":\"string\"}}}",
                new QueryParams("q", null, null, null, true)},
            {"explain property null", base + "\"explain\":null}}",
                new QueryParams("q", null, null, null, true)},
            {"properties non-object + mode", "{\"type\":\"object\",\"properties\":\"nope\"}",
                new QueryParams("q", null, null, QueryMode.RAW, false)},
            {"properties non-object + explain", "{\"type\":\"object\",\"properties\":\"nope\"}",
                new QueryParams("q", null, null, null, true)},
        };
        for (Object[] tc : cases) {
            QueryOutcome o = runQueryCase((String) tc[1], false, null, (QueryParams) tc[2]);
            List<String> wire = nonInit(o.methods());
            if (o.exc() == null || !ErrorCodes.VERSION_MISMATCH.equals(o.exc().getCode())) {
                failures.add(tc[0] + ": want VERSION_MISMATCH, got " + o.exc() + " / " + o.other()
                        + "; wire=" + wire);
            } else if (wire.contains("tools/call")) {
                failures.add(tc[0] + ": aikoql called despite refusal: " + wire);
            }
        }
        QueryOutcome absent = runQueryCase(VALID_INPUT_SCHEMA, true, null,
                new QueryParams("q", null, null, QueryMode.RAW, false));
        if (absent.exc() == null || !ErrorCodes.VERSION_MISMATCH.equals(absent.exc().getCode())
                || nonInit(absent.methods()).contains("tools/call")) {
            failures.add("aikoql tool absent: got " + absent.exc() + "; wire=" + nonInit(absent.methods()));
        }
        QueryOutcome noList = runQueryCase(VALID_INPUT_SCHEMA, false,
                Json.parse("{\"code\":-32601,\"message\":\"method not found\"}"),
                new QueryParams("q", null, null, QueryMode.RAW, false));
        if (noList.exc() == null || !ErrorCodes.VERSION_MISMATCH.equals(noList.exc().getCode())
                || nonInit(noList.methods()).contains("tools/call")) {
            failures.add("tools/list -32601: got " + noList.exc() + "; wire=" + nonInit(noList.methods()));
        }
        assertTrue(failures.isEmpty(), String.join("\n", failures));
    }

    @Test
    void plainQueryNeverProbesAndProbeIsCached() throws Exception {
        List<String> methods = new CopyOnWriteArrayList<>();
        try (ServerSocket srv = wire(req -> {
            String m = Json.jsonStr(req.fields.get("method"));
            if ("initialize".equals(m)) return List.of((Object) initJson(req));
            if ("tools/list".equals(m)) {
                return List.of((Object) toolsList(req, VALID_SCHEMA));
            }
            return List.of((Object) toolSuccess(req, "{\"results\":[]}"));
        }, methods)) {
            try (Connection c = dial(srv)) {
                c.initialize(new Deadline());
                c.query(new QueryParams("q"), new Deadline());
                long lists0 = methods.stream().filter("tools/list"::equals).count();
                assertEquals(0, lists0, "plain query probed: " + methods);
                c.query(new QueryParams("q", null, null, QueryMode.RAW, false), new Deadline());
                c.query(new QueryParams("q", null, null, null, true), new Deadline());
                assertEquals(1, methods.stream().filter("tools/list"::equals).count(), methods.toString());
                assertEquals(3, methods.stream().filter("tools/call"::equals).count(), methods.toString());
            }
        }
    }

    @Test
    void identityFieldsNotRepresentableInQueryArgs() throws Exception {
        List<Json.Obj> captured = new CopyOnWriteArrayList<>();
        try (ServerSocket srv = wire(req -> {
            String m = Json.jsonStr(req.fields.get("method"));
            if ("initialize".equals(m)) return List.of((Object) initJson(req));
            if ("tools/list".equals(m)) return List.of((Object) toolsList(req, VALID_SCHEMA));
            captured.add(req);
            return List.of((Object) toolSuccess(req, "{\"results\":[]}"));
        }, null)) {
            try (Connection c = dial(srv)) {
                c.initialize(new Deadline());
                Map<String, Object> params = new LinkedHashMap<>();
                params.put("who", "ada");
                c.query(new QueryParams("q", params, "alice", QueryMode.RAW, true), new Deadline());
            }
        }
        Json.Obj args = (Json.Obj) Json.dotGet(Json.dotGet(captured.get(0), "params"), "arguments");
        for (String forbidden : List.of("tenant", "roles", "agent_id")) {
            assertTrue(!args.fields.containsKey(forbidden),
                    "forbidden field " + forbidden + " sent: " + Json.stringify(args));
        }
        assertEquals(java.util.Set.of("query", "params", "subject", "mode", "explain"),
                args.fields.keySet());
    }

    @Test
    void queryRowsValidatesBeforeWire() throws Exception {
        List<String> failures = new ArrayList<>();
        Object[][] cases = {
            {"empty query", new QueryParams("")},
            {"null query", new QueryParams((String) null)},
            {"explain true", new QueryParams("q", null, null, null, true)},
        };
        for (Object[] tc : cases) {
            RowsOutcome o = runRowsCase((QueryParams) tc[1], null);
            List<String> wire = nonInit(o.methods());
            if (o.exc() == null || !ErrorCodes.INVALID_ARGUMENT.equals(o.exc().getCode())) {
                failures.add(tc[0] + ": want INVALID_ARGUMENT, got " + o.exc() + " / " + o.other()
                        + "; wire=" + wire);
            } else if (!wire.isEmpty()) {
                failures.add(tc[0] + ": invalid args made wire calls " + wire);
            }
        }
        assertTrue(failures.isEmpty(), String.join("\n", failures));
    }

    @Test
    void queryRowsForwardsModeAndParams() throws Exception {
        Map<String, Object> params = new LinkedHashMap<>();
        params.put("who", "ada");
        RowsOutcome o = runRowsCase(
                new QueryParams("q", params, "alice", QueryMode.RAW, false),
                req -> List.of((Object) streamHead(req, 0, 0, "[]")));
        assertTrue(o.exc() == null && o.other() == null, String.valueOf(o.exc()) + " " + o.other());
        assertNotNull(o.streamParams(), "no aikoql/stream request seen");
        assertEquals("raw", Json.jsonStr(Json.dotGet(o.streamParams(), "mode")),
                "mode dropped: " + Json.stringify(o.streamParams()));
        assertTrue(Json.dotGet(o.streamParams(), "params") instanceof Json.Obj,
                "params dropped: " + Json.stringify(o.streamParams()));
        assertEquals("alice", Json.jsonStr(Json.dotGet(o.streamParams(), "subject")));
    }

    // ---- Surface 3: decode strictness and stream behavior -----------------

    @Test
    void decodeStreamChunkStrict() throws Exception {
        StreamChunk good = Connection.decodeStreamChunk(Json.parse(
                "{\"stream_id\":\"s\",\"chunk\":0,\"total_chunks\":2,\"results\":[{\"a\":1}],\"future\":1}"));
        assertEquals("s", good.streamId());
        assertEquals(0, good.chunk());
        assertEquals(1, good.results().size());
        String[] bad = {
            "null", "[]", "\"x\"", "123",
            "{\"chunk\":0,\"total_chunks\":1,\"results\":[]}",
            "{\"stream_id\":\"\",\"chunk\":0,\"total_chunks\":1,\"results\":[]}",
            "{\"stream_id\":5,\"chunk\":0,\"total_chunks\":1,\"results\":[]}",
            "{\"stream_id\":\"s\",\"chunk\":\"0\",\"total_chunks\":1,\"results\":[]}",
            "{\"stream_id\":\"s\",\"chunk\":-1,\"total_chunks\":1,\"results\":[]}",
            "{\"stream_id\":\"s\",\"chunk\":1.5,\"total_chunks\":1,\"results\":[]}",
            "{\"stream_id\":\"s\",\"chunk\":null,\"total_chunks\":1,\"results\":[]}",
            "{\"stream_id\":\"s\",\"chunk\":0,\"total_chunks\":1,\"results\":null}",
            "{\"stream_id\":\"s\",\"chunk\":0,\"total_chunks\":1,\"results\":\"x\"}",
            "{\"stream_id\":\"s\",\"chunk\":0,\"total_chunks\":1,\"results\":{}}",
            "{\"stream_id\":\"s\",\"chunk\":0,\"done\":\"yes\",\"results\":[]}",
            "{\"stream_id\":\"s\",\"chunk\":0,\"done\":1,\"results\":[]}",
            "{\"stream_id\":\"s\",\"chunk\":0,\"done\":null,\"results\":[]}",
            "{\"stream_id\":\"s\",\"chunk\":0,\"total_chunks\":-1,\"results\":[]}",
            "{\"stream_id\":\"s\",\"chunk\":0,\"total_chunks\":\"2\",\"results\":[]}",
            "{\"stream_id\":\"s\",\"chunk\":0,\"total_chunks\":1.5,\"results\":[]}",
            "{\"stream_id\":\"s\",\"chunk\":0,\"total_chunks\":null,\"results\":[]}",
            "{\"stream_id\":\"s\",\"chunk\":4294967296,\"total_chunks\":1,\"results\":[]}",
            "{\"stream_id\":\"s\",\"chunk\":2147483648,\"total_chunks\":1,\"results\":[]}",
        };
        List<String> failures = new ArrayList<>();
        for (String raw : bad) {
            try {
                StreamChunk ch = Connection.decodeStreamChunk(Json.parse(raw));
                failures.add("accepted malformed frame " + raw + " -> chunk=" + ch.chunk());
            } catch (AikoqlException e) {
                if (!ErrorCodes.PROTOCOL_ERROR.equals(e.getCode())) {
                    failures.add("wrong code for " + raw + ": " + e.getCode());
                }
            }
        }
        assertTrue(failures.isEmpty(), String.join("\n", failures));
    }

    @Test
    void decodeSchemaProfileStrict() throws Exception {
        Json.Value raw = Json.parse(
                "{\"types\":[\"t\"],\"type_info\":{\"t\":{\"count\":2,\"future\":1}},\"total_types\":1,\"future\":true}");
        SchemaProfile p = Connection.decodeSchemaProfile(raw);
        assertEquals(List.of("t"), p.types());
        assertEquals(2, p.typeInfo().get("t").count());
        assertEquals(1, p.totalTypes());
        assertEquals(raw, p.raw());
        String[] bad = {
            "null", "[]", "\"x\"", "123", "{}",
            "{\"types\":null}", "{\"types\":\"t\"}", "{\"types\":[1]}", "{\"types\":[null]}",
            "{\"types\":[\"t\"],\"type_info\":null}",
            "{\"types\":[\"t\"],\"type_info\":[]}",
            "{\"types\":[\"t\"],\"type_info\":{\"t\":null}}",
            "{\"types\":[\"t\"],\"type_info\":{\"t\":{\"count\":\"5\"}}}",
            "{\"types\":[\"t\"],\"type_info\":{\"t\":{\"count\":1.5}}}",
            "{\"types\":[\"t\"],\"type_info\":{\"t\":{\"count\":-1}}}",
            "{\"types\":[\"t\"],\"type_info\":{\"t\":{\"count\":null}}}",
            "{\"types\":[\"t\"],\"type_info\":{\"t\":{\"count\":true}}}",
            "{\"types\":[\"t\"],\"type_info\":{\"t\":{}}}",
            "{\"types\":[\"t\"],\"total_types\":\"5\"}",
            "{\"types\":[\"t\"],\"total_types\":null}",
            "{\"types\":[\"t\"],\"total_types\":1.5}",
            "{\"types\":[\"t\"],\"total_types\":-1}",
            "{\"types\":[\"t\"],\"total_types\":true}",
        };
        List<String> failures = new ArrayList<>();
        for (String s : bad) {
            try {
                SchemaProfile got = Connection.decodeSchemaProfile(Json.parse(s));
                failures.add("accepted malformed schema " + s + " -> " + got);
            } catch (AikoqlException e) {
                if (!ErrorCodes.INTERNAL.equals(e.getCode())) {
                    failures.add("wrong code for " + s + ": " + e.getCode());
                }
            }
        }
        assertTrue(failures.isEmpty(), String.join("\n", failures));
    }

    @Test
    void streamSplitAndCoalescedFrames() throws Exception {
        RowsOutcome o = runRowsCase(new QueryParams("q"), req -> {
            byte[] head = bytes(streamHead(req, 0, 2, "[{\"a\":1}]"));
            byte[] note = bytes(notify(1, "[{\"b\":2}]", "true"));
            int cut = head.length / 2;
            return Arrays.asList(
                    new Chunk(Arrays.copyOfRange(head, 0, cut), 0),
                    new Chunk(concat(Arrays.copyOfRange(head, cut, head.length),
                            Arrays.copyOfRange(note, 0, 5)), 20),
                    new Chunk(Arrays.copyOfRange(note, 5, note.length), 20));
        });
        assertTrue(o.exc() == null && o.other() == null, String.valueOf(o.exc()) + " " + o.other());
        assertEquals(2, o.rows().size());
        assertEquals(0, o.rows().get(0).chunk());
        assertEquals(1, o.rows().get(1).chunk());
    }

    static byte[] concat(byte[] a, byte[] b) {
        byte[] out = new byte[a.length + b.length];
        System.arraycopy(a, 0, out, 0, a.length);
        System.arraycopy(b, 0, out, a.length, b.length);
        return out;
    }

    @Test
    void streamEmptyAndOrdering() throws Exception {
        RowsOutcome empty = runRowsCase(new QueryParams("q"),
                req -> List.of((Object) streamHead(req, 0, 0, "[]")));
        assertTrue(empty.exc() == null && empty.other() == null);
        assertEquals(0, empty.rows().size());

        RowsOutcome nonzero = runRowsCase(new QueryParams("q"),
                req -> List.of((Object) streamHead(req, 5, 0, "[{\"a\":1}]")));
        assertNotNull(nonzero.exc(), "head chunk 5 must be PROTOCOL_ERROR, got rows=" + nonzero.rows());
        assertEquals(ErrorCodes.PROTOCOL_ERROR, nonzero.exc().getCode());

        RowsOutcome oo = runRowsCase(new QueryParams("q"), req -> Arrays.asList(
                (Object) bytes(streamHead(req, 0, 2, "[]")),
                (Object) bytes(notify(2, "[]", "true"))));
        assertNotNull(oo.exc(), "chunk 0 then 2 must be PROTOCOL_ERROR, got rows=" + oo.rows());
        assertEquals(ErrorCodes.PROTOCOL_ERROR, oo.exc().getCode());
    }

    @Test
    void streamMalformedNotifyAndNonJson() throws Exception {
        List<String> failures = new ArrayList<>();
        List<String> names = List.of("done non-bool", "params null", "non-JSON while streaming", "results null");
        for (String name : names) {
            RowsOutcome o = runRowsCase(new QueryParams("q"), req -> {
                String head = streamHead(req, 0, 2, "[]");
                return switch (name) {
                    case "done non-bool" -> Arrays.asList(
                            (Object) bytes(head),
                            (Object) bytes(notify(1, "[{\"a\":1}]", "\"yes\"")));
                    case "params null" -> Arrays.asList(
                            (Object) bytes(head),
                            (Object) bytes("{\"jsonrpc\":\"2.0\",\"method\":\"notifications/notify\",\"params\":null}"),
                            (Object) bytes(notify(1, "[{\"a\":1}]", "true")));
                    case "non-JSON while streaming" -> Arrays.asList(
                            (Object) bytes(head),
                            (Object) "GARBAGE\n".getBytes(StandardCharsets.UTF_8),
                            (Object) bytes(notify(1, "[{\"a\":1}]", "true")));
                    default -> Arrays.asList(
                            (Object) bytes(head),
                            (Object) bytes(notify(1, "null", "true")));
                };
            });
            if (o.exc() == null || !ErrorCodes.PROTOCOL_ERROR.equals(o.exc().getCode())) {
                failures.add(name + ": want PROTOCOL_ERROR, got rows=" + o.rows() + " exc="
                        + o.exc() + " other=" + o.other());
            }
        }
        assertTrue(failures.isEmpty(), String.join("\n", failures));
    }

    @Test
    void streamCountEndsWithoutDone() throws Exception {
        RowsOutcome o = runRowsCase(new QueryParams("q"), req -> Arrays.asList(
                (Object) bytes(streamHead(req, 0, 2, "[]")),
                (Object) bytes(notify(1, "[{\"a\":1}]", null))));
        assertTrue(o.exc() == null && o.other() == null,
                "count must end the stream: " + o.exc() + " " + o.other());
        assertEquals(1, o.rows().size());
        assertEquals(1, o.rows().get(0).chunk());
    }

    @Test
    void streamHeadMalformedTypedError() throws Exception {
        List<String> failures = new ArrayList<>();
        String[] heads = {"[]", "{\"stream_id\":5,\"chunk\":0,\"total_chunks\":1,\"results\":[]}",
                "{\"stream_id\":\"s\",\"chunk\":0,\"total_chunks\":\"two\",\"results\":[]}"};
        for (String headResult : heads) {
            RowsOutcome o = runRowsCase(new QueryParams("q"),
                    req -> List.of((Object) streamHeadRaw(req, headResult)));
            if (o.exc() == null || !ErrorCodes.PROTOCOL_ERROR.equals(o.exc().getCode())) {
                failures.add("head " + headResult + ": want PROTOCOL_ERROR, got rows=" + o.rows()
                        + " exc=" + o.exc() + " other=" + o.other());
            }
        }
        assertTrue(failures.isEmpty(), String.join("\n", failures));
    }

    @Test
    void streamAbortDeadlineDoesNotHang() throws Exception {
        List<String> methods = new CopyOnWriteArrayList<>();
        try (ServerSocket srv = wire(req -> {
            String m = Json.jsonStr(req.fields.get("method"));
            if ("initialize".equals(m)) return List.of((Object) initJson(req));
            if ("aikoql/stream".equals(m)) {
                return List.of((Object) bytes(streamHead(req, 0, 2, "[]")));
            }
            return List.of((Object) toolSuccess(req, "{\"results\":[]}"));
        }, methods)) {
            try (Connection c = dial(srv)) {
                c.initialize(new Deadline());
                Deadline dl = new Deadline();
                StreamRows rs = c.queryRows(new QueryParams("q"), dl);
                Thread aborter = new Thread(() -> {
                    try {
                        Thread.sleep(100);
                    } catch (InterruptedException ignored) {
                    }
                    dl.abort();
                });
                aborter.start();
                long start = System.nanoTime();
                AikoqlException got = null;
                try {
                    rs.hasNext();
                } catch (AikoqlException e) {
                    got = e;
                } finally {
                    rs.close();
                }
                long ms = (System.nanoTime() - start) / 1_000_000;
                assertNotNull(got, "aborting a blocked stream did not surface an error");
                assertTrue(ErrorCodes.TIMEOUT.equals(got.getCode())
                        || "CANCELLED".equals(got.getCode()),
                        "abort error code: " + got.getCode());
                assertTrue(ms < 800, "abort took " + ms + "ms");
            }
        }
    }

    // ---- Surface 5: error constants, unknown codes, rpcCode ---------------

    @Test
    void errorConstantsUnknownCodesAndRpcCode() throws Exception {
        Map<String, String> all = new LinkedHashMap<>();
        all.put("AUTHENTICATION_FAILED", ErrorCodes.AUTHENTICATION_FAILED);
        all.put("AUTHORIZATION_FAILED", ErrorCodes.AUTHORIZATION_FAILED);
        all.put("NOT_FOUND", ErrorCodes.NOT_FOUND);
        all.put("INVALID_ARGUMENT", ErrorCodes.INVALID_ARGUMENT);
        all.put("INVALID_QUERY", ErrorCodes.INVALID_QUERY);
        all.put("CONFLICT", ErrorCodes.CONFLICT);
        all.put("VERSION_MISMATCH", ErrorCodes.VERSION_MISMATCH);
        all.put("TIMEOUT", ErrorCodes.TIMEOUT);
        all.put("CANCELLED", ErrorCodes.CANCELLED);
        all.put("RESOURCE_EXHAUSTED", ErrorCodes.RESOURCE_EXHAUSTED);
        all.put("UNAVAILABLE", ErrorCodes.UNAVAILABLE);
        all.put("INTERNAL", ErrorCodes.INTERNAL);
        all.put("PROTOCOL_ERROR", ErrorCodes.PROTOCOL_ERROR);
        all.put("DATA_CORRUPTION", ErrorCodes.DATA_CORRUPTION);
        all.put("UNKNOWN_ONTOLOGY_CONCEPT", ErrorCodes.UNKNOWN_ONTOLOGY_CONCEPT);
        all.put("UNKNOWN_TOOL", ErrorCodes.UNKNOWN_TOOL);
        all.put("ACCESS_DENIED", ErrorCodes.ACCESS_DENIED);
        all.put("VALIDATION_ERROR", ErrorCodes.VALIDATION_ERROR);
        all.put("VERSION_CONFLICT", ErrorCodes.VERSION_CONFLICT);
        all.put("RATE_LIMITED", ErrorCodes.RATE_LIMITED);
        all.put("RETRYABLE", ErrorCodes.RETRYABLE);
        all.put("NOT_LEADER", ErrorCodes.NOT_LEADER);
        all.put("COMPILE_ERROR", ErrorCodes.COMPILE_ERROR);
        all.put("NOT_A_PROGRAM", ErrorCodes.NOT_A_PROGRAM);
        all.put("FRAME_TOO_LARGE", ErrorCodes.FRAME_TOO_LARGE);
        for (Map.Entry<String, String> e : all.entrySet()) {
            assertEquals(e.getKey(), e.getValue(), e.getKey());
        }
        String doc = Files.readString(Path.of("../../../protocol/errors.json"));
        for (String code : all.keySet()) {
            if (!List.of("UNKNOWN_TOOL", "ACCESS_DENIED", "VALIDATION_ERROR", "VERSION_CONFLICT",
                    "RATE_LIMITED", "RETRYABLE", "NOT_LEADER", "COMPILE_ERROR", "NOT_A_PROGRAM",
                    "FRAME_TOO_LARGE").contains(code)) {
                assertTrue(doc.contains("\"" + code + "\""), "errors.json missing " + code);
            }
        }

        AikoqlException future = Connection.rpcError(Json.parse(
                "{\"code\":-32602,\"message\":\"m\",\"data\":{\"code\":\"FUTURE_X\"}}"));
        assertEquals("FUTURE_X", future.getCode());
        assertEquals("-32602", future.getRpcCode());
        AikoqlException numeric = Connection.rpcError(Json.parse("{\"code\":-32077,\"message\":\"m\"}"));
        assertEquals("-32077", numeric.getCode());
        assertEquals("-32077", numeric.getRpcCode());
        AikoqlException malformed = Connection.rpcError(Json.parse("\"bad\""));
        assertEquals(ErrorCodes.INTERNAL, malformed.getCode());
        assertEquals("", malformed.getRpcCode());

        String text = " { \"ok\" : false, \"error\" : {\"code\":\"FUTURE_Y\",\"message\":\"m\","
                + "\"retryable\":true,\"suggestion\":\"s\"} } ";
        String frame = "{\"content\":[{\"type\":\"text\",\"text\":" + Json.stringify(new Json.Str(text))
                + "}],\"isError\":true}";
        Json.Value raw = Json.parse(frame);
        AikoqlException failure = null;
        try {
            Connection.decodeToolEnvelope("t", raw);
        } catch (AikoqlException e) {
            failure = e;
        }
        assertNotNull(failure, "tool failure must throw");
        assertEquals("FUTURE_Y", failure.getCode());
        assertEquals("", failure.getRpcCode());
        assertTrue(failure.isRetryable());
        assertEquals("s", failure.getSuggestion());
        assertEquals(text, failure.getRaw());
    }
}
