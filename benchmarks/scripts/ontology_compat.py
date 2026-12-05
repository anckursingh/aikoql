#!/usr/bin/env python3
"""Compatibility and volume checks for stored ontologies, on the real binary over a real store.

    python3 benchmarks/scripts/ontology_compat.py publish-restart --bin B --out O.json
    python3 benchmarks/scripts/ontology_compat.py downgrade --bin B --old-bin OLD --out O.json
    python3 benchmarks/scripts/ontology_compat.py newer-schema --bin B --old-bin OLD --out O.json
    python3 benchmarks/scripts/ontology_compat.py volume --bin B --dataset spider --out O.json
    python3 benchmarks/scripts/ontology_compat.py preview-golden --bin B --golden DIR (--capture | --out O.json)
    python3 benchmarks/scripts/ontology_compat.py proposals --bin B --out O.json [--kills N]
    python3 benchmarks/scripts/ontology_compat.py discovery-golden --bin B --golden DIR (--capture | --out O.json)

preview-golden records (--capture) or compares the source-publish preview of a fixed set of sources: the
device-intel case, Dataset A's SQLite source, the first ten prepared Spider databases and every BIRD one. DIR holds
dataset content, so it belongs in the benchmark cache, never in the repository.

The first three run on the seeded device-intelligence case (AIKOQL_BENCH_CH_URL and AIKOQL_BENCH_PG_URL, see
scripts/case-device-intelligence/README.md). OLD is a build from before ontologies recorded their origin and schema
version. volume publishes every database of a prepared benchmark (run ontology_bench.py run DATASET first) into one
ontology, one database at a time, and times its round trips. proposals records a discovery run of the device-intel
case twice and once more after a restart (the retries write nothing), then records every prepared Spider database
in one run on a clean store, and on N more stores kills the server (SIGKILL) at spread-out points of the same run,
restarts it, checks the store holds the whole run or none of it, records again and requires the clean run's records.
discovery-golden records (--capture) or compares what discovery stores in schema and in sample mode for the
device-intel case, a fixed Mongo collection, a fixed Neo4j label (both seeded through their containers) and five
prepared Spider databases, and reports how many rows each server says it read; every mode runs twice and must give
the same result. It also needs AIKOQL_BENCH_MONGO_URL and AIKOQL_BENCH_NEO4J_URL. Each check exits non-zero on the first broken
expectation; the summary written to --out holds no row value, URL or credential.
"""
import argparse, copy, json, os, pathlib, platform, secrets, shutil, subprocess, sys, threading, time, urllib.error, urllib.parse

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))  # siblings, even under python3 -I
import ontology_dataset as od  # noqa: E402
import ontology_fetch as F
from ontology_harness import Server, _commit, _refusal, _version, config_toml

DISCOVER, PUBLISH, ONTOLOGY = "/api/v1/sources/discover", "/api/v1/sources/ontology", "/api/v1/ontology"
GRAPH = "/api/v1/graph"
DEVICE = ("crm", "device-intel")
# Unknown keys a newer server might write, at the top and in a class. Every value keeps its type through JSON.
FUTURE = {"kind": "metric", "n": 3, "ratio": 2.5, "ok": True, "none": None, "tags": ["a", "b"], "at": {"x": -1}}
CANARY = "canary-7e1d-stored-text"


class CheckError(Exception):
    pass


def expect(ok, what):
    if not ok:
        raise CheckError(what)


def diff(a, b, path="$"):
    """Where two JSON values differ, as paths; a value and its type must both match (1 is not 1.0 or True)."""
    if type(a) is not type(b):
        return [path]
    if isinstance(a, dict):
        return [p for k in sorted(a.keys() | b.keys())
                for p in ([f"{path}.{k}"] if k not in a or k not in b else diff(a[k], b[k], f"{path}.{k}"))]
    if isinstance(a, list):
        if len(a) != len(b):
            return [path]
        return [p for i, (x, y) in enumerate(zip(a, b)) for p in diff(x, y, f"{path}[{i}]")]
    return [] if a == b else [path]


