package com.aikoql.client;

// The §16 pin: the cross-language golden corpus spec exists at
// sdk-fuzz-corpus/corpus.json and this SDK's column holds for every case.
// Removing a case id is a detected coverage loss; a column mismatch is a
// wire-behavior drift (or an undocumented divergence — document it in the
// spec's note and re-stamp). Real primitives run where they exist
// (Connection.parseVersion/classifyID/rpcError, ResultSet.decodeStreamNotify);
// the request/stream verdicts are restated inline at their source lines.
// Comparison is canonical-string: the built Value and the spec's java
// column both stringify, so key order and number shape come from the wire
// layer itself.

import java.io.IOException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Set;

import org.junit.jupiter.api.Test;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertTrue;
import static org.junit.jupiter.api.Assertions.fail;

class CorpusPinTest {

    private static final List<String> CASE_IDS = List.of(
            "corp-b01", "corp-b02", "corp-b03", "corp-b04", "corp-b05", "corp-b06",
            "corp-b07", "corp-b08", "corp-b09", "corp-b10", "corp-c01", "corp-c02",
            "corp-c03", "corp-c04", "corp-d01", "corp-d02", "corp-d03", "corp-d04",
            "corp-d05", "corp-d06", "corp-d07", "corp-d08", "corp-d09", "corp-d10",
            "corp-e01", "corp-e02", "corp-e03", "corp-e04", "corp-e05", "corp-e06",
            "corp-f01", "corp-f02", "corp-f03", "corp-i01", "corp-i02", "corp-i03",
            "corp-i04", "corp-i05", "corp-i06", "corp-i07", "corp-i08", "corp-k01",
            "corp-k02", "corp-k03", "corp-k04", "corp-k05", "corp-k06", "corp-k07",
            "corp-k08", "corp-k09", "corp-k10", "corp-k11", "corp-k12", "corp-k13",
            "corp-k14", "corp-k15", "corp-k16", "corp-k17", "corp-k18", "corp-k19",
            "corp-k20", "corp-k21", "corp-k22", "corp-k23", "corp-k24", "corp-k25",
            "corp-k26", "corp-k27", "corp-k28", "corp-k29", "corp-k30", "corp-k31",
            "corp-k32", "corp-n01", "corp-p01", "corp-p02", "corp-p03", "corp-p04",
            "corp-p05", "corp-p06", "corp-p07", "corp-p08", "corp-p09", "corp-p10",
            "corp-p11", "corp-p12", "corp-p13", "corp-p14", "corp-p15", "corp-p16",
            "corp-p17", "corp-q01", "corp-q02", "corp-q03", "corp-q04", "corp-q05",
            "corp-q06", "corp-q07", "corp-q08", "corp-q09", "corp-q10", "corp-q11",
            "corp-q12", "corp-r01", "corp-r02", "corp-s01", "corp-s02", "corp-s03",
            "corp-t01", "corp-t02", "corp-t03", "corp-t04", "corp-t05", "corp-t06",
            "corp-t07", "corp-t08", "corp-t09", "corp-t10", "corp-t11", "corp-t12",
            "corp-t13", "corp-t14", "corp-t15", "corp-t16", "corp-t17", "corp-t18",
            "corp-t19", "corp-t20", "corp-t21", "corp-t22", "corp-t23", "corp-t24",
            "corp-t25", "corp-t26", "corp-t27", "corp-t28", "corp-t29", "corp-t30",
            "corp-t31", "corp-t32", "corp-t33", "corp-t34", "corp-t35", "corp-t36",
            "corp-v01", "corp-v02", "corp-v03", "corp-v04", "corp-v05", "corp-w01",
            "corp-w02", "corp-w03", "corp-w04", "corp-w05", "corp-w06", "corp-w07",
            "corp-w08", "corp-w09", "corp-w10", "corp-w11", "corp-w12",
    "corp-g01", "corp-g02", "corp-g03", "corp-g04", "corp-g05", "corp-g06",
    "corp-g07", "corp-g08", "corp-g09", "corp-g10", "corp-g11", "corp-g12",
    "corp-g13", "corp-g14", "corp-g15", "corp-g16", "corp-g17", "corp-g18",
    "corp-g19");

    private static final Set<String> SURFACES = Set.of(
            "version", "rpc_error", "response_id", "nonfinite", "notify", "correlation",
            "tool_envelope", "rpc_codes", "identity",
            "tools_page", "preflight", "schema_profile", "query_args", "stream_rows", "source_args");

