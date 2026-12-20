//! The D-16 fuzz surface (§15): the pure wire logic the client runs, in
//! functions shared with the cargo-fuzz targets. The fuzz crate is a
//! separate, non-workspace package (its own `[workspace]` table) that can
//! only reach `pub` API — hence this doc(hidden) module. The eight
//! `check_*` entry points are the §15 targets' bodies: each restates a
//! frozen wire property over the real shared logic and panics on violation
//! (a crash to libFuzzer). Valid frames are embedded in the checks so the
//! engine reaches the deep paths without a seed corpus.

use crate::error::McpError;
use aikoql_native as nat;
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::Value;

/// One MCP JSON-RPC response frame (the wire shape the client reads).
#[derive(Deserialize, Clone)]
pub struct RpcResponse {
    #[serde(default)]
    pub id: Option<u64>,
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default)]
    pub result: Option<Value>,
    #[serde(default)]
    pub params: Option<Value>,
    #[serde(default)]
    pub error: Option<RpcError>,
}

/// An RPC-level error frame: the code is any JSON value; string-encoded
/// codes and numbers both normalize to their string form. It decodes from
/// any JSON value and never fails, so a matched response is never skipped as
/// noise: a non-object error or a missing code is INTERNAL (code ""), a
/// non-string message is "" (the wire rule: docs/error-codes.md).
#[derive(Clone)]
pub struct RpcError {
    pub code: Value,
    pub message: String,
    pub data: Option<Value>,
}

impl<'de> Deserialize<'de> for RpcError {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let mut v = Value::deserialize(d)?;
        let field = |v: &mut Value, k: &str| v.as_object_mut().and_then(|o| o.remove(k));
        Ok(RpcError {
            code: field(&mut v, "code").unwrap_or_else(|| Value::String(String::new())),
            message: match field(&mut v, "message") {
                Some(Value::String(m)) => m,
                _ => String::new(),
            },
            data: field(&mut v, "data"),
        })
    }
}

impl RpcError {
    pub(crate) fn mcp_error(self) -> McpError {
        let mut e = map_rpc_error(&self.code, &self.message);
        // SDK-11: a server that names the application code (data.code) is believed over the number
        if let Some(app) = self
            .data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
            .filter(|c| !c.is_empty())
        {
            e.code = app.to_string();
        }
        e
    }
}

/// A stream notify chunk (serde defaults: a missing stream_id is "", a
/// missing done is false).
#[derive(Deserialize, Clone)]
struct NotifyChunk {
    #[serde(default)]
    stream_id: String,
    #[serde(default)]
    done: bool,
}

/// The RPC-error mapping: a JSON-RPC `error.code` is the protocol number only when it is a JSON
/// integer literal within ±(2^53-1), the range every SDK reads exactly (serde_json reads a
/// fraction or an exponent as a float);
/// the code is then its decimal form, else INTERNAL with no number. The message is verbatim. The
/// Rust SDK keeps `.message` raw — only `Display` decorates it with `[code]` (a §16 divergence:
/// TS/Java decorate the message itself, Go/Python/Rust keep it raw).
pub fn map_rpc_error(code: &Value, message: &str) -> McpError {
    const MAX_SAFE: i64 = (1 << 53) - 1;
    // a range test, not abs(): i64::MIN.abs() overflows
    let number = code.as_i64().filter(|n| (-MAX_SAFE..=MAX_SAFE).contains(n));
    McpError {
        code: number.map_or_else(|| "INTERNAL".to_string(), |n| n.to_string()),
        message: message.to_string(),
        retryable: false,
        suggestion: String::new(),
        leader: None,
        raw: None,
        rpc_code: number.unwrap_or(0),
    }
}

