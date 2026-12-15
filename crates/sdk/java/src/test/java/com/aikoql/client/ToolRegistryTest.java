package com.aikoql.client;

// SDK-01: the versioned tool-registry artifact (protocol/tools.json) —
// the live server's full-profile tools/list must match it name,
// description and inputSchema for every tool; a stale artifact is RED.

import static org.junit.jupiter.api.Assertions.assertEquals;

import java.io.File;
import java.net.ServerSocket;
import java.net.Socket;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Comparator;
import java.util.List;
import java.util.Map;
import org.junit.jupiter.api.Assumptions;
import org.junit.jupiter.api.Test;

class ToolRegistryTest {

    /** Recursively sorts object keys so the artifact's (sorted) schemas
     * and the server's (insertion-ordered) schemas stringify identically. */
    private static Json.Value canonical(Json.Value v) {
        if (v instanceof Json.Obj o) {
            Json.Obj out = new Json.Obj();
            o.fields.entrySet().stream()
                    .sorted(java.util.Map.Entry.comparingByKey())
                    .forEach(e -> out.fields.put(e.getKey(), canonical(e.getValue())));
            return out;
        }
        if (v instanceof Json.Arr a) {
            Json.Arr out = new Json.Arr();
            for (Json.Value item : a.items) out.items.add(canonical(item));
            return out;
        }
        return v;
    }

    @Test
    void registryArtifactMatchesLiveListTools() throws Exception {
        String bin = System.getenv("AIKOQL_MCP_BIN");
        Assumptions.assumeTrue(bin != null, "AIKOQL_MCP_BIN not set — real-server test skipped");
        int port;
        try (ServerSocket probe = new ServerSocket(0)) {
            port = probe.getLocalPort();
        }
        Path artPath = Path.of("../../../protocol/tools.json");
        assertEquals(true, Files.exists(artPath), "protocol/tools.json is missing — regenerate it");
        Json.Value full = Json.parse(Files.readString(artPath));
        assertEquals("1", Json.jsonStr(Json.dotGet(full, "registry_version")));
        assertEquals("1", Json.jsonStr(Json.dotGet(full, "api_major")));
        Json.Value art = Json.dotGet(full, "tools");
        File dir = Files.createTempDirectory("java-reg-").toFile();
        Process proc = new ProcessBuilder(bin, "serve", new File(dir, "kb").getPath(),
                        "--listen", "127.0.0.1:" + port, "--tcp-token", "java-reg::admin")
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
            try (Connection c = AikoqlClient.dial("127.0.0.1:" + port).withToken("java-reg")) {
                c.initialize(null);
                List<ToolInfo> tools = new ArrayList<>(c.listTools(null));
                tools.sort(Comparator.comparing(ToolInfo::name));
                Json.Arr want = (Json.Arr) art;
                assertEquals(want.items.size(), tools.size(), "artifact tool count differs from the server");
                // the digest: sha256 over the canonical tools list — compact
                // JSON of [{name, description, inputSchema}] sorted by name,
                // each schema serialized with alphabetically sorted keys
                Json.Arr canonicalList = new Json.Arr();
                for (ToolInfo t : tools) {
                    Json.Obj entry = new Json.Obj();
                    entry.fields.put("name", new Json.Str(t.name()));
                    entry.fields.put("description", new Json.Str(t.description()));
                    entry.fields.put("inputSchema", canonical(t.inputSchema()));
                    canonicalList.items.add(entry);
                }
                java.security.MessageDigest md = java.security.MessageDigest.getInstance("SHA-256");
                byte[] sum = md.digest(Json.stringify(canonicalList).getBytes(java.nio.charset.StandardCharsets.UTF_8));
                StringBuilder hex = new StringBuilder();
                for (byte b : sum) hex.append(String.format("%02x", b));
                assertEquals(Json.jsonStr(Json.dotGet(full, "digest")), "sha256:" + hex,
                        "registry digest is stale");
                for (int i = 0; i < tools.size(); i++) {
                    Json.Obj w = (Json.Obj) want.items.get(i);
                    assertEquals(Json.jsonStr(w.fields.get("name")), tools.get(i).name());
                    assertEquals(Json.jsonStr(w.fields.get("description")), tools.get(i).description());
                    assertEquals(Json.stringify(canonical(w.fields.get("inputSchema"))),
                            Json.stringify(canonical(tools.get(i).inputSchema())));
                }
            }
        } finally {
            proc.destroyForcibly();
        }
    }
}
