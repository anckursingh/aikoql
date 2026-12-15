package aikoql

// SDK-04: the DiscoverSchema answer decodes into a typed SchemaProfile —
// the server shape {types, type_info:{type:{count}}, total_types} — with
// the exact payload kept in Raw. Malformed payloads fail closed: the
// malformed-payload error, never a partial or empty success.

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"testing"
	"time"
)

func TestSchemaProfileDecodesServerShapeAndKeepsRaw(t *testing.T) {
	raw := `{"types":["t"],"type_info":{"t":{"count":2,"future":1}},"total_types":1,"future":true}`
	p, err := decodeSchemaProfile(json.RawMessage(raw))
	if err != nil {
		t.Fatalf("decode: %v", err)
	}
	if len(p.Types) != 1 || p.Types[0] != "t" {
		t.Fatalf("types: %v", p.Types)
	}
	if p.TypeInfo["t"].Count != 2 {
		t.Fatalf("count: %+v", p.TypeInfo)
	}
	if p.TotalTypes != 1 {
		t.Fatalf("total_types: %d", p.TotalTypes)
	}
	if string(p.Raw) != raw {
		t.Fatalf("raw must be the exact payload: %s", p.Raw)
	}
	// empty schema, absent optionals
	p, err = decodeSchemaProfile(json.RawMessage(`{"types":[]}`))
	if err != nil {
		t.Fatalf("empty decode: %v", err)
	}
	if len(p.Types) != 0 || len(p.TypeInfo) != 0 || p.TotalTypes != 0 {
		t.Fatalf("empty profile: %+v", p)
	}
	// absent total_types = len(types); unknown fields ignored
	p, err = decodeSchemaProfile(json.RawMessage(`{"types":["a","b"],"future":1}`))
	if err != nil {
		t.Fatalf("optional decode: %v", err)
	}
	if p.TotalTypes != 2 {
		t.Fatalf("total_types must default to len(types): %d", p.TotalTypes)
	}
}

func TestSchemaProfileRejectsMalformedPayloads(t *testing.T) {
	for _, raw := range []string{
		`[1,2]`,
		`"x"`,
		`{"types":"t"}`,
		`{"types":[1]}`,
		`{"types":["t"],"type_info":{"t":{"count":-1}}}`,
		`{"types":["t"],"type_info":{"t":{"count":1.5}}}`,
		`{"types":["t"],"type_info":{"t":{}}}`,
		`{"types":["t"],"type_info":"x"}`,
		`{"types":["t"],"total_types":"x"}`,
		`{"types":["t"],"total_types":-1}`,
	} {
		if _, err := decodeSchemaProfile(json.RawMessage(raw)); err == nil {
			t.Errorf("malformed payload must be rejected: %s", raw)
		}
	}
}

func TestRealServerDiscoverSchemaReturnsTypedProfile(t *testing.T) {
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
	empty, err := c.DiscoverSchema(ctx)
	if err != nil {
		t.Fatalf("DiscoverSchema on an empty db: %v", err)
	}
	if len(empty.Types) != 0 || len(empty.Raw) == 0 {
		t.Fatalf("empty profile must have no types and a raw payload: %+v", empty)
	}
	if _, err := c.Remember(ctx, RememberParams{TypeName: "sp_type", Properties: map[string]any{"name": "ada"}}); err != nil {
		t.Fatalf("Remember: %v", err)
	}
	p, err := c.DiscoverSchema(ctx)
	if err != nil {
		t.Fatalf("DiscoverSchema after a remember: %v", err)
	}
	found := false
	for _, ty := range p.Types {
		if ty == "sp_type" {
			found = true
		}
	}
	if !found {
		t.Fatalf("types must contain sp_type: %v", p.Types)
	}
	if info, ok := p.TypeInfo["sp_type"]; !ok || info.Count != 1 {
		t.Fatalf("type_info[sp_type] must count 1: %+v", p.TypeInfo)
	}
	if len(p.Raw) == 0 {
		t.Fatal("raw must keep the exact payload")
	}
}

// an unexpected DiscoverSchema failure is an *McpError, never a panic
func TestDiscoverSchemaErrorIsTyped(t *testing.T) {
	_, err := decodeSchemaProfile(json.RawMessage(`{"types":5}`))
	var me *McpError
	if !errors.As(err, &me) {
		t.Fatalf("malformed profile must be an *McpError, got %v", err)
	}
}
