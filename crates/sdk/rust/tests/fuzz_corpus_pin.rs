//! The §16 pin: the cross-language golden corpus spec exists at
//! sdk-fuzz-corpus/corpus.json and this SDK's column holds for every case.
//! Removing a case id is a detected coverage loss; a column mismatch is a
//! wire-behavior drift (or an undocumented divergence — document it in the
//! spec's note and re-stamp). The evaluation runs the real shared wire
//! functions (the same `fuzz::` surface the §15 targets exercise), so a
//! drift here is a client drift, not a test artifact.

use aikoql_sdk::fuzz::{
    classify_id, decode_notify, decode_response, decode_session_identity, decode_tool_envelope,
    decode_tools_page, missing_tools, parse_version, source_args, Corr, RpcResponse, SourceParams,
    ToolInfo,
};
use serde_json::{json, Value};

const CASE_IDS: [&str; 180] = [
    "corp-b01", "corp-b02", "corp-b03", "corp-b04", "corp-b05", "corp-b06", "corp-b07", "corp-b08",
    "corp-b09", "corp-b10", "corp-c01", "corp-c02", "corp-c03", "corp-c04", "corp-d01", "corp-d02",
    "corp-d03", "corp-d04", "corp-d05", "corp-d06", "corp-d07", "corp-d08", "corp-d09", "corp-d10",
    "corp-e01", "corp-e02", "corp-e03", "corp-e04", "corp-e05", "corp-e06", "corp-f01", "corp-f02",
    "corp-f03", "corp-i01", "corp-i02", "corp-i03", "corp-i04", "corp-i05", "corp-i06", "corp-i07",
    "corp-i08", "corp-k01", "corp-k02", "corp-k03", "corp-k04", "corp-k05", "corp-k06", "corp-k07",
    "corp-k08", "corp-k09", "corp-k10", "corp-k11", "corp-k12", "corp-k13", "corp-k14", "corp-k15",
    "corp-k16", "corp-k17", "corp-k18", "corp-k19", "corp-k20", "corp-k21", "corp-k22", "corp-k23",
    "corp-k24", "corp-k25", "corp-k26", "corp-k27", "corp-k28", "corp-k29", "corp-k30", "corp-k31",
    "corp-k32", "corp-n01", "corp-p01", "corp-p02", "corp-p03", "corp-p04", "corp-p05", "corp-p06",
    "corp-p07", "corp-p08", "corp-p09", "corp-p10", "corp-p11", "corp-p12", "corp-p13", "corp-p14",
    "corp-p15", "corp-p16", "corp-p17", "corp-q01", "corp-q02", "corp-q03", "corp-q04", "corp-q05",
    "corp-q06", "corp-q07", "corp-q08", "corp-q09", "corp-q10", "corp-q11", "corp-q12", "corp-r01",
    "corp-r02", "corp-s01", "corp-s02", "corp-s03", "corp-t01", "corp-t02", "corp-t03", "corp-t04",
    "corp-t05", "corp-t06", "corp-t07", "corp-t08", "corp-t09", "corp-t10", "corp-t11", "corp-t12",
    "corp-t13", "corp-t14", "corp-t15", "corp-t16", "corp-t17", "corp-t18", "corp-t19", "corp-t20",
    "corp-t21", "corp-t22", "corp-t23", "corp-t24", "corp-t25", "corp-t26", "corp-t27", "corp-t28",
    "corp-t29", "corp-t30", "corp-t31", "corp-t32", "corp-t33", "corp-t34", "corp-t35", "corp-t36",
    "corp-v01", "corp-v02", "corp-v03", "corp-v04", "corp-v05", "corp-w01", "corp-w02", "corp-w03",
    "corp-w04", "corp-w05", "corp-w06", "corp-w07", "corp-w08", "corp-w09", "corp-w10", "corp-w11",
    "corp-w12", "corp-g01", "corp-g02", "corp-g03", "corp-g04", "corp-g05", "corp-g06", "corp-g07",
    "corp-g08", "corp-g09", "corp-g10", "corp-g11", "corp-g12", "corp-g13", "corp-g14", "corp-g15",
    "corp-g16", "corp-g17", "corp-g18", "corp-g19",
];
const SURFACES: [&str; 15] = [
    "version",
    "rpc_error",
    "response_id",
    "nonfinite",
    "notify",
    "correlation",
    "tool_envelope",
    "rpc_codes",
    "identity",
    "tools_page",
    "preflight",
    "schema_profile",
    "query_args",
    "stream_rows",
    "source_args",
];

