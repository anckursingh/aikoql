#!/usr/bin/env python3
"""One entry point for the foreign-key benchmark: fetch, strip, hard negatives, the real binary, score, summarize.

    python3 benchmarks/scripts/ontology_bench.py run spider --bin target/release/aikoql --label baseline \\
        --out benchmarks/results/ontology/DATE-baseline-spider.json [--hardneg]

Everything heavy lives in the cache ($AIKOQL_BENCH_CACHE or ~/.cache/aikoql-bench): the archive, the stripped copies
and their truth (reused while their hash still matches the code), and each run's server log, predictions and full
results. Only the aggregate summary is written to --out.
"""
import argparse, json, os, pathlib, re, sqlite3, subprocess, sys, time, urllib.parse

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))  # siblings, even under python3 -I
import ontology_dataset as od  # noqa: E402
import ontology_fetch as F
import ontology_hardneg as hn
import ontology_link_facts as lf
import ontology_dataset_a as da
import ontology_dataset_c as dc
import ontology_questions as Q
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


def _facts(folder, truth, dbs):
    """The truth facts for the scorer, built once next to the truth; the scorer refuses facts of other truth."""
    path = folder / "facts.json"
    if path.exists():
        facts = json.loads(path.read_text(encoding="utf-8"))
        if facts.get("dataset_sha256") == truth["sha256"]:
            return facts
    facts = lf.link_facts(truth, str(dbs))
    path.write_text(json.dumps(facts, sort_keys=True, indent=1) + "\n", encoding="utf-8")
    return facts


def _only(doc, split, cases):
    """The cases of one split; the server never sees the rest, so a tuning run cannot show held-out numbers."""
    return dict(doc, cases=[c for c in doc["cases"] if c["case"] in cases]) if split else doc


def run(name, binary, hardneg=False, label="", keys=False, mode="schema", hardneg_seed=HARDNEG_SEED, split=None):
    """With keys, the databases are stripped of every declared key too and the guessed identity keys are scored.
    mode "schema" is the name rule as the baseline ran it; "profile" discovers with a profile first. A hard-negative
    seed other than the default builds a set of its own (the default set is the one tuned against)."""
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
    dbs, folder, decoys = prepared / "dbs", prepared, None
    if hardneg:
        hdir = prepared / f"hardneg-v{hn.HARDNEG_VERSION}-{hardneg_seed}"
        hdir.mkdir(exist_ok=True)

        def build_hn():
            t, decoys = hn.build_hardneg(truth, dbs, hdir / "dbs", hardneg_seed)
            (hdir / "decoys.json").write_text(json.dumps(decoys, sort_keys=True, indent=1) + "\n", encoding="utf-8")
            return t
        truth = _load_or_build(hdir / "truth.json", hn.hardneg_sha(truth["sha256"], hardneg_seed), build_hn)
        dbs, folder = hdir / "dbs", hdir
        decoys = json.loads((hdir / "decoys.json").read_text(encoding="utf-8"))
    work = cache / "runs" / f"{truth['dataset']}-{time.strftime('%Y%m%dT%H%M%S')}-{time.time_ns() % 10**6}"
    facts = None if keys else _facts(folder, truth, dbs)
    if split:
        if split not in ("dev", "heldout", "hardneg"):
            raise BenchError("split must be dev, heldout or hardneg")
        keep = {c["case"] for c in truth["cases"] if c["split"] == split}
        truth, facts = _only(truth, split, keep), facts and _only(facts, split, keep)
        decoys = decoys and {k: v for k, v in decoys.items() if k in keep}
    preds = run_sqlite(binary, dbs, truth, work / "server", keys=keys, mode=mode)
    if split:
        preds["config"]["split"] = split
    results = score_keys(truth, preds) if keys else score(truth, preds, facts=facts, decoys=decoys)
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


SCRATCH_PREFIX = "zzq_scratch_"
CASE_VISITS = "FROM numbers(200000)"  # the case's bulk visits; the scratch copy seeds Q.SCRATCH_VISITS of them


