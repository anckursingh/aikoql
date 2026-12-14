// The §16 pin: the cross-language golden corpus spec exists at
// sdk-fuzz-corpus/corpus.json and this SDK's column holds for every case.
// Removing a case id is a detected coverage loss; a column mismatch is a
// wire-behavior drift (or an undocumented divergence — document it in the
// spec's note and re-stamp). Real primitives run where they exist
// (parseVersion/classifyID/rpcError/streamNotify); the request verdicts
// are restated inline at their client.ts lines.
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { classifyID, decodeSessionIdentity, decodeToolEnvelope, decodeToolsPage, missingTools, parseVersion, parseWire, rpcError, streamNotify } from "../src/client.ts";
import { McpError } from "../src/error.ts";
import { decodeSchemaProfile } from "../src/schema.ts";
import { buildQueryArgs, type QueryParams } from "../src/query.ts";
import { decodeStreamChunk } from "../src/stream.ts";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const CORPUS = path.resolve(__dirname, "..", "..", "..", "..", "sdk-fuzz-corpus", "corpus.json");

const CASE_IDS = [
  "corp-v01", "corp-v02", "corp-v03", "corp-v04", "corp-v05",
  "corp-e01", "corp-e02", "corp-e03", "corp-e04", "corp-e05",
  "corp-r01", "corp-r02", "corp-n01",
  "corp-s01", "corp-s02", "corp-s03",
  "corp-c01", "corp-c02", "corp-c03", "corp-c04",
  "corp-t01", "corp-t02", "corp-t03", "corp-t04", "corp-t05", "corp-t06",
  "corp-t07", "corp-t08", "corp-t09", "corp-t10", "corp-t11", "corp-t12",
  "corp-e06", "corp-k01", "corp-k02", "corp-k03", "corp-k04", "corp-k05",
  "corp-i01", "corp-i02", "corp-i03", "corp-i04",
  "corp-p01", "corp-p02", "corp-p03", "corp-p04", "corp-p05",
  "corp-f01", "corp-f02", "corp-f03",
  "corp-t13", "corp-p06", "corp-p07", "corp-p08", "corp-p09", "corp-p10", "corp-p11",
  "corp-b01", "corp-b02", "corp-b03", "corp-b04", "corp-b05",
  "corp-b06", "corp-b07", "corp-b08", "corp-b09",
  "corp-b10",
  "corp-d01", "corp-d02", "corp-d03", "corp-d04", "corp-d05",
  "corp-d06", "corp-d07", "corp-d08", "corp-d09", "corp-d10",
];;
const SURFACES = ["version", "rpc_error", "response_id", "nonfinite", "notify", "correlation", "tool_envelope", "rpc_codes", "identity", "tools_page", "preflight", "schema_profile", "query_args"];

function load(): { cases: Array<{ id: string; surface: string; input: unknown; expected: Record<string, unknown> }> } {
  let raw: string;
  try {
    raw = readFileSync(CORPUS, "utf8");
  } catch (err) {
    throw new Error(
      `the §16 corpus is absent (${CORPUS}): the D-16 golden-corpus slice is missing — ${String(err)}`,
    );
  }
  return JSON.parse(raw) as never;
}

