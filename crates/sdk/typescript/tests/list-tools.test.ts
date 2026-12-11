// SDK-02: listTools follows the server's pages, refuses a cursor that repeats, tells an old
// server (-32601) from an empty list, and preflight only lists — it calls no tool.
import { test } from "node:test";
import assert from "node:assert/strict";
import { McpError } from "../src/error.ts";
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
