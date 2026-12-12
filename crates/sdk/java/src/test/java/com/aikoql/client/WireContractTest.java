package com.aikoql.client;

// The PR #75 follow-up wire contracts, on a scripted server: a matched response with a malformed
// error member is still the answer to its request.

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;
import static org.junit.jupiter.api.Assertions.fail;

import java.net.ServerSocket;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.Random;
import org.junit.jupiter.api.Test;

class WireContractTest {
    /** data.code counts only as a non-empty string; a non-object error is INTERNAL; a null error is
     * no error (the result is read). */
    @Test
    void aMalformedOrNullErrorMemberIsStillTheAnswer() throws Exception {
        String[][] cases = {
            {"{\"code\":-32602,\"message\":\"bad args\",\"data\":{\"code\":17}}", "-32602", "-32602"},
            {"{\"code\":-32602,\"message\":\"bad args\",\"data\":\"unexpected\"}", "-32602", "-32602"},
            {"\"boom\"", "INTERNAL", ""},
        };
        for (String[] tc : cases) {
            try (ServerSocket srv = Scripted.scripted(req -> List.of(new Scripted.Frame(
                    "{\"id\":" + Scripted.num(req.fields.get("id")) + ",\"error\":" + tc[0] + "}", 0)))) {
                try (Connection c = AikoqlClient.dial("127.0.0.1:" + srv.getLocalPort())) {
                    AikoqlException e = assertThrows(AikoqlException.class,
                            () -> c.callTool("health", null, null), tc[0]);
                    assertEquals(List.of(tc[1], tc[2]), List.of(e.getCode(), e.getRpcCode()), tc[0]);
                }
            }
        }
        try (ServerSocket srv = Scripted.scripted(req -> {
            String ok = Scripted.toolResult(Scripted.num(req.fields.get("id")), "{\"up\":true}");
            return List.of(new Scripted.Frame(ok.substring(0, ok.length() - 1) + ",\"error\":null}", 0));
        })) {
            try (Connection c = AikoqlClient.dial("127.0.0.1:" + srv.getLocalPort())) {
                assertEquals("{\"up\":true}", Json.stringify(c.callTool("health", null, null)));
            }
        }
    }

    /** Robustness: any tools/call result decodes to data or an AikoqlException (JSON when
     * malformed), never another exception. A failure is exactly isError true, its raw the first
     * text block's text; an isError that is neither boolean nor null is malformed. */
    @Test
    @SuppressWarnings("unchecked")
    void decodeToolEnvelopeSeededFuzz() {
        String[] keys = {"content", "isError", "type", "text", "structuredContent", "ok", "error", "code"};
        String[] envKeys = {"ok", "error", "code", "message"};
        Random r = new Random(20261212L);
        for (int i = 0; i < 5000; i++) {
            Object result = ListToolsTest.randomJson(r, 3, keys);
            if (result instanceof Map<?, ?> m && r.nextBoolean()) {
                List<Object> blocks = new ArrayList<>();
                for (int j = r.nextInt(3); j >= 0; j--) {
                    blocks.add(r.nextBoolean() ? ListToolsTest.randomJson(r, 1, keys)
                            : Map.of("type", "text",
                                    "text", Json.stringify(Json.from(ListToolsTest.randomJson(r, 2, envKeys)))));
                }
                ((Map<String, Object>) m).put("content", blocks);
            }
            Json.Value wire = Json.parse(Json.stringify(Json.from(result)));
            String want = "";
            if (Json.dotGet(wire, "content") instanceof Json.Arr a) {
                for (Json.Value b : a.items) {
                    if (b instanceof Json.Obj o && o.fields.get("text") instanceof Json.Str t) {
                        want = t.v();
                        break;
                    }
                }
            }
            Json.Value flag = wire instanceof Json.Obj o ? o.fields.get("isError") : null;
            boolean failed = flag instanceof Json.Bool b && b.v();
            boolean nonBool = flag != null && !(flag instanceof Json.Null) && !(flag instanceof Json.Bool);
            String what = Json.stringify(wire);
            try {
                Connection.decodeToolEnvelope("t", wire);
                assertTrue(!failed && !nonBool, what);
            } catch (AikoqlException e) {
                if (failed) {
                    assertTrue(!e.getCode().isEmpty() && !"JSON".equals(e.getCode()), what);
                    assertEquals(want, e.getRaw(), what);
                } else {
                    assertEquals("JSON", e.getCode(), what);
                }
            } catch (RuntimeException e) {
                fail(what + ": " + e);
            }
        }
    }

    // -- SDK-07: identity lifecycle ---------------------------------------------------------------

