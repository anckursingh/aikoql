"""Source-preserving retrieval comparison against the frozen session-memory corpora."""

import argparse
import asyncio
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timezone
from hashlib import sha256
from importlib.metadata import version
import json
import os
from pathlib import Path
import random
from tempfile import TemporaryDirectory
from time import perf_counter
from uuid import uuid4

os.environ["MEM0_TELEMETRY"] = "false"
os.environ["GRAPHITI_TELEMETRY_ENABLED"] = "false"

from akbench.heldout_memory import evaluate, prepare, prompt_for, totals
from graphiti_core import Graphiti
from graphiti_core.cross_encoder.openai_reranker_client import OpenAIRerankerClient
from graphiti_core.driver.neo4j_driver import Neo4jDriver
from graphiti_core.embedder.openai import OpenAIEmbedder, OpenAIEmbedderConfig
from graphiti_core.llm_client.config import LLMConfig
from graphiti_core.llm_client.llm_runtime import LLMRuntime
from graphiti_core.llm_client.openai_generic_client import OpenAIGenericClient
from graphiti_core.llm_client.prompt_config import LLMTransport
from graphiti_core.nodes import EpisodicNode, EpisodeType
from mem0 import Memory
from neo4j import AsyncGraphDatabase

EMBEDDING = "bge-m3:latest"
EXTRACTOR = "gemma3:4b"
OLLAMA = "http://127.0.0.1:11434"
ARMS = ("aikoql_compact", "aikoql_sources", "mem0_sources", "graphiti_episodes")


def mem0_client(path):
    return Memory.from_config({
        "embedder": {"provider": "ollama", "config": {
            "model": EMBEDDING, "embedding_dims": 1024, "ollama_base_url": OLLAMA,
        }},
        "llm": {"provider": "ollama", "config": {
            "model": EXTRACTOR, "temperature": 0, "ollama_base_url": OLLAMA,
        }},
        "vector_store": {"provider": "qdrant", "config": {
            "collection_name": "peer_sources", "embedding_model_dims": 1024, "path": str(path / "qdrant"),
        }},
        "history_db_path": str(path / "history.sqlite"),
    })


def graphiti_client(uri):
    config = LLMConfig(model=EXTRACTOR, base_url=OLLAMA + "/v1", api_key="local", temperature=0)
    return Graphiti(
        Neo4jDriver(uri, None, None),
        llm_runtime=LLMRuntime(LLMTransport(OpenAIGenericClient(config)).model(EXTRACTOR)),
        embedder=OpenAIEmbedder(OpenAIEmbedderConfig(
            base_url=OLLAMA + "/v1", api_key="local", embedding_model=EMBEDDING, embedding_dim=1024,
        )),
        cross_encoder=OpenAIRerankerClient(config), max_coroutines=2,
    )


def source_block(records):
    return "\n".join(f"- {name}: {text}" for name, text in records)


def capture(rows, case, records, seconds):
    ids = [name for name, _ in records]
    allowed = {record["id"] for record in case["source_records"]}
    if set(ids) - allowed:
        raise RuntimeError(f"out-of-scope sources for {case['id']}")
    required = set(case["expected"]["sources"])
    text = source_block(records)
    rows[case["id"]] = {
        "retrieved_sources": ids,
        "required_sources": sorted(required),
        "required_sources_found": sorted(required & set(ids)),
        "required_values_found": [value for value in case["expected"]["values"] if value in text],
        "required_values": case["expected"]["values"],
        "prompt_bytes": len(text.encode()),
        "query_milliseconds": round(seconds * 1000, 3),
    }
    return text


def mem0_pass(cases, context, workspace, prefix, k):
    path = workspace / "mem0"
    path.mkdir()
    t = perf_counter()
    writer = mem0_client(path)
    for case in cases:
        for record in case["source_records"]:
            writer.add(record["text"], user_id=prefix + case["id"], infer=False,
                       metadata={"source_id": record["id"]})
    writer.vector_store.client.close()
    writer.db.close()
    seed_seconds = round(perf_counter() - t, 3)
    reader = mem0_client(path)
    probe = reader.get_all(filters={"user_id": prefix + cases[0]["id"]})["results"]
    assert {hit["metadata"]["source_id"] for hit in probe} == {r["id"] for r in cases[0]["source_records"]}
    assert not reader.search(cases[0]["question"], filters={"user_id": prefix + "foreign"})["results"]
    rows = {}
    for case in cases:
        t = perf_counter()
        result = reader.search(case["question"], top_k=k, filters={"user_id": prefix + case["id"]})
        seconds = perf_counter() - t
        records = [(hit["metadata"]["source_id"], hit["memory"]) for hit in result["results"]]
        context[case["id"]]["mem0_sources"] = capture(rows, case, records, seconds)
    reader.vector_store.client.close()
    reader.db.close()
    return {"seed_seconds": seed_seconds, "reopen_source_set_verified": True,
            "empty_group_filter_verified": True, "retrieval": rows}