class Store:
    """One data directory, served by one server after another."""

    def __init__(self, work, sources, envs):
        self.work, self.envs, self.runs = pathlib.Path(work), envs, 0
        self.work.mkdir(parents=True)
        self.password = secrets.token_urlsafe(18)
        (self.work / "aikoql.toml").write_text(config_toml(sources))

    def serve(self, binary, db=None):
        self.runs += 1
        return Server(binary, self.work / "aikoql.toml", self.envs, self.work / f"run{self.runs}",
                      db=db or self.work / "db", password=self.password)


def device_store(work):
    ch, pg = os.environ.get("AIKOQL_BENCH_CH_URL"), os.environ.get("AIKOQL_BENCH_PG_URL")
    if not (ch and pg):
        raise CheckError("set AIKOQL_BENCH_CH_URL and AIKOQL_BENCH_PG_URL to the seeded device-intel case")
    return Store(work, [("crm", "postgres", "OB_0"), ("device-intel", "clickhouse", "OB_1", "device_intel")],
                 {"OB_0": pg, "OB_1": ch})


def active(srv):
    return srv.get(ONTOLOGY).get("data", {})


def rows(srv, query):
    return srv.get("/api/aikoql?query=" + urllib.parse.quote(query)).get("results", [])


def save(srv, definition, version, **extra):
    return srv.call(ONTOLOGY, {"definition": definition, "expected_version": version, **extra})


def publish(srv, sources, timings=None):
    """Discover and publish sources over the active ontology with every suggested link, as a reviewer would."""
    for n in sources:
        srv.call(DISCOVER, {"source": n})
    t = time.perf_counter()
    preview = srv.call(PUBLISH, {"sources": list(sources), "preview": True})
    rels = [{"name": l["name"], "from": l["from"], "to": l["to"]} for l in preview.get("links", [])]
    body = {"sources": list(sources), "preview": False, "fingerprints": preview.get("fingerprints"),
            "relationships": rels}
    if preview.get("active_version") is not None:
        body["expected_version"] = preview["active_version"]
    out = srv.call(PUBLISH, body)
    if timings is not None:
        timings.append(time.perf_counter() - t)
    return out


def discovered_then_published(srv):
    """A discovered base from imported rows, then a source publish over it: (base, published)."""
    for n in DEVICE:
        srv.call(DISCOVER, {"source": n})
    srv.call("/api/v1/sources/import", {"source": "crm", "containers": ["accounts"]})
    srv.call("/api/v1/discover-ontology", {"preview": False})
    base = active(srv)
    expect((base.get("source"), base.get("origin"), base.get("origin_inferred")) == ("auto-discovered", "discovered", False),
           f"the discovered base reads {base.get('source')}/{base.get('origin')}/{base.get('origin_inferred')}")
    publish(srv, DEVICE)
    # rows are typed by the mapping an import finds, so these come after the publish
    srv.call("/api/v1/sources/import", {"source": "device-intel", "containers": ["devices"]})
    return base, active(srv)


def expect_published(o, when):
    got = (o.get("source"), o.get("origin"), o.get("origin_inferred"), "diagnostics" in o)
    expect(got == ("manual", "hybrid", False, False), f"{when}: the published ontology reads {got}")


def check_publish_restart(new, work):
    store = device_store(work)
    srv = store.serve(new)
    try:
        _, before = discovered_then_published(srv)
        expect_published(before, "before the restart")
        devices = len(rows(srv, "MATCH Device RETURN *"))
        expect(devices > 0, "no Device row through the published ontology")
    finally:
        srv.stop()
    srv = store.serve(new)
    try:
        after = active(srv)
        expect_published(after, "after the restart")
        expect(not diff(before, after), f"the restart changed the ontology at {diff(before, after)}")
        expect(len(rows(srv, "MATCH Device RETURN *")) == devices, "the restart changed the Device rows")
    finally:
        srv.stop()
    return {"before_restart": {"source": "manual", "origin": "hybrid", "origin_inferred": False},
            "after_restart": "identical", "device_rows": devices,
            "classes": len(after["properties"]["classes"]), "relationships": len(after["properties"]["relationships"])}


def with_future_keys(props):
    p = copy.deepcopy(props)
    p["x_future_section"] = FUTURE
    p["classes"][0]["x_future_class"] = FUTURE
    return p


