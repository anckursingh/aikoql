// SDK-02: listTools follows the server's pages, refuses a cursor that repeats, tells an old
// server (-32601) from an empty list, and preflight only lists — it calls no tool.
import { test } from "node:test";
import assert from "node:assert/strict";
import { McpError } from "../src/error.ts";
import { decodeToolsPage, MAX_TOOL_PAGES } from "../src/client.ts";
import { dial, scripted } from "./helpers.ts";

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

/** A seeded PRNG (mulberry32), so a failing page reproduces. */
function rng(seed: number): () => number {
  return () => {
    seed = (seed + 0x6d2b79f5) | 0;
    let x = Math.imul(seed ^ (seed >>> 15), 1 | seed);
    x = (x + Math.imul(x ^ (x >>> 7), 61 | x)) ^ x;
    return ((x ^ (x >>> 14)) >>> 0) / 4294967296;
  };
}

function randomJson(r: () => number, depth: number): unknown {
  const keys = ["tools", "nextCursor", "name", "description", "inputSchema", "x"];
  const pick = <T>(xs: T[]): T => xs[Math.floor(r() * xs.length)] as T;
  const k = Math.floor(r() * 8);
  if (k === 0) return null;
  if (k === 1) return r() < 0.5;
  if (k === 2) return r() * 200 - 100;
  if (k === 3) return pick(["", "c", "health", "\u0000", "é"]);
  if (k <= 5 && depth > 0) return Array.from({ length: Math.floor(r() * 4) }, () => randomJson(r, depth - 1));
  if (depth > 0) {
    const o: Record<string, unknown> = {};
    for (let i = Math.floor(r() * 4); i > 0; i--) o[pick(keys)] = randomJson(r, depth - 1);
    return o;
  }
  return "s";
}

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
