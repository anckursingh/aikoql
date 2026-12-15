package aikoql

// SDK-05/06: the canonical typed query API. QueryParams carries query
// (required), params, subject, mode (semantic|raw) and explain; invalid
// values are INVALID_ARGUMENT client-side (no wire call); a server whose
// aikoql schema lacks mode/explain is VERSION_MISMATCH (no query sent);
// plain queries never probe tools/list. Subject is the ACL calling
// principal only — tenant/roles/agent_id are not exposed.

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"reflect"
	"testing"
	"time"
)

func TestQueryArgsCarrySubjectModeExplainAndRejectBadMode(t *testing.T) {
	for _, tc := range []struct {
		name string
		p    QueryParams
		want map[string]any
	}{
		{"minimal", QueryParams{Query: "MATCH x RETURN *"}, map[string]any{"query": "MATCH x RETURN *"}},
		{"params", QueryParams{Query: "q", Params: map[string]any{"who": "ada"}}, map[string]any{"query": "q", "params": map[string]any{"who": "ada"}}},
		{"subject", QueryParams{Query: "q", Subject: "alice"}, map[string]any{"query": "q", "subject": "alice"}},
		{"semantic", QueryParams{Query: "q", Mode: QueryModeSemantic}, map[string]any{"query": "q", "mode": "semantic"}},
		{"raw", QueryParams{Query: "q", Mode: QueryModeRaw}, map[string]any{"query": "q", "mode": "raw"}},
		{"explain", QueryParams{Query: "q", Explain: true}, map[string]any{"query": "q", "explain": true}},
		{"explain false omitted", QueryParams{Query: "q", Explain: false}, map[string]any{"query": "q"}},
		{"empty subject omitted", QueryParams{Query: "q", Subject: ""}, map[string]any{"query": "q"}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			args, err := buildQueryArgs(tc.p)
			if err != nil {
				t.Fatalf("buildQueryArgs: %v", err)
			}
			if len(args) != len(tc.want) {
				t.Fatalf("args: got %v want %v", args, tc.want)
			}
			for k, v := range tc.want {
				got, ok := args[k]
				if !ok || !reflect.DeepEqual(got, v) {
					t.Fatalf("args[%q]: got %v want %v (all: %v)", k, got, v, args)
				}
			}
		})
	}
	for _, bad := range []QueryParams{
		{},
		{Query: "q", Mode: "SEMANTIC"},
		{Query: "q", Mode: "other"},
		{Query: "q", Mode: "x", Explain: true},
	} {
		if _, err := buildQueryArgs(bad); err == nil {
			t.Errorf("invalid params must be INVALID_ARGUMENT: %+v", bad)
		} else {
			var me *McpError
			if !errors.As(err, &me) || me.Code != CodeInvalidArgument {
				t.Errorf("invalid params must be *McpError INVALID_ARGUMENT, got %v", err)
			}
		}
	}
}

// a scripted server: tools/list answers once, then every tools/call is logged
func TestTypedQueryRejectsAServerWhoseSchemaLacksModeExplain(t *testing.T) {
	oldSchema := map[string]any{
		"name":        "aikoql",
		"description": "query",
		"inputSchema": map[string]any{"type": "object", "properties": map[string]any{
			"query":   map[string]any{"type": "string"},
			"params":  map[string]any{"type": "object"},
			"subject": map[string]any{"type": "string"},
		}},
	}
	calls := map[string]int{}
	addr := fakeServer(t, func(t *testing.T, req rpcFrame) []rpcFrame {
		var p txnCall
		if err := json.Unmarshal(req.Params, &p); err == nil {
			calls[p.Name]++
		}
		if req.Method == "tools/list" {
			calls["tools/list"]++
		}
		if req.Method == "initialize" {
			return []rpcFrame{{JSONRPC: "2.0", ID: req.ID,
				Result: json.RawMessage(fmt.Sprintf(`{"serverInfo":{"version":%q}}`, MIN_SERVER_VERSION))}}
		}
		if req.Method == "tools/list" {
			return []rpcFrame{{JSONRPC: "2.0", ID: req.ID,
				Result: json.RawMessage(fmt.Sprintf(`{"tools":[{"name":"aikoql","description":"q","inputSchema":%s}]}`,
					mustJSONBytes(t, oldSchema)))}}
		}
		return []rpcFrame{{JSONRPC: "2.0", ID: req.ID,
			Result: toolResult(map[string]any{"ok": true, "data": map[string]any{"results": []any{}}})}}
	})
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	c, err := Dial(ctx, addr, WithToken("s3cret"))
	if err != nil {
		t.Fatalf("Dial: %v", err)
	}
	defer c.Close()
	if err := c.Initialize(ctx); err != nil {
		t.Fatalf("Initialize: %v", err)
	}
	// an old server (no mode/explain in the schema): the options are refused
	// with VERSION_MISMATCH and NO aikoql call is sent
	if _, err := c.Query(ctx, QueryParams{Query: "q", Mode: QueryModeRaw}); err == nil {
		t.Fatal("mode against an old server must be VERSION_MISMATCH")
	} else {
		var me *McpError
		if !errors.As(err, &me) || me.Code != CodeVersionMismatch {
			t.Fatalf("want VERSION_MISMATCH, got %v", err)
		}
	}
	if calls["aikoql"] != 0 {
		t.Fatalf("no aikoql call may reach an old server, got %d", calls["aikoql"])
	}
	// a plain query sends no tools/list and runs
	if _, err := c.Query(ctx, QueryParams{Query: "q"}); err != nil {
		t.Fatalf("plain query must not probe: %v", err)
	}
	if calls["tools/list"] != 1 {
		t.Fatalf("only the option probe may list tools, got %d", calls["tools/list"])
	}
}

