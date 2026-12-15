import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { test } from "node:test";
import { ErrorCodes } from "../src/index.ts";

// SDK-11: every code in protocol/errors.json is exported and matches exactly
// (RED: the constants are missing today).
test("every SDK-012 code is exported and matches protocol/errors.json", () => {
  const doc = JSON.parse(
    fs.readFileSync(
      path.join(import.meta.dirname, "..", "..", "..", "..", "protocol", "errors.json"),
      "utf8",
    ),
  ) as { codes: { code: string }[] };
  const byName: Record<string, string> = {
    AUTHENTICATION_FAILED: ErrorCodes.AuthenticationFailed,
    AUTHORIZATION_FAILED: ErrorCodes.AuthorizationFailed,
    NOT_FOUND: ErrorCodes.NotFound,
    INVALID_ARGUMENT: ErrorCodes.InvalidArgument,
    INVALID_QUERY: ErrorCodes.InvalidQuery,
    CONFLICT: ErrorCodes.Conflict,
    VERSION_MISMATCH: ErrorCodes.VersionMismatch,
    TIMEOUT: ErrorCodes.Timeout,
    CANCELLED: ErrorCodes.Cancelled,
    RESOURCE_EXHAUSTED: ErrorCodes.ResourceExhausted,
    UNAVAILABLE: ErrorCodes.Unavailable,
    INTERNAL: ErrorCodes.Internal,
    PROTOCOL_ERROR: ErrorCodes.ProtocolError,
    DATA_CORRUPTION: ErrorCodes.DataCorruption,
    UNKNOWN_ONTOLOGY_CONCEPT: ErrorCodes.UnknownOntologyConcept,
  };
  assert.equal(doc.codes.length, Object.keys(byName).length);
  for (const entry of doc.codes) {
    assert.equal(byName[entry.code], entry.code);
  }
  assert.equal(ErrorCodes.UnknownTool, "UNKNOWN_TOOL");
  assert.equal(ErrorCodes.NotAProgram, "NOT_A_PROGRAM");
  assert.equal(ErrorCodes.FrameTooLarge, "FRAME_TOO_LARGE");
});

test("real server: an unknown tool is UnknownTool with rpcCode -32602", async (t) => {
  const bin = process.env.AIKOQL_MCP_BIN ??
    (await import("node:fs")).existsSync(path.join(import.meta.dirname, "..", "..", "..", "..", "target", "debug", "aikoql"))
      ? path.join(import.meta.dirname, "..", "..", "..", "..", "target", "debug", "aikoql")
      : undefined;
  if (!bin) {
    t.skip("AIKOQL_MCP_BIN not set — real-server test skipped");
    return;
  }
  const { spawn } = await import("node:child_process");
  const net = await import("node:net");
  const os = await import("node:os");
  const dir = await fs.promises.mkdtemp(path.join(os.tmpdir(), "aikoql-ts-codes-"));
  t.after(() => void fs.promises.rm(dir, { recursive: true, force: true }));
  const probe = async (port: number): Promise<boolean> =>
    new Promise((r) => {
      const s = net.connect(port, "127.0.0.1");
      s.once("connect", () => { s.destroy(); r(true); });
      s.once("error", () => r(false));
    });
  const port = 20000 + Math.floor(Math.random() * 20000);
  const db = path.join(dir, "db.aikoql");
  const child = spawn(bin, ["serve", db, "--listen", `127.0.0.1:${port}`, "--tcp-token", "s3cret::admin"], { stdio: "ignore" });
  t.after(() => child.kill());
  for (let i = 0; i < 100 && !(await probe(port)); i++) await new Promise((r) => setTimeout(r, 100));
  const { Client, McpError } = await import("../src/index.ts");
  const client = (await Client.dial(`127.0.0.1:${port}`)).withToken("s3cret");
  t.after(() => void client.close());
  await client.initialize();
  await assert.rejects(
    client.callTool("this_tool_does_not_exist", {}),
    (err: unknown) =>
      err instanceof McpError &&
      err.code === ErrorCodes.UnknownTool &&
      err.rpcCode === -32602,
    "an unknown tool is UNKNOWN_TOOL / -32602, never INTERNAL",
  );
});
