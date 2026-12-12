package aikoql

// AIKOQL-001: typed calls for runtime source registration (source_register, source_update,
// source_remove, source_list). The server's secret stays on the server: a connection is a
// reference, env:NAME or file:/path, and a literal is refused here before anything is sent.

import (
	"context"
	"encoding/json"
	"strings"
)

// SourceParams are the fields of a source registration call. Empty strings are left out.
// Options carries the other settings the server takes (sample_limit, max_containers,
// timeout_secs, import_max_rows, profile_max_bytes, exclude, reveal) and may not name a typed
// field.
type SourceParams struct {
	Name            string  `json:"name,omitempty"`
	Kind            string  `json:"kind,omitempty"`
	Connection      string  `json:"connection,omitempty"`
	Tenant          string  `json:"tenant,omitempty"`
	Database        string  `json:"database,omitempty"`
	ExpectedVersion *uint64 `json:"expected_version,omitempty"`
	// ClearDatabase (update only) sends database: null, which clears the stored database.
	ClearDatabase bool           `json:"clear_database,omitempty"`
	Options       map[string]any `json:"options,omitempty"`
}

var sourceTyped = map[string]bool{
	"name": true, "kind": true, "connection": true, "tenant": true, "database": true, "expected_version": true, "clear_database": true,
}

// sourceArgs is the tool and arguments a typed source call sends. (corpus surface source_args)
func sourceArgs(op string, p SourceParams) (string, map[string]any, error) {
	bad := func(why string) (string, map[string]any, error) {
		return "", nil, &McpError{Code: CodeInvalidArgument, Message: "source_" + op + ": " + why}
	}
	switch op {
	case "register", "update", "remove", "list":
	default:
		return bad("unknown operation")
	}
	if op != "list" && p.Name == "" {
		return bad("name is required")
	}
	if op == "register" && (p.Kind == "" || p.Connection == "") {
		return bad("kind and connection are required")
	}
	if p.Connection != "" && !strings.HasPrefix(p.Connection, "env:") && !strings.HasPrefix(p.Connection, "file:") {
		// the value may be a secret: it is not repeated
		return bad("connection must be a reference, env:NAME or file:/path; a literal is not sent")
	}
	if p.ClearDatabase && op != "update" {
		return bad("clear_database is for update only")
	}
	if p.ClearDatabase && p.Database != "" {
		return bad("set database or clear_database, not both")
	}
	if len(p.Options) > 0 && (op == "remove" || op == "list") {
		return bad("takes no options")
	}
	args := map[string]any{}
	for k, v := range p.Options {
		if sourceTyped[k] {
			return bad("options may not set " + k)
		}
		args[k] = v
	}
	put := func(k, v string) {
		if v != "" {
			args[k] = v
		}
	}
	switch op {
	case "register", "update":
		put("name", p.Name)
		put("kind", p.Kind)
		put("connection", p.Connection)
		put("tenant", p.Tenant)
		put("database", p.Database)
		if p.ClearDatabase {
			args["database"] = nil
		}
		if op == "update" && p.ExpectedVersion != nil {
			args["expected_version"] = *p.ExpectedVersion
		}
	case "remove":
		put("name", p.Name)
		put("tenant", p.Tenant)
	case "list":
		put("tenant", p.Tenant)
	}
	return "source_" + op, args, nil
}

func (c *Client) sourceCall(ctx context.Context, op string, p SourceParams) (json.RawMessage, error) {
	tool, args, err := sourceArgs(op, p)
	if err != nil {
		return nil, err
	}
	return c.CallTool(ctx, tool, args)
}

// SourceRegister registers a source at runtime (admin only): Name, Kind and Connection are
// required. The server tests the connection before it stores anything.
func (c *Client) SourceRegister(ctx context.Context, p SourceParams) (json.RawMessage, error) {
	return c.sourceCall(ctx, "register", p)
}

// SourceUpdate changes a registered source; ExpectedVersion makes a stale update a conflict.
func (c *Client) SourceUpdate(ctx context.Context, p SourceParams) (json.RawMessage, error) {
	return c.sourceCall(ctx, "update", p)
}

// SourceRemove removes a registered source; a source an ontology still maps is refused
// FAILED_PRECONDITION.
func (c *Client) SourceRemove(ctx context.Context, name, tenant string) (json.RawMessage, error) {
	return c.sourceCall(ctx, "remove", SourceParams{Name: name, Tenant: tenant})
}

// SourceList lists the sources of the scope, configured and registered, without their secrets.
func (c *Client) SourceList(ctx context.Context, tenant string) (json.RawMessage, error) {
	return c.sourceCall(ctx, "list", SourceParams{Tenant: tenant})
}
