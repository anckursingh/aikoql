// Command tool-registry generates the versioned tool-registry artifact
// (protocol/tools.json, SDK-01) from a live server's full-profile
// tools/list: a throwaway server, one initialize, one ListTools, a
// canonical JSON with a sha256 digest over the sorted tools list.
//
//	go run ./cmd/tool-registry -bin ../../../target/debug/aikoql -out ../../../protocol/tools.json
//	go run ./cmd/tool-registry -bin ../../../target/debug/aikoql -check -out ../../../protocol/tools.json
package main

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"flag"
	"fmt"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"time"

	aikoql "github.com/anckursingh/aikoql/crates/sdk/go"
)

func main() {
	bin := flag.String("bin", "", "path to the aikoql server binary")
	out := flag.String("out", "", "artifact path")
	check := flag.Bool("check", false, "regenerate to a temp file and compare")
	flag.Parse()
	if *bin == "" || *out == "" {
		fmt.Fprintln(os.Stderr, "usage: tool-registry -bin <aikoql> -out <tools.json> [-check]")
		os.Exit(2)
	}
	artifact, err := generate(*bin)
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
	if *check {
		want, err := os.ReadFile(*out)
		if err != nil {
			fmt.Fprintf(os.Stderr, "%s is missing — generate it first: %v\n", *out, err)
			os.Exit(1)
		}
		if string(want) != string(artifact) {
			fmt.Fprintf(os.Stderr, "%s is stale — regenerate it with: go run ./cmd/tool-registry -bin %s -out %s\n", *out, *bin, *out)
			os.Exit(1)
		}
		fmt.Println("registry artifact is current")
		return
	}
	if err := os.WriteFile(*out, artifact, 0o644); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
	fmt.Printf("wrote %s\n", *out)
}

// generate spawns a throwaway full-profile server and builds the
// canonical artifact bytes.
func generate(bin string) ([]byte, error) {
	dir, err := os.MkdirTemp("", "aikoql-registry-")
	if err != nil {
		return nil, err
	}
	defer os.RemoveAll(dir)
	db := filepath.Join(dir, "db.aikoql")
	port, err := freePort()
	if err != nil {
		return nil, err
	}
	token := "registry-gen"
	cmd := exec.Command(bin, "serve", db, "--listen", fmt.Sprintf("127.0.0.1:%d", port),
		"--tcp-token", token+"::admin")
	cmd.Stdout = nil
	cmd.Stderr = nil
	if err := cmd.Start(); err != nil {
		return nil, fmt.Errorf("spawn server: %w", err)
	}
	defer func() { _ = cmd.Process.Kill() }()
	deadline := time.Now().Add(15 * time.Second)
	for {
		if conn, err := net.DialTimeout("tcp", fmt.Sprintf("127.0.0.1:%d", port), time.Second); err == nil {
			conn.Close()
			break
		}
		if time.Now().After(deadline) {
			return nil, fmt.Errorf("server never listened")
		}
		time.Sleep(100 * time.Millisecond)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	c, err := aikoql.Dial(ctx, fmt.Sprintf("127.0.0.1:%d", port), aikoql.WithToken(token))
	if err != nil {
		return nil, fmt.Errorf("dial: %w", err)
	}
	defer c.Close()
	if err := c.Initialize(ctx); err != nil {
		return nil, fmt.Errorf("initialize: %w", err)
	}
	tools, err := c.ListTools(ctx)
	if err != nil {
		return nil, fmt.Errorf("list tools: %w", err)
	}
	type tool struct {
		Name        string          `json:"name"`
		Description string          `json:"description"`
		InputSchema json.RawMessage `json:"inputSchema"`
	}
	// canonicalJSON marshals compactly with sorted keys and NO HTML
	// escaping — the frozen canonical form every SDK's digest pin uses.
	canonicalJSON := func(v any) ([]byte, error) {
		var b bytes.Buffer
		enc := json.NewEncoder(&b)
		enc.SetEscapeHTML(false)
		if err := enc.Encode(v); err != nil {
			return nil, err
		}
		return bytes.TrimSuffix(b.Bytes(), []byte("\n")), nil
	}
	// canonicalSchema re-marshals a schema canonically, so the digest is
	// reproducible from either the generator or a pin's live ListTools
	// (whose raw bytes may differ in key order/whitespace).
	canonicalSchema := func(raw json.RawMessage) (json.RawMessage, error) {
		var v any
		if err := json.Unmarshal(raw, &v); err != nil {
			return nil, err
		}
		return canonicalJSON(v)
	}
	list := make([]tool, 0, len(tools))
	for _, t := range tools {
		schema := t.InputSchema
		if schema == nil {
			schema = json.RawMessage(`{}`)
		}
		canon, err := canonicalSchema(schema)
		if err != nil {
			return nil, fmt.Errorf("canonicalize %s inputSchema: %w", t.Name, err)
		}
		list = append(list, tool{Name: t.Name, Description: t.Description, InputSchema: canon})
	}
	sort.Slice(list, func(i, j int) bool { return list[i].Name < list[j].Name })
	canonical, err := canonicalJSON(list)
	if err != nil {
		return nil, err
	}
	sum := sha256.Sum256(canonical)
	artifact := struct {
		RegistryVersion int    `json:"registry_version"`
		APIMajor        int    `json:"api_major"`
		MinServer       string `json:"minimum_server_version"`
		ServerVersion   string `json:"server_version"`
		Digest          string `json:"digest"`
		Tools           []tool `json:"tools"`
	}{
		RegistryVersion: 1,
		APIMajor:        1,
		MinServer:       aikoql.MIN_SERVER_VERSION,
		ServerVersion:   aikoql.MIN_SERVER_VERSION, // the workspace version the server reports
		Digest:          "sha256:" + hex.EncodeToString(sum[:]),
		Tools:           list,
	}
	var outBuf bytes.Buffer
	enc := json.NewEncoder(&outBuf)
	enc.SetEscapeHTML(false)
	enc.SetIndent("", " ")
	if err := enc.Encode(artifact); err != nil {
		return nil, err
	}
	out := outBuf.Bytes()
	if err != nil {
		return nil, err
	}
	return append(out, '\n'), nil
}

func freePort() (int, error) {
	l, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		return 0, err
	}
	defer l.Close()
	return l.Addr().(*net.TCPAddr).Port, nil
}
