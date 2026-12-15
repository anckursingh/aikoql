package com.aikoql.client;

// SDK-10: the structured stream row decoder. Malformed frames are
// PROTOCOL_ERROR, never skipped; StreamRow carries chunk/index/row.

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;

import java.util.List;
import java.util.Map;
import org.junit.jupiter.api.Test;

class StreamRowsTest {

    @Test
    void decodesFramesAndRejectsMalformed() throws Exception {
        StreamChunk ch = Connection.decodeStreamChunk(Json.from(Map.of(
                "stream_id", "s", "chunk", 0, "total_chunks", 2,
                "results", List.of(Map.of("a", 1)), "future", 1)));
        assertEquals("s", ch.streamId());
        assertEquals(0, ch.chunk());
        assertEquals(false, ch.done());
        assertEquals(2, ch.totalChunks());
        assertEquals(1, ch.results().size());
        for (Object bad : new Object[]{
                Map.of("chunk", 0, "total_chunks", 1, "results", List.of()),
                Map.of("stream_id", "", "chunk", 0, "total_chunks", 1, "results", List.of()),
                Map.of("stream_id", "s", "chunk", "x", "total_chunks", 1, "results", List.of()),
                Map.of("stream_id", "s", "chunk", -1, "total_chunks", 1, "results", List.of()),
                Map.of("stream_id", "s", "chunk", 0, "total_chunks", 1, "results", "x"),
                Map.of("stream_id", "s", "chunk", 0, "done", "yes", "results", List.of()),
                Map.of("stream_id", "s", "chunk", 0, "total_chunks", -1, "results", List.of()),
        }) {
            AikoqlException e = assertThrows(AikoqlException.class,
                    () -> Connection.decodeStreamChunk(Json.from(bad)),
                    "malformed chunk must be rejected: " + bad);
            assertEquals(ErrorCodes.PROTOCOL_ERROR, e.getCode());
        }
    }
}
