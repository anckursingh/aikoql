package aikoql

// SDK-02: capability discovery — the server's own tool list (MCP tools/list), and a preflight
// that names the tools an application needs and the server lacks, without calling any of them.

import (
	"context"
	"encoding/json"
	"fmt"
)

// maxToolPages bounds one listing: a server that never stops sending new cursors gets an INTERNAL
// error, not unbounded work.
const maxToolPages = 256

// ToolInfo is one tool as the server lists it: its name, description and input JSON Schema.
type ToolInfo struct {
	Name        string          `json:"name"`
	Description string          `json:"description"`
	InputSchema json.RawMessage `json:"inputSchema"`
}

// ListTools returns every tool the server lists for this session, following nextCursor across
// pages. A server without tools/list answers an *McpError with RPCCode RPCMethodNotFound, never
// an empty list. On a server running the core tool profile, a tool outside the listed groups is
// not listed (it can still be called).
func (c *Client) ListTools(ctx context.Context) ([]ToolInfo, error) {
	all := []ToolInfo{}
	seen := map[string]bool{}
	cursor := ""
	for pages := 1; ; pages++ {
		var params any
		if cursor != "" {
			params = map[string]string{"cursor": cursor}
		}
		raw, err := c.request(ctx, "tools/list", params)
		if err != nil {
			return nil, err
		}
		tools, next, err := decodeToolsPage(raw)
		if err != nil {
			return nil, err
		}
		all = append(all, tools...)
		switch {
		case next == "":
			return all, nil
		case seen[next]:
			return nil, &McpError{Code: CodeInternal, Message: fmt.Sprintf("tools/list repeated the cursor %q", next)}
		case pages >= maxToolPages:
			return nil, &McpError{Code: CodeInternal, Message: fmt.Sprintf("tools/list sent more than %d pages", maxToolPages)}
		}
		seen[next] = true
		cursor = next
	}
}

// Preflight returns the names in required that the server does not list, in the order given,
// each once — an empty result means every tool is there. It calls none of them.
func (c *Client) Preflight(ctx context.Context, required ...string) ([]string, error) {
	listed, err := c.ListTools(ctx)
	if err != nil {
		return nil, err
	}
	return missingTools(listed, required), nil
}

// decodeToolsPage reads one tools/list result: its tools (an entry without a name is skipped)
// and the cursor of the next page ("" on the last). (corpus surface tools_page)
func decodeToolsPage(result json.RawMessage) ([]ToolInfo, string, error) {
	malformed := func(why string) error {
		return &McpError{Code: CodeInternal, Message: "tools/list answered " + why}
	}
	var page map[string]json.RawMessage
	if json.Unmarshal(result, &page) != nil || page == nil {
		return nil, "", malformed("with something other than an object")
	}
	var entries []json.RawMessage
	if json.Unmarshal(page["tools"], &entries) != nil || entries == nil {
		return nil, "", malformed("without a tools list")
	}
	next := ""
	if c, ok := page["nextCursor"]; ok && string(c) != "null" {
		// a cursor that is not a string is malformed: ending the listing there would hide tools
		if json.Unmarshal(c, &next) != nil {
			return nil, "", malformed("with a nextCursor that is not a string")
		}
	}
	tools := []ToolInfo{}
	for _, e := range entries {
		var t map[string]json.RawMessage
		var name, description string
		if json.Unmarshal(e, &t) != nil || json.Unmarshal(t["name"], &name) != nil || name == "" {
			continue // a non-object entry, or one without a string name
		}
		if json.Unmarshal(t["description"], &description) != nil {
			description = "" // a missing or non-string description reads as empty
		}
		schema := t["inputSchema"]
		if schema == nil {
			schema = json.RawMessage(`{}`)
		}
		tools = append(tools, ToolInfo{Name: name, Description: description, InputSchema: schema})
	}
	return tools, next, nil
}

// missingTools is Preflight's verdict over a listing. (corpus surface preflight)
func missingTools(listed []ToolInfo, required []string) []string {
	have := map[string]bool{}
	for _, t := range listed {
		have[t.Name] = true
	}
	missing := []string{}
	for _, n := range required {
		if !have[n] {
			missing = append(missing, n)
			have[n] = true // each name once
		}
	}
	return missing
}
