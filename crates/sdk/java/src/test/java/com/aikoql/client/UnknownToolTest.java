package com.aikoql.client;

// SDK-11 on a real server: an unknown tool is UNKNOWN_TOOL / -32602, never
// INTERNAL, branching on the ErrorCodes constant. Skipped without
// AIKOQL_MCP_BIN.

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.fail;

import java.io.File;
import java.net.ServerSocket;
import java.net.Socket;
import java.nio.file.Files;
import java.util.Map;
import org.junit.jupiter.api.Assumptions;
import org.junit.jupiter.api.Test;

class UnknownToolTest {

    @Test
    void unknownToolIsUnknownToolNotInternal() throws Exception {
        String bin = System.getenv("AIKOQL_MCP_BIN");
        Assumptions.assumeTrue(bin != null, "AIKOQL_MCP_BIN not set — real-server test skipped");
        int port;
        try (ServerSocket probe = new ServerSocket(0)) {
            port = probe.getLocalPort();
        }
        String addr = "127.0.0.1:" + port;
        File dir = Files.createTempDirectory("java-unknown-").toFile();
        Process proc = new ProcessBuilder(bin, "serve", new File(dir, "kb").getPath(),
                        "--listen", addr, "--tcp-token", "java-sdk11::admin")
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
            try (Connection c = AikoqlClient.dial(addr).withToken("java-sdk11")) {
                c.initialize(null);
                try {
                    c.callTool("this_tool_does_not_exist", Map.of(), null);
                    fail("an unknown tool must be refused");
                } catch (AikoqlException e) {
                    assertEquals(ErrorCodes.UNKNOWN_TOOL, e.getCode(), e.getMessage());
                    assertEquals("-32602", e.getRpcCode(), e.getMessage());
                }
            }
        } finally {
            proc.destroyForcibly();
        }
    }
}
