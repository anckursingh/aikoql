#!/usr/bin/env python3
"""SWE-bench Verified localization A/B: does an agent find where a fix belongs faster with AIKOQL?

SWE-bench Verified (princeton-nlp/SWE-bench_Verified) gives real GitHub issues with the gold patch that fixed
each. Localization, naming the file and function the fix touches, is the standard sub-task; the gold patch
defines the answer, so no test environment is needed.

Every instance of a repository version shares SWE-bench's `environment_setup_commit`. Both arms search one
checkout of that commit, and AIKOQL indexes it once. An instance is kept only if its gold files and gold
functions also exist in that snapshot (the report says how many were dropped).

  swe_localization.py prep --data verified.json --repos DIR --out tasks.json [--per-repo 10]
  swe_localization.py run  --tasks tasks.json --binary AIKOQL --index NAME=DIR:KOID ... [--arms A,B] [--model sonnet]

`prep` needs git clones at the environment commits (partial clones are fine). `run` needs an AIKOQL index per
repository (ingest-dir, with the embedding model) and the headless `claude` CLI. One run per instance per arm.
"""
import argparse, ast, json, os, re, statistics as st, subprocess, sys, tempfile, time
from collections import Counter
from pathlib import Path

GROUPS = {  # repo -> (version, checkout dir name)
    "django/django": ("3.2", "django"),
    "sympy/sympy": ("1.1", "sympy"),
    "scikit-learn/scikit-learn": ("0.22", "sklearn"),
}


def git(repo_dir, *args):
    return subprocess.run(["git", "-C", str(repo_dir), *args], capture_output=True, text=True)


def patch_files(patch):
    return [m.group(1) for m in re.finditer(r"^\+\+\+ b/(\S+)", patch, re.M) if m.group(1) != "/dev/null"]


def changed_old_lines(patch, path):
    """Old-side line numbers a patch touches in `path`: removed lines, and the insertion point of added ones."""
    out, lines = [], patch.split("\n")
    i = 0
    while i < len(lines):
        if lines[i].startswith("+++ b/") and lines[i][6:] == path:
            i += 1
            while i < len(lines) and not lines[i].startswith("diff --git"):
                m = re.match(r"@@ -(\d+)(?:,\d+)? \+\d+(?:,\d+)? @@", lines[i])
                if m:
                    old = int(m.group(1))
                    i += 1
                    while i < len(lines) and not lines[i].startswith(("@@", "diff --git")):
                        t = lines[i][:1]
                        if t == "-":
                            out.append(old); old += 1
                        elif t == "+":
                            out.append(max(old - 1, 1))
                        elif t == " ":
                            old += 1
                        i += 1
                else:
                    i += 1
            break
        i += 1
    return out


def defs(source):
    """(qualified name, first line, last line) for every function and method in a Python source."""
    try:
        tree = ast.parse(source)
    except SyntaxError:
        return []
    found = []

    def walk(node, prefix):
        for ch in ast.iter_child_nodes(node):
            if isinstance(ch, (ast.FunctionDef, ast.AsyncFunctionDef)):
                q = prefix + ch.name
                found.append((q, ch.lineno, ch.end_lineno or ch.lineno))
                walk(ch, q + ".")
            elif isinstance(ch, ast.ClassDef):
                walk(ch, prefix + ch.name + ".")
            else:
                walk(ch, prefix)
    walk(tree, "")
    return found


def gold_functions(source, lines):
    d = defs(source)
    got = set()
    for ln in lines:
        inside = [x for x in d if x[1] <= ln <= x[2]]
        if inside:
            got.add(min(inside, key=lambda x: x[2] - x[1])[0])
    return got


