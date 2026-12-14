// SDK-02: listTools follows the server's pages, refuses a cursor that repeats, tells an old
// server (-32601) from an empty list, and preflight only lists — it calls no tool.
import { test } from "node:test";
import assert from "node:assert/strict";
import { McpError } from "../src/error.ts";
import { decodeToolsPage, MAX_TOOL_PAGES } from "../src/client.ts";
import { dial, randomJson, rng, scripted } from "./helpers.ts";

function page(id: unknown, names: string[], next?: string): string {
  const result: Record<string, unknown> = {
    tools: names.map((n) => ({ name: n, description: n, inputSchema: { type: "object" } })),
  };
  if (next) result.nextCursor = next;
  return JSON.stringify({ jsonrpc: "2.0", id, result });
}

test("listTools follows pages and preflight calls no tool", async (t) => {
  const saw: string[] = [];
  const addr = await scripted(t, (req) => {
    const cursor = ((req.params ?? {}) as { cursor?: string }).cursor ?? "";
    saw.push(`${req.method}:${cursor}`);
    return [[cursor === "" ? page(req.id, ["health", "remember"], "c2") : page(req.id, ["get"]), 0]];
  });
  const c = await dial(t, addr);
  const tools = await c.listTools();
  assert.deepEqual(tools.map((x) => x.name), ["health", "remember", "get"]);
  assert.deepEqual(tools[0]?.inputSchema, { type: "object" });
  assert.deepEqual(await c.preflight(["remember", "no_such_tool", "get"]), ["no_such_tool"]);
  for (const m of saw) assert.ok(m === "tools/list:" || m === "tools/list:c2", `preflight sent ${m}`);
});

test("listTools refuses a repeated cursor", async (t) => {
  const addr = await scripted(t, (req) => [[page(req.id, ["health"], "same"), 0]]);
  const c = await dial(t, addr);
  await assert.rejects(c.listTools(), (e: unknown) => e instanceof McpError && e.code === "INTERNAL");
});

test("an old server is method-not-found, not an empty list", async (t) => {
  const addr = await scripted(t, (req) => [
    [JSON.stringify({ jsonrpc: "2.0", id: req.id, error: { code: -32601, message: "method not found" } }), 0],
  ]);
  const c = await dial(t, addr);
  await assert.rejects(c.listTools(), (e: unknown) => e instanceof McpError && e.rpcCode === -32601);
});

test("an endless listing stops at the page cap", async (t) => {
  let pages = 0;
  const addr = await scripted(t, (req) => {
    pages++;
    if (pages > 2000) {
      // an uncapped client: stop it with a non-INTERNAL error
      return [[JSON.stringify({ jsonrpc: "2.0", id: req.id, error: { code: -32000, message: "x" } }), 0]];
    }
    return [[page(req.id, ["health"], `c${pages}`), 0]]; // a new cursor every page
  });
  const c = await dial(t, addr);
  await assert.rejects(c.listTools(), (e: unknown) => e instanceof McpError && e.code === "INTERNAL");
  assert.equal(pages, MAX_TOOL_PAGES);
});

test("decodeToolsPage seeded fuzz: tools with names, or INTERNAL", () => {
  const r = rng(20261211);
  for (let i = 0; i < 5000; i++) {
    let p = randomJson(r, 3);
    if (typeof p === "object" && p !== null && !Array.isArray(p) && r() < 0.5) {
      (p as Record<string, unknown>).tools = Array.from({ length: Math.floor(r() * 5) }, () => randomJson(r, 2));
    }
    p = JSON.parse(JSON.stringify(p)); // the wire form
    let out: ReturnType<typeof decodeToolsPage>;
    try {
      out = decodeToolsPage(p);
    } catch (e) {
      assert.ok(e instanceof McpError && e.code === "INTERNAL", `${JSON.stringify(p)}: ${String(e)}`);
      continue;
    }
    for (const tool of out.tools) assert.ok(typeof tool.name === "string" && tool.name !== "", JSON.stringify(p));
    assert.ok(out.next === null || (typeof out.next === "string" && out.next !== ""), JSON.stringify(p));
  }
});

test("listTools paging edges, with the requests counted", async (t) => {
  const long = "x".repeat(10000);
  const cases: Array<[string, (p: number) => string | undefined, number | null, string[]]> = [
    ["exactly the cap", (p) => (p < MAX_TOOL_PAGES ? `c${p}` : undefined), MAX_TOOL_PAGES,
      ["", ...Array.from({ length: MAX_TOOL_PAGES - 1 }, (_, i) => `c${i + 1}`)]],
    ["a repeated cursor", () => "same", null, ["", "same"]],
    ["an empty cursor ends", () => "", 1, [""]],
    ["cursors go back verbatim", (p) => ({ 1: " ", 2: long } as Record<number, string>)[p], 3, ["", " ", long]],
  ];
  for (const [name, next, tools, sent] of cases) {
    const got: string[] = [];
    const addr = await scripted(t, (req) => {
      got.push(((req.params ?? {}) as { cursor?: string }).cursor ?? "");
      const p: Record<string, unknown> = { tools: [{ name: `t${got.length}` }] };
      const c = next(got.length);
      if (c !== undefined) p.nextCursor = c;
      return [[JSON.stringify({ id: req.id, result: p }), 0]];
    });
    const c = await dial(t, addr);
    if (tools === null) {
      await assert.rejects(c.listTools(), (e: unknown) => e instanceof McpError && e.code === "INTERNAL", name);
    } else {
      assert.equal((await c.listTools()).length, tools, name);
    }
    assert.deepEqual(got, sent, name);
  }
});
