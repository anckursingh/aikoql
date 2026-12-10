#!/usr/bin/env python3
"""Drive the real aikoql binary over a benchmark's databases and write predictions for ontology_score.py.

    python3 benchmarks/scripts/ontology_harness.py --bin target/release/aikoql --dbs DIR --truth T.json --out P.json

One server, every database a SQLite source of its own, discovered and previewed one at a time through the same
REST routes Studio uses, so a link can never cross two unrelated databases. Each link suggestion becomes a predicted
edge scored at its confidence. A database that still declares a foreign key is refused: run on stripped copies.
The server is always stopped; its log stays in the work folder.
"""
import argparse, collections, json, os, pathlib, platform, re, secrets, shutil, socket, sqlite3, subprocess, sys, time, urllib.error, urllib.request

PLAIN = re.compile(r"^[A-Za-z0-9_.-]{1,64}$")
SCRUB = ("AIKOQL_LICENSE", "AIKOQL_LICENSE_PUBLIC_KEY", "AIKOQL_OIDC_MOCK", "AIKOQL_OIDC_ISSUER", "AIKOQL_ADMIN_PASSWORD")


class HarnessError(Exception):
    pass


def to_edge(link, source, containers, qualified):
    """{"from": "src.container.column", "to": ...} -> an edge. Containers are matched whole, longest first, so a
    dotted table name or a nested Mongo field is never split in the wrong place. In qualified mode the containers
    are "src.container" names and the output keeps them; otherwise both ends must be in `source`."""
    names = sorted(containers if qualified else {f"{source}.{c}" for c in containers}, key=len, reverse=True)

    def side(ref):
        for c in names:
            if ref.startswith(c + ".") and len(ref) > len(c) + 1:
                return (c if qualified else c[len(source) + 1:]), ref[len(c) + 1:]
        raise HarnessError(f"link end {ref!r} names no known container of {source}")
    join = link.get("join") or {}
    froms, tos = join.get("from") or [link["from"]], join.get("to") or [link["to"]]
    if len(froms) != len(tos):
        raise HarnessError("a join must name as many columns on each side")
    fs, ts = [side(r) for r in froms], [side(r) for r in tos]
    if len({c for c, _ in fs}) != 1 or len({c for c, _ in ts}) != 1:
        raise HarnessError("a join's columns must each stay in one container")
    edge = {"child": fs[0][0], "child_cols": [c for _, c in fs], "parent": ts[0][0], "parent_cols": [c for _, c in ts],
            "score": round(link["confidence"], 6)}  # the engine's f32: 0.7 arrives as 0.699999988
    if join.get("cardinality"):
        edge["cardinality"] = join["cardinality"]
    return edge


def to_container(ref, source, containers):
    for c in containers:
        if ref == f"{source}.{c}":
            return c
    raise HarnessError(f"junction {ref!r} names no known container of {source}")


def config_toml(sources):
    """sources: (name, kind, url_env[, database[, tenant[, import_max_rows]]]); None skips a field. The URL never
    enters the file."""
    out = []
    for name, kind, env, *rest in sources:
        db, tenant, rows = (list(rest) + [None, None, None])[:3]
        if not all(PLAIN.match(x) for x in (name, kind, env, *(v for v in (db, tenant) if v is not None))):
            raise HarnessError(f"source name {name!r} is not plain")
        if rows is not None and (type(rows) is not int or rows < 1):
            raise HarnessError(f"import_max_rows for {name} must be a positive integer")
        out.append(f'[[sources]]\nname = "{name}"\nkind = "{kind}"\nurl_env = "{env}"\n'
                   + (f'database = "{db}"\n' if db else "") + (f'tenant = "{tenant}"\n' if tenant else "")
                   + (f"import_max_rows = {rows}\n" if rows else ""))
    # the benchmark is the server's only client; the default REST limit throttled a real Spider run
    out.append("[rate_limit]\nmax_calls_per_minute = 1000000\n")
    return "\n".join(out)


def to_merges(suggestions, containers):
    """The preview's merge suggestions as [[container, container]]; a name outside the run is a harness error."""
    out = []
    for m in suggestions:
        pair = [m["a"], m["b"]]
        unknown = [c for c in pair if c not in containers]
        if unknown:
            raise HarnessError(f"merge suggestion names unknown container {unknown[0]!r}")
        out.append(pair)
    return out


