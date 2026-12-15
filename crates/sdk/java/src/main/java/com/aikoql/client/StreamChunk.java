package com.aikoql.client;

import java.util.List;

/** SDK-10: one decoded stream frame: the head result and every notify
 * params share the shape {stream_id, chunk, done?, total_chunks?,
 * results}. */
public record StreamChunk(String streamId, int chunk, boolean done, Integer totalChunks,
        List<Json.Value> results) {
}
