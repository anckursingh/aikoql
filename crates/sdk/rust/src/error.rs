//! The SDK error surface: one classified error type (the repo's
//! classified-error idiom). Every protocol error keeps the frozen SDK-012
//! fields (code/message/retryable/suggestion) — a mapped error never loses
//! its code.

use serde::{Deserialize, Serialize};
use std::fmt;

/// SDK-11: the protocol/errors.json taxonomy plus the SDK-local codes, each
/// exported as a constant matching its string exactly. Branch on these,
/// never on message text. A server may send a code not listed here; it is
/// kept exactly as sent.
pub mod codes {
    pub const AUTHENTICATION_FAILED: &str = "AUTHENTICATION_FAILED";
    pub const AUTHORIZATION_FAILED: &str = "AUTHORIZATION_FAILED";
    pub const NOT_FOUND: &str = "NOT_FOUND";
    pub const INVALID_ARGUMENT: &str = "INVALID_ARGUMENT";
    pub const INVALID_QUERY: &str = "INVALID_QUERY";
    pub const CONFLICT: &str = "CONFLICT";
    pub const VERSION_MISMATCH: &str = "VERSION_MISMATCH";
    pub const TIMEOUT: &str = "TIMEOUT";
    pub const CANCELLED: &str = "CANCELLED";
    pub const RESOURCE_EXHAUSTED: &str = "RESOURCE_EXHAUSTED";
    pub const UNAVAILABLE: &str = "UNAVAILABLE";
    pub const INTERNAL: &str = "INTERNAL";
    pub const PROTOCOL_ERROR: &str = "PROTOCOL_ERROR";
    pub const DATA_CORRUPTION: &str = "DATA_CORRUPTION";
    pub const UNKNOWN_ONTOLOGY_CONCEPT: &str = "UNKNOWN_ONTOLOGY_CONCEPT";
    pub const UNKNOWN_TOOL: &str = "UNKNOWN_TOOL";
    pub const ACCESS_DENIED: &str = "ACCESS_DENIED";
    pub const VALIDATION_ERROR: &str = "VALIDATION_ERROR";
    pub const VERSION_CONFLICT: &str = "VERSION_CONFLICT";
    pub const RATE_LIMITED: &str = "RATE_LIMITED";
    pub const RETRYABLE: &str = "RETRYABLE";
    pub const NOT_LEADER: &str = "NOT_LEADER";
    pub const COMPILE_ERROR: &str = "COMPILE_ERROR";
    pub const NOT_A_PROGRAM: &str = "NOT_A_PROGRAM";
    pub const FRAME_TOO_LARGE: &str = "FRAME_TOO_LARGE";
}

/// A structured error from the MCP server (MRFC-0040 error codes): the
/// tool-level ok/error envelope and RPC-level failures both carry it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpError {
    pub code: String,
    pub message: String,
    #[serde(default)]
    pub retryable: bool,
    #[serde(default)]
    pub suggestion: String,
    /// The leader's client address on a NOT_LEADER refusal (MRFC-0080
    /// R4d), when the server knows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leader: Option<Box<str>>,
    /// SDK-11: the JSON-RPC error number of a protocol-level refusal; 0 for a tool failure.
    #[serde(default, skip)]
    pub rpc_code: i64,
    /// The failed tool's answer text exactly as the server sent it (SDK-03): the result's first
    /// text block, "" when there is none; None for an error that is not a tool failure.
    #[serde(default, skip)]
    pub raw: Option<Box<str>>,
}

impl McpError {
    /// The frozen TIMEOUT (retryable): a deadline elapsed before a response.
    pub(crate) fn deadline() -> Self {
        McpError {
            code: "TIMEOUT".into(),
            message: "no response within the deadline".into(),
            retryable: true,
            suggestion: "Retry with backoff; the request may have committed.".into(),
            leader: None,
            raw: None,
            rpc_code: 0,
        }
    }

    /// A call on a closed client fails observably (§7 principle 11): a dead
    /// connection never deadlocks the caller, and a fresh dial recovers it.
    pub(crate) fn unavailable() -> Self {
        McpError {
            code: "UNAVAILABLE".into(),
            message: "the client is closed".into(),
            retryable: false,
            suggestion: "Connect again.".into(),
            leader: None,
            raw: None,
            rpc_code: 0,
        }
    }

    pub(crate) fn protocol_error(request_id: u64, response_id: u64) -> Self {
        McpError {
            code: "PROTOCOL_ERROR".into(),
            message: format!("response id {response_id} does not match request {request_id}"),
            retryable: false,
            suggestion: "Check SDK/server version pairing.".into(),
            leader: None,
            raw: None,
            rpc_code: 0,
        }
    }

    pub(crate) fn version_mismatch(server: &str) -> Self {
        McpError {
            code: "VERSION_MISMATCH".into(),
            message: format!("server version {server:?} is older than the SDK minimum {MIN}"),
            retryable: false,
            suggestion: "Upgrade the aikoql server to a supported version".into(),
            leader: None,
            raw: None,
            rpc_code: 0,
        }
    }

    pub(crate) fn internal(message: String) -> Self {
        McpError {
            code: "INTERNAL".into(),
            ..Self::invalid_argument(message)
        }
    }

    pub(crate) fn invalid_argument(message: String) -> Self {
        McpError {
            code: "INVALID_ARGUMENT".into(),
            message,
            retryable: false,
            suggestion: String::new(),
            leader: None,
            raw: None,
            rpc_code: 0,
        }
    }
}

const MIN: &str = crate::client::MIN_SERVER_VERSION;

impl fmt::Display for McpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}", self.code, self.message)
    }
}

impl std::error::Error for McpError {}

/// The SDK's one classified error type.
#[derive(Debug)]
pub enum Error {
    /// A structured protocol error (frozen SDK-012 taxonomy).
    Mcp(McpError),
    /// Transport or process failure.
    Io(std::io::Error),
    /// A malformed frame or payload.
    Json(serde_json::Error),
    /// An embedded-mode kernel failure (KError debug form).
    Kernel(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Mcp(e) => write!(f, "aikoql: {e}"),
            Error::Io(e) => write!(f, "aikoql: io: {e}"),
            Error::Json(e) => write!(f, "aikoql: json: {e}"),
            Error::Kernel(e) => write!(f, "aikoql: kernel: {e}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Mcp(e) => Some(e),
            Error::Io(e) => Some(e),
            Error::Json(e) => Some(e),
            Error::Kernel(_) => None,
        }
    }
}

impl From<McpError> for Error {
    fn from(e: McpError) -> Self {
        Error::Mcp(e)
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Error::Json(e)
    }
}