/// The §16 stream the notify verdicts run against (the client loop's
/// stream id).
const STREAM_ID: &str = "s1";

fn corr_name(c: Corr) -> &'static str {
    match c {
        Corr::Skip => "skip",
        Corr::Match => "match",
        Corr::Protocol => "protocol",
    }
}

/// This SDK's classification of one corpus input, as a JSON value.
fn evaluate(surface: &str, input: &Value) -> Value {
    match surface {
        "version" => {
            let v = input.as_str().expect("version input is a string");
            let parts: Vec<Value> = parse_version(v).into_iter().map(Value::from).collect();
            Value::Array(parts)
        }
        "rpc_error" => {
            let frame = input.as_str().expect("rpc_error input is a string");
            match decode_response(frame) {
                Some((_, Some(me), _)) => json!({"code": me.code, "message": me.message}),
                // The frame fails the struct parse — noise skip.
                _ => Value::String("reject".into()),
            }
        }
        "response_id" | "nonfinite" => {
            let frame = input.as_str().expect("frame input is a string");
            match decode_response(frame) {
                Some((rid, _, _)) => Value::String(corr_name(classify_id(1, rid)).into()),
                None => Value::String("skip".into()),
            }
        }
        "notify" => {
            let frame = input.as_str().expect("notify input is a string");
            let resp: Option<RpcResponse> = serde_json::from_str(frame).ok();
            match resp.as_ref().and_then(decode_notify) {
                Some((sid, done)) if sid == STREAM_ID => json!({
                    "verdict": "yield",
                    "pair": {"stream_id": sid, "done": done},
                }),
                _ => json!({"verdict": "skip", "pair": null}),
            }
        }
        "correlation" => {
            let want = input["want"].as_u64().expect("want is a number");
            let got = input["got"].as_u64().expect("got is a number");
            Value::String(corr_name(classify_id(want, got)).into())
        }
        "identity" => {
            // decode_session_identity — what Client::identity returns
            let result: Value =
                serde_json::from_str(input.as_str().expect("result input is a string"))
                    .expect("the result is JSON");
            serde_json::to_value(decode_session_identity(&result)).expect("identity serializes")
        }
        "rpc_codes" => {
            // decode_response — the request loop's error mapping
            match decode_response(input.as_str().expect("frame input is a string")) {
                Some((_, Some(e), _)) => json!({"code": e.code, "rpc_code": e.rpc_code}),
                _ => json!("reject"),
            }
        }
        "tool_envelope" => {
            // decode_tool_envelope — the real tools/call decoder; a JSON error is malformed
            let frame: Value =
                serde_json::from_str(input.as_str().expect("frame input is a string"))
                    .expect("the frame is JSON");
            match decode_tool_envelope("t", frame) {
                Ok(data) => json!({"verdict": "ok", "data": data}),
                Err(aikoql_sdk::Error::Mcp(e)) => {
                    json!({"verdict": "error", "code": e.code, "raw": e.raw.as_deref()})
                }
                Err(_) => json!({"verdict": "malformed"}),
            }
        }
        "tools_page" => {
            // decode_tools_page — one page of Client::list_tools
            let result: Value =
                serde_json::from_str(input.as_str().expect("result input is a string"))
                    .expect("the result is JSON");
            match decode_tools_page(&result) {
                Ok((tools, next)) => json!({
                    "names": tools.iter().map(|t| t.name.clone()).collect::<Vec<_>>(),
                    "next": next,
                    "schemas": tools.iter().map(|t| t.input_schema.clone()).collect::<Vec<_>>(),
                }),
                Err(_) => json!("malformed"),
            }
        }
        "preflight" => {
            // missing_tools — Client::preflight's verdict over a listing
            let names = |k: &str| -> Vec<String> {
                input[k]
                    .as_array()
                    .expect("a names list")
                    .iter()
                    .map(|n| n.as_str().expect("a name").to_string())
                    .collect()
            };
            let listed: Vec<ToolInfo> = names("listed")
                .into_iter()
                .map(|name| ToolInfo {
                    name,
                    description: String::new(),
                    input_schema: Value::Null,
                })
                .collect();
            let required = names("required");
            let required: Vec<&str> = required.iter().map(String::as_str).collect();
            json!(missing_tools(&listed, &required))
        }
        "stream_rows" => match aikoql_sdk::decode_stream_chunk(input) {
            Ok(ch) => {
                let mut out = json!({
                    "stream_id": ch.stream_id,
                    "chunk": ch.chunk,
                    "done": ch.done,
                    "rows": ch.results.len(),
                });
                if let Some(total) = ch.total_chunks {
                    out["total_chunks"] = json!(total);
                }
                out
            }
            Err(aikoql_sdk::Error::Mcp(_)) => json!("error"),
            Err(other) => panic!("stream_rows must fail as an Mcp error, got {other:?}"),
        },
        "query_args" => match serde_json::from_value::<aikoql_sdk::QueryParams>(input.clone())
            .ok()
            .map(|p| aikoql_sdk::query_args(&p))
        {
            Some(Ok(args)) => args,
            _ => json!("error"),
        },
        "schema_profile" => match aikoql_sdk::decode_schema_profile(input) {
            Ok(p) => json!({
                "types": p.types,
                "type_info": p.type_info,
                "total_types": p.total_types,
            }),
            Err(aikoql_sdk::Error::Mcp(_)) => json!("error"),
            Err(other) => panic!("schema_profile must fail as an Mcp error, got {other:?}"),
        },
        "source_args" => {
            // source_args — what the typed source_* methods send
            let op = input["op"].as_str().expect("an op");
            let fields: SourceParams =
                serde_json::from_value(input["fields"].clone()).expect("source fields");
            match source_args(op, &fields) {
                Ok((tool, arguments)) => json!({"tool": tool, "arguments": arguments}),
                Err(e) => json!({"error": e.code}),
            }
        }
        other => panic!("unknown surface {other}"),
    }
}

