package aikoql

// PR 14 red-team attack tests (SDK-01/04/05/06/09/10/11). These assert the
// contracts in docs/DATABASE-API.md, docs/version-compatibility.md and
// docs/error-codes.md. Nothing is fixed here; a failing test records a
// defect with the observed behavior in its message.

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net"
	"sync"
	"testing"
	"time"
)

// rtWrite is one raw chunk the scripted server writes (no trailing newline
// is added) after an optional delay.
type rtWrite struct {
	data  string
	delay time.Duration
}

func rtJSON(t *testing.T, v any) rtWrite {
	t.Helper()
	b, err := json.Marshal(v)
	if err != nil {
		t.Fatalf("marshal: %v", err)
	}
	return rtWrite{data: string(b) + "\n"}
}

// rtServer serves one connection, answering each request line through
// respond (raw chunks as returned); it keeps the connection open until the
// client closes or the test ends.
func rtServer(t *testing.T, respond func(t *testing.T, req rpcFrame) []rtWrite) string {
	t.Helper()
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatalf("listen: %v", err)
	}
	var mu sync.Mutex
	var conns []net.Conn
	t.Cleanup(func() {
		_ = ln.Close()
		mu.Lock()
		for _, c := range conns {
			_ = c.Close()
		}
		mu.Unlock()
	})
	go func() {
		conn, err := ln.Accept()
		if err != nil {
			return
		}
		mu.Lock()
		conns = append(conns, conn)
		mu.Unlock()
		defer conn.Close()
		r := bufio.NewReader(conn)
		for {
			line, err := r.ReadString('\n')
			if err != nil {
				return
			}
			var req rpcFrame
			if err := json.Unmarshal([]byte(line), &req); err != nil {
				return
			}
			for _, w := range respond(t, req) {
				if w.delay > 0 {
					time.Sleep(w.delay)
				}
				if _, err := conn.Write([]byte(w.data)); err != nil {
					return
				}
			}
		}
	}()
	return ln.Addr().String()
}

func rtInit(t *testing.T, req rpcFrame) rtWrite {
	t.Helper()
	return rtJSON(t, map[string]any{"jsonrpc": "2.0", "id": req.ID,
		"result": map[string]any{"serverInfo": map[string]any{"version": MIN_SERVER_VERSION}}})
}

func rtToolSuccess(t *testing.T, req rpcFrame, data any) rtWrite {
	t.Helper()
	text, _ := json.Marshal(data)
	env := map[string]any{"content": []any{map[string]any{"type": "text", "text": string(text)}}, "isError": false}
	return rtJSON(t, map[string]any{"jsonrpc": "2.0", "id": req.ID, "result": env})
}

// rtSchema returns a tools/list response listing the given aikoql
// inputSchema (nil means an old schema without the options).
func rtToolsList(t *testing.T, req rpcFrame, aikoqlSchema any) rtWrite {
	t.Helper()
	tools := []any{}
	if aikoqlSchema != nil {
		tools = append(tools, map[string]any{"name": "aikoql", "description": "query", "inputSchema": aikoqlSchema})
	}
	return rtJSON(t, map[string]any{"jsonrpc": "2.0", "id": req.ID,
		"result": map[string]any{"tools": tools}})
}

func rtDialInitialized(t *testing.T, addr string) *Client {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	c, err := Dial(ctx, addr, WithToken("s3cret"))
	if err != nil {
		t.Fatalf("Dial: %v", err)
	}
	t.Cleanup(func() { _ = c.Close() })
	if err := c.Initialize(ctx); err != nil {
		t.Fatalf("Initialize: %v", err)
	}
	return c
}

func rtQueryRows(c *Client, ctx context.Context, p QueryParams) ([]StreamRow, error) {
	var rows []StreamRow
	err := c.QueryRows(ctx, p, func(row StreamRow) error {
		rows = append(rows, row)
		return nil
	})
	return rows, err
}

