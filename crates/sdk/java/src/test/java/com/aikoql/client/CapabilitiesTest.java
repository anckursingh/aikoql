package com.aikoql.client;

// SDK-02 / SDK-07 on a real server: the server's own tool list with schemas, a preflight that
// names what is missing and calls nothing, and the identity the token gives. Skipped without
// AIKOQL_MCP_BIN.

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.io.File;
import java.net.ServerSocket;
import java.net.Socket;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.HashSet;
import java.util.List;
import java.util.Set;
import org.junit.jupiter.api.Assumptions;
import org.junit.jupiter.api.Test;

class CapabilitiesTest {

    @Test
    void listsTheServersToolsAndPreflightsWithoutCallingThem() throws Exception {
        String bin = System.getenv("AIKOQL_MCP_BIN");
        Assumptions.assumeTrue(bin != null, "AIKOQL_MCP_BIN not set — real-server test skipped");
        int port;
        try (ServerSocket probe = new ServerSocket(0)) {
            port = probe.getLocalPort();
        }
        String addr = "127.0.0.1:" + port;
        File dir = Files.createTempDirectory("java-sdk02-").toFile();
        Process proc = new ProcessBuilder(bin, "serve", new File(dir, "kb").getPath(),
                        "--listen", addr, "--tcp-token", "java-sdk02:acme:admin")
                .redirectErrorStream(true)
                .redirectOutput(ProcessBuilder.Redirect.DISCARD)
                .start();
        try {
            long deadline = System.currentTimeMillis() + 15_000;
            while (true) {
                try (Socket s = new Socket("127.0.0.1", port)) {
                    break;
                } catch (Exception e) {
                    if (System.currentTimeMillis() > deadline) throw new IllegalStateException("server never came up");
                    Thread.sleep(100);
                }
            }
            try (Connection c = AikoqlClient.dial(addr).withToken("java-sdk02")) {
                c.initialize(null);
                List<ToolInfo> tools = c.listTools(null);
                Set<String> names = new HashSet<>();
                for (ToolInfo t : tools) {
                    assertTrue(names.add(t.name()), "duplicate " + t.name());
                    assertEquals("object", Json.jsonStr(Json.dotGet(t.inputSchema(), "type")), t.name());
                    assertTrue(!t.description().isEmpty(), t.name());
                }
                assertTrue(names.size() >= 50, names.size() + " tools");
                assertEquals(List.of("no_such_tool_sdk02"),
                        c.preflight(List.of("health", "remember", "no_such_tool_sdk02"), null));
                SessionIdentity id = c.identity();
                assertEquals("acme", id.tenant());
                assertEquals("token", id.identitySource());
            }
        } finally {
            proc.destroyForcibly().waitFor();
            try (var walk = Files.walk(dir.toPath())) {
                walk.sorted(java.util.Comparator.reverseOrder()).map(Path::toFile).forEach(File::delete);
            }
        }
    }

    /** AIKOQL-001: the typed source calls reach the server's tools. The test server has no
     * [source_registration] allow-list, so a registration is refused there by design. */
    @Test
    void theTypedSourceCallsReachTheSourceTools() throws Exception {
        String bin = System.getenv("AIKOQL_MCP_BIN");
        Assumptions.assumeTrue(bin != null, "AIKOQL_MCP_BIN not set — real-server test skipped");
        int port;
        try (ServerSocket probe = new ServerSocket(0)) {
            port = probe.getLocalPort();
        }
        String addr = "127.0.0.1:" + port;
        File dir = Files.createTempDirectory("java-srcreg-").toFile();
        Process proc = new ProcessBuilder(bin, "serve", new File(dir, "kb").getPath(),
                        "--listen", addr, "--tcp-token", "java-srcreg:acme:admin")
                .redirectErrorStream(true)
                .redirectOutput(ProcessBuilder.Redirect.DISCARD)
                .start();
        try {
            long deadline = System.currentTimeMillis() + 15_000;
            while (true) {
                try (Socket s = new Socket("127.0.0.1", port)) {
                    break;
                } catch (Exception e) {
                    if (System.currentTimeMillis() > deadline) throw new IllegalStateException("server never came up");
                    Thread.sleep(100);
                }
            }
            try (Connection c = AikoqlClient.dial(addr).withToken("java-srcreg")) {
                c.initialize(null);
                assertTrue(c.sourceList(null, null) instanceof Json.Arr);
                AikoqlException e = org.junit.jupiter.api.Assertions.assertThrows(AikoqlException.class,
                        () -> c.sourceRegister(new SourceParams().name("crm").kind("sqlite")
                                .connection("env:SDK_SOURCE_CRM"), null));
                assertEquals("VALIDATION_ERROR", e.getCode());
                e = org.junit.jupiter.api.Assertions.assertThrows(AikoqlException.class,
                        () -> c.sourceRemove("no_such_source", null, null));
                assertEquals("NOT_FOUND", e.getCode());
                // a literal never leaves the client, and the error does not repeat it
                e = org.junit.jupiter.api.Assertions.assertThrows(AikoqlException.class,
                        () -> c.sourceRegister(new SourceParams().name("crm").kind("postgres")
                                .connection("postgres://u:pw@h/x"), null));
                assertEquals("INVALID_ARGUMENT", e.getCode());
                assertTrue(!e.getMessage().contains("pw@h"), e.getMessage());
            }
        } finally {
            proc.destroyForcibly().waitFor();
            try (var walk = Files.walk(dir.toPath())) {
                walk.sorted(java.util.Comparator.reverseOrder()).map(Path::toFile).forEach(File::delete);
            }
        }
    }
}