/// One response line as the client reads it. serde_json refuses a whole frame over one number
/// past f64 (an error.code of 400 digits, or a result holding one); the frame is still the answer
/// to its id then, never noise left to time out: an error frame is read with its code skipped as
/// the no-number it is (INTERNAL, or data.code), and a result frame becomes an immediate INTERNAL
/// error, since its value cannot be read exactly (corpus corp-b01/b02).
pub fn parse_response(data: &str) -> Option<RpcResponse> {
    if let Ok(r) = serde_json::from_str(data) {
        return Some(r);
    }
    #[derive(Deserialize)]
    struct LenientError {
        // RawValue holds the member's text without converting its numbers: a code f64 reads is
        // still the answer (corpus corp-b07), one it cannot read is no number (INTERNAL).
        code: Option<Box<RawValue>>,
        message: Option<Box<RawValue>>,
        data: Option<Box<RawValue>>,
    }
    #[derive(Deserialize)]
    struct Lenient {
        #[serde(default)]
        id: Option<u64>,
        #[serde(default)]
        error: Option<LenientError>,
        // IgnoredAny scans the result without converting its numbers
        #[serde(default)]
        result: Option<serde::de::IgnoredAny>,
    }
    let l: Lenient = serde_json::from_str(data).ok()?;
    let error = match (l.error, l.result) {
        (Some(e), _) => RpcError {
            code: e
                .code
                .and_then(|c| serde_json::from_str(c.get()).ok())
                .unwrap_or(Value::Null),
            message: e
                .message
                .and_then(|m| serde_json::from_str::<String>(m.get()).ok())
                .unwrap_or_default(),
            data: e.data.and_then(|d| serde_json::from_str(d.get()).ok()),
        },
        (None, Some(_)) => RpcError {
            code: Value::Null,
            message: "the reply holds a number outside f64's range".into(),
            data: None,
        },
        (None, None) => return None,
    };
    Some(RpcResponse {
        id: l.id,
        method: None,
        result: None,
        params: None,
        error: Some(error),
    })
}

/// Parses one response line into the request loop's verdict: (id, mapped
/// error, result). A frame that fails the struct parse (garbage, or a
/// non-numeric id — the frozen §3.3 skip: tolerated as noise, like the TS
/// SDK) is None.
pub fn decode_response(data: &str) -> Option<(u64, Option<McpError>, Option<Value>)> {
    let resp = parse_response(data.trim())?;
    Some((
        resp.id.unwrap_or(0),
        resp.error.map(|e| e.mcp_error()),
        resp.result,
    ))
}

/// The frozen notify guard: a frame is a stream notify only when its
/// method is notifications/notify and its params carry the chunk shape.
/// Returns the (stream_id, done) pair — a missing stream_id decodes to ""
/// (serde default).
pub fn decode_notify(resp: &RpcResponse) -> Option<(String, bool)> {
    if resp.method.as_deref() != Some("notifications/notify") {
        return None;
    }
    let p: NotifyChunk = serde_json::from_value(resp.params.clone().unwrap_or(Value::Null)).ok()?;
    Some((p.stream_id, p.done))
}

/// The frozen §3.3 correlation rules (the Go corr* constants), restated
/// independently: smaller ids skip, larger ids are PROTOCOL_ERROR, equal
/// ids match.
#[derive(Debug, PartialEq, Eq)]
pub enum Corr {
    Skip,
    Protocol,
    Match,
}

pub fn classify_id(want: u64, got: u64) -> Corr {
    if got < want {
        Corr::Skip
    } else if got > want {
        Corr::Protocol
    } else {
        Corr::Match
    }
}

/// An ERROR frame payload → McpError. The server sends the native codes
/// directly; the legacy "-32001" spelling (the MCP auth vector's frozen
/// expectation) maps to AUTHENTICATION_FAILED. A missing or non-string
/// code is INTERNAL, a missing or non-string message is "".
pub fn map_native_error(payload: &[u8]) -> McpError {
    let env: Value = serde_json::from_slice(payload).unwrap_or(Value::Null);
    let code = env
        .get("code")
        .and_then(|c| c.as_str())
        .map(|c| {
            if c == "-32001" {
                "AUTHENTICATION_FAILED"
            } else {
                c
            }
        })
        .unwrap_or("INTERNAL")
        .to_string();
    let message = env
        .get("message")
        .and_then(|m| m.as_str())
        .unwrap_or("")
        .to_string();
    McpError {
        code,
        message,
        retryable: false,
        suggestion: String::new(),
        leader: None,
        raw: None,
        rpc_code: 0,
    }
}