func TestRedTeamPoolConfig(t *testing.T) {
	dialed := 0
	factory := func(context.Context) (*Client, error) {
		dialed++
		return nil, errors.New("must not dial")
	}
	for _, tc := range []struct {
		name string
		cfg  PoolConfig
	}{
		{"nil factory", PoolConfig{}},
		{"negative max", PoolConfig{Factory: factory, MaxConns: -1}},
		{"min idle above default max", PoolConfig{Factory: factory, MaxConns: 0, MinIdle: 11}},
		{"min idle above max", PoolConfig{Factory: factory, MaxConns: 2, MinIdle: 3}},
		{"negative min idle", PoolConfig{Factory: factory, MinIdle: -1}},
		{"negative acquire", PoolConfig{Factory: factory, AcquireTimeout: -time.Second}},
		{"negative idle", PoolConfig{Factory: factory, IdleTimeout: -time.Second}},
		{"negative lifetime", PoolConfig{Factory: factory, MaxLifetime: -time.Second}},
		{"negative health", PoolConfig{Factory: factory, HealthCheckInterval: -time.Second}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			p, err := NewPool(tc.cfg)
			if p != nil || err == nil {
				t.Fatalf("NewPool accepted unusable config %s: p=%v err=%v", tc.name, p, err)
			}
			var me *McpError
			if !errors.As(err, &me) || me.Code != CodeInvalidArgument {
				t.Fatalf("want *McpError INVALID_ARGUMENT, got %T %v", err, err)
			}
		})
	}
	if dialed != 0 {
		t.Fatalf("invalid configs dialed the factory %d times", dialed)
	}
	p, err := NewPool(PoolConfig{Factory: factory})
	if err != nil || p == nil {
		t.Fatalf("zero values must build a pool with defaults: %v", err)
	}
	if dialed != 0 {
		t.Fatalf("NewPool with zero defaults dialed %d times", dialed)
	}
	if p.Stats().Total != 0 {
		t.Fatalf("new pool must have no connections: %+v", p.Stats())
	}
}

func TestRedTeamQueryValidationBeforeProbe(t *testing.T) {
	validSchema := map[string]any{"type": "object", "properties": map[string]any{
		"query":   map[string]any{"type": "string"},
		"mode":    map[string]any{"type": "string", "enum": []any{"semantic", "raw"}},
		"explain": map[string]any{"type": "boolean"},
	}}
	run := func(t *testing.T, schema any, p QueryParams) (error, int, int) {
		t.Helper()
		var mu sync.Mutex
		lists, calls := 0, 0
		addr := rtServer(t, func(t *testing.T, req rpcFrame) []rtWrite {
			switch req.Method {
			case "initialize":
				return []rtWrite{rtInit(t, req)}
			case "tools/list":
				mu.Lock()
				lists++
				mu.Unlock()
				return []rtWrite{rtToolsList(t, req, schema)}
			case "tools/call":
				mu.Lock()
				calls++
				mu.Unlock()
				return []rtWrite{rtToolSuccess(t, req, map[string]any{"results": []any{}})}
			}
			return nil
		})
		c := rtDialInitialized(t, addr)
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		_, err := c.Query(ctx, p)
		mu.Lock()
		defer mu.Unlock()
		return err, lists, calls
	}
	for _, tc := range []struct {
		name string
		p    QueryParams
	}{
		{"empty query with mode", QueryParams{Query: "", Mode: QueryModeRaw}},
		{"empty query with explain", QueryParams{Query: "", Explain: true}},
		{"invalid mode string", QueryParams{Query: "q", Mode: "SEMANTIC"}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			err, lists, calls := run(t, validSchema, tc.p)
			if err == nil {
				t.Fatal("expected INVALID_ARGUMENT")
			}
			var me *McpError
			if !errors.As(err, &me) || me.Code != CodeInvalidArgument {
				t.Fatalf("want INVALID_ARGUMENT, got %v", err)
			}
			if lists != 0 || calls != 0 {
				t.Fatalf("invalid args must make no wire call: tools/list=%d aikoql=%d (err=%v)", lists, calls, err)
			}
		})
	}
	t.Run("old server must still answer INVALID_ARGUMENT not VERSION_MISMATCH", func(t *testing.T) {
		oldSchema := map[string]any{"type": "object", "properties": map[string]any{
			"query": map[string]any{"type": "string"},
		}}
		err, lists, calls := run(t, oldSchema, QueryParams{Query: "", Mode: QueryModeRaw})
		var me *McpError
		if err == nil || !errors.As(err, &me) || me.Code != CodeInvalidArgument {
			t.Fatalf("want INVALID_ARGUMENT before probe, got %v (tools/list=%d aikoql=%d)", err, lists, calls)
		}
		if lists != 0 || calls != 0 {
			t.Fatalf("no wire call may precede validation: tools/list=%d aikoql=%d", lists, calls)
		}
	})
}

