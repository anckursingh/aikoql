package com.aikoql.client;

// SDK-02: listTools follows the server's pages, refuses a cursor that repeats, tells an old
// server (-32601) from an empty list, and preflight only lists — it calls no tool.

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.net.ServerSocket;
import java.util.ArrayList;
import java.util.Collections;
import java.util.List;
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
}
