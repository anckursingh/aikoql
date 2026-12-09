package com.aikoql.consumer;

import com.aikoql.client.Json;
import org.junit.jupiter.api.Test;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNull;

// An external consumer (a different package) must be able to read the
// Json.Value every Connection call returns — it was package-private, so a
// Gradle/Maven app could call remember() but never read the koid back.
class PublicJsonApiTest {
    @Test
    void consumerReadsFieldsOfAResult() throws Exception {
        Json.Value v = Json.parse("{\"koid\":\"k1\",\"properties\":{\"n\":7,\"tags\":[\"a\",\"b\"]}}");
        assertEquals("k1", Json.jsonStr(Json.dotGet(v, "koid")));
        assertEquals("7", Json.jsonStr(Json.dotGet(v, "properties.n")));
        assertEquals("b", Json.jsonStr(Json.dotGet(v, "properties.tags.1")));
        assertNull(Json.dotGet(v, "missing.path"));
        assertEquals("{\"koid\":\"k1\"}", Json.stringify(Json.parse("{\"koid\":\"k1\"}")));
    }
}