func TestRedTeamQueryOptionsSchemaStrictness(t *testing.T) {
	run := func(t *testing.T, schema any, toolsListErr bool, p QueryParams) (error, int, int) {
		t.Helper()
		var mu sync.Mutex
		lists, calls := 0, 0
		addr := rtServer(t, func(t *testing.T, req rpcFrame) []rtWrite {
			switch req.Method {
			case "initialize":
				return []rtWrite{rtInit(t, req)}
			case "tools/list":
				mu.Lock()
				lists++
				mu.Unlock()
				if toolsListErr {
					return []rtWrite{rtJSON(t, map[string]any{"jsonrpc": "2.0", "id": req.ID,
						"error": map[string]any{"code": -32601, "message": "method not found"}})}
				}
				return []rtWrite{rtToolsList(t, req, schema)}
			case "tools/call":
				mu.Lock()
				calls++
				mu.Unlock()
				return []rtWrite{rtToolSuccess(t, req, map[string]any{"results": []any{}})}
			}
			return nil
		})
		c := rtDialInitialized(t, addr)
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		_, err := c.Query(ctx, p)
		mu.Lock()
		defer mu.Unlock()
		return err, lists, calls
	}
	modeOnly := func(modeSchema any) map[string]any {
		return map[string]any{"type": "object", "properties": map[string]any{
			"query": map[string]any{"type": "string"}, "mode": modeSchema,
		}}
	}
	explainOnly := func(explainSchema any) map[string]any {
		return map[string]any{"type": "object", "properties": map[string]any{
			"query": map[string]any{"type": "string"}, "explain": explainSchema,
		}}
	}
	// each case must be VERSION_MISMATCH and must send zero aikoql calls
	for _, tc := range []struct {
		name    string
		schema  any
		listErr bool
		p       QueryParams
	}{
		{"mode property without enum", modeOnly(map[string]any{"type": "string"}), false,
			QueryParams{Query: "q", Mode: QueryModeRaw}},
		{"mode enum excludes raw", modeOnly(map[string]any{"type": "string", "enum": []any{"semantic"}}), false,
			QueryParams{Query: "q", Mode: QueryModeRaw}},
		{"explain property not a boolean schema", explainOnly(map[string]any{"type": "string"}), false,
			QueryParams{Query: "q", Explain: true}},
		{"explain property null", explainOnly(nil), false,
			QueryParams{Query: "q", Explain: true}},
		{"malformed properties non-object", map[string]any{"type": "object", "properties": "nope"}, false,
			QueryParams{Query: "q", Mode: QueryModeRaw}},
		{"aikoql tool absent", nil, false,
			QueryParams{Query: "q", Mode: QueryModeRaw}},
		{"tools/list -32601", nil, true,
			QueryParams{Query: "q", Mode: QueryModeRaw}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			err, _, calls := run(t, tc.schema, tc.listErr, tc.p)
			var me *McpError
			if err == nil || !errors.As(err, &me) || me.Code != CodeVersionMismatch {
				t.Fatalf("want VERSION_MISMATCH, got %T %v (aikoql calls=%d)", err, err, calls)
			}
			if calls != 0 {
				t.Fatalf("no aikoql call may be sent, got %d", calls)
			}
		})
	}
}

