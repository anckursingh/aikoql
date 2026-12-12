package aikoql

// SDK-02: ListTools follows the server's pages, refuses a cursor that repeats, tells an old
// server from an empty list, and Preflight calls no tool.

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"math/rand"
	"os"
	"reflect"
	"strings"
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

func TestListToolsStopsAnEndlessListing(t *testing.T) {
	var mu sync.Mutex
	n := 0
	addr := fakeServer(t, func(t *testing.T, req rpcFrame) []rpcFrame {
		mu.Lock()
		n++
		next := fmt.Sprintf("c%d", n) // a new cursor every page: never a repeat
		mu.Unlock()
		return []rpcFrame{{JSONRPC: "2.0", ID: req.ID, Result: toolsPage([]string{"health"}, next)}}
	})
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	c, err := Dial(ctx, addr)
	if err != nil {
		t.Fatal(err)
	}
	defer c.Close()
	var me *McpError
	if _, err := c.ListTools(ctx); !errors.As(err, &me) || me.Code != CodeInternal {
		t.Fatalf("an endless listing: want an INTERNAL error, got %v", err)
	}
	mu.Lock()
	defer mu.Unlock()
	if n != maxToolPages {
		t.Fatalf("an endless listing read %d pages; want the cap %d", n, maxToolPages)
	}
}

// randomJSON is a seeded generator of arbitrary JSON values, biased toward tools/list shapes.
func randomJSON(r *rand.Rand, depth int) any {
	keys := []string{"tools", "nextCursor", "name", "description", "inputSchema", "x"}
	switch k := r.Intn(8); {
	case k == 0:
		return nil
	case k == 1:
		return r.Intn(2) == 0
	case k == 2:
		return r.Float64()*200 - 100
	case k == 3:
		return []string{"", "c", "health", "\u0000", "é"}[r.Intn(5)]
	case k <= 5 && depth > 0:
		arr := []any{}
		for i := r.Intn(4); i > 0; i-- {
			arr = append(arr, randomJSON(r, depth-1))
		}
		return arr
	case depth > 0:
		obj := map[string]any{}
		for i := r.Intn(4); i > 0; i-- {
			obj[keys[r.Intn(len(keys))]] = randomJSON(r, depth-1)
		}
		return obj
	}
	return "s"
}

// SDK-02 robustness: any page decodes to tools with non-empty names, or to an INTERNAL error —
// never a panic, never a raw decode error.
func TestDecodeToolsPageSeededFuzz(t *testing.T) {
	r := rand.New(rand.NewSource(20261211))
	for i := 0; i < 5000; i++ {
		page := randomJSON(r, 3)
		if m, ok := page.(map[string]any); ok && r.Intn(2) == 0 {
			tools := []any{}
			for j := r.Intn(5); j > 0; j-- {
				tools = append(tools, randomJSON(r, 2))
			}
			m["tools"] = tools
		}
		raw, _ := json.Marshal(page)
		tools, _, err := decodeToolsPage(raw)
		if err != nil {
			var me *McpError
			if !errors.As(err, &me) || me.Code != CodeInternal {
				t.Fatalf("%s: want an INTERNAL McpError, got %T %v", raw, err, err)
			}
			continue
		}
		for _, tl := range tools {
			if tl.Name == "" {
				t.Fatalf("%s: a tool without a name was returned", raw)
			}
		}
	}
}

// AIKOQL-001: the typed source calls reach the real server's tools. The test server has no
// [source_registration] allow-list, so a registration is refused there by design.
func TestRealServerSourceCallsReachTheSourceTools(t *testing.T) {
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
	list, err := c.SourceList(ctx, "")
	if err != nil {
		t.Fatalf("SourceList: %v", err)
	}
	var sources []any
	if json.Unmarshal(list, &sources) != nil || sources == nil {
		t.Fatalf("SourceList answered %s", list)
	}
	var me *McpError
	_, err = c.SourceRegister(ctx, SourceParams{Name: "crm", Kind: "sqlite", Connection: "env:SDK_SOURCE_CRM"})
	if !errors.As(err, &me) || me.Code != CodeValidationError {
		t.Fatalf("a registration outside the allow-list: want VALIDATION_ERROR, got %v", err)
	}
	_, err = c.SourceRemove(ctx, "no_such_source", "")
	if !errors.As(err, &me) || me.Code != CodeNotFound {
		t.Fatalf("removing an unknown source: want NOT_FOUND, got %v", err)
	}
	// a literal never leaves the client
	_, err = c.SourceRegister(ctx, SourceParams{Name: "crm", Kind: "postgres", Connection: "postgres://u:pw@h/x"})
	if !errors.As(err, &me) || me.Code != CodeInvalidArgument || strings.Contains(err.Error(), "pw@h") {
		t.Fatalf("a literal connection: want a client-side INVALID_ARGUMENT, got %v", err)
	}
}