    private static Path repoRoot() {
        Path dir = Path.of(System.getProperty("user.dir")).toAbsolutePath();
        for (int i = 0; i < 8; i++) {
            if (Files.isRegularFile(dir.resolve("sdk-fuzz-corpus/corpus.json"))) return dir;
            dir = dir.getParent();
            if (dir == null) break; // climbed off the root without the spec
        }
        fail("the §16 corpus is absent (sdk-fuzz-corpus/corpus.json not found above "
                + System.getProperty("user.dir") + "): the D-16 golden-corpus slice is missing");
        return null;
    }

    private static Json.Obj corpus() throws IOException, AikoqlException {
        Path specPath = repoRoot().resolve("sdk-fuzz-corpus/corpus.json");
        String text = Files.readString(specPath);
        Json.Value v = Json.parse(text);
        if (!(v instanceof Json.Obj)) fail("the §16 corpus is not a JSON object");
        return (Json.Obj) v;
    }

    /** The §16 stream the notify verdicts run against. */
    private static final String STREAM_ID = "s1";

    /** This SDK's classification of one corpus input, as a Java structure
     * for Json.from. */
    private static Object evaluate(String surface, Json.Value input) throws AikoqlException {
        switch (surface) {
            case "version" -> {
                return boxed(Connection.parseVersion(((Json.Str) input).v()));
            }
            case "rpc_error" -> {
                String frame = ((Json.Str) input).v();
                Json.Value resp;
                try {
                    resp = Json.parse(frame);
                } catch (AikoqlException e) {
                    return "reject"; // the frame fails the parse — noise skip
                }
                Json.Value err = Json.dotGet(resp, "error");
                AikoqlException ex = Connection.rpcError(err);
                // LinkedHashMap: the canonical order is code then message.
                Map<String, Object> m = new LinkedHashMap<>();
                m.put("code", ex.getCode());
                m.put("message", ex.getMessage());
                return m;
            }
            case "response_id", "nonfinite" -> {
                String frame = ((Json.Str) input).v();
                Json.Value resp;
                try {
                    resp = Json.parse(frame);
                } catch (AikoqlException e) {
                    return "skip"; // noise frame (Connection.java:108-110)
                }
                Json.Value rid = Json.dotGet(resp, "id");
                if (!(rid instanceof Json.Num n)) return "skip";
                return corrName(Connection.classifyID(1, (long) n.v()));
            }
            case "notify" -> {
                String frame = ((Json.Str) input).v();
                Json.Value resp;
                try {
                    resp = Json.parse(frame);
                } catch (AikoqlException e) {
                    return skipPair();
                }
                // The stream loop's verdict, restated (ResultSet.java:91-95).
                ResultSet.StreamNotify sn = ResultSet.decodeStreamNotify(resp);
                if (sn == null || !sn.streamId().equals(STREAM_ID)) return skipPair();
                Map<String, Object> pair = new LinkedHashMap<>();
                pair.put("stream_id", sn.streamId());
                pair.put("done", sn.done());
                Map<String, Object> out = new LinkedHashMap<>();
                out.put("verdict", "yield");
                out.put("pair", pair);
                return out;
            }
            case "correlation" -> {
                long want = (long) ((Json.Num) Json.dotGet(input, "want")).v();
                long got = (long) ((Json.Num) Json.dotGet(input, "got")).v();
                return corrName(Connection.classifyID(want, got));
            }
            case "tools_page" -> {
                try {
                    Connection.ToolsPage page =
                            Connection.decodeToolsPage(Json.parse(((Json.Str) input).v()));
                    Map<String, Object> m = new LinkedHashMap<>();
                    m.put("names", page.tools().stream().map(ToolInfo::name).toList());
                    m.put("next", page.next());
                    m.put("schemas", page.tools().stream().map(ToolInfo::inputSchema).toList());
                    return m;
                } catch (AikoqlException e) {
                    return "malformed";
                }
            }
            case "source_args" -> {
                // Connection.sourceArgs — what the typed source* methods send
                try {
                    Connection.SourceCall call = Connection.sourceArgs(
                            Json.jsonStr(Json.dotGet(input, "op")),
                            SourceParams.fromJson(Json.dotGet(input, "fields")));
                    Map<String, Object> m = new java.util.LinkedHashMap<>();
                    m.put("tool", call.tool());
                    m.put("arguments", call.arguments());
                    return m;
                } catch (AikoqlException e) {
                    return Map.of("error", e.getCode());
                }
            }
            case "preflight" -> {
                List<ToolInfo> listed = new java.util.ArrayList<>();
                for (Json.Value n : ((Json.Arr) Json.dotGet(input, "listed")).items) {
                    listed.add(new ToolInfo(((Json.Str) n).v(), "", null));
                }
                List<String> required = new java.util.ArrayList<>();
                for (Json.Value n : ((Json.Arr) Json.dotGet(input, "required")).items) {
                    required.add(((Json.Str) n).v());
                }
                return Connection.missingTools(listed, required);
            }
            case "identity" -> {
                // Connection.decodeSessionIdentity — what Connection.identity() returns
                SessionIdentity id =
                        Connection.decodeSessionIdentity(Json.parse(((Json.Str) input).v()));
                if (id == null) return null;
                Map<String, Object> m = new LinkedHashMap<>();
                m.put("agent_id", id.agentId());
                m.put("run_id", id.runId());
                m.put("tenant", id.tenant());
                m.put("roles", id.roles());
                m.put("identity_source", id.identitySource());
                return m;
            }
            case "rpc_codes" -> {
                // Connection.rpcError — what the request loop throws; a non-numeric number is 0; a
                // null error is no error (the request loop's check, restated)
                Json.Value err = Json.dotGet(Json.parse(((Json.Str) input).v()), "error");
                if (err == null || err instanceof Json.Null) return "reject";
                AikoqlException e = Connection.rpcError(err);
                Map<String, Object> m = new LinkedHashMap<>();
                m.put("code", e.getCode());
                long rpc = 0;
                try {
                    rpc = Long.parseLong(e.getRpcCode());
                } catch (NumberFormatException notANumber) {
                    // a string code: no protocol number
                }
                m.put("rpc_code", rpc);
                return m;
            }
            case "tool_envelope" -> {
                // Connection.decodeToolEnvelope — the real tools/call decoder; a JSON error is malformed
                Map<String, Object> m = new LinkedHashMap<>();
                try {
                    Json.Value data = Connection.decodeToolEnvelope("t", Json.parse(((Json.Str) input).v()));
                    m.put("verdict", "ok");
                    m.put("data", data);
                } catch (AikoqlException e) {
                    if (e.getCode().equals("JSON")) {
                        m.put("verdict", "malformed");
                    } else {
                        m.put("verdict", "error");
                        m.put("code", e.getCode());
                        m.put("raw", e.getRaw());
                    }
                }
                return m;
            }
            case "stream_rows" -> {
                // Connection.decodeStreamChunk — the typed stream frame decoder
                try {
                    StreamChunk ch = Connection.decodeStreamChunk(input);
                    Map<String, Object> m = new LinkedHashMap<>();
                    m.put("stream_id", ch.streamId());
                    m.put("chunk", ch.chunk());
                    m.put("done", ch.done());
                    if (ch.totalChunks() != null) m.put("total_chunks", ch.totalChunks());
                    m.put("rows", ch.results().size());
                    return m;
                } catch (AikoqlException e) {
                    return "error";
                }
            }
            case "query_args" -> {
                // Connection.buildQueryArgs — the typed query wire builder
                try {
                    Json.Obj obj = (Json.Obj) input;
                    String query = Json.jsonStr(Json.dotGet(obj, "query"));
                    QueryMode mode = null;
                    Json.Value mv = Json.dotGet(obj, "mode");
                    if (mv instanceof Json.Str ms) mode = QueryMode.of(ms.v());
                    else if (mv != null) return "error";
                    Json.Value ev = Json.dotGet(obj, "explain");
                    if (ev != null && !(ev instanceof Json.Bool)) return "error";
                    boolean explain = ev instanceof Json.Bool b && b.v();
                    Map<String, Object> params = null;
                    Json.Value pv = Json.dotGet(obj, "params");
                    if (pv != null) {
                        if (!(pv instanceof Json.Obj)) return "error";
                        params = new java.util.LinkedHashMap<>();
                        for (Map.Entry<String, Json.Value> e : ((Json.Obj) pv).fields.entrySet()) {
                            params.put(e.getKey(), e.getValue());
                        }
                    }
                    Json.Value sv = Json.dotGet(obj, "subject");
                    if (sv != null && !(sv instanceof Json.Str)) return "error";
                    String subject = sv instanceof Json.Str ss ? ss.v() : null;
                    return Connection.buildQueryArgs(
                            new QueryParams(query, params, subject, mode, explain));
                } catch (AikoqlException e) {
                    return "error";
                }
            }
            case "schema_profile" -> {
                // Connection.decodeSchemaProfile — the typed discoverSchema decoder
                try {
                    SchemaProfile p = Connection.decodeSchemaProfile(input);
                    Map<String, Object> ti = new LinkedHashMap<>();
                    for (Map.Entry<String, SchemaTypeInfo> e : p.typeInfo().entrySet()) {
                        ti.put(e.getKey(), Map.of("count", e.getValue().count()));
                    }
                    Map<String, Object> m = new LinkedHashMap<>();
                    m.put("types", p.types());
                    m.put("type_info", ti);
                    m.put("total_types", p.totalTypes());
                    return m;
                } catch (AikoqlException e) {
                    return "error";
                }
            }
            default -> throw new AssertionError("unknown surface " + surface);
        }
    }