#[test]
fn corpus_pin() {
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let spec_path = manifest
        .join("../../..")
        .join("sdk-fuzz-corpus")
        .join("corpus.json");
    let raw = std::fs::read_to_string(&spec_path).unwrap_or_else(|e| {
        panic!(
            "the §16 corpus is absent ({}): the D-16 golden-corpus slice is missing — {e}",
            spec_path.display()
        )
    });
    let spec: Value = serde_json::from_str(&raw).expect("the §16 corpus does not parse");
    let cases = spec["cases"]
        .as_array()
        .expect("the §16 corpus has no cases array");

    let ids: Vec<&str> = cases
        .iter()
        .map(|c| c["id"].as_str().unwrap_or(""))
        .collect();
    for id in CASE_IDS {
        assert!(
            ids.contains(&id),
            "case {id} is gone from the §16 corpus — a removed case is a coverage loss"
        );
    }
    let surfaces: Vec<&str> = cases
        .iter()
        .map(|c| c["surface"].as_str().unwrap_or(""))
        .collect();
    for s in SURFACES {
        assert!(
            surfaces.contains(&s),
            "surface {s} has no cases in the §16 corpus"
        );
    }

    for c in cases {
        let id = c["id"].as_str().unwrap_or("");
        let surface = c["surface"].as_str().unwrap_or("");
        let want = c["expected"]
            .get("rust")
            .unwrap_or_else(|| panic!("case {id} has no rust column in the §16 corpus"));
        let got = evaluate(surface, &c["input"]);
        assert_eq!(
            got, *want,
            "case {id} ({surface}): rust column drift — got {got}, want {want}"
        );
    }
}

