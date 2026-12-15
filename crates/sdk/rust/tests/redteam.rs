//! PR 14 red-team attacks (SDK-01/04/05/06/09/10/11).
//! These assert the shared contracts in docs/DATABASE-API.md,
//! docs/version-compatibility.md and docs/error-codes.md. A failing test
//! records a defect with the observed behavior in its message; nothing is
//! fixed here.

use aikoql_sdk::{
    codes, decode_schema_profile, decode_stream_chunk, Client, Error, QueryMode, QueryParams,
    StreamRow,
};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

enum Act {
    Send(Vec<u8>),
    Sleep(Duration),
    Close,
}

fn json_line(v: &Value) -> Act {
    Act::Send(format!("{v}\n").into_bytes())
}

fn init_act(req: &Value) -> Act {
    json_line(&json!({
        "jsonrpc": "2.0", "id": req["id"],
        "result": {"serverInfo": {"version": aikoql_sdk::MIN_SERVER_VERSION}}
    }))
}

fn tool_success(req: &Value, data: Value) -> Act {
    let text = data.to_string();
    json_line(&json!({
        "jsonrpc": "2.0", "id": req["id"],
        "result": {"content": [{"type": "text", "text": text}], "isError": false}
    }))
}

fn valid_input_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "query": {"type": "string"},
            "mode": {"type": "string", "enum": ["semantic", "raw"]},
            "explain": {"type": "boolean"}
        }
    })
}

fn valid_schema() -> Value {
    json!({
        "name": "aikoql", "description": "query",
        "inputSchema": valid_input_schema()
    })
}

fn tools_list_act(req: &Value, schema: Option<&Value>) -> Act {
    let tools: Vec<Value> = schema.iter().cloned().cloned().collect();
    json_line(&json!({
        "jsonrpc": "2.0", "id": req["id"],
        "result": {"tools": tools}
    }))
}

/// One-connection scripted server: responses are raw actions; the
/// connection is held open until the client closes unless Act::Close.
async fn wire<F>(mut respond: F) -> String
where
    F: FnMut(&Value) -> Vec<Act> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (r, mut w) = tokio::io::split(stream);
        let mut lines = BufReader::new(r).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let req: Value = match serde_json::from_str(&line) {
                Ok(v) => v,
                Err(_) => continue,
            };
            let mut close = false;
            for act in respond(&req) {
                match act {
                    Act::Send(bytes) => {
                        if w.write_all(&bytes).await.is_err() {
                            return;
                        }
                        let _ = w.flush().await;
                    }
                    Act::Sleep(d) => tokio::time::sleep(d).await,
                    Act::Close => {
                        close = true;
                        break;
                    }
                }
            }
            if close {
                break;
            }
        }
    });
    addr
}

async fn dial_init(addr: &str) -> Client {
    let c = Client::dial(addr).await.unwrap().with_token("s3cret");
    c.initialize().await.unwrap();
    c
}

struct QueryOutcome {
    exc: Option<Error>,
    methods: Vec<String>,
}

async fn run_query_case(schema: Option<Value>, tools_error: bool, p: QueryParams) -> QueryOutcome {
    let methods = Arc::new(Mutex::new(Vec::<String>::new()));
    let m = methods.clone();
    let addr = wire(move |req| {
        let method = req["method"].as_str().unwrap_or("").to_string();
        m.lock().unwrap().push(method.clone());
        match method.as_str() {
            "initialize" => vec![init_act(req)],
            "tools/list" => {
                if tools_error {
                    return vec![json_line(&json!({
                        "jsonrpc": "2.0", "id": req["id"],
                        "error": {"code": -32601, "message": "method not found"}
                    }))];
                }
                vec![tools_list_act(req, schema.as_ref())]
            }
            _ => vec![tool_success(req, json!({"results": []}))],
        }
    })
    .await;
    let c = dial_init(&addr).await;
    let exc = c.query(p).await.err();
    let methods = methods
        .lock()
        .unwrap()
        .iter()
        .filter(|m| m.as_str() != "initialize")
        .cloned()
        .collect();
    QueryOutcome { exc, methods }
}

struct RowsOutcome {
    rows: Vec<StreamRow>,
    err: Option<Error>,
    timed_out: bool,
    methods: Vec<String>,
    stream_requests: Vec<Value>,
}

