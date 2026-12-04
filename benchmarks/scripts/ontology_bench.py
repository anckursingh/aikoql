#!/usr/bin/env python3
"""One entry point for the foreign-key benchmark: fetch, strip, hard negatives, the real binary, score, summarize.

    python3 benchmarks/scripts/ontology_bench.py run spider --bin target/release/aikoql --label baseline \\
        --out benchmarks/results/ontology/DATE-baseline-spider.json [--hardneg]

Everything heavy lives in the cache ($AIKOQL_BENCH_CACHE or ~/.cache/aikoql-bench): the archive, the stripped copies
and their truth (reused while their hash still matches the code), and each run's server log, predictions and full
results. Only the aggregate summary is written to --out.
"""
import argparse, json, os, pathlib, sqlite3, subprocess, sys, time, urllib.parse

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))  # siblings, even under python3 -I
import ontology_dataset as od  # noqa: E402
import ontology_fetch as F
import ontology_hardneg as hn
import ontology_dataset_a as da
import ontology_dataset_c as dc
from ontology_fixture import typed
from ontology_harness import HarnessError, run_sources, run_sqlite
from ontology_publish import PublishError, summarize
from ontology_score import score, score_keys, score_merges

HARDNEG_SEED = "v1"
# A table only another tenant can see; any output of a run that names it is a leak across tenants.
OTHER_TENANT_CANARY = "zz_canary_other_tenant_5d1f"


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


def run(name, binary, hardneg=False, label="", keys=False):
    """With keys, the databases are stripped of every declared key too and the guessed identity keys are scored."""
    if keys and hardneg:
        raise BenchError("hard negatives are foreign-key decoys: run them without --keys")
    d = F.DATASETS[name]
    cache = F.cache_dir()
    out = F.extract(F.fetch(d["url"], d["sha256"], cache / f"{name}.zip"), cache / name)
    if d.get("inner"):
        F.extract(out / d["inner"], cache / f"{name}_inner")
    variant = f"keys-v{od.KEY_STRIPPER_VERSION}" if keys else f"v{od.STRIPPER_VERSION}"
    prepared = cache / "prepared" / f"{name}-{variant}.{od.SPLIT_VERSION}"
    prepared.mkdir(parents=True, exist_ok=True)

    def build_base():
        truth, dropped = od.prepare(name, d["sha256"], F.databases(name), prepared / "dbs", keys=keys)
        (prepared / "dropped.json").write_text(json.dumps(dropped, sort_keys=True, indent=1) + "\n", encoding="utf-8")
        return truth
    want = od.keys_sha(d["sha256"]) if keys else od.dataset_sha(d["sha256"])
    truth = _load_or_build(prepared / "truth.json", want, build_base)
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
    preds = run_sqlite(binary, dbs, truth, work / "server", keys=keys)
    results = score_keys(truth, preds) if keys else score(truth, preds)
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


def _docker(container, args, stdin=b""):
    r = subprocess.run(["docker", "exec", "-i", container, *args], input=stdin, capture_output=True)
    if r.returncode:
        raise BenchError(f"docker exec {args[0]} in {container} failed: {r.stderr.decode(errors='replace')[-300:]}")


def _leaks(folder, needles):
    """Needles in a run's outputs. The server's own store (db/) is skipped: the isolation proof has the other
    tenant read its own source, which rightly stores that tenant's schema there."""
    found, folder = [], pathlib.Path(folder)
    for path in folder.rglob("*"):
        if path.is_file() and path.relative_to(folder).parts[0] != "db":
            data = path.read_bytes()
            found += [f"{path.name} holds {n!r}" for n in needles if n.encode() in data]
    return found


