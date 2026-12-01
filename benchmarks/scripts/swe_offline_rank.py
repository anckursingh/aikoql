#!/usr/bin/env python3
"""Offline localization eval: where do the gold file and function rank in a compile_context answer?

The agent A/B (swe_localization.py) costs money and takes an hour. This asks the same server the same kind of
question without an agent: for each SWE-bench task it sends the issue in a few forms and records the rank of the
gold file and the gold function among the answer's bullets. It is the inner loop for tuning retrieval; confirm a
change with the agent A/B only at the end.

  swe_offline_rank.py --tasks tasks.json --binary AIKOQL --index REPO=INDEX_DIR:KOID ... [--forms issue,title,idents]
                      [--budget 2000] [--out rank.json]

Forms: issue (first 700 chars of the issue text), title (its first line), idents (backticked spans, dotted and
CamelCase names and file paths found in it, joined). Ranks are 1-based bullet positions; None = not in the answer.
"""
import argparse, json, os, re, statistics as st, subprocess, sys, time
from pathlib import Path


class Server:
    def __init__(self, binary, index, model_dir):
        self.p = subprocess.Popen([binary, "serve", index, "--tool-profile", "code", "--model-dir", model_dir,
                                   "--memory-dir", "/tmp/swe-offline-mem"], stdin=subprocess.PIPE,
                                  stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, bufsize=1)
        self.n = 0
        self.call("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}})

    def call(self, method, params):
        self.n += 1
        self.p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": self.n, "method": method, "params": params}) + "\n")
        self.p.stdin.flush()
        while True:
            r = json.loads(self.p.stdout.readline())
            if r.get("id") == self.n:
                return r

    def ask(self, koid, task, budget):
        t0 = time.time()
        r = self.call("tools/call", {"name": "compile_context", "arguments": {
            "koid": koid, "task": task, "token_budget": budget, "include_package": False}})
        d = json.loads(r["result"]["content"][0]["text"])
        d = d.get("data", d)
        return d.get("context_markdown", ""), time.time() - t0

    def close(self):
        self.p.kill()


def forms(issue):
    title = next((l.strip() for l in issue.splitlines() if l.strip()), "")
    ids = re.findall(r"`([^`\n]{2,60})`", issue)
    ids += re.findall(r"\b[A-Z][a-z0-9]+(?:[A-Z][a-z0-9]+)+\b", issue)          # CamelCase
    ids += re.findall(r"\b[a-z_][a-z0-9_]*\.[a-z_][a-z0-9_.]*\b", issue)          # dotted
    ids += re.findall(r"[\w/]+\.py", issue)
    seen, out = set(), []
    for x in ids:
        if x not in seen:
            seen.add(x)
            out.append(x)
    return {"issue": issue[:700], "title": title[:300], "idents": " ".join(out[:25]) or title[:300]}


def ranks(md, task):
    bullets = [l for l in md.splitlines() if l.startswith("- **")]
    gold_files = task["gold_files"]
    gold_fns = {g.split("::", 1)[1].replace(".", "::") for g in task["gold_functions"]}
    file_rank = next((i + 1 for i, l in enumerate(bullets) if any(f in l for f in gold_files)), None)
    fn_rank = None
    for i, l in enumerate(bullets):
        m = re.match(r"- \*\*(.+?)\*\*", l)
        if not m:
            continue
        name = m.group(1)
        # the gold function: same method name, listed under the gold file (a same-named method elsewhere is not it)
        if any(f in l for f in gold_files) and any(name.split("::")[-1] == g.split("::")[-1] for g in gold_fns):
            fn_rank = i + 1
            break
    return file_rank, fn_rank, len(bullets)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--tasks", required=True)
    ap.add_argument("--binary", required=True)
    ap.add_argument("--index", action="append", required=True)
    ap.add_argument("--forms", default="issue,title,idents")
    ap.add_argument("--budget", type=int, default=2000)
    ap.add_argument("--model-dir", default=os.path.expanduser("~/.aikoql/models"))
    ap.add_argument("--out", default="swe_offline_rank.json")
    a = ap.parse_args()
    tasks = json.loads(Path(a.tasks).read_text())
    idx = {}
    for spec in a.index:
        repo, rest = spec.split("=", 1)
        d, koid = rest.rsplit(":", 1)
        idx[repo] = (d, koid)
    servers = {r: Server(a.binary, d, a.model_dir) for r, (d, _k) in idx.items()}
    rows = []
    for t in tasks:
        srv, koid = servers[t["repo"]], idx[t["repo"]][1]
        for form, q in forms(t["issue"]).items():
            if form not in a.forms.split(","):
                continue
            md, dt = srv.ask(koid, q, a.budget)
            fr, fn, nb = ranks(md, t)
            rows.append({"instance_id": t["instance_id"], "repo": t["repo"], "form": form, "file_rank": fr,
                         "fn_rank": fn, "bullets": nb, "ms": round(dt * 1000)})
    for s in servers.values():
        s.close()
    Path(a.out).write_text(json.dumps(rows, indent=1))
    print(f"{'form':8} {'repo':26} n   file@any file@5 file@10  fn@any fn@5   MRR(file) MRR(fn)  median ms")
    for form in a.forms.split(","):
        for repo in sorted({r["repo"] for r in rows}) + ["ALL"]:
            rs = [r for r in rows if r["form"] == form and (repo == "ALL" or r["repo"] == repo)]
            if not rs:
                continue
            n = len(rs)
            f = lambda k, c: sum(1 for r in rs if r[k] and r[k] <= c)
            mrr = lambda k: sum(1 / r[k] for r in rs if r[k]) / n
            print(f"{form:8} {repo:26} {n:2d}  {sum(1 for r in rs if r['file_rank']):3d}/{n:<3d} {f('file_rank', 5):3d}  {f('file_rank', 10):3d}"
                  f"      {sum(1 for r in rs if r['fn_rank']):3d}/{n:<3d} {f('fn_rank', 5):3d}   {mrr('file_rank'):.2f}      {mrr('fn_rank'):.2f}    {int(st.median(r['ms'] for r in rs))}")


if __name__ == "__main__":
    sys.exit(main())
