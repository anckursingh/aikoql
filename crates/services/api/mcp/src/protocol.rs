//! Extracted verbatim from server.rs (PRR-7). No behavior changes.

use crate::{json, Write, J};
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
}
