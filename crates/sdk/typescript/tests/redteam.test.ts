// PR 14 red-team attacks (SDK-01/04/05/06/09/10/11).
// These assert the shared contracts in docs/DATABASE-API.md,
// docs/version-compatibility.md and docs/error-codes.md. A failing test
// records a defect with the observed behavior in its message; nothing is
// fixed here.

import assert from "node:assert/strict";
import fs from "node:fs";
import net from "node:net";
import path from "node:path";
import { test, type TestContext } from "node:test";
import {
  Client,
  ErrorCodes,
  McpError,
  Pool,
  QueryMode,
  decodeSchemaProfile,
  decodeStreamChunk,
} from "../src/index.ts";
import { decodeToolEnvelope, rpcError } from "../src/client.ts";

type Act = { data: string | Buffer; delay?: number } | "close";

function sleep(ms: number): Promise<void> {
  return new Promise((r) => setTimeout(r, ms));
}

function line(obj: unknown): Act {
  return { data: JSON.stringify(obj) + "\n" };
}

/** One-connection scripted server; respond(req) returns raw writes. The
 * connection is held open after the actions unless an action is "close". */
function wire(t: TestContext, respond: (req: Record<string, any>) => Act[]): Promise<string> {
  return new Promise((resolve) => {
    const sockets: net.Socket[] = [];
    const server = net.createServer((socket) => {
      sockets.push(socket);
      let buf = "";
      let chain: Promise<void> = Promise.resolve();
      socket.on("data", (chunk: Buffer) => {
        buf += chunk.toString("utf8");
        let idx: number;
        while ((idx = buf.indexOf("\n")) >= 0) {
          const text = buf.slice(0, idx);
          buf = buf.slice(idx + 1);
          const req = JSON.parse(text) as Record<string, any>;
          chain = chain.then(async () => {
            for (const act of respond(req)) {
              if (act === "close") {
                socket.destroy();
                return;
              }
              if (act.delay) await sleep(act.delay);
              socket.write(act.data);
            }
          });
        }
      });
      socket.on("error", () => {});
    });
    t.after(() => {
      for (const s of sockets) s.destroy();
      server.close();
    });
    server.listen(0, "127.0.0.1", () => {
      resolve(`127.0.0.1:${(server.address() as net.AddressInfo).port}`);
    });
  });
}

function initAct(req: Record<string, any>): Act {
  return line({ jsonrpc: "2.0", id: req["id"], result: { serverInfo: { version: "0.5.2" } } });
}

function toolSuccess(req: Record<string, any>, data: unknown): Act {
  const text = JSON.stringify(data);
  return line({
    jsonrpc: "2.0",
    id: req["id"],
    result: { content: [{ type: "text", text }], isError: false },
  });
}

const VALID_SCHEMA = {
  name: "aikoql",
  description: "query",
  inputSchema: {
    type: "object",
    properties: {
      query: { type: "string" },
      mode: { type: "string", enum: ["semantic", "raw"] },
      explain: { type: "boolean" },
    },
  },
};

async function dialInit(t: TestContext, addr: string): Promise<Client> {
  const c = (await Client.dial(addr)).withToken("s3cret");
  t.after(() => void c.close().catch(() => {}));
  await c.initialize();
  return c;
}

async function runQueryCase(
  t: TestContext,
  schema: any,
  p: any,
  toolsError?: unknown,
): Promise<{ exc: any; methods: string[] }> {
  const methods: string[] = [];
  const addr = await wire(t, (req) => {
    const m = req["method"] as string;
    methods.push(m);
    if (m === "initialize") return [initAct(req)];
    if (m === "tools/list") {
      if (toolsError !== undefined) {
        return [line({ jsonrpc: "2.0", id: req["id"], error: toolsError })];
      }
      const tools = schema === null ? [] : [schema];
      return [line({ jsonrpc: "2.0", id: req["id"], result: { tools } })];
    }
    return [toolSuccess(req, { results: [] })];
  });
  const c = await dialInit(t, addr);
  let exc: any = null;
  try {
    await c.query(p);
  } catch (e) {
    exc = e;
  }
  return { exc, methods: methods.filter((m) => m !== "initialize") };
}

