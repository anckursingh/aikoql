package com.aikoql.client;

import java.util.Map;

/** SDK-05: the query projection — semantic (canonical names) or raw
 * (physical names). */
public enum QueryMode {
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

