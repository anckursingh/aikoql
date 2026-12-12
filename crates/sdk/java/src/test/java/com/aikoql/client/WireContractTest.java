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
}
