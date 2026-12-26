# 5-Minute Agent Memory Quickstarts (AikoQL)

Copy-paste templates to wire **AikoQL** as an auditable, local-first agentic memory layer (working, episodic, semantic, and procedural memory with conflict detection, `AS_OF` time travel, and nonce-fenced untrusted content).

## Prerequisites (All Templates)

Start a single-binary local server:

```bash
AIKOQL_ADMIN_PASSWORD="change-me" \
AIKOQL_TCP_TOKEN="dev-token:local:admin,agent=quickstart" \
aikoql serve --listen 127.0.0.1:9090 --metrics-addr 127.0.0.1:8080 ./memory-db
```

---

## 1. MCP (Claude Desktop / Cursor / Antigravity)

Add to your MCP config (`claude_desktop_config.json` or `.cursor/mcp.json`):

```json
{
  "mcpServers": {
    "aikoql": {
      "command": "aikoql",
      "args": ["mcp", "--db", "./memory-db", "--profile", "core"]
    }
  }
}
```

Use the core tools directly:
- `remember` / `remember_facts` — stores working, episodic, or semantic memory with provenance (`conflict` created instead of silent overwrite).
- `recall { query, memory_type?, max_tokens?, trust?, graph_boost? }` — hybrid vector + BM25 + graph-boosted recall fitted to `max_tokens` (`tokens_used` and `token_budget` returned). Untrusted entries are wrapped with `fence.nonce`.
- `resolve_conflict { koid, decision, rationale }` — resolve contradictions explicitly (`resolved_a_preferred | resolved_b_preferred | resolved_both_valid | resolved_replaced`).

---

## 2. LangGraph (Python)

```python
import requests

AIKOQL_URL = "http://127.0.0.1:8080"
HEADERS = {"X-Aikoql-Csrf": "1", "Content-Type": "application/json"}

session = requests.Session()
session.post(f"{AIKOQL_URL}/api/login", json={"username": "admin", "password": "change-me"}, headers=HEADERS).raise_for_status()


def recall_memory(query: str, memory_type: str | None = None, max_tokens: int = 1200) -> dict:
    payload = {"query": query, "max_tokens": max_tokens, "graph_boost": True}
    if memory_type:
        payload["memory_type"] = memory_type
    r = session.post(f"{AIKOQL_URL}/api/v1/recall", json=payload, headers=HEADERS, timeout=15)
    r.raise_for_status()
    return r.json()


def distill_lesson(goal: str, action: str, outcome: str, confidence: float = 0.9) -> dict:
    payload = {
        "goal": goal,
        "action": action,
        "outcome": outcome,
        "confidence": confidence,
        "evidence": [{"source_artifact": "langgraph-run", "method": "agent_trajectory"}],
    }
    r = session.post(f"{AIKOQL_URL}/api/v1/experiences/distill", json=payload, headers=HEADERS, timeout=15)
    r.raise_for_status()
    return r.json()


def memory_node(state: dict) -> dict:
    recalled = recall_memory(state["user_message"], max_tokens=1000)
    return {**state, "memory_context": recalled.get("items", []), "memory_fence": recalled.get("fence")}
```

---

## 3. LlamaIndex (Python)

```python
from typing import Any
import requests


class AikoQLMemoryClient:
    def __init__(self, base_url: str = "http://127.0.0.1:8080", username: str = "admin", password: str = "change-me"):
        self.base_url = base_url.rstrip("/")
        self.headers = {"X-Aikoql-Csrf": "1", "Content-Type": "application/json"}
        self.session = requests.Session()
        self.session.post(
            f"{self.base_url}/api/login",
            json={"username": username, "password": password},
            headers=self.headers,
            timeout=10,
        ).raise_for_status()

    def retrieve(self, query: str, k: int = 8, memory_type: str | None = None) -> list[dict[str, Any]]:
        body: dict[str, Any] = {"query": query, "k": k, "max_tokens": 1500}
        if memory_type:
            body["memory_type"] = memory_type
        r = self.session.post(f"{self.base_url}/api/v1/recall", json=body, headers=self.headers, timeout=15)
        r.raise_for_status()
        return r.json().get("items", [])

    def time_travel(self, aikoql_type: str, as_of_iso: str, limit: int = 25) -> list[dict[str, Any]]:
        q = f'MATCH {aikoql_type} AS_OF "{as_of_iso}" LIMIT {limit} RETURN *'
        r = self.session.get(f"{self.base_url}/api/aikoql", params={"query": q}, headers=self.headers, timeout=15)
        r.raise_for_status()
        return r.json().get("rows", [])
```

---

## 4. Vercel AI SDK (TypeScript / Node 22)

```ts
const AIKOQL_URL = process.env.AIKOQL_URL ?? "http://127.0.0.1:8080";
const CSRF_HEADERS = { "X-Aikoql-Csrf": "1", "Content-Type": "application/json" };

export async function recallAikoql(
  cookie: string,
  query: string,
  opts: { memoryType?: "working" | "episodic" | "semantic" | "procedural"; maxTokens?: number } = {}
) {
  const res = await fetch(`${AIKOQL_URL}/api/v1/recall`, {
    method: "POST",
    headers: { ...CSRF_HEADERS, Cookie: cookie },
    body: JSON.stringify({
      query,
      memory_type: opts.memoryType,
      max_tokens: opts.maxTokens ?? 1200,
      graph_boost: true,
    }),
  });
  if (!res.ok) throw new Error(`AikoQL recall failed: ${res.status} ${await res.text()}`);
  return res.json();
}

export async function resolveConflict(
  cookie: string,
  koid: string,
  decision: "resolved_a_preferred" | "resolved_b_preferred" | "resolved_both_valid",
  rationale: string
) {
  const res = await fetch(`${AIKOQL_URL}/api/v1/conflicts/resolve`, {
    method: "POST",
    headers: { ...CSRF_HEADERS, Cookie: cookie },
    body: JSON.stringify({ koid, decision, rationale }),
  });
  if (!res.ok) throw new Error(`Conflict resolve failed: ${res.status} ${await res.text()}`);
  return res.json();
}
```

---

## Next Step
Open **Studio Next** at `http://127.0.0.1:8080/studio-next/#/memory` to inspect Working, Episodic, Semantic, and Procedural counts, filter untrusted/fenced memories, run `AS_OF` time travel, and resolve conflicts interactively.
