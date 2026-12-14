import assert from "node:assert/strict";
import { test } from "node:test";
import { Client, McpError, QueryMode, buildQueryArgs, type QueryParams } from "../src/index.ts";
import { scripted, toolResult } from "./helpers.ts";

// SDK-05/06: the canonical typed query API. QueryParams carries query
// (required), params, subject, mode (semantic|raw) and explain; invalid
// values throw INVALID_ARGUMENT client-side (no wire call); a server
// whose aikoql schema lacks mode/explain is VERSION_MISMATCH (no query
// sent); plain queries never probe tools/list.

test("queryArgsCarryOptions", () => {
  const cases: Array<[QueryParams, Record<string, unknown>]> = [
    [{ query: "MATCH x RETURN *" }, { query: "MATCH x RETURN *" }],
    [{ query: "q", params: { who: "ada" } }, { query: "q", params: { who: "ada" } }],
    [{ query: "q", subject: "alice" }, { query: "q", subject: "alice" }],
    [{ query: "q", mode: QueryMode.Semantic }, { query: "q", mode: "semantic" }],
    [{ query: "q", mode: QueryMode.Raw }, { query: "q", mode: "raw" }],
    [{ query: "q", explain: true }, { query: "q", explain: true }],
    [{ query: "q", explain: false }, { query: "q" }],
    [{ query: "q", subject: "" }, { query: "q" }],
  ];
  for (const [p, want] of cases) assert.deepEqual(buildQueryArgs(p), want);
  for (const bad of [
    { query: "" },
    { query: "q", mode: "SEMANTIC" as QueryMode },
    { query: "q", mode: "other" as QueryMode },
    { query: "q", mode: 1 as unknown as QueryMode },
    { query: "q", explain: "yes" as unknown as boolean },
    { query: "q", params: "not-an-object" as unknown as Record<string, unknown> },
    { query: "q", subject: 5 as unknown as string },
  ] as QueryParams[]) {
    assert.throws(
      () => buildQueryArgs(bad),
      (err: unknown) => err instanceof McpError && err.code === "INVALID_ARGUMENT",
      `invalid params must be INVALID_ARGUMENT: ${JSON.stringify(bad)}`,
    );
  }
});

test("queryOptionsRequireServerSchema", async (t) => {
  const oldSchema = {
    name: "aikoql",
    description: "query",
    inputSchema: {
      type: "object",
      properties: {
        query: { type: "string" },
        params: { type: "object" },
        subject: { type: "string" },
      },
    },
  };
  let listCalls = 0;
  let toolCalls = 0;
  const addr = await scripted(t, (req) => {
    if (req.method === "initialize") {
      return [[JSON.stringify({ jsonrpc: "2.0", id: req.id, result: { serverInfo: { version: "0.5.2" } } }), 0]];
    }
    if (req.method === "tools/list") {
      listCalls++;
      return [[JSON.stringify({ jsonrpc: "2.0", id: req.id, result: { tools: [oldSchema] } }), 0]];
    }
    toolCalls++;
    return [[toolResult(req.id, { results: [] }), 0]];
  });
  const c = (await Client.dial(addr)).withToken("s3cret");
  t.after(() => void c.close());
  await c.initialize();
  await assert.rejects(
    c.query({ query: "q", mode: QueryMode.Raw }),
    (err: unknown) => err instanceof McpError && err.code === "VERSION_MISMATCH",
    "options against an old server must be VERSION_MISMATCH",
  );
  assert.equal(toolCalls, 0, "no aikoql call may reach an old server");
  await c.query({ query: "q" });
  assert.equal(listCalls, 1, "only the option probe may list tools");
});

test("realServerTypedQuery", async (t) => {
  const bin = process.env.AIKOQL_MCP_BIN;
  if (!bin) {
    t.skip("AIKOQL_MCP_BIN not set — real-server test skipped");
    return;
  }
  const { spawn } = await import("node:child_process");
  const net = await import("node:net");
  const os = await import("node:os");
  const fs = await import("node:fs");
  const path = await import("node:path");
  const dir = await fs.promises.mkdtemp(path.join(os.tmpdir(), "aikoql-ts-query-"));
  t.after(() => void fs.promises.rm(dir, { recursive: true, force: true }));
  const probe = async (port: number): Promise<boolean> =>
    new Promise((r) => {
      const s = net.connect(port, "127.0.0.1");
      s.once("connect", () => { s.destroy(); r(true); });
      s.once("error", () => r(false));
    });
  const port = 20000 + Math.floor(Math.random() * 20000);
  const child = spawn(bin, ["serve", path.join(dir, "db.aikoql"), "--listen", `127.0.0.1:${port}`, "--tcp-token", "s3cret::admin"], { stdio: "ignore" });
  t.after(() => child.kill());
  for (let i = 0; i < 100 && !(await probe(port)); i++) await new Promise((r) => setTimeout(r, 100));
  const c = (await Client.dial(`127.0.0.1:${port}`)).withToken("s3cret");
  t.after(() => void c.close());
  await c.initialize();
  await c.remember({ type_name: "person", properties: { name: "ada" } });
  const explain = await c.query({ query: "MATCH person RETURN *", explain: true });
  assert.ok("semantic" in explain, `explain carries semantic: ${JSON.stringify(explain)}`);
  assert.ok(!("results" in explain), `explain has no results: ${JSON.stringify(explain)}`);
  for (const mode of [QueryMode.Semantic, QueryMode.Raw]) {
    const typed = await c.query({ query: "MATCH person RETURN *", mode });
    const generic = await c.callTool("aikoql", { query: "MATCH person RETURN *", mode });
    assert.deepEqual(typed, generic);
  }
});