def check_downgrade(new, old, work):
    store = device_store(work)
    srv = store.serve(new)
    try:
        _, published = discovered_then_published(srv)
        save(srv, with_future_keys(published["properties"]), published["version"])
        written = active(srv)
        expect_published(written, "after an edit adding unknown keys")
        expect(written["properties"]["x_future_section"] == FUTURE, "the edit lost an unknown key")
    finally:
        srv.stop()
    # the older build reads the same store, and its queries compile against it
    srv = store.serve(old)
    try:
        seen = active(srv)
        old_props = diff(written["properties"], seen.get("properties"))
        expect(not old_props, f"the older build reads different properties at {old_props}")
        old_rows = len(rows(srv, "MATCH Device RETURN *"))
        expect(old_rows > 0, "the older build compiles no Device query against the newer ontology")
    finally:
        srv.stop()
    old_log = (srv.work / "server.log").read_text(errors="replace")
    warned = [l for l in old_log.lower().splitlines() if "warn" in l and "ontolog" in l]
    expect(not warned, f"the older build logged {len(warned)} ontology warnings")
    # back on this build: the REST round trip keeps origin and the unknown keys, equal as values
    srv = store.serve(new)
    try:
        back = active(srv)
        expect(not diff(written["properties"], back["properties"]), "the downgrade changed the stored ontology")
        save(srv, back["properties"], back["version"])
        again = active(srv)
        lost = diff(written["properties"], again["properties"])
        expect(not lost, f"the REST round trip changed {lost}")
        expect_published(again, "after the REST round trip")
    finally:
        srv.stop()
    # what a save on the older build does to the same keys, on a copy: the rollback note
    shutil.copytree(store.work / "db", store.work / "db-old-save")
    srv = store.serve(old, db=store.work / "db-old-save")
    try:
        here = active(srv)
        save(srv, here["properties"], here["version"])
        old_save_lost = diff(written["properties"], active(srv)["properties"])
    finally:
        srv.stop()
    return {"older_build_reads": "identical properties", "older_build_device_rows": old_rows,
            "round_trip_after_downgrade": "identical, origin hybrid", "older_build_rest_save_changes": old_save_lost}


def newer_definition():
    return {"namespace": "ns", "version": "1.0", "schema_version": 2,
            "classes": [{"name": "Device", "description": CANARY}],
            "relationships": [], "property_defs": [], "mappings": [], "metrics": [{"name": "revenue"}]}


def refused_by(call, code, what):
    got = _refusal(call)
    expect(got is not None, f"{what}: accepted")
    status, body = got
    text = body.decode(errors="replace")
    expect(400 <= status < 500 and code in text, f"{what}: HTTP {status} without {code}")
    expect(CANARY not in text, f"{what}: the refusal echoed stored text")
    return status


def check_newer_schema(new, old, work):
    store = device_store(work)
    srv = store.serve(old)  # a build without the gate stands in for a newer server
    try:
        srv.call(ONTOLOGY, {"definition": newer_definition()})
    finally:
        srv.stop()
    srv = store.serve(new)
    try:
        head = active(srv)
        p = head.get("properties", {})
        expect(p.get("schema_version") == 2 and p.get("metrics") == [{"name": "revenue"}],
               "this build did not read the newer ontology as stored")
        v1 = {k: v for k, v in p.items() if k != "schema_version"}
        for n in DEVICE:
            srv.call(DISCOVER, {"source": n})
        preview = srv.call(PUBLISH, {"sources": list(DEVICE), "preview": True})
        writes = {
            "REST save, unchanged": lambda: save(srv, p, head["version"]),
            "REST save, as version 1": lambda: save(srv, v1, head["version"]),
            "source publish": lambda: srv.call(PUBLISH, {"sources": list(DEVICE), "preview": False,
                                                         "fingerprints": preview.get("fingerprints"),
                                                         "expected_version": head["version"]}),
            "discovery": lambda: srv.call("/api/v1/discover-ontology", {"preview": False}),
            "remember, update": lambda: srv.call("/api/v1/remember", {"type_name": "Ontology", "koid": head["koid"],
                                                                      "properties": v1}),
            "remember, create": lambda: srv.call("/api/v1/remember", {"type_name": "Ontology",
                                                                      "properties": newer_definition()}),
        }
        statuses = {what: refused_by(w, "ONT-CODEC-001", what) for what, w in writes.items()}
        expect(not diff(head, active(srv)), "a refused save changed the active ontology")
    finally:
        srv.stop()
    srv = store.serve(new)
    try:
        expect(not diff(head, active(srv)), "the newer ontology changed across a restart")
    finally:
        srv.stop()
    return {"read": "schema_version 2 and its unknown section", "refused": statuses, "after_refusals": "unchanged"}