func TestRedTeamQueryProbeCacheAndPlainQuery(t *testing.T) {
	validSchema := map[string]any{"type": "object", "properties": map[string]any{
		"query":   map[string]any{"type": "string"},
		"mode":    map[string]any{"type": "string", "enum": []any{"semantic", "raw"}},
		"explain": map[string]any{"type": "boolean"},
	}}
	var mu sync.Mutex
	lists, calls := 0, 0
	addr := rtServer(t, func(t *testing.T, req rpcFrame) []rtWrite {
		switch req.Method {
		case "initialize":
			return []rtWrite{rtInit(t, req)}
		case "tools/list":
			mu.Lock()
			lists++
			mu.Unlock()
			return []rtWrite{rtToolsList(t, req, validSchema)}
		case "tools/call":
			mu.Lock()
			calls++
			mu.Unlock()
			return []rtWrite{rtToolSuccess(t, req, map[string]any{"results": []any{}})}
		}
		return nil
	})
	c := rtDialInitialized(t, addr)
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	for _, p := range []QueryParams{
		{Query: "q"},
		{Query: "q", Mode: QueryModeRaw},
		{Query: "q", Explain: true},
	} {
		if _, err := c.Query(ctx, p); err != nil {
			t.Fatalf("Query(%+v): %v", p, err)
		}
	}
	mu.Lock()
	defer mu.Unlock()
	if lists != 1 {
		t.Fatalf("tools/list must be probed once (cached) and never for a plain query, got %d", lists)
	}
	if calls != 3 {
		t.Fatalf("aikoql calls: got %d want 3", calls)
	}
}

func TestRedTeamQueryIdentityFieldsUnrepresentable(t *testing.T) {
	args, err := buildQueryArgs(QueryParams{Query: "q", Subject: "alice", Mode: QueryModeRaw, Explain: true, Params: map[string]any{"who": "ada"}})
	if err != nil {
		t.Fatalf("buildQueryArgs: %v", err)
	}
	for _, forbidden := range []string{"tenant", "roles", "agent_id"} {
		if _, ok := args[forbidden]; ok {
			t.Fatalf("forbidden session field %q is representable in query args: %v", forbidden, args)
		}
	}
	if args["query"] != "q" || args["subject"] != "alice" || args["mode"] != "raw" || args["explain"] != true {
		t.Fatalf("query args: %v", args)
	}
}

func TestRedTeamQueryRowsValidation(t *testing.T) {
	validSchema := map[string]any{"type": "object", "properties": map[string]any{
		"query":   map[string]any{"type": "string"},
		"mode":    map[string]any{"type": "string", "enum": []any{"semantic", "raw"}},
		"explain": map[string]any{"type": "boolean"},
	}}
	run := func(t *testing.T, p QueryParams) (error, []string) {
		t.Helper()
		var mu sync.Mutex
		methods := []string{}
		addr := rtServer(t, func(t *testing.T, req rpcFrame) []rtWrite {
			mu.Lock()
			methods = append(methods, req.Method)
			mu.Unlock()
			switch req.Method {
			case "initialize":
				return []rtWrite{rtInit(t, req)}
			case "tools/list":
				return []rtWrite{rtToolsList(t, req, validSchema)}
			case "aikoql/stream":
				return []rtWrite{rtJSON(t, map[string]any{"jsonrpc": "2.0", "id": req.ID,
					"result": map[string]any{"stream_id": "s", "chunk": 0, "total_chunks": 0, "results": []any{}}})}
			}
			return nil
		})
		c := rtDialInitialized(t, addr)
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		_, err := rtQueryRows(c, ctx, p)
		mu.Lock()
		defer mu.Unlock()
		return err, append([]string(nil), methods...)
	}
	for _, tc := range []struct {
		name string
		p    QueryParams
	}{
		{"empty query", QueryParams{Query: ""}},
		{"empty query with mode", QueryParams{Query: "", Mode: QueryModeRaw}},
		{"invalid mode with empty query", QueryParams{Query: "", Mode: "SEMANTIC"}},
		{"explain refused", QueryParams{Query: "q", Explain: true}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			err, methods := run(t, tc.p)
			var me *McpError
			if err == nil || !errors.As(err, &me) || me.Code != CodeInvalidArgument {
				t.Fatalf("want INVALID_ARGUMENT, got %v (methods=%v)", err, methods)
			}
			for _, m := range methods {
				if m != "initialize" {
					t.Fatalf("invalid query_rows args must make no wire call, sent %v", methods)
				}
			}
		})
	}
}

