package aikoql

import (
	"bufio"
	"bytes"
	"encoding/json"
	"errors"
	"os"
	"reflect"
	"regexp"
	"strconv"
	"strings"
	"testing"
)

// TestFuzzEstatePin — the §11 names must exist as native fuzz targets
// (the F-04 pattern: the estate's own pin detects a removed target,
// never a silent coverage loss).
func TestFuzzEstatePin(t *testing.T) {
	src, err := os.ReadFile("fuzz_test.go")
	if err != nil {
		t.Fatal(err)
	}
	for _, name := range []string{
		"FuzzParseRPCResponse",
		"FuzzParseMcpError",
		"FuzzDecodeToolEnvelope",
		"FuzzDecodeStreamChunk",
		"FuzzVersionParser",
		"FuzzFrameDecoder",
		"FuzzRequestIDCorrelation",
		"FuzzErrorMapping",
	} {
		re := regexp.MustCompile(`(?m)^func ` + name + `\(f \*testing\.F\)`)
		if !re.Match(src) {
			t.Errorf("§11 fuzz target missing: %s", name)
		}
	}
}

// The eight §11 targets below share the frozen properties: never panic,
// malformed data yields no successful object, successful parses round-trip,
// outputs are deterministic (same input twice → same result).

// FuzzParseRPCResponse — a successful response parse must re-marshal to
// valid JSON and decode identically on a second pass.
func FuzzParseRPCResponse(f *testing.F) {
	f.Add([]byte(`{"jsonrpc":"2.0","id":1,"result":{"koid":"x"}}`))
	f.Add([]byte(`{"jsonrpc":"2.0","id":2,"error":{"code":-32601,"message":"nf"}}`))
	f.Add([]byte(`{"jsonrpc":"2.0","method":"notifications/notify","params":{"stream_id":"s","done":true}}`))
	f.Add([]byte(`{}`))
	f.Fuzz(func(t *testing.T, data []byte) {
		var resp rpcResponse
		if json.Unmarshal(data, &resp) != nil {
			return // malformed: nothing may escape
		}
		out, err := json.Marshal(resp)
		if err != nil {
			t.Fatalf("re-marshal: %v", err)
		}
		if !json.Valid(out) {
			t.Fatalf("re-marshal is invalid JSON: %s", out)
		}
		// The SDK only ever DECODES responses — assert decode determinism
		// (same input twice → same struct), not marshal round-trip: a nil
		// RawMessage marshals as `null` and decodes back as RawMessage("null").
		var again rpcResponse
		if err := json.Unmarshal(data, &again); err != nil {
			t.Fatalf("re-decode: %v", err)
		}
		if !reflect.DeepEqual(resp, again) {
			t.Fatalf("decode is not deterministic for %s: %#v vs %#v",
				data, resp, again)
		}
	})
}

// FuzzParseMcpError — a decoded error frame maps to a non-empty, quote-free
// code and its message verbatim, deterministically.
func FuzzParseMcpError(f *testing.F) {
	f.Add([]byte(`{"code":-32601,"message":"method not found"}`))
	f.Add([]byte(`{"code":"-32601","message":"string-encoded"}`))
	f.Add([]byte(`{"code":"FRAME_TOO_LARGE","message":"over cap"}`))
	f.Add([]byte(`{"message":"no code"}`))
	f.Fuzz(func(t *testing.T, data []byte) {
		var e rpcError
		if json.Unmarshal(data, &e) != nil {
			return
		}
		me := e.mcpError()
		if me.Code == "" {
			t.Fatal("mapped code is empty")
		}
		if me.Message != e.Message {
			t.Fatalf("message altered: %q vs %q", me.Message, e.Message)
		}
		if again := e.mcpError(); !reflect.DeepEqual(me, again) {
			t.Fatalf("mapping is not deterministic: %#v vs %#v", me, again)
		}
	})
}

