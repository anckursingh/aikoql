package aikoql

// SDK-10: the structured stream row decoder and framing. The head result
// and every notify params share the shape {stream_id, chunk, done?,
// total_chunks?, results}; malformed is PROTOCOL_ERROR, never skipped.
// QueryRows yields StreamRow{chunk, index, row} lazily in chunk order.

import (
	"bytes"
	"context"
	"encoding/json"
)

// StreamRow is one decoded row with its position: chunk order, then row
// order.
type StreamRow struct {
	Chunk int
	Index int
	Row   json.RawMessage
}

// StreamChunk is one decoded stream frame.
type StreamChunk struct {
	StreamID    string
	Chunk       int
	Done        bool
	TotalChunks *int
	Results     []json.RawMessage
}

// decodeStreamChunk decodes one head/notify frame strictly (SDK-10).
func decodeStreamChunk(params json.RawMessage) (*StreamChunk, error) {
	var doc map[string]json.RawMessage
	if err := json.Unmarshal(params, &doc); err != nil {
		return nil, &McpError{Code: CodeProtocolError,
			Message: "aikoql: stream frame is not an object"}
	}
	sidRaw, ok := doc["stream_id"]
	if !ok {
		return nil, &McpError{Code: CodeProtocolError,
			Message: "aikoql: stream frame has no stream_id"}
	}
	var sid string
	if err := json.Unmarshal(sidRaw, &sid); err != nil || sid == "" {
		return nil, &McpError{Code: CodeProtocolError,
			Message: "aikoql: stream frame stream_id is not a non-empty string"}
	}
	// pointer decodes: JSON null is rejected, not read as the zero value
	var chunk int
	if err := json.Unmarshal(doc["chunk"], &chunk); err != nil ||
		bytes.Equal(bytes.TrimSpace(doc["chunk"]), []byte("null")) || chunk < 0 {
		return nil, &McpError{Code: CodeProtocolError,
			Message: "aikoql: stream frame chunk is not a non-negative integer"}
	}
	resultsRaw, ok := doc["results"]
	if !ok {
		return nil, &McpError{Code: CodeProtocolError,
			Message: "aikoql: stream frame has no results"}
	}
	if bytes.Equal(bytes.TrimSpace(resultsRaw), []byte("null")) {
		return nil, &McpError{Code: CodeProtocolError,
			Message: "aikoql: stream frame results is not an array"}
	}
	var results []json.RawMessage
	if err := json.Unmarshal(resultsRaw, &results); err != nil {
		return nil, &McpError{Code: CodeProtocolError,
			Message: "aikoql: stream frame results is not an array"}
	}
	ch := &StreamChunk{StreamID: sid, Chunk: chunk, Results: results}
	if doneRaw, ok := doc["done"]; ok {
		if bytes.Equal(bytes.TrimSpace(doneRaw), []byte("null")) {
			return nil, &McpError{Code: CodeProtocolError,
				Message: "aikoql: stream frame done is not a boolean"}
		}
		var done bool
		if err := json.Unmarshal(doneRaw, &done); err != nil {
			return nil, &McpError{Code: CodeProtocolError,
				Message: "aikoql: stream frame done is not a boolean"}
		}
		ch.Done = done
	}
	if totalRaw, ok := doc["total_chunks"]; ok {
		if bytes.Equal(bytes.TrimSpace(totalRaw), []byte("null")) {
			return nil, &McpError{Code: CodeProtocolError,
				Message: "aikoql: stream frame total_chunks is not a non-negative integer"}
		}
		var total int
		if err := json.Unmarshal(totalRaw, &total); err != nil || total < 0 {
			return nil, &McpError{Code: CodeProtocolError,
				Message: "aikoql: stream frame total_chunks is not a non-negative integer"}
		}
		ch.TotalChunks = &total
	}
	return ch, nil
}

// QueryRows runs one typed query and yields its decoded rows (SDK-10):
// StreamRow{chunk, index, row} lazily, in arrival order — nothing is
// buffered beyond the current chunk. Explain is refused client-side.
func (c *Client) QueryRows(ctx context.Context, p QueryParams, yieldFn func(StreamRow) error) error {
	if p.Explain {
		return &McpError{Code: CodeInvalidArgument,
			Message: "aikoql: QueryRows does not accept Explain"}
	}
	args, err := buildQueryArgs(p)
	if err != nil {
		return err // client-side validation runs before the probe
	}
	if err := c.ensureQueryFeatures(ctx, p.Mode, false); err != nil {
		return err
	}
	expected := -1
	return c.stream(ctx, "aikoql/stream", args, func(frame json.RawMessage) error {
		ch, derr := decodeStreamChunk(frame)
		if derr != nil {
			return derr
		}
		if expected == -1 {
			if ch.Chunk != 0 {
				return &McpError{Code: CodeProtocolError,
					Message: "aikoql: the stream's first chunk is not 0"}
			}
			expected = 0
		} else if ch.Chunk != expected {
			return &McpError{Code: CodeProtocolError,
				Message: "aikoql: stream chunk out of order"}
		}
		expected++
		for i, row := range ch.Results {
			if err := yieldFn(StreamRow{Chunk: ch.Chunk, Index: i, Row: row}); err != nil {
				return err
			}
		}
		return nil
	})
}
