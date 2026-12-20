//! Structured Error Codes — MRFC-0040 Agent Experience.
//!
//! Machine-parseable error responses with retry guidance. Every error
//! returned to an agent includes a code, message, retryable flag, and
//! optional suggestion so agents can handle errors programmatically.

use serde_json::{json, Value as J};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorCode {
    AccessDenied,
    VersionConflict,
    NotFound,
    ValidationError,
    RateLimited,
    Timeout,
    Retryable,
    Internal,
    NotAProgram,
    CompileError,
    /// MRFC-0080 R4d — a deposed (fenced) node refused a write.
    NotLeader,
    /// AIKOQL-004: MATCH named a type the caller can see nowhere (set by prefix, never guessed).
    UnknownConcept,
    /// AIKOQL-001: the request is well formed but the state refuses it (a source still mapped, a
    /// name already registered); set by prefix, never guessed.
    FailedPrecondition,
}

/// The message prefix that marks an unknown MATCH type; `classify` matches it exactly.
pub const UNKNOWN_CONCEPT: &str = "UNKNOWN_ONTOLOGY_CONCEPT";
/// The message prefix that marks a refusal by state; `classify` matches it exactly.
pub const FAILED_PRECONDITION: &str = "FAILED_PRECONDITION";

impl ErrorCode {
    pub fn as_str(&self) -> &str {
        match self {
            ErrorCode::AccessDenied => "ACCESS_DENIED",
            ErrorCode::VersionConflict => "VERSION_CONFLICT",
            ErrorCode::NotFound => "NOT_FOUND",
            ErrorCode::ValidationError => "VALIDATION_ERROR",
            ErrorCode::RateLimited => "RATE_LIMITED",
            ErrorCode::Timeout => "TIMEOUT",
            ErrorCode::Retryable => "RETRYABLE",
            ErrorCode::Internal => "INTERNAL",
            ErrorCode::NotAProgram => "NOT_A_PROGRAM",
            ErrorCode::CompileError => "COMPILE_ERROR",
            ErrorCode::NotLeader => "NOT_LEADER",
            ErrorCode::UnknownConcept => UNKNOWN_CONCEPT,
            ErrorCode::FailedPrecondition => FAILED_PRECONDITION,
        }
    }

    pub fn retryable(&self) -> bool {
        matches!(
            self,
            ErrorCode::Timeout
                | ErrorCode::RateLimited
                | ErrorCode::VersionConflict
                | ErrorCode::Retryable
                | ErrorCode::NotLeader
        )
    }

    pub fn suggestion(&self) -> &str {
        match self {
            ErrorCode::AccessDenied => "Request access or use a different subject with appropriate roles",
            ErrorCode::VersionConflict => "Re-read the object to get the latest version, then retry",
            ErrorCode::NotFound => "Verify the KOID exists. Use discover_schema to check available types",
            ErrorCode::ValidationError => "Check the parameter types and required fields. Use tools/list for schemas",
            ErrorCode::RateLimited => "Wait and retry with exponential backoff",
            ErrorCode::Timeout => "The operation timed out. Retry with a smaller batch or narrower query",
            ErrorCode::Retryable => "The knowledge store is still catching up. Retry the query shortly",
            ErrorCode::Internal => "An unexpected error occurred. Report this if it persists",
            ErrorCode::NotAProgram => "The KOID references an object that is not a program. Use list_programs to find valid programs",
            ErrorCode::CompileError => "The aikoql query has a syntax error. Check the query and retry",
            ErrorCode::NotLeader => "This node no longer accepts writes. Retry the write against the leader (`leader`, when known)",
            ErrorCode::UnknownConcept => "Check the type's spelling. Use discover_schema or the ontology to see the types you can query",
            ErrorCode::FailedPrecondition => "Change the state the message names first (remove the mapping, use the update tool), then retry",
        }
    }