async fn run_rows<F>(p: QueryParams, stream_respond: F, timeout: Duration) -> RowsOutcome
where
    F: Fn(&Value) -> Vec<Act> + Send + Sync + 'static,
{
    let methods = Arc::new(Mutex::new(Vec::<String>::new()));
    let stream_requests = Arc::new(Mutex::new(Vec::<Value>::new()));
    let m = methods.clone();
    let sr = stream_requests.clone();
    let resp = Arc::new(stream_respond);
    let addr = wire(move |req| {
        let method = req["method"].as_str().unwrap_or("").to_string();
        m.lock().unwrap().push(method.clone());
        match method.as_str() {
            "initialize" => vec![init_act(req)],
            "tools/list" => vec![tools_list_act(req, Some(&valid_schema()))],
            "aikoql/stream" => {
                sr.lock().unwrap().push(req["params"].clone());
                resp(req)
            }
            _ => vec![tool_success(req, json!({"results": []}))],
        }
    })
    .await;
    let c = dial_init(&addr).await;
    let mut stream = match c.query_rows(p).await {
        Ok(s) => s,
        Err(e) => {
            let methods = methods
                .lock()
                .unwrap()
                .iter()
                .filter(|m| m.as_str() != "initialize")
                .cloned()
                .collect();
            let stream_requests = stream_requests.lock().unwrap().clone();
            return RowsOutcome {
                rows: vec![],
                err: Some(e),
                timed_out: false,
                methods,
                stream_requests,
            };
        }
    };
    let mut rows = Vec::new();
    let mut err = None;
    let mut timed_out = false;
    let drained = tokio::time::timeout(timeout, async {
        use tokio_stream::StreamExt;
        while let Some(item) = stream.next().await {
            match item {
                Ok(row) => rows.push(row),
                Err(e) => {
                    err = Some(e);
                    break;
                }
            }
        }
    })
    .await;
    if drained.is_err() {
        timed_out = true;
    }
    let methods = methods
        .lock()
        .unwrap()
        .iter()
        .filter(|m| m.as_str() != "initialize")
        .cloned()
        .collect();
    let stream_requests = stream_requests.lock().unwrap().clone();
    RowsOutcome {
        rows,
        err,
        timed_out,
        methods,
        stream_requests,
    }
}

fn contains_sub(hay: &[String], needle: &str) -> bool {
    hay.iter().any(|m| m == needle)
}

fn stream_head(req: &Value, chunk: i64, total: i64, results: Value) -> Act {
    json_line(&json!({
        "jsonrpc": "2.0", "id": req["id"],
        "result": {"stream_id": "s", "chunk": chunk, "total_chunks": total, "results": results}
    }))
}

fn stream_head_raw(req: &Value, result: Value) -> Act {
    json_line(&json!({"jsonrpc": "2.0", "id": req["id"], "result": result}))
}

fn notify_act(chunk: i64, results: Value, done: Option<Value>) -> Act {
    let mut params = json!({"stream_id": "s", "chunk": chunk, "results": results});
    if let Some(d) = done {
        params["done"] = d;
    }
    json_line(&json!({
        "jsonrpc": "2.0", "method": "notifications/notify", "params": params
    }))
}

fn raw_line(s: &str) -> Act {
    Act::Send(s.as_bytes().to_vec())
}

// ---- Surface 2: typed query -------------------------------------------