func TestRedTeamQueryRowsForwardsOptions(t *testing.T) {
	validSchema := map[string]any{"type": "object", "properties": map[string]any{
		"query":   map[string]any{"type": "string"},
		"mode":    map[string]any{"type": "string", "enum": []any{"semantic", "raw"}},
		"explain": map[string]any{"type": "boolean"},
	}}
	var mu sync.Mutex
	var streamParams map[string]any
	addr := rtServer(t, func(t *testing.T, req rpcFrame) []rtWrite {
		switch req.Method {
		case "initialize":
			return []rtWrite{rtInit(t, req)}
		case "tools/list":
			return []rtWrite{rtToolsList(t, req, validSchema)}
		case "aikoql/stream":
			var p map[string]any
			_ = json.Unmarshal(req.Params, &p)
			mu.Lock()
			streamParams = p
			mu.Unlock()
			return []rtWrite{rtJSON(t, map[string]any{"jsonrpc": "2.0", "id": req.ID,
				"result": map[string]any{"stream_id": "s", "chunk": 0, "total_chunks": 0, "results": []any{}}})}
		}
		return nil
	})
	c := rtDialInitialized(t, addr)
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	if _, err := rtQueryRows(c, ctx, QueryParams{Query: "q", Params: map[string]any{"who": "ada"},
		Subject: "alice", Mode: QueryModeRaw}); err != nil {
		t.Fatalf("QueryRows: %v", err)
	}
	mu.Lock()
	defer mu.Unlock()
	if streamParams["mode"] != "raw" || streamParams["subject"] != "alice" {
		t.Fatalf("query_rows must forward mode/subject, got %v", streamParams)
	}
	if p, ok := streamParams["params"].(map[string]any); !ok || p["who"] != "ada" {
		t.Fatalf("query_rows must forward params, got %v", streamParams)
	}
}

func TestRedTeamDecodeStreamChunkStrict(t *testing.T) {
	bad := []string{
		`null`, `[]`, `"x"`, `123`,
		`{"chunk":0,"results":[]}`,
		`{"stream_id":"","chunk":0,"results":[]}`,
		`{"stream_id":5,"chunk":0,"results":[]}`,
		`{"stream_id":"s","chunk":"0","results":[]}`,
		`{"stream_id":"s","chunk":-1,"results":[]}`,
		`{"stream_id":"s","chunk":1.5,"results":[]}`,
		`{"stream_id":"s","chunk":true,"results":[]}`,
		`{"stream_id":"s","chunk":null,"results":[]}`,
		`{"stream_id":"s","chunk":0,"results":null}`,
		`{"stream_id":"s","chunk":0,"results":"x"}`,
		`{"stream_id":"s","chunk":0,"results":{}}`,
		`{"stream_id":"s","chunk":0,"done":"yes","results":[]}`,
		`{"stream_id":"s","chunk":0,"done":1,"results":[]}`,
		`{"stream_id":"s","chunk":0,"done":null,"results":[]}`,
		`{"stream_id":"s","chunk":0,"total_chunks":-1,"results":[]}`,
		`{"stream_id":"s","chunk":0,"total_chunks":"2","results":[]}`,
		`{"stream_id":"s","chunk":0,"total_chunks":1.5,"results":[]}`,
		`{"stream_id":"s","chunk":0,"total_chunks":null,"results":[]}`,
	}
	for _, raw := range bad {
		if _, err := decodeStreamChunk(json.RawMessage(raw)); err == nil {
			t.Errorf("malformed stream frame accepted: %s", raw)
		} else {
			var me *McpError
			if !errors.As(err, &me) || me.Code != CodeProtocolError {
				t.Errorf("want PROTOCOL_ERROR for %s, got %T %v", raw, err, err)
			}
		}
	}
	good := json.RawMessage(`{"stream_id":"s","chunk":0,"results":[{"a":1}],"future":1}`)
	if _, err := decodeStreamChunk(good); err != nil {
		t.Fatalf("valid frame rejected: %v", err)
	}
}