    private static String session(String agent, String run) {
        return "{\"agent_id\":\"" + agent + "\",\"run_id\":" + (run == null ? "null" : "\"" + run + "\"")
                + ",\"tenant\":\"A\",\"roles\":[\"viewer\"],\"identity_source\":\"token\"}";
    }

    private static String initReply(long id, String version, String session) {
        return "{\"id\":" + id + ",\"result\":{\"serverInfo\":{\"version\":\"" + version + "\"}"
                + (session == null ? "" : ",\"_meta\":{\"session\":" + session + "}") + "}}";
    }

    private static String sessionReply(Json.Obj req) {
        Json.Value run = Json.dotGet(req, "params.run_id");
        return "{\"id\":" + Scripted.num(req.fields.get("id")) + ",\"result\":{\"session\":"
                + session("tok", run instanceof Json.Str r ? r.v() : null) + "}}";
    }

    private static SessionIdentity tok(String run) {
        return new SessionIdentity("tok", run, "A", List.of("viewer"), "token");
    }

    @Test
    void identityFollowsEveryHandshakeAndAFailedOneClearsIt() throws Exception {
        int[] inits = {0};
        try (ServerSocket srv = Scripted.scripted(req -> {
            long id = Scripted.num(req.fields.get("id"));
            if ("session/init".equals(Json.jsonStr(req.fields.get("method")))) {
                return List.of(new Scripted.Frame(sessionReply(req), 0));
            }
            String reply = switch (++inits[0]) {
                case 1 -> initReply(id, AikoqlClient.MIN_SERVER_VERSION, session("tok", null));
                case 2 -> initReply(id, AikoqlClient.MIN_SERVER_VERSION, null);
                default -> initReply(id, "0.0.1", session("old", null));
            };
            return List.of(new Scripted.Frame(reply, 0));
        })) {
            try (Connection c = AikoqlClient.dial("127.0.0.1:" + srv.getLocalPort())) {
                assertEquals(null, c.identity());
                c.initialize(null);
                assertEquals(tok(null), c.identity());
                for (String run : List.of("r1", "r2")) { // a repeated session/init replaces it
                    c.sessionInit(null, run, null, null, null);
                    assertEquals(tok(run), c.identity());
                }
                c.initialize(null);
                assertEquals(null, c.identity(), "an initialize reporting no session");
                c.sessionInit(null, "r3", null, null, null);
                assertEquals(tok("r3"), c.identity());
                AikoqlException e = assertThrows(AikoqlException.class, () -> c.initialize(null));
                assertEquals("VERSION_MISMATCH", e.getCode());
                assertEquals(null, c.identity(), "a failed initialize clears the identity");
            }
        }
    }

    /** A reply lands after a newer handshake: an identity is kept only from a request sent no
     * earlier than the one the current identity came from, and an initialize sent clears it. The
     * request id is the clock. The late replies are applied directly (a scripted server cannot time
     * the gap between a reply and its remember step). */
    @Test
    void aLateIdentityReplyNeverReplacesANewerOne() throws Exception {
        int[] inits = {0};
        try (ServerSocket srv = Scripted.scripted(req -> {
            long id = Scripted.num(req.fields.get("id"));
            if ("session/init".equals(Json.jsonStr(req.fields.get("method")))) {
                return List.of(new Scripted.Frame(sessionReply(req), 0));
            }
            String version = ++inits[0] == 3 ? "0.0.1" : AikoqlClient.MIN_SERVER_VERSION; // the third fails
            return List.of(new Scripted.Frame(initReply(id, version, session("tok", null)), 0));
        })) {
            try (Connection c = AikoqlClient.dial("127.0.0.1:" + srv.getLocalPort())) {
                c.initialize(null); // request 1
                assertEquals(tok(null), c.identity());
                c.sessionInit(null, "r1", null, null, null); // request 2
                c.initialize(null); // request 3
                c.rememberIdentity(Json.parse("{\"session\":" + session("tok", "stale") + "}"), 2);
                assertEquals(tok(null), c.identity(), "a session/init reply after a newer initialize");
                c.sessionInit(null, "r2", null, null, null); // request 4
                c.rememberIdentity(Json.parse("{\"_meta\":{\"session\":" + session("late", null) + "}}"), 3);
                assertEquals(tok("r2"), c.identity(), "an initialize reply after a newer session/init");
                assertThrows(AikoqlException.class, () -> c.initialize(null)); // request 5, refused
                c.rememberIdentity(Json.parse("{\"session\":" + session("tok", "r2") + "}"), 4);
                assertEquals(null, c.identity(), "a session/init reply after a failed initialize");
            }
        }
    }

