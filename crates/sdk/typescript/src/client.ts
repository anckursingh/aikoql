// The remote client: MCP JSON-RPC over the Transport. Mirrors the Go
// SDK's wire layer (crates/sdk/go/aikoql.go) and the Rust reference
// (crates/sdk/rust/src/client.rs) — newline frames, id correlation, the
// tools/call envelope — and the frozen §3.3 semantics: a response with a
// smaller id is skipped, a larger id is PROTOCOL_ERROR, deadline/aborted
// reads map to the retryable TIMEOUT, and a call on a closed client is
// UNAVAILABLE before the transport is touched. The transport is private
// to the Client: the D-15 native protocol replacement touches only the
// Transport, not this file (the canonical API does not change when the
// transport changes).

import { randomBytes } from "node:crypto";
import type { ConnectionOptions } from "node:tls";
import { readFileSync } from "node:fs";
import { McpError, ErrorCodes} from "./error.ts";
import { buildQueryArgs, type QueryParams, type QueryMode } from "./query.ts";
import { decodeStreamChunk, type StreamRow } from "./stream.ts";
import { decodeSchemaProfile, type SchemaProfile } from "./schema.ts";
import { TcpTransport, type Transport } from "./tcp.ts";
import type {
  FindSimilarParams,
  KnowledgeObject,
  Metrics,
  RememberParams,
  Remembered,
  ScoredKO,
  SessionParams,
} from "./tools.ts";
import { Tx } from "./tx.ts";

/**
 * The oldest aikoql server this SDK will talk to (the ND-12 version
 * contract, mirrored from the Go, Python and Rust SDKs).
 */
export const MIN_SERVER_VERSION = "0.5.2";

/** The SDK's own package version, advertised as the client identity:
 * read from package.json so the manifest, not a literal, owns it. */
function packageVersion(): string {
  try {
    const pkg = JSON.parse(readFileSync(new URL("../package.json", import.meta.url), "utf8")) as { version?: string };
    return pkg.version ?? "dev";
  } catch {
    return "dev"; // vendored without the manifest
  }
}
const CLIENT_VERSION = packageVersion();

const DIAL_TIMEOUT_MS = 5000;

interface ClientConfig {
  token?: string;
  name: string;
  version: string;
}

/** Mirrors the Python SDK's int(seg) exactly (the Go Atoi agrees on the
 * canonical cases): only an optionally-signed decimal integer segment is
 * numeric — Number("") would read "" as 0 and "0x10" as 16 where int()
 * refuses (base 10 by default) — everything else becomes -1 (never >=). */
export function parseVersion(v: string): number[] {
  return v.split(".").map((seg) => {
    const s = seg.trim();
    return /^[+-]?\d+$/.test(s) ? Number(s) : -1;
  });
}

/** Compares two dotted version tuples segment by segment. */
export function versionLess(a: number[], b: number[]): boolean {
  for (let i = 0; i < Math.min(a.length, b.length); i++) {
    if (a[i] !== b[i]) return a[i]! < b[i]!;
  }
  return a.length < b.length;
}

/** An RPC-level error keeps only code/message; codes normalize to their
 * string form (string-encoded and numeric codes both occur). */
export function rpcError(error: unknown): McpError {
  // an error member that is not an object is INTERNAL; data.code counts only as a non-empty string
  const e = (isObject(error) ? error : {}) as { code?: unknown; message?: unknown; data?: unknown };
  const n = protocolNumber(e, e.code);
  // SDK-11: a server that names the application code (data.code) is believed over the number
  const app = isObject(e.data) ? e.data.code : undefined;
  const code = typeof app === "string" && app !== "" ? app : n === undefined ? ErrorCodes.Internal : String(n);
  const err = new McpError(code, typeof e.message === "string" ? e.message : "", false, "");
  if (n !== undefined) err.rpcCode = n;
  return err;
}

// The literal each error.code was written as: JSON.parse keeps only the double, and -32602.0 or
// 1e3 parse to integers without being integer literals (parseFrame records the source text).
const CODE_SOURCE = new WeakMap<object, string>();

/** error.code as the protocol number: only a JSON integer literal (no fraction, no exponent, not a
 * string) within ±(2^53-1), the range every SDK reads exactly; otherwise undefined. */
function protocolNumber(holder: object, code: unknown): number | undefined {
  if (typeof code !== "number") return undefined;
  const src = CODE_SOURCE.get(holder);
  // built in code, not parsed from a wire line: only the value is known
  if (src === undefined) return Number.isSafeInteger(code) ? code : undefined;
  if (!/^-?(0|[1-9][0-9]*)$/.test(src)) return undefined;
  // a literal past 2^53-1 rounds to at least 2^53, which is not a safe integer: never a rounded code
  const n = Number(src);
  return Number.isSafeInteger(n) ? n : undefined;
}

/** One wire line parsed as the request loop parses it: an error frame's code keeps the literal it
 * was written as (see protocolNumber). Throws on text that is not JSON. */