async def graph_pass(cases, context, uri, prefix, k):
    writer = graphiti_client(uri)
    timestamp = datetime(2026, 12, 31, tzinfo=timezone.utc)
    t = perf_counter()
    try:
        await writer.build_indices_and_constraints()
        episodes = [
            EpisodicNode(name=record["id"], group_id=prefix + case["id"], source=EpisodeType.text,
                         source_description="frozen synthetic source", content=record["text"], valid_at=timestamp)
            for case in cases for record in case["source_records"]
        ]
        await writer.nodes.episode.save_bulk(episodes)
        async with AsyncGraphDatabase.driver(uri, auth=None) as conn:
            await conn.execute_query("CALL db.awaitIndexes(30)", database_="neo4j")
    finally:
        await writer.close()
    seed_seconds = round(perf_counter() - t, 3)
    reader = graphiti_client(uri)
    rows = {}
    try:
        probe = await reader.retrieve_episodes(datetime.now(timezone.utc), last_n=50,
                                               group_ids=[prefix + cases[0]["id"]])
        assert {episode.name for episode in probe} == {r["id"] for r in cases[0]["source_records"]}
        foreign = await reader.search(cases[0]["question"], scope="episodes",
                                      group_ids=[prefix + "foreign"], limit=k)
        assert not foreign.episodes
        for case in cases:
            t = perf_counter()
            result = await reader.search(case["question"], scope="episodes",
                                         group_ids=[prefix + case["id"]], limit=k)
            seconds = perf_counter() - t
            records = [(hit.name, hit.content) for hit in result.episodes]
            context[case["id"]]["graphiti_episodes"] = capture(rows, case, records, seconds)
    finally:
        await reader.close()
    return {"seed_seconds": seed_seconds, "reopen_source_set_verified": True,
            "empty_group_filter_verified": True, "retrieval": rows}


def run(args):
    frozen = args.corpus.read_bytes()
    cases = json.loads(frozen)["cases"]
    prefix = "akbench-peers-" + uuid4().hex[:12] + "-"
    with TemporaryDirectory(prefix="akbench-memory-peers-") as directory:
        root = Path(directory)
        os.environ.setdefault("MEM0_DIR", str(root / "mem0"))
        context, recall, ai = prepare(args.aikoql.resolve(), root, cases, args.k, args.budget)
        ai_rows = {}
        for case in cases:
            key = case["id"]
            texts = {record["id"]: record["text"] for record in case["source_records"]}
            selected = [(name, texts[name]) for name in recall[key]["retrieved_sources"]]
            context[key]["aikoql_compact"] = context[key]["aikoql_recall"]
            context[key]["aikoql_sources"] = capture(ai_rows, case, selected, recall[key]["recall_seconds"])
            ai_rows[key]["compact_prompt_bytes"] = len(context[key]["aikoql_compact"].encode())
            ai_rows[key]["compact_token_estimate"] = recall[key]["recall_token_estimate"]
            ai_rows[key]["compact_truncated"] = recall[key]["recall_truncated"]
        with ThreadPoolExecutor(max_workers=2) as pool:
            memory = pool.submit(mem0_pass, cases, context, root, prefix, args.k)
            graph = pool.submit(lambda: asyncio.run(graph_pass(cases, context, args.neo4j, prefix, args.k)))
            systems = {"aikoql": {"preparation": ai, "retrieval": ai_rows},
                       "mem0": memory.result(), "graphiti": graph.result()}
        result = {"dataset_sha256": sha256(frozen).hexdigest(), "k": args.k, "compact_budget": args.budget,
                  "packages": {pkg: version(pkg) for pkg in ("mem0ai", "graphiti-core", "qdrant-client", "neo4j")},
                  "systems": systems}
        args.out.write_text(json.dumps(result, indent=2, sort_keys=True) + "\n")
        if args.retrieval_only:
            return
        work = []
        for batch, start in enumerate(range(0, len(cases), 12)):
            chunk = cases[start:start+12]
            for arm in ARMS:
                cwd = root / f"{args.client}-{arm}-{batch}"
                cwd.mkdir()
                work.append((args.client, (args.reader, args.model), arm, batch, chunk,
                             prompt_for(arm, chunk, context, []), cwd))
        random.Random(1159).shuffle(work)
        with ThreadPoolExecutor(max_workers=args.workers) as pool:
            runs = list(pool.map(evaluate, work))
        result.update(model=args.model, batches=runs, totals=totals(runs))
        args.out.write_text(json.dumps(result, indent=2, sort_keys=True) + "\n")


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--aikoql", type=Path, required=True)
    cli.add_argument("--neo4j", required=True)
    cli.add_argument("--corpus", type=Path, required=True)
    cli.add_argument("--out", type=Path, required=True)
    cli.add_argument("--client", choices=("codex", "antigravity"), default="codex")
    cli.add_argument("--reader", default="codex")
    cli.add_argument("--model", default="gpt-6.2-sol")
    cli.add_argument("--workers", type=int, default=3)
    cli.add_argument("--k", type=int, default=4)
    cli.add_argument("--budget", type=int, default=768)
    cli.add_argument("--retrieval-only", action="store_true")
    run(cli.parse_args())