func TestRedTeamSchemaDecodeStrict(t *testing.T) {
	raw := `{"types":["t"],"type_info":{"t":{"count":2,"future":1}},"total_types":1,"future":true}`
	p, err := decodeSchemaProfile(json.RawMessage(raw))
	if err != nil {
		t.Fatalf("valid profile rejected: %v", err)
	}
	if string(p.Raw) != raw || p.Types[0] != "t" || p.TypeInfo["t"].Count != 2 || p.TotalTypes != 1 {
		t.Fatalf("valid profile decoded wrong: %+v raw=%s", p, p.Raw)
	}
	bad := []string{
		`null`, `[]`, `"x"`, `123`, `{}`,
		`{"types":null}`,
		`{"types":"t"}`,
		`{"types":[1]}`,
		`{"types":[null]}`,
		`{"types":["t"],"type_info":null}`,
		`{"types":["t"],"type_info":[]}`,
		`{"types":["t"],"type_info":{"t":null}}`,
		`{"types":["t"],"type_info":{"t":{"count":"5"}}}`,
		`{"types":["t"],"type_info":{"t":{"count":1.5}}}`,
		`{"types":["t"],"type_info":{"t":{"count":-1}}}`,
		`{"types":["t"],"type_info":{"t":{"count":null}}}`,
		`{"types":["t"],"type_info":{"t":{"count":true}}}`,
		`{"types":["t"],"type_info":{"t":{}}}`,
		`{"types":["t"],"total_types":"5"}`,
		`{"types":["t"],"total_types":null}`,
		`{"types":["t"],"total_types":1.5}`,
		`{"types":["t"],"total_types":-1}`,
		`{"types":["t"],"total_types":true}`,
	}
	for _, r := range bad {
		if _, err := decodeSchemaProfile(json.RawMessage(r)); err == nil {
			t.Errorf("malformed schema payload accepted: %s", r)
		}
	}
}

func TestRedTeamStreamHeadOrdering(t *testing.T) {
	server := func(t *testing.T, head, notify string) string {
		return rtServer(t, func(t *testing.T, req rpcFrame) []rtWrite {
			switch req.Method {
			case "initialize":
				return []rtWrite{rtInit(t, req)}
			case "aikoql/stream":
				out := []rtWrite{rtWrite{data: head + "\n"}}
				if notify != "" {
					out = append(out, rtWrite{data: notify + "\n"})
				}
				return out
			}
			return nil
		})
	}
	t.Run("head chunk must be 0", func(t *testing.T) {
		addr := server(t, `{"jsonrpc":"2.0","id":2,"result":{"stream_id":"s","chunk":5,"total_chunks":0,"results":[{"a":1}]}}`, "")
		c := rtDialInitialized(t, addr)
		ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
		defer cancel()
		rows, err := rtQueryRows(c, ctx, QueryParams{Query: "q"})
		if err == nil {
			t.Fatalf("head starting at chunk 5 must be PROTOCOL_ERROR, got rows %+v", rows)
		}
		var me *McpError
		if !errors.As(err, &me) || me.Code != CodeProtocolError {
			t.Fatalf("want PROTOCOL_ERROR, got %v", err)
		}
	})
	t.Run("later chunk out of order", func(t *testing.T) {
		addr := server(t,
			`{"jsonrpc":"2.0","id":2,"result":{"stream_id":"s","chunk":0,"total_chunks":2,"results":[]}}`,
			`{"jsonrpc":"2.0","method":"notifications/notify","params":{"stream_id":"s","chunk":2,"done":true,"results":[]}}`)
		c := rtDialInitialized(t, addr)
		ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
		defer cancel()
		_, err := rtQueryRows(c, ctx, QueryParams{Query: "q"})
		var me *McpError
		if !errors.As(err, &me) || me.Code != CodeProtocolError {
			t.Fatalf("chunk 0 then 2 must be PROTOCOL_ERROR, got %v", err)
		}
	})
}

func TestRedTeamStreamCountEndsWithoutDone(t *testing.T) {
	addr := rtServer(t, func(t *testing.T, req rpcFrame) []rtWrite {
		switch req.Method {
		case "initialize":
			return []rtWrite{rtInit(t, req)}
		case "aikoql/stream":
			return []rtWrite{
				rtWrite{data: `{"jsonrpc":"2.0","id":2,"result":{"stream_id":"s","chunk":0,"total_chunks":2,"results":[]}}` + "\n"},
				rtWrite{data: `{"jsonrpc":"2.0","method":"notifications/notify","params":{"stream_id":"s","chunk":1,"results":[{"a":1}]}}` + "\n"},
			}
		}
		return nil
	})
	c := rtDialInitialized(t, addr)
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
	defer cancel()
	rows, err := rtQueryRows(c, ctx, QueryParams{Query: "q"})
	if err != nil {
		t.Fatalf("stream of total_chunks 2 with no done must complete at the count, got %v", err)
	}
	if len(rows) != 1 || rows[0].Chunk != 1 || rows[0].Index != 0 {
		t.Fatalf("rows: %+v", rows)
	}
}

