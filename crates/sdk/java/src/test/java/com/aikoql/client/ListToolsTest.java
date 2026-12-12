package com.aikoql.client;

// SDK-02: listTools follows the server's pages, refuses a cursor that repeats, tells an old
// server (-32601) from an empty list, and preflight only lists — it calls no tool.

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.net.ServerSocket;
import java.util.ArrayList;
import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Random;
import java.util.concurrent.atomic.AtomicInteger;
import org.junit.jupiter.api.Test;

class ListToolsTest {
    private static String page(long id, List<String> names, String next) {
        StringBuilder tools = new StringBuilder();
        for (String n : names) {
            if (tools.length() > 0) tools.append(',');
            tools.append("{\"name\":\"").append(n).append("\",\"description\":\"").append(n)
                    .append("\",\"inputSchema\":{\"type\":\"object\"}}");
        }
        String cursor = next == null ? "" : ",\"nextCursor\":\"" + next + "\"";
        return "{\"jsonrpc\":\"2.0\",\"id\":" + id + ",\"result\":{\"tools\":[" + tools + "]"
                + cursor + "}}";
    }

    private static String cursorOf(Json.Obj req) {
        Json.Value c = Json.dotGet(req, "params.cursor");
        return c == null ? "" : Json.jsonStr(c);
    }

    @Test
    void listToolsFollowsPagesAndPreflightCallsNoTool() throws Exception {
        List<String> saw = Collections.synchronizedList(new ArrayList<>());
        try (ServerSocket srv = Scripted.scripted(req -> {
            long id = Scripted.num(req.fields.get("id"));
            String cursor = cursorOf(req);
            saw.add(Json.jsonStr(req.fields.get("method")) + ":" + cursor);
            return List.of(new Scripted.Frame(cursor.isEmpty()
                    ? page(id, List.of("health", "remember"), "c2")
                    : page(id, List.of("get"), null), 0));
        })) {
            try (Connection c = AikoqlClient.dial("127.0.0.1:" + srv.getLocalPort())) {
                List<ToolInfo> tools = c.listTools(null);
                assertEquals(List.of("health", "remember", "get"),
                        tools.stream().map(ToolInfo::name).toList());
                assertEquals("{\"type\":\"object\"}", Json.stringify(tools.get(0).inputSchema()));
                assertEquals(List.of("no_such_tool"),
                        c.preflight(List.of("remember", "no_such_tool", "get"), null));
            }
        }
        for (String m : saw) {
            assertTrue(m.equals("tools/list:") || m.equals("tools/list:c2"), "preflight sent " + m);
        }
    }

    @Test
    void listToolsRefusesARepeatedCursor() throws Exception {
        try (ServerSocket srv = Scripted.scripted(req -> List.of(new Scripted.Frame(
                page(Scripted.num(req.fields.get("id")), List.of("health"), "same"), 0)))) {
            try (Connection c = AikoqlClient.dial("127.0.0.1:" + srv.getLocalPort())) {
                AikoqlException e = assertThrows(AikoqlException.class, () -> c.listTools(null));
                assertEquals("INTERNAL", e.getCode());
            }
        }
    }

    @Test
    void anOldServerIsMethodNotFoundNotAnEmptyList() throws Exception {
        try (ServerSocket srv = Scripted.scripted(req -> List.of(new Scripted.Frame(
                "{\"jsonrpc\":\"2.0\",\"id\":" + Scripted.num(req.fields.get("id"))
                        + ",\"error\":{\"code\":-32601,\"message\":\"method not found\"}}", 0)))) {
            try (Connection c = AikoqlClient.dial("127.0.0.1:" + srv.getLocalPort())) {
                AikoqlException e = assertThrows(AikoqlException.class, () -> c.listTools(null));
                assertEquals("-32601", e.getRpcCode());
            }
        }
    }

    @Test
    void anEndlessListingStopsAtThePageCap() throws Exception {
        AtomicInteger pages = new AtomicInteger();
        try (ServerSocket srv = Scripted.scripted(req -> {
            long id = Scripted.num(req.fields.get("id"));
            int n = pages.incrementAndGet();
            if (n > 2000) { // an uncapped client: stop it with a non-INTERNAL error
                return List.of(new Scripted.Frame("{\"jsonrpc\":\"2.0\",\"id\":" + id
                        + ",\"error\":{\"code\":-32000,\"message\":\"x\"}}", 0));
            }
            return List.of(new Scripted.Frame(page(id, List.of("health"), "c" + n), 0));
        })) {
            try (Connection c = AikoqlClient.dial("127.0.0.1:" + srv.getLocalPort())) {
                AikoqlException e = assertThrows(AikoqlException.class, () -> c.listTools(null));
                assertEquals("INTERNAL", e.getCode());
            }
        }
        assertEquals(Connection.MAX_TOOL_PAGES, pages.get());
    }

