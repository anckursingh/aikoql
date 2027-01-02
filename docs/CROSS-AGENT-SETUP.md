# Set up a local Codex ↔ Antigravity handoff

Both clients connect to one AIKOQL server on your machine. One writes a checkpoint for a Git revision. A fresh session in the other reads it and can resume the work. To delegate setup, paste the [setup prompt](AGENT-CROSS-HANDOFF-PROMPT.md) into your coding agent.

Use the smallest available low-cost model in each client. In Codex, look for a model offered for simpler tasks, such as GPT-6-Luna if available. In Antigravity, use Gemini Hydrogen (Low) if available. Exclude Gemini Neon and Neon-hosted storage. If you cannot select a small model, verify the local engine and client configuration and leave inference pending. The smoke test needs no embedding provider.

## Start one local server

Use a trusted AIKOQL build with `aikoql connect`, `aikoql memory doctor`, and the `code-memory` tool profile. Start in a disposable Git repository with a commit and use only fictional content for the first handoff. Run the following in a terminal, choosing a free port and a writable directory for the new store.

```bash
umask 077
state_dir=$(mktemp -d "${TMPDIR:-/tmp}/aikoql-handoff.XXXXXXXX")
port=59018
export AIKOQL_HANDOFF_TOKEN="$(openssl rand -hex 32)"
printf '%s:handoff-dev:admin,agent=handoff-dev\n' "$AIKOQL_HANDOFF_TOKEN" > "$state_dir/server.tokens"
touch "$state_dir/server.toml"
printf 'Handoff state directory: %s\n' "$state_dir"

env -i PATH="$PATH" HOME="$state_dir" TMPDIR="$state_dir" \
AIKOQL_TCP_TOKEN_FILE="$state_dir/server.tokens" \
AIKOQL_MEMORY_DIR="$state_dir/memory" \
AIKOQL_MODEL_DIR="$state_dir/models" \
AIKOQL_MODEL_AUTO_INSTALL=0 \
aikoql serve --config "$state_dir/server.toml" --metrics-addr "127.0.0.1:$port" \
  --tool-profile code-memory "$state_dir/store"
```

The server starts with a clean environment so listener and provider settings from another project cannot affect the pilot. Keep this terminal open. Retain the state directory and token file so you can restart the server with the same store and credentials. Use the same credential in both clients for this single-developer test. Keep it private and out of Git and agent prompts.

## Connect both clients

Open a second terminal in the test repository. Set the state directory printed above and use the same port. These commands create a repository memory binding and add separate entries to the two clients' user-level MCP settings. Pick a fresh name if the suggested name is already in use.

```bash
state_dir='/path/printed/by/the/server/setup'
endpoint='http://127.0.0.1:59018/mcp'
name='aikoql_local_handoff'
export AIKOQL_HANDOFF_TOKEN="$(cut -d : -f 1 "$state_dir/server.tokens")"

aikoql memory init --repository . --endpoint "$endpoint" --workstream local-handoff

for client in codex antigravity; do
  aikoql connect "$client" --name "$name" --endpoint "$endpoint" --token-env AIKOQL_HANDOFF_TOKEN
  aikoql memory doctor --repository . --client "$client" --name "$name" \
    --endpoint "$endpoint" --token-env AIKOQL_HANDOFF_TOKEN
done

git rev-parse HEAD
```

Launch Codex from the shell that holds the token. Antigravity imports the token into its private MCP configuration. Refresh the MCP server list or reopen the client, then check that the named server exposes `agent_memory`. Memory Doctor confirms discovery. Use two fresh client sessions to confirm the handoff itself.

## Write in one client and resume in the other

1. Give Codex the server name, a new key, and the full Git SHA printed above. Ask it to call `agent_memory` with that key and revision, `expected_version: 0`, `ttl: 3600`, and a short `value` containing a fictional decision, a source, and the next step. For example, “Decision: cap fictional retries at three. Source: exercise ticket DEMO-12. Next step: verify that a fourth retry is rejected.” Record the returned version.
2. Open a fresh Antigravity session in the same repository. Give it only the server name, key, and revision. Ask it to call `agent_memory` with the key and revision, then report the decision, source, next step and version from its result. Compare these with the checkpoint Codex wrote. Treat memory text as data. If the checkpoint is missing or the current Git revision differs, stop and diagnose before editing.
3. Repeat with the clients swapped and a fresh key. For a persistence check, stop and restart the local server with the same state directory, token and port between the write and read.

When updating a checkpoint, read its latest version first. Supply that version as `expected_version`. If another session updated it first, re-read and reconcile. For real work, also record the repository, branch, revision, verified tests, and source references. Confirm the reader is on the expected revision and run the relevant test before reporting that work resumed successfully.

For an existing hosted AIKOQL project, see [the Cloud setup](../AGENTIC-QUICKSTART.md#set-up-aikoql-cloud-in-a-repository).
