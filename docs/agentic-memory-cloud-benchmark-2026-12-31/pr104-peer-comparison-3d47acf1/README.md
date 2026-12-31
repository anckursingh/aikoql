# AIKOQL, Mem0 and Graphiti on agent memory

This PR #104 benchmark used 60 frozen synthetic workstreams, two 12-case stress variants of that set, and a shared Codex reader. The primary comparison measures retrieval of source text. A separate two-note probe exercises native memory extraction. The cases have already informed AIKOQL tuning, so treat this as regression evidence.

## What ran

- **AIKOQL PR #104** used scoped MCP observation and text-only recall (`fusion: text`) from engine commit `3d47acf15a9c0fc5bc42c0d1ccf6db31a94237d5`. The two AIKOQL arms share the same ranked source IDs. The full-source arm looks up their original bodies in the fixture. The compact arm passes source IDs and the server's fenced excerpts to the reader. The server response had a 768-token estimated budget.
- **Mem0 OSS 2.2.1** stored each note with `infer=False` in local Qdrant via the official SDK. Search used its vector path with local BGE-M3 embeddings. The optional FastEmbed keyword path and spaCy lemmatization were absent from this installation. [Mem0 storage and extraction](https://docs.mem0.ai/core-concepts/how-it-works)
- **Graphiti 1.0.1** stored unchanged text as Neo4j episodes and used its group-filtered episode full-text search. This arm used the same reference timestamp on every episode, so historical answers depended on dates in the retrieved text. Native graph extraction ran separately below. [Graphiti search and scope](https://help.getzep.com/v2/graphiti/getting-started/migrating-to-1-0)
- Each arm requested up to four sources per question and sent its returned context to the same Codex model, `gpt-6.2-sol`. A strict pass required the expected answer status, values and exact source IDs. For the peer backends, the first case's source set matched after reopening the client and a query against an empty group returned no results.

## Held-out results

| Arm | Strict answers | Required sources | Memory context bytes | Codex uncached input tokens | Median retrieval |
|---|---:|---:|---:|---:|---:|
| AIKOQL compact | 60/60 | 50/50 | 44,771 | 28,071 | 6.60 ms |
| AIKOQL full sources | 60/60 | 50/50 | 25,235 | 17,706 | 6.60 ms |
| Mem0 vector | 60/60 | 50/50 | 25,370 | 17,741 | 60.92 ms |
| Graphiti episodes | 60/60 | 50/50 | 25,270 | 17,784 | 6.49 ms |

Every arm passed all ten cases in each family, covering revisions, supersessions, conflicts, historical questions, two-source questions, and abstentions. Source coverage counts the 50 cases that require sources. Every reader batch completed with usage data. [Held-out cases and telemetry](evidence/heldout-v1.json)

The AIKOQL compact context used 77% more bytes and 59% more uncached reader input than sending the same selected short notes in full. All four arms tied on answer quality. Context bytes count only the retrieved text and metadata passed to the reader. Codex input telemetry includes the rest of the harness prompt and is affected by cache hits. The retrieval timings are one local run with different execution paths and exclude model answering and initial ingestion. Neo4j 5.26.34 ran in Docker and Mem0 search included the local embedding call.

## Duplicate stress

| Arm | Exact duplicate strict | Exact required sources | Near-duplicate strict | Near-duplicate required sources |
|---|---:|---:|---:|---:|
| AIKOQL compact | 10/12 | 8/10 | 2/12 | 0/10 |
| AIKOQL full sources | 10/12 | 8/10 | 2/12 | 0/10 |
| Mem0 vector | 4/12 | 2/10 | 4/12 | 2/10 |
| Graphiti episodes | 2/12 | 0/10 | 2/12 | 0/10 |

Source coverage requires the full expected set. Each stress fixture includes two abstention cases with no required sources. All four arms answered those correctly. In the near-duplicate fixture both AIKOQL formats returned stale values in two answers. A wider AIKOQL-only run in round two recovered 12/12 on each stress fixture at up to 12 sources. The wider near-duplicate pass used about 2.6× the compact context estimate of the earlier narrow pass. [Exact duplicate evidence](evidence/stress-v1.json), [near-duplicate evidence](evidence/near-duplicate-v1.json), [round-two widening sweep](../pr104-round2-3d47acf1/README.md)

Repeating the exact-duplicate suite raised both AIKOQL arms to 11/12. Required-source coverage rose from 8/10 to 9/10 because `release-20-alpha` displaced a distractor at rank four. Both peers reproduced their first-run scores. Include stable ordering for tied candidates in the next investigation. The near-duplicate repeat reproduced the four strict scores. [Exact duplicate repeat](evidence/stress-v1-repeat.json), [near-duplicate repeat](evidence/near-duplicate-v1-repeat.json)

The earlier run on the same fixtures also measured scoped Markdown and PostgreSQL full-text search at 60/60 on held-out cases. PostgreSQL full-text search scored 12/12 on exact duplicates and 2/12 on near-duplicates. Those results came from a separate run. [Round-two database and Markdown baselines](../pr104-round2-3d47acf1/README.md)

## Improvements to review

1. **Diversify the first page of results.** Retrieve a wider candidate set internally and collapse highly similar records within the same decision lineage before selecting four. Preserve independent evidence and conflicting or superseding decisions. Rerun against the same fixtures plus fresh paraphrases and genuinely distinct notes that share the same wording.
2. **Make time and evidence coverage explicit.** For current or as-of prompts, prefer effective dates and recorded supersession links where available. If recall has only superseded evidence or one side of a conflict, return an explicit incomplete-evidence status. Test current, as-of, conflict, and missing-approval cases through the normal MCP endpoint.
3. **Measure a smaller handoff format.** Use the same candidate set to compare compact recall, source IDs plus short excerpts, and full sources. Report context bytes, strict answers, warm and cold token usage, and how often the agent fetches additional evidence. Keep provenance visible in all formats.
4. **Build a separate native comparison.** Replay timestamped changes, retractions, and cross-agent handoffs through each product's normal write path. Score extraction, stale retrieval, source attribution and write cost separately. Add Mem0 hybrid search and Graphiti graph search with a shared extractor, then compare managed deployments and repeat live-reader runs before making market claims.

## Native two-note update

The first note approved `amber-21`. The second explicitly replaced it with `linden-92`. Both peers ingested the same text in order with local Gemma 3 4B and BGE-M3. Mem0 needed a 16K context configuration for its extraction prompt and took the reference date as note metadata. Graphiti took it as the episode's reference time.

| System | What the SDK returned for the current-code question |
|---|---|
| Mem0 native `infer=True` | Two `ADD` events. Both memories appeared in search, with the original first. |
| Graphiti native `add_episode` | Four dated edges across the two episodes, including the replacement fact. Both codes appeared in edge search and the old approval had no invalidation timestamp. |
| AIKOQL native lifecycle, prior structured test | An explicit successor produced current-only recall, preserved the historical approval, and invalidated a dependent record. The application provided the decision and its relationships. [Round-two lifecycle evidence](../pr104-round2-3d47acf1/evidence/decision_lifecycle_comparison.json) |

The extraction probe is one engineering observation with a small local model. Its scope is one ordered update. AIKOQL's structured lifecycle result came from a different fixture and depended on structured writes. [Native probe JSON](evidence/native-pilot.json), [Graphiti model configuration](https://help.getzep.com/graphiti/configuration/llm-configuration)

The measurements cover local open-source configurations with one Codex reader call per batch and a repeat of each stress suite. Hosted systems, other agents, and provider bills remain outside this run.

## Reproduce

Use the [benchmark checkout at ee8b53a6](https://github.com/anckursingh/aikoql-benchmarks/tree/ee8b53a690185a2d7f35a4fe724e6371a8705240), the pinned AIKOQL revision above built with `cargo build --release --locked -p aikoql --bin aikoql`, a signed-in Codex CLI, local Ollama with `bge-m3:latest` and `gemma3:4b`, and a fresh Neo4j 5.26 database on loopback. The runners assume the disposable Neo4j instance has authentication disabled. The host was Apple M4 with Ollama 0.40.26. Ollama listed BGE-M3 as `790764642607`, Gemma 3 4B as `68ceab7e468a`, and the custom 16K-context model as `2f74d5c115b7`. The evidence includes fixture hashes and Python package versions. The measured AIKOQL binary SHA-256 was `c1e5707c87d322dbe239b047a8d06c8a7e490f8e4a3870a7268c9ce9e48b221e`.

```bash
mkdir -p "$OUT"
python -m pip install 'mem0ai==2.2.1' 'graphiti-core==1.0.1' 'qdrant-client==1.21.0' 'neo4j==6.4.1'
for corpus in heldout-v1 stress-v1 near-duplicate-v1; do
  MEM0_DIR="$OUT/$corpus-mem0-state" PYTHONPATH="$PWD" python "$REPORT/compare_peers.py" \
    --aikoql "$AIKOQL_BIN" --neo4j "$NEO4J_URI" \
    --corpus "datasets/session-memory/$corpus.json" --out "$OUT/$corpus.json"
done
printf 'FROM gemma3:4b\nPARAMETER num_ctx 16384\n' > "$OUT/Modelfile"
ollama create aikoql-peer-gemma:16k -f "$OUT/Modelfile"
MEM0_DIR="$OUT/mem0-state" PYTHONPATH="$PWD" python "$REPORT/native_pilot.py" \
  --neo4j "$NEO4J_URI" --out "$OUT/native-pilot.json"
```

Set `REPORT` to this report's directory, `OUT` to a writable output directory, `AIKOQL_BIN` to the release binary, and `NEO4J_URI` to the loopback Bolt URL. Add `--retrieval-only` to skip model scoring. Use an isolated test database because Graphiti writes indexes and benchmark data. Each run uses fresh namespaces and leaves the Neo4j episodes available for inspection.
