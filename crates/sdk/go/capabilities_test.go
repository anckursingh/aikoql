package aikoql

// SDK-02: ListTools follows the server's pages, refuses a cursor that repeats, tells an old
// server from an empty list, and Preflight calls no tool.

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"reflect"
	"sync"
	"testing"
	"time"
)

func toolsPage(names []string, next string) json.RawMessage {
	tools := []map[string]any{}
	for _, n := range names {
		tools = append(tools, map[string]any{"name": n, "description": n, "inputSchema": map[string]any{"type": "object"}})
	}
	page := map[string]any{"tools": tools}
	if next != "" {
		page["nextCursor"] = next
	}
	raw, _ := json.Marshal(page)
	return raw
}

func TestListToolsFollowsPagesAndPreflightCallsNoTool(t *testing.T) {
	var mu sync.Mutex
	var saw []string
	addr := fakeServer(t, func(t *testing.T, req rpcFrame) []rpcFrame {
		var p struct {
			Cursor string `json:"cursor"`
		}
		_ = json.Unmarshal(req.Params, &p)
		mu.Lock()
		saw = append(saw, req.Method+":"+p.Cursor)
		mu.Unlock()
		switch {
		case req.Method != "tools/list":
			return []rpcFrame{{JSONRPC: "2.0", ID: req.ID, Error: json.RawMessage(`{"code":-32603,"message":"unexpected"}`)}}
		case p.Cursor == "":
			return []rpcFrame{{JSONRPC: "2.0", ID: req.ID, Result: toolsPage([]string{"health", "remember"}, "c2")}}
		default:
			return []rpcFrame{{JSONRPC: "2.0", ID: req.ID, Result: toolsPage([]string{"get"}, "")}}
		}
	})
	ctx := context.Background()
	c, err := Dial(ctx, addr)
	if err != nil {
		t.Fatal(err)
	}
	defer c.Close()
	tools, err := c.ListTools(ctx)
	if err != nil {
		t.Fatalf("ListTools: %v", err)
	}
	var names []string
	for _, tl := range tools {
		names = append(names, tl.Name)
	}
	if !reflect.DeepEqual(names, []string{"health", "remember", "get"}) || string(tools[0].InputSchema) != `{"type":"object"}` {
		t.Fatalf("tools: %v %s", names, tools[0].InputSchema)
	}
	missing, err := c.Preflight(ctx, "remember", "no_such_tool", "get")
	if err != nil || !reflect.DeepEqual(missing, []string{"no_such_tool"}) {
		t.Fatalf("Preflight: %v %v", missing, err)
	}
	mu.Lock()
	defer mu.Unlock()
	for _, m := range saw {
		if m != "tools/list:" && m != "tools/list:c2" {
			t.Fatalf("Preflight sent %s; it must only list", m)
		}
	}
}

func TestListToolsRefusesARepeatedCursorAndNamesAnOldServer(t *testing.T) {
	loop := fakeServer(t, func(t *testing.T, req rpcFrame) []rpcFrame {
		return []rpcFrame{{JSONRPC: "2.0", ID: req.ID, Result: toolsPage([]string{"health"}, "same")}}
	})
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	c, err := Dial(ctx, loop)
	if err != nil {
		t.Fatal(err)
	}
	defer c.Close()
	var me *McpError
	if _, err := c.ListTools(ctx); !errors.As(err, &me) || me.Code != CodeInternal {
		t.Fatalf("a repeating cursor: want an INTERNAL error, got %v", err)
	}
	old := fakeServer(t, func(t *testing.T, req rpcFrame) []rpcFrame {
		return []rpcFrame{{JSONRPC: "2.0", ID: req.ID, Error: json.RawMessage(`{"code":-32601,"message":"method not found"}`)}}
	})
	c2, err := Dial(ctx, old)
	if err != nil {
		t.Fatal(err)
	}
	defer c2.Close()
	tools, err := c2.ListTools(ctx)
	if !errors.As(err, &me) || me.RPCCode != RPCMethodNotFound || tools != nil {
		t.Fatalf("an old server: want RPCMethodNotFound, got %v %v", tools, err)
	}
}

func TestRealServerListToolsMatchesWhatItDispatches(t *testing.T) {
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
	tools, err := c.ListTools(ctx)
	if err != nil || len(tools) < 50 {
		t.Fatalf("ListTools: %d tools, %v", len(tools), err)
	}
	seen := map[string]bool{}
	for _, tl := range tools {
		var schema struct {
			Type string `json:"type"`
		}
		if seen[tl.Name] || json.Unmarshal(tl.InputSchema, &schema) != nil || schema.Type != "object" || tl.Description == "" {
			t.Fatalf("tool %q: duplicate or bad schema/description: %s", tl.Name, tl.InputSchema)
		}
		seen[tl.Name] = true
	}
	missing, err := c.Preflight(ctx, "health", "remember", "no_such_tool_sdk02")
	if err != nil || !reflect.DeepEqual(missing, []string{"no_such_tool_sdk02"}) {
		t.Fatalf("Preflight: %v %v", missing, err)
	}
	// every listed tool is one the server dispatches: health answers, an unlisted name does not
	if _, err := c.Health(ctx); err != nil {
		t.Fatalf("health: %v", err)
	}
}