def to_keys(identities, source, containers):
    """The preview's guessed identities as {table: [cols]}; a table with no guess is left out (no key)."""
    out = {}
    for i in identities:
        table = i["container"].removeprefix(f"{source}.")
        if table == i["container"] or table not in containers:
            raise HarnessError(f"identity for unknown container {i['container']!r}")
        if i.get("declared"):
            raise HarnessError(f"{i['container']} declares a key: run on a key-stripped copy")
        if i.get("columns"):
            out[table] = list(i["columns"])
    return out


MODES = {"schema": "name rule (suggest_links)", "profile": "suggest_links/2 + verify_links/1 (profile mode)"}


def policy_label(mode):
    if mode not in MODES:
        raise HarnessError(f"mode must be one of {', '.join(MODES)}")
    return MODES[mode]


def predict_case(srv, case, containers, keys=False, mode="schema"):
    """Discover then preview one source. Throttling stops the run (it is the harness's fault, not a miss); any other
    HTTP error is that case's failure, kept in the predictions and flagged by the scorer."""
    try:
        # schema mode sends the request the baseline sent, so its predictions stay comparable
        found = srv.call("/api/v1/sources/discover", {"source": case} if mode == "schema" else {"source": case, "mode": mode})
        if found.get("references"):
            raise HarnessError(f"{case} declares {found['references']} foreign keys: run on a stripped copy")
        if found.get("truncated"):
            raise HarnessError(f"{case}: discovery was truncated (too many tables or fields): its misses would be the harness's")
        preview = srv.call("/api/v1/sources/ontology", {"sources": [case], "preview": True})
        if keys:
            return {"case": case, "keys": to_keys(preview.get("identities", []), case, containers)}
        # composite links are shown apart (they cannot be accepted as one column): still predictions
        links = preview.get("links", []) + preview.get("composite_links", [])
        out = {"case": case, "edges": [to_edge(l, case, containers, False) for l in links]}
        if mode != "schema":
            out["junctions"] = [to_container(j, case, containers) for j in preview.get("junctions", [])]
            # counts only: what the check did, and why links stayed unverified or were rejected
            reasons = collections.Counter(
                (l.get("verification") or {}).get("reason")
                for l in preview.get("links", []) + preview.get("composite_links", []) + preview.get("rejected_links", []))
            reasons.pop(None, None)
            out["link_check"] = {**(found.get("links") or {}), "reasons": dict(sorted(reasons.items()))}
        return out
    except urllib.error.HTTPError as e:
        e.close()  # an error response holds an open body
        if e.code == 429:
            raise HarnessError(f"the server rate-limited the run at {case}: raise [rate_limit]") from None
        empty = {"keys": {}} if keys else {"edges": []}
        return {"case": case, **empty, "error": f"HTTP {e.code}"}


class Server:
    def __init__(self, binary, config, envs, work, db=None, password=None):
        """db and password default to a fresh store under work; pass both to serve one store again."""
        self.work = pathlib.Path(work)
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            self.port = s.getsockname()[1]
        env = {k: v for k, v in os.environ.items() if k not in SCRUB}
        password = password or secrets.token_urlsafe(18)
        env.update(envs, AIKOQL_ADMIN_PASSWORD=password)
        (self.work / "cwd").mkdir(parents=True)
        self.log = open(self.work / "server.log", "wb")
        self.proc = subprocess.Popen(
            [binary, "serve", "--metrics-addr", f"127.0.0.1:{self.port}", "--config", str(config), str(db or self.work / "db")],
            cwd=self.work / "cwd", env=env, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=self.log)
        try:
            self._wait()
            self.token = self._request("POST", "/api/login", {"username": "admin", "password": password}, auth=False)["token"]
        except BaseException:
            self.stop()
            raise

    def _wait(self, deadline=60):
        end = time.time() + deadline
        while time.time() < end:
            if self.proc.poll() is not None:
                raise HarnessError(f"the server exited ({self.proc.returncode}); see {self.work / 'server.log'}")
            try:
                with urllib.request.urlopen(f"http://127.0.0.1:{self.port}/health", timeout=2) as r:
                    if r.status == 200:
                        return
            except OSError:
                pass
            time.sleep(0.2)
        raise HarnessError("the server never served /health")

    def _request(self, method, path, body, auth=True):
        headers = {"Content-Type": "application/json"}
        if auth:
            headers.update({"Authorization": f"Bearer {self.token}", "X-Aikoql-Csrf": "1"})
        req = urllib.request.Request(f"http://127.0.0.1:{self.port}{path}", method=method,
                                     data=json.dumps(body).encode(), headers=headers)
        with urllib.request.urlopen(req, timeout=300) as r:
            return json.load(r)

    def call(self, path, body):
        return self._request("POST", path, body).get("data", {})

    def get(self, path):
        req = urllib.request.Request(f"http://127.0.0.1:{self.port}{path}",
                                     headers={"Authorization": f"Bearer {self.token}"})
        with urllib.request.urlopen(req, timeout=300) as r:
            return json.load(r)

    def alive(self):
        try:
            with urllib.request.urlopen(f"http://127.0.0.1:{self.port}/health", timeout=5) as r:
                return self.proc.poll() is None and r.status == 200
        except OSError:
            return False

    def stop(self):
        if self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(10)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait()
        self.log.close()


