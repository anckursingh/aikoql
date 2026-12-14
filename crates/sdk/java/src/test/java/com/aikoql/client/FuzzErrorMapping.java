package com.aikoql.client;

import java.nio.charset.StandardCharsets;

// §14 L1: the error-code mapping — the input is a raw JSON token (as a code
// arrives on the wire); embedded in a frame and mapped, an integer literal within
// ±(2^53-1) comes out as its decimal form and every other token as INTERNAL
// (the Go §11 FuzzErrorMapping). Garbage that cannot
// parse is skipped — it cannot arrive on the wire.
public final class FuzzErrorMapping {
    public static void fuzzerTestOneInput(byte[] data) {
        String raw = new String(data, StandardCharsets.UTF_8);
        Json.Value frame;
        try {
            frame = Json.parse("{\"code\":" + raw + ",\"message\":\"m\"}");
        } catch (AikoqlException e) {
            return; // garbage cannot arrive on the wire
        }
        AikoqlException me = Connection.rpcError(frame);
        if (me.getCode().isEmpty()) throw new AssertionError("mapped code is empty");
        // the error.code rule: only an integer literal within ±(2^53-1) is a number (its decimal form is
        // the code); anything else is INTERNAL
        String lit = raw.strip();
        String want = "INTERNAL";
        if (lit.matches("-?(0|[1-9][0-9]*)")) {
            try {
                long v = Long.parseLong(lit);
                if (v >= -((1L << 53) - 1) && v <= (1L << 53) - 1) {
                    want = Long.toString(v);
                }
            } catch (NumberFormatException outOfRange) {
                // past 64 bits: no number
            }
        }
        if (!me.getCode().equals(want)) {
            throw new AssertionError("code drifted: " + raw + " -> " + me.getCode()
                    + ", want " + want);
        }
        if (!me.getCode().equals(Connection.rpcError(frame).getCode())) {
            throw new AssertionError("mapping is not deterministic");
        }
    }

    private FuzzErrorMapping() {}
}