export function parseWire(line: string): unknown {
  const v: unknown = JSON.parse(line);
  if (!isObject(v) || !isObject(v["error"]) || typeof v["error"]["code"] !== "number") return v;
  return JSON.parse(line, function (this: object, key: string, value: unknown, ctx?: { source?: string }) {
    if (key === "code" && typeof value === "number" && ctx?.source !== undefined) CODE_SOURCE.set(this, ctx.source);
    return value;
  });
}

/** The frozen §3.3 correlation rules, restated: a smaller id is skipped
 * (id-less, notification, duplicate, or late — never an error), a larger
 * id is PROTOCOL_ERROR, equal ids match. */
export function classifyID(want: number, got: number): "skip" | "match" | "protocol" {
  if (got < want) return "skip";
  if (got > want) return "protocol";
  return "match";
}

/** The stream loop's notify verdict primitive: the method gate, params
 * extraction and stream-id filter in one place (the aikoqlStream loop and
 * the §16 corpus pin share it). */
export function streamNotify(frame: Record<string, unknown>, streamId: string): { stream_id?: string; done?: boolean } | null {
  if (frame["method"] !== "notifications/notify") return null;
  const p = (frame["params"] ?? null) as {
    stream_id?: string;
    done?: boolean;
  } | null;
  if (p === null || p.stream_id !== streamId) return null;
  return p;
}

/** One wire line as a JSON object, or undefined for noise: not JSON, or
 * JSON that is not an object (null, a number, a string, an array) — never
 * a response, never a notify. */
function parseFrame(line: string): Record<string, unknown> | undefined {
  let v: unknown;
  try {
    v = parseWire(line);
  } catch {
    return undefined;
  }
  return typeof v === "object" && v !== null && !Array.isArray(v) ? (v as Record<string, unknown>) : undefined;
}

/**
 * One MCP JSON-RPC connection to an aikoql server. One in-flight call
 * per connection (a stream holds the connection for its whole life); calls
 * serialize over a promise chain, the single-threaded stand-in for the
 * Rust client's mutex.
 */
export class Client {
  private transport: Transport;
  private nextId = 0;
  private closed = false;
  // SDK-07: the session identity the server last reported (initialize, sessionInit)
  private sessionIdentity: SessionIdentity | null = null;
  // the request id sessionIdentity came from: an initialize sent sets it (and clears the
  // identity), and a reply to an earlier request is late and never replaces it
  private identityId = 0;
  private queryFeaturesChecked = false;
  private queryFeaturesSchema: Record<string, unknown> | undefined;
  private queryFeaturesFlight: Promise<void> | undefined;
  private cfg: ClientConfig = { name: "aikoql-ts-sdk", version: CLIENT_VERSION };
  private chain: Promise<unknown> = Promise.resolve();
  // The open stream's release (null when none): close() cancels a
  // mid-stream close through it (§17).
  private streamGate: (() => void) | null = null;
  // The TCP address dialed (undefined for other transports) — moved by a
  // NOT_LEADER leader hint (MRFC-0080 R5b).
  private addr: string | undefined;
  // The TLS options a leader hint is re-dialed with too (none: plaintext).
  private tls: ConnectionOptions | undefined;

  private constructor(transport: Transport, addr?: string, tlsOptions?: ConnectionOptions) {
    this.transport = transport;
    this.addr = addr;
    this.tls = tlsOptions;
  }

  /** Opens a TCP connection ("host:port"). The handshake is separate
   * (initialize) so a pooled client can dial first and authenticate later;
   * every aikoql TCP server requires the token. `opts.tls` (Node's
   * tls.ConnectionOptions — e.g. `{ ca }` for a private CA; `{}` for the
   * system roots) dials a server started with --tls-cert/--tls-key. */
  static async dial(addr: string, opts: { tls?: ConnectionOptions } = {}): Promise<Client> {
    const transport = await TcpTransport.connect(addr, DIAL_TIMEOUT_MS, opts.tls);
    return new Client(transport, addr, opts.tls);
  }

  /** Sends the --tcp-token credential in the initialize handshake
   * (required by every TCP server since P3-M1). */
  withToken(token: string): this {
    this.cfg.token = token;
    return this;
  }

  /** Sets the MCP client identity advertised at initialize. */
  withClientInfo(name: string, version: string): this {
    this.cfg.name = name;
    this.cfg.version = version;
    return this;
  }

  /** Closes the connection. Safe to call more than once, and safe with an
   * open stream: the stream gate is released first — otherwise close (and
   * every call behind it) deadlocks on the chain (§17). */
  async close(): Promise<void> {
    this.closed = true; // refuse new calls before the gate is released
    this.streamGate?.();
    this.streamGate = null;
    await this.withLock(async () => {
      this.transport.close();
    });
  }

  /** Serializes one call over the connection (one in-flight at a time). */
  private withLock<T>(fn: () => Promise<T>): Promise<T> {
    const run = this.chain.then(fn);
    this.chain = run.then(
      () => {},
      () => {},
    );
    return run;
  }

  /** Sends one JSON-RPC request and returns its result frame, skipping
   * pushed notifications by id correlation (§3.3). An aborted signal maps
   * to the frozen retryable TIMEOUT; a late response afterwards is skipped
   * by the next call (self-healing). */
  private async request(
    method: string,
    params?: unknown,
    signal?: AbortSignal,
  ): Promise<unknown> {
    return (await this.requestId(method, params, signal)).result;
  }