func TestRedTeamStreamMalformedNotify(t *testing.T) {
	streamCase := func(t *testing.T, frames ...string) ([]StreamRow, error) {
		t.Helper()
		addr := rtServer(t, func(t *testing.T, req rpcFrame) []rtWrite {
			switch req.Method {
			case "initialize":
				return []rtWrite{rtInit(t, req)}
			case "aikoql/stream":
				out := make([]rtWrite, 0, len(frames))
				for _, f := range frames {
					out = append(out, rtWrite{data: f + "\n"})
				}
				return out
			}
			return nil
		})
		c := rtDialInitialized(t, addr)
		ctx, cancel := context.WithTimeout(context.Background(), 700*time.Millisecond)
		defer cancel()
		rows, err := rtQueryRows(c, ctx, QueryParams{Query: "q"})
		return rows, err
	}
	head2 := `{"jsonrpc":"2.0","id":2,"result":{"stream_id":"s","chunk":0,"total_chunks":2,"results":[]}}`
	cases := []struct {
		name   string
		frames []string
	}{
		{"done non-bool", []string{
			head2,
			`{"jsonrpc":"2.0","method":"notifications/notify","params":{"stream_id":"s","chunk":1,"results":[{"a":1}],"done":"yes"}}`,
		}},
		{"params null", []string{
			head2,
			`{"jsonrpc":"2.0","method":"notifications/notify","params":null}`,
			`{"jsonrpc":"2.0","method":"notifications/notify","params":{"stream_id":"s","chunk":1,"done":true,"results":[{"a":1}]}}`,
		}},
		{"non-JSON while streaming", []string{
			head2,
			`GARBAGE`,
			`{"jsonrpc":"2.0","method":"notifications/notify","params":{"stream_id":"s","chunk":1,"done":true,"results":[{"a":1}]}}`,
		}},
		{"results null", []string{
			head2,
			`{"jsonrpc":"2.0","method":"notifications/notify","params":{"stream_id":"s","chunk":1,"done":true,"results":null}}`,
		}},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			rows, err := streamCase(t, tc.frames...)
			var me *McpError
			if err == nil || !errors.As(err, &me) || me.Code != CodeProtocolError {
				t.Fatalf("want PROTOCOL_ERROR, got rows=%+v err=%T %v", rows, err, err)
			}
		})
	}
}

func TestRedTeamStreamHeadMalformedTypedError(t *testing.T) {
	for _, head := range []string{
		`[]`,
		`{"stream_id":5,"chunk":0,"total_chunks":0,"results":[]}`,
		`{"stream_id":"s","chunk":0,"total_chunks":"two","results":[]}`,
	} {
		addr := rtServer(t, func(t *testing.T, req rpcFrame) []rtWrite {
			switch req.Method {
			case "initialize":
				return []rtWrite{rtInit(t, req)}
			case "aikoql/stream":
				return []rtWrite{rtWrite{data: fmt.Sprintf(`{"jsonrpc":"2.0","id":2,"result":%s}`, head) + "\n"}}
			}
			return nil
		})
		c := rtDialInitialized(t, addr)
		ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
		_, err := rtQueryRows(c, ctx, QueryParams{Query: "q"})
		cancel()
		var me *McpError
		if err == nil || !errors.As(err, &me) || me.Code != CodeProtocolError {
			t.Fatalf("malformed head %s must be typed PROTOCOL_ERROR, got %T %v", head, err, err)
		}
	}
}

