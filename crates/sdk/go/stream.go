package aikoql

// SDK-10: the structured stream row decoder and framing. The head result
// and every notify params share the shape {stream_id, chunk, done?,
// total_chunks?, results}; malformed is PROTOCOL_ERROR, never skipped.
// QueryRows yields StreamRow{chunk, index, row} lazily in chunk order.

import (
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
	var chunk int
	if err := json.Unmarshal(doc["chunk"], &chunk); err != nil || chunk < 0 {
		return nil, &McpError{Code: CodeProtocolError,
			Message: "aikoql: stream frame chunk is not a non-negative integer"}
	}
	resultsRaw, ok := doc["results"]
	if !ok {
		return nil, &McpError{Code: CodeProtocolError,
			Message: "aikoql: stream frame has no results"}
	}
	var results []json.RawMessage
	if err := json.Unmarshal(resultsRaw, &results); err != nil {
		return nil, &McpError{Code: CodeProtocolError,
			Message: "aikoql: stream frame results is not an array"}
	}
	ch := &StreamChunk{StreamID: sid, Chunk: chunk, Results: results}
	if doneRaw, ok := doc["done"]; ok {
		var done bool
		if err := json.Unmarshal(doneRaw, &done); err != nil {
			return nil, &McpError{Code: CodeProtocolError,
				Message: "aikoql: stream frame done is not a boolean"}
		}
		ch.Done = done
	}
	if totalRaw, ok := doc["total_chunks"]; ok {
		var total int
		if err := json.Unmarshal(totalRaw, &total); err != nil || total < 0 {
			return nil, &McpError{Code: CodeProtocolError,
				Message: "aikoql: stream frame total_chunks is not a non-negative integer"}
		}
		ch.TotalChunks = &total
	}
	return ch, nil
}

// QueryRows runs one typed query and returns its decoded rows (SDK-10):
// StreamRow{chunk, index, row} in arrival order. Explain is refused
// client-side.
func (c *Client) QueryRows(ctx context.Context, p QueryParams) ([]StreamRow, error) {
	if p.Explain {
		return nil, &McpError{Code: CodeInvalidArgument,
			Message: "aikoql: QueryRows does not accept Explain"}
	}
	if err := c.ensureQueryFeatures(ctx, p.Mode, false); err != nil {
		return nil, err
	}
	args, err := buildQueryArgs(p)
	if err != nil {
		return nil, err
	}
	var rows []StreamRow
	expected := -1
	err = c.stream(ctx, "aikoql/stream", args, func(frame json.RawMessage) error {
		ch, derr := decodeStreamChunk(frame)
		if derr != nil {
			return derr
		}
		if expected == -1 {
			expected = ch.Chunk
		} else if ch.Chunk != expected {
			return &McpError{Code: CodeProtocolError,
				Message: "aikoql: stream chunk out of order"}
		}
		expected++
		for i, row := range ch.Results {
			rows = append(rows, StreamRow{Chunk: ch.Chunk, Index: i, Row: row})
		}
		return nil
	})
	return rows, err
}
