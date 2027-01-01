"""Re-run the frozen Codex reader against baseline, ranked compact and grouped evidence."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from hashlib import file_digest, sha256
import json
from pathlib import Path
import random
from tempfile import TemporaryDirectory

from akbench.heldout_memory import database, evaluate, prepare, prompt_for, totals

def native_handoff(result, allowed):
    if not result["items"]:
        return "", []
    start, end = result["fence"]["open"], result["fence"]["close"]
    block = result["handoff"]
    assert block.startswith(start) and block.endswith(end)
    lines = block.removeprefix(start).removesuffix(end).strip().splitlines()
    assert len(lines) == len(result["items"])
    rendered, sources = [], []
    for index, line in enumerate(lines, start=1):
        prefix = f"[{index}] "
        assert line.startswith(prefix)
        excerpt, separator, ref = line.removeprefix(prefix).rpartition(" | ")
        assert separator and ref in allowed, (ref, allowed)
        rendered.append("- " + ref + ": " + excerpt)
        sources.append(ref)
    return start + "\n" + "\n".join(rendered) + "\n" + end, sources


def binary_digest(binary):
    with binary.open("rb") as stream:
        return file_digest(stream, "sha256").hexdigest()


def main(args):
    with TemporaryDirectory(prefix="akbench-round3-") as directory:
        root = Path(directory)
        frozen = args.corpus.read_bytes()
        cases = json.loads(frozen)["cases"]
        contexts, reports = {}, {}
        for arm, binary in (("current_baseline", args.baseline), ("ranked_compact", args.candidate)):
            work = root / arm
            work.mkdir()
            context, rows, preparation = prepare(binary.resolve(), work, cases, 4, 768)
            reports[arm] = {"retrieval": rows, "preparation": preparation}
            for case in cases:
                case_id = case["id"]
                source = context[case_id]["aikoql_recall"]
                contexts.setdefault(case_id, {})[arm] = source
                rows[case_id]["context_bytes"] = len(source.encode())
            if arm == "ranked_compact":
                with database(binary.resolve(), work) as store:
                    for case in cases:
                        case_id = case["id"]
                        result = store.tool("recall", {
                            "subject": "akbench-heldout", "query": case["question"],
                            "workstream": case_id, "format": "handoff", "k": 4,
                            "max_tokens": 768, "fusion": "text", "wait_for_freshness_ms": 5000,
                        })
                        assert result["tokens_used"] <= 768
                        allowed = {record["id"] for record in case["source_records"]}
                        lean, sources = native_handoff(result, allowed)
                        contexts[case_id]["ranked_handoff"] = lean
                        rows[case_id]["handoff_sources"] = sources
                        rows[case_id]["handoff_sources_found"] = sorted(set(sources) & set(case["expected"]["sources"]))
                        rows[case_id]["handoff_bytes"] = len(lean.encode())
                        rows[case_id]["handoff_token_estimate"] = result["tokens_used"]
        result = {"dataset_sha256": sha256(frozen).hexdigest(),
                  "k": 4, "budget": 768, "arms": reports, "model": args.model,
                  "binary_sha256": {"baseline": binary_digest(args.baseline),
                                    "candidate": binary_digest(args.candidate)}}
        args.out.write_text(json.dumps(result, indent=2, sort_keys=True) + "\n")
        if args.retrieval_only:
            return
        work = []
        for batch, start in enumerate(range(0, len(cases), 12)):
            chunk = cases[start:start+12]
            for arm in ("current_baseline", "ranked_compact", "ranked_handoff"):
                folder = root / f"reader-{arm}-{batch}"
                folder.mkdir()
                work.append(("codex", ("codex", args.model), arm, batch, chunk,
                             prompt_for(arm, chunk, contexts, []), folder))
        random.Random(1159).shuffle(work)
        with ThreadPoolExecutor(max_workers=args.workers) as executor:
            runs = list(executor.map(evaluate, work))
        result.update(batches=runs, totals=totals(runs))
        args.out.write_text(json.dumps(result, indent=2, sort_keys=True) + "\n")

if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--baseline", type=Path, required=True)
    cli.add_argument("--candidate", type=Path, required=True)
    cli.add_argument("--corpus", type=Path, required=True)
    cli.add_argument("--out", type=Path, required=True)
    cli.add_argument("--model", default="gpt-6.2-sol")
    cli.add_argument("--workers", type=int, default=3)
    cli.add_argument("--retrieval-only", action="store_true")
    main(cli.parse_args())