  /** request, also returning the request's id (ids are assigned in send order). */
  private async requestId(
    method: string,
    params?: unknown,
    signal?: AbortSignal,
  ): Promise<{ result: unknown; id: number }> {
    return this.withLock(async () => {
      if (this.closed) throw McpError.unavailable();
      const id = ++this.nextId;
      if (method === "initialize") {
        // a handshake sent replaces the identity: until its reply there is none, and a reply to
        // any earlier request is late
        this.sessionIdentity = null;
        this.identityId = id;
      }
      const frame: Record<string, unknown> = { jsonrpc: "2.0", id, method };
      if (params !== undefined) frame.params = params;
      this.transport.write(JSON.stringify(frame));
      for (;;) {
        let line: string | null;
        try {
          line = await this.transport.readLine(signal);
        } catch (e) {
          // FRAME_TOO_LARGE poisons the stream — latch before rethrowing.
          if (e instanceof McpError && e.code === ErrorCodes.FrameTooLarge) this.closed = true;
          throw e;
        }
        if (line === null) {
          // The server closed (or half-closed): latch — later calls fail
          // fast with UNAVAILABLE instead of dialing a dead socket.
          this.closed = true;
          throw McpError.io("connection closed by the server");
        }
        const resp = parseFrame(line);
        if (resp === undefined) continue; // non-JSON or non-object noise
        const rid = resp["id"] ?? 0;
        if (typeof rid !== "number") continue; // not our numeric correlation
        switch (classifyID(id, rid)) {
          case "skip":
            continue; // id-less, notification, duplicate, or late — never an error
          case "protocol":
            throw McpError.protocolError(id, rid);
          case "match":
            break;
        }
        if (resp["error"] !== undefined && resp["error"] !== null) {
          throw rpcError(resp["error"]); // a null error is no error
        }
        return { result: resp["result"] ?? null, id };
      }
    });
  }

  /** Keeps the identity a successful handshake result reports (none leaves none), unless the
   * reply is late: its request (id) was sent before the one the current identity came from, or
   * before the latest initialize. */
  private rememberIdentity(raw: unknown, id: number): void {
    if (id < this.identityId) return;
    this.sessionIdentity = decodeSessionIdentity(raw);
    this.identityId = id;
  }

  /** Performs the MCP handshake (protocol version, client info, token)
   * and enforces the ND-12 version contract: a server older than
   * MIN_SERVER_VERSION fails fast with VERSION_MISMATCH. */
  async initialize(opts: { signal?: AbortSignal } = {}): Promise<void> {
    const params: Record<string, unknown> = {
      protocolVersion: "2024-11-05",
      capabilities: {},
      clientInfo: { name: this.cfg.name, version: this.cfg.version },
    };
    if (this.cfg.token !== undefined) params.token = this.cfg.token;
    this.sessionIdentity = null; // a handshake replaces the identity: until it succeeds there is none
    const { result, id } = await this.requestId("initialize", params, opts.signal);
    const raw = result as { serverInfo?: { version?: string } };
    const server = raw?.serverInfo?.version ?? "";
    if (versionLess(parseVersion(server), parseVersion(MIN_SERVER_VERSION))) {
      throw McpError.versionMismatch(server);
    }
    this.rememberIdentity(raw, id);
  }

  /** Every tool the server lists for this session, following nextCursor (SDK-02). A server
   * without tools/list rejects with McpError rpcCode -32601, never an empty list. On a server
   * running the core tool profile, a tool outside the listed groups is not listed. */
  async listTools(): Promise<ToolInfo[]> {
    const tools: ToolInfo[] = [];
    const seen = new Set<string>();
    let cursor: string | null = null;
    for (let pages = 1; ; pages++) {
      const page = decodeToolsPage(await this.request("tools/list", cursor ? { cursor } : undefined));
      tools.push(...page.tools);
      if (page.next === null) return tools;
      if (seen.has(page.next)) {
        throw new McpError(ErrorCodes.Internal, `tools/list repeated the cursor ${JSON.stringify(page.next)}`, false, "");
      }
      if (pages >= MAX_TOOL_PAGES) {
        throw new McpError(ErrorCodes.Internal, `tools/list sent more than ${MAX_TOOL_PAGES} pages`, false, "");
      }
      seen.add(page.next);
      cursor = page.next;
    }
  }

  /** The names in `required` the server does not list; empty when all are there. Calls none of
   * them (SDK-02). */
  async preflight(required: string[]): Promise<string[]> {
    return missingTools(await this.listTools(), required);
  }

  /** The session identity the server last reported (initialize, sessionInit); null before the
   * handshake. Makes no request (SDK-07). */
  identity(): SessionIdentity | null {
    const id = this.sessionIdentity;
    return id === null ? null : { ...id, roles: [...id.roles] };
  }