async function runRowsCase(
  t: TestContext,
  p: any,
  streamRespond?: (req: Record<string, any>) => Act[],
  schema: any = VALID_SCHEMA,
  timeoutMs = 1200,
): Promise<{ rows: any[]; exc: any; methods: string[]; requests: Record<string, any>[] }> {
  const methods: string[] = [];
  const requests: Record<string, any>[] = [];
  const addr = await wire(t, (req) => {
    const m = req["method"] as string;
    methods.push(m);
    requests.push(req);
    if (m === "initialize") return [initAct(req)];
    if (m === "tools/list") {
      const tools = schema === null ? [] : [schema];
      return [line({ jsonrpc: "2.0", id: req["id"], result: { tools } })];
    }
    if (m === "aikoql/stream") {
      if (streamRespond) return streamRespond(req);
      return [line({
        jsonrpc: "2.0",
        id: req["id"],
        result: { stream_id: "s", chunk: 0, total_chunks: 0, results: [] },
      })];
    }
    return [toolSuccess(req, { results: [] })];
  });
  const c = await dialInit(t, addr);
  const ctrl = new AbortController();
  const timer = setTimeout(() => ctrl.abort(), timeoutMs);
  const rows: any[] = [];
  let exc: any = null;
  try {
    for await (const row of c.queryRows(p, { signal: ctrl.signal })) rows.push(row);
  } catch (e) {
    exc = e;
  } finally {
    clearTimeout(timer);
  }
  return { rows, exc, methods: methods.filter((m) => m !== "initialize"), requests };
}

// ---- Surface 1: pool constructor --------------------------------------

test("redteam: Pool validates unusable configs", () => {
  const validFactory = async () => {
    throw new Error("a validated constructor must not dial");
  };
  const bad: unknown[] = [
    undefined,
    null,
    {},
    { factory: null },
    { factory: 42 },
    { factory: "nope" },
    { factory: validFactory, maxConns: 0 },
    { factory: validFactory, maxConns: -3 },
    { factory: validFactory, maxConns: 1.5 },
    { factory: validFactory, maxConns: Number.NaN },
    { factory: validFactory, maxConns: Number.POSITIVE_INFINITY },
    { factory: validFactory, minIdle: -1 },
    { factory: validFactory, minIdle: 1.5 },
    { factory: validFactory, minIdle: Number.NaN },
    { factory: validFactory, maxConns: 2, minIdle: 3 },
    { factory: validFactory, acquireTimeoutMs: -1 },
    { factory: validFactory, idleTimeoutMs: Number.NaN },
    { factory: validFactory, maxLifetimeMs: Number.POSITIVE_INFINITY },
    { factory: validFactory, healthCheckIntervalMs: "1" },
  ];
  for (const cfg of bad) {
    assert.throws(
      () => new Pool(cfg as any),
      (err: unknown) => err instanceof McpError && err.code === "INVALID_ARGUMENT",
      `config ${JSON.stringify(cfg)} must throw McpError INVALID_ARGUMENT`,
    );
  }
  const p = new Pool({ factory: validFactory });
  assert.deepEqual(p.stats(), { total: 0, idle: 0 });
  void p.close();
});

// ---- Surface 2: typed query -------------------------------------------

