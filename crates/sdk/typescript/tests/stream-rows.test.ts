import assert from "node:assert/strict";
import { test } from "node:test";
import { decodeStreamChunk, McpError, StreamChunk } from "../src/index.ts";

// SDK-10: the structured stream row decoder and framing. StreamChunk
// decodes the head/notify shape {stream_id, chunk, done?, total_chunks?,
// results}; malformed throws PROTOCOL_ERROR, never skipped.

test("decodesFramesAndRejectsMalformed", () => {
  const ch = decodeStreamChunk(
    { stream_id: "s", chunk: 0, total_chunks: 2, results: [{ a: 1 }], future: 1 },
  );
  assert.ok(ch instanceof StreamChunk);
  assert.equal(ch.streamId, "s");
  assert.equal(ch.chunk, 0);
  assert.equal(ch.done, false);
  assert.equal(ch.totalChunks, 2);
  assert.deepEqual(ch.results, [{ a: 1 }]);
  for (const bad of [
    { chunk: 0, total_chunks: 1, results: [] },
    { stream_id: "", chunk: 0, total_chunks: 1, results: [] },
    { stream_id: "s", chunk: "x", total_chunks: 1, results: [] },
    { stream_id: "s", chunk: -1, total_chunks: 1, results: [] },
    { stream_id: "s", chunk: 0, total_chunks: 1, results: "x" },
    { stream_id: "s", chunk: 0, done: "yes", results: [] },
    { stream_id: "s", chunk: 0, total_chunks: -1, results: [] },
  ]) {
    assert.throws(
      () => decodeStreamChunk(bad),
      (err: unknown) => err instanceof McpError && err.code === "PROTOCOL_ERROR",
      `malformed chunk must be PROTOCOL_ERROR: ${JSON.stringify(bad)}`,
    );
  }
});

test("queryRowsEmptyStreamEnds", async (t) => {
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
  const dir = await fs.promises.mkdtemp(path.join(os.tmpdir(), "aikoql-ts-stream-"));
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
  const c = (await Client.dial(`127.0.0.1:${port}`)).withToken("s3cret");
  t.after(() => void c.close());
  await c.initialize();
  await c.remember({ type_name: "person", properties: { name: "ada" } });
  const rows = [];
  for await (const row of c.queryRows({ query: 'MATCH person WHERE name == "nobody" RETURN *' })) {
    rows.push(row);
  }
  assert.deepEqual(rows, []);
});