def _version(binary):
    try:
        return subprocess.run([binary, "--version"], capture_output=True, text=True, timeout=30).stdout.strip()
    except OSError as e:
        raise HarnessError(f"cannot run {binary}: {e}") from None


def _commit():
    here = pathlib.Path(__file__).resolve().parent
    r = subprocess.run(["git", "rev-parse", "HEAD"], cwd=here, capture_output=True, text=True)
    return r.stdout.strip() or None


def run_sqlite(binary, db_dir, truth, work, keys=False, mode="schema"):
    db_dir, work = pathlib.Path(db_dir), pathlib.Path(work)
    # the server runs in its own folder, so a relative binary path must be pinned first
    binary = str(pathlib.Path(binary).resolve()) if os.sep in binary else (shutil.which(binary) or binary)
    work.mkdir(parents=True)
    cases = [c["case"] for c in truth["cases"]]
    containers, envs, sources = {}, {}, []
    for i, case in enumerate(cases):
        db = db_dir / f"{case}.sqlite"
        if not db.is_file():
            raise HarnessError(f"no database for case {case}")
        con = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
        containers[case] = {t for (t,) in con.execute("SELECT name FROM sqlite_master WHERE type IN ('table', 'view')")}
        con.close()
        envs[f"OB_{i}"] = str(db.resolve())
        sources.append((case, "sqlite", f"OB_{i}"))
    (work / "aikoql.toml").write_text(config_toml(sources))
    config = {"binary": _version(binary), "commit": _commit(), "platform": platform.platform(),
              "python": platform.python_version(), "policy": "name rule (suggest_identities)" if keys else policy_label(mode), "mode": mode,
              "routes": "REST /api/v1/sources"}
    out = []
    srv = Server(binary, work / "aikoql.toml", envs, work)
    try:
        out = [predict_case(srv, case, containers[case], keys, mode) for case in cases]
    finally:
        srv.stop()
    return {"dataset_sha256": truth["sha256"], "config": config, "cases": out}


def _refusal(call):
    """The (status, body) a call is refused with, or None if it succeeds."""
    try:
        call()
        return None
    except urllib.error.HTTPError as e:
        body = e.read()
        e.close()
        return e.code, body


def _prove_isolation(srv, sources, names):
    """Each other-tenant source must load for its own tenant (else isolation is unproved), and to this run must
    answer exactly like a source that does not exist, alone or named among this run's sources."""
    disc, onto = "/api/v1/sources/discover", "/api/v1/sources/ontology"
    missing = "zz_no_such_source"
    want = (_refusal(lambda: srv.call(disc, {"source": missing})),
            _refusal(lambda: srv.call(onto, {"sources": names + [missing], "preview": True})))
    if None in want:
        raise HarnessError("isolation unproved: the server accepted a source that does not exist")
    proof = {}
    for s in (s for s in sources if s.get("tenant")):
        try:
            seen = srv.call(disc, {"source": s["name"], "tenant": s["tenant"]}).get("containers", 0)
        except urllib.error.HTTPError as e:
            e.close()
            seen = 0
        if not seen:
            raise HarnessError(f"isolation unproved: {s['name']} did not load for its own tenant")
        got = (_refusal(lambda: srv.call(disc, {"source": s["name"]})),
               _refusal(lambda: srv.call(onto, {"sources": names + [s["name"]], "preview": True})))
        if got != want:
            raise HarnessError(f"isolation broken: {s['name']} answers this run unlike a missing source")
        proof[s["name"]] = {"tenant": s["tenant"], "its_own_tenant_sees": seen,
                            "this_run_sees": "the same as a missing source"}
    return proof