test("redteam: query validates before probing", async (t) => {
  const cases: Array<[string, any]> = [
    ["empty query with mode", { query: "", mode: QueryMode.Raw }],
    ["empty query with explain", { query: "", explain: true }],
    ["invalid mode string", { query: "q", mode: "SEMANTIC" }],
    ["invalid mode number", { query: "q", mode: 1 }],
    ["non-object params with mode", { query: "q", params: "bad", mode: QueryMode.Raw }],
    ["non-bool explain with mode", { query: "q", mode: QueryMode.Raw, explain: "yes" }],
    ["non-string query with mode", { query: 123, mode: QueryMode.Raw }],
  ];
  const failures: string[] = [];
  for (const [name, p] of cases) {
    const { exc, methods } = await runQueryCase(t, VALID_SCHEMA, p);
    if (!(exc instanceof McpError && exc.code === "INVALID_ARGUMENT")) {
      failures.push(`${name}: want McpError INVALID_ARGUMENT, got ${exc} ; wire=${JSON.stringify(methods)}`);
    } else if (methods.length > 0) {
      failures.push(`${name}: invalid args made wire calls ${JSON.stringify(methods)}`);
    }
  }
  const oldSchema = {
    name: "aikoql",
    description: "query",
    inputSchema: { type: "object", properties: { query: { type: "string" } } },
  };
  const { exc, methods } = await runQueryCase(t, oldSchema, { query: "", mode: QueryMode.Raw });
  if (!(exc instanceof McpError && exc.code === "INVALID_ARGUMENT")) {
    failures.push(`old server empty query+mode: want INVALID_ARGUMENT before probe, got ${exc}; wire=${JSON.stringify(methods)}`);
  }
  // non-bool explain alone does not trigger a probe and should be INVALID_ARGUMENT
  const plain = await runQueryCase(t, VALID_SCHEMA, { query: "q", explain: "yes" });
  assert.ok(plain.exc instanceof McpError && plain.exc.code === "INVALID_ARGUMENT", `plain explain: ${plain.exc}`);
  assert.deepEqual(plain.methods, [], `plain explain wire: ${JSON.stringify(plain.methods)}`);
  assert.ok(failures.length === 0, failures.join("\n"));
});

test("redteam: query rejects null/non-object arguments with INVALID_ARGUMENT", async (t) => {
  const failures: string[] = [];
  const cases: Array<[string, (c: Client) => Promise<unknown>, any]> = [
    ["query(null)", (c) => c.query(null as any), { schema: VALID_SCHEMA }],
    ["queryRows(null)", async (c) => {
      for await (const _ of c.queryRows(null as any)) { /* consume */ }
    }, { schema: VALID_SCHEMA }],
  ];
  for (const [name, fn] of cases) {
    const addr = await wire(t, (req) => {
      if (req["method"] === "initialize") return [initAct(req)];
      return [toolSuccess(req, { results: [] })];
    });
    const c = await dialInit(t, addr);
    let exc: any = null;
    try {
      await fn(c);
    } catch (e) {
      exc = e;
    }
    if (!(exc instanceof McpError && exc.code === "INVALID_ARGUMENT")) {
      failures.push(`${name}: want McpError INVALID_ARGUMENT, got ${exc?.constructor?.name ?? exc}: ${exc}`);
    }
  }
  const good = await runQueryCase(t, VALID_SCHEMA, { query: "q", params: null });
  assert.ok(good.exc instanceof McpError && good.exc.code === "INVALID_ARGUMENT", `params null: ${good.exc}`);
  assert.deepEqual(good.methods, [], `params null wire: ${JSON.stringify(good.methods)}`);
  assert.ok(failures.length === 0, failures.join("\n"));
});

