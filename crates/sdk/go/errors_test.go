package aikoql

// SDK-11: the protocol (JSON-RPC) code and the AIKOQL application code are separate fields, the
// application codes are exported constants, and a code this SDK does not know is kept as sent.

import (
	"context"
	"encoding/json"
	"errors"
	"math/rand"
	"os"
	"testing"
	"time"
)

func decodeRPCError(t *testing.T, frame string) *McpError {
	t.Helper()
	var r rpcResponse
	if err := json.Unmarshal([]byte(frame), &r); err != nil {
		t.Fatalf("frame: %v", err)
	}
	if r.Error == nil {
		t.Fatalf("no error in %s", frame)
	}
	return r.Error.mcpError()
}

func TestAProtocolErrorKeepsItsNumberAndNamesItsApplicationCode(t *testing.T) {
	e := decodeRPCError(t, `{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"unknown tool; tools/list names the tools this server offers","data":{"code":"UNKNOWN_TOOL"}}}`)
	if e.Code != CodeUnknownTool || e.RPCCode != RPCInvalidParams {
		t.Fatalf("got Code=%q RPCCode=%d", e.Code, e.RPCCode)
	}
	// a server older than the data.code contract: the number survives in both fields as before
	e = decodeRPCError(t, `{"jsonrpc":"2.0","id":1,"error":{"code":-32001,"message":"denied"}}`)
	if e.Code != "-32001" || e.RPCCode != -32001 {
		t.Fatalf("legacy: Code=%q RPCCode=%d", e.Code, e.RPCCode)
	}
	// a string error.code is no protocol number and no application code (only data.code names one)
	e = decodeRPCError(t, `{"jsonrpc":"2.0","id":1,"error":{"code":"VERSION_MISMATCH","message":"old"}}`)
	if e.Code != CodeInternal || e.RPCCode != 0 {
		t.Fatalf("string code: Code=%q RPCCode=%d", e.Code, e.RPCCode)
	}
	// a code from a newer server is kept exactly
	e = decodeRPCError(t, `{"jsonrpc":"2.0","id":1,"error":{"code":-32050,"message":"new","data":{"code":"SOMETHING_NEW"}}}`)
	if e.Code != "SOMETHING_NEW" || e.RPCCode != -32050 {
		t.Fatalf("future code: Code=%q RPCCode=%d", e.Code, e.RPCCode)
	}
}

func TestAToolFailureIsAnApplicationErrorWithItsRetryAdvice(t *testing.T) {
	text, _ := json.Marshal(map[string]any{"ok": false, "error": map[string]any{
		"code": "RATE_LIMITED", "message": "slow down", "retryable": true, "suggestion": "wait",
	}})
	raw, _ := json.Marshal(map[string]any{"content": []any{map[string]any{"type": "text", "text": string(text)}}, "isError": true})
	_, err := decodeToolEnvelope("t", raw)
	var e *McpError
	if !errors.As(err, &e) {
		t.Fatalf("not an McpError: %v", err)
	}
	if e.Code != CodeRateLimited || e.RPCCode != 0 || !e.Retryable || e.Suggestion != "wait" {
		t.Fatalf("got %+v", e)
	}
}

func TestTheApplicationCodesAreStableConstants(t *testing.T) {
	for got, want := range map[string]string{
		CodeUnknownTool: "UNKNOWN_TOOL", CodeInvalidArgument: "INVALID_ARGUMENT",
		CodeAccessDenied: "ACCESS_DENIED", CodeNotFound: "NOT_FOUND",
		CodeValidationError: "VALIDATION_ERROR", CodeVersionConflict: "VERSION_CONFLICT",
		CodeRateLimited: "RATE_LIMITED", CodeTimeout: "TIMEOUT", CodeRetryable: "RETRYABLE",
		CodeInternal: "INTERNAL", CodeNotLeader: "NOT_LEADER", CodeVersionMismatch: "VERSION_MISMATCH",
		CodeCompileError: "COMPILE_ERROR", CodeUnavailable: "UNAVAILABLE",
		CodeUnknownOntologyConcept: "UNKNOWN_ONTOLOGY_CONCEPT",
	} {
		if got != want {
			t.Errorf("%q != %q", got, want)
		}
	}
	if RPCParseError != -32700 || RPCInvalidRequest != -32600 || RPCMethodNotFound != -32601 ||
		RPCInvalidParams != -32602 || RPCInternalError != -32603 {
		t.Error("JSON-RPC constants")
	}
}

func TestRealServerAnUnknownToolIsUnknownToolNotInternal(t *testing.T) {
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
	_, err = c.CallTool(ctx, "this_tool_does_not_exist", map[string]any{})
	var e *McpError
	if !errors.As(err, &e) || e.Code != CodeUnknownTool || e.RPCCode != RPCInvalidParams {
		t.Fatalf("want UNKNOWN_TOOL / -32602, got %v (%+v)", err, e)
	}
	if _, err := c.Health(ctx); err != nil {
		t.Fatalf("a real tool still runs: %v", err)
	}
}

