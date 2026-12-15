package com.aikoql.client;

import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.regex.Matcher;
import java.util.regex.Pattern;
import org.junit.jupiter.api.Test;

import static org.junit.jupiter.api.Assertions.assertEquals;

// SDK-11: every code in protocol/errors.json is exported as a public
// ErrorCodes constant and matches exactly (RED: the constants are missing).
public class ErrorCodesTest {

    @Test
    public void errorCodesMatchProtocolErrorsJson() throws Exception {
        String doc = Files.readString(Path.of("../../../protocol/errors.json"));
        Matcher m = Pattern.compile("\"code\"\\s*:\\s*\"([A-Z_]+)\"").matcher(doc);
        List<String> codes = new ArrayList<>();
        while (m.find()) {
            codes.add(m.group(1));
        }
        Map<String, String> byName = Map.ofEntries(
                Map.entry("AUTHENTICATION_FAILED", ErrorCodes.AUTHENTICATION_FAILED),
                Map.entry("AUTHORIZATION_FAILED", ErrorCodes.AUTHORIZATION_FAILED),
                Map.entry("NOT_FOUND", ErrorCodes.NOT_FOUND),
                Map.entry("INVALID_ARGUMENT", ErrorCodes.INVALID_ARGUMENT),
                Map.entry("INVALID_QUERY", ErrorCodes.INVALID_QUERY),
                Map.entry("CONFLICT", ErrorCodes.CONFLICT),
                Map.entry("VERSION_MISMATCH", ErrorCodes.VERSION_MISMATCH),
                Map.entry("TIMEOUT", ErrorCodes.TIMEOUT),
                Map.entry("CANCELLED", ErrorCodes.CANCELLED),
                Map.entry("RESOURCE_EXHAUSTED", ErrorCodes.RESOURCE_EXHAUSTED),
                Map.entry("UNAVAILABLE", ErrorCodes.UNAVAILABLE),
                Map.entry("INTERNAL", ErrorCodes.INTERNAL),
                Map.entry("PROTOCOL_ERROR", ErrorCodes.PROTOCOL_ERROR),
                Map.entry("DATA_CORRUPTION", ErrorCodes.DATA_CORRUPTION),
                Map.entry("UNKNOWN_ONTOLOGY_CONCEPT", ErrorCodes.UNKNOWN_ONTOLOGY_CONCEPT));
        assertEquals(byName.size(), codes.size(), "sync the code list");
        for (String code : codes) {
            assertEquals(code, byName.get(code), "constant for " + code);
        }
        assertEquals("UNKNOWN_TOOL", ErrorCodes.UNKNOWN_TOOL);
        assertEquals("NOT_A_PROGRAM", ErrorCodes.NOT_A_PROGRAM);
        assertEquals("FRAME_TOO_LARGE", ErrorCodes.FRAME_TOO_LARGE);
    }
}