test("redteam: query option schema is checked strictly", async (t) => {
  const schemaOf = (props: unknown) => ({
    name: "aikoql", description: "query", inputSchema: { type: "object", properties: props },
  });
  const cases: Array<[string, any, any]> = [
    ["mode property without enum", schemaOf({ query: { type: "string" }, mode: { type: "string" } }),
      { query: "q", mode: QueryMode.Raw }],
    ["mode enum excludes raw", schemaOf({ query: { type: "string" }, mode: { type: "string", enum: ["semantic"] } }),
      { query: "q", mode: QueryMode.Raw }],
    ["explain property not boolean schema", schemaOf({ query: { type: "string" }, explain: { type: "string" } }),
      { query: "q", explain: true }],
    ["explain property null", schemaOf({ query: { type: "string" }, explain: null }),
      { query: "q", explain: true }],
    ["properties non-object with explain", schemaOf("nope"), { query: "q", explain: true }],
    ["mode property null", schemaOf({ query: { type: "string" }, mode: null }),
      { query: "q", mode: QueryMode.Raw }],
  ];
  const failures: string[] = [];
  for (const [name, sch, p] of cases) {
    const { exc, methods } = await runQueryCase(t, sch, p);
    if (!(exc instanceof McpError && exc.code === "VERSION_MISMATCH")) {
      failures.push(`${name}: want VERSION_MISMATCH, got ${exc?.constructor?.name ?? "ok"}: ${exc}; wire=${JSON.stringify(methods)}`);
    } else if (methods.includes("tools/call")) {
      failures.push(`${name}: aikoql called despite refusal: ${JSON.stringify(methods)}`);
    }
  }
  const absent = await runQueryCase(t, null, { query: "q", mode: QueryMode.Raw });
  if (!(absent.exc instanceof McpError && absent.exc.code === "VERSION_MISMATCH") ||
      absent.methods.includes("tools/call")) {
    failures.push(`aikoql tool absent: got ${absent.exc}; wire=${JSON.stringify(absent.methods)}`);
  }
  const noList = await runQueryCase(t, VALID_SCHEMA, { query: "q", mode: QueryMode.Raw },
    { code: -32601, message: "method not found" });
  if (!(noList.exc instanceof McpError && noList.exc.code === "VERSION_MISMATCH") ||
      noList.methods.includes("tools/call")) {
    failures.push(`tools/list -32601: got ${noList.exc}; wire=${JSON.stringify(noList.methods)}`);
  }
  assert.ok(failures.length === 0, failures.join("\n"));
});

test("redteam: plain query never probes and the probe is cached per client", async (t) => {
  const methods: string[] = [];
  const addr = await wire(t, (req) => {
    const m = req["method"] as string;
    methods.push(m);
    if (m === "initialize") return [initAct(req)];
    if (m === "tools/list") {
      return [line({ jsonrpc: "2.0", id: req["id"], result: { tools: [VALID_SCHEMA] } })];
    }
    return [toolSuccess(req, { results: [] })];
  });
  const c = await dialInit(t, addr);
  await c.query({ query: "q" });
  assert.equal(methods.filter((m) => m === "tools/list").length, 0, JSON.stringify(methods));
  await c.query({ query: "q", mode: QueryMode.Raw });
  await c.query({ query: "q", explain: true });
  assert.equal(methods.filter((m) => m === "tools/list").length, 1, JSON.stringify(methods));
  assert.equal(methods.filter((m) => m === "tools/call").length, 3, JSON.stringify(methods));
});

test("redteam: tenant/roles/agent_id are not representable in query args", async (t) => {
  let captured: Record<string, unknown> = {};
  const addr = await wire(t, (req) => {
    if (req["method"] === "initialize") return [initAct(req)];
    captured = (req["params"]?.arguments ?? {}) as Record<string, unknown>;
    return [toolSuccess(req, { results: [] })];
  });
  const c = await dialInit(t, addr);
  await c.query({
    query: "q", params: { who: "ada" }, subject: "alice",
    tenant: "evil", roles: ["admin"], agent_id: "spoof",
  } as any);
  for (const forbidden of ["tenant", "roles", "agent_id"]) {
    assert.ok(!(forbidden in captured), `forbidden field ${forbidden} sent: ${JSON.stringify(captured)}`);
  }
  assert.deepEqual(captured, { query: "q", params: { who: "ada" }, subject: "alice" });
});

// ---- Surface 3: queryRows ---------------------------------------------