/// A seeded generator (splitmix64) of arbitrary JSON, biased toward tools/list shapes.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn json(&mut self, depth: u32) -> Value {
        self.json_with(
            depth,
            &[
                "tools",
                "nextCursor",
                "name",
                "description",
                "inputSchema",
                "x",
            ],
        )
    }
    /// `json`, biased toward objects with the given keys.
    fn json_with(&mut self, depth: u32, keys: &[&'static str]) -> Value {
        match self.below(8) {
            0 => Value::Null,
            1 => json!(self.below(2) == 0),
            2 => json!(self.below(20_000) as f64 / 100.0 - 100.0),
            3 => json!(["", "c", "health", "\u{0}", "é"][self.below(5) as usize]),
            4 | 5 if depth > 0 => Value::Array(
                (0..self.below(4))
                    .map(|_| self.json_with(depth - 1, keys))
                    .collect(),
            ),
            _ if depth > 0 => {
                let mut o = serde_json::Map::new();
                for _ in 0..self.below(4) {
                    let k = keys[self.below(keys.len() as u64) as usize];
                    o.insert(k.into(), self.json_with(depth - 1, keys));
                }
                Value::Object(o)
            }
            _ => json!("s"),
        }
    }
}

/// SDK-02 robustness: any page decodes to tools with non-empty names, or to INTERNAL — never a
/// panic and never another error.
#[test]
fn decode_tools_page_seeded_fuzz() {
    let mut r = Rng(20261211);
    for _ in 0..5000 {
        let mut page = r.json(3);
        if page.is_object() && r.below(2) == 0 {
            page["tools"] = Value::Array((0..r.below(5)).map(|_| r.json(2)).collect());
        }
        match decode_tools_page(&page) {
            Ok((tools, next)) => {
                assert!(tools.iter().all(|t| !t.name.is_empty()), "{page}");
                assert!(next.as_deref() != Some(""), "{page}");
            }
            Err(aikoql_sdk::Error::Mcp(e)) => assert_eq!(e.code, "INTERNAL", "{page}"),
            Err(e) => panic!("{page}: want INTERNAL, got {e:?}"),
        }
    }
}

/// Robustness: any error member decodes — the frame is never noise — to a non-empty code; data.code
/// is the code only when it is a non-empty string; a null error is no error.
#[test]
fn rpc_error_seeded_fuzz() {
    let mut r = Rng(20261212);
    for _ in 0..5000 {
        let member = r.json_with(3, &["code", "message", "data", "x"]);
        let frame = json!({"id": 1, "error": member}).to_string();
        let Some((_, err, _)) = decode_response(&frame) else {
            panic!("{frame}: the frame failed to decode (it would be skipped as noise)");
        };
        if member.is_null() {
            assert!(err.is_none(), "{frame}: a null error is no error");
            continue;
        }
        let e = err.unwrap_or_else(|| panic!("{frame}: no error"));
        assert!(!e.code.is_empty(), "{frame}: empty code");
        if let Some(app) = member["data"]["code"].as_str().filter(|c| !c.is_empty()) {
            assert_eq!(e.code, app, "{frame}");
        }
    }
}