GOLDEN_SPIDER = 10


def prepared_cases(dataset):
    prepared = F.cache_dir() / "prepared" / f"{dataset}-v{od.STRIPPER_VERSION}.{od.SPLIT_VERSION}"
    truth = prepared / "truth.json"
    if not truth.is_file():
        raise CheckError(f"no prepared {dataset}: run ontology_bench.py run {dataset} first")
    cases = sorted(c["case"] for c in json.loads(truth.read_text(encoding="utf-8"))["cases"])
    return prepared, cases


def previews(new, work):
    """The preview of each fixed source set, by name; nothing is published."""
    import ontology_dataset_a as da
    work = pathlib.Path(work)
    work.mkdir(parents=True)
    da.write_sqlite(da.generate(7, 200, "dev")["sources"]["shop"], work / "shop.sqlite")
    sqlite = {"dataset_a.shop": work / "shop.sqlite"}
    for dataset, take in (("spider", GOLDEN_SPIDER), ("bird_dev", None)):
        prepared, cases = prepared_cases(dataset)
        sqlite.update({f"{dataset}.{c}": prepared / "dbs" / f"{c}.sqlite" for c in cases[:take]})
    store = device_store(work / "device")
    srv = store.serve(new)
    try:
        for n in DEVICE:
            srv.call(DISCOVER, {"source": n})
        out = {"device_intel": srv.call(PUBLISH, {"sources": list(DEVICE), "preview": True})}
    finally:
        srv.stop()
    names = sorted(sqlite)
    store = Store(work / "sqlite", [(f"s{i}", "sqlite", f"OB_{i}") for i in range(len(names))],
                  {f"OB_{i}": str(sqlite[n].resolve()) for i, n in enumerate(names)})
    srv = store.serve(new)
    try:
        for i, n in enumerate(names):
            srv.call(DISCOVER, {"source": f"s{i}"})
            out[n] = srv.call(PUBLISH, {"sources": [f"s{i}"], "preview": True})
    finally:
        srv.stop()
    return out


def check_preview_golden(new, golden, capture, work):
    golden = pathlib.Path(golden)
    got = previews(new, work)
    if capture:
        golden.mkdir(parents=True, exist_ok=False)
        for name, preview in got.items():
            (golden / f"{name}.json").write_text(json.dumps(preview, sort_keys=True, indent=1) + "\n", encoding="utf-8")
        return {"captured": len(got)}
    want = {p.stem: json.loads(p.read_text(encoding="utf-8")) for p in golden.glob("*.json")}
    expect(sorted(want) == sorted(got), f"the golden holds {sorted(want)}, the run {sorted(got)}")
    changed = {n: diff(want[n], got[n])[:5] for n in sorted(got) if diff(want[n], got[n])}
    expect(not changed, f"previews changed: {changed}")
    return {"previews": len(got), "unchanged": True}


# discovery-golden: what discovery stores per source and mode, plus what each server says it read.
TABLE_TYPE = "aikoql:source-table"
GOLDEN_MONGO_DB, GOLDEN_LABEL = "ontobench_golden", "GoldenPerson"


def golden_docs(n=40):
    """Fixed documents with mixed types, nulls, absent fields and nesting: the profile of all of them is exact."""
    out = []
    for i in range(n):
        d = {"_id": f"p{i:03d}", "name": f"person {i}", "age": i % 7 * 10 if i % 5 else None}
        if i % 3:
            d["email"] = f"user{i}@example.test"
        d["score"] = (i * 1.5) if i % 4 else f"{i}"
        if i % 2:
            d["address"] = {"city": f"city {i % 4}", "zip": 10000 + i}
        out.append(d)
    return out


