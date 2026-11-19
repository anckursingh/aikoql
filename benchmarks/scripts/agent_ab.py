#!/usr/bin/env python3
"""Task-level A/B: does an agent find code better and cheaper with AIKOQL than with file tools alone?

Retrieval hit rate (code_kb_bench.py) says whether the right function is in an answer. It does not say whether
an agent that has the tool finishes the task faster or cheaper, which is what a user cares about. This runs a
headless Claude Code agent (`claude -p`) on the same questions in each arm and records correctness, tokens
(including cache), cost, turns and time.

  arm A   Read, Grep, Glob only (what a typical agent does)
  arm B   the same plus AIKOQL with the `code` tool profile and the guide's usage rules
  arm C   the same plus AIKOQL with the default (full) tool profile: the standing cost of 100+ tool definitions

Usage:
  agent_ab.py --repo DIR --binary AIKOQL --kb INDEX --koid KOID --questions FILE [--n 20] [--arms A,B,C]
              [--model sonnet] [--budget 0.75] [--out results.json]

One run per question per arm: it shows a direction on this project, not a significance test. Read the per-question
file for the cases that went each way.
"""
import argparse, json, os, subprocess, sys, tempfile, time
from pathlib import Path

PART_B = """You are looking for a function in a Rust codebase. Prefer the AIKOQL knowledge base to searching the files:
call the MCP tool compile_context first with {"koid": "%(koid)s", "task": "<the question, in the words the code
uses>", "token_budget": 2000, "include_package": false}. It returns a ranked map of function names and files. Then
open only what it names. If the function you expect is not in the answer, ask again with different words, or fall
back to Grep. Answer with exactly one line: `<function name> | <relative file path>`."""
PLAIN = """You are looking for a function in a Rust codebase using the file tools. Answer with exactly one line:
`<function name> | <relative file path>`."""


def run_one(arm, question, a, mcp_dir):
    prompt = (f"In the Rust code under ./crates, find the function that does this: {question['question']}\n"
              "Reply with one line: <function name> | <relative file path>. Do not modify anything.")
    cmd = ["claude", "-p", prompt, "--output-format", "json", "--model", a.model, "--no-session-persistence",
           "--max-budget-usd", str(a.budget), "--permission-mode", "bypassPermissions",
           "--tools", "Read,Grep,Glob", "--strict-mcp-config"]
    if arm == "A":
        cmd += ["--mcp-config", str(mcp_dir / "empty.json"), "--append-system-prompt", PLAIN]
    else:
        cfg = mcp_dir / ("code.json" if arm == "B" else "full.json")
        cmd += ["--mcp-config", str(cfg), "--append-system-prompt", PART_B % {"koid": a.koid},
                "--allowedTools", "mcp__aikoql"]
    t0 = time.time()
    p = subprocess.run(cmd, capture_output=True, text=True, cwd=a.repo, timeout=a.timeout)
    wall = time.time() - t0
    try:
        j = json.loads(p.stdout)
    except Exception:
        return {"name": question["name"], "arm": arm, "error": (p.stderr or p.stdout)[-300:], "wall_s": wall}
    u = j.get("usage", {})
    toks = (u.get("input_tokens", 0) + u.get("output_tokens", 0) + u.get("cache_creation_input_tokens", 0)
            + u.get("cache_read_input_tokens", 0))
    text = (j.get("result") or "").strip()
    name_ok = question["name"] in text
    file_ok = question["file"].split("/")[-1] in text
    return {"name": question["name"], "arm": arm, "correct": name_ok, "file_ok": file_ok, "answer": text[:200],
            "cost_usd": j.get("total_cost_usd"), "turns": j.get("num_turns"), "tokens": toks,
            "output_tokens": u.get("output_tokens", 0), "api_ms": j.get("duration_api_ms"), "wall_s": round(wall, 1),
            "is_error": j.get("is_error")}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--repo", required=True)
    ap.add_argument("--binary", required=True)
    ap.add_argument("--kb", required=True)
    ap.add_argument("--koid", required=True)
    ap.add_argument("--questions", required=True)
    ap.add_argument("--n", type=int, default=20)
    ap.add_argument("--arms", default="A,B,C")
    ap.add_argument("--model", default="sonnet")
    ap.add_argument("--budget", type=float, default=0.75)
    ap.add_argument("--timeout", type=int, default=600)
    ap.add_argument("--model-dir", default=os.path.expanduser("~/.aikoql/models"))
    ap.add_argument("--out", default="agent_ab.json")
    a = ap.parse_args()
    qs = json.loads(Path(a.questions).read_text())
    step = max(1, len(qs) // a.n)
    qs = qs[::step][:a.n]  # spread across the file, deterministic
    mcp_dir = Path(tempfile.mkdtemp(prefix="agent-ab-"))
    mem = mcp_dir / "memory"
    mem.mkdir()
    base = ["serve", a.kb, "--model-dir", a.model_dir, "--memory-dir", str(mem)]
    (mcp_dir / "empty.json").write_text(json.dumps({"mcpServers": {}}))
    (mcp_dir / "code.json").write_text(json.dumps({"mcpServers": {"aikoql": {"command": a.binary, "args": base + ["--tool-profile", "code"]}}}))
    (mcp_dir / "full.json").write_text(json.dumps({"mcpServers": {"aikoql": {"command": a.binary, "args": base}}}))
    rows = []
    for i, q in enumerate(qs):
        for arm in a.arms.split(","):
            r = run_one(arm, q, a, mcp_dir)
            rows.append(r)
            print(f"[{i + 1}/{len(qs)}] {arm} {q['name'][:34]:34} "
                  f"{'OK ' if r.get('correct') else 'MISS' if 'error' not in r else 'ERR '} "
                  f"turns {r.get('turns')} tokens {r.get('tokens')} ${r.get('cost_usd') or 0:.3f} {r.get('wall_s')}s",
                  flush=True)
            Path(a.out).write_text(json.dumps(rows, indent=1))
    print("\narm   n  correct  median tokens  median turns  median s   mean $/run   $/correct")
    import statistics as st
    for arm in a.arms.split(","):
        rs = [r for r in rows if r["arm"] == arm and "error" not in r]
        if not rs:
            continue
        ok = sum(1 for r in rs if r["correct"])
        cost = sum(r["cost_usd"] or 0 for r in rs)
        print(f"{arm:4} {len(rs):3d}  {ok:3d} ({100 * ok // len(rs)}%)  {int(st.median(r['tokens'] for r in rs)):10,d}  "
              f"{st.median(r['turns'] for r in rs):10.1f}  {st.median(r['wall_s'] for r in rs):8.1f}  "
              f"{cost / len(rs):9.3f}   {cost / ok if ok else float('nan'):8.3f}")


if __name__ == "__main__":
    sys.exit(main())
