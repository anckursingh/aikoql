package com.aikoql.client;

import java.util.Map;

/** SDK-05: the query projection — semantic (canonical names) or raw
 * (physical names). */
enum QueryMode {
    SEMANTIC("semantic"),
    RAW("raw");

    final String wire;

    QueryMode(String wire) {
        this.wire = wire;
    }

    static QueryMode of(String value) {
        for (QueryMode m : values()) {
            if (m.wire.equals(value)) return m;
        }
        throw AikoqlException.invalidArgument("aikoql: mode must be semantic or raw");
    }
}

/**
 * SDK-05/06: one typed query. {@code null} values are omitted on the wire;
 * {@code subject} is the ACL calling principal only — tenant/roles/
 * agent_id are not exposed.
 */
public record QueryParams(String query, Map<String, Object> params, String subject,
        QueryMode mode, boolean explain) {

    public QueryParams(String query) {
        this(query, null, null, null, false);
    }

    public QueryParams(String query, Map<String, Object> params, String subject,
            QueryMode mode, boolean explain) {
        this.query = query;
        this.params = params;
        this.subject = subject;
        this.mode = mode;
        this.explain = explain;
    }
}
