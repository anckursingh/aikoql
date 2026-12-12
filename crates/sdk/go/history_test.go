package aikoql

// AIKOQL-008: a scope with no ontology has an empty history, which the SDK decodes as a success.

import (
	"context"
	"encoding/json"
	"os"
	"testing"
	"time"
)

func TestRealServerAnEmptyOntologyHistoryIsAnEmptyList(t *testing.T) {
	bin := os.Getenv("AIKOQL_MCP_BIN")
	if bin == "" {
		t.Skip("AIKOQL_MCP_BIN not set — real-server integration test skipped")
	}
	addr, stop := startRealServer(t, bin)
	defer stop()
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()
	c, err := Dial(ctx, addr, WithToken("s3cret"))
	if err != nil {
		t.Fatalf("Dial: %v", err)
	}
	defer c.Close()
	if err := c.Initialize(ctx); err != nil {
		t.Fatalf("Initialize: %v", err)
	}
	raw, err := c.CallTool(ctx, "ontology_history", map[string]any{})
	if err != nil {
		t.Fatalf("empty history: %v", err)
	}
	var h struct {
		KOID     *string           `json:"koid"`
		Versions []json.RawMessage `json:"versions"`
		More     bool              `json:"more"`
	}
	if err := json.Unmarshal(raw, &h); err != nil || h.KOID != nil || h.Versions == nil || len(h.Versions) != 0 || h.More {
		t.Fatalf("got %s (%v)", raw, err)
	}
}
