#!/usr/bin/env python3
"""Steady-state memory and lookup latency of one serving node, for a stated multi-tenant workload (AK-9 of docs/ASSESSMENT-CRM-AGENT-MEMORY.md).

  serving_node_profile.py BINARY DATA.json [--tenants 10] [--per-tenant 2000] [--searches 300] [--writer-rate 2] [--out FILE]

One server (`aikoql serve`, the models installed in AIKOQL_MODEL_DIR, device from AIKOQL_DEVICE; the rate limit is off), one token per tenant, MCP over HTTP.
Each tenant's memories are real conversation turns (the user turns of a LongMemEval file, a different slice per tenant). Reported:
  * the server process's resident memory (RSS, `ps`) right after start, after the load, and after it has settled (60 s idle), and the peak seen while loading;
  * the time the load took, and how long the embedder needed to catch up after the last store;
  * p50 / p95 / p99 of `memory_search` and `compile_context`, idle, and again while another tenant keeps writing at --writer-rate stores a second;
  * the share of searches whose semantic leg ran (a search that cannot get the embedder falls back to keywords, so this is part of the answer).
Only the standard library is used.
"""
import argparse, json, os, random, shutil, socket, statistics, subprocess, sys, tempfile, threading, time, urllib.request


def free_port():
    s = socket.socket(); s.bind(("127.0.0.1", 0)); p = s.getsockname()[1]; s.close(); return p


def rss_mib(pid):
    out = subprocess.run(["ps", "-o", "rss=", "-p", str(pid)], capture_output=True, text=True).stdout.strip()
    return int(out) / 1024 if out else 0.0


