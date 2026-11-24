---
title: Getting Started
description: Install and run aikoql in 5 minutes
---

# Getting Started

## CLI Commands

```
aikoql comes with 16 CLI commands:
  shell [DB]             Interactive knowledge shell
  serve [OPTIONS] [DB]   Start MCP server (stdio by default; --listen for TCP)
  query <AIKOQL> [DB]    Run one aikoql statement (CREATE/MATCH/...)
  explain <KOID> [DB]    Explain an object (provenance + evidence)
  schema [DB]            List types in the knowledge base
  index [DB]             Storage/index statistics
  status [DB]            Health, metrics, and ABI version of a knowledge base
  ingest-dir [PATH] [DB] Ingest directory into knowledge base
  report [PATH]          Print knowledge report for directory (read-only)
  backup [DB]            Create verified backup
  restore BACKUP [DB]    Restore from backup
  audit [DB]             Print encryption compliance report
  keygen [PATH]          Generate master encryption key
  import <SOURCE> [ARGS] Import from postgres / sqlite / mongodb / neo4j
  model install [MODEL]  Install an embedding model for offline use
  hash-password PASSWORD Print an argon2id hash for [auth].users
```

### Ingest a Codebase

```bash
# Analyze any directory without storing (read-only report)
aikoql report ~/my-project

# Ingest and store as Knowledge Objects
aikoql ingest-dir ~/my-project ./kb
```

A fresh path creates an **aikoql-v2** database directory — the only engine
since 2026-09-07. Legacy `*.redb` files and v1 WALs are no longer readable:
opening one fails closed with an explicit error.

Every entity (file, module, function, test, section) becomes its own Knowledge
Object with kernel relationships between them (`depends_on`, `implements`,
`tested_by`). The directory is stored as a parent KO that `contains` one File
KO per source file, and each File KO `contains` its entities — every entity is
reachable from the root of the graph. Re-ingesting the same path is idempotent
— it updates in place.

The ingest engine classifies every file:
- `.md` → Markdown Knowledge Compiler (sections, ADRs, facts)
- `.rs` → Rust Code Parser (DEPENDS_ON, IMPLEMENTS, TESTED_BY)
- Mixed sources → Merged + deduplicated + staleness-checked

## Installation

### npm (recommended for MCP clients)

```bash
npm install -g @aikoql/aikoql
aikoql --version
```

First run downloads the pinned platform binary from GitHub Releases and
verifies its SHA-256 — npm@X always executes native binary X.

### Download Binary

aikoql ships as a single, self-contained binary. No dependencies, no installers.

**Windows:**
```bash
curl -LO https://github.com/anckursingh/aikoql/releases/download/v0.5.2/aikoql.exe
.\aikoql.exe --help
```

**Linux (static musl — any distro):**
```bash
curl -LO https://github.com/anckursingh/aikoql/releases/download/v0.5.2/aikoql-linux-musl
chmod +x aikoql-linux-musl && mv aikoql-linux-musl /usr/local/bin/aikoql
```

A glibc build (`aikoql-linux`) is also available for distros that prefer dynamic linking.

**macOS (Apple Silicon / Intel):**
```bash
# Apple Silicon
curl -LO https://github.com/anckursingh/aikoql/releases/download/v0.5.2/aikoql-macos-arm64
chmod +x aikoql-macos-arm64 && mv aikoql-macos-arm64 /usr/local/bin/aikoql

# Intel
curl -LO https://github.com/anckursingh/aikoql/releases/download/v0.5.2/aikoql-macos
chmod +x aikoql-macos && mv aikoql-macos /usr/local/bin/aikoql
```

### Docker (multi-arch: amd64 + arm64)

```bash
docker pull ghcr.io/anckursingh/aikoql:0.5.2

docker run -d --name aikoql \
  -e AIKOQL_TCP_TOKEN=changeme:acme:admin \
  -v aikoql_data:/data \
  ghcr.io/anckursingh/aikoql:0.5.2
```

`AIKOQL_TCP_TOKEN` is required — TCP auth is fail-closed
(`TOKEN[:TENANT[:ROLES]]`). State lives under the `/data` volume (the
`aikoql-v2` database directory, models in `/data/models`, agent memory in
`/data/memory`). Tags: `0.5.2` (pin this), `0.3`, `latest`.