    /// AG-05: a short statement of what went wrong — the cause, where
    /// `suggestion()`/`next` is the action. Every tool error carries both.
    pub fn hint(&self) -> &str {
        match self {
            ErrorCode::AccessDenied => "The caller's identity lacks permission for this action",
            ErrorCode::VersionConflict => {
                "The object changed since it was last read (stale expected_version)"
            }
            ErrorCode::NotFound => "No live knowledge object matches this KOID",
            ErrorCode::ValidationError => "Arguments failed validation",
            ErrorCode::RateLimited => "Request rate exceeded the configured limit",
            ErrorCode::Timeout => "The operation did not finish in time",
            ErrorCode::Retryable => "The store is catching up after a recent write",
            ErrorCode::Internal => "The server hit an unexpected condition",
            ErrorCode::NotAProgram => "The KOID is not a deployed program",
            ErrorCode::CompileError => "The aikoql query failed to parse",
            ErrorCode::NotLeader => "This node is fenced; another node leads",
            ErrorCode::UnknownConcept => "No class, schema or readable object has this type",
            ErrorCode::FailedPrecondition => "The current state does not allow this request",
        }
    }

    /// Classify an error message string into an error code.
    pub fn classify(msg: &str) -> Self {
        if msg.starts_with(UNKNOWN_CONCEPT) {
            return ErrorCode::UnknownConcept;
        }
        if msg.starts_with(FAILED_PRECONDITION) {
            return ErrorCode::FailedPrecondition;
        }
        // Compiler diagnostics can quote caller-controlled tokens. Classify their structured
        // diagnostic code before looking for words such as "conflict" or "unauthorized".
        if msg.starts_with("AIKOQL1") {
            return ErrorCode::CompileError;
        }
        let lower = msg.to_lowercase();
        if lower.contains("not leader") {
            ErrorCode::NotLeader
        } else if lower.contains("access denied")
            || lower.contains("access_denied")
            || lower.contains("unauthorized")
            || lower.contains("login required")
        {
            ErrorCode::AccessDenied
        } else if lower.contains("version conflict") || lower.contains("conflict") {
            ErrorCode::VersionConflict
        } else if lower.contains("not_found")
            || lower.contains("not found")
            || lower.contains("notfound")
        {
            ErrorCode::NotFound
        } else if lower.contains("missing") || lower.contains("invalid") || lower.contains("bad") {
            ErrorCode::ValidationError
        } else if lower.starts_with("rate limit")
            || lower.contains("rate limit exceeded")
            || lower.contains("too many requests")
        {
            ErrorCode::RateLimited
        } else if lower.contains("timeout") || lower.contains("timed out") {
            ErrorCode::Timeout
        } else if lower.contains("not a program") {
            ErrorCode::NotAProgram
        } else if lower.contains("compile")
            || lower.contains("parse")
            || lower.contains("syntax")
            // P5-M12 (ND-12): aikoql parser errors format as AIKOQL1xxx
            // ("AIKOQL1010: unexpected ...") — no keyword above matches, so
            // they used to classify INTERNAL. The code table (cl01f) pins
            // them as COMPILE_ERROR.
            || lower.contains("aikoql1")
        {
            ErrorCode::CompileError
        } else if lower.contains("retryable") {
            ErrorCode::Retryable
        } else {
            ErrorCode::Internal
        }
    }
}