  /** Establishes session identity (MRFC-0040); subsequent calls inherit
   * it. On TCP the identity is server-assigned by --tcp-token, so
   * agent_id must be omitted there — only run_id is per-session. */
  async sessionInit(p: SessionParams): Promise<void> {
    const { result, id } = await this.requestId("session/init", p);
    this.rememberIdentity(result, id);
  }

  /** Calls any registered MCP tool by name and returns its data payload —
   * the escape hatch for tools without a typed wrapper here.
   *
   * MRFC-0080 R5b: refused with NOT_LEADER and a leader hint, a TCP
   * client reconnects to that leader, re-runs initialize and retries the
   * call once; it then stays on the leader. sessionInit identity is not
   * replayed. */
  async callTool(
    name: string,
    args?: unknown,
    opts: { signal?: AbortSignal } = {},
  ): Promise<unknown> {
    try {
      return await this.callToolOnce(name, args, opts);
    } catch (e) {
      if (!(e instanceof McpError) || e.code !== ErrorCodes.NotLeader || !e.leader || this.addr === undefined) throw e;
      this.queryFeaturesChecked = false; // the new leader may list a different aikoql schema
      this.queryFeaturesSchema = undefined;
      await this.follow(e.leader, opts.signal);
      return this.callToolOnce(name, args, opts);
    }
  }

  /** Replaces the connection with one to the leader at `addr` and
   * re-runs the handshake. */
  private async follow(addr: string, signal?: AbortSignal): Promise<void> {
    const next = await TcpTransport.connect(addr, DIAL_TIMEOUT_MS, this.tls);
    await this.withLock(async () => {
      this.transport.close();
      this.transport = next;
      this.addr = addr;
    });
    await this.initialize({ signal });
  }

  private async callToolOnce(
    name: string,
    args?: unknown,
    opts: { signal?: AbortSignal } = {},
  ): Promise<unknown> {
    const params: Record<string, unknown> = { name };
    if (args !== undefined) params.arguments = args;
    return decodeToolEnvelope(name, await this.request("tools/call", params, opts.signal));
  }

  /** Runs a streaming query. Yields the response frame (the first data
   * chunk — for total_chunks == 1 there is no notify at all), then each
   * notify chunk until its done flag. Returning from the iterator cancels
   * the read: the connection is released for the next call. The Client
   * must not be shared while the stream is open (calls serialize on the
   * same chain) — the Go SDK's caveat, inherited. */
  async *queryStream(
    query: string,
    subject: string,
    opts: { signal?: AbortSignal } = {},
  ): AsyncGenerator<unknown, void, unknown> {
    const params: Record<string, unknown> = { query };
    if (subject !== "") params.subject = subject;
    yield* this.streamWithArgs(params, opts);
  }

  /** The stream pump over explicit wire arguments (SDK-10: queryRows
   * carries params/mode through this). */
  private async *streamWithArgs(
    params: Record<string, unknown>,
    opts: { signal?: AbortSignal } = {},
  ): AsyncGenerator<unknown, void, unknown> {
    // The stream holds the connection lock for its whole life: wait for
    // the previous holder, then gate the next caller on our return.
    let release!: () => void;
    const gate = new Promise<void>((r) => {
      release = r;
    });
    const prev = this.chain;
    this.chain = prev.then(() => gate);
    // Registered so close() can cancel a mid-stream close (§17); the
    // generator's finally clears it (identity-checked against a newer
    // stream's gate).
    this.streamGate = release;
    let released = false;
    const unlock = () => {
      if (released) return;
      released = true;
      if (this.streamGate === release) this.streamGate = null;
      this.transport.cancelPendingRead();
      release();
    };
    await prev;
    try {
      if (this.closed) throw McpError.unavailable();
      const id = ++this.nextId;
      this.transport.write(
        JSON.stringify({ jsonrpc: "2.0", id, method: "aikoql/stream", params }),
      );
      let streamId: string | null = null;
      let total = 0;
      let received = 0;
      for (;;) {
        let line: string | null;
        try {
          line = await this.transport.readLine(opts.signal);
        } catch (e) {
          if (e instanceof McpError && e.code === ErrorCodes.FrameTooLarge) this.closed = true;
          throw e;
        }
        if (line === null) {
          this.closed = true;
          throw McpError.io("connection closed by the server");
        }
        const resp = parseFrame(line);
        if (resp === undefined) {
          if (streamId !== null) {
            throw new McpError(
              ErrorCodes.ProtocolError,
              "aikoql: non-JSON frame while streaming",
            );
          }
          continue; // non-JSON or non-object noise before the response
        }
        const rid = resp["id"] ?? 0;
        if (typeof rid === "number" && rid === id) {
          if (resp["error"] !== undefined && resp["error"] !== null) {
            throw rpcError(resp["error"]); // a null error is no error
          }
          const head = decodeStreamChunk(resp["result"] ?? null);
          if (head.chunk !== 0) {
            throw new McpError(
              ErrorCodes.ProtocolError,
              "aikoql: the stream's first chunk is not 0",
            );
          }
          if (head.totalChunks === undefined) {
            throw new McpError(
              ErrorCodes.ProtocolError,
              "aikoql: the stream head has no total_chunks",
            );
          }
          streamId = head.streamId;
          total = head.totalChunks;
          // The response frame IS the first chunk (it carries the data;
          // for total_chunks == 1 there is no notify at all) — the Go,
          // Python and Rust SDKs yield it too.
          received += 1;
          const isLast = total <= 1 || received >= total;
          if (isLast) unlock(); // release before yielding so callers need not drain return
          yield resp["result"] ?? null;
          if (isLast) return; // total_chunks 0/1: the head is the whole stream
          continue;
        }
        if (streamId === null) continue; // push before the response frame
        if (resp["method"] === "notifications/notify") {
          const p = decodeStreamChunk(resp["params"] ?? null);
          if (p.streamId !== streamId) continue; // another stream's frame
          if (p.chunk !== received) {
            throw new McpError(
              ErrorCodes.ProtocolError,
              "aikoql: stream chunk out of order",
            );
          }
          received += 1;
          const isLast = p.done === true || (total > 0 && received >= total);
          if (isLast) unlock(); // release before yielding so callers need not drain return
          yield resp["params"];
          if (isLast) return; // the Go exit condition: done, or received == total_chunks
          continue;
        }
        continue;
      }
    } finally {
      unlock();
    }
  }

