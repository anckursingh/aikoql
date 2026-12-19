//! Extracted verbatim from server.rs (PRR-7). No behavior changes.

use crate::{json, Write, J};
use serde::de::{self, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;
use std::fmt;

/// Parse a JSON message while rejecting duplicate object keys at every depth.
/// Prevents `serde_json::Value` from silently keeping the last duplicate key
/// (e.g., overriding `source_bindings` or `tenant` in an MCP JSON-RPC envelope).
pub(crate) fn parse_json_unique_keys(raw: &str) -> Result<J, String> {
    struct UniqueJson(J);

    impl<'de> Deserialize<'de> for UniqueJson {
        fn deserialize<D: de::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct UniqueVisitor;

            impl<'de> Visitor<'de> for UniqueVisitor {
                type Value = J;

                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("any valid JSON value without duplicate object keys")
                }

                fn visit_bool<E>(self, v: bool) -> Result<J, E> {
                    Ok(J::Bool(v))
                }
                fn visit_i64<E>(self, v: i64) -> Result<J, E> {
                    Ok(J::Number(v.into()))
                }
                fn visit_u64<E>(self, v: u64) -> Result<J, E> {
                    Ok(J::Number(v.into()))
                }
                fn visit_f64<E: de::Error>(self, v: f64) -> Result<J, E> {
                    serde_json::Number::from_f64(v)
                        .map(J::Number)
                        .ok_or_else(|| de::Error::custom("non-finite JSON number"))
                }
                fn visit_str<E>(self, v: &str) -> Result<J, E> {
                    Ok(J::String(v.to_owned()))
                }
                fn visit_string<E>(self, v: String) -> Result<J, E> {
                    Ok(J::String(v))
                }
                fn visit_unit<E>(self) -> Result<J, E> {
                    Ok(J::Null)
                }
                fn visit_none<E>(self) -> Result<J, E> {
                    Ok(J::Null)
                }
                fn visit_some<D: de::Deserializer<'de>>(self, d: D) -> Result<J, D::Error> {
                    UniqueJson::deserialize(d).map(|u| u.0)
                }
                fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<J, A::Error> {
                    let mut out = Vec::new();
                    while let Some(elem) = seq.next_element::<UniqueJson>()? {
                        out.push(elem.0);
                    }
                    Ok(J::Array(out))
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<J, A::Error> {
                    let mut out = serde_json::Map::new();
                    while let Some((k, v)) = map.next_entry::<String, UniqueJson>()? {
                        if out.insert(k.clone(), v.0).is_some() {
                            return Err(de::Error::custom(format!("duplicate object key: {k}")));
                        }
                    }
                    Ok(J::Object(out))
                }
            }

            deserializer.deserialize_any(UniqueVisitor).map(UniqueJson)
        }
    }

    let mut de = serde_json::Deserializer::from_str(raw);
    let value = UniqueJson::deserialize(&mut de).map_err(|e| e.to_string())?;
    de.end().map_err(|e| e.to_string())?;
    Ok(value.0)
}
/// JSON-RPC call result: `Ok(value)` is a result payload, `Err((code,
/// message))` is a JSON-RPC error. (Moved here from server.rs, PRR-7.)
pub(crate) type ToolResult = Result<J, (i64, String)>;

pub(crate) fn write_frame(out: &mut impl Write, frame: J) {
    // Serialize once, write_all once. Display-formatted JSON emits one write
    // per token — 33 008 syscalls for a 127 KB frame (~700-900 ms on Windows,
    // measured by the M17 mcp_mode column). Value is always valid JSON, so
    // serialization cannot fail; keep the silent-drop contract for dead conns.
    let mut line = serde_json::to_string(&frame).unwrap_or_default();
    line.push('\n');
    if out.write_all(line.as_bytes()).is_err() || out.flush().is_err() {
        // Connection died — the caller's next read ends the session.
    }
}
pub(crate) fn err_frame(id: &J, code: i64, message: &str) -> J {
    match app_code(code) {
        Some(app) => coded_err_frame(id, code, app, message),
        None => json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}}),
    }
}

/// A JSON-RPC error whose `data.code` names the AIKOQL application code, so a client branches
/// on it and never on the message (AIKOQL-011, SDK-11).
pub(crate) fn coded_err_frame(id: &J, code: i64, app: &str, message: &str) -> J {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message,"data":{"code":app}}})
}

/// The application code each JSON-RPC code this server sends stands for.
pub(crate) fn app_code(code: i64) -> Option<&'static str> {
    Some(match code {
        -32700 => "PARSE_ERROR",
        -32600 => "INVALID_REQUEST",
        -32601 => "METHOD_NOT_FOUND",
        -32602 => "INVALID_ARGUMENT",
        -32603 => "INTERNAL",
        // capability, tenant-scope and role denials; a TCP session with no roles
        -32001 | -32004 => "ACCESS_DENIED",
        // a request past its deadline is cancelled
        -32002 => "TIMEOUT",
        // the rate limit and the connection limit: retry later
        -32000 => "RATE_LIMITED",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// P5-M17 (MCP write path): a large tool result must not fragment into
    /// per-token writes. `write_frame` over a raw `TcpStream` serialized
    /// through `Display`, and each JSON token became its own send() syscall —
    /// a 127 KB frame paid ~20k syscalls and took ~700-900 ms on Windows
    /// (measured: mcp_mode structured_filter 725 ms @N=1000 vs 9.11 ms
    /// embedded). RED: pin the bounded-write contract, then serialize once
    /// and write_all.
    struct CountingWriter {
        calls: usize,
        bytes: Vec<u8>,
    }

    impl Write for CountingWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.calls += 1;
            self.bytes.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn write_frame_bounds_write_calls_for_large_results() {
        // 500 rows × ~6 properties ≈ the structured_filter response shape.
        let rows: Vec<J> = (0..500)
            .map(|i| {
                json!({
                    "koid": format!("{:064x}", i),
                    "type_name": "note",
                    "version": 1,
                    "properties": {"topic": "pet", "body": "cats-and-dogs", "seq": i},
                    "extensions": {"scope": "session"}
                })
            })
            .collect();
        let frame = json!({"results": rows});
        let mut w = CountingWriter {
            calls: 0,
            bytes: Vec::new(),
        };
        write_frame(&mut w, frame.clone());
        assert!(
            w.calls <= 2,
            "a large frame must be one write_all (+flush), got {} write calls",
            w.calls
        );
        // The frame on the wire is still the full serialized JSON line.
        let want = format!("{}\n", serde_json::to_string(&frame).unwrap());
        assert_eq!(String::from_utf8(w.bytes).unwrap(), want);
    }

    #[test]
    fn parse_json_unique_keys_rejects_duplicate_keys_at_any_depth() {
        assert!(parse_json_unique_keys(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#).is_ok());
        assert!(parse_json_unique_keys(r#"{"a":1,"a":2}"#).is_err());
        assert!(
            parse_json_unique_keys(
                r#"{"jsonrpc":"2.0","params":{"arguments":{"source_bindings":{"t":"a","t":"b"}}}}"#
            )
            .is_err()
        );
        // Escaped unicode key that decodes to the same string must also be rejected.
        assert!(parse_json_unique_keys(r#"{"tenant":"a","\u0074enant":"b"}"#).is_err());
        // Trailing garbage rejected.
        assert!(parse_json_unique_keys(r#"{"a":1} {"b":2}"#).is_err());
        // Same key name in distinct sibling objects is allowed.
        assert!(parse_json_unique_keys(r#"{"x":{"k":1},"y":{"k":2}}"#).is_ok());
    }
}