    private static String corrName(Connection.Corr c) {
        return switch (c) {
            case SKIP -> "skip";
            case MATCH -> "match";
            case PROTOCOL -> "protocol";
        };
    }

    private static List<Integer> boxed(int[] vs) {
        var out = new java.util.ArrayList<Integer>(vs.length);
        for (int v : vs) out.add(v);
        return out;
    }

    private static Map<String, Object> skipPair() {
        Map<String, Object> out = new LinkedHashMap<>();
        out.put("verdict", "skip");
        out.put("pair", null);
        return out;
    }

    @Test
    void corpusPin() throws Exception {
        Json.Obj spec = corpus();
        Json.Value casesV = Json.dotGet(spec, "cases");
        assertNotNull(casesV, "the §16 corpus has no cases array");
        assertTrue(casesV instanceof Json.Arr, "the §16 corpus cases is not an array");
        Json.Arr cases = (Json.Arr) casesV;

        var ids = new java.util.HashSet<String>();
        var surfaces = new java.util.HashSet<String>();
        for (Json.Value c : cases.items) {
            ids.add(Json.jsonStr(Json.dotGet(c, "id")));
            surfaces.add(Json.jsonStr(Json.dotGet(c, "surface")));
        }
        for (String id : CASE_IDS) {
            assertTrue(ids.contains(id), "case " + id + " is gone from the §16 corpus — a removed case is a coverage loss");
        }
        for (String s : SURFACES) {
            assertTrue(surfaces.contains(s), "surface " + s + " has no cases in the §16 corpus");
        }

        for (Json.Value c : cases.items) {
            String id = Json.jsonStr(Json.dotGet(c, "id"));
            String surface = Json.jsonStr(Json.dotGet(c, "surface"));
            Json.Value input = Json.dotGet(c, "input");
            Json.Value want = Json.dotGet(Json.dotGet(c, "expected"), "java");
            assertNotNull(want, "case " + id + " has no java column in the §16 corpus");
            Object got = evaluate(surface, input);
            assertEquals(Json.stringify(want), Json.stringify(Json.from(got)),
                    "case " + id + " (" + surface + "): java column drift");
        }
    }

