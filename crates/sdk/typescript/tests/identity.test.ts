// V-02: the default client identity is the package version read from the
// manifest at runtime — the source must not restate it (a literal always
// drifts from package.json on the next bump). RED: the literal is gone,
// the manifest is not yet read.
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { decodeSessionIdentity, MIN_SERVER_VERSION } from "../src/client.ts";
import { McpError } from "../src/error.ts";
import { dial, randomJson, respond, rng, scripted, toolResult } from "./helpers.ts";

test("the default client identity is the package version", async (t) => {
  const pkg = JSON.parse(
    readFileSync(new URL("../package.json", import.meta.url), "utf8"),
  ) as { version: string };
  let sent: { version: string };
  const addr = await scripted(t, (req) => {
    if (req.method === "initialize") {
      sent = (req.params as { clientInfo: { version: string } }).clientInfo;
      return [[respond(req.id, MIN_SERVER_VERSION), 0]];
    }
    return [];
  });
  const c = await dial(t, addr);
  await c.initialize();
  assert.equal(sent!.version, pkg.version, "the default identity must be the manifest version");
});

// SDK-07 lifecycle, on scripted servers.
const session = (agent: string, run: string | null = null) => ({
  agent_id: agent, run_id: run, tenant: "A", roles: ["viewer"], identity_source: "token",
});
function initReply(id: unknown, version: string, s?: object): string {
  return JSON.stringify({ id, result: { serverInfo: { name: "aikoql-mcp", version }, ...(s ? { _meta: { session: s } } : {}) } });
}
function sessionReply(req: Record<string, unknown>): string {
  const run = ((req.params ?? {}) as { run_id?: string }).run_id ?? null;
  return JSON.stringify({ id: req.id, result: { session: session("tok", run), established: true } });
}

test("identity follows every handshake and a failed one clears it", async (t) => {
  let inits = 0;
  const addr = await scripted(t, (req) => {
    if (req.method === "session/init") return [[sessionReply(req), 0]];
    inits++;
    const reply = [
      initReply(req.id, MIN_SERVER_VERSION, session("tok")),
      initReply(req.id, MIN_SERVER_VERSION),
      initReply(req.id, "0.0.1", session("old")),
    ][inits - 1]!;
    return [[reply, 0]];
  });
  const c = await dial(t, addr);
  assert.equal(c.identity(), null);
  await c.initialize();
  assert.deepEqual(c.identity(), session("tok"));
  for (const run of ["r1", "r2"]) {
    await c.sessionInit({ run_id: run }); // a repeated session/init replaces the identity
    assert.deepEqual(c.identity(), session("tok", run));
  }
  await c.initialize();
  assert.equal(c.identity(), null, "an initialize reporting no session");
  await c.sessionInit({ run_id: "r3" });
  assert.deepEqual(c.identity(), session("tok", "r3"));
  await assert.rejects(c.initialize(), (e: unknown) => e instanceof McpError && e.code === "VERSION_MISMATCH");
  assert.equal(c.identity(), null, "a failed initialize clears the identity");
});

// A reply lands after a newer handshake: an identity is kept only from a request sent no earlier
// than the one the current identity came from, and an initialize sent clears it. The request id is
// the clock. The late replies are applied directly (a scripted server cannot time the gap between
// a reply and its remember step).
test("a late identity reply never replaces a newer one", async (t) => {
  let inits = 0;
  const addr = await scripted(t, (req) => {
    if (req.method === "session/init") return [[sessionReply(req), 0]];
    inits++; // the third handshake fails
    return [[initReply(req.id, inits === 3 ? "0.0.1" : MIN_SERVER_VERSION, session("tok")), 0]];
  });
  const c = await dial(t, addr);
  const remember = (raw: unknown, id: number) =>
    (c as unknown as { rememberIdentity(raw: unknown, id: number): void }).rememberIdentity(raw, id);
  await c.initialize(); // request 1
  assert.deepEqual(c.identity(), session("tok"));
  await c.sessionInit({ run_id: "r1" }); // request 2
  await c.initialize(); // request 3
  remember({ session: session("tok", "stale") }, 2);
  assert.deepEqual(c.identity(), session("tok"), "a session/init reply after a newer initialize");
  await c.sessionInit({ run_id: "r2" }); // request 4
  remember({ _meta: { session: session("late") } }, 3);
  assert.deepEqual(c.identity(), session("tok", "r2"), "an initialize reply after a newer session/init");
  await assert.rejects(c.initialize()); // request 5, refused
  remember({ session: session("tok", "r2") }, 4);
  assert.equal(c.identity(), null, "a session/init reply after a failed initialize");
});

test("a leader redirect shows the leader's identity", async (t) => {
  const leader = await scripted(t, (req) =>
    req.method === "initialize"
      ? [[initReply(req.id, MIN_SERVER_VERSION, session("tok")), 0]]
      : [[toolResult(req.id, { koid: "ko-1" }), 0]],
  );
  const fenced = await scripted(t, (req) => {
    if (req.method === "initialize") return [[initReply(req.id, MIN_SERVER_VERSION, session("tok")), 0]];
    if (req.method === "session/init") return [[sessionReply(req), 0]];
    const error = { code: "NOT_LEADER", message: "not leader", retryable: true, leader };
    return [[JSON.stringify({ id: req.id, result: { content: [{ text: JSON.stringify({ ok: false, error }) }], isError: true } }), 0]];
  });
  const c = (await dial(t, fenced)).withToken("t");
  await c.initialize();
  await c.sessionInit({ run_id: "r1" });
  assert.equal(c.identity()?.run_id, "r1");
  await c.callTool("remember", { type_name: "note" });
  // the leader's report; the run_id set on the old server is not replayed
  assert.deepEqual(c.identity(), session("tok"));
  c.identity()!.roles.push("admin");
  assert.deepEqual(c.identity()!.roles, ["viewer"], "identity() is a snapshot");
});

test("decodeSessionIdentity seeded fuzz", () => {
  const keys = ["session", "_meta", "agent_id", "run_id", "tenant", "roles", "identity_source"];
  const r = rng(20261212);
  for (let i = 0; i < 5000; i++) {
    const result = JSON.parse(JSON.stringify(randomJson(r, 4, keys)) ?? "null") as unknown;
    const s = decodeSessionIdentity(result);
    if (s === null) continue;
    const what = JSON.stringify(result);
    assert.ok(typeof s.agent_id === "string" && typeof s.identity_source === "string", what);
    assert.ok(s.roles.every((x) => typeof x === "string"), what);
    assert.ok(s.tenant === null || (typeof s.tenant === "string" && s.tenant !== ""), what);
    assert.ok(s.run_id === null || (typeof s.run_id === "string" && s.run_id !== ""), what);
  }
});