/// Mirrors the Go SDK's dotted-int tuple: non-numeric segments become -1
/// (never >=). Agrees with Python's int(seg) — "0x10" and "" both refuse
/// (int() defaults to base 10; the TS regex refuses where Number() would
/// read 16). The §16 corpus pins the uniform refusal (corp-v02).
pub fn parse_version(v: &str) -> Vec<i64> {
    v.split('.')
        .map(|seg| seg.parse::<i64>().unwrap_or(-1))
        .collect()
}

/// Compares two dotted version tuples segment by segment.
pub fn version_less(a: &[i64], b: &[i64]) -> bool {
    for i in 0..a.len().min(b.len()) {
        if a[i] != b[i] {
            return a[i] < b[i];
        }
    }
    a.len() < b.len()
}

// — §15 target bodies: fuzz_rpc_frame, fuzz_native_frame, fuzz_error_frame,
// fuzz_stream_frame, fuzz_protocol_version, fuzz_request_decoder,
// fuzz_response_decoder, fuzz_auth_frame. —

fn same_response(
    a: &Option<(u64, Option<McpError>, Option<Value>)>,
    b: &Option<(u64, Option<McpError>, Option<Value>)>,
) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some((ia, ea, ra)), Some((ib, eb, rb))) => {
            ia == ib
                && ea.as_ref().map(|e| (&e.code, &e.message))
                    == eb.as_ref().map(|e| (&e.code, &e.message))
                && ra == rb
        }
        _ => false,
    }
}

pub fn check_rpc_frame(data: &[u8]) {
    let line = String::from_utf8_lossy(data);
    let a = decode_response(&line);
    let b = decode_response(&line);
    assert!(
        same_response(&a, &b),
        "response decode is not deterministic"
    );
    if let Some((_, Some(err), _)) = &a {
        assert!(!err.code.is_empty(), "mapped error code is empty");
    }
    // The frozen deep paths, embedded so the engine reaches them.
    let ok = decode_response(r#"{"jsonrpc":"2.0","id":1,"result":{"koid":"x"}}"#);
    assert!(matches!(&ok, Some((1, None, Some(Value::Object(_))))));
    let err = decode_response(r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32601,"message":"nf"}}"#);
    match err {
        Some((2, Some(e), _)) => {
            assert_eq!(e.code, "-32601");
            assert_eq!(e.message, "nf");
        }
        other => panic!("error frame did not decode: {other:?}"),
    }
}

