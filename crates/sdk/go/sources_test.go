package aikoql

import (
	"errors"
	"math/rand"
	"strings"
	"testing"
)

// AIKOQL-001 seeded fuzz: sourceArgs either refuses INVALID_ARGUMENT without repeating the
// connection, or sends source_<op> with a reference connection and no typed key from options.
func TestSourceArgsSeededFuzz(t *testing.T) {
	r := rand.New(rand.NewSource(1))
	ops := []string{"register", "update", "remove", "list", "drop", ""}
	conns := []string{"", "env:X", "file:/s/x", "postgres://u:SECRETCANARY@h/x", "password=SECRETCANARY", " env:X", "ENV:X", "env:", "file:", "SECRETCANARY"}
	pick := func(xs []string) string { return xs[r.Intn(len(xs))] }
	for i := 0; i < 5000; i++ {
		op := pick(ops)
		p := SourceParams{Name: pick([]string{"", "crm"}), Kind: pick([]string{"", "sqlite"}), Connection: pick(conns), Tenant: pick([]string{"", "acme"})}
		if r.Intn(3) == 0 {
			p.Options = map[string]any{pick([]string{"sample_limit", "connection", "name", "x"}): r.Intn(9)}
		}
		tool, args, err := sourceArgs(op, p)
		if err != nil {
			var me *McpError
			if !errors.As(err, &me) || me.Code != CodeInvalidArgument || strings.Contains(err.Error(), "SECRETCANARY") {
				t.Fatalf("op %q %+v: bad refusal %v", op, p, err)
			}
			continue
		}
		if tool != "source_"+op {
			t.Fatalf("op %q: tool %q", op, tool)
		}
		if c, ok := args["connection"].(string); ok && !strings.HasPrefix(c, "env:") && !strings.HasPrefix(c, "file:") {
			t.Fatalf("op %q sent connection %q", op, c)
		}
		for k, v := range p.Options {
			if sourceTyped[k] && args[k] == v {
				t.Fatalf("op %q: options set typed key %q", op, k)
			}
		}
	}
}