test("redteam: queryRows validates QueryParams client-side before any wire call", async (t) => {
  const cases: Array<[string, any]> = [
    ["missing query", {}],
    ["empty query", { query: "" }],
    ["non-bool explain string", { query: "q", explain: "yes" }],
    ["non-bool explain number", { query: "q", explain: 1 }],
    ["wrong-typed subject", { query: "q", subject: 5 }],
    ["non-object params", { query: "q", params: "bad" }],
    ["explain true", { query: "q", explain: true }],
  ];
  const failures: string[] = [];
  for (const [name, p] of cases) {
    const { exc, methods, requests } = await runRowsCase(t, p);
    if (!(exc instanceof McpError && exc.code === "INVALID_ARGUMENT")) {
      failures.push(`${name}: want McpError INVALID_ARGUMENT, got ${exc} ; wire=${JSON.stringify(methods)} params=${JSON.stringify(requests.map((r) => r["params"]))}`);
    } else if (methods.length > 0) {
      failures.push(`${name}: invalid args made wire calls ${JSON.stringify(methods)}`);
    }
  }
  assert.ok(failures.length === 0, failures.join("\n"));
});

test("redteam: queryRows forwards mode and params to aikoql/stream", async (t) => {
  let streamParams: Record<string, unknown> = {};
  const { exc, methods } = await runRowsCase(
    t,
    { query: "q", params: { who: "ada" }, subject: "alice", mode: QueryMode.Raw },
    (req) => {
      streamParams = (req["params"] ?? {}) as Record<string, unknown>;
      return [line({
        jsonrpc: "2.0", id: req["id"],
        result: { stream_id: "s", chunk: 0, total_chunks: 0, results: [] },
      })];
    },
  );
  assert.equal(exc, null, String(exc));
  assert.equal(methods.filter((m) => m === "tools/list").length, 1, JSON.stringify(methods));
  assert.equal(streamParams["mode"], "raw", `mode dropped: ${JSON.stringify(streamParams)}`);
  assert.deepEqual(streamParams["params"], { who: "ada" }, `params dropped: ${JSON.stringify(streamParams)}`);
  assert.equal(streamParams["subject"], "alice", JSON.stringify(streamParams));
});

test("redteam: decodeStreamChunk rejects malformed frames strictly", () => {
  const ch = decodeStreamChunk({
    stream_id: "s", chunk: 0, total_chunks: 2, results: [{ a: 1 }], future: 1,
  });
  assert.equal(ch.chunk, 0);
  assert.deepEqual(ch.results, [{ a: 1 }]);
  const bad: unknown[] = [
    null, [], "x", 123,
    { chunk: 0, total_chunks: 1, results: [] },
    { stream_id: "", chunk: 0, total_chunks: 1, results: [] },
    { stream_id: 5, chunk: 0, total_chunks: 1, results: [] },
    { stream_id: "s", chunk: "0", total_chunks: 1, results: [] },
    { stream_id: "s", chunk: -1, total_chunks: 1, results: [] },
    { stream_id: "s", chunk: 1.5, total_chunks: 1, results: [] },
    { stream_id: "s", chunk: null, total_chunks: 1, results: [] },
    { stream_id: "s", chunk: 0, total_chunks: 1, results: null },
    { stream_id: "s", chunk: 0, total_chunks: 1, results: "x" },
    { stream_id: "s", chunk: 0, total_chunks: 1, results: {} },
    { stream_id: "s", chunk: 0, done: "yes", results: [] },
    { stream_id: "s", chunk: 0, done: 1, results: [] },
    { stream_id: "s", chunk: 0, done: null, results: [] },
    { stream_id: "s", chunk: 0, total_chunks: -1, results: [] },
    { stream_id: "s", chunk: 0, total_chunks: "2", results: [] },
    { stream_id: "s", chunk: 0, total_chunks: 1.5, results: [] },
    { stream_id: "s", chunk: 0, total_chunks: null, results: [] },
  ];
  for (const payload of bad) {
    assert.throws(
      () => decodeStreamChunk(payload),
      (err: unknown) => err instanceof McpError && err.code === "PROTOCOL_ERROR",
      `malformed stream frame must be PROTOCOL_ERROR: ${JSON.stringify(payload)}`,
    );
  }
});