def run_questions(binary, label):
    """The device-intelligence questions on scratch copies of the case, reseeded from its scripts (Q1 changes a
    device at the source, so the shared seed is never touched). Truth comes from SQL before the server sees
    anything; the scratch databases are dropped whatever happens."""
    ch_url, pg_url = os.environ.get("AIKOQL_BENCH_CH_URL"), os.environ.get("AIKOQL_BENCH_PG_URL")
    if not (ch_url and pg_url):
        raise BenchError("set AIKOQL_BENCH_CH_URL and AIKOQL_BENCH_PG_URL")
    ch_box = os.environ.get("AIKOQL_BENCH_CH_CONTAINER", "ontobench-clickhouse-1")
    pg_box = os.environ.get("AIKOQL_BENCH_PG_CONTAINER", "ontobench-postgres-1")
    chu, pgu = urllib.parse.urlsplit(ch_url), urllib.parse.urlsplit(pg_url)
    db = f"{SCRATCH_PREFIX}{os.getpid()}_{time.time_ns() % 10**9}"
    ch_auth = ["--user", chu.username or "default"] + (["--password", chu.password] if chu.password else [])
    pg_user = pgu.username or "postgres"

    def out(container, args):
        r = subprocess.run(["docker", "exec", container, *args], capture_output=True)
        if r.returncode:
            raise BenchError(f"docker exec {args[0]} in {container} failed: {r.stderr.decode(errors='replace')[-300:]}")
        return r.stdout.decode()

    ch = lambda sql: out(ch_box, ["clickhouse-client", *ch_auth, "--database", db, "--query", sql])
    pg = lambda sql: out(pg_box, ["psql", "-tA", "-U", pg_user, "-d", db, "-c", sql])
    scripts = dc.SCRIPTS
    work = F.cache_dir() / "runs" / f"questions-{time.strftime('%Y%m%dT%H%M%S')}-{time.time_ns() % 10**6}"
    done = False
    try:
        seed = re.sub(r"\bdevice_intel\b", db, (scripts / "clickhouse.sql").read_text(encoding="utf-8"))
        if seed.count(CASE_VISITS) != 1:
            raise BenchError("the case's visits seed changed: update CASE_VISITS")
        seed = seed.replace(CASE_VISITS, f"FROM numbers({Q.SCRATCH_VISITS})")
        _docker(ch_box, ["clickhouse-client", *ch_auth, "--multiquery"], seed.encode())
        _docker(pg_box, ["psql", "-q", "-U", pg_user, "-d", "postgres", "-c", f"CREATE DATABASE {db}"])
        _docker(pg_box, ["psql", "-q", "-v", "ON_ERROR_STOP=1", "-U", pg_user, "-d", db],
                (scripts / "postgres.sql").read_bytes())
        t = Q.truth(ch, pg)
        imp = "/api/v1/sources/import"

        imports = []

        def questions(srv):
            imports.append(srv.call(imp, {"source": "crm", "containers": ["accounts"]}))  # first: links to it resolve
            imports.append(srv.call(imp, {"source": "device-intel",
                                          "containers": ["devices", "device_activity", "risk_decisions", "visits"]}))
            ch(f"INSERT INTO devices SELECT visitor_id, first_seen, now() + toIntervalMinute(5), browser, os, screen, "
               f"timezone, language, incognito, hardware_concurrency, {Q.Q1_NEW_RISK}, fingerprint_hash "
               f"FROM devices FINAL WHERE visitor_id = '{t['q1']['device']}'")
            imports.append(srv.call(imp, {"source": "device-intel", "containers": ["devices"]}))
            return Q.ask(srv, t)

        # every row is imported: a cut would read as wrong answers
        sources = [{"name": "device-intel", "kind": "clickhouse", "url": ch_url, "database": db, "import_max_rows": 1_000_000},
                   {"name": "crm", "kind": "postgres", "url": pgu._replace(path=f"/{db}").geturl()}]
        containers = {f"device-intel.{x}" for x in ("devices", "visits", "risk_decisions", "device_activity")}
        preds, _, answers = run_sources(binary, sources, containers | {"crm.accounts"}, dc.truth(), work / "server",
                                        publish=True, then=questions)
        done = True
    finally:
        drops = (("ClickHouse", [ch_box, "clickhouse-client", *ch_auth, "--query", f"DROP DATABASE IF EXISTS {db}"]),
                 ("Postgres", [pg_box, "psql", "-q", "-U", pg_user, "-d", "postgres", "-c",
                               f"DROP DATABASE IF EXISTS {db} WITH (FORCE)"]))
        left = [where for where, args in drops if subprocess.run(["docker", "exec", *args], capture_output=True).returncode]
        if left:
            msg = f"scratch database {db} was not dropped in {' and '.join(left)}: drop it by hand"
            if done:
                raise BenchError(msg)
            print(f"warning: {msg}", file=sys.stderr)  # the run's own error is the one to raise
    graded = Q.grade(t, answers)
    for fname, doc in (("truth.json", t), ("answers.json", answers), ("grade.json", graded)):
        (work / fname).write_text(json.dumps(doc, sort_keys=True, indent=1) + "\n", encoding="utf-8")
    return {"dataset": "device_intel_questions", "dataset_sha256": Q.questions_sha(dc.truth()["sha256"]),
            "questions_version": Q.QUESTIONS_VERSION, "label": label, "binary": preds["config"]["binary"],
            "scratch_visits": Q.SCRATCH_VISITS, "imports": Q.tally(imports), "questions": graded}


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
    pg_box = os.environ.get("AIKOQL_BENCH_PG_CONTAINER", "ontobench-postgres-1")
    mongo_box = os.environ.get("AIKOQL_BENCH_MONGO_CONTAINER", "ontobench-mongo-1")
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
    r.add_argument("--mode", choices=("schema", "profile"), default="schema")
    r.add_argument("--hardneg-seed", default=HARDNEG_SEED, help="another seed builds a separate hard-negative set")
    r.add_argument("--split", choices=("dev", "heldout", "hardneg"), help="run and score only this split's cases")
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
    rq = sub.add_parser("run-q", help="the device-intelligence questions on scratch copies of the case")
    rq.add_argument("--bin", required=True)
    rq.add_argument("--label", required=True)
    rq.add_argument("--out", required=True)
    a = ap.parse_args(argv)
    try:
        if a.cmd == "run-q":
            summary = run_questions(a.bin, a.label)
        elif a.cmd == "run-a":
            summary = run_dataset_a(a.bin, a.seed, a.split, a.label)
        elif a.cmd == "run-c":
            summary = run_device_intel(a.bin, a.label, a.fixture)
        else:
            summary = run(a.dataset, a.bin, a.hardneg, a.label, a.keys, a.mode, a.hardneg_seed, a.split)
    except (BenchError, HarnessError, PublishError, F.FetchError, Q.QuestionError, lf.FactsError) as e:
        print(f"error: {e}", file=sys.stderr)
        return 2
    pathlib.Path(a.out).write_text(json.dumps(summary, sort_keys=True, indent=1) + "\n", encoding="utf-8")
    print(json.dumps(summary.get("splits") or summary.get("questions")))
    return 0


if __name__ == "__main__":
    sys.exit(main())