  // — Typed wrappers — the canonical Database API surface over the MCP
  // tools (crates/sdk/go/tools.go is the schema source).

  /** Commits a knowledge object (or a new version of one). */
  async remember(p: RememberParams): Promise<Remembered> {
    const raw = await this.callTool("remember", p);
    return raw as Remembered;
  }

  /** Fetches a knowledge object by KOID. */
  async get(koid: string, subject: string): Promise<KnowledgeObject> {
    const args: Record<string, unknown> = { koid };
    if (subject !== "") args.subject = subject;
    const raw = await this.callTool("get", args);
    return raw as KnowledgeObject;
  }

  /** Tombstones ("tombstone") or legally erases ("erase") a knowledge
   * object, audit-preserving. */
  async forget(koid: string, mode: string, subject: string): Promise<unknown> {
    const args: Record<string, unknown> = { koid, mode };
    if (subject !== "") args.subject = subject;
    return this.callTool("forget", args);
  }

  /** Runs hybrid recall and returns the scored hits. */
  async findSimilar(p: FindSimilarParams): Promise<ScoredKO[]> {
    const raw = (await this.callTool("find_similar", p)) as { results?: ScoredKO[] };
    return raw.results ?? [];
  }

  /** Runs an AikoQL query and returns the raw result rows. */
  async aikoql(query: string, subject: string): Promise<unknown> {
    const args: Record<string, unknown> = { query };
    if (subject !== "") args.subject = subject;
    return this.callTool("aikoql", args);
  }
  /** SDK-10: one typed query as decoded StreamRow values, yielded lazily
   * in chunk order. Explain is refused client-side. */
  async *queryRows(p: QueryParams, opts: { signal?: AbortSignal } = {}): AsyncGenerator<StreamRow, void, unknown> {
    if (p === null || p === undefined || typeof p !== "object") {
      throw new McpError(ErrorCodes.InvalidArgument, "aikoql: queryRows requires QueryParams");
    }
    if (p.explain === true) {
      throw new McpError(
        ErrorCodes.InvalidArgument,
        "aikoql: queryRows does not accept explain",
      );
    }
    const args = buildQueryArgs(p); // validation before the probe
    await this.ensureQueryFeatures(p.mode, false);
    const stream = this.streamWithArgs(args, opts);
    let expected = 0;
    let first = true;
    for await (const chunk of stream) {
      const ch = decodeStreamChunk(chunk);
      if (first) {
        expected = ch.chunk;
        first = false;
      } else if (ch.chunk !== expected) {
        throw new McpError(ErrorCodes.ProtocolError, "aikoql: stream chunk out of order");
      }
      expected = ch.chunk + 1;
      for (const [index, row] of ch.results.entries()) {
        yield { chunk: ch.chunk, index, row };
      }
    }
  }

  /** Runs one typed query (SDK-05): canonical semantic rows by default,
   * raw rows with QueryMode.Raw, a plan-only answer with explain. */
  async query(p: QueryParams): Promise<Record<string, unknown>> {
    if (p === null || p === undefined || typeof p !== "object") {
      throw new McpError(ErrorCodes.InvalidArgument, "aikoql: query requires QueryParams");
    }
    const args = buildQueryArgs(p); // client-side validation runs before the probe
    await this.ensureQueryFeatures(p.mode, p.explain === true);
    return await this.callTool("aikoql", args) as Record<string, unknown>;
  }

