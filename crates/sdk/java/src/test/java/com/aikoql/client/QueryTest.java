package com.aikoql.client;

// SDK-05/06: the canonical typed query API. QueryParams carries query
// (required), params, subject, mode (semantic|raw) and explain; invalid
// values are INVALID_ARGUMENT client-side (no wire call); a server whose
// aikoql schema lacks mode/explain is VERSION_MISMATCH (no query sent);
// plain queries never probe tools/list. Subject is the ACL calling
// principal only — tenant/roles/agent_id are not exposed.

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.util.LinkedHashMap;
import java.util.Map;
import org.junit.jupiter.api.Test;

class QueryTest {

    @Test
    void queryArgsCarryOptions() throws Exception {
        Map<String, Object> minimal = Map.of("query", "MATCH x RETURN *");
        assertEquals(minimal, Connection.buildQueryArgs(new QueryParams("MATCH x RETURN *")));
        Map<String, Object> params = new LinkedHashMap<>();
        params.put("query", "q");
        params.put("params", Map.of("who", "ada"));
        assertEquals(params, Connection.buildQueryArgs(
                new QueryParams("q", Map.of("who", "ada"), "", null, false)));
        Map<String, Object> subject = new LinkedHashMap<>();
        subject.put("query", "q");
        subject.put("subject", "alice");
        assertEquals(subject, Connection.buildQueryArgs(
                new QueryParams("q", null, "alice", null, false)));
        Map<String, Object> mode = new LinkedHashMap<>();
        mode.put("query", "q");
        mode.put("mode", "raw");
        assertEquals(mode, Connection.buildQueryArgs(
                new QueryParams("q", null, "", QueryMode.RAW, false)));
        Map<String, Object> explain = new LinkedHashMap<>();
        explain.put("query", "q");
        explain.put("explain", true);
        assertEquals(explain, Connection.buildQueryArgs(
                new QueryParams("q", null, "", null, true)));
        assertEquals(Map.of("query", "q"), Connection.buildQueryArgs(
                new QueryParams("q", null, "", null, false)));
        assertThrows(AikoqlException.class, () -> Connection.buildQueryArgs(new QueryParams("")),
                "a missing query must be INVALID_ARGUMENT");
        assertThrows(AikoqlException.class, () -> QueryMode.of("OTHER"),
                "an unknown mode must be INVALID_ARGUMENT");
    }

    @Test
    void nullSubjectIsAbsent() throws Exception {
        Map<String, Object> args = Connection.buildQueryArgs(
                new QueryParams("q", null, null, null, false));
        assertTrue(!args.containsKey("subject"), "null subject is absent: " + args);
    }
}
