package aikoql

// SDK-03: a tool's answer is a success or a failure because the server says so (isError), never
// because of what the answer's own fields are called. The server writes a success as the bare
// data with isError false, and a failure as {ok:false, error:{...}} with isError true.

import (
	"context"
	"encoding/json"
	"errors"
	"math/rand"
	"os"
	"testing"
	"time"
)

// serverFrame builds a tools/call result exactly as the server writes it.
func serverFrame(text string, isError bool) json.RawMessage {
	raw, _ := json.Marshal(map[string]any{
		"content": []any{map[string]any{"type": "text", "text": text}},
		"isError": isError,
	})
	return raw
}

func TestAToolAnswerIsDecidedByIsErrorNotByItsFieldNames(t *testing.T) {
	for _, c := range []struct{ name, text, want string }{
		{"non-empty success", `{"koid":"k1","version":2}`, `{"koid":"k1","version":2}`},
		{"empty success", `{"results":[]}`, `{"results":[]}`},
		// a success whose own fields are named ok / data / error is still that success, whole
		{"business ok:false", `{"ok":false,"reason":"drill failed"}`, `{"ok":false,"reason":"drill failed"}`},
		{"business data key", `{"data":1,"more":true}`, `{"data":1,"more":true}`},
		{"business error key", `{"error":"stored text","saved":true}`, `{"error":"stored text","saved":true}`},
	} {
		got, err := decodeToolEnvelope("t", serverFrame(c.text, false))
		if err != nil {
			t.Errorf("%s: success read as failure: %v", c.name, err)
			continue
		}
		if string(got) != c.want {
			t.Errorf("%s: got %s, want %s", c.name, got, c.want)
		}
	}
}

func TestAnApplicationFailureIsATypedErrorKeepingTheRawAnswer(t *testing.T) {
	text := `{"ok":false,"error":{"code":"NOT_FOUND","message":"gone","retryable":false,"suggestion":"check the koid","hint":"h"}}`
	_, err := decodeToolEnvelope("t", serverFrame(text, true))
	var e *McpError
	if !errors.As(err, &e) {
		t.Fatalf("not an McpError: %v", err)
	}
	if e.Code != CodeNotFound || e.RPCCode != 0 || e.Suggestion != "check the koid" || e.Raw != text {
		t.Fatalf("got %+v raw=%s", e, e.Raw)
	}
}

func TestAMalformedFailureIsStillAFailure(t *testing.T) {
	// isError with text that is not the error envelope: a failure, never an empty success
	for _, text := range []string{`not json`, `{"results":[]}`, ``} {
		out, err := decodeToolEnvelope("t", serverFrame(text, true))
		var e *McpError
		if !errors.As(err, &e) || e.Code != CodeInternal || e.Raw != text {
			t.Errorf("%q: got out=%s err=%v", text, out, err)
		}
	}
	// a success frame whose text is not JSON is a malformed answer, not data
	if out, err := decodeToolEnvelope("t", serverFrame(`not json`, false)); err == nil {
		t.Errorf("malformed success decoded as %s", out)
	}
}

func TestRealServerEmptySuccessAndApplicationFailureDecodeDistinctly(t *testing.T) {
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
	// a built-in type with no objects is known and empty (AIKOQL-004)
	raw, err := c.CallTool(ctx, "aikoql", map[string]any{"query": "MATCH aikoql:contradiction RETURN *"})
	if err != nil {
		t.Fatalf("empty success: %v", err)
	}
	var res struct {
		Results []json.RawMessage `json:"results"`
	}
	if err := json.Unmarshal(raw, &res); err != nil || res.Results == nil || len(res.Results) != 0 {
		t.Fatalf("empty success: %s (%v)", raw, err)
	}
	_, err = c.CallTool(ctx, "aikoql", map[string]any{"query": "MATCH NoSuchTypeAnywhere RETURN *"})
	var e *McpError
	if !errors.As(err, &e) || e.Code != CodeUnknownOntologyConcept || e.RPCCode != 0 {
		t.Fatalf("application failure: %v (%+v)", err, e)
	}
}

// Raw is the failed answer's text itself (a string, as in the other four SDKs), so it prints and
// serializes as text even when the text is not JSON.
func TestRawIsTheFailedTextItself(t *testing.T) {
	for _, text := range []string{` {"ok":false,"error":{"code":"NOT_FOUND","message":"café"}} `, `{"ok":false,`, ``} {
		frame, _ := json.Marshal(map[string]any{"content": []any{map[string]any{"type": "text", "text": text}}, "isError": true})
		_, err := decodeToolEnvelope("t", frame)
		var e *McpError
		if !errors.As(err, &e) {
			t.Fatalf("%q: %v", text, err)
		}
		got, gerr := json.Marshal(map[string]any{"raw": e.Raw})
		want, _ := json.Marshal(map[string]any{"raw": text})
		if gerr != nil || string(got) != string(want) {
			t.Fatalf("%q: Raw serialized as %s (%v), want the text %s", text, got, gerr, want)
		}
	}
}

// Robustness: any tools/call result decodes to data, an *McpError or a malformed error — never a
// panic. A failure is exactly isError true; its Raw is the first text block's text; an isError
// that is neither boolean nor null is malformed.
func TestDecodeToolEnvelopeSeededFuzz(t *testing.T) {
	r := rand.New(rand.NewSource(20261212))
	keys := []string{"content", "isError", "type", "text", "structuredContent", "ok", "error", "code"}
	for i := 0; i < 5000; i++ {
		result := randomJSONWith(r, 3, keys)
		if m, ok := result.(map[string]any); ok && r.Intn(2) == 0 {
			blocks := []any{}
			for j := r.Intn(3); j >= 0; j-- {
				text, _ := json.Marshal(randomJSONWith(r, 2, []string{"ok", "error", "code", "message"}))
				blocks = append(blocks, []any{randomJSONWith(r, 1, keys), map[string]any{"type": "text", "text": string(text)}}[r.Intn(2)])
			}
			m["content"] = blocks
		}
		raw, _ := json.Marshal(result)
		want := ""
		m, _ := result.(map[string]any)
		blocks, _ := m["content"].([]any)
		for _, b := range blocks {
			if bm, ok := b.(map[string]any); ok {
				if s, ok := bm["text"].(string); ok {
					want = s
					break
				}
			}
		}
		_, err := decodeToolEnvelope("t", raw)
		var me *McpError
		isErr, hasFlag := m["isError"]
		switch {
		case isErr == true:
			if !errors.As(err, &me) || me.Code == "" || me.Raw != want {
				t.Fatalf("%s: want a failure with raw %q, got %v", raw, want, err)
			}
		case hasFlag && isErr != nil && isErr != false:
			if err == nil || errors.As(err, &me) {
				t.Fatalf("%s: a non-boolean isError must be malformed, got %v", raw, err)
			}
		case errors.As(err, &me):
			t.Fatalf("%s: a failure without isError true: %v", raw, err)
		}
	}
}
