"""Compare AIKOQL text recall with BM25 on answerable LongMemEval-S cases."""

import argparse
from collections import Counter, defaultdict
from concurrent.futures import ThreadPoolExecutor
from hashlib import sha256
import json
from math import log
from pathlib import Path
import re
from statistics import median
import tempfile
from time import perf_counter

from akbench.heldout_memory import database


def tokens(text):
    return re.findall(r"\w+", text.lower())


def bm25(query, documents):
    counts = {sid: Counter(tokens(text)) for sid, text in documents.items()}
    terms = set(tokens(query))
    lengths = {sid: sum(words.values()) for sid, words in counts.items()}
    average = sum(lengths.values()) / len(lengths)
    weights = {}
    for term in terms:
        df = sum(term in words for words in counts.values())
        weights[term] = log(1 + (len(counts) - df + 0.5) / (df + 0.5))
    scores = {}
    for sid, words in counts.items():
        factor = 1.2 * (0.25 + 0.75 * lengths[sid] / average)
        scores[sid] = sum(weights[term] * 2.2 * words[term] / (words[term] + factor)
                          for term in terms if term in words)
    return sorted(scores, key=lambda sid: (-scores[sid], sid))[:10]


def selected_cases(data, per_family):
    by_type = defaultdict(list)
    for case in data:
        gold = set(case["answer_session_ids"])
        if not case["question_id"].endswith("_abs") and gold and gold.issubset(case["haystack_session_ids"]):
            by_type[case["question_type"]].append(case)
    return [
        case
        for kind in sorted(by_type)
        for case in sorted(by_type[kind], key=lambda row: sha256(row["question_id"].encode()).digest())[:per_family]
    ]


def measure(rank, gold):
    matches = [index for index, sid in enumerate(rank, start=1) if sid in gold]
    return {
        "any_at_10": bool(matches),
        "all_at_10": len(matches) == len(gold),
        "recall_at_10": len(matches) / len(gold),
        "reciprocal_rank": 1 / min(matches) if matches else 0,
    }


def run(store, case):
    ids = case["haystack_session_ids"]
    documents = {
        sid: "\n".join(f"{msg['role']}: {msg['content']}" for msg in messages)
        for sid, messages in zip(ids, case["haystack_sessions"], strict=True)
    }
    question_id = case["question_id"]
    gold = set(case["answer_session_ids"])
    query = case["question"]
    scope = "lme-" + sha256(question_id.encode()).hexdigest()[:16]
    subject = {"subject": scope, "tenant": scope}
    stored = {}
    for sid, body in documents.items():
        row = store.tool("remember", {**subject, "type_name": "note", "trust": "user",
                                      "properties": {"workstream": question_id, "body": body}})
        stored[row["koid"]] = sid
    start = perf_counter()
    result = store.tool("recall", {
        **subject, "query": query, "workstream": question_id, "fusion": "text",
        "format": "references", "k": 10, "max_tokens": 4096,
    })
    elapsed = (perf_counter() - start) * 1000
    selected = list(dict.fromkeys(stored[item["koid"]] for item in result["items"]))
    return {
        "case": question_id,
        "type": case["question_type"],
        "sessions": len(documents),
        "gold_sessions": len(gold),
        "aikoql": measure(selected, gold),
        "bm25": measure(bm25(query, documents), gold),
        "retrieval_ms": round(elapsed, 2),
        "response_token_estimate": result["tokens_used"],
        "returned_sessions": len(selected),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--data", type=Path, required=True)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--per-family", type=int, default=8)
    parser.add_argument("--workers", type=int, default=1)
    args = parser.parse_args()
    if args.per_family < 1 or not 1 <= args.workers <= 8:
        parser.error("require positive per-family and 1 to 8 workers")
    raw = args.data.read_bytes()
    dataset_hash = sha256(raw).hexdigest()
    cases = selected_cases(json.loads(raw), args.per_family)
    del raw
    if not cases:
        raise ValueError("the dataset contains no answerable cases with labeled evidence")
    batches = [[]]
    calls = 0
    for case in cases:
        needed = len(case["haystack_session_ids"]) + 1
        if calls + needed > 500:
            batches.append([])
            calls = 0
        batches[-1].append(case)
        calls += needed
    def run_batch(batch):
        with tempfile.TemporaryDirectory(prefix="aikoql-lme-") as work:
            with database(args.binary.resolve(), Path(work)) as store:
                return [run(store, case) for case in batch]

    with ThreadPoolExecutor(max_workers=args.workers) as executor:
        rows = [row for batch in executor.map(run_batch, batches) for row in batch]
    totals = {
        method: {
            metric: round(sum(row[method][metric] for row in rows) / len(rows), 4)
            for metric in rows[0][method]
        }
        for method in ("aikoql", "bm25")
    }
    report = {
        "dataset_sha256": dataset_hash,
        "workers": args.workers,
        "binary_sha256": sha256(args.binary.read_bytes()).hexdigest(),
        "cases": len(rows),
        "indexed_sessions": sum(row["sessions"] for row in rows),
        "median_retrieval_ms": median(row["retrieval_ms"] for row in rows),
        "median_response_token_estimate": median(row["response_token_estimate"] for row in rows),
        "totals": totals,
        "results": rows,
    }
    args.out.write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps({key: value for key, value in report.items() if key != "results"}, indent=2))


if __name__ == "__main__":
    main()