  /** SDK-06: once per client, verify the server's aikoql tool declares the
   * requested option fields. An old server (-32601) or a missing
   * tool/property/schema is VERSION_MISMATCH and no query is sent. Plain
   * queries never probe. */
  private async ensureQueryFeatures(mode: QueryMode | undefined, explain: boolean): Promise<void> {
    if (mode === undefined && !explain) return;
    if (!this.queryFeaturesChecked) {
      // one probe per client: concurrent option queries share the flight
      if (this.queryFeaturesFlight !== undefined) {
        await this.queryFeaturesFlight;
        if (!this.queryFeaturesChecked) {
          throw new McpError(
            ErrorCodes.VersionMismatch,
            "the aikoql options could not be verified",
          );
        }
        return this.checkQueryFeatures(mode, explain);
      }
      this.queryFeaturesFlight = (async () => {
        let tools: Array<{ name?: string; inputSchema?: unknown }>;
        try {
          tools = await this.listTools() as unknown as Array<{ name?: string; inputSchema?: unknown }>;
        } catch (e) {
        if (!(e instanceof McpError)) throw e;
        if (e.code === "IO" || e.code === ErrorCodes.Timeout || e.code === ErrorCodes.Unavailable) {
          throw e; // a transport failure is not a schema mismatch
        }
        throw new McpError(
          ErrorCodes.VersionMismatch,
          `tools/list failed, so the aikoql options cannot be verified: ${e.message}`,
        );
      }
      const tool = tools.find((t) => t.name === "aikoql");
      const schema = tool?.inputSchema;
      if (schema === undefined || schema === null || typeof schema !== "object") {
        throw new McpError(
          ErrorCodes.VersionMismatch,
          "the server's aikoql tool lists no inputSchema — the options cannot be verified",
        );
      }
      this.queryFeaturesSchema = schema as Record<string, unknown>;
      this.queryFeaturesChecked = true;
      })();
      await this.queryFeaturesFlight;
      this.queryFeaturesFlight = undefined;
    }
    return this.checkQueryFeatures(mode, explain);
  }

  /** The schema-shape checks shared by the probe paths (SDK-06). */
  private checkQueryFeatures(mode: QueryMode | undefined, explain: boolean): void {
    const props = this.queryFeaturesSchema?.properties;
    if (props === undefined || props === null || typeof props !== "object" ||
        Array.isArray(props)) {
      throw new McpError(
        ErrorCodes.VersionMismatch,
        "the server's aikoql inputSchema declares no properties — the options cannot be verified",
      );
    }
    const propsObj = props as Record<string, unknown>;
    if (mode !== undefined) {
      const m = propsObj.mode;
      if (m === undefined || m === null || typeof m !== "object" || Array.isArray(m)) {
        throw new McpError(
          ErrorCodes.VersionMismatch,
          "the server's aikoql tool has no mode option — upgrade the server or omit the mode",
        );
      }
      const enumValues = (m as Record<string, unknown>).enum;
      if (!Array.isArray(enumValues) || !enumValues.includes(mode)) {
        throw new McpError(
          ErrorCodes.VersionMismatch,
          `the server's aikoql tool has no ${JSON.stringify(mode)} in its mode enum`,
        );
      }
    }
    if (explain) {
      const e = propsObj.explain;
      if (e === undefined || e === null || typeof e !== "object" || Array.isArray(e) ||
          (e as Record<string, unknown>).type !== "boolean") {
        throw new McpError(
          ErrorCodes.VersionMismatch,
          "the server's aikoql tool declares no boolean explain option — upgrade the server or omit explain",
        );
      }
    }
  }

  /** Links two knowledge objects. */
  async relate(
    fromKoid: string,
    toKoid: string,
    relType: string,
    subject: string,
  ): Promise<unknown> {
    const args: Record<string, unknown> = { from: fromKoid, to: toKoid, rel_type: relType };
    if (subject !== "") args.subject = subject;
    return this.callTool("relate", args);
  }

  /** Walks the relationship graph from a KOID. */
  async traverse(
    koid: string,
    relType: string,
    subject: string,
    depth: number,
  ): Promise<unknown> {
    const args: Record<string, unknown> = { koid, depth };
    if (relType !== "") args.rel_type = relType;
    if (subject !== "") args.subject = subject;
    return this.callTool("traverse", args);
  }

  /** Returns the server health payload. */
  async health(): Promise<unknown> {
    return this.callTool("health");
  }

  /** Returns the typed schema-discovery profile (SDK-04); the raw payload
   * stays reachable through `raw`. */
  async discoverSchema(): Promise<SchemaProfile> {
    return decodeSchemaProfile(await this.callTool("discover_schema"));
  }

  /** Registers a source at runtime (admin only): name, kind and connection are required. The
   * server tests the connection before it stores anything. */
  async sourceRegister(p: SourceParams): Promise<unknown> {
    return this.callTool(...sourceArgs("register", p));
  }

  /** Changes a registered source; `expected_version` makes a stale update a conflict. */
  async sourceUpdate(p: SourceParams): Promise<unknown> {
    return this.callTool(...sourceArgs("update", p));
  }

  /** Removes a registered source; one an ontology still maps is refused FAILED_PRECONDITION. */
  async sourceRemove(name: string, tenant?: string): Promise<unknown> {
    return this.callTool(...sourceArgs("remove", { name, tenant }));
  }

  /** The scope's sources, configured and registered, without their secrets. */
  async sourceList(tenant?: string): Promise<unknown> {
    return this.callTool(...sourceArgs("list", { tenant }));
  }