// A JSON-RPC error whose data or message is not the shape this SDK expects is still the answer to
// its request: the protocol number survives, data.code counts only as a non-empty string, and the
// frame is never skipped as noise (which left the call waiting for its deadline).
func TestAMalformedErrorFrameIsStillTheAnswerNeverNoise(t *testing.T) {
	cases := []struct {
		errJSON string
		code    string
		rpc     int
	}{
		{`{"code":-32602,"message":"bad args","data":{"code":"INVALID_ARGUMENT"}}`, CodeInvalidArgument, RPCInvalidParams},
		{`{"code":-32602,"message":"bad args","data":{"code":17}}`, "-32602", RPCInvalidParams},
		{`{"code":-32602,"message":"bad args","data":{"code":null}}`, "-32602", RPCInvalidParams},
		{`{"code":-32602,"message":"bad args","data":{}}`, "-32602", RPCInvalidParams},
		{`{"code":-32602,"message":"bad args","data":"unexpected"}`, "-32602", RPCInvalidParams},
		{`{"code":-32602,"message":"bad args","data":{"code":""}}`, "-32602", RPCInvalidParams},
		{`{"code":-32602,"message":7,"data":{"code":"INVALID_ARGUMENT"}}`, CodeInvalidArgument, RPCInvalidParams},
		{`"boom"`, CodeInternal, 0},
	}
	for _, tc := range cases {
		addr := fakeServer(t, func(t *testing.T, req rpcFrame) []rpcFrame {
			return []rpcFrame{{JSONRPC: "2.0", ID: req.ID, Error: json.RawMessage(tc.errJSON)}}
		})
		ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
		c, err := Dial(ctx, addr)
		if err != nil {
			t.Fatal(err)
		}
		_, err = c.CallTool(ctx, "health", nil)
		var me *McpError
		if !errors.As(err, &me) || me.Code != tc.code || me.RPCCode != tc.rpc {
			t.Errorf("%s: want Code=%q RPCCode=%d, got %v", tc.errJSON, tc.code, tc.rpc, err)
		}
		c.Close()
		cancel()
	}
}

// Robustness: any error member decodes — the frame is never noise — to a non-empty code; data.code
// is the code only when it is a non-empty string.
func TestRPCErrorSeededFuzz(t *testing.T) {
	r := rand.New(rand.NewSource(20261212))
	keys := []string{"code", "message", "data", "x"}
	for i := 0; i < 5000; i++ {
		member := randomJSONWith(r, 3, keys)
		frame, _ := json.Marshal(map[string]any{"id": 1, "error": member})
		var resp rpcResponse
		if err := json.Unmarshal(frame, &resp); err != nil {
			t.Fatalf("%s: the frame failed to decode (it would be skipped as noise): %v", frame, err)
		}
		if member == nil {
			if resp.Error != nil {
				t.Fatalf("%s: a null error is no error", frame)
			}
			continue
		}
		me := resp.Error.mcpError()
		if me.Code == "" {
			t.Fatalf("%s: empty code", frame)
		}
		m, _ := member.(map[string]any)
		d, _ := m["data"].(map[string]any)
		if app, ok := d["code"].(string); ok && app != "" && me.Code != app {
			t.Fatalf("%s: data.code %q not the code %q", frame, app, me.Code)
		}
	}
}

// SDK-11: every code in protocol/errors.json has an exported constant whose
// value matches exactly (RED: the taxonomy constants are missing today).
func TestEverySDK012CodeHasAConstantMatchingProtocolErrorsJSON(t *testing.T) {
	raw, err := os.ReadFile("../../../protocol/errors.json")
	if err != nil {
		t.Fatalf("read protocol/errors.json: %v", err)
	}
	var doc struct {
		Codes []struct {
			Code string `json:"code"`
		} `json:"codes"`
	}
	if err := json.Unmarshal(raw, &doc); err != nil {
		t.Fatalf("protocol/errors.json: %v", err)
	}
	byName := map[string]string{
		"AUTHENTICATION_FAILED":     CodeAuthenticationFailed,
		"AUTHORIZATION_FAILED":      CodeAuthorizationFailed,
		"NOT_FOUND":                 CodeNotFound,
		"INVALID_ARGUMENT":          CodeInvalidArgument,
		"INVALID_QUERY":             CodeInvalidQuery,
		"CONFLICT":                  CodeConflict,
		"VERSION_MISMATCH":          CodeVersionMismatch,
		"TIMEOUT":                   CodeTimeout,
		"CANCELLED":                 CodeCancelled,
		"RESOURCE_EXHAUSTED":        CodeResourceExhausted,
		"UNAVAILABLE":               CodeUnavailable,
		"INTERNAL":                  CodeInternal,
		"PROTOCOL_ERROR":            CodeProtocolError,
		"DATA_CORRUPTION":           CodeDataCorruption,
		"UNKNOWN_ONTOLOGY_CONCEPT":  CodeUnknownOntologyConcept,
	}
	if len(doc.Codes) != len(byName) {
		t.Fatalf("protocol/errors.json has %d codes, the map %d — sync them", len(doc.Codes), len(byName))
	}
	for _, c := range doc.Codes {
		v, ok := byName[c.Code]
		if !ok {
			t.Fatalf("code %q has no constant mapping in the test", c.Code)
		}
		if v != c.Code {
			t.Fatalf("constant for %q is %q, must match exactly", c.Code, v)
		}
	}
	if CodeNotAProgram != "NOT_A_PROGRAM" || CodeFrameTooLarge != "FRAME_TOO_LARGE" {
		t.Fatal("client-local CodeNotAProgram/CodeFrameTooLarge must match their strings")
	}
}
