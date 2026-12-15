// The SDK error surface: one classified error type (the repo's
// classified-error idiom). Every protocol error keeps the frozen SDK-012
// fields (code/message/retryable/suggestion) — a mapped error never loses
// its code. The server's error taxonomy (MRFC-0040 / SDK-012) is frozen;
// this SDK only constructs the codes it meets on the wire plus its own
// transport folds (IO/JSON).

import { MIN_SERVER_VERSION } from "./client.ts";

// SDK-11: the protocol/errors.json taxonomy plus the SDK-local codes,
// each exported as a constant matching its string exactly. Branch on
// these, never on message text.
export const ErrorCodes = {
  AuthenticationFailed: "AUTHENTICATION_FAILED",
  AuthorizationFailed: "AUTHORIZATION_FAILED",
  NotFound: "NOT_FOUND",
  InvalidArgument: "INVALID_ARGUMENT",
  InvalidQuery: "INVALID_QUERY",
  Conflict: "CONFLICT",
  VersionMismatch: "VERSION_MISMATCH",
  Timeout: "TIMEOUT",
  Cancelled: "CANCELLED",
  ResourceExhausted: "RESOURCE_EXHAUSTED",
  Unavailable: "UNAVAILABLE",
  Internal: "INTERNAL",
  ProtocolError: "PROTOCOL_ERROR",
  DataCorruption: "DATA_CORRUPTION",
  UnknownOntologyConcept: "UNKNOWN_ONTOLOGY_CONCEPT",
  UnknownTool: "UNKNOWN_TOOL",
  AccessDenied: "ACCESS_DENIED",
  ValidationError: "VALIDATION_ERROR",
  VersionConflict: "VERSION_CONFLICT",
  RateLimited: "RATE_LIMITED",
  Retryable: "RETRYABLE",
  NotLeader: "NOT_LEADER",
  CompileError: "COMPILE_ERROR",
  NotAProgram: "NOT_A_PROGRAM",
  FrameTooLarge: "FRAME_TOO_LARGE",
} as const;

/**
 * A structured error from the MCP server: the tool-level ok/error envelope
 * and RPC-level failures both carry it. Transport failures fold into the
 * nearest code ("IO" for a dead connection, "JSON" for a malformed frame)
 * so callers always match on `code`.
 */
export class McpError extends Error {
  code: string;
  retryable: boolean;
  suggestion: string;
  /** The leader's client address on a NOT_LEADER refusal (MRFC-0080 R4d). */
  leader?: string;
  /** SDK-11: the JSON-RPC error number of a protocol-level refusal; 0 for a tool failure. */
  rpcCode = 0;
  /** The failed tool's answer text exactly as the server sent it (SDK-03): the result's first text
   * block, "" when there is none; undefined for an error that is not a tool failure. */
  raw?: string;

  constructor(code: string, message: string, retryable = false, suggestion = "", leader?: string) {
    super(`[${code}] ${message}`);
    this.name = "McpError";
    this.code = code;
    this.retryable = retryable;
    this.suggestion = suggestion;
    if (leader !== undefined) this.leader = leader;
  }

  /** The frozen TIMEOUT (retryable): a deadline elapsed before a response. */
  static deadline(): McpError {
    return new McpError(
      ErrorCodes.Timeout,
      "no response within the deadline",
      true,
      "Retry with backoff; the request may have committed.",
    );
  }

  /** A call on a closed client fails observably (§7 principle 11): a dead
   * connection never deadlocks the caller, and a fresh dial recovers it. */
  static unavailable(): McpError {
    return new McpError(
      ErrorCodes.Unavailable,
      "the client is closed",
      false,
      "Connect again.",
    );
  }

  static protocolError(requestId: number, responseId: number): McpError {
    return new McpError(
      ErrorCodes.ProtocolError,
      `response id ${responseId} does not match request ${requestId}`,
      false,
      "Check SDK/server version pairing.",
    );
  }

  static versionMismatch(server: string): McpError {
    return new McpError(
      ErrorCodes.VersionMismatch,
      `server version ${JSON.stringify(server)} is older than the SDK minimum ${MIN_SERVER_VERSION}`,
      false,
      "Upgrade the aikoql server to a supported version",
    );
  }

  static invalidArgument(message: string): McpError {
    return new McpError(ErrorCodes.InvalidArgument, message, false, "");
  }

  /** A transport failure, folded to the "IO" code. */
  static io(message: string): McpError {
    return new McpError("IO", message, false, "");
  }

  /** A malformed frame or payload, folded to the "JSON" code. */
  static json(message: string): McpError {
    return new McpError("JSON", message, false, "");
  }

  /** §19: an over-cap frame tripped the 1 MiB cap mid-accumulation — the
   * stream is desynced, the transport is poisoned. */
  static frameTooLarge(): McpError {
    return new McpError(
      ErrorCodes.FrameTooLarge,
      "response frame exceeds the 1 MiB cap",
      false,
      "The server sent an over-cap frame; reconnect.",
    );
  }
}
