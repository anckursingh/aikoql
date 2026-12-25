//! MCP tool implementations, one domain per module (R7).
//! Extracted from main.rs. No behavior changes.

pub(crate) mod admin;
pub(crate) mod agent_knowledge;
pub(crate) mod constraints;
pub(crate) mod coordination;
pub(crate) mod deployment;
pub(crate) mod doc_graph;
pub(crate) mod entity_graph;
pub(crate) mod evaluation;
pub(crate) mod facts;
pub(crate) mod governance;
pub(crate) mod ingestion;
pub(crate) mod knowledge;
pub(crate) mod live_query;
pub(crate) mod memory;
pub(crate) mod query;
pub(crate) mod routed_query;
pub(crate) mod txn;

pub(crate) use admin::*;
pub(crate) use agent_knowledge::*;
pub(crate) use constraints::*;
pub(crate) use coordination::*;
pub(crate) use deployment::*;
pub(crate) use evaluation::*;
pub(crate) use facts::*;
pub(crate) use ingestion::*;
pub(crate) use knowledge::*;
pub(crate) use memory::*;
pub(crate) use query::*;
pub(crate) use txn::*;