class Client:
    def __init__(self, port, token):
        self.port, self.token, self.n, self.sid = port, token, 0, None
        self.rpc("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "profile", "version": "0"}})

    def _post(self, body):
        h = {"Authorization": "Bearer " + self.token, "Content-Type": "application/json", "Accept": "application/json, text/event-stream"}
        if self.sid:
            h["Mcp-Session-Id"] = self.sid
        req = urllib.request.Request(f"http://127.0.0.1:{self.port}/mcp", json.dumps(body).encode(), h, method="POST")
        r = urllib.request.urlopen(req, timeout=300)
        self.sid = r.headers.get("Mcp-Session-Id") or self.sid
        return json.loads(r.read().decode() or "null")

    def rpc(self, method, params):
        self.n += 1
        return self._post({"jsonrpc": "2.0", "id": self.n, "method": method, "params": params})

    def tool(self, name, args):
        r = self.rpc("tools/call", {"name": name, "arguments": args})
        try:
            return json.loads(r["result"]["content"][0]["text"])
        except Exception:
            return {}


def pct(xs, p):
    xs = sorted(xs)
    return xs[min(len(xs) - 1, int(p / 100 * len(xs)))] if xs else 0.0


def summarize(label, ms, semantic=None):
    s = f"{label:46} n={len(ms):4d}  p50 {pct(ms, 50):7.0f} ms  p95 {pct(ms, 95):7.0f} ms  p99 {pct(ms, 99):7.0f} ms  max {max(ms) if ms else 0:7.0f} ms"
    if semantic is not None:
        s += f"  semantic leg ran on {semantic}/{len(ms)}"
    return s


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("binary"); ap.add_argument("data")
    ap.add_argument("--tenants", type=int, default=10); ap.add_argument("--per-tenant", type=int, default=2000)
    ap.add_argument("--searches", type=int, default=300); ap.add_argument("--writer-rate", type=float, default=2.0)
    ap.add_argument("--out")
    a = ap.parse_args()

    qs = json.load(open(a.data))
    turns = [t["content"].strip()[:1000] for q in qs for s in q["haystack_sessions"] for t in s if t["role"] == "user" and len(t["content"].strip()) >= 40]
    rng = random.Random(7); rng.shuffle(turns)
    need = a.tenants * a.per_tenant + 2000
    assert len(turns) >= need, f"{len(turns)} turns in the file, {need} needed"
    questions = [q["question"] for q in qs if not q["question_id"].endswith("_abs")]
    rng.shuffle(questions)

    work = tempfile.mkdtemp(prefix="aikoql-profile-"); port = free_port()
    cfg = os.path.join(work, "p.toml"); open(cfg, "w").write("[rate_limit]\nenabled = false\n")
    cmd = [a.binary, "serve", "--config", cfg, "--metrics-addr", f"127.0.0.1:{port}", "--memory-dir", os.path.join(work, "memory")]
    tokens = [f"tok-{i}:tenant-{i}:agent" for i in range(a.tenants)] + ["tok-writer:tenant-writer:agent"]
    for t in tokens:
        cmd += ["--tcp-token", t]
    proc = subprocess.Popen(cmd + [os.path.join(work, "db")], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True, cwd=work)
    ready = threading.Event()

    def drain():
        for line in proc.stderr:
            if "metrics HTTP server listening" in line:
                ready.set()
    threading.Thread(target=drain, daemon=True).start()
    report = {"workload": {"tenants": a.tenants, "memories_per_tenant": a.per_tenant, "searches": a.searches, "writer_rate_per_s": a.writer_rate}}
    lines = []
    try:
        assert ready.wait(120), "the server never reported listening"
        time.sleep(10)
        report["rss_mib_after_start"] = round(rss_mib(proc.pid), 1)
        clients = [Client(port, f"tok-{i}") for i in range(a.tenants)]
        peak = report["rss_mib_after_start"]
        t0 = time.time(); stored = 0
        for j in range(a.per_tenant):  # round robin, so every tenant grows together
            for i, c in enumerate(clients):
                text = turns[i * a.per_tenant + j]
                c.tool("memory_store", {"name": f"m-{j}", "description": text[:100], "content": text})
                stored += 1
            if j % 100 == 0:
                peak = max(peak, rss_mib(proc.pid))
                print(f"  stored {stored} memories, {time.time() - t0:.0f} s, rss {rss_mib(proc.pid):.0f} MiB", file=sys.stderr, flush=True)
        report["load_seconds"] = round(time.time() - t0, 1); report["memories_stored"] = stored
        # how long until the background embedder has caught up: poll until a search of the last tenant reports the semantic leg
        t1 = time.time(); caught = None
        while time.time() - t1 < 3600:
            r = clients[-1].tool("memory_search", {"query": "what did we decide", "max_results": 3})
            if r.get("semantic"):
                caught = time.time() - t1; break
            time.sleep(5)
        report["embedder_catch_up_seconds_after_last_store"] = None if caught is None else round(caught, 1)
        peak = max(peak, rss_mib(proc.pid)); report["rss_mib_peak_while_loading"] = round(peak, 1)
        report["rss_mib_after_load"] = round(rss_mib(proc.pid), 1)
        time.sleep(60)
        report["rss_mib_steady_60s_idle"] = round(rss_mib(proc.pid), 1)

        def run_searches(label, writer=False):
            stop = threading.Event()
            if writer:
                wc = Client(port, "tok-writer")

                def write():
                    k = 0
                    while not stop.is_set():
                        text = turns[a.tenants * a.per_tenant + (k % 2000)]
                        wc.tool("memory_store", {"name": f"w-{k}", "description": text[:100], "content": text}); k += 1
                        time.sleep(1.0 / a.writer_rate)
                th = threading.Thread(target=write, daemon=True); th.start()
            ms, sem, cms = [], 0, []
            for n in range(a.searches):
                c = clients[n % a.tenants]
                t = time.time(); r = c.tool("memory_search", {"query": questions[n % len(questions)], "max_results": 10}); ms.append((time.time() - t) * 1000)
                sem += bool(r.get("semantic"))
                if n % 3 == 0:
                    t = time.time(); c.tool("compile_context", {"task": questions[(n + 5) % len(questions)]}); cms.append((time.time() - t) * 1000)
            stop.set()
            lines.append(summarize(f"memory_search, {label}", ms, sem)); lines.append(summarize(f"compile_context, {label}", cms))
            report[f"memory_search_{label}"] = {"p50_ms": round(pct(ms, 50)), "p95_ms": round(pct(ms, 95)), "p99_ms": round(pct(ms, 99)), "semantic": sem, "n": len(ms)}
            report[f"compile_context_{label}"] = {"p50_ms": round(pct(cms, 50)), "p95_ms": round(pct(cms, 95)), "p99_ms": round(pct(cms, 99)), "n": len(cms)}
        run_searches("idle")
        run_searches("with a writer", writer=True)
        report["rss_mib_after_searches"] = round(rss_mib(proc.pid), 1)
    finally:
        proc.kill(); proc.wait(); shutil.rmtree(work, ignore_errors=True)
    print(json.dumps(report, indent=1))
    print("\n".join(lines))
    if a.out:
        json.dump({**report, "lines": lines, "machine": os.uname().machine, "cpu_count": os.cpu_count()}, open(a.out, "w"), indent=1)


if __name__ == "__main__":
    main()