def prep(a):
    rows = json.loads(Path(a.data).read_text())
    tasks, dropped = [], Counter()
    for repo, (ver, d) in GROUPS.items():
        snap = Path(a.repos) / d
        cands = sorted((r for r in rows if r["repo"] == repo and r["version"] == ver), key=lambda r: r["instance_id"])
        step = max(1, len(cands) // (a.per_repo * 2))
        kept = 0
        for r in cands[::step] + [c for c in cands if c not in cands[::step]]:
            if kept >= a.per_repo:
                break
            files = [f for f in patch_files(r["patch"]) if f.endswith(".py")]
            if not files:
                dropped[repo + ": no python file"] += 1
                continue
            gold_fn, ok = set(), True
            for f in files:
                base = git(snap, "show", f"{r['base_commit']}:{f}")
                now = snap / f
                if base.returncode != 0 or not now.exists():
                    ok = False
                    dropped[repo + ": gold file missing at base or in the snapshot"] += 1
                    break
                fns = gold_functions(base.stdout, changed_old_lines(r["patch"], f))
                snapnames = {q for q, _, _ in defs(now.read_text(errors="ignore"))}
                if any(x not in snapnames for x in fns):
                    ok = False
                    dropped[repo + ": a gold function is not in the snapshot"] += 1
                    break
                gold_fn |= {f"{f}::{x}" for x in fns}
            if not ok:
                continue
            if not gold_fn:
                dropped[repo + ": the patch changes no function body"] += 1
                continue
            tasks.append({"instance_id": r["instance_id"], "repo": repo, "snapshot": d, "gold_files": files,
                          "gold_functions": sorted(gold_fn), "difficulty": r.get("difficulty"),
                          "issue": r["problem_statement"][: a.issue_chars]})
            kept += 1
    Path(a.out).write_text(json.dumps(tasks, indent=1))
    print(f"{len(tasks)} instances kept; dropped: {dict(dropped)}")
    print(Counter(t["repo"] for t in tasks))


PROMPT = """Here is a GitHub issue for the repository in the current directory. Do NOT modify any file and do not try to
fix it: only find where the fix belongs. Do not answer from memory of this project or of this issue: confirm every
file and function you name by reading the code in this checkout.

<issue>
%s
</issue>

Reply in exactly this format and nothing else:
FILES: <path>[, <path>...]
FUNCTIONS: <Class.method or function>[, ...]
Use paths relative to the repository root. Name the function or method that would have to change, with its class if it
is a method."""
RULES = """You are localizing a bug in a large Python codebase. Prefer the AIKOQL knowledge base to searching the files:
call the MCP tool compile_context first with {"koid": "%(koid)s", "task": "<the problem in the words the code uses>",
"token_budget": %(budget)d, "include_package": false}. It returns a ranked map of function names and files. Then open only
what it names. If the place you expect is not in the answer, ask again with different words or fall back to Grep."""
PLAIN = "You are localizing a bug in a large Python codebase using the file tools."
NEUTRAL = "You are localizing a bug in a large Python codebase."  # arm N: nothing about which tools to use


def fingerprint(a, indexes):
    """What makes two runs comparable: model, budget, prompts, indexes. Rows carry it; a resume must match."""
    import hashlib
    blob = json.dumps({"model": a.model, "budget": a.budget, "prompt": PROMPT, "rules": RULES, "plain": PLAIN, "neutral": NEUTRAL, "lookup_budget": a.lookup_budget,
                       "index": {r: k for r, (_d, k) in sorted(indexes.items())}}, sort_keys=True)
    return hashlib.sha256(blob.encode()).hexdigest()[:12]


def score(text, t):
    files = set(re.findall(r"[\w./-]+\.py", (re.search(r"FILES:(.*)", text) or [None, ""])[1]))
    fns_line = (re.search(r"FUNCTIONS:(.*)", text) or [None, ""])[1]
    gold_files = set(t["gold_files"])
    gold_names = {g.split("::")[1] for g in t["gold_functions"]}
    gold_last = {n.split(".")[-1] for n in gold_names}
    said = {x.strip().strip("`") for x in fns_line.split(",") if x.strip()}
    said_last = {x.split(".")[-1].split("(")[0] for x in said}
    return {"file_hit": bool(files & gold_files), "all_files": gold_files <= files,
            "function_hit": bool(said_last & gold_last)}


def run_one(arm, t, a, cfgs, indexes):
    koid = indexes[t["repo"]][1]
    cwd = Path(a.repos) / t["snapshot"]
    cmd = ["claude", "-p", PROMPT % t["issue"], "--output-format", "stream-json", "--verbose", "--model", a.model, "--no-session-persistence",
           "--max-budget-usd", str(a.budget), "--permission-mode", "bypassPermissions", "--tools", "Read,Grep,Glob",
           "--strict-mcp-config"]
    if arm == "A":
        cmd += ["--mcp-config", str(cfgs["empty"]), "--append-system-prompt", PLAIN]
    elif arm == "N":
        # how a user would deploy it: the tool is connected, nothing tells the agent to use it first
        cmd += ["--mcp-config", str(cfgs[t["repo"]]), "--append-system-prompt", NEUTRAL, "--allowedTools", "mcp__aikoql"]
    else:
        cmd += ["--mcp-config", str(cfgs[t["repo"]]), "--append-system-prompt", RULES % {"koid": koid, "budget": a.lookup_budget},
                "--allowedTools", "mcp__aikoql"]
    t0 = time.time()
    try:
        p = subprocess.run(cmd, capture_output=True, text=True, cwd=cwd, timeout=a.timeout)
        events = [json.loads(l) for l in p.stdout.splitlines() if l.startswith("{")]
        j = next(e for e in reversed(events) if e.get("type") == "result")
    except Exception as e:
        return {"instance_id": t["instance_id"], "arm": arm, "error": str(e)[:200], "wall_s": round(time.time() - t0, 1)}
    u = j.get("usage", {})
    toks = sum(u.get(k, 0) for k in ("input_tokens", "output_tokens", "cache_creation_input_tokens", "cache_read_input_tokens"))
    text = (j.get("result") or "").strip()
    if j.get("is_error") or toks == 0 or "session limit" in text.lower() or "usage limit" in text.lower():
        # not an answer: an account limit or a failed call must never be scored as a miss
        return {"instance_id": t["instance_id"], "arm": arm, "error": "no answer: " + text[:160],
                "wall_s": round(time.time() - t0, 1)}
    # the agent's own lookups: what it asked AIKOQL, and where the gold file and function ranked in the reply
    calls, lookups = {}, []
    for e in events:
        for c in (e.get("message") or {}).get("content") or []:
            if not isinstance(c, dict):
                continue
            if c.get("type") == "tool_use" and str(c.get("name", "")).endswith("compile_context"):
                calls[c["id"]] = (c.get("input") or {}).get("task", "")
            elif c.get("type") == "tool_result" and c.get("tool_use_id") in calls:
                body = c.get("content")
                body = " ".join(x.get("text", "") for x in body) if isinstance(body, list) else str(body)
                try:
                    md = json.loads(body).get("context_markdown", "")
                except Exception:
                    md = body
                bullets = [l for l in md.splitlines() if l.startswith("- **")]
                gold_fn = {g.split("::", 1)[1].split(".")[-1].split("::")[-1] for g in t["gold_functions"]}
                fr = next((i + 1 for i, l in enumerate(bullets) if any(f in l for f in t["gold_files"])), None)
                fn = next((i + 1 for i, l in enumerate(bullets) if any(f in l for f in t["gold_files"])
                           and re.match(r"- \*\*(.+?)\*\*", l) and re.match(r"- \*\*(.+?)\*\*", l).group(1).split("::")[-1] in gold_fn), None)
                lookups.append({"task": calls[c["tool_use_id"]][:200], "file_rank": fr, "fn_rank": fn, "bullets": len(bullets),
                                "top": [re.sub(r"\s+", " ", l)[:90] for l in bullets[:3]]})
    return {"instance_id": t["instance_id"], "arm": arm, "answer": text[:300], **score(text, t), "lookups": lookups, "tokens": toks,
            "cost_usd": j.get("total_cost_usd"), "turns": j.get("num_turns"), "wall_s": round(time.time() - t0, 1)}


def run(a):
    tasks = json.loads(Path(a.tasks).read_text())
    indexes = {}
    for spec in a.index:  # repo=DIR:KOID
        repo, rest = spec.split("=", 1)
        d, koid = rest.rsplit(":", 1)
        indexes[repo] = (d, koid)
    tmp = Path(tempfile.mkdtemp(prefix="swe-loc-"))
    cfgs = {"empty": tmp / "empty.json"}
    cfgs["empty"].write_text(json.dumps({"mcpServers": {}}))
    for repo, (d, _koid) in indexes.items():
        mem = tmp / ("mem-" + repo.replace("/", "_"))
        mem.mkdir()
        f = tmp / (repo.replace("/", "_") + ".json")
        f.write_text(json.dumps({"mcpServers": {"aikoql": {"command": a.binary, "args": [
            "serve", d, "--tool-profile", "code", "--model-dir", a.model_dir, "--memory-dir", str(mem)]}}}))
        cfgs[repo] = f
    rows = []
    if a.redo_from:  # keep the valid rows of an earlier run and run only what is missing
        prior = json.loads(Path(a.redo_from).read_text())
        rows = [r for r in prior if "error" not in r and r.get("tokens", 0) > 0
                and "session limit" not in r.get("answer", "").lower()
                and "usage limit" not in r.get("answer", "").lower()]
    fp = fingerprint(a, indexes)
    stale = [r for r in rows if r.get("fp", fp if a.accept_unfingerprinted else None) != fp]
    if stale:
        sys.exit(f"{len(stale)} rows in {a.redo_from} come from a different setup (model, budget, prompt or index) or "
                 "carry no fingerprint: refusing to mix them (--accept-unfingerprinted if you know they match)")
    done = {(r["instance_id"], r["arm"]) for r in rows}
    for i, t in enumerate(tasks):
        for arm in a.arms.split(","):
            if (t["instance_id"], arm) in done:
                continue
            r = run_one(arm, t, a, cfgs, indexes)
            r["fp"] = fp
            if "session limit" in r.get("error", "").lower() or "usage limit" in r.get("error", "").lower():
                print("stopped: the account limit was reached; rerun later with --redo-from", flush=True)
                Path(a.out).write_text(json.dumps(rows, indent=1))
                return
            rows.append(r)
            print(f"[{i + 1}/{len(tasks)}] {arm} {t['instance_id']:36} "
                  f"file {'Y' if r.get('file_hit') else 'n'} fn {'Y' if r.get('function_hit') else 'n'} "
                  f"turns {r.get('turns')} tok {r.get('tokens')} ${r.get('cost_usd') or 0:.3f} {r.get('wall_s')}s"
                  f"{'  ERR ' + r['error'] if 'error' in r else ''}", flush=True)
            Path(a.out).write_text(json.dumps(rows, indent=1))
    print("\narm    n  file-hit  fn-hit  all-files  med tokens  med turns  med s  mean $")
    for arm in a.arms.split(","):
        rs = [r for r in rows if r["arm"] == arm and "error" not in r]
        if not rs:
            continue
        n = len(rs)
        print(f"{arm:4} {n:3d}  {sum(r['file_hit'] for r in rs):3d} ({100 * sum(r['file_hit'] for r in rs) // n}%)  "
              f"{sum(r['function_hit'] for r in rs):3d} ({100 * sum(r['function_hit'] for r in rs) // n}%)  "
              f"{sum(r['all_files'] for r in rs):3d}  {int(st.median(r['tokens'] for r in rs)):9,d}  "
              f"{st.median(r['turns'] for r in rs):8.1f}  {st.median(r['wall_s'] for r in rs):5.1f}  "
              f"{sum(r['cost_usd'] or 0 for r in rs) / n:.3f}")


def main():
    ap = argparse.ArgumentParser()
    sub = ap.add_subparsers(dest="cmd", required=True)
    p = sub.add_parser("prep")
    p.add_argument("--data", required=True); p.add_argument("--repos", required=True); p.add_argument("--out", required=True)
    p.add_argument("--per-repo", type=int, default=10); p.add_argument("--issue-chars", type=int, default=6000)
    r = sub.add_parser("run")
    r.add_argument("--tasks", required=True); r.add_argument("--binary", required=True); r.add_argument("--repos", required=True)
    r.add_argument("--index", action="append", required=True, help="REPO=INDEX_DIR:KOID, once per repository")
    r.add_argument("--lookup-budget", type=int, default=2000, help="token_budget the agent is told to pass to compile_context")
    r.add_argument("--arms", default="A,B"); r.add_argument("--model", default="sonnet"); r.add_argument("--budget", type=float, default=1.0)
    r.add_argument("--timeout", type=int, default=900); r.add_argument("--model-dir", default=os.path.expanduser("~/.aikoql/models"))
    r.add_argument("--out", default="swe_localization.json")
    r.add_argument("--redo-from", help="a previous result file: keep its valid rows, run only the missing ones")
    r.add_argument("--accept-unfingerprinted", action="store_true", help="resume from rows written before fingerprints existed")
    a = ap.parse_args()
    {"prep": prep, "run": run}[a.cmd](a)


if __name__ == "__main__":
    sys.exit(main())