func TestRedTeamStreamCancellationNoHang(t *testing.T) {
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatalf("listen: %v", err)
	}
	defer ln.Close()
	go func() {
		conn, err := ln.Accept()
		if err != nil {
			return
		}
		defer conn.Close()
		r := bufio.NewReader(conn)
		for {
			line, err := r.ReadString('\n')
			if err != nil {
				return
			}
			var req rpcFrame
			if json.Unmarshal([]byte(line), &req) != nil {
				return
			}
			switch req.Method {
			case "initialize":
				_, _ = conn.Write([]byte(rtInit(t, req).data))
			case "aikoql/stream":
				_, _ = conn.Write([]byte(`{"jsonrpc":"2.0","id":2,"result":{"stream_id":"s","chunk":0,"total_chunks":2,"results":[]}}` + "\n"))
				time.Sleep(1500 * time.Millisecond) // hold the connection, then close
				return
			}
		}
	}()
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	c, err := Dial(ctx, ln.Addr().String(), WithToken("s3cret"))
	if err != nil {
		t.Fatalf("Dial: %v", err)
	}
	if err := c.Initialize(ctx); err != nil {
		t.Fatalf("Initialize: %v", err)
	}
	t.Cleanup(func() { _ = c.Close() }) // closes after the server already dropped the conn
	streamCtx, streamCancel := context.WithCancel(context.Background())
	done := make(chan error, 1)
	go func() {
		_, err := rtQueryRows(c, streamCtx, QueryParams{Query: "q"})
		done <- err
	}()
	time.Sleep(150 * time.Millisecond)
	streamCancel()
	select {
	case err := <-done:
		if err == nil {
			t.Fatal("cancelled stream must return an error")
		}
	case <-time.After(800 * time.Millisecond):
		// let the goroutine finish once the server closes at 1.5s, so teardown
		// does not deadlock on c.mu
		<-done
		t.Fatal("cancelling a blocked stream hung: QueryRows did not return despite ctx cancel")
	}
}

func TestRedTeamErrorConstantsAndUnknownCodes(t *testing.T) {
	all := map[string]string{
		"UNKNOWN_TOOL": CodeUnknownTool, "INVALID_ARGUMENT": CodeInvalidArgument,
		"ACCESS_DENIED": CodeAccessDenied, "NOT_FOUND": CodeNotFound,
		"VALIDATION_ERROR": CodeValidationError, "VERSION_CONFLICT": CodeVersionConflict,
		"RATE_LIMITED": CodeRateLimited, "TIMEOUT": CodeTimeout, "RETRYABLE": CodeRetryable,
		"INTERNAL": CodeInternal, "NOT_LEADER": CodeNotLeader, "COMPILE_ERROR": CodeCompileError,
		"VERSION_MISMATCH": CodeVersionMismatch, "UNAVAILABLE": CodeUnavailable,
		"AUTHENTICATION_FAILED": CodeAuthenticationFailed, "AUTHORIZATION_FAILED": CodeAuthorizationFailed,
		"INVALID_QUERY": CodeInvalidQuery, "CONFLICT": CodeConflict, "CANCELLED": CodeCancelled,
		"RESOURCE_EXHAUSTED": CodeResourceExhausted, "PROTOCOL_ERROR": CodeProtocolError,
		"DATA_CORRUPTION": CodeDataCorruption, "UNKNOWN_ONTOLOGY_CONCEPT": CodeUnknownOntologyConcept,
		"NOT_A_PROGRAM": CodeNotAProgram, "FRAME_TOO_LARGE": CodeFrameTooLarge,
	}
	for want, got := range all {
		if got != want {
			t.Errorf("constant %q = %q", want, got)
		}
	}
	e := decodeRPCError(t, `{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"m","data":{"code":"FUTURE_X"}}}`)
	if e.Code != "FUTURE_X" || e.RPCCode != -32602 {
		t.Fatalf("unknown wire code: Code=%q RPCCode=%d", e.Code, e.RPCCode)
	}
	e = decodeRPCError(t, `{"jsonrpc":"2.0","id":1,"error":{"code":-32077,"message":"m"}}`)
	if e.Code != "-32077" || e.RPCCode != -32077 {
		t.Fatalf("unknown numeric code: Code=%q RPCCode=%d", e.Code, e.RPCCode)
	}
	text := ` { "ok" : false, "error" : {"code":"FUTURE_Y","message":"m","retryable":true,"suggestion":"s"} } `
	textJSON, _ := json.Marshal(text)
	raw := json.RawMessage(`{"content":[{"type":"text","text":` + string(textJSON) + `}],"isError":true}`)
	_, err := decodeToolEnvelope("t", raw)
	var me *McpError
	if !errors.As(err, &me) || me.Code != "FUTURE_Y" || me.RPCCode != 0 || !me.Retryable || me.Suggestion != "s" || me.Raw != text {
		t.Fatalf("unknown envelope code: %+v err=%v", me, err)
	}
}