def golden_cypher(n=30):
    """Nodes of one label with a mandatory and an optional property and a relationship, created afresh."""
    lines = [f"MATCH (n:{GOLDEN_LABEL}) DETACH DELETE n;"]
    for i in range(n):
        extra = f", nick: 'nick {i}'" if i % 2 else ""
        lines.append(f"CREATE (:{GOLDEN_LABEL} {{pid: {i}, name: 'person {i}'{extra}}});")
    lines.append(f"MATCH (a:{GOLDEN_LABEL}), (b:{GOLDEN_LABEL}) WHERE b.pid = a.pid + 1 CREATE (a)-[:KNOWS]->(b);")
    return "\n".join(lines) + "\n"


def stored_containers(srv):
    """The stored containers of every discovered source, by source then container name, row counts left out: they
    are estimates the source may change between runs."""
    g = srv.get(f"{GRAPH}?type={urllib.parse.quote(TABLE_TYPE)}&detail=1")["data"]
    out = {}
    for n in g["nodes"]:
        if n["type_name"] != TABLE_TYPE:
            continue
        c = n["properties"]["container"]
        c = json.loads(c) if isinstance(c, str) else copy.deepcopy(c)
        c.pop("row_count", None)
        out.setdefault(n["properties"]["source"], {})[c["name"]] = c
    return out


def _sh(container, args, stdin=b""):
    r = subprocess.run(["docker", "exec", "-i", container, *args], input=stdin, capture_output=True)
    if r.returncode:
        raise CheckError(f"docker exec {args[0]} in {container} failed: {r.stderr.decode(errors='replace')[-300:]}")
    return r.stdout.decode()


def read_counters(boxes):
    """What each server says it has read so far. Postgres: tuples read from the crm database's tables. ClickHouse:
    rows read by queries that touched the device_intel database (catalog reads go to the system database). Mongo:
    documents returned."""
    pg = _sh(boxes["pg"], ["psql", "-U", "aikoql", "-d", "crm", "-tAc",
                           "SELECT pg_stat_force_next_flush(); SELECT coalesce(sum(seq_tup_read),0)+coalesce(sum(idx_tup_fetch),0)"
                           " FROM pg_stat_user_tables"]).split()[-1]
    _sh(boxes["ch"], ["clickhouse-client", "--password", "aikoql-dev-only", "-q", "SYSTEM FLUSH LOGS"])
    ch = _sh(boxes["ch"], ["clickhouse-client", "--password", "aikoql-dev-only", "-q",
                           "SELECT sum(read_rows) FROM system.query_log WHERE type = 'QueryFinish'"
                           " AND has(databases, 'device_intel')"]).strip()
    mongo = _sh(boxes["mongo"], ["mongosh", "--quiet", "--eval",
                                 "Number(db.serverStatus().metrics.document.returned)"]).strip()
    return {"postgres_tuples": int(pg), "clickhouse_rows": int(ch or 0), "mongo_documents": int(mongo)}


