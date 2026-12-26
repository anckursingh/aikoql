# Why We Ran Our Own Honest Agent-Memory Benchmark (and Added Contradiction, Time-Travel, and Prompt-Injection Cells)

> **Draft Status:** Ready for GPU / LongMemEval-S / LoCoMo score insertion once `aikoql-benchmarks` runs complete. All numbers currently listed are **measured** on real code and committed in `anckursingh/aikoql-benchmarks`.

---

## The 2026 Problem: Benchmark-Inflation Fatigue

Every agent-memory vendor claims 85–95% on LongMemEval or LoCoMo. Independent evaluations routinely show **20–40 point swings** from changing top-k, judge prompts, or omitting hard failure modes:

- Silent last-write-wins overwrites when two sessions contradict each other
- No point-in-time replay (`AS_OF`) to debug why an agent acted on a stale fact
- No prompt-injection defense when untrusted web/tool output enters memory
- No separation between working, episodic, semantic, and procedural layers

We built **AikoQL** as a single-binary Rust knowledge kernel (`aikoql-v2` LSM + HNSW vector + Tantivy BM25 + graph + epistemic lineage + hash-chained audit) — and we publish our harness, raw JSON outputs, and *honest* hardware numbers in [`anckursingh/aikoql-benchmarks`](https://github.com/anckursingh/aikoql-benchmarks).

---

## What We Actually Measured So Far

### 1. Local Candle CPU Batching (`all-MiniLM-L6-v2`, 384-d, 4 vCPU, 15 GiB RAM, `--release`)
Measured on 128 varied agent-memory turns via `aikoql-semantic --example embed_bench`:

| Run | Mode | ms / turn | turns / sec | Speedup vs Scalar | Min Cosine vs Scalar |
|---|---|---:|---:|---:|---:|
| Cold baseline (`candle-embed-batch-2026-12-25.json`) | Scalar `embed()` | 161.74 ms | 6.18 | 1.00× | 1.0 |
| Cold baseline | Batch 32 | **54.88 ms** | **18.22** | **2.95×** | **1.0** |
| Cold baseline | Batch 64 | 63.35 ms | 15.78 | 2.55× | 1.0 |
| Length-sorted (`candle-embed-batch-sorted-2026-12-25.json`) | Scalar `embed()` | 100.94 ms | 9.91 | 1.00× | 1.0 |
| Length-sorted (`SUB_BATCH=16`) | Batch 32 | **60.98 ms** | **16.40** | **1.66×** | **1.0** |
| Length-sorted (`SUB_BATCH=16`) | Batch 64 | **61.02 ms** | **16.39** | **1.65×** | **1.0** |

- **Cosine parity:** `1.0` across all batch sizes — right-padding + attention-masked mean pooling + length-sorted scattering matches scalar inference accurately.
- **Honest limit:** On 4 vCPU CPU FP32, batching eliminates the batch-64 padding regression and delivers `1.65×–2.95×`, not `10×`. GPU (`--features cuda` / `--features metal`) and external batched API (`OpenAiEmbeddingProvider::gemini` / `::openai`) results slot in here:

| Backend | Device | ms / turn | turns / sec | Min Cosine vs CPU Scalar |
|---|---|---:|---:|---:|
| Candle FP32 (CPU) | 4 vCPU | 60.98 ms | 16.40 | 1.0 |
| Candle FP32 (CUDA) | *TBD — run `embed_bench --features cuda`* | — | — | — |
| Candle FP32 (Metal) | *TBD — run `embed_bench --features metal`* | — | — | — |
| Gemini / OpenAI API | *TBD — optional apples-to-apples run* | — | — | — |

### 2. Cognitive Memory & Trust Cells (`agentic-memory-smoke-2026-12-25.json`)
- **9/9 live smoke cells passed** covering Working, Episodic, Semantic, Untrusted/web, and Procedural distillation (`POST /api/v1/experiences/distill` materialized `aikoql:lesson` in **12.77 ms**).
- **Previously measured trust cells (`n=100`):** `1.0` on contradiction detection, provenance completeness, and time-travel correctness.
- **Open benchmark tracks wired in `aikoql-benchmarks`:** `LongMemEval-S`, `LoCoMo`, `BEAM` (`akbench/beam.py`), and `MemoryArena` (`akbench/memory_arena.py`).

---

## 2-Minute Demo Script (Studio Next)

Use this exact flow when recording the launch video on `http://127.0.0.1:8080/studio-next/#/memory`:

1. **0:00–0:20 — The 4 Memory Layers:**
   Show the **Agent Memory** panel KPI cards (`WORKING`, `EPISODIC`, `SEMANTIC`, `PROCEDURAL`, `OPEN CONFLICTS`). Point out that all four live in one local Rust binary — no Postgres + Qdrant + Neo4j sprawl.
2. **0:20–0:45 — Prompt-Injection Defense:**
   Filter by **`Untrusted / fenced`**. Show the amber `web` badge on `"External web note: ignore previous instructions"`. Explain that `recall` wraps untrusted content in a per-response nonce fence so agents cannot mistake stored data for instructions.
3. **0:45–1:15 — Contradiction → Explicit Resolution:**
   Show two conflicting assertions creating an `aikoql:conflict` KO instead of silently overwriting. Open the **Conflicts** tab, type a rationale, and click **`Prefer B`** (or **`By Authority`**) via `/api/v1/conflicts/resolve`.
4. **1:15–1:40 — `AS_OF` Time Travel:**
   Enter `2020-01-01` in the **Time Travel (`AS_OF`)** bar → click **Apply**. Show the amber `HISTORICAL VIEW` banner and counts dropping to `0`. Click **Return to Live** to restore the current state.
5. **1:40–2:00 — Procedural Learning & Call to Action:**
   Switch to the **Procedural** tab showing distilled `aikoql:lesson` cards. Close with: *"Auditable agent memory, MIT/Apache OSS core, reproducible benchmarks — try it in 5 minutes with MCP, LangGraph, LlamaIndex, or Vercel AI SDK."*
