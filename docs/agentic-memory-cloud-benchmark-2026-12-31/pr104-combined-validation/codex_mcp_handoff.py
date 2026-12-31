"""One real MCP writer and a fresh Codex reader against an isolated AIKOQL database."""
import argparse
import hashlib
import json
from pathlib import Path
import subprocess
import tempfile

from akbench.heldout_memory import CORPUS, GUIDANCE, markdown, parse_output, score

KEY = "combined-validation"
REVISION = "heldout-v1"
MODEL = "gpt-6.2-sol"

def call_codex(binary, work, prompt):
    # This one disposable database and tool are authorized for the smoke test.
    # No user Codex configuration is changed.
    env = {
        "AIKOQL_MODEL_DIR": str(work / "models"),
        "AIKOQL_MEMORY_DIR": str(work / "memory"),
        "AIKOQL_MODEL_AUTO_INSTALL": "0",
    }
    encoded_env = ", ".join(f"{key} = {json.dumps(value)}" for key, value in env.items())
    settings = (
        f"command = {json.dumps(str(binary.resolve()))}, "
        f"args = {json.dumps(['serve', '--tool-profile', 'code-memory', str(work / 'engine')])}, "
        f"env = {{ {encoded_env} }}, enabled_tools = ['agent_memory'], "
        "tools = { agent_memory = { approval_mode = 'approve' } }"
    )
    command = [
        "codex", "exec", "--ignore-user-config", "--ephemeral", "--skip-git-repo-check",
        "--sandbox", "read-only", "--json", "--model", MODEL,
        "-c", "approval_policy='never'", "-c", f"mcp_servers={{ aikoql = {{ {settings} }} }}",
        "-",
    ]
    completed = subprocess.run(command, cwd=work, input=prompt, text=True, capture_output=True, timeout=160)
    frames = [json.loads(line) for line in completed.stdout.splitlines() if line.startswith("{")]
    calls, messages, usage = [], [], None
    for frame in frames:
        if frame["type"] == "item.completed":
            item = frame.get("item", {})
            if item.get("type") == "mcp_tool_call":
                call = {key: item.get(key) for key in ("server", "tool", "status")}
                arguments = item.get("arguments") or {}
                if isinstance(arguments, dict):
                    call["expected_checkpoint"] = arguments.get("key") == KEY and arguments.get("revision") == REVISION
                    call["operation"] = "write" if "value" in arguments else "read"
                result = item.get("result") or {}
                if isinstance(result, dict):
                    for content in result.get("content", []):
                        if content.get("type") == "text":
                            try:
                                tool_output = json.loads(content["text"])
                            except ValueError:
                                continue
                            if isinstance(tool_output, dict):
                                call["stored"] = tool_output.get("stored") is True
                                call["checkpoint_found"] = isinstance(tool_output.get("checkpoint"), dict)
                if item.get("error"):
                    call["error"] = str(item["error"])[:180]
                calls.append(call)
            if item.get("type") == "agent_message":
                messages.append(item["text"])
        if frame["type"] == "turn.completed":
            usage = frame.get("usage")
    return {"exit": completed.returncode, "calls": calls, "usage": usage}, (messages[-1] if messages else "")

def checkpoint_completed(run, operation):
    if run["exit"] or len(run["calls"]) != 1:
        return False
    call = run["calls"][0]
    return (
        call["server"] == "aikoql"
        and call["tool"] == "agent_memory"
        and call["status"] == "completed"
        and call.get("expected_checkpoint")
        and call.get("operation") == operation
        and call.get("stored" if operation == "write" else "checkpoint_found")
    )


def main(args):
    frozen = CORPUS.read_bytes()
    cases = json.loads(frozen)["cases"][:6]
    with tempfile.TemporaryDirectory(prefix="akbench-mcp-handoff-") as directory:
        root = Path(directory)
        writer = (
            "Use only the AIKOQL agent_memory MCP tool. Summarize the six fictional workstreams into one short handoff with the original source IDs. "
            f"Write one checkpoint with key {KEY}, revision {REVISION}, expected_version 0, ttl 3600, and a string value under 1600 bytes. "
            "Keep approvals, dates, contradictions and revisions. After the tool succeeds, reply SAVED.\n\n"
            + "\n\n".join(f"{case['id']}\n{markdown(case)}" for case in cases)
        )
        reader = (
            f"Start by calling only the AIKOQL agent_memory MCP tool with key {KEY} and revision {REVISION}, without value. "
            "Use that checkpoint as your only evidence. Do not call any additional tools.\n"
            + GUIDANCE.replace("Do not call tools.", "") + "\n"
            + "\n".join(f"- {case['id']}: {case['question']}" for case in cases)
        )
        writes, written = call_codex(args.aikoql, root, writer)
        output = {"dataset_sha256": hashlib.sha256(frozen).hexdigest(),
                  "binary_sha256": hashlib.file_digest(args.aikoql.open("rb"), "sha256").hexdigest(),
                  "model": MODEL, "writer": writes, "writer_acknowledged": written.strip() == "SAVED"}
        args.out.write_text(json.dumps(output, indent=2, sort_keys=True) + "\n")
        if not checkpoint_completed(writes, "write") or not output["writer_acknowledged"]:
            raise RuntimeError("The writer did not complete its MCP checkpoint call")
        reads, raw = call_codex(args.aikoql, root, reader)
        answers = parse_output(raw)
        output["reader"] = reads
        output["cases"] = [score(case, answers.get(case["id"], {})) for case in cases]
        args.out.write_text(json.dumps(output, indent=2, sort_keys=True) + "\n")
        if not checkpoint_completed(reads, "read"):
            raise RuntimeError("The fresh reader did not complete its MCP checkpoint call")
    if not all(row["pass"] for row in output["cases"]):
        raise RuntimeError("The reader did not reproduce all expected values and citations")

if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--aikoql", type=Path, required=True)
    cli.add_argument("--out", type=Path, required=True)
    main(cli.parse_args())