func TestRealServerTypedQueryExplainModeSubject(t *testing.T) {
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
	if _, err := c.Remember(ctx, RememberParams{TypeName: "person", Properties: map[string]any{"name": "ada"}}); err != nil {
		t.Fatalf("Remember: %v", err)
	}
	// explain: a plan, no results
	explain, err := c.Query(ctx, QueryParams{Query: "MATCH person RETURN *", Explain: true})
	if err != nil {
		t.Fatalf("explain: %v", err)
	}
	var plan map[string]any
	if err := json.Unmarshal(explain, &plan); err != nil {
		t.Fatalf("explain is JSON: %v", err)
	}
	if _, ok := plan["semantic"]; !ok {
		t.Fatalf("explain must carry semantic, got %v", plan)
	}
	if _, ok := plan["results"]; ok {
		t.Fatalf("explain must not carry results, got %v", plan)
	}
	// typed query equals the generic call, raw and semantic
	for _, mode := range []QueryMode{QueryModeSemantic, QueryModeRaw} {
		typed, err := c.Query(ctx, QueryParams{Query: "MATCH person RETURN *", Mode: mode})
		if err != nil {
			t.Fatalf("%s: %v", mode, err)
		}
		generic, err := c.CallTool(ctx, "aikoql", map[string]any{"query": "MATCH person RETURN *", "mode": string(mode)})
		if err != nil {
			t.Fatalf("generic %s: %v", mode, err)
		}
		if !reflect.DeepEqual(typed, generic) {
			t.Fatalf("%s: typed %s != generic %s", mode, typed, generic)
		}
	}
}

// review round: the probe must fail closed on every schema shape that
// does not truly support the option
func TestTypedQueryProbeFailsClosedOnWeakSchemas(t *testing.T) {
	for _, tc := range []struct {
		name   string
		schema map[string]any
		bad    QueryParams
	}{
		{"mode without enum", map[string]any{"type": "object", "properties": map[string]any{
			"query": map[string]any{"type": "string"},
			"mode":  map[string]any{"type": "string"},
		}}, QueryParams{Query: "q", Mode: QueryModeRaw}},
		{"enum without the value", map[string]any{"type": "object", "properties": map[string]any{
			"query": map[string]any{"type": "string"},
			"mode":  map[string]any{"type": "string", "enum": []any{"semantic"}},
		}}, QueryParams{Query: "q", Mode: QueryModeRaw}},
		{"explain not boolean", map[string]any{"type": "object", "properties": map[string]any{
			"query":   map[string]any{"type": "string"},
			"explain": map[string]any{"type": "string"},
		}}, QueryParams{Query: "q", Explain: true}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			aikoqlCalls := 0
			addr := fakeServer(t, func(t *testing.T, req rpcFrame) []rpcFrame {
				if req.Method == "initialize" {
					return []rpcFrame{{JSONRPC: "2.0", ID: req.ID,
						Result: json.RawMessage(fmt.Sprintf(`{"serverInfo":{"version":%q}}`, MIN_SERVER_VERSION))}}
				}
				if req.Method == "tools/list" {
					return []rpcFrame{{JSONRPC: "2.0", ID: req.ID,
						Result: json.RawMessage(fmt.Sprintf(`{"tools":[{"name":"aikoql","description":"q","inputSchema":%s}]}`,
							mustJSONBytes(t, tc.schema)))}}
				}
				aikoqlCalls++
				return []rpcFrame{{JSONRPC: "2.0", ID: req.ID,
					Result: json.RawMessage(`{"results":[]}`)}}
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
			if _, err := c.Query(ctx, tc.bad); err == nil {
				t.Fatal("a weak schema must be VERSION_MISMATCH")
			} else {
				var me *McpError
				if !errors.As(err, &me) || me.Code != CodeVersionMismatch {
					t.Fatalf("want VERSION_MISMATCH, got %v", err)
				}
			}
			if aikoqlCalls != 0 {
				t.Fatalf("no aikoql call may reach a weak server, got %d", aikoqlCalls)
			}
		})
	}
}

func mustJSONBytes(t *testing.T, v any) string {
	t.Helper()
	b, err := json.Marshal(v)
	if err != nil {
		t.Fatalf("marshal: %v", err)
	}
	return string(b)
}