def discoveries(new, work, mode):
    """Discover every golden source in one mode on a fresh store: the stored containers and the server counters'
    growth. Spider SQLite files are opened read-only by the server and have no counter."""
    pg, ch = os.environ.get("AIKOQL_BENCH_PG_URL"), os.environ.get("AIKOQL_BENCH_CH_URL")
    mongo, neo = os.environ.get("AIKOQL_BENCH_MONGO_URL"), os.environ.get("AIKOQL_BENCH_NEO4J_URL")
    if not (pg and ch and mongo and neo):
        raise CheckError("set AIKOQL_BENCH_PG_URL, AIKOQL_BENCH_CH_URL, AIKOQL_BENCH_MONGO_URL and AIKOQL_BENCH_NEO4J_URL")
    boxes = {k: os.environ.get(f"AIKOQL_BENCH_{k.upper()}_CONTAINER", f"ontobench-{v}-1")
             for k, v in (("pg", "postgres"), ("ch", "clickhouse"), ("mongo", "mongo"), ("neo4j", "neo4j"))}
    docs = "\n".join(json.dumps(d) for d in golden_docs()).encode()
    _sh(boxes["mongo"], ["mongoimport", "--quiet", "--drop", "--db", GOLDEN_MONGO_DB, "--collection", "people"], docs)
    neo_pw = urllib.parse.urlsplit(neo).password or ""
    _sh(boxes["neo4j"], ["cypher-shell", "-u", "neo4j", "-p", neo_pw], golden_cypher().encode())
    prepared, cases = prepared_cases("spider")
    spider = sorted(cases)[:5]
    sources = [("crm", "postgres", "OB_0"), ("device-intel", "clickhouse", "OB_1", "device_intel"),
               ("golden-mongo", "mongodb", "OB_2", GOLDEN_MONGO_DB), ("golden-neo4j", "neo4j", "OB_3")]
    envs = {"OB_0": pg, "OB_1": ch, "OB_2": mongo, "OB_3": neo}
    for i, c in enumerate(spider):
        sources.append((f"spider-{i}", "sqlite", f"OB_S{i}"))
        envs[f"OB_S{i}"] = str((prepared / "dbs" / f"{c}.sqlite").resolve())
    store = Store(work / mode, sources, envs)
    srv = store.serve(new)
    try:
        before = read_counters(boxes)
        for src in sources:
            try:
                srv.call(DISCOVER, {"source": src[0], "mode": mode})
            except urllib.error.HTTPError as e:
                body = e.read().decode(errors="replace")[:300]
                e.close()
                raise CheckError(f"{mode} discovery of {src[0]} answered HTTP {e.code}: {body}") from None
        after = read_counters(boxes)
        got = stored_containers(srv)
    finally:
        srv.stop()
    return got, {k: after[k] - before[k] for k in after}


def check_discovery_golden(new, golden, capture, work):
    golden = pathlib.Path(golden)
    out, reads = {}, {}
    for mode in ("schema", "sample"):
        got, reads[mode] = discoveries(new, work, mode)
        again, _ = discoveries(new, work / "again", mode)
        expect(not diff(got, again), f"{mode} discovery is not stable between two runs: {diff(got, again)[:5]}")
        out[mode] = got
    if capture:
        golden.mkdir(parents=True, exist_ok=False)
        for mode, got in out.items():
            (golden / f"{mode}.json").write_text(json.dumps(got, sort_keys=True, indent=1) + "\n", encoding="utf-8")
        return {"captured": {m: sorted(g) for m, g in out.items()}, "server_reads": reads}
    changed = {}
    for mode, got in out.items():
        want = json.loads((golden / f"{mode}.json").read_text(encoding="utf-8"))
        if diff(want, got):
            changed[mode] = diff(want, got)[:8]
    expect(not changed, f"discovery changed: {changed}")
    return {"modes": sorted(out), "unchanged": True, "server_reads": reads}


def check_volume(new, dataset, work):
    prepared, cases = prepared_cases(dataset)
    envs = {f"OB_{i}": str((prepared / "dbs" / f"{c}.sqlite").resolve()) for i, c in enumerate(cases)}
    store = Store(work, [(c, "sqlite", f"OB_{i}") for i, c in enumerate(cases)], envs)
    publishes, failed = [], []
    srv = store.serve(new)
    try:
        for c in cases:
            try:
                publish(srv, [c], publishes)
            except urllib.error.HTTPError as e:
                e.close()
                failed.append(e.code)
        expect(not failed, f"{len(failed)} of {len(cases)} publishes were refused: HTTP {sorted(set(failed))}")
        t = time.perf_counter()
        before = active(srv)
        get_s = time.perf_counter() - t
        t = time.perf_counter()
        save(srv, before["properties"], before["version"])
        save_s = time.perf_counter() - t
        after = active(srv)
        expect(not diff(before["properties"], after["properties"]), "the REST round trip changed the ontology")
    finally:
        srv.stop()
    t = time.perf_counter()
    srv = store.serve(new)
    try:
        restart_s = time.perf_counter() - t
        expect(not diff(after, active(srv)), "the restart changed the ontology")
    finally:
        srv.stop()
    p = after["properties"]
    ms = lambda s: round(s * 1000, 1)
    return {"databases": len(cases), "classes": len(p["classes"]), "relationships": len(p["relationships"]),
            "mappings": len(p["mappings"]), "bytes": len(json.dumps(p, sort_keys=True)),
            "publish_ms": {"first": ms(publishes[0]), "last": ms(publishes[-1]), "total": ms(sum(publishes)),
                           "max": ms(max(publishes))},
            "get_ms": ms(get_s), "rest_save_ms": ms(save_s), "restart_to_healthy_ms": ms(restart_s),
            "round_trip": "identical", "after_restart": "identical"}