    /** A NOT_LEADER redirect re-runs initialize on the leader: identity() is the leader's report and
     * the run_id set on the old server is not replayed (documented). */
    @Test
    void aLeaderRedirectShowsTheLeadersIdentity() throws Exception {
        try (ServerSocket leader = Scripted.scripted(req -> {
            long id = Scripted.num(req.fields.get("id"));
            return List.of(new Scripted.Frame("initialize".equals(Json.jsonStr(req.fields.get("method")))
                    ? initReply(id, AikoqlClient.MIN_SERVER_VERSION, session("tok", null))
                    : Scripted.toolResult(id, "{\"koid\":\"ko-1\"}"), 0));
        })) {
            String hint = "127.0.0.1:" + leader.getLocalPort();
            try (ServerSocket fenced = Scripted.scripted(req -> {
                long id = Scripted.num(req.fields.get("id"));
                String m = Json.jsonStr(req.fields.get("method"));
                if (m.equals("initialize")) {
                    return List.of(new Scripted.Frame(initReply(id, AikoqlClient.MIN_SERVER_VERSION, session("tok", null)), 0));
                }
                if (m.equals("session/init")) return List.of(new Scripted.Frame(sessionReply(req), 0));
                String text = "{\"ok\":false,\"error\":{\"code\":\"NOT_LEADER\",\"message\":\"not leader\",\"leader\":\"" + hint + "\"}}";
                return List.of(new Scripted.Frame("{\"id\":" + id + ",\"result\":{\"content\":[{\"text\":"
                        + Json.stringify(new Json.Str(text)) + "}],\"isError\":true}}", 0));
            })) {
                try (Connection c = AikoqlClient.dial("127.0.0.1:" + fenced.getLocalPort())) {
                    c.initialize(null);
                    c.sessionInit(null, "r1", null, null, null);
                    assertEquals("r1", c.identity().runId());
                    c.callTool("remember", Map.of("type_name", "note"), null);
                    assertEquals(tok(null), c.identity());
                    assertThrows(UnsupportedOperationException.class, () -> c.identity().roles().add("admin"));
                }
            }
        }
    }

    /** identity() may be read from any thread while sessionInit runs: each read is a whole,
     * immutable snapshot. */
    @Test
    void identityReadsAreSnapshotsDuringSessionInit() throws Exception {
        try (ServerSocket srv = Scripted.scripted(req -> {
            long id = Scripted.num(req.fields.get("id"));
            return List.of(new Scripted.Frame("initialize".equals(Json.jsonStr(req.fields.get("method")))
                    ? initReply(id, AikoqlClient.MIN_SERVER_VERSION, session("tok", null))
                    : sessionReply(req), 0));
        })) {
            try (Connection c = AikoqlClient.dial("127.0.0.1:" + srv.getLocalPort())) {
                c.initialize(null);
                java.util.concurrent.atomic.AtomicBoolean stop = new java.util.concurrent.atomic.AtomicBoolean();
                java.util.concurrent.atomic.AtomicReference<String> bad = new java.util.concurrent.atomic.AtomicReference<>();
                List<Thread> readers = new ArrayList<>();
                for (int t = 0; t < 4; t++) {
                    Thread th = new Thread(() -> {
                        while (!stop.get()) {
                            SessionIdentity id = c.identity();
                            if (id == null || !id.agentId().equals("tok") || !id.roles().equals(List.of("viewer"))) {
                                bad.compareAndSet(null, String.valueOf(id));
                            }
                        }
                    });
                    th.start();
                    readers.add(th);
                }
                for (int i = 0; i < 50; i++) c.sessionInit(null, "r" + i, null, null, null);
                stop.set(true);
                for (Thread th : readers) th.join();
                assertEquals(null, bad.get(), "a torn or missing identity was read");
            }
        }
    }

    /** Robustness: any handshake result decodes to null or an identity with no empty tenant/run_id
     * and string roles, never an exception. */
    @Test
    void decodeSessionIdentitySeededFuzz() {
        String[] keys = {"session", "_meta", "agent_id", "run_id", "tenant", "roles", "identity_source"};
        Random r = new Random(20261212L);
        for (int i = 0; i < 5000; i++) {
            Json.Value result = Json.parse(Json.stringify(Json.from(ListToolsTest.randomJson(r, 4, keys))));
            SessionIdentity id = Connection.decodeSessionIdentity(result);
            if (id == null) continue;
            String what = Json.stringify(result);
            assertTrue(id.tenant() == null || !id.tenant().isEmpty(), what);
            assertTrue(id.runId() == null || !id.runId().isEmpty(), what);
            assertTrue(id.agentId() != null && id.identitySource() != null, what);
        }
    }
}
