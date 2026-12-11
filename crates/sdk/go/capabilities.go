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
const maxToolPages = 0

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
	var all []ToolInfo
	seen := map[string]bool{}
	cursor := ""
	for {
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
		if next == "" {
			if all == nil {
				all = []ToolInfo{}
			}
			return all, nil
		}
		if seen[next] {
			return nil, &McpError{Code: CodeInternal, Message: fmt.Sprintf("tools/list repeated the cursor %q", next)}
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
	var page struct {
		Tools      *[]ToolInfo `json:"tools"`
		NextCursor string      `json:"nextCursor"`
	}
	if err := json.Unmarshal(result, &page); err != nil {
		return nil, "", err
	}
	if page.Tools == nil {
		return nil, "", &McpError{Code: CodeInternal, Message: "tools/list answered without a tools list"}
	}
	tools := []ToolInfo{}
	for _, t := range *page.Tools {
		if t.Name != "" {
			tools = append(tools, t)
		}
	}
	return tools, page.NextCursor, nil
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