RECORD, RECORD_TYPES = "/api/v1/sources/proposals", ("aikoql:proposal", "aikoql:evidence", "aikoql:discovery_run")
CLOCK = {"created_at", "observed_at"}  # when a record was written; everything else is content


def unclocked(v):
    if isinstance(v, dict):
        return {k: unclocked(x) for k, x in v.items() if k not in CLOCK}
    if isinstance(v, list):
        return [unclocked(x) for x in v]
    return v


def records(srv):
    """Every stored discovery record, by type and id: its state, content, relationships and extensions, without
    the clock. Not the version: the background embedder attaches a vector to a record as a new version, on its own
    time."""
    out = {}
    for ty in RECORD_TYPES:
        g = srv.get(f"{GRAPH}?type={urllib.parse.quote(ty)}&detail=1")["data"]
        out[ty] = {n["koid"]: (n["lifecycle"]["state"], unclocked(n["properties"]),
                               sorted((r["type"], r["target"], r["direction"]) for r in n["relationships"]),
                               unclocked(n["extensions"]))
                   for n in g["nodes"] if n["type_name"] == ty}
    return out


def counts(recs):
    return {ty: len(r) for ty, r in recs.items()}


def check_proposals(new, kills, work):
    work = pathlib.Path(work)
    store = device_store(work / "device")
    srv = store.serve(new)
    try:
        for n in DEVICE:
            srv.call(DISCOVER, {"source": n})
        first = srv.call(RECORD, {"sources": list(DEVICE)})
        expect(not first["already_recorded"] and first["written"] > 0, f"the first record wrote {first['written']}")
        again = srv.call(RECORD, {"sources": list(DEVICE)})
        expect((again["already_recorded"], again["written"], again["run"]) == (True, 0, first["run"]),
               f"the retry wrote {again['written']} (already_recorded {again['already_recorded']})")
        before = records(srv)
    finally:
        srv.stop()
    srv = store.serve(new)
    try:
        after = srv.call(RECORD, {"sources": list(DEVICE)})
        expect((after["already_recorded"], after["written"]) == (True, 0), "the retry after a restart wrote")
        expect(records(srv) == before, "the restart changed the records")
    finally:
        srv.stop()
    device = {"proposals": first["proposals"], "evidence": first["evidence"], "written": first["written"],
              "retry_written": 0, "retry_after_restart_written": 0}

    prepared, cases = prepared_cases("spider")
    envs = {f"OB_{i}": str((prepared / "dbs" / f"{c}.sqlite").resolve()) for i, c in enumerate(cases)}

    def spider_store(name):
        st = Store(work / name, [(c, "sqlite", f"OB_{i}") for i, c in enumerate(cases)], envs)
        s = st.serve(new)
        for c in cases:
            s.call(DISCOVER, {"source": c})
        return st, s

    store, srv = spider_store("clean")
    try:
        t = time.perf_counter()
        clean = srv.call(RECORD, {"sources": cases})
        record_s = time.perf_counter() - t
        want = records(srv)
    finally:
        srv.stop()
    expect(counts(want)["aikoql:proposal"] == clean["proposals"], f"stored {counts(want)} for {clean}")
    trials = []
    for i in range(kills):
        # most of a run is reading and planning; spread the kills over its second half and past the reply
        delay = record_s * (0.5 + 0.7 * i / max(kills - 1, 1))
        store, srv = spider_store(f"kill{i}")
        died = threading.Event()

        def record():
            try:
                srv.call(RECORD, {"sources": cases})
            except (OSError, urllib.error.URLError):
                died.set()

        th = threading.Thread(target=record)
        th.start()
        time.sleep(delay)
        srv.proc.kill()
        srv.proc.wait()
        srv.log.close()
        th.join()
        srv = store.serve(new)
        try:
            seen = records(srv)
            whole = seen == want
            expect(whole or not any(counts(seen).values()), f"kill {i}: a partial run survived: {counts(seen)}")
            redo = srv.call(RECORD, {"sources": cases})
            expect(redo["already_recorded"] == whole, f"kill {i}: already_recorded {redo['already_recorded']}")
            expect(records(srv) == want, f"kill {i}: the rerun stored other records than the clean run")
        finally:
            srv.stop()
        trials.append({"kill_after_ms": round(delay * 1000, 1), "request_died": died.is_set(),
                       "after_restart": "whole run" if whole else "nothing", "rerun": "identical"})
    outcomes = {t["after_restart"] for t in trials}
    expect(kills < 2 or outcomes == {"whole run", "nothing"}, f"every kill left {outcomes}: move the kill points")
    links = sum(1 for _, _, rels, _ in want["aikoql:proposal"].values() for r in rels if r[0] == "EVIDENCES")
    expect(links >= counts(want)["aikoql:proposal"], f"{links} evidence links for {counts(want)}")
    return {"device_intel": device,
            "spider": {"databases": len(cases), "records": counts(want), "evidence_links": links,
                       "record_ms": round(record_s * 1000, 1), "kills": trials}}


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    for name in ("publish-restart", "downgrade", "newer-schema", "volume", "preview-golden", "proposals",
                 "discovery-golden"):
        s = sub.add_parser(name)
        s.add_argument("--bin", required=True)
        s.add_argument("--out", required=not name.endswith("-golden"))
        if name.endswith("-golden"):
            s.add_argument("--golden", required=True)
            s.add_argument("--capture", action="store_true")
        if name in ("downgrade", "newer-schema"):
            s.add_argument("--old-bin", required=True)
        if name == "proposals":
            s.add_argument("--kills", type=int, default=8)
        if name == "volume":
            s.add_argument("--dataset", choices=sorted(F.DATASETS), required=True)
    a = ap.parse_args(argv)
    pin = lambda b: str(pathlib.Path(b).resolve())
    work = F.cache_dir() / "runs" / f"compat-{a.cmd}-{time.strftime('%Y%m%dT%H%M%S')}-{time.time_ns() % 10**6}"
    try:
        if a.cmd == "publish-restart":
            result = check_publish_restart(pin(a.bin), work)
        elif a.cmd == "downgrade":
            result = check_downgrade(pin(a.bin), pin(a.old_bin), work)
        elif a.cmd == "newer-schema":
            result = check_newer_schema(pin(a.bin), pin(a.old_bin), work)
        elif a.cmd == "volume":
            result = check_volume(pin(a.bin), a.dataset, work)
        elif a.cmd == "proposals":
            result = check_proposals(pin(a.bin), a.kills, work)
        else:
            if not (a.capture or a.out):
                raise CheckError("give --capture or --out")
            check = check_preview_golden if a.cmd == "preview-golden" else check_discovery_golden
            result = check(pin(a.bin), a.golden, a.capture, work)
    except CheckError as e:
        print(f"{a.cmd}: {e} (work folder {work})", file=sys.stderr)
        return 1
    summary = {"check": a.cmd, "binary": _version(pin(a.bin)), "commit": _commit(), "platform": platform.platform(),
               "result": result}
    if a.cmd in ("downgrade", "newer-schema"):
        # both builds may print the same version: the checkout the older one was built in names it
        built = subprocess.run(["git", "rev-parse", "HEAD"], cwd=pathlib.Path(pin(a.old_bin)).parent,
                               capture_output=True, text=True).stdout.strip()
        summary["older_binary"] = {"version": _version(pin(a.old_bin)), "commit": built or None}
    if a.cmd == "volume":
        summary["dataset"] = a.dataset
    if a.out:
        pathlib.Path(a.out).write_text(json.dumps(summary, sort_keys=True, indent=1) + "\n", encoding="utf-8")
    print(json.dumps(summary, sort_keys=True, indent=1))
    return 0


if __name__ == "__main__":
    sys.exit(main())