  /** Returns the server's metrics. */
  async metrics(): Promise<Metrics> {
    const raw = await this.callTool("metrics");
    return raw as Metrics;
  }

  /** Returns the full lineage of a fact (versions + events). */
  async trace(koid: string, subject: string): Promise<unknown> {
    const args: Record<string, unknown> = { koid };
    if (subject !== "") args.subject = subject;
    return this.callTool("trace", args);
  }

  /** Returns the explanation payload for a KO version. */
  async explain(koid: string, subject: string, version?: number): Promise<unknown> {
    const args: Record<string, unknown> = { koid };
    if (version !== undefined) args.version = version;
    if (subject !== "") args.subject = subject;
    return this.callTool("explain", args);
  }

  /** Opens a transaction. With no id a random 32-hex id is generated;
   * passing one retries the same begin idempotently (P5-M20). */
  async begin(txnId?: string): Promise<Tx> {
    const id = txnId ?? randomBytes(16).toString("hex");
    await this.callTool("txn_begin", { txn_id: id });
    return new Tx(this, id);
  }
}

/** Runs `fn` under a response deadline: elapsed → the frozen retryable
 * TIMEOUT. A late response afterwards is harmless — id correlation skips
 * it on the next call (self-healing). */
export async function withDeadline<T>(
  ms: number,
  fn: (signal: AbortSignal) => Promise<T>,
): Promise<T> {
  const ctrl = new AbortController();
  const timer = setTimeout(() => ctrl.abort(), ms);
  try {
    return await fn(ctrl.signal);
  } catch (e) {
    if (ctrl.signal.aborted) throw McpError.deadline();
    throw e;
  } finally {
    clearTimeout(timer);
  }
}

/** The tools/call result frame's payload. The frame's isError decides failure, never the
 * payload's own field names (SDK-03): true fails; false, absent or null succeeds; any other value
 * is malformed (McpError JSON). The text is the first content element that is an object with a
 * string `text` (other blocks are skipped; "" when there is none); structuredContent is not read. A
 * success is that text whole; a failure is the server's {ok: false, error: {...}} envelope as
 * McpError, each field read on its own, or INTERNAL when the text is not that envelope. The failed
 * text is kept exactly as `McpError.raw`. */
export function decodeToolEnvelope(name: string, result: unknown): unknown {
  if (!isObject(result)) throw McpError.json(`tool ${name} answered a result that is not an object`);
  const content = Array.isArray(result.content) ? result.content : [];
  const block = content.find((b): b is { text: string } => isObject(b) && typeof b.text === "string");
  const text = block?.text ?? "";
  if (result.isError === true) throw toolFailure(name, text);
  if (result.isError !== undefined && result.isError !== null && result.isError !== false) {
    throw McpError.json(`tool ${name} answered isError ${JSON.stringify(result.isError)}, not a boolean`);
  }
  try {
    return parsePayload(text);
  } catch (e) {
    throw McpError.json(String(e));
  }
}

/** A tool's JSON payload. A number outside f64's range (JSON.parse reads it as Infinity) is
 * refused: no SDK hands a caller a value it did not send. */
function parsePayload(text: string): unknown {
  return JSON.parse(text, (_key, value: unknown) => {
    if (typeof value === "number" && !Number.isFinite(value)) {
      throw new SyntaxError("the payload holds a number outside f64's range");
    }
    return value;
  }) as unknown;
}

/** A failed tool's text as McpError: the {ok: false, error: {...}} envelope's fields, each read on
 * its own (code only as a non-empty string, else INTERNAL), or INTERNAL when the text is not that
 * envelope. `raw` is the text exactly. */
function toolFailure(name: string, text: string): McpError {
  let e: Record<string, unknown> | undefined;
  try {
    const parsed = JSON.parse(text) as unknown;
    if (isObject(parsed) && parsed.ok === false && isObject(parsed.error)) e = parsed.error;
  } catch {
    // not the error envelope: an INTERNAL failure below
  }
  const str = (v: unknown): string => (typeof v === "string" ? v : "");
  const err = e
    ? new McpError(str(e.code) || ErrorCodes.Internal, str(e.message), e.retryable === true, str(e.suggestion), str(e.leader) || undefined)
    : new McpError(ErrorCodes.Internal, `tool ${name} failed without an error envelope`, false, "");
  err.raw = text;
  return err;
}

/** The identity the server says a session runs as (SDK-07). `identity_source` is "token" when the
 * server assigned it from --tcp-token (TCP; a client cannot change it) and "client" when it is
 * the stdio caller's own. */
export interface SessionIdentity {
  agent_id: string;
  run_id: string | null;
  tenant: string | null;
  roles: string[];
  identity_source: string;
}

/** The session identity an initialize result (`_meta.session`) or a session/init result
 * (`session`) reports; null when it reports none. */
