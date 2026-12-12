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

const CASE_IDS: [&str; 77] = [
    "corp-v01", "corp-v02", "corp-v03", "corp-v04", "corp-v05", "corp-e01", "corp-e02", "corp-e03",
    "corp-e04", "corp-e05", "corp-r01", "corp-r02", "corp-n01", "corp-s01", "corp-s02", "corp-s03",
    "corp-c01", "corp-c02", "corp-c03", "corp-c04", "corp-t01", "corp-t02", "corp-t03", "corp-t04",
    "corp-t05", "corp-t06", "corp-t07", "corp-t08", "corp-t09", "corp-t10", "corp-t11", "corp-t12",
    "corp-e06", "corp-k01", "corp-k02", "corp-k03", "corp-k04", "corp-k05", "corp-i01", "corp-i02",
    "corp-i03", "corp-i04", "corp-p01", "corp-p02", "corp-p03", "corp-p04", "corp-p05", "corp-f01",
    "corp-f02", "corp-f03", "corp-t13", "corp-p06", "corp-p07", "corp-p08", "corp-p09", "corp-p10",
    "corp-p11", "corp-t14", "corp-g01", "corp-g02", "corp-g03", "corp-g04", "corp-g05", "corp-g06",
    "corp-g07", "corp-g08", "corp-g09", "corp-g10", "corp-g11", "corp-g12", "corp-g13", "corp-g14",
    "corp-g15", "corp-g16", "corp-g17", "corp-g18", "corp-g19",
];
const SURFACES: [&str; 12] = [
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
                Err(aikoql_sdk::Error::Mcp(e)) => json!({"verdict": "error", "code": e.code}),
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
        const KEYS: [&str; 6] = [
            "tools",
            "nextCursor",
            "name",
            "description",
            "inputSchema",
            "x",
        ];
        match self.below(8) {
            0 => Value::Null,
            1 => json!(self.below(2) == 0),
            2 => json!(self.below(20_000) as f64 / 100.0 - 100.0),
            3 => json!(["", "c", "health", "\u{0}", "é"][self.below(5) as usize]),
            4 | 5 if depth > 0 => {
                Value::Array((0..self.below(4)).map(|_| self.json(depth - 1)).collect())
            }
            _ if depth > 0 => {
                let mut o = serde_json::Map::new();
                for _ in 0..self.below(4) {
                    let k = KEYS[self.below(6) as usize];
                    o.insert(k.into(), self.json(depth - 1));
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
