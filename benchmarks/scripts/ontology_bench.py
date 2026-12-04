#!/usr/bin/env python3
"""One entry point for the foreign-key benchmark: fetch, strip, hard negatives, the real binary, score, summarize.

    python3 benchmarks/scripts/ontology_bench.py run spider --bin target/release/aikoql --label baseline \\
        --out benchmarks/results/ontology/DATE-baseline-spider.json [--hardneg]

Everything heavy lives in the cache ($AIKOQL_BENCH_CACHE or ~/.cache/aikoql-bench): the archive, the stripped copies
and their truth (reused while their hash still matches the code), and each run's server log, predictions and full
results. Only the aggregate summary is written to --out.
"""
import argparse, json, os, pathlib, sys, time

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))  # siblings, even under python3 -I
import ontology_dataset as od  # noqa: E402
import ontology_fetch as F
import ontology_hardneg as hn
import ontology_dataset_c as dc
from ontology_fixture import typed
from ontology_harness import HarnessError, run_sources, run_sqlite
from ontology_publish import PublishError, summarize
from ontology_score import score

HARDNEG_SEED = "v1"


class BenchError(Exception):
    pass


def _load_or_build(truth_path, want_sha, build):
    if truth_path.exists():
        truth = json.loads(truth_path.read_text(encoding="utf-8"))
        if truth.get("sha256") != want_sha:
            raise BenchError(f"{truth_path.parent} was prepared by older code: delete it and run again")
        return truth
    truth = build()
    truth_path.write_text(json.dumps(truth, sort_keys=True, indent=1) + "\n", encoding="utf-8")
    return truth


def run(name, binary, hardneg=False, label=""):
    d = F.DATASETS[name]
    cache = F.cache_dir()
    out = F.extract(F.fetch(d["url"], d["sha256"], cache / f"{name}.zip"), cache / name)
    if d.get("inner"):
        F.extract(out / d["inner"], cache / f"{name}_inner")
    prepared = cache / "prepared" / f"{name}-v{od.STRIPPER_VERSION}.{od.SPLIT_VERSION}"
    prepared.mkdir(parents=True, exist_ok=True)

    def build_base():
        truth, dropped = od.prepare(name, d["sha256"], F.databases(name), prepared / "dbs")
        (prepared / "dropped.json").write_text(json.dumps(dropped, sort_keys=True, indent=1) + "\n", encoding="utf-8")
        return truth
    truth = _load_or_build(prepared / "truth.json", od.dataset_sha(d["sha256"]), build_base)
    dbs = prepared / "dbs"
    if hardneg:
        hdir = prepared / f"hardneg-v{hn.HARDNEG_VERSION}-{HARDNEG_SEED}"
        hdir.mkdir(exist_ok=True)

        def build_hn():
            t, decoys = hn.build_hardneg(truth, dbs, hdir / "dbs", HARDNEG_SEED)
            (hdir / "decoys.json").write_text(json.dumps(decoys, sort_keys=True, indent=1) + "\n", encoding="utf-8")
            return t
        truth = _load_or_build(hdir / "truth.json", hn.hardneg_sha(truth["sha256"], HARDNEG_SEED), build_hn)
        dbs = hdir / "dbs"
    work = cache / "runs" / f"{truth['dataset']}-{time.strftime('%Y%m%dT%H%M%S')}-{time.time_ns() % 10**6}"
    preds = run_sqlite(binary, dbs, truth, work / "server")
    results = score(truth, preds)
    for fname, doc in (("predictions.json", preds), ("results.json", results)):
        (work / fname).write_text(json.dumps(doc, sort_keys=True, indent=1) + "\n", encoding="utf-8")
    return summarize(results, label)


def run_device_intel(binary, label, fixture_out=None):
    """The device-intelligence case (Dataset C) on live, seeded ClickHouse and Postgres. Their URLs come only from
    AIKOQL_BENCH_CH_URL and AIKOQL_BENCH_PG_URL. With fixture_out, the published ontology is written there as a
    kernel decoder fixture."""
    ch, pg = os.environ.get("AIKOQL_BENCH_CH_URL"), os.environ.get("AIKOQL_BENCH_PG_URL")
    if not (ch and pg):
        raise BenchError("set AIKOQL_BENCH_CH_URL and AIKOQL_BENCH_PG_URL to the seeded device-intel case")
    truth = dc.truth()
    containers = {f"device-intel.{t}" for t in ("devices", "visits", "risk_decisions", "device_activity")} | {"crm.accounts"}
    sources = [{"name": "device-intel", "kind": "clickhouse", "url": ch, "database": "device_intel"},
               {"name": "crm", "kind": "postgres", "url": pg}]
    work = F.cache_dir() / "runs" / f"device_intel-{time.strftime('%Y%m%dT%H%M%S')}-{time.time_ns() % 10**6}"
    preds, published = run_sources(binary, sources, containers, truth, work / "server", publish=True)
    results = score(truth, preds)
    for fname, doc in (("predictions.json", preds), ("results.json", results)):
        (work / fname).write_text(json.dumps(doc, sort_keys=True, indent=1) + "\n", encoding="utf-8")
    if fixture_out:
        pathlib.Path(fixture_out).write_text(
            json.dumps(typed(published, top=True), sort_keys=True, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    return summarize(results, label)


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    r = sub.add_parser("run")
    r.add_argument("dataset", choices=sorted(F.DATASETS))
    r.add_argument("--bin", required=True)
    r.add_argument("--hardneg", action="store_true")
    r.add_argument("--label", required=True)
    r.add_argument("--out", required=True)
    c = sub.add_parser("run-c", help="the device-intelligence case on live ClickHouse and Postgres")
    c.add_argument("--bin", required=True)
    c.add_argument("--label", required=True)
    c.add_argument("--out", required=True)
    c.add_argument("--fixture", help="also write the published ontology as a kernel decoder fixture")
    a = ap.parse_args(argv)
    try:
        if a.cmd == "run-c":
            summary = run_device_intel(a.bin, a.label, a.fixture)
        else:
            summary = run(a.dataset, a.bin, a.hardneg, a.label)
    except (BenchError, HarnessError, PublishError, F.FetchError) as e:
        print(f"error: {e}", file=sys.stderr)
        return 2
    pathlib.Path(a.out).write_text(json.dumps(summary, sort_keys=True, indent=1) + "\n", encoding="utf-8")
    print(json.dumps({k: summary["splits"][k] for k in summary["splits"]}))
    return 0


if __name__ == "__main__":
    sys.exit(main())