    /** SDK-02 paging edges, with the requests counted: exactly MAX_TOOL_PAGES pages end well; a
     * repeated cursor is caught before another request; an empty nextCursor ends the listing; any
     * other cursor (whitespace, long) is sent back verbatim. */
    @Test
    void listToolsPagingEdgesAndRequestCounts() throws Exception {
        String lng = "x".repeat(10000);
        int cap = Connection.MAX_TOOL_PAGES;
        List<String> capSent = new ArrayList<>(List.of(""));
        for (int p = 1; p < cap; p++) capSent.add("c" + p);
        record Case(String name, java.util.function.IntFunction<String> next, int tools, List<String> sent) {}
        List<Case> cases = List.of(
                new Case("exactly the cap", p -> p < cap ? "c" + p : null, cap, capSent),
                new Case("a repeated cursor", p -> "same", -1, List.of("", "same")),
                new Case("an empty cursor ends", p -> "", 1, List.of("")),
                new Case("cursors go back verbatim", p -> p == 1 ? " " : p == 2 ? lng : null, 3, List.of("", " ", lng)));
        for (Case tc : cases) {
            List<String> sent = Collections.synchronizedList(new ArrayList<>());
            try (ServerSocket srv = Scripted.scripted(req -> {
                sent.add(cursorOf(req));
                int n = sent.size();
                return List.of(new Scripted.Frame(page(Scripted.num(req.fields.get("id")), List.of("t" + n), tc.next().apply(n)), 0));
            })) {
                try (Connection c = AikoqlClient.dial("127.0.0.1:" + srv.getLocalPort())) {
                    if (tc.tools() < 0) {
                        assertEquals("INTERNAL", assertThrows(AikoqlException.class, () -> c.listTools(null)).getCode(), tc.name());
                    } else {
                        assertEquals(tc.tools(), c.listTools(null).size(), tc.name());
                    }
                }
            }
            assertEquals(tc.sent(), sent, tc.name());
        }
    }

    private static Object randomJson(Random r, int depth) {
        return randomJson(r, depth, new String[] {"tools", "nextCursor", "name", "description", "inputSchema", "x"});
    }

    /** A seeded generator of arbitrary JSON, biased toward objects with the given keys. */
    static Object randomJson(Random r, int depth, String[] keys) {
        int k = r.nextInt(8);
        if (k == 0) return null;
        if (k == 1) return r.nextBoolean();
        if (k == 2) return r.nextDouble() * 200 - 100;
        if (k == 3) return new String[] {"", "c", "health", "\u0000", "\u00e9"}[r.nextInt(5)];
        if (k <= 5 && depth > 0) {
            List<Object> arr = new ArrayList<>();
            for (int i = r.nextInt(4); i > 0; i--) arr.add(randomJson(r, depth - 1, keys));
            return arr;
        }
        if (depth > 0) {
            Map<String, Object> obj = new LinkedHashMap<>();
            for (int i = r.nextInt(4); i > 0; i--) obj.put(keys[r.nextInt(keys.length)], randomJson(r, depth - 1, keys));
            return obj;
        }
        return "s";
    }

    /** Any page decodes to tools with non-empty names, or throws INTERNAL — never another throw. */
    @Test
    @SuppressWarnings("unchecked")
    void decodeToolsPageSeededFuzz() throws Exception {
        Random r = new Random(20261211L);
        for (int i = 0; i < 5000; i++) {
            Object page = randomJson(r, 3);
            if (page instanceof Map<?, ?> m && r.nextBoolean()) {
                List<Object> tools = new ArrayList<>();
                for (int j = r.nextInt(5); j > 0; j--) tools.add(randomJson(r, 2));
                ((Map<String, Object>) m).put("tools", tools);
            }
            String wire = Json.stringify(Json.from(page));
            Connection.ToolsPage out;
            try {
                out = Connection.decodeToolsPage(Json.parse(wire));
            } catch (AikoqlException e) {
                assertEquals("INTERNAL", e.getCode(), wire);
                continue;
            }
            for (ToolInfo t : out.tools()) assertTrue(t.name() != null && !t.name().isEmpty(), wire);
            assertTrue(out.next() == null || !out.next().isEmpty(), wire);
        }
    }
}
