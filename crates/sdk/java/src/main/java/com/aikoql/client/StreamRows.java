package com.aikoql.client;

import java.util.Iterator;
import java.util.NoSuchElementException;

/**
 * SDK-10: the decoded row iterator over one queryStream: each chunk is
 * decoded strictly (malformed is PROTOCOL_ERROR) and its rows are yielded
 * as StreamRow(chunk, index, row) in chunk order. An empty stream ends
 * immediately.
 */
public final class StreamRows implements Iterator<StreamRow>, AutoCloseable {

    private final ResultSet inner;
    private java.util.ArrayDeque<StreamRow> pending = new java.util.ArrayDeque<>();
    private int chunk = 0;
    private int index = 0;
    private boolean exhausted = false;

    StreamRows(ResultSet inner) {
        this.inner = inner;
    }

    @Override
    public boolean hasNext() {
        if (!pending.isEmpty()) return true;
        if (exhausted) return false;
        try {
            while (pending.isEmpty() && !exhausted) {
                if (!inner.hasNext()) {
                    exhausted = true;
                    return false;
                }
                StreamChunk nch = Connection.decodeStreamChunk(inner.next());
                if (nch.chunk() != chunk) {
                    throw new AikoqlException(ErrorCodes.PROTOCOL_ERROR,
                            "aikoql: stream chunk out of order");
                }
                chunk++;
                index = 0;
                for (Json.Value row : nch.results()) {
                    pending.add(new StreamRow(nch.chunk(), index++, row));
                }
            }
            return !pending.isEmpty();
        } catch (AikoqlException e) {
            throw e;
        }
    }

    @Override
    public StreamRow next() {
        if (!hasNext()) throw new NoSuchElementException();
        return pending.poll();
    }

    @Override
    public void close() {
        inner.close();
    }
}