/// Robustness: any tools/call result decodes to data, `Error::Mcp` or `Error::Json` — never a
/// panic. A failure is exactly isError true, its raw the first text block's text; an isError that
/// is neither boolean nor null is malformed.
#[test]
fn decode_tool_envelope_seeded_fuzz() {
    const KEYS: [&str; 8] = [
        "content",
        "isError",
        "type",
        "text",
        "structuredContent",
        "ok",
        "error",
        "code",
    ];
    let mut r = Rng(20261212);
    for _ in 0..5000 {
        let mut result = r.json_with(3, &KEYS);
        if result.is_object() && r.below(2) == 0 {
            let blocks = (0..=r.below(3))
                .map(|_| {
                    let text = r
                        .json_with(2, &["ok", "error", "code", "message"])
                        .to_string();
                    if r.below(2) == 0 {
                        r.json_with(1, &KEYS)
                    } else {
                        json!({"type": "text", "text": text})
                    }
                })
                .collect();
            result["content"] = Value::Array(blocks);
        }
        let want = result["content"]
            .as_array()
            .and_then(|c| c.iter().find_map(|b| b.as_object()?.get("text")?.as_str()))
            .unwrap_or_default()
            .to_string();
        let flag = result.get("isError").cloned();
        let out = decode_tool_envelope("t", result.clone());
        match (flag, out) {
            (Some(Value::Bool(true)), Err(aikoql_sdk::Error::Mcp(e))) => {
                assert!(!e.code.is_empty(), "{result}");
                assert_eq!(e.raw.as_deref(), Some(want.as_str()), "{result}");
            }
            (Some(Value::Bool(true)), other) => panic!("{result}: want a failure, got {other:?}"),
            (Some(f), out) if !f.is_null() && !f.is_boolean() => {
                assert!(
                    matches!(out, Err(aikoql_sdk::Error::Json(_))),
                    "{result}: {out:?}"
                )
            }
            (_, Err(aikoql_sdk::Error::Mcp(e))) => {
                panic!("{result}: failure without isError: {e:?}")
            }
            _ => {}
        }
    }
}

/// Robustness: any handshake result decodes to None or an identity with no empty tenant/run_id —
/// never a panic.
#[test]
fn decode_session_identity_seeded_fuzz() {
    let keys = [
        "session",
        "_meta",
        "agent_id",
        "run_id",
        "tenant",
        "roles",
        "identity_source",
    ];
    let mut r = Rng(20261212);
    for _ in 0..5000 {
        let result = r.json_with(4, &keys);
        if let Some(id) = aikoql_sdk::fuzz::decode_session_identity(&result) {
            assert!(
                id.tenant.as_deref() != Some("") && id.run_id.as_deref() != Some(""),
                "{result}"
            );
        }
    }
}

/// AIKOQL-001 seeded fuzz: source_args either refuses INVALID_ARGUMENT without repeating the
/// connection, or sends source_<op> with a reference connection.
#[test]
fn source_args_seeded_fuzz() {
    let mut seed: u64 = 1;
    let mut next = move || {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (seed >> 33) as usize
    };
    let ops = ["register", "update", "remove", "list", "drop", ""];
    let conns = [
        "",
        "env:X",
        "file:/s/x",
        "postgres://u:SECRETCANARY@h/x",
        "password=SECRETCANARY",
        " env:X",
        "ENV:X",
        "env:",
        "SECRETCANARY",
    ];
    let keys = ["sample_limit", "connection", "name", "x"];
    for _ in 0..5000 {
        let op = ops[next() % ops.len()];
        let mut p = SourceParams {
            name: ["", "crm"][next() % 2].into(),
            kind: ["", "sqlite"][next() % 2].into(),
            connection: conns[next() % conns.len()].into(),
            tenant: ["", "acme"][next() % 2].into(),
            ..Default::default()
        };
        if next() % 3 == 0 {
            p.options
                .insert(keys[next() % keys.len()].into(), json!(next() % 9));
        }
        match source_args(op, &p) {
            Err(e) => assert!(
                e.code == "INVALID_ARGUMENT" && !e.message.contains("SECRETCANARY"),
                "{op} {p:?}: {e}"
            ),
            Ok((tool, args)) => {
                assert_eq!(tool, format!("source_{op}"));
                if let Some(c) = args.get("connection").and_then(Value::as_str) {
                    assert!(c.starts_with("env:") || c.starts_with("file:"), "{op}: {c}");
                }
            }
        }
    }
}
