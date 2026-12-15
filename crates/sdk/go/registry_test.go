package aikoql

// SDK-01: the versioned tool-registry artifact (protocol/tools.json)
// generated from the live server's full-profile tools/list. This pin
// loads the artifact and, against the real server, asserts the listed
// tools match byte-for-byte (names, descriptions, input schemas) and the
// digest holds — a stale artifact is a RED pin.

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"os"
	"reflect"
	"sort"
	"testing"
	"time"
)

type registryArtifact struct {
	RegistryVersion int    `json:"registry_version"`
	APIMajor        int    `json:"api_major"`
	MinServer       string `json:"minimum_server_version"`
	ServerVersion   string `json:"server_version"`
	Digest          string `json:"digest"`
	Tools           []struct {
		Name        string          `json:"name"`
		Description string          `json:"description"`
		InputSchema json.RawMessage `json:"inputSchema"`
	} `json:"tools"`
}

// registryTool mirrors the generator's canonical entry shape: the field
// order and the compact sorted-key schema both sides hash.
type registryTool struct {
	Name        string          `json:"name"`
	Description string          `json:"description"`
	InputSchema json.RawMessage `json:"inputSchema"`
}

func canonicalTools(tools []ToolInfo) []registryTool {
	out := make([]registryTool, 0, len(tools))
	for _, t := range tools {
		schema := t.InputSchema
		if schema == nil {
			schema = json.RawMessage(`{}`)
		}
		// the same canonicalization as the generator: compact, sorted
		// keys, no HTML escaping
		var v any
		if err := json.Unmarshal(schema, &v); err == nil {
			var b bytes.Buffer
			enc := json.NewEncoder(&b)
			enc.SetEscapeHTML(false)
			if err := enc.Encode(v); err == nil {
				schema = bytes.TrimSuffix(b.Bytes(), []byte("\n"))
			}
		}
		out = append(out, registryTool{Name: t.Name, Description: t.Description, InputSchema: schema})
	}
	sort.Slice(out, func(i, j int) bool { return out[i].Name < out[j].Name })
	return out
}

func TestToolRegistryArtifact(t *testing.T) {
	bin := os.Getenv("AIKOQL_MCP_BIN")
	if bin == "" {
		t.Skip("AIKOQL_MCP_BIN not set — real-server integration test skipped")
	}
	raw, err := os.ReadFile("../../../protocol/tools.json")
	if err != nil {
		t.Fatalf("protocol/tools.json is missing — regenerate it: go run ./cmd/tool-registry -bin %s -out ../../../protocol/tools.json", bin)
	}
	var art registryArtifact
	if err := json.Unmarshal(raw, &art); err != nil {
		t.Fatalf("protocol/tools.json does not parse: %v", err)
	}
	if art.RegistryVersion != 1 || art.APIMajor != 1 {
		t.Fatalf("the registry artifact's version fields must be 1/1: %+v", art)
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
	if err != nil {
		t.Fatalf("ListTools: %v", err)
	}
	got := canonicalTools(tools)
	want := make([]registryTool, 0, len(art.Tools))
	for _, t := range art.Tools {
		schema := t.InputSchema
		if schema == nil {
			schema = json.RawMessage(`{}`)
		}
		var v any
		if err := json.Unmarshal(schema, &v); err == nil {
			schema, _ = json.Marshal(v)
		}
		want = append(want, registryTool{Name: t.Name, Description: t.Description, InputSchema: schema})
	}
	if len(got) != len(want) {
		t.Fatalf("the registry artifact lists %d tools, the server %d — regenerate the artifact", len(want), len(got))
	}
	for i := range got {
		if got[i].Name != want[i].Name {
			t.Fatalf("tool %d: artifact drift — server %q, artifact %q", i, got[i].Name, want[i].Name)
		}
		if got[i].Description != want[i].Description {
			t.Fatalf("tool %s: description drift — server %q, artifact %q", got[i].Name, got[i].Description, want[i].Description)
		}
		var gotV, wantV any
		if err := json.Unmarshal(got[i].InputSchema, &gotV); err != nil {
			t.Fatalf("tool %s server schema unparses: %v", got[i].Name, err)
		}
		if err := json.Unmarshal(want[i].InputSchema, &wantV); err != nil {
			t.Fatalf("tool %s artifact schema unparses: %v", want[i].Name, err)
		}
		if !reflect.DeepEqual(gotV, wantV) {
			t.Fatalf("tool %s: inputSchema drift — server %s, artifact %s", got[i].Name, got[i].InputSchema, want[i].InputSchema)
		}
	}
	// the digest: sha256 over the canonical tools list (the same bytes
	// the generator hashed — compact, sorted keys, no HTML escaping)
	var canonBuf bytes.Buffer
	cenc := json.NewEncoder(&canonBuf)
	cenc.SetEscapeHTML(false)
	if err := cenc.Encode(got); err != nil {
		t.Fatalf("canonical: %v", err)
	}
	canon := bytes.TrimSuffix(canonBuf.Bytes(), []byte("\n"))
	if err != nil {
		t.Fatalf("canonical: %v", err)
	}
	sum := sha256.Sum256(canon)
	if art.Digest != "sha256:"+hex.EncodeToString(sum[:]) {
		t.Fatalf("the registry digest is stale: %s (computed sha256:%s)", art.Digest, hex.EncodeToString(sum[:]))
	}
}
