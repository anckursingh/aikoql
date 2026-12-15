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
	"sync"
)

// QueryMode selects the projection: semantic (canonical names) or raw
// (physical names).
type QueryMode string

const (
	QueryModeSemantic QueryMode = "semantic"
	QueryModeRaw      QueryMode = "raw"
)

// QueryParams is one typed query. Zero values are omitted on the wire.
type QueryParams struct {
	Query   string
	Params  map[string]any
	Subject string
	Mode    QueryMode
	Explain bool
}

func badQueryArgs(reason string) error {
	return &McpError{Code: CodeInvalidArgument,
		Message: fmt.Sprintf("aikoql: %s", reason)}
}

// buildQueryArgs renders the wire arguments for one query; an invalid
// value is INVALID_ARGUMENT before any wire call.
func buildQueryArgs(p QueryParams) (map[string]any, error) {
	if p.Query == "" {
		return nil, badQueryArgs("QueryParams.Query is required")
	}
	if p.Mode != "" && p.Mode != QueryModeSemantic && p.Mode != QueryModeRaw {
		return nil, badQueryArgs("QueryParams.Mode must be semantic or raw")
	}
	if p.Subject != "" {
		if _, ok := any(p.Subject).(string); !ok { // always true; documents intent
			return nil, badQueryArgs("QueryParams.Subject must be a string")
		}
	}
	args := map[string]any{"query": p.Query}
	if p.Params != nil {
		args["params"] = p.Params
	}
	if p.Subject != "" {
		args["subject"] = p.Subject
	}
	if p.Mode != "" {
		args["mode"] = string(p.Mode)
	}
	if p.Explain {
		args["explain"] = true
	}
	return args, nil
}

// queryFeatures is the cached tools/list probe (SDK-06): set only after a
// successful listing. Under a separate mutex so the probe never serializes
// with query frames.
type queryFeatures struct {
	mu      sync.Mutex
	checked bool
	schema  map[string]any
}

// ensureQueryFeatures verifies, once per client, that the server's aikoql
// tool declares the requested option fields. A missing tool, a missing
// property, a malformed schema or an old server (-32601) is
// VERSION_MISMATCH and no aikoql call is sent.
func (c *Client) ensureQueryFeatures(ctx context.Context, mode QueryMode, explain bool) error {
	if mode == "" && !explain {
		return nil // plain queries work on every server version
	}
	c.qf.mu.Lock()
	defer c.qf.mu.Unlock()
	if !c.qf.checked {
		schema, err := c.queryToolSchema(ctx)
		if err != nil {
			return err
		}
		c.qf.schema = schema
		c.qf.checked = true
	}
	schema := c.qf.schema
	props, _ := schema["properties"].(map[string]any)
	if mode != "" {
		m, ok := props["mode"].(map[string]any)
		if !ok {
			return &McpError{Code: CodeVersionMismatch,
				Message: "the server's aikoql tool has no mode option — upgrade the server or omit the mode"}
		}
		enum, ok := m["enum"].([]any)
		if !ok {
			return &McpError{Code: CodeVersionMismatch,
				Message: "the server's aikoql tool declares no mode enum — the options cannot be verified"}
		}
		found := false
		for _, v := range enum {
			if v == string(mode) {
				found = true
			}
		}
		if !found {
			return &McpError{Code: CodeVersionMismatch,
				Message: fmt.Sprintf("the server's aikoql tool has no %q in its mode enum", mode)}
		}
	}
	if explain {
		e, ok := props["explain"].(map[string]any)
		if !ok || e["type"] != "boolean" {
			return &McpError{Code: CodeVersionMismatch,
				Message: "the server's aikoql tool declares no boolean explain option — upgrade the server or omit explain"}
		}
	}
	return nil
}

// queryToolSchema asks tools/list for the aikoql tool's inputSchema; any
// failure is VERSION_MISMATCH (an old server answers -32601).
func (c *Client) queryToolSchema(ctx context.Context) (map[string]any, error) {
	tools, err := c.ListTools(ctx)
	if err != nil {
		// a transport failure is not a schema mismatch — it must surface
		// as itself, never as VERSION_MISMATCH
		var me *McpError
		if errors.As(err, &me) && (me.Code == CodeUnavailable || me.Code == CodeTimeout) {
			return nil, err
		}
		return nil, &McpError{Code: CodeVersionMismatch,
			Message: fmt.Sprintf("tools/list failed, so the aikoql options cannot be verified: %s", err.Error())}
	}
	for _, t := range tools {
		if t.Name == "aikoql" {
			if len(t.InputSchema) == 0 {
				return nil, &McpError{Code: CodeVersionMismatch,
					Message: "the server's aikoql tool lists no inputSchema"}
			}
			var schema map[string]any
			if err := json.Unmarshal(t.InputSchema, &schema); err != nil {
				return nil, &McpError{Code: CodeVersionMismatch,
					Message: "the server's aikoql inputSchema does not parse — the options cannot be verified"}
			}
			return schema, nil
		}
	}
	return nil, &McpError{Code: CodeVersionMismatch,
		Message: "the server does not list the aikoql tool — the options cannot be verified"}
}

// Query runs one typed query (SDK-05): canonical semantic rows by default,
// raw rows with Mode == QueryModeRaw, a plan-only answer with Explain.
func (c *Client) Query(ctx context.Context, p QueryParams) (json.RawMessage, error) {
	args, err := buildQueryArgs(p)
	if err != nil {
		return nil, err // client-side validation runs before the probe
	}
	if err := c.ensureQueryFeatures(ctx, p.Mode, p.Explain); err != nil {
		return nil, err
	}
	return c.CallTool(ctx, "aikoql", args)
}
