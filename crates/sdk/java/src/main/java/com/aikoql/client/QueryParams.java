package com.aikoql.client;

import java.util.Map;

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
