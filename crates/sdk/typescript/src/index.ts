// The TypeScript SDK for Aikoql (D-13): a remote MCP client — the
// canonical Database API (docs/DATABASE-API.md) over the MCP wire, mirror
// of the Rust reference (crates/sdk/rust). Node-first: the browser
// transport is a Transport-implementation swap (§25 "where applicable");
// no embedded mode (the kernel is Rust-only).

export { Client, MIN_SERVER_VERSION, withDeadline, type SessionIdentity, type ToolInfo } from "./client.ts";
export { ErrorCodes, McpError } from "./error.ts";
export { decodeSchemaProfile, SchemaProfile, type SchemaTypeInfo } from "./schema.ts";
export { buildQueryArgs, QueryMode, type QueryParams } from "./query.ts";
export { decodeStreamChunk, StreamChunk, type StreamRow } from "./stream.ts";
export { TcpTransport, type Transport } from "./tcp.ts";
export { Pool, PooledConn, type PoolConfig, type PoolStats } from "./pool.ts";
export { Tx, type StagedOp, type CommitResult } from "./tx.ts";
export { createAikoqlTools } from "./vercel-ai.ts";
export type {
  FindSimilarParams,
  KnowledgeObject,
  Metrics,
  RememberParams,
  Remembered,
  ScoredKO,
  SessionParams,
} from "./tools.ts";
