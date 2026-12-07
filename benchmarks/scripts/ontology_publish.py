#!/usr/bin/env python3
"""What may be committed from an ontology benchmark run, and the scan that guards benchmarks/results/ontology.

    python3 benchmarks/scripts/ontology_publish.py summarize RESULTS.json --label baseline --out SUMMARY.json
    python3 benchmarks/scripts/ontology_publish.py scan benchmarks/results/ontology

Spider and BIRD are CC BY-SA 4.0, so the repo keeps only aggregates: scores, counts, the failure mix as counts, the
dataset hash and the run's config. No per-case row, table or column name. A summary or a committed file holding a
canary, a password or a home path is refused.
"""
import argparse, collections, json, pathlib, re, sys

URL_PW = re.compile(r"\w[\w+.-]*://[^/\s:@\"]*:([^@\s\"]+)@")
KV_PW = re.compile(r"(?i)\b(?:ssl)?(?:password|passwd|pwd)\s*=\s*([^\s&;\"]+)")
HOME = re.compile(r"/Users/|/home/|[A-Za-z]:(?:\\\\)+Users")


class PublishError(Exception):
    pass


def _problems(text):
    out = []
    if "CANARY" in text:
        out.append("holds a canary")
    if any(m.group(1) != "***" for m in URL_PW.finditer(text)) or any(m.group(1) != "***" for m in KV_PW.finditer(text)):
        out.append("holds a password")
    if HOME.search(text):
        out.append("holds a home path")
    return out


def summarize(results, label):
    cases = results.get("cases", [])
    errors = [e for c in cases for e in c.get("errors", [])]
    s = {
        "label": label,
        "scorer_version": results.get("scorer_version"),
        "dataset": results.get("dataset"),
        "dataset_sha256": results.get("dataset_sha256"),
        "config": results.get("config", {}),
        "threshold": results.get("threshold"),
        "micro": results.get("micro"),
        "macro": results.get("macro"),
        "splits": results.get("splits"),
        "links": results.get("links"),
        "cases_total": len(cases),
        "harness_failures": sum(bool(c.get("harness_failed")) for c in cases),
        "duplicates": sum(c.get("duplicates", 0) for c in cases),
        "error_shapes": dict(sorted(collections.Counter(f"{e['kind']}:{e['shape']}" for e in errors).items())),
        "error_categories": dict(sorted(collections.Counter(e["category"] for e in errors if e.get("category")).items())),
    }
    problems = _problems(json.dumps(s))
    if problems:
        raise PublishError(f"the summary {', '.join(problems)}")
    return s


def scan(folder):
    out = []
    for path in sorted(pathlib.Path(folder).rglob("*.json")):
        text = path.read_text(encoding="utf-8")
        out += [f"{path.name}: {p}" for p in _problems(text)]
        try:
            doc = json.loads(text)
        except ValueError:
            out.append(f"{path.name}: is not JSON")
            continue
        if isinstance(doc, dict) and "cases" in doc:
            out.append(f"{path.name}: holds per-case results (CC BY-SA data stays out of the repo)")
    return out


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    s = sub.add_parser("summarize")
    s.add_argument("results")
    s.add_argument("--label", required=True)
    s.add_argument("--out", required=True)
    c = sub.add_parser("scan")
    c.add_argument("folder")
    a = ap.parse_args(argv)
    if a.cmd == "scan":
        problems = scan(a.folder)
        print("\n".join(problems) or "clean")
        return 1 if problems else 0
    try:
        summary = summarize(json.loads(pathlib.Path(a.results).read_text(encoding="utf-8")), a.label)
    except PublishError as e:
        print(f"error: {e}", file=sys.stderr)
        return 2
    pathlib.Path(a.out).write_text(json.dumps(summary, sort_keys=True, indent=1) + "\n", encoding="utf-8")
    return 0


if __name__ == "__main__":
    sys.exit(main())