// FuzzDecodeToolEnvelope — a nil error must carry valid JSON out; the same
// input decodes to the same payload twice.
func FuzzDecodeToolEnvelope(f *testing.F) {
	f.Add([]byte(`{"content":[{"text":"{\"ok\":true,\"data\":{\"koid\":\"x\"}}"}]}`))
	f.Add([]byte(`{"content":[{"text":"{\"ok\":false,\"error\":{\"code\":\"NOT_FOUND\",\"message\":\"gone\"}}"}]}`))
	f.Add([]byte(`{"content":[{"text":"{\"ok\":true}"}]}`))
	f.Add([]byte(`{"content":[]}`))
	f.Add([]byte(`{}`))
	// the server's own shapes (SDK-03): bare data on success, the envelope on isError
	f.Add([]byte(`{"content":[{"type":"text","text":"{\"ok\":false,\"reason\":\"r\"}"}],"isError":false}`))
	f.Add([]byte(`{"content":[{"type":"text","text":"{\"ok\":false,\"error\":{\"code\":\"NOT_FOUND\"}}"}],"isError":true}`))
	f.Add([]byte(`{"content":[{"type":"text","text":"not json"}],"isError":true}`))
	f.Fuzz(func(t *testing.T, data []byte) {
		out, err := decodeToolEnvelope("fuzz", data)
		if err == nil && len(out) > 0 && !json.Valid(out) {
			t.Fatalf("successful decode escaped invalid JSON: %s", out)
		}
		out2, err2 := decodeToolEnvelope("fuzz", data)
		if !bytes.Equal(out, out2) || (err == nil) != (err2 == nil) {
			t.Fatalf("decode is not deterministic: (%s, %v) vs (%s, %v)",
				out, err, out2, err2)
		}
	})
}

// FuzzDecodeStreamChunk (SDK-10) — a successful decode must re-round-trip:
// the strict decoder rejects anything it cannot decode back identically,
// and a decode that succeeds is stable under re-encoding.
func FuzzDecodeStreamChunk(f *testing.F) {
	f.Add([]byte(`{"stream_id":"s1","chunk":0,"total_chunks":1,"results":[]}`))
	f.Add([]byte(`{"stream_id":"s1","chunk":1,"done":true,"results":[{"a":1}]}`))
	f.Add([]byte(`{"stream_id":"s1"}`))
	f.Add([]byte(`{"stream_id":"s1","chunk":0,"results":null}`))
	f.Add([]byte(`null`))
	f.Add([]byte(`[]`))
	f.Add([]byte(`{"stream_id":"","chunk":-1,"results":"x"}`))
	f.Fuzz(func(t *testing.T, data []byte) {
		ch, err := decodeStreamChunk(data)
		if err != nil {
			return
		}
		round, rerr := json.Marshal(map[string]any{
			"stream_id": ch.StreamID, "chunk": ch.Chunk, "done": ch.Done, "results": ch.Results,
		})
		if rerr != nil {
			t.Fatalf("re-marshal: %v", rerr)
		}
		ch2, err2 := decodeStreamChunk(round)
		if err2 != nil || ch2.StreamID != ch.StreamID || ch2.Chunk != ch.Chunk ||
			ch2.Done != ch.Done || len(ch2.Results) != len(ch.Results) {
			t.Fatalf("round-trip drifted: %+v (%v) vs %+v (%v)", ch, err, ch2, err2)
		}
	})
}

// FuzzBuildQueryArgs (SDK-05) — the wire builder never panics on hostile
// params, and a valid params object renders the same args twice.
func FuzzBuildQueryArgs(f *testing.F) {
	f.Add([]byte(`{"query":"MATCH x RETURN *"}`))
	f.Add([]byte(`{"query":"q","mode":"raw","explain":true,"subject":"alice"}`))
	f.Add([]byte(`{"query":"q","mode":"BOGUS"}`))
	f.Add([]byte(`{"query":"q","params":[1]}`))
	f.Add([]byte(`{}`))
	f.Add([]byte(`null`))
	f.Fuzz(func(t *testing.T, data []byte) {
		var p QueryParams
		if json.Unmarshal(data, &p) != nil {
			return
		}
		a1, err1 := buildQueryArgs(p)
		a2, err2 := buildQueryArgs(p)
		if (err1 == nil) != (err2 == nil) {
			t.Fatalf("nondeterministic validation: %v vs %v", err1, err2)
		}
		if err1 == nil {
			b1, _ := json.Marshal(a1)
			b2, _ := json.Marshal(a2)
			if string(b1) != string(b2) {
				t.Fatalf("nondeterministic args: %s vs %s", b1, b2)
			}
		}
	})
}

// FuzzVersionParser — the frozen mirror of Python's int(seg) semantics
// (signed segments ARE numeric there, so no lower bound), plus
// determinism and the irreflexivity of versionLess.
func FuzzVersionParser(f *testing.F) {
	f.Add("0.2.0")
	f.Add("0.1.19")
	f.Add("2024-11-05")
	f.Add("x.y")
	f.Add("1.2.3.4.5")
	f.Add("")
	f.Fuzz(func(t *testing.T, v string) {
		p := parseVersion(v)
		if versionLess(p, p) {
			t.Fatalf("versionLess is not irreflexive for %q", v)
		}
		if again := parseVersion(v); !reflect.DeepEqual(p, again) {
			t.Fatalf("parse is not deterministic for %q", v)
		}
	})
}

