import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { test } from "node:test";

// SDK-01: the versioned tool-registry artifact (protocol/tools.json) —
// the live server's full-profile tools/list must match it name,
// description and inputSchema for every tool; a stale artifact is RED.

function canonical(tools: Array<{ name: string; description: string; inputSchema: unknown }>) {
  return tools
    .map((t) => ({ name: t.name, description: t.description, inputSchema: t.inputSchema }))
    .sort((a, b) => (a.name < b.name ? -1 : 1));
}

test("registry artifact matches live listTools", async (t) => {
  const bin = process.env.AIKOQL_MCP_BIN;
  if (!bin) {
    t.skip("AIKOQL_MCP_BIN not set — real-server test skipped");
    return;
  }
  const { spawn } = await import("node:child_process");
  const net = await import("node:net");
  const os = await import("node:os");
  const dir = await fs.promises.mkdtemp(path.join(os.tmpdir(), "aikoql-ts-reg-"));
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
  const artPath = path.join(import.meta.dirname, "..", "..", "..", "..", "protocol", "tools.json");
  assert.ok(fs.existsSync(artPath), "protocol/tools.json is missing — regenerate it");
  const art = JSON.parse(fs.readFileSync(artPath, "utf8"));
  const { Client } = await import("../src/index.ts");
  const c = (await Client.dial(`127.0.0.1:${port}`)).withToken("s3cret");
  t.after(() => void c.close());
  await c.initialize();
  const tools = await c.listTools() as unknown as Array<{ name: string; description: string; inputSchema: unknown }>;
  const got = canonical(tools);
  assert.equal(got.length, art.tools.length, "artifact tool count differs from the server");
  for (let i = 0; i < got.length; i++) {
    const want = art.tools[i]!;
    const have = got[i]!;
    assert.equal(have.name, want.name);
    assert.equal(have.description, want.description);
    assert.deepEqual(have.inputSchema, want.inputSchema);
  }
});