Without TLS the server binds loopback-only inside the container (plaintext
bearer tokens never leave it), so published ports don't reach it — probe and
use it from inside:

```bash
docker exec aikoql curl -fsS http://127.0.0.1:9091/health
docker exec aikoql aikoql --version
docker exec aikoql aikoql model install --model-dir /data/models   # optional: the default models, offline (about 424 MB)
```

Or start the container with `-e AIKOQL_MODEL_AUTO_INSTALL=1` and it fetches
the default models into `/data/models` (the volume) on first start. Images up to
0.2.3 ignore `--model-dir` in `model install` without a model id — there,
use `aikoql model install sentence-transformers/all-MiniLM-L6-v2 --model-dir /data/models`.

With a certificate the image publishes its MCP port like any database image —
mount it and set `AIKOQL_TLS_CERT` / `AIKOQL_TLS_KEY`:

```bash
docker run -d --name aikoql -p 9090:9090 \
  -v /path/to/certs:/certs:ro \
  -e AIKOQL_TLS_CERT=/certs/server.pem -e AIKOQL_TLS_KEY=/certs/server.key \
  -e AIKOQL_TCP_TOKEN=changeme:acme:admin \
  -v aikoql_data:/data \
  ghcr.io/anckursingh/aikoql:0.5.2
```

Clients connect over TLS (Rust `Client::dial_tls`, Python `tls=`, Go
`WithTLS`, TypeScript `{ tls }`, Java `dial(addr, sslContext)`); the
certificate must name the host they dial. The HTTP port (9091 — login, query
API, Studio, `/health`) serves HTTPS with the same certificate and is
published only when armed too: `-p 9091:9091 -e AIKOQL_ALLOW_REMOTE_HTTP=1
-e AIKOQL_ADMIN_PASSWORD=…`.

Without TLS, for MCP over TCP from another process, share the container's
network namespace (`docker run --rm --network container:aikoql ...`); for MCP
stdio from the host, use the npm binary instead. A compose file
(`docker-compose.release.yml`) exists for production deploys.

### Verify

```bash
aikoql --version
# aikoql 0.5.2
```

## 5-Second Start

### Interactive Shell

```bash
aikoql shell :memory:
```
```
aikoql> CREATE Person name == "Alice", role == "Architect"
Created: 019fdc... (v1)

aikoql> MATCH Person RETURN *
── 1 row(s) ──
  019fdc...  v1  Person   Alice Architect

aikoql> .tables
  Person

aikoql> .exit
Bye.
```

### MCP Server (stdio mode)

```bash
aikoql serve ./my-knowledge
```

Connects via stdin/stdout — perfect for Claude Code, VS Code, and other MCP clients. Add to your MCP config:

```json
{
  "mcpServers": {
    "aikoql": {
      "command": "aikoql",
      "args": ["serve", "./my-knowledge"]
    }
  }
}
```

### TCP Server + Web UI

TCP mode requires at least one auth token (`TOKEN[:TENANT[:ROLE1,ROLE2[,agent=NAME]]]`; `agent=NAME` names the agent); clients
pass it as `params.token` to MCP `initialize`.

```bash
aikoql serve --listen 127.0.0.1:9090 --tcp-token mytoken:acme:admin \
  --metrics-addr 127.0.0.1:9091 ./my-knowledge
```

- MCP endpoint: `tcp://127.0.0.1:9090` (token auth required)
- Graph Browser: `http://127.0.0.1:9091/ui`
- REST API: `http://127.0.0.1:9091/api/v1/`
- Health check: `http://127.0.0.1:9091/health`

## First Commands

### Using the REST API

```bash
# Create an object
curl -X POST http://127.0.0.1:9091/api/v1/remember \
  -H 'Content-Type: application/json' \
  -d '{"type_name":"Note","properties":{"body":"Hello aikoql"}}'

# Search
curl -X POST http://127.0.0.1:9091/api/v1/aikoql \
  -H 'Content-Type: application/json' \
  -d '{"query":"MATCH Note RETURN *"}'

# Schema discovery
curl http://127.0.0.1:9091/api/v1/schema
```