export function decodeSessionIdentity(result: unknown): SessionIdentity | null {
  const r = (result ?? {}) as { session?: unknown; _meta?: { session?: unknown } | null };
  const s = (isObject(r.session) ? r.session : r._meta?.session) as Record<string, unknown> | undefined;
  if (!isObject(s)) return null;
  const text = (v: unknown): string | null => (typeof v === "string" ? v : null);
  // each member on its own: a wrong type reads as unset; an empty tenant/run_id is unset
  return {
    agent_id: text(s.agent_id) ?? "",
    run_id: text(s.run_id) || null,
    tenant: text(s.tenant) || null,
    roles: Array.isArray(s.roles) ? s.roles.filter((x): x is string => typeof x === "string") : [],
    identity_source: text(s.identity_source) ?? "",
  };
}

function isObject(v: unknown): v is Record<string, unknown> {
  return typeof v === "object" && v !== null && !Array.isArray(v);
}

/** Bounds one listing: a server that never stops sending new cursors gets INTERNAL, not unbounded
 * work (SDK-02). */
export const MAX_TOOL_PAGES = 256;

/** One tool as the server lists it (SDK-02). */
export interface ToolInfo {
  name: string;
  description: string;
  inputSchema: unknown;
}

/** One MCP tools/list result page: its tools (an entry without a string name is skipped) and the
 * next page's cursor (null on the last). A page without a tools array throws McpError INTERNAL. */
export function decodeToolsPage(result: unknown): { tools: ToolInfo[]; next: string | null } {
  const list = isObject(result) ? result.tools : undefined;
  if (!Array.isArray(list)) throw new McpError(ErrorCodes.Internal, "tools/list answered without a tools list", false, "");
  const tools: ToolInfo[] = [];
  for (const t of list) {
    if (!isObject(t) || typeof t.name !== "string" || t.name === "") continue;
    tools.push({
      name: t.name,
      description: typeof t.description === "string" ? t.description : "",
      inputSchema: "inputSchema" in t ? t.inputSchema : {}, // {} only when absent: null stays null
    });
  }
  const next = (result as Record<string, unknown>).nextCursor;
  if (next !== undefined && next !== null && typeof next !== "string") {
    // a cursor that is not a string is malformed: ending the listing there would hide tools
    throw new McpError(ErrorCodes.Internal, "tools/list answered with a nextCursor that is not a string", false, "");
  }
  return { tools, next: next ? next : null };
}

/** The names in `required` the listing lacks, in the order asked, each once. */
/** The fields of a source registration call (AIKOQL-001). Empty strings are left out;
 * `options` carries the server's other settings (sample_limit, max_containers, timeout_secs,
 * import_max_rows, profile_max_bytes, exclude, reveal) and may not name a typed field. */
export interface SourceParams {
  name?: string;
  kind?: string;
  /** A reference: `env:NAME` or `file:/path`. A literal is refused before anything is sent. */
  connection?: string;
  tenant?: string;
  database?: string;
  expected_version?: number;
  /** Update only: sends `database: null`, which clears the stored database. */
  clear_database?: boolean;
  options?: Record<string, unknown>;
}

const SOURCE_TYPED = ["name", "kind", "connection", "tenant", "database", "expected_version"] as const;

/** The tool and arguments a typed source call sends. (corpus surface source_args) */
export function sourceArgs(op: string, p: SourceParams): [string, Record<string, unknown>] {
  const bad = (why: string) => new McpError("INVALID_ARGUMENT", `source_${op}: ${why}`);
  if (!["register", "update", "remove", "list"].includes(op)) throw bad("unknown operation");
  const given = (v: unknown) => v !== undefined && v !== null && v !== "";
  if (op !== "list" && !given(p.name)) throw bad("name is required");
  if (op === "register" && !(given(p.kind) && given(p.connection))) throw bad("kind and connection are required");
  if (given(p.connection) && !(typeof p.connection === "string" && (p.connection.startsWith("env:") || p.connection.startsWith("file:")))) {
    // the value may be a secret: it is not repeated
    throw bad("connection must be a reference, env:NAME or file:/path; a literal is not sent");
  }
  if (p.clear_database && op !== "update") throw bad("clear_database is for update only");
  if (p.clear_database && given(p.database)) throw bad("set database or clear_database, not both");
  const options = p.options ?? {};
  if (Object.keys(options).length > 0 && (op === "remove" || op === "list")) throw bad("takes no options");
  for (const k of Object.keys(options)) {
    if ((SOURCE_TYPED as readonly string[]).includes(k) || k === "clear_database") throw bad(`options may not set ${k}`);
  }
  const args: Record<string, unknown> = {};
  const keep: readonly string[] =
    op === "register" ? SOURCE_TYPED.slice(0, 5) : op === "update" ? SOURCE_TYPED : op === "remove" ? ["name", "tenant"] : ["tenant"];
  for (const k of keep) {
    const v = (p as Record<string, unknown>)[k];
    if (given(v)) args[k] = v;
    else if (k === "database" && p.clear_database) args[k] = null;
  }
  Object.assign(args, options);
  return [`source_${op}`, args];
}

export function missingTools(listed: ToolInfo[], required: string[]): string[] {
  const have = new Set(listed.map((t) => t.name));
  const missing: string[] = [];
  for (const name of required) {
    if (!have.has(name)) {
      missing.push(name);
      have.add(name); // each name once
    }
  }
  return missing;
}
