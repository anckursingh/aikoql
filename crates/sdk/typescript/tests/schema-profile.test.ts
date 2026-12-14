import assert from "node:assert/strict";
import { test } from "node:test";
import { decodeSchemaProfile, McpError, SchemaProfile } from "../src/index.ts";

// SDK-04: the discoverSchema answer decodes into a typed SchemaProfile —
// the server shape {types, type_info:{type:{count}}, total_types} — with
// the exact payload kept in raw. Malformed payloads fail closed.

test("decodes server shape and keeps raw", () => {
  const raw = {
    types: ["t"],
    type_info: { t: { count: 2, future: 1 } },
    total_types: 1,
    future: true,
  };
  const p = decodeSchemaProfile(raw);
  assert.ok(p instanceof SchemaProfile);
  assert.deepEqual(p.types, ["t"]);
  assert.deepEqual(p.typeInfo, { t: { count: 2 } });
  assert.equal(p.totalTypes, 1);
  assert.equal(p.raw, raw);
  const empty = decodeSchemaProfile({ types: [] });
  assert.deepEqual(empty.types, []);
  assert.deepEqual(empty.typeInfo, {});
  assert.equal(empty.totalTypes, 0);
  const defaulted = decodeSchemaProfile({ types: ["a", "b"], future: 1 });
  assert.equal(defaulted.totalTypes, 2);
});

test("rejects malformed profiles", () => {
  for (const bad of [
    [1, 2],
    "x",
    { types: "t" },
    { types: [1] },
    { types: ["t"], type_info: { t: { count: -1 } } },
    { types: ["t"], type_info: { t: { count: 1.5 } } },
    { types: ["t"], type_info: { t: {} } },
    { types: ["t"], type_info: "x" },
    { types: ["t"], total_types: "x" },
    { types: ["t"], total_types: -1 },
  ]) {
    assert.throws(
      () => decodeSchemaProfile(bad),
      (err: unknown) => err instanceof McpError,
      `malformed payload must be rejected: ${JSON.stringify(bad)}`,
    );
  }
});

test("real server: discoverSchema is a typed profile", async (t) => {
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
  const dir = await fs.promises.mkdtemp(path.join(os.tmpdir(), "aikoql-ts-schema-"));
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
  const { Client } = await import("../src/index.ts");
  const client = (await Client.dial(`127.0.0.1:${port}`)).withToken("s3cret");
  t.after(() => void client.close());
  await client.initialize();
  const empty = await client.discoverSchema();
  assert.ok(empty instanceof SchemaProfile);
  assert.deepEqual(empty.types, []);
  assert.ok(Object.keys(empty.raw as object).length > 0);
  await client.remember({ type_name: "sp_type", properties: { name: "ada" } });
  const p = await client.discoverSchema();
  assert.ok(p.types.includes("sp_type"));
  assert.equal(p.typeInfo["sp_type"]?.count, 1);
  assert.ok(Object.keys(p.raw as object).length > 0);
});
