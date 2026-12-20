package aikoql

// The §16 pin: the cross-language golden corpus spec exists at
// sdk-fuzz-corpus/corpus.json and this SDK's column holds for every case.
// Removing a case id is a detected coverage loss; a column mismatch is a
// wire-behavior drift (or an undocumented divergence — document it in the
// spec's note and re-stamp). The evaluation runs the real wire functions
// (normalizeCode/classifyID/parseVersion/decodeStreamNotify via the
// rpcResponse path) — the request-loop verdicts are restated inline,
// pointing at their aikoql.go lines.

import (
	"encoding/json"
	"errors"
	"os"
	"reflect"
	"testing"
)

// The frozen §16 case ids (the corpus spec; one case removed = RED).
var corpusCaseIDs = []string{
	"corp-b01", "corp-b02", "corp-b03", "corp-b04", "corp-b05", "corp-b06",
	"corp-b07", "corp-b08", "corp-b09", "corp-b10", "corp-c01", "corp-c02",
	"corp-c03", "corp-c04", "corp-d01", "corp-d02", "corp-d03", "corp-d04",
	"corp-d05", "corp-d06", "corp-d07", "corp-d08", "corp-d09", "corp-d10",
	"corp-e01", "corp-e02", "corp-e03", "corp-e04", "corp-e05", "corp-e06",
	"corp-f01", "corp-f02", "corp-f03", "corp-i01", "corp-i02", "corp-i03",
	"corp-i04", "corp-i05", "corp-i06", "corp-i07", "corp-i08", "corp-k01",
	"corp-k02", "corp-k03", "corp-k04", "corp-k05", "corp-k06", "corp-k07",
	"corp-k08", "corp-k09", "corp-k10", "corp-k11", "corp-k12", "corp-k13",
	"corp-k14", "corp-k15", "corp-k16", "corp-k17", "corp-k18", "corp-k19",
	"corp-k20", "corp-k21", "corp-k22", "corp-k23", "corp-k24", "corp-k25",
	"corp-k26", "corp-k27", "corp-k28", "corp-k29", "corp-k30", "corp-k31",
	"corp-k32", "corp-n01", "corp-p01", "corp-p02", "corp-p03", "corp-p04",
	"corp-p05", "corp-p06", "corp-p07", "corp-p08", "corp-p09", "corp-p10",
	"corp-p11", "corp-p12", "corp-p13", "corp-p14", "corp-p15", "corp-p16",
	"corp-p17", "corp-q01", "corp-q02", "corp-q03", "corp-q04", "corp-q05",
	"corp-q06", "corp-q07", "corp-q08", "corp-q09", "corp-q10", "corp-q11",
	"corp-q12", "corp-r01", "corp-r02", "corp-s01", "corp-s02", "corp-s03",
	"corp-t01", "corp-t02", "corp-t03", "corp-t04", "corp-t05", "corp-t06",
	"corp-t07", "corp-t08", "corp-t09", "corp-t10", "corp-t11", "corp-t12",
	"corp-t13", "corp-t14", "corp-t15", "corp-t16", "corp-t17", "corp-t18",
	"corp-t19", "corp-t20", "corp-t21", "corp-t22", "corp-t23", "corp-t24",
	"corp-t25", "corp-t26", "corp-t27", "corp-t28", "corp-t29", "corp-t30",
	"corp-t31", "corp-t32", "corp-t33", "corp-t34", "corp-t35", "corp-t36",
	"corp-v01", "corp-v02", "corp-v03", "corp-v04", "corp-v05", "corp-w01",
	"corp-w02", "corp-w03", "corp-w04", "corp-w05", "corp-w06", "corp-w07",
	"corp-w08", "corp-w09", "corp-w10", "corp-w11", "corp-w12",
	"corp-g01", "corp-g02", "corp-g03", "corp-g04", "corp-g05", "corp-g06",
	"corp-g07", "corp-g08", "corp-g09", "corp-g10", "corp-g11", "corp-g12",
	"corp-g13", "corp-g14", "corp-g15", "corp-g16", "corp-g17", "corp-g18",
	"corp-g19",
}

// The frozen §16 surfaces.
var corpusSurfaces = map[string]bool{
	"version": true, "rpc_error": true, "response_id": true,
	"nonfinite": true, "notify": true, "correlation": true,
	"tool_envelope": true, "rpc_codes": true, "identity": true,
	"tools_page": true, "preflight": true, "schema_profile": true,
	"query_args": true, "stream_rows": true,
	"source_args": true,
}

// The §16 stream the notify verdicts run against (the Go loop's
// streamID, aikoql.go:484).
const corpusStreamID = "s1"