def run_dataset_a(binary, seed, split, label, accounts=200):
    """Dataset A on live Postgres and MongoDB (from AIKOQL_BENCH_PG_URL and AIKOQL_BENCH_MONGO_URL, loaded through
    the containers AIKOQL_BENCH_PG_CONTAINER and AIKOQL_BENCH_MONGO_CONTAINER) plus a SQLite file. Another tenant's
    source sits in the same server; a run whose outputs name its table, or a Dataset A row value, is refused."""
    pg, mongo = os.environ.get("AIKOQL_BENCH_PG_URL"), os.environ.get("AIKOQL_BENCH_MONGO_URL")
    if not (pg and mongo):
        raise BenchError("set AIKOQL_BENCH_PG_URL and AIKOQL_BENCH_MONGO_URL")
    pg_box = os.environ.get("AIKOQL_BENCH_PG_CONTAINER", "onto2bench-postgres-1")
    mongo_box = os.environ.get("AIKOQL_BENCH_MONGO_CONTAINER", "onto2bench-mongo-1")
    ds = da.generate(seed, accounts, split)
    db = f"dataset_a_s{seed}"
    work = F.cache_dir() / "runs" / f"dataset_a_s{seed}-{time.strftime('%Y%m%dT%H%M%S')}-{time.time_ns() % 10**6}"
    work.mkdir(parents=True)
    user = urllib.parse.urlsplit(pg).username or "postgres"
    for sql in (f"DROP DATABASE IF EXISTS {db}", f"CREATE DATABASE {db}"):
        _docker(pg_box, ["psql", "-q", "-U", user, "-d", "postgres", "-c", sql])
    _docker(pg_box, ["psql", "-q", "-v", "ON_ERROR_STOP=1", "-U", user, "-d", db], da.postgres_sql(ds["sources"]["crm"]).encode())
    for name, t in ds["sources"]["events"]["tables"].items():
        docs = "".join(json.dumps(d, sort_keys=True) + "\n" for d in t["rows"]).encode()
        _docker(mongo_box, ["mongoimport", "--quiet", "--drop", "--db", db, "--collection", name], docs)
    da.write_sqlite(ds["sources"]["shop"], work / "shop.sqlite")
    other = sqlite3.connect(work / "other.sqlite")
    other.execute(f'CREATE TABLE "{OTHER_TENANT_CANARY}" (account_id INTEGER PRIMARY KEY, buyer_id INTEGER)')
    other.close()
    sources = [{"name": "crm", "kind": "postgres", "url": urllib.parse.urlsplit(pg)._replace(path=f"/{db}").geturl()},
               {"name": "shop", "kind": "sqlite", "url": str(work / "shop.sqlite")},
               {"name": "events", "kind": "mongodb", "url": mongo, "database": db},
               {"name": "other", "kind": "sqlite", "url": str(work / "other.sqlite"), "tenant": "beta"}]
    containers = {f"{s}.{t}" for s in ("crm", "shop", "events") for t in ds["sources"][s]["tables"]}
    preds = run_sources(binary, sources, containers, ds["truth"], work / "server")
    password = urllib.parse.urlsplit(pg).password
    leaks = _leaks(work / "server", [OTHER_TENANT_CANARY, ds["canary"]] + ([password] if password else []))
    if leaks:
        raise BenchError(f"a run output leaked: {'; '.join(leaks)}")
    results, merged = score(ds["truth"], preds), score_merges(ds["truth"], preds)
    for fname, doc in (("predictions.json", preds), ("results.json", results), ("merges.json", merged)):
        (work / fname).write_text(json.dumps(doc, sort_keys=True, indent=1) + "\n", encoding="utf-8")
    summary, m = summarize(results, label), summarize(merged, label)
    summary["merges"] = {k: m[k] for k in ("micro", "splits")}
    return summary


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    r = sub.add_parser("run")
    r.add_argument("dataset", choices=sorted(F.DATASETS))
    r.add_argument("--bin", required=True)
    r.add_argument("--hardneg", action="store_true")
    r.add_argument("--keys", action="store_true", help="strip identity keys too and score the guessed keys")
    r.add_argument("--label", required=True)
    r.add_argument("--out", required=True)
    c = sub.add_parser("run-c", help="the device-intelligence case on live ClickHouse and Postgres")
    c.add_argument("--bin", required=True)
    c.add_argument("--label", required=True)
    c.add_argument("--out", required=True)
    c.add_argument("--fixture", help="also write the published ontology as a kernel decoder fixture")
    ra = sub.add_parser("run-a", help="Dataset A on live Postgres and MongoDB plus SQLite")
    ra.add_argument("--bin", required=True)
    ra.add_argument("--seed", type=int, default=7)
    ra.add_argument("--split", choices=("dev", "heldout"), default="dev")
    ra.add_argument("--label", required=True)
    ra.add_argument("--out", required=True)
    a = ap.parse_args(argv)
    try:
        if a.cmd == "run-a":
            summary = run_dataset_a(a.bin, a.seed, a.split, a.label)
        elif a.cmd == "run-c":
            summary = run_device_intel(a.bin, a.label, a.fixture)
        else:
            summary = run(a.dataset, a.bin, a.hardneg, a.label, a.keys)
    except (BenchError, HarnessError, PublishError, F.FetchError) as e:
        print(f"error: {e}", file=sys.stderr)
        return 2
    pathlib.Path(a.out).write_text(json.dumps(summary, sort_keys=True, indent=1) + "\n", encoding="utf-8")
    print(json.dumps({k: summary["splits"][k] for k in summary["splits"]}))
    return 0


if __name__ == "__main__":
    sys.exit(main())
