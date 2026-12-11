package aikoql

// SDK-07: the identity a session runs as is the server's to say. On TCP it is the token's, a
// client cannot override it, and two tenants never see each other's data.

import (
	"context"
	"errors"
	"os"
	"testing"
	"time"
)

func TestRealServerTCPIdentityIsTheTokensAndTenantsDoNotLeak(t *testing.T) {
	bin := os.Getenv("AIKOQL_MCP_BIN")
	if bin == "" {
		t.Skip("AIKOQL_MCP_BIN not set — real-server integration test skipped")
	}
	addr, stop := startRealServer(t, bin,
		"--tcp-token", "userA:tenantA:editor", "--tcp-token", "userB:tenantB:editor")
	defer stop()
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()
	open := func(token string) *Client {
		c, err := Dial(ctx, addr, WithToken(token))
		if err != nil {
			t.Fatalf("Dial %s: %v", token, err)
		}
		if err := c.Initialize(ctx); err != nil {
			t.Fatalf("Initialize %s: %v", token, err)
		}
		return c
	}
	a, b := open("userA"), open("userB")
	defer a.Close()
	defer b.Close()
	for c, want := range map[*Client]string{a: "tenantA", b: "tenantB"} {
		id := c.Identity()
		if id == nil || id.Tenant != want || id.Source != "token" || len(id.Roles) != 1 || id.Roles[0] != "editor" {
			t.Fatalf("Identity: got %+v, want tenant %s from the token", id, want)
		}
	}
	ko, err := a.Remember(ctx, RememberParams{TypeName: "sdk07_secret", Properties: map[string]any{"v": "tenant A only"}})
	if err != nil {
		t.Fatalf("A remember: %v", err)
	}
	// B cannot read A's object, by its koid or by its type
	var me *McpError
	if _, err := b.Get(ctx, ko.KOID, ""); !errors.As(err, &me) || me.Code != CodeNotFound {
		t.Fatalf("B get of A's koid: want NOT_FOUND, got %v", err)
	}
	raw, err := b.CallTool(ctx, "aikoql", map[string]any{"query": "MATCH sdk07_secret RETURN *"})
	if err == nil && string(raw) != `{"results":[]}` {
		t.Fatalf("B MATCH of A's type leaked: %s", raw)
	}
	// B cannot become tenant A for the session, and the refusal is a typed error
	err = b.SessionInit(ctx, SessionParams{Tenant: "tenantA"})
	if !errors.As(err, &me) || me.Code != CodeInvalidArgument || me.RPCCode != RPCInvalidParams {
		t.Fatalf("B session/init tenant override: want INVALID_ARGUMENT/-32602, got %v", err)
	}
	// nor for one call: the tenant B names is replaced by its own, so A's object stays unseen
	if _, err := b.CallTool(ctx, "get", map[string]any{"koid": ko.KOID, "tenant": "tenantA"}); !errors.As(err, &me) || me.Code != CodeNotFound {
		t.Fatalf("B get naming tenant A: want NOT_FOUND, got %v", err)
	}
	if id := b.Identity(); id == nil || id.Tenant != "tenantB" {
		t.Fatalf("B identity after the refused override: %+v", id)
	}
}