test("redteam: decodeSchemaProfile is strict and keeps raw", () => {
  const raw = {
    types: ["t"], type_info: { t: { count: 2, future: 1 } }, total_types: 1, future: true,
  };
  const p = decodeSchemaProfile(raw);
  assert.deepEqual(p.types, ["t"]);
  assert.equal(p.typeInfo["t"]!.count, 2);
  assert.equal(p.totalTypes, 1);
  assert.equal(p.raw, raw);
  assert.equal((p.raw as any).future, true);
  const bad: unknown[] = [
    null, [], "x", 123, {},
    { types: null }, { types: "t" }, { types: [1] }, { types: [null] },
    { types: ["t"], type_info: null },
    { types: ["t"], type_info: [] },
    { types: ["t"], type_info: { t: null } },
    { types: ["t"], type_info: { t: { count: "5" } } },
    { types: ["t"], type_info: { t: { count: 1.5 } } },
    { types: ["t"], type_info: { t: { count: -1 } } },
    { types: ["t"], type_info: { t: { count: null } } },
    { types: ["t"], type_info: { t: { count: true } } },
    { types: ["t"], type_info: { t: {} } },
    { types: ["t"], total_types: "5" },
    { types: ["t"], total_types: null },
    { types: ["t"], total_types: 1.5 },
    { types: ["t"], total_types: -1 },
    { types: ["t"], total_types: true },
  ];
  for (const payload of bad) {
    assert.throws(
      () => decodeSchemaProfile(payload),
      (err: unknown) => err instanceof McpError && err.code === "INTERNAL",
      `malformed schema payload must be rejected: ${JSON.stringify(payload)}`,
    );
  }
});

function headResult(req: Record<string, any>, result: unknown): Act {
  return line({ jsonrpc: "2.0", id: req["id"], result });
}

function notify(params: unknown): Act {
  return line({ jsonrpc: "2.0", method: "notifications/notify", params });
}

test("redteam: split and coalesced stream frames decode correctly", async (t) => {
  const { rows, exc } = await runRowsCase(t, { query: "q" }, (req) => {
    const h = JSON.stringify({
      jsonrpc: "2.0", id: req["id"],
      result: { stream_id: "s", chunk: 0, total_chunks: 2, results: [{ a: 1 }] },
    }) + "\n";
    const n = JSON.stringify({
      jsonrpc: "2.0", method: "notifications/notify",
      params: { stream_id: "s", chunk: 1, done: true, results: [{ b: 2 }] },
    }) + "\n";
    return [
      { data: h.slice(0, 15) },
      { data: h.slice(15) + n.slice(0, 4), delay: 20 },
      { data: n.slice(4), delay: 20 },
    ];
  });
  assert.equal(exc, null, String(exc));
  assert.deepEqual(rows, [
    { chunk: 0, index: 0, row: { a: 1 } },
    { chunk: 1, index: 0, row: { b: 2 } },
  ]);
});

test("redteam: empty stream ends immediately", async (t) => {
  const { rows, exc } = await runRowsCase(t, { query: "q" }, (req) => [
    headResult(req, { stream_id: "s", chunk: 0, total_chunks: 0, results: [] }),
  ]);
  assert.equal(exc, null, String(exc));
  assert.deepEqual(rows, []);
});

