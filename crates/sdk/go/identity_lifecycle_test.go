package aikoql

// SDK-07 lifecycle, on scripted servers: Identity() follows every handshake, a handshake that
// fails clears it, a leader redirect shows the new server's identity, and reads are race-free.

import (
	"context"
	"encoding/json"
	"errors"
	"math/rand"
	"reflect"
	"sync"
	"testing"
	"time"
)

func sessionJSON(agent, run, tenant string) map[string]any {
	s := map[string]any{"agent_id": agent, "run_id": nil, "tenant": tenant, "roles": []string{"viewer"}, "identity_source": "token"}
	if run != "" {
		s["run_id"] = run
	}
	return s
}

func initReply(version string, session map[string]any) json.RawMessage {
	r := map[string]any{"serverInfo": map[string]any{"name": "aikoql-mcp", "version": version}}
	if session != nil {
		r["_meta"] = map[string]any{"session": session}
	}
	raw, _ := json.Marshal(r)
	return raw
}

// sessionInitReply answers session/init with the run_id the client sent.
func sessionInitReply(req rpcFrame, agent, tenant string) json.RawMessage {
	var p struct {
		RunID string `json:"run_id"`
	}
	_ = json.Unmarshal(req.Params, &p)
	raw, _ := json.Marshal(map[string]any{"session": sessionJSON(agent, p.RunID, tenant), "established": true})
	return raw
}

func TestIdentityFollowsEveryHandshakeAndAFailedOneClearsIt(t *testing.T) {
	inits := 0
	addr := fakeServer(t, func(t *testing.T, req rpcFrame) []rpcFrame {
		var res json.RawMessage
		switch req.Method {
		case "initialize":
			inits++
			res = map[int]json.RawMessage{
				1: initReply(MIN_SERVER_VERSION, sessionJSON("tok", "", "A")),
				2: initReply(MIN_SERVER_VERSION, nil),
				3: initReply("0.0.1", sessionJSON("old", "", "A")),
			}[inits]
		case "session/init":
			res = sessionInitReply(req, "tok", "A")
		}
		return []rpcFrame{{JSONRPC: "2.0", ID: req.ID, Result: res}}
	})
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	c, err := Dial(ctx, addr)
	if err != nil {
		t.Fatal(err)
	}
	defer c.Close()
	if c.Identity() != nil {
		t.Fatal("an identity before the handshake")
	}
	check := func(what string, want *SessionIdentity) {
		t.Helper()
		if got := c.Identity(); !reflect.DeepEqual(got, want) {
			t.Fatalf("%s: identity %+v, want %+v", what, got, want)
		}
	}
	tok := func(run string) *SessionIdentity {
		return &SessionIdentity{AgentID: "tok", RunID: run, Tenant: "A", Roles: []string{"viewer"}, Source: "token"}
	}
	if err := c.Initialize(ctx); err != nil {
		t.Fatal(err)
	}
	check("initialize", tok(""))
	for _, run := range []string{"r1", "r2"} { // a repeated session/init replaces the identity
		if err := c.SessionInit(ctx, SessionParams{RunID: run}); err != nil {
			t.Fatal(err)
		}
		check("session/init "+run, tok(run))
	}
	if err := c.Initialize(ctx); err != nil {
		t.Fatal(err)
	}
	check("initialize reporting no session", nil)
	if err := c.SessionInit(ctx, SessionParams{RunID: "r3"}); err != nil {
		t.Fatal(err)
	}
	check("session/init after it", tok("r3"))
	var me *McpError
	if err := c.Initialize(ctx); !errors.As(err, &me) || me.Code != CodeVersionMismatch {
		t.Fatalf("want VERSION_MISMATCH, got %v", err)
	}
	check("a failed initialize", nil)
}

// A reply lands after a newer handshake: an identity is kept only from a request sent no earlier
// than the one the current identity came from, and an initialize sent clears it. The request id
// (assigned in send order) is the clock. The late replies are applied directly: the SDK serializes
// round trips, so the race is the gap between a reply and its remember step, which a scripted
// server cannot time.
func TestALateIdentityReplyNeverReplacesANewerOne(t *testing.T) {
	inits := 0
	addr := fakeServer(t, func(t *testing.T, req rpcFrame) []rpcFrame {
		if req.Method == "session/init" {
			return []rpcFrame{{JSONRPC: "2.0", ID: req.ID, Result: sessionInitReply(req, "tok", "A")}}
		}
		inits++
		version := MIN_SERVER_VERSION
		if inits == 3 {
			version = "0.0.1" // the third handshake fails
		}
		return []rpcFrame{{JSONRPC: "2.0", ID: req.ID, Result: initReply(version, sessionJSON("tok", "", "A"))}}
	})
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	c, err := Dial(ctx, addr)
	if err != nil {
		t.Fatal(err)
	}
	defer c.Close()
	tok := func(run string) *SessionIdentity {
		return &SessionIdentity{AgentID: "tok", RunID: run, Tenant: "A", Roles: []string{"viewer"}, Source: "token"}
	}
	check := func(what string, want *SessionIdentity) {
		t.Helper()
		if got := c.Identity(); !reflect.DeepEqual(got, want) {
			t.Fatalf("%s: identity %+v, want %+v", what, got, want)
		}
	}
	reply := func(run string) json.RawMessage {
		raw, _ := json.Marshal(map[string]any{"session": sessionJSON("tok", run, "A")})
		return raw
	}
	if err := c.Initialize(ctx); err != nil { // request 1
		t.Fatal(err)
	}
	check("initialize", tok(""))
	if err := c.SessionInit(ctx, SessionParams{RunID: "r1"}); err != nil { // request 2
		t.Fatal(err)
	}
	if err := c.Initialize(ctx); err != nil { // request 3
		t.Fatal(err)
	}
	c.rememberIdentity(reply("stale"), 2) // session/init sent before the latest initialize
	check("a session/init reply after a newer initialize", tok(""))
	if err := c.SessionInit(ctx, SessionParams{RunID: "r2"}); err != nil { // request 4
		t.Fatal(err)
	}
	c.rememberIdentity(initReply(MIN_SERVER_VERSION, sessionJSON("late", "", "A")), 3)
	check("an initialize reply after a newer session/init", tok("r2"))
	if err := c.Initialize(ctx); err == nil { // request 5, refused
		t.Fatal("want VERSION_MISMATCH")
	}
	c.rememberIdentity(reply("r2"), 4)
	check("a session/init reply after a failed initialize", nil)
}