// FuzzFrameDecoder — readLine never returns more than maxFrame bytes, and
// FRAME_TOO_LARGE fires only when the data actually runs past the cap.
func FuzzFrameDecoder(f *testing.F) {
	f.Add([]byte(`{"jsonrpc":"2.0","id":1,"result":{}}` + "\n"))
	f.Add([]byte(`{"jsonrpc":"2.0","id":1,"result":{}}`))
	f.Add([]byte("\n"))
	f.Add([]byte{})
	f.Add(bytes.Repeat([]byte("x"), maxFrame+1))
	f.Fuzz(func(t *testing.T, data []byte) {
		c := &Client{r: bufio.NewReader(bytes.NewReader(data))}
		line, err := c.readLine()
		if len(line) > maxFrame {
			t.Fatalf("readLine escaped the cap: %d bytes", len(line))
		}
		var me *McpError
		if errors.As(err, &me) && me.Code == "FRAME_TOO_LARGE" &&
			len(data) <= maxFrame {
			t.Fatalf("FRAME_TOO_LARGE on %d bytes of input", len(data))
		}
		c2 := &Client{r: bufio.NewReader(bytes.NewReader(data))}
		line2, err2 := c2.readLine()
		if line2 != line || errText(err) != errText(err2) {
			t.Fatalf("readLine is not deterministic: (%q, %v) vs (%q, %v)",
				line, err, line2, err2)
		}
	})
}

func errText(err error) string {
	if err == nil {
		return ""
	}
	return err.Error()
}

// FuzzRequestIDCorrelation — the frozen §3.3 rules restated independently:
// smaller ids skip, larger ids are PROTOCOL_ERROR, equal ids match.
func FuzzRequestIDCorrelation(f *testing.F) {
	f.Add(int64(1), int64(1))
	f.Add(int64(1), int64(2))
	f.Add(int64(2), int64(1))
	f.Add(int64(0), int64(0))
	f.Add(int64(-1), int64(5))
	f.Fuzz(func(t *testing.T, want, got int64) {
		switch {
		case got < want:
			if classifyID(want, got) != corrSkip {
				t.Fatalf("smaller id must skip: %d vs %d", want, got)
			}
		case got > want:
			if classifyID(want, got) != corrProtocol {
				t.Fatalf("larger id must be PROTOCOL_ERROR: %d vs %d", want, got)
			}
		default:
			if classifyID(want, got) != corrMatch {
				t.Fatalf("equal ids must match: %d vs %d", want, got)
			}
		}
	})
}

// FuzzErrorMapping — the error.code rule: a raw JSON token that is an integer literal within
// ±(2^53-1) is the protocol number and the code is its decimal form; every other token (a string, a
// fraction, an exponent, true, null, a huge number) is no number and the code is INTERNAL.
func FuzzErrorMapping(f *testing.F) {
	for _, s := range []string{"-32601", `"-32601"`, "-32602.0", "1e3", "true", "null", `""`, "100000000000000000000", "9007199254740991", "9007199254740993", "-9007199254740993"} {
		f.Add(s)
	}
	f.Fuzz(func(t *testing.T, raw string) {
		if !json.Valid([]byte(raw)) {
			return // garbage cannot arrive on the wire
		}
		var e rpcError
		if err := json.Unmarshal([]byte(`{"code":`+raw+`,"message":"m"}`), &e); err != nil {
			t.Fatalf("decode %q: %v", raw, err)
		}
		me := e.mcpError()
		n, err := strconv.ParseInt(strings.TrimSpace(raw), 10, 64)
		if err == nil && (n > 1<<53-1 || n < -(1<<53-1)) {
			err = strconv.ErrRange // past ±(2^53-1): no number
		}
		switch {
		case err == nil && (me.RPCCode != int(n) || me.Code != strconv.FormatInt(n, 10)):
			t.Fatalf("integer %q -> %q/%d", raw, me.Code, me.RPCCode)
		case err != nil && (me.RPCCode != 0 || me.Code != CodeInternal):
			t.Fatalf("not an integer %q -> %q/%d, want INTERNAL/0", raw, me.Code, me.RPCCode)
		}
	})
}
