package aikoql

// SDK-04: the typed DiscoverSchema answer. The server shape is
// {types: string[], type_info?: {type: {count: int}}, total_types?: int};
// absent type_info means empty, absent total_types means len(types), and
// unknown fields stay reachable only through Raw (the exact payload).
// There is no version field server-side.

import (
	"bytes"
	"encoding/json"
	"fmt"
	"strconv"
)

// SchemaTypeInfo is one type_info entry: the stored row count.
type SchemaTypeInfo struct {
	Count uint64 `json:"count"`
}

// SchemaProfile is one decoded discover_schema answer.
type SchemaProfile struct {
	Types      []string                  `json:"types"`
	TypeInfo   map[string]SchemaTypeInfo `json:"type_info"`
	TotalTypes uint64                    `json:"total_types"`
	Raw        json.RawMessage           `json:"-"`
}

func malformedSchema(field string) error {
	return &McpError{Code: CodeInternal,
		Message: fmt.Sprintf("discover_schema answered a malformed payload: %s", field)}
}

// decodeSchemaProfile decodes the server shape strictly: a malformed
// payload is an error, never a partial or empty success.
func decodeSchemaProfile(raw json.RawMessage) (*SchemaProfile, error) {
	var doc map[string]json.RawMessage
	if err := json.Unmarshal(raw, &doc); err != nil {
		return nil, malformedSchema("the payload is not an object")
	}
	typesRaw, ok := doc["types"]
	if !ok || bytes.Equal(bytes.TrimSpace(typesRaw), []byte("null")) {
		return nil, malformedSchema("types is not an array of strings")
	}
	var elements []json.RawMessage
	if err := json.Unmarshal(typesRaw, &elements); err != nil {
		return nil, malformedSchema("types is not an array of strings")
	}
	types := make([]string, 0, len(elements))
	for _, el := range elements {
		if bytes.Equal(bytes.TrimSpace(el), []byte("null")) {
			return nil, malformedSchema("types is not an array of strings")
		}
		var t string
		if err := json.Unmarshal(el, &t); err != nil {
			return nil, malformedSchema("types is not an array of strings")
		}
		types = append(types, t)
	}
	p := &SchemaProfile{Types: types, TypeInfo: map[string]SchemaTypeInfo{}, Raw: raw}
	if tiRaw, ok := doc["type_info"]; ok {
		if bytes.Equal(bytes.TrimSpace(tiRaw), []byte("null")) {
			return nil, malformedSchema("type_info is null")
		}
		var ti map[string]json.RawMessage
		if err := json.Unmarshal(tiRaw, &ti); err != nil {
			return nil, malformedSchema("type_info is not an object")
		}
		for name, entryRaw := range ti {
			var entry struct {
				Count json.RawMessage `json:"count"`
			}
			dec := json.NewDecoder(bytes.NewReader(entryRaw))
			if err := dec.Decode(&entry); err != nil {
				return nil, malformedSchema("a type_info entry is not an object")
			}
			trimmed := bytes.TrimSpace(entry.Count)
			if !isDigits(trimmed) {
				return nil, malformedSchema("a type_info count is not a non-negative integer")
			}
			n, err := strconv.ParseUint(string(trimmed), 10, 64)
			if err != nil {
				return nil, malformedSchema("a type_info count is not a non-negative integer")
			}
			p.TypeInfo[name] = SchemaTypeInfo{Count: uint64(n)}
		}
	}
	if ttRaw, ok := doc["total_types"]; ok {
		trimmed := bytes.TrimSpace(ttRaw)
		if bytes.Equal(trimmed, []byte("null")) || !isDigits(trimmed) {
			return nil, malformedSchema("total_types is not a non-negative integer")
		}
		n, err := strconv.ParseUint(string(trimmed), 10, 64)
		if err != nil {
			return nil, malformedSchema("total_types is not a non-negative integer")
		}
		p.TotalTypes = n
	} else {
		p.TotalTypes = uint64(len(types))
	}
	return p, nil
}

func isDigits(b []byte) bool {
	if len(b) == 0 {
		return false
	}
	for _, c := range b {
		if c < '0' || c > '9' {
			return false
		}
	}
	return true
}