/// Wrap a tool result with structured error handling for agents.
pub fn wrap_result(result: Result<J, String>) -> J {
    match result {
        Ok(payload) => json!({"ok": true, "data": payload}),
        Err(msg) => {
            let code = ErrorCode::classify(&msg);
            // AG-05: every tool error carries code + hint (what went wrong)
            // + next (what to do) — agents act on the envelope, never on
            // message text. `suggestion` stays for older clients.
            let mut out = json!({
                "ok": false,
                "error": {
                    "code": code.as_str(),
                    "message": msg,
                    "retryable": code.retryable(),
                    "suggestion": code.suggestion(),
                    "hint": code.hint(),
                    "next": code.suggestion(),
                }
            });
            // R4d: the fence reason carries "(leader=ADDR)" when known
            let hint = msg.split("leader=").nth(1).map(|t| t.trim_end_matches(')'));
            if let (ErrorCode::NotLeader, Some(addr)) = (code, hint) {
                out["error"]["leader"] = json!(addr);
            }
            out
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mcp_call(k: &crate::Kernel, name: &str, args: J) -> J {
        let mut session = crate::session::McpSession {
            agent_id: "fabric-probe".into(),
            roles: vec!["admin".into()],
            trust_mode: crate::session::TrustMode::Tcp,
            ..Default::default()
        };
        let txns: crate::tools::txn::TxnRegistry = Default::default();
        let db = crate::sources::testkit::tmp_db("fabric-errors");
        let out = crate::tool_registry::call_tool(
            k,
            name,
            &args,
            &db.to_string_lossy(),
            &mut session,
            None,
            &txns,
        )
        .unwrap();
        serde_json::from_str(out["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    #[test]
    fn malformed_create_is_a_compile_error_on_the_mcp_tool() {
        let k = crate::sources::testkit::kernel();
        let out = mcp_call(
            &k,
            "aikoql",
            json!({"query": "CREATE District { district_code: 33 }", "subject": "fabric-probe", "roles": ["admin"]}),
        );
        assert_eq!(out["error"]["code"], "COMPILE_ERROR", "{out}");
        assert_eq!(out["error"]["retryable"], false);
    }

    #[test]
    fn caller_words_inside_parser_diagnostics_do_not_change_the_error_code() {
        let k = crate::sources::testkit::kernel();
        for word in ["conflict", "unauthorized", "not found", "too many requests"] {
            let out = mcp_call(
                &k,
                "aikoql",
                json!({"query": format!("MATCH \"{word}\""), "subject": "fabric-probe", "roles": ["admin"]}),
            );
            assert_eq!(out["error"]["code"], "COMPILE_ERROR", "{word}: {out}");
            assert_eq!(out["error"]["retryable"], false, "{word}: {out}");
        }
    }

    #[test]
    fn a_valid_non_document_koid_is_a_validation_error_on_filter_secrets() {
        let k = crate::sources::testkit::kernel();
        let ko = k
            .remember(aikoql_kernel::RememberRequest::create(
                crate::Subject::with_roles("fabric-probe", &["admin"]),
                crate::Metadata {
                    type_name: "Note".into(),
                    tenant: None,
                    schema_version: 1,
                    tags: vec![],
                },
            ))
            .unwrap();
        let out = mcp_call(
            &k,
            "filter_secrets",
            json!({"koid": ko.koid.to_hex(), "subject": "fabric-probe", "roles": ["admin"]}),
        );
        assert_eq!(out["error"]["code"], "VALIDATION_ERROR", "{out}");
        assert_eq!(out["error"]["retryable"], false);
    }

    #[test]
    fn genuine_rate_limits_remain_retryable_and_unknown_faults_remain_internal() {
        let limited = wrap_result(Err("rate limit exceeded (max 30 calls/min)".into()));
        assert_eq!(limited["error"]["code"], "RATE_LIMITED");
        assert_eq!(limited["error"]["retryable"], true);
        let fault = wrap_result(Err("store checksum mismatch".into()));
        assert_eq!(fault["error"]["code"], "INTERNAL");
        assert_eq!(fault["error"]["retryable"], false);
    }

    /// A stale version from a caller who may not read the object carries no version, and is still
    /// a VERSION_CONFLICT to every client.
    #[test]
    fn a_stale_version_without_found_is_still_a_version_conflict() {
        let e = aikoql_kernel::KError::StaleVersion {
            koid: aikoql_kernel::KOID::ZERO,
            expected: 7,
        };
        assert_eq!(
            ErrorCode::classify(&e.to_string()),
            ErrorCode::VersionConflict
        );
    }

    /// MRFC-0080 R4d — a fenced node's write refusal is NOT_LEADER,
    /// retryable against the leader whose client address it carries.
    #[test]
    fn a_fenced_write_is_not_leader_with_the_leader_hint() {
        let msg = "store: aikoql-v2: stale: not leader: deposed by replication term 2 (leader=10.0.0.9:7070)";
        assert_eq!(ErrorCode::classify(msg), ErrorCode::NotLeader);
        let w = wrap_result(Err(msg.to_string()));
        assert_eq!(w["error"]["code"], "NOT_LEADER");
        assert_eq!(w["error"]["retryable"], true);
        assert_eq!(w["error"]["leader"], "10.0.0.9:7070");
        let w = wrap_result(Err("stale: not leader: fenced at replication term 4".into()));
        assert_eq!(w["error"]["code"], "NOT_LEADER");
        assert!(w["error"].get("leader").is_none(), "no hint, no field: {w}");
    }
}
