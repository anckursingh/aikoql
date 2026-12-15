// SDK-10: the structured stream row decoder and framing. The head result
// and every notify params share the shape {stream_id, chunk, done?,
// total_chunks?, results}; malformed throws PROTOCOL_ERROR, never
// skipped.

import { McpError } from "./error.ts";

/** One decoded row with its position (chunk order, then row order). */
export interface StreamRow {
  chunk: number;
  index: number;
  row: unknown;
}

/** One decoded stream frame. */
export class StreamChunk {
  streamId: string;
  chunk: number;
  done: boolean;
  totalChunks?: number;
  results: unknown[];

  constructor(
    streamId: string,
    chunk: number,
    done: boolean,
    totalChunks: number | undefined,
    results: unknown[],
  ) {
    this.streamId = streamId;
    this.chunk = chunk;
    this.done = done;
    this.totalChunks = totalChunks;
    this.results = results;
  }
}

function malformedStream(field: string): McpError {
  return new McpError("PROTOCOL_ERROR", `aikoql: stream frame ${field}`);
}

/** Decodes one head/notify frame strictly (SDK-10). */
export function decodeStreamChunk(payload: unknown): StreamChunk {
  if (payload === null || typeof payload !== "object" || Array.isArray(payload)) {
    throw malformedStream("is not an object");
  }
  const doc = payload as Record<string, unknown>;
  if (typeof doc.stream_id !== "string" || doc.stream_id === "") {
    throw malformedStream("stream_id is not a non-empty string");
  }
  if (typeof doc.chunk !== "number" || !Number.isInteger(doc.chunk) ||
      !Number.isSafeInteger(doc.chunk) || doc.chunk < 0) {
    throw malformedStream("chunk is not a non-negative integer");
  }
  if (!("results" in doc)) throw malformedStream("has no results");
  if (!Array.isArray(doc.results)) throw malformedStream("results is not an array");
  let done = false;
  if ("done" in doc && doc.done !== undefined) {
    if (typeof doc.done !== "boolean") throw malformedStream("done is not a boolean");
    done = doc.done;
  }
  let totalChunks: number | undefined;
  if ("total_chunks" in doc && doc.total_chunks !== undefined) {
    const tt = doc.total_chunks;
    if (typeof tt !== "number" || !Number.isInteger(tt) ||
        !Number.isSafeInteger(tt) || tt < 0) {
      throw malformedStream("total_chunks is not a non-negative integer");
    }
    totalChunks = tt;
  }
  return new StreamChunk(doc.stream_id, doc.chunk, done, totalChunks, doc.results);
}