### Using the Shell

```bash
# Open a database (fresh path = aikoql-v2 directory)
aikoql shell ./kb

# Create objects
aikoql> CREATE Employee name == "Alice", dept == "Engineering", salary == 125000

# Search
aikoql> MATCH Employee WHERE dept == "Engineering" RETURN name, salary

# Backup
aikoql> .backup

# See all commands
aikoql> .help
```

## Embeddings (Optional)

Semantic search (`MATCH ... USING EMBEDDING`) runs fully offline — the server
never downloads models at runtime unless you ask it to. Install the default
models once (the embedder, a reranker and an entity tagger, about 424 MB; `aikoql model install ORG/NAME` installs just one):

```bash
aikoql model install
```

or let `serve` fetch it on its first start with `AIKOQL_MODEL_AUTO_INSTALL=1`
(missing default models are downloaded once; later starts load them locally).
Downloads honour `HF_ENDPOINT` (a mirror) and `HF_HOME` (the cache).
Without an installed model, `serve` still starts and `/health` reports
`semantic: {"state": "unavailable"}` together with the install command (or,
with the flag, why the download failed).
Point `--embedding-provider http` + `--embedding-base-url` at an
Ollama/OpenAI-compatible endpoint to use a remote model instead
(`ollama` is an alias of `http`; providers are `candle` | `http` | `ollama`).

## Connecting from Code

MCP is the blessed integration surface (P3-M9): first-party SDKs exist for
Python, TypeScript, Go, and Java; any other language uses its standard MCP
client.

### Python
```python
from aikoql import Agent
db = Agent.connect("./kb")  # embedded — fresh path = aikoql-v2 database directory
# or server mode: Agent.connect("localhost:9090", token="your-tcp-token")
result = db.remember("Note", {"body": "Hello"})
```

### TypeScript, Go, Java

First-party packages: `@aikoql/client` (TypeScript), the Go module, and the
Java client (`com.aikoql.client`) — see `crates/sdk/` for each. They speak
the same MCP wire, so a plain MCP client also works:

```typescript
import { Client } from '@modelcontextprotocol/sdk/client/index.js';
import { StdioClientTransport } from '@modelcontextprotocol/sdk/client/stdio.js';
const client = new Client({ name: 'my-agent', version: '1.0.0' });
await client.connect(new StdioClientTransport({ command: 'aikoql', args: ['serve', './kb'] }));
const result = await client.callTool({ name: 'remember', arguments: { type_name: 'Note', properties: { body: 'Hello' } } });
```

## Encryption (Optional)

Enable encryption at rest (v0.2 — wired end-to-end into `serve`):

```bash
# Generate a master key (v2 envelope; passphrase from env, or generated + printed once)
export AIKOQL_PASSPHRASE="your-secure-passphrase"
aikoql keygen ./aikoql.key

# Configure encryption + field-level policies
cat > aikoql.toml <<'EOF'
[encryption]
enabled = true
key_path = "./aikoql.key"

[encryption.policies]
employee = ["salary", "ssn"]
EOF

# Start — wrong/missing passphrase fails closed, never silent plaintext
aikoql serve --listen :9090 --tcp-token mytoken:acme:admin --metrics-addr :9091 ./encrypted-kb
```

See [Encryption Guide](/docs/guides/encryption) for details on key hierarchy, field-level encryption, restart behavior, and compliance.

## Storage

One engine: **aikoql-v2** (segmented LSM, bounded memory + recovery). The
redb and v1 engines were decommissioned (S-02), and there is no backend
knob — no `--backend` flag, no `AIKOQL_BACKEND`, no `storage.backend` key.
Details in [Architecture](/docs/architecture), historical numbers in
[Benchmarks](/docs/benchmarks).

## Next Steps

- [Architecture Overview](/docs/architecture) — Understanding the Knowledge OS
- [Benchmarks](/docs/benchmarks) — The certified cross-engine matrix
- [API Reference](/docs/api-reference) — All endpoints and tools
- [Import Data](/docs/guides/import) — PostgreSQL, SQLite, MongoDB, Neo4j
- [Programs-as-KOs](/docs/guides/programs) — Deploy your first knowledge program
- [Development](/docs/development) — Build and test from source