test("redteam: stream chunk ordering", async (t) => {
  const nonzero = await runRowsCase(t, { query: "q" }, (req) => [
    headResult(req, { stream_id: "s", chunk: 5, total_chunks: 0, results: [{ a: 1 }] }),
  ]);
  assert.ok(
    nonzero.exc instanceof McpError && nonzero.exc.code === "PROTOCOL_ERROR",
    `head starting at chunk 5 must be PROTOCOL_ERROR, got rows=${JSON.stringify(nonzero.rows)} exc=${nonzero.exc}`,
  );
  const outOfOrder = await runRowsCase(t, { query: "q" }, (req) => [
    headResult(req, { stream_id: "s", chunk: 0, total_chunks: 2, results: [] }),
    notify({ stream_id: "s", chunk: 2, done: true, results: [] }),
  ]);
  assert.ok(
    outOfOrder.exc instanceof McpError && outOfOrder.exc.code === "PROTOCOL_ERROR",
    `chunk 0 then 2 must be PROTOCOL_ERROR, got rows=${JSON.stringify(outOfOrder.rows)} exc=${outOfOrder.exc}`,
  );
});

test("redteam: malformed notify frames and non-JSON while streaming", async (t) => {
  const head2 = (req: Record<string, any>) =>
    headResult(req, { stream_id: "s", chunk: 0, total_chunks: 2, results: [] });
  const cases: Array<[string, (req: Record<string, any>) => Act[]]> = [
    ["done non-bool", (req) => [
      head2(req),
      notify({ stream_id: "s", chunk: 1, results: [{ a: 1 }], done: "yes" }),
    ]],
    ["params null", (req) => [
      head2(req),
      notify(null),
      notify({ stream_id: "s", chunk: 1, done: true, results: [{ a: 1 }] }),
    ]],
    ["non-JSON while streaming", (req) => [
      head2(req),
      { data: "GARBAGE\n" },
      notify({ stream_id: "s", chunk: 1, done: true, results: [{ a: 1 }] }),
    ]],
    ["results null", (req) => [
      head2(req),
      notify({ stream_id: "s", chunk: 1, done: true, results: null }),
    ]],
  ];
  const failures: string[] = [];
  for (const [name, streamRespond] of cases) {
    const { rows, exc } = await runRowsCase(t, { query: "q" }, streamRespond);
    if (!(exc instanceof McpError && exc.code === "PROTOCOL_ERROR")) {
      failures.push(`${name}: want McpError PROTOCOL_ERROR, got rows=${JSON.stringify(rows)} exc=${exc}`);
    }
  }
  assert.ok(failures.length === 0, failures.join("\n"));
});

test("redteam: a stream of total_chunks 2 ends at the count without done", async (t) => {
  const { rows, exc } = await runRowsCase(t, { query: "q" }, (req) => [
    headResult(req, { stream_id: "s", chunk: 0, total_chunks: 2, results: [] }),
    notify({ stream_id: "s", chunk: 1, results: [{ a: 1 }] }),
  ]);
  assert.equal(exc, null, `count must end the stream without done: ${exc}`);
  assert.deepEqual(rows, [{ chunk: 1, index: 0, row: { a: 1 } }]);
});

test("redteam: malformed head frames are typed PROTOCOL_ERROR", async (t) => {
  const heads: Array<[string, unknown]> = [
    ["non-object result", []],
    ["bad stream_id", { stream_id: 5, chunk: 0, total_chunks: 1, results: [] }],
    ["bad total_chunks", { stream_id: "s", chunk: 0, total_chunks: "two", results: [] }],
  ];
  const failures: string[] = [];
  for (const [name, result] of heads) {
    const { rows, exc } = await runRowsCase(t, { query: "q" }, (req) => [headResult(req, result)]);
    if (!(exc instanceof McpError && exc.code === "PROTOCOL_ERROR")) {
      failures.push(`${name}: want McpError PROTOCOL_ERROR, got rows=${JSON.stringify(rows)} exc=${exc}`);
    }
  }
  assert.ok(failures.length === 0, failures.join("\n"));
});