    /** AIKOQL-001 seeded fuzz: sourceArgs either refuses INVALID_ARGUMENT without repeating the
     * connection, or sends source_<op> with a reference connection. */
    @org.junit.jupiter.api.Test
    void sourceArgsSeededFuzz() {
        java.util.Random r = new java.util.Random(1);
        String[] ops = {"register", "update", "remove", "list", "drop", ""};
        String[] conns = {"", "env:X", "file:/s/x", "postgres://u:SECRETCANARY@h/x", "password=SECRETCANARY",
                " env:X", "ENV:X", "env:", "SECRETCANARY", null};
        String[] names = {"", "crm", null};
        String[] keys = {"sample_limit", "connection", "name", "x"};
        for (int i = 0; i < 5000; i++) {
            String op = ops[r.nextInt(ops.length)];
            SourceParams p = new SourceParams().name(names[r.nextInt(3)]).kind(r.nextBoolean() ? "sqlite" : "")
                    .connection(conns[r.nextInt(conns.length)]).tenant(r.nextBoolean() ? "acme" : null);
            if (r.nextInt(3) == 0) p.option(keys[r.nextInt(keys.length)], r.nextInt(9));
            Connection.SourceCall call;
            try {
                call = Connection.sourceArgs(op, p);
            } catch (AikoqlException e) {
                assertEquals("INVALID_ARGUMENT", e.getCode());
                assertTrue(!e.getMessage().contains("SECRETCANARY"), e.getMessage());
                continue;
            }
            assertEquals("source_" + op, call.tool());
            Object c = call.arguments().get("connection");
            assertTrue(c == null || ((String) c).startsWith("env:") || ((String) c).startsWith("file:"), String.valueOf(c));
        }
    }
}
