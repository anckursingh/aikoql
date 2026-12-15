package aikoql

// SDK-10: the structured stream row decoder and framing. StreamChunk
// decodes the head/notify shape {stream_id, chunk, done?, total_chunks?,
// results}; malformed is PROTOCOL_ERROR, never skipped. QueryRows yields
// StreamRow{chunk, index, row} lazily in chunk order; an empty stream
// (total_chunks 0/1, no notify) completes with zero rows.

import (
	"context"
	"encoding/json"
	"errors"
	"testing"
	"time"
)

func TestDecodeStreamChunkCorpusAndMalformed(t *testing.T) {
	ok := json.RawMessage(`{"stream_id":"s","chunk":0,"total_chunks":2,"results":[{"a":1}],"future":1}`)
	ch, err := decodeStreamChunk(ok)
	if err != nil {
		t.Fatalf("decode: %v", err)
	}
	if ch.StreamID != "s" || ch.Chunk != 0 || ch.Done || ch.TotalChunks == nil || *ch.TotalChunks != 2 || len(ch.Results) != 1 {
		t.Fatalf("chunk: %+v", ch)
	}
	for _, raw := range []string{
		`{"chunk":0,"total_chunks":1,"results":[]}`,
		`{"stream_id":"","chunk":0,"total_chunks":1,"results":[]}`,
		`{"stream_id":"s","chunk":"x","total_chunks":1,"results":[]}`,
		`{"stream_id":"s","chunk":-1,"total_chunks":1,"results":[]}`,
		`{"stream_id":"s","chunk":0,"total_chunks":1,"results":"x"}`,
		`{"stream_id":"s","chunk":0,"done":"yes","results":[]}`,
		`{"stream_id":"s","chunk":0,"total_chunks":-1,"results":[]}`,
	} {
		if _, err := decodeStreamChunk(json.RawMessage(raw)); err == nil {
			t.Errorf("malformed chunk must be rejected: %s", raw)
		} else {
			var me *McpError
			if !errors.As(err, &me) || me.Code != CodeProtocolError {
				t.Errorf("malformed chunk must be PROTOCOL_ERROR, got %v", err)
			}
		}
	}
}

// the empty-stream hang: total_chunks 0 ends after the head, no notify
func TestQueryRowsEmptyStreamEnds(t *testing.T) {
	addr := fakeServer(t, func(t *testing.T, req rpcFrame) []rpcFrame {
		if req.Method == "initialize" {
			return []rpcFrame{{JSONRPC: "2.0", ID: req.ID,
				Result: json.RawMessage(`{"serverInfo":{"version":"0.5.2"}}`)}}
		}
		return []rpcFrame{{JSONRPC: "2.0", ID: req.ID,
			Result: json.RawMessage(`{"stream_id":"s","chunk":0,"total_chunks":0,"results":[]}`)}}
	})
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	c, err := Dial(ctx, addr, WithToken("s3cret"))
	if err != nil {
		t.Fatalf("Dial: %v", err)
	}
	defer c.Close()
	if err := c.Initialize(ctx); err != nil {
		t.Fatalf("Initialize: %v", err)
	}
	var rows []StreamRow
	err = c.QueryRows(ctx, QueryParams{Query: "MATCH person WHERE name == \"nobody\" RETURN *"},
		func(row StreamRow) error {
			rows = append(rows, row)
			return nil
		})
	if err != nil {
		t.Fatalf("QueryRows: %v", err)
	}
	if len(rows) != 0 {
		t.Fatalf("empty stream must yield zero rows, got %d", len(rows))
	}
}