type corpusSpec struct {
	Cases []struct {
		ID       string                     `json:"id"`
		Surface  string                     `json:"surface"`
		Input    json.RawMessage            `json:"input"`
		Expected map[string]json.RawMessage `json:"expected"`
	} `json:"cases"`
}

func readCorpus(t *testing.T) corpusSpec {
	t.Helper()
	raw, err := os.ReadFile("../../../sdk-fuzz-corpus/corpus.json")
	if err != nil {
		t.Fatalf("the §16 corpus is absent (../../../sdk-fuzz-corpus/corpus.json): %v — the D-16 golden-corpus slice is missing", err)
	}
	var spec corpusSpec
	if err := json.Unmarshal(raw, &spec); err != nil {
		t.Fatalf("the §16 corpus does not parse: %v", err)
	}
	return spec
}

// corrName renders a classifyID verdict as its frozen §16 name.
func corrName(c int) string {
	switch c {
	case corrSkip:
		return "skip"
	case corrMatch:
		return "match"
	case corrProtocol:
		return "protocol"
	}
	return "unknown"
}

// corpusEvaluate renders this SDK's classification of one corpus input as
// JSON, on the real wire functions.
func corpusEvaluate(surface string, input json.RawMessage) (string, error) {
	switch surface {
	case "version":
		var v string
		if err := json.Unmarshal(input, &v); err != nil {
			return "", err
		}
		out, err := json.Marshal(parseVersion(v))
		return string(out), err
	case "rpc_error":
		var frame string
		if err := json.Unmarshal(input, &frame); err != nil {
			return "", err
		}
		var resp rpcResponse
		if err := json.Unmarshal([]byte(frame), &resp); err != nil {
			return `"reject"`, nil // the frame fails the struct parse — noise skip
		}
		if resp.Error == nil {
			return `"reject"`, nil
		}
		me := resp.Error.mcpError()
		out, err := json.Marshal(map[string]string{"code": me.Code, "message": me.Message})
		return string(out), err
	case "response_id", "nonfinite":
		var frame string
		if err := json.Unmarshal(input, &frame); err != nil {
			return "", err
		}
		var resp rpcResponse
		if err := json.Unmarshal([]byte(frame), &resp); err != nil {
			return `"skip"`, nil // noise frame (aikoql.go:386-388)
		}
		out, err := json.Marshal(corrName(classifyID(1, resp.ID)))
		return string(out), err
	case "notify":
		var frame string
		if err := json.Unmarshal(input, &frame); err != nil {
			return "", err
		}
		var resp rpcResponse
		if err := json.Unmarshal([]byte(frame), &resp); err != nil {
			return `{"verdict":"skip","pair":null}`, nil
		}
		// The stream loop's verdict, restated (aikoql.go:484-495).
		if resp.Method != "notifications/notify" {
			return `{"verdict":"skip","pair":null}`, nil
		}
		sid, done, err := decodeStreamNotify(resp.Params)
		if err != nil || sid != corpusStreamID {
			return `{"verdict":"skip","pair":null}`, nil
		}
		out, err := json.Marshal(map[string]any{
			"verdict": "yield",
			"pair":    map[string]any{"stream_id": sid, "done": done},
		})
		return string(out), err
	case "tools_page":
		var result string
		if err := json.Unmarshal(input, &result); err != nil {
			return "", err
		}
		tools, next, err := decodeToolsPage(json.RawMessage(result))
		if err != nil {
			return `"malformed"`, nil
		}
		names := []string{}
		schemas := []json.RawMessage{}
		for _, t := range tools {
			names = append(names, t.Name)
			schemas = append(schemas, t.InputSchema)
		}
		var nextV any
		if next != "" {
			nextV = next
		}
		out, err := json.Marshal(map[string]any{"names": names, "next": nextV, "schemas": schemas})
		return string(out), err
	case "source_args":
		var in struct {
			Op     string       `json:"op"`
			Fields SourceParams `json:"fields"`
		}
		if err := json.Unmarshal(input, &in); err != nil {
			return "", err
		}
		tool, args, err := sourceArgs(in.Op, in.Fields)
		if err != nil {
			var me *McpError
			if !errors.As(err, &me) {
				return "", err
			}
			out, err := json.Marshal(map[string]string{"error": me.Code})
			return string(out), err
		}
		out, err := json.Marshal(map[string]any{"tool": tool, "arguments": args})
		return string(out), err
	case "preflight":
		var in struct {
			Listed   []string `json:"listed"`
			Required []string `json:"required"`
		}
		if err := json.Unmarshal(input, &in); err != nil {
			return "", err
		}
		var listed []ToolInfo
		for _, n := range in.Listed {
			listed = append(listed, ToolInfo{Name: n})
		}
		missing := missingTools(listed, in.Required)
		if missing == nil {
			missing = []string{}
		}
		out, err := json.Marshal(missing)
		return string(out), err
	case "identity":
		var result string
		if err := json.Unmarshal(input, &result); err != nil {
			return "", err
		}
		id := decodeSessionIdentity(json.RawMessage(result))
		if id == nil {
			return "null", nil
		}
		orNull := func(s string) any {
			if s == "" {
				return nil
			}
			return s
		}
		roles := id.Roles
		if roles == nil {
			roles = []string{}
		}
		out, err := json.Marshal(map[string]any{
			"agent_id": id.AgentID, "run_id": orNull(id.RunID), "tenant": orNull(id.Tenant),
			"roles": roles, "identity_source": id.Source,
		})
		return string(out), err
	case "rpc_codes":
		var frame string
		if err := json.Unmarshal(input, &frame); err != nil {
			return "", err
		}
		var resp rpcResponse
		if err := json.Unmarshal([]byte(frame), &resp); err != nil || resp.Error == nil {
			return `"reject"`, nil
		}
		me := resp.Error.mcpError()
		out, err := json.Marshal(map[string]any{"code": me.Code, "rpc_code": me.RPCCode})
		return string(out), err
	case "stream_rows":
		ch, err := decodeStreamChunk(input)
		if err != nil {
			return `"error"`, nil
		}
		out := map[string]any{"stream_id": ch.StreamID, "chunk": ch.Chunk, "done": ch.Done, "rows": len(ch.Results)}
		if ch.TotalChunks != nil {
			out["total_chunks"] = *ch.TotalChunks
		}
		b, err := json.Marshal(out)
		return string(b), err
	case "query_args":
		var p QueryParams
		if err := json.Unmarshal(input, &p); err != nil {
			return `"error"`, nil
		}
		args, err := buildQueryArgs(p)
		if err != nil {
			return `"error"`, nil
		}
		out, err := json.Marshal(args)
		return string(out), err
	case "schema_profile":
		p, err := decodeSchemaProfile(input)
		if err != nil {
			return `"error"`, nil
		}
		out, err := json.Marshal(map[string]any{
			"types": p.Types, "type_info": p.TypeInfo, "total_types": p.TotalTypes,
		})
		return string(out), err
	case "tool_envelope":
		var frame string
		if err := json.Unmarshal(input, &frame); err != nil {
			return "", err
		}
		data, err := decodeToolEnvelope("t", json.RawMessage(frame))
		var me *McpError
		switch {
		case errors.As(err, &me):
			out, err := json.Marshal(map[string]string{"verdict": "error", "code": me.Code, "raw": string(me.Raw)})
			return string(out), err
		case err != nil:
			return `{"verdict":"malformed"}`, nil
		}
		// the data exactly as decodeToolEnvelope returned it: re-parsing it here would turn what
		// production accepted into "malformed" and hide it
		return `{"verdict":"ok","data":` + string(data) + `}`, nil
	case "correlation":
		var pair struct {
			Want int64 `json:"want"`
			Got  int64 `json:"got"`
		}
		if err := json.Unmarshal(input, &pair); err != nil {
			return "", err
		}
		out, err := json.Marshal(corrName(classifyID(pair.Want, pair.Got)))
		return string(out), err
	}
	return "", nil
}