pub fn check_native_frame(data: &[u8]) {
    // Zero-pad to a header — the codec must never panic on arbitrary bytes.
    let mut header = [0u8; nat::HEADER_LEN];
    let n = data.len().min(nat::HEADER_LEN);
    header[..n].copy_from_slice(&data[..n]);
    let a = nat::parse_header(&header);
    let b = nat::parse_header(&header);
    assert_eq!(a, b, "header decode is not deterministic");
    if let Ok(h) = a {
        // The round-trip: the parsed header rebuilds to its own bytes.
        let rebuilt = nat::header_bytes(h.flags, h.request_id, h.msg_type, h.payload_len as u32);
        assert_eq!(rebuilt, header, "header does not rebuild to its own bytes");
        // A claimed frame whose payload + checksum are present must verify
        // exactly when the checksum matches.
        let end = nat::HEADER_LEN + h.payload_len + 4;
        if let Some(frame) = data.get(..end.min(data.len())) {
            if frame.len() == end {
                let payload = &frame[nat::HEADER_LEN..nat::HEADER_LEN + h.payload_len];
                let crc = u32::from_le_bytes(
                    frame[end - 4..end].try_into().expect("4 bytes"), // justified: fixed slice
                );
                let want = nat::crc32(&frame[..end - 4]) == crc;
                assert_eq!(nat::verify(&header, payload, crc), want);
            }
        }
    }
    // Embedded: a well-formed frame verifies; a bad magic and an over-cap
    // claim are rejected before a payload byte is read.
    let good_header = nat::header_bytes(nat::FLAG_RESPONSE, 1, nat::QUERY, 3);
    let mut good = good_header.to_vec();
    good.extend_from_slice(b"{}");
    let crc = nat::crc32(&good);
    good.extend_from_slice(&crc.to_le_bytes());
    assert!(
        nat::verify(&good_header, b"{}", crc),
        "a well-formed frame must verify"
    );
    let bad = [0u8; nat::HEADER_LEN];
    assert_eq!(nat::parse_header(&bad), Err(nat::DecodeError::BadMagic));
    let mut oversize = good_header;
    oversize[18..22].copy_from_slice(&u32::MAX.to_be_bytes());
    match nat::parse_header(&oversize) {
        Err(nat::DecodeError::Oversized { claimed }) => {
            assert_eq!(claimed, u32::MAX as usize);
        }
        other => panic!("over-cap header did not reject: {other:?}"),
    }
}

