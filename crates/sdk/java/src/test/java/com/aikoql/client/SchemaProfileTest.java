package com.aikoql.client;

// SDK-04: the discoverSchema answer decodes into a typed SchemaProfile —
// the server shape {types, type_info:{type:{count}}, total_types} — with
// the exact payload kept in raw. Malformed payloads fail closed.

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertSame;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.util.List;
import java.util.Map;
import org.junit.jupiter.api.Test;

class SchemaProfileTest {

    @Test
    void decodesServerShapeAndKeepsRaw() throws Exception {
        Json.Value input = Json.from(Map.of(
                "types", List.of("t"),
                "type_info", Map.of("t", Map.of("count", 2, "future", 1)),
                "total_types", 1,
                "future", true));
        SchemaProfile p = Connection.decodeSchemaProfile(input);
        assertEquals(List.of("t"), p.types());
        assertEquals(2L, p.typeInfo().get("t").count());
        assertEquals(1, p.totalTypes());
        assertSame(input, p.raw());
        SchemaProfile empty = Connection.decodeSchemaProfile(Json.from(Map.of("types", List.of())));
        assertTrue(empty.types().isEmpty());
        assertTrue(empty.typeInfo().isEmpty());
        assertEquals(0, empty.totalTypes());
        SchemaProfile defaulted = Connection.decodeSchemaProfile(Json.from(Map.of(
                "types", List.of("a", "b"), "future", 1)));
        assertEquals(2, defaulted.totalTypes());
    }

    @Test
    void rejectsMalformedProfiles() {
        for (Object bad : new Object[]{
                List.of(1, 2),
                "x",
                Map.of("types", "t"),
                Map.of("types", List.of(1)),
                Map.of("types", List.of("t"), "type_info", Map.of("t", Map.of("count", -1))),
                Map.of("types", List.of("t"), "type_info", Map.of("t", Map.of("count", 1.5))),
                Map.of("types", List.of("t"), "type_info", Map.of("t", Map.of())),
                Map.of("types", List.of("t"), "type_info", "x"),
                Map.of("types", List.of("t"), "total_types", "x"),
                Map.of("types", List.of("t"), "total_types", -1),
        }) {
            assertThrows(AikoqlException.class,
                    () -> Connection.decodeSchemaProfile(Json.from(bad)),
                    "malformed payload must be rejected: " + bad);
        }
    }
}
