package com.aikoql.client;

// The PR #75 follow-up wire contracts, on a scripted server: a matched response with a malformed
// error member is still the answer to its request.

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;

import java.net.ServerSocket;
import java.util.List;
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
}