// A NOT_LEADER redirect re-runs initialize on the leader: Identity() is then the leader's report,
// and the run_id set with SessionInit on the old server is not replayed (documented).
func TestALeaderRedirectShowsTheLeadersIdentity(t *testing.T) {
	leader := fakeServer(t, func(t *testing.T, req rpcFrame) []rpcFrame {
		if req.Method == "initialize" {
			return []rpcFrame{{JSONRPC: "2.0", ID: req.ID, Result: initReply(MIN_SERVER_VERSION, sessionJSON("tok", "", "A"))}}
		}
		return []rpcFrame{{JSONRPC: "2.0", ID: req.ID, Result: toolResult(map[string]any{"ok": true, "data": map[string]any{"koid": "ko-1"}})}}
	})
	fenced := fakeServer(t, func(t *testing.T, req rpcFrame) []rpcFrame {
		switch req.Method {
		case "initialize":
			return []rpcFrame{{JSONRPC: "2.0", ID: req.ID, Result: initReply(MIN_SERVER_VERSION, sessionJSON("tok", "", "A"))}}
		case "session/init":
			return []rpcFrame{{JSONRPC: "2.0", ID: req.ID, Result: sessionInitReply(req, "tok", "A")}}
		}
		return []rpcFrame{{JSONRPC: "2.0", ID: req.ID, Result: notLeader(leader)}}
	})
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	c, err := Dial(ctx, fenced, WithToken("t"))
	if err != nil {
		t.Fatal(err)
	}
	defer c.Close()
	if err := c.Initialize(ctx); err != nil {
		t.Fatal(err)
	}
	if err := c.SessionInit(ctx, SessionParams{RunID: "r1"}); err != nil || c.Identity().RunID != "r1" {
		t.Fatalf("session/init: %v %+v", err, c.Identity())
	}
	if _, err := c.CallTool(ctx, "remember", map[string]any{"type_name": "note"}); err != nil {
		t.Fatal(err)
	}
	want := &SessionIdentity{AgentID: "tok", Tenant: "A", Roles: []string{"viewer"}, Source: "token"}
	if got := c.Identity(); !reflect.DeepEqual(got, want) {
		t.Fatalf("after the redirect: %+v, want the leader's %+v", got, want)
	}
}

// Identity() may be read from any goroutine while session/init runs; each read is a snapshot whose
// roles the caller may change without touching the cache. Run with -race.
func TestIdentityReadsAreSnapshotsDuringSessionInit(t *testing.T) {
	addr := fakeServer(t, func(t *testing.T, req rpcFrame) []rpcFrame {
		if req.Method == "initialize" {
			return []rpcFrame{{JSONRPC: "2.0", ID: req.ID, Result: initReply(MIN_SERVER_VERSION, sessionJSON("tok", "", "A"))}}
		}
		return []rpcFrame{{JSONRPC: "2.0", ID: req.ID, Result: sessionInitReply(req, "tok", "A")}}
	})
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	c, err := Dial(ctx, addr)
	if err != nil {
		t.Fatal(err)
	}
	defer c.Close()
	if err := c.Initialize(ctx); err != nil {
		t.Fatal(err)
	}
	var wg sync.WaitGroup
	stop := make(chan struct{})
	for g := 0; g < 4; g++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for {
				select {
				case <-stop:
					return
				default:
				}
				if id := c.Identity(); id != nil {
					id.Roles[0] = "admin" // a snapshot: the cache must not change
				}
			}
		}()
	}
	for i := 0; i < 50; i++ {
		if err := c.SessionInit(ctx, SessionParams{RunID: "r"}); err != nil {
			t.Fatal(err)
		}
	}
	close(stop)
	wg.Wait()
	if got := c.Identity().Roles; !reflect.DeepEqual(got, []string{"viewer"}) {
		t.Fatalf("a reader changed the cached roles: %v", got)
	}
}

// Robustness: any handshake result decodes to nil or an identity whose members are all strings
// (roles never holds a non-string) — never a panic.
func TestDecodeSessionIdentitySeededFuzz(t *testing.T) {
	r := rand.New(rand.NewSource(20261212))
	keys := []string{"session", "_meta", "agent_id", "run_id", "tenant", "roles", "identity_source"}
	for i := 0; i < 5000; i++ {
		raw, _ := json.Marshal(randomJSONWith(r, 4, keys))
		if id := decodeSessionIdentity(raw); id != nil && id.Roles == nil {
			t.Fatalf("%s: nil roles", raw)
		}
	}
}
