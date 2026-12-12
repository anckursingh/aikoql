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
import { classifyID, decodeSessionIdentity, decodeToolEnvelope, decodeToolsPage, missingTools, parseVersion, rpcError, sourceArgs, streamNotify } from "../src/client.ts";
import { McpError } from "../src/error.ts";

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
  "corp-t14",
  "corp-g01", "corp-g02", "corp-g03", "corp-g04", "corp-g05", "corp-g06", "corp-g07", "corp-g08", "corp-g09", "corp-g10", "corp-g11", "corp-g12", "corp-g13", "corp-g14", "corp-g15", "corp-g16", "corp-g17", "corp-g18", "corp-g19",
];
const SURFACES = ["version", "rpc_error", "response_id", "nonfinite", "notify", "correlation", "tool_envelope", "rpc_codes", "identity", "tools_page", "preflight", "source_args"];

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
      const frame = JSON.parse(input as string) as { error?: { code?: unknown; message?: string } };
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
    case "source_args": {
      // sourceArgs (client.ts) — what the typed source* methods send
      const p = input as { op: string; fields: Record<string, unknown> };
      try {
        const [tool, args] = sourceArgs(p.op, p.fields);
        return { tool, arguments: args };
      } catch (e) {
        if (e instanceof McpError) return { error: e.code };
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
      // rpcError (client.ts) — what the request loop throws
      const frame = JSON.parse(input as string) as { error: { code?: unknown; message?: string } };
      const e = rpcError(frame.error);
      return { code: e.code, rpc_code: e.rpcCode };
    }
    case "tool_envelope": {
      // decodeToolEnvelope (client.ts) — the real tools/call decoder; McpError.json is malformed
      try {
        return { verdict: "ok", data: decodeToolEnvelope("t", JSON.parse(input as string)) };
      } catch (e) {
        if (e instanceof McpError && e.code !== "JSON") return { verdict: "error", code: e.code };
        return { verdict: "malformed" };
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

test("sourceArgs seeded fuzz: a refusal never repeats the connection; a call sends only a reference (AIKOQL-001)", () => {
  let seed = 1;
  const next = () => (seed = (seed * 1103515245 + 12345) % 2147483648);
  const pick = <T,>(xs: T[]): T => xs[next() % xs.length]!;
  const ops = ["register", "update", "remove", "list", "drop", ""];
  const conns = ["", "env:X", "file:/s/x", "postgres://u:SECRETCANARY@h/x", "password=SECRETCANARY", " env:X", "ENV:X", "env:", "SECRETCANARY", undefined];
  for (let i = 0; i < 5000; i++) {
    const op = pick(ops);
    const p: Record<string, unknown> = { name: pick(["", "crm", undefined]), kind: pick(["", "sqlite"]), connection: pick(conns), tenant: pick([undefined, "acme"]) };
    if (next() % 3 === 0) p.options = { [pick(["sample_limit", "connection", "name", "x"])]: next() % 9 };
    let out: [string, Record<string, unknown>];
    try {
      out = sourceArgs(op, p);
    } catch (e) {
      assert.ok(e instanceof McpError && e.code === "INVALID_ARGUMENT" && !e.message.includes("SECRETCANARY"), `${op} ${JSON.stringify(p)}`);
      continue;
    }
    assert.equal(out[0], `source_${op}`);
    const c = out[1].connection;
    assert.ok(c === undefined || (typeof c === "string" && (c.startsWith("env:") || c.startsWith("file:"))), String(c));
  }
});
