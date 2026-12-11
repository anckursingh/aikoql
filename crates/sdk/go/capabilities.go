package aikoql

// SDK-02: capability discovery — the server's own tool list (MCP tools/list), and a preflight
// that names the tools an application needs and the server lacks, without calling any of them.

import (
	"context"
	"encoding/json"
)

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
	return nil, nil
}

// Preflight returns the names in required that the server does not list, in the order given,
// each once — an empty result means every tool is there. It calls none of them.
func (c *Client) Preflight(ctx context.Context, required ...string) ([]string, error) {
	return nil, nil
}

// decodeToolsPage reads one tools/list result: its tools (an entry without a name is skipped)
// and the cursor of the next page ("" on the last). (corpus surface tools_page)
func decodeToolsPage(result json.RawMessage) ([]ToolInfo, string, error) {
	return nil, "", nil
}

// missingTools is Preflight's verdict over a listing. (corpus surface preflight)
func missingTools(listed []ToolInfo, required []string) []string {
	return nil
}
