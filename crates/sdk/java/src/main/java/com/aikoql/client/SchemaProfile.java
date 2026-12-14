package com.aikoql.client;

import java.util.List;
import java.util.Map;

/** SDK-04: one type_info entry — the stored row count. */
record SchemaTypeInfo(long count) {
}

/**
 * SDK-04: the typed discoverSchema answer. The server shape is
 * {@code {types, type_info?: {type: {count}}, total_types?}}; absent
 * type_info means empty, absent total_types means types.size(), and
 * unknown fields stay reachable only through {@link #raw()}. There is no
 * version field server-side.
 */
public record SchemaProfile(List<String> types, Map<String, SchemaTypeInfo> typeInfo,
        int totalTypes, Json.Value raw) {
}
