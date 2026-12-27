//! The Rust SDK for Aikoql — the reference implementation of the canonical
//! Database API (D-12, docs/DATABASE-API.md): a remote MCP client plus
//! embedded in-process mode (§25). The wire layer mirrors the Go SDK
//! (newline JSON-RPC, id correlation, the tools/call envelope); embedded
//! mode wraps aikoql-kernel directly. The D-15 native protocol replacement
//! changes only `client` — the canonical API does not change.

pub mod client;
pub mod embedded;
pub mod error;
/// The shared pure wire logic + the eight §15 fuzz checks (doc(hidden): the
/// out-of-workspace fuzz crate is the consumer).
#[doc(hidden)]
pub mod fuzz;
pub mod guard;
pub mod niches;
pub mod tools;
pub mod tx;

pub use aikoql_ocr as ocr;
pub use client::{Client, SessionParams, Tls, MIN_SERVER_VERSION};
pub use embedded::{ContradictionRecord, Embedded, EmbeddedCipher};
pub use error::{codes, Error, McpError};
pub use fuzz::{SessionIdentity, SourceParams, ToolInfo};
pub use guard::{extract_invariants_from_markdown, offline_embedding, GuardStore, InvariantDraft};
pub use niches::{ComplianceVault, ContractGraph, DecisionMemory, ResearchTracker};
pub use tools::{
    decode_schema_profile, decode_stream_chunk, query_args, FindSimilarParams, KnowledgeObject,
    Metrics, QueryMode, QueryParams, RelationshipInput, RememberParams, Remembered, SchemaProfile,
    SchemaTypeInfo, ScoredKO, StreamChunk, StreamRow,
};
pub use tx::{CommitResult, StagedOp, Tx};

use std::future::Future;
use std::time::Duration;

/// Runs `fut` under a response deadline: elapsed → the frozen retryable
/// TIMEOUT. A late response afterwards is harmless — id correlation skips
/// it on the next call (self-healing).
pub async fn with_deadline<F, T>(d: Duration, fut: F) -> Result<T, Error>
where
    F: Future<Output = Result<T, Error>>,
{
    match tokio::time::timeout(d, fut).await {
        Ok(res) => res,
        Err(_) => Err(Error::Mcp(McpError::deadline())),
    }
}