def run_sources(binary, sources, containers, truth, work, publish=False, then=None):
    """One case over several sources previewed together: edges keep "source.container" names. sources is a list of
    {"name", "kind", "url", "database"?, "tenant"?}; each URL reaches the server only through an environment
    variable. A source with a tenant is another tenant's, there to prove isolation: it must load for that tenant and look
    missing to this run (work/isolation.json), or the run stops.
    The raw preview is kept in the work folder for leak scans. With publish, the suggested links are published as
    relationships and the stored ontology is returned too. then(srv), if given, runs last while the server is up;
    its result is returned as well."""
    work = pathlib.Path(work)
    binary = str(pathlib.Path(binary).resolve()) if os.sep in binary else (shutil.which(binary) or binary)
    work.mkdir(parents=True)
    if len(truth["cases"]) != 1:
        raise HarnessError("a multi-source run scores exactly one case")
    case = truth["cases"][0]["case"]
    envs = {f"OB_{i}": s["url"] for i, s in enumerate(sources)}
    (work / "aikoql.toml").write_text(config_toml(
        [(s["name"], s["kind"], f"OB_{i}", s.get("database"), s.get("tenant"), s.get("import_max_rows"))
         for i, s in enumerate(sources)]))
    names = [s["name"] for s in sources if not s.get("tenant")]
    config = {"binary": _version(binary), "commit": _commit(), "platform": platform.platform(),
              "python": platform.python_version(), "policy": "name rule (suggest_links)", "routes": "REST /api/v1/sources",
              "sources": {s["name"]: s["kind"] for s in sources}}
    published = None
    srv = Server(binary, work / "aikoql.toml", envs, work)
    try:
        for n in names:
            try:
                found = srv.call("/api/v1/sources/discover", {"source": n})
            except OSError as e:  # an HTTP error or no answer at all
                if isinstance(e, urllib.error.HTTPError):
                    e.close()  # the body may quote the driver's error; only the status is kept
                what = f"failed with HTTP {e.code}" if isinstance(e, urllib.error.HTTPError) else "got no answer"
                state = "the server stayed up" if srv.alive() else "the server went down"
                raise HarnessError(f"discovering {n} {what}; {state}") from None
            if found.get("references"):
                raise HarnessError(f"{n} declares {found['references']} foreign keys: run on a stripped copy")
            if found.get("truncated"):
                raise HarnessError(f"{n}: discovery was truncated (too many tables or fields): its misses would be the harness's")
        preview = srv.call("/api/v1/sources/ontology", {"sources": names, "preview": True})
        (work / "preview.json").write_text(json.dumps({"listed": srv.get("/api/v1/sources"), "preview": preview},
                                                      sort_keys=True, indent=1), encoding="utf-8")
        if any(s.get("tenant") for s in sources):
            (work / "isolation.json").write_text(json.dumps(_prove_isolation(srv, sources, names), sort_keys=True,
                                                            indent=1), encoding="utf-8")
        links = preview.get("links", [])
        edges = [to_edge(l, case, containers, True) for l in links + preview.get("composite_links", [])]
        merges = to_merges(preview.get("suggestions", []), containers)
        if publish:
            rels = [{"name": l["name"], "from": l["from"], "to": l["to"]} for l in links]
            srv.call("/api/v1/sources/ontology", {"sources": names, "preview": False,
                                                  "fingerprints": preview.get("fingerprints"), "relationships": rels})
            published = srv.get("/api/v1/ontology").get("data", {}).get("properties")
        after = then(srv) if then else None
    except OSError as e:  # an HTTP error or no answer at all, after discovery
        if isinstance(e, urllib.error.HTTPError):
            e.close()
        what = f"HTTP {e.code}" if isinstance(e, urllib.error.HTTPError) else "no answer"
        state = "the server stayed up" if srv.alive() else "the server went down"
        raise HarnessError(f"{what} from the server; {state}; see {work / 'server.log'}") from None
    finally:
        srv.stop()
    preds = {"dataset_sha256": truth["sha256"], "config": config,
             "cases": [{"case": case, "edges": edges, "merges": merges}]}
    if then:
        return preds, published, after
    return (preds, published) if publish else preds


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--bin", required=True)
    ap.add_argument("--dbs", required=True)
    ap.add_argument("--truth", required=True)
    ap.add_argument("--work", required=True, help="a new folder for the server's data and log")
    ap.add_argument("--out", required=True)
    a = ap.parse_args(argv)
    truth = json.loads(pathlib.Path(a.truth).read_text(encoding="utf-8"))
    try:
        preds = run_sqlite(a.bin, a.dbs, truth, a.work)
    except HarnessError as e:
        print(f"error: {e}", file=sys.stderr)
        return 2
    pathlib.Path(a.out).write_text(json.dumps(preds, sort_keys=True, indent=1) + "\n", encoding="utf-8")
    return 0


if __name__ == "__main__":
    sys.exit(main())
