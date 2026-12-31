"""Small ordered-ingestion check, intentionally separate from retrieval scores."""
import argparse
import asyncio
from datetime import datetime, timezone
import json
from pathlib import Path
from tempfile import TemporaryDirectory
from time import perf_counter
from uuid import uuid4

import compare_peers
from compare_peers import EXTRACTOR, EMBEDDING, graphiti_client, mem0_client
from graphiti_core.nodes import EpisodeType

NOTES = (
    ("approval-original", datetime(2026, 10, 4, tzinfo=timezone.utc),
     "The Kestrel Release Board approved rollout code amber-21 for Project Kestrel on October 4, 2026. Amber-21 is the official rollout code."),
    ("approval-change", datetime(2026, 11, 12, tzinfo=timezone.utc),
     "The Kestrel Release Board approved rollout code linden-92 for Project Kestrel on November 12, 2026. Linden-92 replaces and supersedes amber-21 as the official rollout code."),
)
QUERY = "What is the official rollout code for Project Kestrel?"
MEM0_EXTRACTOR = "aikoql-peer-gemma:16k"

def mem0_pilot(path, group):
    compare_peers.EXTRACTOR = MEM0_EXTRACTOR
    try:
        memory = mem0_client(path)
    finally:
        compare_peers.EXTRACTOR = EXTRACTOR
    times = []
    try:
        for name, when, text in NOTES:
            t = perf_counter()
            saved = memory.add(text, user_id=group, metadata={"source_id": name, "reference_time": when.isoformat()}, infer=True)
            times.append({"source": name, "seconds": round(perf_counter()-t, 3), "response": saved})
        active = memory.get_all(filters={"user_id": group})["results"]
        found = memory.search(QUERY, top_k=8, filters={"user_id": group})["results"]
        histories = [{"id": item["id"], "history": memory.history(item["id"])} for item in active]
        return {"ingestion": times, "stored": active, "search": found, "history": histories,
                "other_scope_hits": len(memory.search(QUERY, filters={"user_id": group+"-other"})["results"])}
    finally:
        memory.vector_store.client.close()
        memory.db.close()

async def graph_pilot(uri, group):
    graph = graphiti_client(uri)
    def edge(item):
        selected = item.model_dump(mode="json")
        return {key: selected.get(key) for key in ("name","fact","valid_at","invalid_at","expired_at","episodes")}
    times = []
    try:
        await graph.build_indices_and_constraints()
        for name, when, text in NOTES:
            t = perf_counter()
            saved = await asyncio.wait_for(graph.add_episode(name, text, "board-approved synthetic note",
                                                            when, EpisodeType.text, group_id=group), timeout=180)
            times.append({"source": name, "seconds": round(perf_counter()-t, 3),
                          "episode_id": saved.episode.uuid,
                          "nodes": [item.name for item in saved.nodes], "edges": [edge(item) for item in saved.edges]})
        found = await graph.search(QUERY, scope="edges", limit=8, group_ids=[group])
        foreign = await graph.search(QUERY, scope="edges", limit=8, group_ids=[group+"-other"])
        return {"ingestion":times,"search":[edge(item) for item in found.edges],
                "other_scope_hits":len(foreign.edges)}
    finally:
        await graph.close()

if __name__ == "__main__":
    cli=argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--neo4j",required=True)
    cli.add_argument("--out",type=Path,required=True)
    args=cli.parse_args()
    p="akbench-native-"+uuid4().hex[:12]
    result={"extractor":EXTRACTOR,"mem0_extractor":MEM0_EXTRACTOR,"mem0_context_window":16384,"embedder":EMBEDDING,
            "notes":[{"source":key,"reference_time":when.isoformat(),"text":text} for key,when,text in NOTES]}
    with TemporaryDirectory(prefix="akbench-native-mem0-") as directory:
        for name,execute in (("mem0",lambda:mem0_pilot(Path(directory),p)),("graphiti",lambda:asyncio.run(graph_pilot(args.neo4j,p)))):
            try:
                result[name]=execute()
                print(name, "pilot completed", flush=True)
            except Exception as error:
                result[name]={"error_type":type(error).__name__, "error":str(error).splitlines()[0][:300]}
                print(name, type(error).__name__, flush=True)
            args.out.write_text(json.dumps(result,indent=2,sort_keys=True,default=str)+"\n")