#[tokio::test]
async fn redteam_query_validation_before_probe() {
    let cases = [
        (
            "empty query with mode",
            QueryParams {
                query: "".into(),
                mode: Some(QueryMode::Raw),
                ..Default::default()
            },
        ),
        (
            "empty query with explain",
            QueryParams {
                query: "".into(),
                explain: true,
                ..Default::default()
            },
        ),
        (
            "non-object params with mode",
            QueryParams {
                query: "q".into(),
                params: Some(json!([1, 2])),
                mode: Some(QueryMode::Raw),
                ..Default::default()
            },
        ),
    ];
    let mut failures = Vec::new();
    for (name, p) in cases {
        let o = run_query_case(Some(valid_schema()), false, p).await;
        match o.exc {
            Some(Error::Mcp(ref e)) if e.code == "INVALID_ARGUMENT" => {
                if !o.methods.is_empty() {
                    failures.push(format!(
                        "{name}: invalid args made wire calls {:?}",
                        o.methods
                    ));
                }
            }
            other => failures.push(format!(
                "{name}: want INVALID_ARGUMENT, got {other:?}; wire={:?}",
                o.methods
            )),
        }
    }
    let old_schema = json!({
        "name": "aikoql", "description": "query",
        "inputSchema": {"type": "object", "properties": {"query": {"type": "string"}}}
    });
    let old = run_query_case(
        Some(old_schema),
        false,
        QueryParams {
            query: "".into(),
            mode: Some(QueryMode::Raw),
            ..Default::default()
        },
    )
    .await;
    match old.exc {
        Some(Error::Mcp(ref e)) if e.code == "INVALID_ARGUMENT" => {
            if !old.methods.is_empty() {
                failures.push(format!("old server: wire calls {:?}", old.methods));
            }
        }
        other => failures.push(format!(
            "old server empty query+mode: want INVALID_ARGUMENT before probe, got {other:?}; wire={:?}",
            old.methods
        )),
    }
    // plain invalid query does not probe and is INVALID_ARGUMENT
    let plain = run_query_case(
        Some(valid_schema()),
        false,
        QueryParams {
            query: "".into(),
            ..Default::default()
        },
    )
    .await;
    assert!(
        matches!(plain.exc, Some(Error::Mcp(ref e)) if e.code == "INVALID_ARGUMENT")
            && plain.methods.is_empty(),
        "plain empty query: {:?} wire={:?}",
        plain.exc,
        plain.methods
    );
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test]
async fn redteam_query_option_schema_checked_strictly() {
    let schema_of = |props: Value| {
        json!({
            "name": "aikoql", "description": "query",
            "inputSchema": {"type": "object", "properties": props}
        })
    };
    let cases: Vec<(&str, Value, QueryParams)> = vec![
        (
            "mode property without enum",
            schema_of(json!({"query": {"type": "string"}, "mode": {"type": "string"}})),
            QueryParams {
                query: "q".into(),
                mode: Some(QueryMode::Raw),
                ..Default::default()
            },
        ),
        (
            "mode enum excludes raw",
            schema_of(
                json!({"query": {"type": "string"}, "mode": {"type": "string", "enum": ["semantic"]}}),
            ),
            QueryParams {
                query: "q".into(),
                mode: Some(QueryMode::Raw),
                ..Default::default()
            },
        ),
        (
            "explain property not boolean schema",
            schema_of(json!({"query": {"type": "string"}, "explain": {"type": "string"}})),
            QueryParams {
                query: "q".into(),
                explain: true,
                ..Default::default()
            },
        ),
        (
            "explain property null",
            schema_of(json!({"query": {"type": "string"}, "explain": null})),
            QueryParams {
                query: "q".into(),
                explain: true,
                ..Default::default()
            },
        ),
        (
            "malformed properties non-object",
            json!({"name": "aikoql", "description": "query",
                   "inputSchema": {"type": "object", "properties": "nope"}}),
            QueryParams {
                query: "q".into(),
                mode: Some(QueryMode::Raw),
                ..Default::default()
            },
        ),
    ];
    let mut failures = Vec::new();
    for (name, schema, p) in cases {
        let o = run_query_case(Some(schema), false, p).await;
        match o.exc {
            Some(Error::Mcp(ref e)) if e.code == "VERSION_MISMATCH" => {
                if contains_sub(&o.methods, "tools/call") {
                    failures.push(format!(
                        "{name}: aikoql called despite refusal {:?}",
                        o.methods
                    ));
                }
            }
            other => failures.push(format!(
                "{name}: want VERSION_MISMATCH, got {other:?}; wire={:?}",
                o.methods
            )),
        }
    }
    let absent = run_query_case(
        None,
        false,
        QueryParams {
            query: "q".into(),
            mode: Some(QueryMode::Raw),
            ..Default::default()
        },
    )
    .await;
    if !matches!(absent.exc, Some(Error::Mcp(ref e)) if e.code == "VERSION_MISMATCH")
        || contains_sub(&absent.methods, "tools/call")
    {
        failures.push(format!(
            "aikoql tool absent: {:?}; wire={:?}",
            absent.exc, absent.methods
        ));
    }
    let no_list = run_query_case(
        Some(valid_schema()),
        true,
        QueryParams {
            query: "q".into(),
            mode: Some(QueryMode::Raw),
            ..Default::default()
        },
    )
    .await;
    if !matches!(no_list.exc, Some(Error::Mcp(ref e)) if e.code == "VERSION_MISMATCH")
        || contains_sub(&no_list.methods, "tools/call")
    {
        failures.push(format!(
            "tools/list -32601: {:?}; wire={:?}",
            no_list.exc, no_list.methods
        ));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test]
async fn redteam_query_plain_no_probe_and_probe_cached() {
    let methods = Arc::new(Mutex::new(Vec::<String>::new()));
    let m = methods.clone();
    let addr = wire(move |req| {
        let method = req["method"].as_str().unwrap_or("").to_string();
        m.lock().unwrap().push(method.clone());
        match method.as_str() {
            "initialize" => vec![init_act(req)],
            "tools/list" => vec![tools_list_act(req, Some(&valid_schema()))],
            _ => vec![tool_success(req, json!({"results": []}))],
        }
    })
    .await;
    let c = dial_init(&addr).await;
    c.query(QueryParams {
        query: "q".into(),
        ..Default::default()
    })
    .await
    .unwrap();
    assert_eq!(
        methods
            .lock()
            .unwrap()
            .iter()
            .filter(|m| m.as_str() == "tools/list")
            .count(),
        0,
        "plain query probed: {:?}",
        methods
    );
    c.query(QueryParams {
        query: "q".into(),
        mode: Some(QueryMode::Raw),
        ..Default::default()
    })
    .await
    .unwrap();
    c.query(QueryParams {
        query: "q".into(),
        explain: true,
        ..Default::default()
    })
    .await
    .unwrap();
    let m = methods.lock().unwrap();
    assert_eq!(
        m.iter().filter(|x| x.as_str() == "tools/list").count(),
        1,
        "{m:?}"
    );
    assert_eq!(
        m.iter().filter(|x| x.as_str() == "tools/call").count(),
        3,
        "{m:?}"
    );
}

#[tokio::test]
async fn redteam_query_identity_fields_unrepresentable() {
    let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
    let cap = captured.clone();
    let addr = wire(move |req| {
        let method = req["method"].as_str().unwrap_or("");
        if method == "initialize" {
            return vec![init_act(req)];
        }
        cap.lock().unwrap().push(req["params"]["arguments"].clone());
        vec![tool_success(req, json!({"results": []}))]
    })
    .await;
    let c = dial_init(&addr).await;
    let p: QueryParams = serde_json::from_value(json!({
        "query": "q", "params": {"who": "ada"}, "subject": "alice",
        "tenant": "evil", "roles": ["admin"], "agent_id": "spoof"
    }))
    .unwrap();
    c.query(p).await.unwrap();
    let args = captured.lock().unwrap()[0].as_object().unwrap().clone();
    for forbidden in ["tenant", "roles", "agent_id"] {
        assert!(
            !args.contains_key(forbidden),
            "forbidden {forbidden} sent: {args:?}"
        );
    }
    let mut keys: Vec<String> = args.keys().cloned().collect();
    keys.sort();
    assert_eq!(keys, vec!["params", "query", "subject"]);
}

// ---- Surface 3: query_rows / streams ----------------------------------

#[tokio::test]
async fn redteam_query_rows_validation() {
    let cases = vec![
        (
            "empty query",
            QueryParams {
                query: "".into(),
                ..Default::default()
            },
        ),
        (
            "empty query with mode",
            QueryParams {
                query: "".into(),
                mode: Some(QueryMode::Raw),
                ..Default::default()
            },
        ),
        (
            "non-object params plain",
            QueryParams {
                query: "q".into(),
                params: Some(json!("not-an-object")),
                ..Default::default()
            },
        ),
        (
            "non-object params with mode",
            QueryParams {
                query: "q".into(),
                params: Some(json!([1, 2])),
                mode: Some(QueryMode::Raw),
                ..Default::default()
            },
        ),
        (
            "explain refused",
            QueryParams {
                query: "q".into(),
                explain: true,
                ..Default::default()
            },
        ),
    ];
    let mut failures = Vec::new();
    for (name, p) in cases {
        let o = run_rows(
            p,
            |req| vec![stream_head(req, 0, 0, json!([]))],
            Duration::from_secs(1),
        )
        .await;
        let invalid = matches!(o.err, Some(Error::Mcp(ref e)) if e.code == "INVALID_ARGUMENT")
            && !o.timed_out;
        if !invalid {
            failures.push(format!(
                "{name}: want INVALID_ARGUMENT, got err={:?} rows={} timed_out={} wire={:?}",
                o.err,
                o.rows.len(),
                o.timed_out,
                o.methods
            ));
        } else if !o.methods.is_empty() {
            failures.push(format!(
                "{name}: invalid args made wire calls {:?}",
                o.methods
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test]
async fn redteam_query_rows_forwards_mode_and_params() {
    let o = run_rows(
        QueryParams {
            query: "q".into(),
            params: Some(json!({"who": "ada"})),
            subject: Some("alice".into()),
            mode: Some(QueryMode::Raw),
            ..Default::default()
        },
        |req| vec![stream_head(req, 0, 0, json!([]))],
        Duration::from_secs(1),
    )
    .await;
    assert!(
        o.err.is_none() && !o.timed_out,
        "err={:?} timed_out={}",
        o.err,
        o.timed_out
    );
    assert_eq!(
        o.methods
            .iter()
            .filter(|m| m.as_str() == "tools/list")
            .count(),
        1,
        "{:?}",
        o.methods
    );
    let params = o.stream_requests.first().expect("no aikoql/stream request");
    assert_eq!(params["mode"], "raw", "mode dropped: {params}");
    assert_eq!(
        params["params"],
        json!({"who": "ada"}),
        "params dropped: {params}"
    );
    assert_eq!(params["subject"], "alice", "{params}");
}

#[test]
fn redteam_decode_stream_chunk_strict() {
    let good = json!({"stream_id":"s","chunk":0,"total_chunks":2,
                      "results":[{"a":1}],"future":1});
    let ch = decode_stream_chunk(&good).expect("valid frame");
    assert_eq!(ch.stream_id, "s");
    assert_eq!(ch.chunk, 0);
    assert_eq!(ch.results.len(), 1);
    let bad = vec![
        json!(null),
        json!([]),
        json!("x"),
        json!(123),
        json!({"chunk":0,"total_chunks":1,"results":[]}),
        json!({"stream_id":"","chunk":0,"total_chunks":1,"results":[]}),
        json!({"stream_id":5,"chunk":0,"total_chunks":1,"results":[]}),
        json!({"stream_id":"s","chunk":"0","total_chunks":1,"results":[]}),
        json!({"stream_id":"s","chunk":-1,"total_chunks":1,"results":[]}),
        json!({"stream_id":"s","chunk":1.5,"total_chunks":1,"results":[]}),
        json!({"stream_id":"s","chunk":null,"total_chunks":1,"results":[]}),
        json!({"stream_id":"s","chunk":0,"total_chunks":1,"results":null}),
        json!({"stream_id":"s","chunk":0,"total_chunks":1,"results":"x"}),
        json!({"stream_id":"s","chunk":0,"total_chunks":1,"results":{}}),
        json!({"stream_id":"s","chunk":0,"done":"yes","results":[]}),
        json!({"stream_id":"s","chunk":0,"done":1,"results":[]}),
        json!({"stream_id":"s","chunk":0,"done":null,"results":[]}),
        json!({"stream_id":"s","chunk":0,"total_chunks":-1,"results":[]}),
        json!({"stream_id":"s","chunk":0,"total_chunks":"2","results":[]}),
        json!({"stream_id":"s","chunk":0,"total_chunks":1.5,"results":[]}),
        json!({"stream_id":"s","chunk":0,"total_chunks":null,"results":[]}),
    ];
    for payload in bad {
        match decode_stream_chunk(&payload) {
            Err(Error::Mcp(e)) if e.code == "PROTOCOL_ERROR" => {}
            other => {
                panic!("malformed stream frame must be PROTOCOL_ERROR: {payload} -> {other:?}")
            }
        }
    }
}

#[test]
fn redteam_decode_schema_profile_strict() {
    let raw = json!({"types":["t"],"type_info":{"t":{"count":2,"future":1}},
                     "total_types":1,"future":true});
    let p = decode_schema_profile(&raw).expect("valid schema");
    assert_eq!(p.types, vec!["t"]);
    assert_eq!(p.type_info["t"].count, 2);
    assert_eq!(p.total_types, 1);
    assert_eq!(p.raw, raw);
    let bad = vec![
        json!(null),
        json!([]),
        json!("x"),
        json!(123),
        json!({}),
        json!({"types": null}),
        json!({"types": "t"}),
        json!({"types": [1]}),
        json!({"types": [null]}),
        json!({"types": ["t"], "type_info": null}),
        json!({"types": ["t"], "type_info": []}),
        json!({"types": ["t"], "type_info": {"t": null}}),
        json!({"types": ["t"], "type_info": {"t": {"count": "5"}}}),
        json!({"types": ["t"], "type_info": {"t": {"count": 1.5}}}),
        json!({"types": ["t"], "type_info": {"t": {"count": 1.0}}}),
        json!({"types": ["t"], "type_info": {"t": {"count": -1}}}),
        json!({"types": ["t"], "type_info": {"t": {"count": null}}}),
        json!({"types": ["t"], "type_info": {"t": {"count": true}}}),
        json!({"types": ["t"], "type_info": {"t": {}}}),
        json!({"types": ["t"], "total_types": "5"}),
        json!({"types": ["t"], "total_types": null}),
        json!({"types": ["t"], "total_types": 1.5}),
        json!({"types": ["t"], "total_types": -1}),
        json!({"types": ["t"], "total_types": true}),
    ];
    for payload in bad {
        match decode_schema_profile(&payload) {
            Err(Error::Mcp(e)) if e.code == "INTERNAL" => {}
            other => panic!("malformed schema payload must be rejected: {payload} -> {other:?}"),
        }
    }
}

#[tokio::test]
async fn redteam_stream_split_and_coalesced_frames() {
    let o = run_rows(
        QueryParams {
            query: "q".into(),
            ..Default::default()
        },
        |req| {
            let head = format!(
                "{}\n",
                json!({"jsonrpc":"2.0","id":req["id"],
                       "result":{"stream_id":"s","chunk":0,"total_chunks":2,
                                 "results":[{"a":1}]}})
            );
            let note = format!(
                "{}\n",
                json!({"jsonrpc":"2.0","method":"notifications/notify",
                       "params":{"stream_id":"s","chunk":1,"done":true,
                                 "results":[{"b":2}]}})
            );
            let hb = head.into_bytes();
            let nb = note.into_bytes();
            let cut = hb.len() / 2;
            vec![
                Act::Send(hb[..cut].to_vec()),
                Act::Send([hb[cut..].to_vec(), nb[..4].to_vec()].concat()),
                Act::Sleep(Duration::from_millis(20)),
                Act::Send(nb[4..].to_vec()),
            ]
        },
        Duration::from_secs(2),
    )
    .await;
    assert!(
        o.err.is_none() && !o.timed_out,
        "err={:?} timed_out={}",
        o.err,
        o.timed_out
    );
    assert_eq!(o.rows.len(), 2);
    assert_eq!((o.rows[0].chunk, o.rows[0].index), (0, 0));
    assert_eq!((o.rows[1].chunk, o.rows[1].index), (1, 0));
    assert_eq!(o.rows[1].row, json!({"b": 2}));
}

#[tokio::test]
async fn redteam_stream_empty_and_ordering() {
    let empty = run_rows(
        QueryParams {
            query: "q".into(),
            ..Default::default()
        },
        |req| vec![stream_head(req, 0, 0, json!([]))],
        Duration::from_secs(1),
    )
    .await;
    assert!(empty.err.is_none() && !empty.timed_out && empty.rows.is_empty());

    let nonzero = run_rows(
        QueryParams {
            query: "q".into(),
            ..Default::default()
        },
        |req| vec![stream_head(req, 5, 0, json!([{"a": 1}]))],
        Duration::from_secs(1),
    )
    .await;
    let ok_error = matches!(nonzero.err, Some(Error::Mcp(ref e)) if e.code == "PROTOCOL_ERROR");
    assert!(
        ok_error,
        "head starting at chunk 5 must be PROTOCOL_ERROR, got rows={:?} err={:?}",
        nonzero.rows, nonzero.err
    );

    let oo = run_rows(
        QueryParams {
            query: "q".into(),
            ..Default::default()
        },
        |req| {
            vec![
                stream_head(req, 0, 2, json!([])),
                notify_act(2, json!([]), Some(json!(true))),
            ]
        },
        Duration::from_secs(1),
    )
    .await;
    let oo_error = matches!(oo.err, Some(Error::Mcp(ref e)) if e.code == "PROTOCOL_ERROR");
    assert!(
        oo_error,
        "chunk 0 then 2 must be PROTOCOL_ERROR, got rows={:?} err={:?}",
        oo.rows, oo.err
    );
}

#[tokio::test]
async fn redteam_stream_malformed_notify_and_nonjson() {
    let mut failures = Vec::new();
    // done non-bool: skipped, then the server closes -> transport EOF, not PROTOCOL_ERROR
    let done_case = run_rows(
        QueryParams {
            query: "q".into(),
            ..Default::default()
        },
        |req| {
            vec![
                stream_head(req, 0, 2, json!([])),
                notify_act(1, json!([{"a": 1}]), Some(json!("yes"))),
                Act::Close,
            ]
        },
        Duration::from_secs(1),
    )
    .await;
    let done_ok = matches!(done_case.err, Some(Error::Mcp(ref e)) if e.code == "PROTOCOL_ERROR");
    if !done_ok {
        failures.push(format!(
            "done non-bool: want PROTOCOL_ERROR, got err={:?} rows={:?}",
            done_case.err, done_case.rows
        ));
    }
    // params null followed by a valid done notify
    let params_case = run_rows(
        QueryParams {
            query: "q".into(),
            ..Default::default()
        },
        |req| {
            vec![
                stream_head(req, 0, 2, json!([])),
                raw_line(
                    "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/notify\",\"params\":null}\n",
                ),
                notify_act(1, json!([{"a": 1}]), Some(json!(true))),
            ]
        },
        Duration::from_secs(1),
    )
    .await;
    let params_ok =
        matches!(params_case.err, Some(Error::Mcp(ref e)) if e.code == "PROTOCOL_ERROR");
    if !params_ok {
        failures.push(format!(
            "params null: want PROTOCOL_ERROR, got err={:?} rows={:?}",
            params_case.err, params_case.rows
        ));
    }
    // non-JSON while streaming
    let nonjson_case = run_rows(
        QueryParams {
            query: "q".into(),
            ..Default::default()
        },
        |req| {
            vec![
                stream_head(req, 0, 2, json!([])),
                raw_line("GARBAGE\n"),
                notify_act(1, json!([{"a": 1}]), Some(json!(true))),
            ]
        },
        Duration::from_secs(1),
    )
    .await;
    let nonjson_ok =
        matches!(nonjson_case.err, Some(Error::Mcp(ref e)) if e.code == "PROTOCOL_ERROR");
    if !nonjson_ok {
        failures.push(format!(
            "non-JSON while streaming: want PROTOCOL_ERROR, got err={:?} rows={:?}",
            nonjson_case.err, nonjson_case.rows
        ));
    }
    // results null must be rejected PROTOCOL_ERROR
    let results_case = run_rows(
        QueryParams {
            query: "q".into(),
            ..Default::default()
        },
        |req| {
            vec![
                stream_head(req, 0, 2, json!([])),
                notify_act(1, Value::Null, Some(json!(true))),
            ]
        },
        Duration::from_secs(1),
    )
    .await;
    let results_ok =
        matches!(results_case.err, Some(Error::Mcp(ref e)) if e.code == "PROTOCOL_ERROR");
    if !results_ok {
        failures.push(format!(
            "results null: want PROTOCOL_ERROR, got err={:?} rows={:?}",
            results_case.err, results_case.rows
        ));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test]
async fn redteam_stream_count_ends_without_done() {
    let o = run_rows(
        QueryParams {
            query: "q".into(),
            ..Default::default()
        },
        |req| {
            vec![
                stream_head(req, 0, 2, json!([])),
                notify_act(1, json!([{"a": 1}]), None),
                Act::Close,
            ]
        },
        Duration::from_secs(1),
    )
    .await;
    assert!(
        o.err.is_none() && !o.timed_out,
        "total_chunks=2 count must end the stream without done: err={:?} timed_out={}",
        o.err,
        o.timed_out
    );
    assert_eq!(o.rows.len(), 1);
    assert_eq!(o.rows[0].chunk, 1);
}

#[tokio::test]
async fn redteam_stream_head_malformed_typed_error() {
    let heads = vec![
        ("non-object result", json!([])),
        (
            "bad stream_id",
            json!({"stream_id": 5, "chunk": 0, "total_chunks": 1, "results": []}),
        ),
        (
            "bad total_chunks",
            json!({"stream_id": "s", "chunk": 0, "total_chunks": "two", "results": []}),
        ),
    ];
    let mut failures = Vec::new();
    for (name, result) in heads {
        let o = run_rows(
            QueryParams {
                query: "q".into(),
                ..Default::default()
            },
            move |req| vec![stream_head_raw(req, result.clone())],
            Duration::from_secs(1),
        )
        .await;
        let typed = matches!(o.err, Some(Error::Mcp(ref e)) if e.code == "PROTOCOL_ERROR");
        if !typed {
            failures.push(format!(
                "{name}: want Error::Mcp PROTOCOL_ERROR, got err={:?} rows={:?}",
                o.err, o.rows
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test]
async fn redteam_stream_drop_cancels_and_releases_connection() {
    let addr = wire(|req| {
        let method = req["method"].as_str().unwrap_or("");
        match method {
            "initialize" => vec![init_act(req)],
            "aikoql/stream" => vec![stream_head(req, 0, 2, json!([{"a": 1}]))],
            _ => vec![tool_success(req, json!({"status": "ok"}))],
        }
    })
    .await;
    let c = dial_init(&addr).await;
    let mut stream = c
        .query_rows(QueryParams {
            query: "q".into(),
            ..Default::default()
        })
        .await
        .expect("query_rows");
    {
        use tokio_stream::StreamExt;
        let first = tokio::time::timeout(Duration::from_millis(800), stream.next())
            .await
            .expect("first row timed out");
        assert!(
            matches!(first, Some(Ok(ref r)) if r.chunk == 0),
            "first: {first:?}"
        );
    }
    drop(stream);
    let health =
        tokio::time::timeout(Duration::from_millis(800), c.call_tool("health", None)).await;
    assert!(
        matches!(health, Ok(Ok(_))),
        "dropping the stream did not release the connection: {health:?}"
    );
}

// ---- Surface 5: error constants, unknown codes, rpc_code --------------

#[test]
fn redteam_error_constants_unknown_codes_and_rpc_code() {
    let all = [
        ("AUTHENTICATION_FAILED", codes::AUTHENTICATION_FAILED),
        ("AUTHORIZATION_FAILED", codes::AUTHORIZATION_FAILED),
        ("NOT_FOUND", codes::NOT_FOUND),
        ("INVALID_ARGUMENT", codes::INVALID_ARGUMENT),
        ("INVALID_QUERY", codes::INVALID_QUERY),
        ("CONFLICT", codes::CONFLICT),
        ("VERSION_MISMATCH", codes::VERSION_MISMATCH),
        ("TIMEOUT", codes::TIMEOUT),
        ("CANCELLED", codes::CANCELLED),
        ("RESOURCE_EXHAUSTED", codes::RESOURCE_EXHAUSTED),
        ("UNAVAILABLE", codes::UNAVAILABLE),
        ("INTERNAL", codes::INTERNAL),
        ("PROTOCOL_ERROR", codes::PROTOCOL_ERROR),
        ("DATA_CORRUPTION", codes::DATA_CORRUPTION),
        ("UNKNOWN_ONTOLOGY_CONCEPT", codes::UNKNOWN_ONTOLOGY_CONCEPT),
        ("UNKNOWN_TOOL", codes::UNKNOWN_TOOL),
        ("ACCESS_DENIED", codes::ACCESS_DENIED),
        ("VALIDATION_ERROR", codes::VALIDATION_ERROR),
        ("VERSION_CONFLICT", codes::VERSION_CONFLICT),
        ("RATE_LIMITED", codes::RATE_LIMITED),
        ("RETRYABLE", codes::RETRYABLE),
        ("NOT_LEADER", codes::NOT_LEADER),
        ("COMPILE_ERROR", codes::COMPILE_ERROR),
        ("NOT_A_PROGRAM", codes::NOT_A_PROGRAM),
        ("FRAME_TOO_LARGE", codes::FRAME_TOO_LARGE),
    ];
    for (want, got) in all {
        assert_eq!(got, want, "constant {want}");
    }
    let doc: Value =
        serde_json::from_str(include_str!("../../../../protocol/errors.json")).unwrap();
    for entry in doc["codes"].as_array().unwrap() {
        let code = entry["code"].as_str().unwrap();
        assert!(
            all.iter().any(|(n, _)| *n == code),
            "missing constant for {code}"
        );
    }

    let (id, err, _res) = aikoql_sdk::fuzz::decode_response(
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"m","data":{"code":"FUTURE_X"}}}"#,
    )
    .unwrap();
    assert_eq!(id, 1);
    let e = err.expect("error");
    assert_eq!(e.code, "FUTURE_X");
    assert_eq!(e.rpc_code, -32602);

    let (_, err, _) = aikoql_sdk::fuzz::decode_response(
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32077,"message":"m"}}"#,
    )
    .unwrap();
    let e = err.expect("error");
    assert_eq!(e.code, "-32077");
    assert_eq!(e.rpc_code, -32077);

    let (_, err, _) =
        aikoql_sdk::fuzz::decode_response(r#"{"jsonrpc":"2.0","id":1,"error":"not-an-object"}"#)
            .unwrap();
    let e = err.expect("error");
    assert_eq!(e.code, "INTERNAL");
    assert_eq!(e.rpc_code, 0);

    let text = " { \"ok\" : false, \"error\" : {\"code\":\"FUTURE_Y\",\"message\":\"m\",\
                \"retryable\":true,\"suggestion\":\"s\"} } ";
    let raw = json!({"content": [{"type": "text", "text": text}], "isError": true});
    match aikoql_sdk::fuzz::decode_tool_envelope("t", raw) {
        Err(Error::Mcp(e)) => {
            assert_eq!(e.code, "FUTURE_Y");
            assert_eq!(e.rpc_code, 0);
            assert!(e.retryable);
            assert_eq!(e.suggestion, "s");
            assert_eq!(e.raw.as_deref(), Some(text));
        }
        other => panic!("expected typed tool failure, got {other:?}"),
    }
}