test("redteam: aborting a pending stream read rejects promptly", async (t) => {
  const addr = await wire(t, (req) => {
    if (req["method"] === "initialize") return [initAct(req)];
    if (req["method"] === "aikoql/stream") {
      return [headResult(req, { stream_id: "s", chunk: 0, total_chunks: 2, results: [] })];
    }
    return [toolSuccess(req, { results: [] })];
  });
  const c = await dialInit(t, addr);
  const ctrl = new AbortController();
  const it = c.queryRows({ query: "q" }, { signal: ctrl.signal });
  const pending = it.next();
  await sleep(100);
  ctrl.abort();
  const outcome = await Promise.race([
    pending.then(() => "resolved", (e: unknown) => e),
    sleep(800).then(() => "hung"),
  ]);
  assert.ok(outcome !== "hung", "aborting a blocked stream hung");
  assert.ok(outcome instanceof McpError, `abort must reject with McpError, got ${String(outcome)}`);
  assert.ok(
    outcome.code === "TIMEOUT" || outcome.code === "CANCELLED",
    `abort error code: ${outcome.code}`,
  );
});

// ---- Surface 5: error constants, unknown codes, rpcCode ---------------

test("redteam: error constants, unknown codes and rpcCode stay separate", () => {
  const expected: Record<string, string> = {
    AuthenticationFailed: "AUTHENTICATION_FAILED", AuthorizationFailed: "AUTHORIZATION_FAILED",
    NotFound: "NOT_FOUND", InvalidArgument: "INVALID_ARGUMENT", InvalidQuery: "INVALID_QUERY",
    Conflict: "CONFLICT", VersionMismatch: "VERSION_MISMATCH", Timeout: "TIMEOUT",
    Cancelled: "CANCELLED", ResourceExhausted: "RESOURCE_EXHAUSTED", Unavailable: "UNAVAILABLE",
    Internal: "INTERNAL", ProtocolError: "PROTOCOL_ERROR", DataCorruption: "DATA_CORRUPTION",
    UnknownOntologyConcept: "UNKNOWN_ONTOLOGY_CONCEPT", UnknownTool: "UNKNOWN_TOOL",
    AccessDenied: "ACCESS_DENIED", ValidationError: "VALIDATION_ERROR",
    VersionConflict: "VERSION_CONFLICT", RateLimited: "RATE_LIMITED", Retryable: "RETRYABLE",
    NotLeader: "NOT_LEADER", CompileError: "COMPILE_ERROR", NotAProgram: "NOT_A_PROGRAM",
    FrameTooLarge: "FRAME_TOO_LARGE",
  };
  for (const [key, want] of Object.entries(expected)) {
    assert.equal((ErrorCodes as Record<string, string>)[key], want, key);
  }
  const doc = JSON.parse(
    fs.readFileSync(
      path.join(import.meta.dirname, "..", "..", "..", "..", "protocol", "errors.json"),
      "utf8",
    ),
  ) as { codes: { code: string; retryable: boolean }[] };
  for (const entry of doc.codes) {
    assert.ok(entry.code in expected || Object.values(expected).includes(entry.code), entry.code);
    assert.equal(typeof entry.retryable, "boolean");
  }

  const future = rpcError({ code: -32602, message: "m", data: { code: "FUTURE_X" } });
  assert.equal(future.code, "FUTURE_X");
  assert.equal(future.rpcCode, -32602);
  const numeric = rpcError({ code: -32077, message: "m" });
  assert.equal(numeric.code, "-32077");
  assert.equal(numeric.rpcCode, -32077);
  const malformed = rpcError("not-an-object");
  assert.equal(malformed.code, "INTERNAL");
  assert.equal(malformed.rpcCode, 0);

  const text = ' { "ok" : false, "error" : {"code":"FUTURE_Y","message":"m","retryable":true,"suggestion":"s"} } ';
  let thrown: McpError | null = null;
  try {
    decodeToolEnvelope("t", { content: [{ type: "text", text }], isError: true });
  } catch (e) {
    thrown = e as McpError;
  }
  assert.ok(thrown instanceof McpError, "tool failure must be McpError");
  assert.equal(thrown.code, "FUTURE_Y");
  assert.equal(thrown.rpcCode, 0);
  assert.equal(thrown.retryable, true);
  assert.equal(thrown.suggestion, "s");
  assert.equal(thrown.raw, text);
});