pub fn check_error_frame(data: &[u8]) {
    let err: RpcError = match serde_json::from_slice(data) {
        Ok(e) => e,
        Err(_) => return, // garbage cannot arrive at the mapping
    };
    let me = err.clone().mcp_error();
    let again = err.clone().mcp_error();
    assert!(!me.code.is_empty(), "mapped code is empty");
    assert_eq!(
        me.message, err.message,
        "the message must pass through verbatim — the Rust SDK keeps .message raw (only Display decorates)"
    );
    assert_eq!(
        (me.code, me.message),
        (again.code, again.message),
        "mapping is not deterministic"
    );
    // Embedded truths: only an integer literal is a protocol number; a string, an empty string,
    // null, a fraction or an exponent is INTERNAL.
    let cases: &[(&[u8], &str)] = &[
        (br#"{"code":-32601,"message":"method not found"}"#, "-32601"),
        (
            br#"{"code":"-32601","message":"method not found"}"#,
            "INTERNAL",
        ),
        (br#"{"code":"","message":"m"}"#, "INTERNAL"),
        (br#"{"code":null,"message":""}"#, "INTERNAL"),
        (br#"{"code":-32601.0,"message":""}"#, "INTERNAL"),
        (br#"{"code":1e3,"message":""}"#, "INTERNAL"),
        (br#"{"code":9007199254740993,"message":""}"#, "INTERNAL"),
        (
            br#"{"code":9007199254740991,"message":""}"#,
            "9007199254740991",
        ),
    ];
    for (frame, want) in cases {
        let e: RpcError = serde_json::from_slice(frame).expect("embedded frame parses");
        assert_eq!(
            e.clone().mcp_error().code,
            *want,
            "frozen code mapping drifted"
        );
    }
}

pub fn check_stream_frame(data: &[u8]) {
    let resp: RpcResponse = match serde_json::from_slice(data) {
        Ok(r) => r,
        Err(_) => return,
    };
    let first = decode_notify(&resp);
    let second = decode_notify(&resp);
    assert_eq!(first, second, "notify decode is not deterministic");
    if let Some((sid, done)) = &first {
        // The round-trip: the decoded pair re-encodes to the same pair.
        let frame = serde_json::to_vec(&serde_json::json!({
            "method": "notifications/notify",
            "params": {"stream_id": sid, "done": done},
        }))
        .expect("json! is infallible");
        let again: RpcResponse = serde_json::from_slice(&frame).expect("round-trip parses");
        assert_eq!(decode_notify(&again).as_ref(), Some(&(sid.clone(), *done)));
    }
    // Embedded: the notify shapes decode to their pairs; anything else is
    // None; a missing stream_id decodes to "" (the serde default).
    type NotifyCase = (&'static [u8], Option<(&'static str, bool)>);
    let cases: &[NotifyCase] = &[
        (
            br#"{"method":"notifications/notify","params":{"stream_id":"s1","done":true}}"#,
            Some(("s1", true)),
        ),
        (
            br#"{"method":"notifications/notify","params":{"stream_id":"s1"}}"#,
            Some(("s1", false)),
        ),
        (
            br#"{"method":"notifications/notify","params":{"done":true}}"#,
            Some(("", true)),
        ),
        (br#"{}"#, None),
        (br#"{"method":"notifications/notify"}"#, None),
    ];
    for (frame, want) in cases {
        let r: RpcResponse = serde_json::from_slice(frame).expect("embedded frame parses");
        let got = decode_notify(&r);
        assert_eq!(
            got.as_ref().map(|(s, d)| (s.as_str(), *d)),
            *want,
            "frozen notify decode drifted"
        );
    }
}

pub fn check_protocol_version(data: &[u8]) {
    let s = String::from_utf8_lossy(data);
    let a = parse_version(&s);
    let b = parse_version(&s);
    assert_eq!(a, b, "version parse is not deterministic");
    assert!(!version_less(&a, &a), "version_less must be irreflexive");
    // The frozen int(seg) mirror: a non-numeric segment is -1, never more.
    for (seg, val) in s.split('.').zip(a.iter()) {
        if seg.parse::<i64>().is_err() {
            assert_eq!(*val, -1, "non-numeric segment {seg:?} mapped to {val}");
        }
    }
    // Embedded: the dotted parse + comparison truths the TS slice diverged on.
    assert_eq!(parse_version("0.2.0"), vec![0, 2, 0]);
    assert_eq!(parse_version("0x10"), vec![-1]);
    assert_eq!(parse_version(""), vec![-1]);
    assert_eq!(parse_version("1.2.3.4.5"), vec![1, 2, 3, 4, 5]);
    assert!(version_less(&[0, 1, 19], &[0, 2, 0]));
    assert!(!version_less(&[0, 2, 0], &[0, 1, 19]));
}

pub fn check_request_decoder(data: &[u8]) {
    // Two big-endian ids per input (zero-fill for short ones, like the
    // Java slice) — negatives are reachable as large unsigned ids.
    let want = u64::from_be_bytes(
        data.get(..8)
            .map(|s| {
                let mut b = [0u8; 8];
                b[..s.len()].copy_from_slice(s);
                b
            })
            .unwrap_or([0u8; 8]),
    );
    let got = u64::from_be_bytes(
        data.get(8..16)
            .map(|s| {
                let mut b = [0u8; 8];
                b[..s.len()].copy_from_slice(s);
                b
            })
            .unwrap_or([0u8; 8]),
    );
    let want_corr = if got < want {
        Corr::Skip
    } else if got > want {
        Corr::Protocol
    } else {
        Corr::Match
    };
    assert_eq!(
        classify_id(want, got),
        want_corr,
        "correlation rules drifted"
    );
    // Embedded: the frozen §3.3 pairs.
    assert_eq!(classify_id(1, 1), Corr::Match);
    assert_eq!(classify_id(1, 2), Corr::Protocol);
    assert_eq!(classify_id(2, 1), Corr::Skip);
    assert_eq!(classify_id(0, 0), Corr::Match);
    assert_eq!(classify_id(u64::MAX, 5), Corr::Skip);
}

pub fn check_response_decoder(data: &[u8]) {
    // First eight bytes = the request id, the rest = the response line.
    let want = u64::from_be_bytes(
        data.get(..8)
            .map(|s| {
                let mut b = [0u8; 8];
                b[..s.len()].copy_from_slice(s);
                b
            })
            .unwrap_or([0u8; 8]),
    );
    let line = String::from_utf8_lossy(data.get(8..).unwrap_or(&[]));
    let a = decode_response(&line);
    let b = decode_response(&line);
    assert!(
        same_response(&a, &b),
        "response decode is not deterministic"
    );
    if let Some((rid, err, _)) = &a {
        if let Some(e) = err {
            assert!(!e.code.is_empty(), "mapped error code is empty");
        }
        // The request loop's verdict for this id.
        assert_eq!(
            classify_id(want, *rid),
            if *rid < want {
                Corr::Skip
            } else if *rid > want {
                Corr::Protocol
            } else {
                Corr::Match
            },
            "the loop verdict drifted from the frozen rules"
        );
    }
    // Embedded: the loop's verdicts — a late frame skips, a future id is a
    // PROTOCOL_ERROR, and a non-numeric id fails the struct parse (the
    // frozen noise skip, TS parity — never a protocol error).
    let late = decode_response(r#"{"id":1,"result":{}}"#);
    assert!(matches!(late, Some((1, None, Some(_)))));
    assert_eq!(classify_id(2, 1), Corr::Skip);
    assert_eq!(classify_id(1, 2), Corr::Protocol);
    assert!(decode_response(r#"{"id":"x","result":{}}"#).is_none());
}

pub fn check_auth_frame(data: &[u8]) {
    let a = map_native_error(data);
    let b = map_native_error(data);
    assert!(!a.code.is_empty(), "mapped native code is empty");
    assert_eq!(
        (a.code, a.message),
        (b.code, b.message),
        "native error mapping is not deterministic"
    );
    // Embedded: the frozen native mapping — the legacy -32001 spelling is
    // AUTHENTICATION_FAILED, other string codes pass as-is, and a missing
    // or non-string code is INTERNAL.
    let cases: &[(&[u8], &str, &str)] = &[
        (
            br#"{"code":"-32001","message":"m"}"#,
            "AUTHENTICATION_FAILED",
            "m",
        ),
        (
            br#"{"code":"FRAME_TOO_LARGE","message":"over"}"#,
            "FRAME_TOO_LARGE",
            "over",
        ),
        (br#"{"code":123,"message":"n"}"#, "INTERNAL", "n"),
        (br#"{}"#, "INTERNAL", ""),
    ];
    for (frame, want_code, want_msg) in cases {
        let m = map_native_error(frame);
        assert_eq!(
            (m.code.as_str(), m.message.as_str()),
            (*want_code, *want_msg)
        );
    }
}

/// The tools/call result frame's payload (`name` is only used in error text). The frame's
/// isError decides failure, never the payload's own field names (SDK-03): true fails; false,
/// absent or null succeeds; any other value is malformed (`Error::Json`). The text is the first
/// content element that is an object with a string `text` (other blocks are skipped; "" when there
/// is none); structuredContent is not read. A success is that text whole; a failure is the
/// server's {ok: false, error: {...}} envelope as `Error::Mcp`, each field read on its own, or
/// INTERNAL when the text is not that envelope, the raw text kept exactly either way.
pub fn decode_tool_envelope(name: &str, raw: Value) -> Result<Value, crate::error::Error> {
    use crate::error::Error;
    use serde::de::Error as _;
    let Value::Object(result) = raw else {
        return Err(Error::Json(serde_json::Error::custom(format!(
            "tool {name} answered a result that is not an object"
        ))));
    };
    let text = result
        .get("content")
        .and_then(Value::as_array)
        .and_then(|c| c.iter().find_map(|b| b.as_object()?.get("text")?.as_str()))
        .unwrap_or_default();
    match result.get("isError") {
        Some(Value::Bool(true)) => Err(Error::Mcp(tool_failure(name, text))),
        None | Some(Value::Null | Value::Bool(false)) => {
            serde_json::from_str(text).map_err(Error::Json)
        }
        Some(other) => Err(Error::Json(serde_json::Error::custom(format!(
            "tool {name} answered isError {other}, not a boolean"
        )))),
    }
}

/// A failed tool's text as McpError: the {ok: false, error: {...}} envelope's fields, each read on
/// its own (code only as a non-empty string, else INTERNAL), or INTERNAL when the text is not that
/// envelope. `raw` is the text exactly.
fn tool_failure(name: &str, text: &str) -> McpError {
    let body: Option<Value> = serde_json::from_str(text).ok();
    let err = body
        .as_ref()
        .filter(|b| b.get("ok") == Some(&Value::Bool(false)))
        .and_then(|b| b.get("error")?.as_object());
    let mut e = match err {
        Some(o) => {
            let s = |k: &str| o.get(k).and_then(Value::as_str).unwrap_or_default();
            McpError {
                code: Some(s("code"))
                    .filter(|c| !c.is_empty())
                    .unwrap_or("INTERNAL")
                    .to_string(),
                message: s("message").to_string(),
                retryable: o.get("retryable") == Some(&Value::Bool(true)),
                suggestion: s("suggestion").to_string(),
                leader: Some(s("leader")).filter(|l| !l.is_empty()).map(Into::into),
                rpc_code: 0,
                raw: None,
            }
        }
        None => McpError::internal(format!("tool {name} failed without an error envelope")),
    };
    e.raw = Some(text.into());
    e
}

/// The identity the server says a session runs as (SDK-07). `identity_source` is "token" when the
/// server assigned it from --tcp-token (TCP; a client cannot change it) and "client" when it is
/// the stdio caller's own.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, Deserialize)]
pub struct SessionIdentity {
    pub agent_id: String,
    pub run_id: Option<String>,
    pub tenant: Option<String>,
    pub roles: Vec<String>,
    pub identity_source: String,
}

/// The session identity an initialize result (`_meta.session`) or a session/init result
/// (`session`) reports; None when it reports none. (corpus surface identity)
pub fn decode_session_identity(result: &Value) -> Option<SessionIdentity> {
    let s = match result.get("session") {
        Some(s @ Value::Object(_)) => s,
        _ => result.get("_meta")?.get("session")?,
    };
    let s = s.as_object()?;
    let text = |k: &str| s.get(k).and_then(Value::as_str).map(str::to_string);
    // each member on its own: a wrong type reads as unset; an empty tenant/run_id is unset
    let set = |k: &str| text(k).filter(|v| !v.is_empty());
    Some(SessionIdentity {
        agent_id: text("agent_id").unwrap_or_default(),
        run_id: set("run_id"),
        tenant: set("tenant"),
        roles: s
            .get("roles")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|r| r.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
        identity_source: text("identity_source").unwrap_or_default(),
    })
}

/// Bounds one listing: a server that never stops sending new cursors gets INTERNAL, not unbounded
/// work (SDK-02).
pub const MAX_TOOL_PAGES: usize = 256;

/// One tool as the server lists it (SDK-02): its name, description and input JSON Schema.
#[derive(Debug, Clone, PartialEq, serde::Serialize, Deserialize)]
pub struct ToolInfo {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, rename = "inputSchema")]
    pub input_schema: Value,
}

/// One tools/list result: its tools (an entry without a name is skipped) and the cursor of the
/// next page (None on the last). (corpus surface tools_page)
pub fn decode_tools_page(
    result: &Value,
) -> Result<(Vec<ToolInfo>, Option<String>), crate::error::Error> {
    let Some(list) = result.get("tools").and_then(Value::as_array) else {
        return Err(crate::error::Error::Mcp(McpError::internal(
            "tools/list answered without a tools list".into(),
        )));
    };
    let tools = list
        .iter()
        .filter_map(|t| {
            let name = t.get("name")?.as_str().filter(|n| !n.is_empty())?;
            Some(ToolInfo {
                name: name.to_string(),
                description: t
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                input_schema: t
                    .get("inputSchema")
                    .cloned()
                    .unwrap_or_else(|| Value::Object(Default::default())),
            })
        })
        .collect();
    let next = match result.get("nextCursor") {
        None | Some(Value::Null) => None,
        Some(Value::String(c)) => Some(c.clone()).filter(|c| !c.is_empty()),
        // a cursor that is not a string is malformed: ending the listing there would hide tools
        Some(_) => {
            return Err(crate::error::Error::Mcp(McpError::internal(
                "tools/list answered with a nextCursor that is not a string".into(),
            )))
        }
    };
    Ok((tools, next))
}

/// The fields of a source registration call (AIKOQL-001). Empty strings are left out; `options`
/// carries the server's other settings (sample_limit, max_containers, timeout_secs,
/// import_max_rows, profile_max_bytes, exclude, reveal) and may not name a typed field.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct SourceParams {
    pub name: String,
    pub kind: String,
    /// A reference: `env:NAME` or `file:/path`. A literal is refused before anything is sent.
    pub connection: String,
    pub tenant: String,
    pub database: String,
    pub expected_version: Option<u64>,
    /// Update only: sends `database: null`, which clears the stored database.
    pub clear_database: bool,
    pub options: serde_json::Map<String, Value>,
}

const SOURCE_TYPED: [&str; 7] = [
    "name",
    "kind",
    "connection",
    "tenant",
    "database",
    "expected_version",
    "clear_database",
];

/// The tool and arguments a typed source call sends. A literal connection is refused
/// INVALID_ARGUMENT before anything is sent, and the error does not repeat it. (corpus surface
/// source_args)
pub fn source_args(op: &str, p: &SourceParams) -> Result<(String, Value), McpError> {
    let bad = |why: &str| McpError::invalid_argument(format!("source_{op}: {why}"));
    if !["register", "update", "remove", "list"].contains(&op) {
        return Err(bad("unknown operation"));
    }
    if op != "list" && p.name.is_empty() {
        return Err(bad("name is required"));
    }
    if op == "register" && (p.kind.is_empty() || p.connection.is_empty()) {
        return Err(bad("kind and connection are required"));
    }
    if !p.connection.is_empty()
        && !p.connection.starts_with("env:")
        && !p.connection.starts_with("file:")
    {
        return Err(bad(
            "connection must be a reference, env:NAME or file:/path; a literal is not sent",
        ));
    }
    if p.clear_database && op != "update" {
        return Err(bad("clear_database is for update only"));
    }
    if p.clear_database && !p.database.is_empty() {
        return Err(bad("set database or clear_database, not both"));
    }
    if !p.options.is_empty() && (op == "remove" || op == "list") {
        return Err(bad("takes no options"));
    }
    if let Some(k) = p
        .options
        .keys()
        .find(|k| SOURCE_TYPED.contains(&k.as_str()))
    {
        return Err(bad(&format!("options may not set {k}")));
    }
    let mut args = serde_json::Map::new();
    let full = op == "register" || op == "update";
    let mut put = |k: &str, v: &str, on: bool| {
        if on && !v.is_empty() {
            args.insert(k.into(), Value::String(v.into()));
        }
    };
    put("name", &p.name, op != "list");
    put("kind", &p.kind, full);
    put("connection", &p.connection, full);
    put("tenant", &p.tenant, true);
    put("database", &p.database, full);
    if p.clear_database {
        args.insert("database".into(), Value::Null);
    }
    if let (true, Some(v)) = (op == "update", p.expected_version) {
        args.insert("expected_version".into(), Value::from(v));
    }
    args.extend(p.options.clone());
    Ok((format!("source_{op}"), Value::Object(args)))
}

/// The names in `required` that `listed` lacks, in the order given, each once. (corpus surface
/// preflight)
pub fn missing_tools(listed: &[ToolInfo], required: &[&str]) -> Vec<String> {
    let mut have: std::collections::HashSet<&str> =
        listed.iter().map(|t| t.name.as_str()).collect();
    // insert() is true only for a name not yet seen: absent, and named once
    required
        .iter()
        .filter(|n| have.insert(n))
        .map(|n| n.to_string())
        .collect()
}