func TestCorpusPin(t *testing.T) {
	spec := readCorpus(t)
	byID := map[string]json.RawMessage{}
	surfaces := map[string]bool{}
	for _, c := range spec.Cases {
		byID[c.ID] = c.Expected["go"]
		surfaces[c.Surface] = true
	}
	for _, id := range corpusCaseIDs {
		if _, ok := byID[id]; !ok {
			t.Errorf("case %s is gone from the §16 corpus — a removed case is a coverage loss", id)
		}
	}
	for surface := range corpusSurfaces {
		if !surfaces[surface] {
			t.Errorf("surface %s has no cases in the §16 corpus", surface)
		}
	}
	for _, c := range spec.Cases {
		want, ok := c.Expected["go"]
		if !ok {
			t.Errorf("case %s has no go column in the §16 corpus", c.ID)
			continue
		}
		got, err := corpusEvaluate(c.Surface, c.Input)
		if err != nil {
			t.Errorf("case %s: evaluate: %v", c.ID, err)
			continue
		}
		var wantV, gotV any
		if err := json.Unmarshal(want, &wantV); err != nil {
			t.Errorf("case %s: bad go column: %v", c.ID, err)
			continue
		}
		if err := json.Unmarshal([]byte(got), &gotV); err != nil {
			t.Errorf("case %s: bad evaluation: %v", c.ID, err)
			continue
		}
		if !reflect.DeepEqual(gotV, wantV) {
			t.Errorf("case %s (%s): go column drift — got %s, want %s", c.ID, c.Surface, got, want)
		}
	}
}