function classify(surface: string, input: unknown): unknown {
  switch (surface) {
    case "version":
      return parseVersion(input as string);
    case "rpc_error": {
      const frame = parseWire(input as string) as { error?: { code?: unknown; message?: string } };
      // The real error renderer: rpcError + the McpError ctor decoration.
      const e = rpcError(frame.error as { code: unknown; message: string });
      return { code: e.code, message: e.message };
    }
    case "response_id":
    case "nonfinite": {
      // The request loop's verdict, restated (client.ts ~:300-315, want=1):
      // non-numeric ids skip (JSON.parse throws on garbage → skip), and a
      // numeric id goes through classifyID.
      let frame: { id?: unknown };
      try {
        frame = JSON.parse(input as string) as { id?: unknown };
      } catch {
        return "skip";
      }
      const rid = frame.id;
      if (typeof rid !== "number") return "skip";
      return classifyID(1, rid);
    }
    case "notify": {
      // The real primitive: streamNotify (client.ts) — the same verdict
      // the aikoqlStream loop runs; ts yields the raw params object as-is.
      const frame = JSON.parse(input as string) as Record<string, unknown>;
      const p = streamNotify(frame, "s1");
      if (p === null) return { verdict: "skip", pair: null };
      return { verdict: "yield", pair: p };
    }
    case "correlation": {
      const pair = input as { want: number; got: number };
      return classifyID(pair.want, pair.got);
    }
    case "tools_page": {
      try {
        const { tools, next } = decodeToolsPage(JSON.parse(input as string));
        return { names: tools.map((t) => t.name), next, schemas: tools.map((t) => t.inputSchema) };
      } catch (e) {
        if (e instanceof McpError) return "malformed";
        throw e;
      }
    }
    case "preflight": {
      const p = input as { listed: string[]; required: string[] };
      return missingTools(p.listed.map((name) => ({ name, description: "", inputSchema: {} })), p.required);
    }
    case "identity":
      // decodeSessionIdentity (client.ts) — what Client.identity() returns
      return decodeSessionIdentity(JSON.parse(input as string));
    case "rpc_codes": {
      // rpcError (client.ts) — what the request loop throws; a null error is no error
      const frame = parseWire(input as string) as { error?: unknown };
      if (frame.error === undefined || frame.error === null) return "reject";
      const e = rpcError(frame.error);
      return { code: e.code, rpc_code: e.rpcCode };
    }
    case "tool_envelope": {
      // decodeToolEnvelope (client.ts) — the real tools/call decoder; McpError.json is malformed
      try {
        return { verdict: "ok", data: decodeToolEnvelope("t", JSON.parse(input as string)) };
      } catch (e) {
        if (!(e instanceof McpError)) throw e; // a crash, never a verdict
        if (e.code !== "JSON") return { verdict: "error", code: e.code, raw: e.raw };
        return { verdict: "malformed" };
      }
    }
    case "stream_rows": {
      try {
        const ch = decodeStreamChunk(input);
        const out: Record<string, unknown> = {
          stream_id: ch.streamId, chunk: ch.chunk, done: ch.done, rows: ch.results.length,
        };
        if (ch.totalChunks !== undefined) out.total_chunks = ch.totalChunks;
        return out;
      } catch (e) {
        if (!(e instanceof McpError)) throw e; // a crash, never a verdict
        return "error";
      }
    }
    case "query_args": {
      try {
        return buildQueryArgs(input as QueryParams);
      } catch (e) {
        if (!(e instanceof McpError)) throw e; // a crash, never a verdict
        return "error";
      }
    }
    case "schema_profile": {
      // decodeSchemaProfile (schema.ts) — the typed discoverSchema decoder
      try {
        const p = decodeSchemaProfile(input);
        return { types: p.types, type_info: p.typeInfo, total_types: p.totalTypes };
      } catch (e) {
        if (!(e instanceof McpError)) throw e; // a crash, never a verdict
        return "error";
      }
    }
  }
  throw new Error(`unknown surface ${surface}`);
}

test("the §16 corpus pin", () => {
  const spec = load();
  const byId = new Map(spec.cases.map((c) => [c.id, c]));
  for (const id of CASE_IDS) {
    assert.ok(byId.has(id), `case ${id} is gone from the §16 corpus — a removed case is a coverage loss`);
  }
  const haveSurfaces = new Set(spec.cases.map((c) => c.surface));
  for (const s of SURFACES) {
    assert.ok(haveSurfaces.has(s), `surface ${s} has no cases in the §16 corpus`);
  }
  for (const c of spec.cases) {
    assert.ok("typescript" in c.expected, `case ${c.id} has no typescript column in the §16 corpus`);
    const got = classify(c.surface, c.input);
    const want = c.expected.typescript;
    assert.deepEqual(got, want, `case ${c.id} (${c.surface}): typescript column drift — got ${JSON.stringify(got)}, want ${JSON.stringify(want)}`);
  }
});
