use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use crate::{json, J};

pub(super) fn run() -> Result<J, String> {
    let dir = tempfile::tempdir().map_err(|error| error.to_string())?;
    std::fs::write(dir.path().join("aikoql.toml"), "").map_err(|error| error.to_string())?;
    let release = "release";
    let query = "Zephyr routing decision";
    let ids = {
        let mut server = Server::start(dir.path())?;
        server.session("first")?;
        let expected = server.store("release-decision", query, release, "private")?;
        let distractor = server.store("different-workspace", query, "research", "private")?;
        let session = server.store("private-run-note", query, release, "session")?;
        let hits = server.recall(query, release)?;
        if !includes(&hits, &session)? {
            return Err(
                "diagnostic session memory was not readable in its original session".into(),
            );
        }
        // Kill without a graceful flush so persistence exercises the acknowledged write.
        (expected, distractor, session)
    };
    let mut server = Server::start(dir.path())?;
    server.session("second")?;
    let started = Instant::now();
    let hits = server.recall(query, release)?;
    let latency = started.elapsed().as_secs_f64() * 1_000.0;
    let evidence = includes(&hits, &ids.0)?;
    let isolated = !includes(&hits, &ids.2)?;
    // Prove the other workstream still exists before counting a scoped exclusion as a pass.
    let scoped = !includes(&hits, &ids.1)? && includes(&server.recall(query, "research")?, &ids.1)?;
    if !(evidence && isolated && scoped) {
        return Err("diagnostic recall, session isolation or workstream filtering did not match the fixture".into());
    }
    let bytes = storage_bytes(&dir.path().join("db")).map_err(|error| error.to_string())?;
    Ok(json!({
        "environment": "disposable local stdio server",
        "tool_discovery": "verified on the local MCP transport",
        "persistence_after_restart": true,
        "workstream_filter": true,
        "session_isolation": true,
        "required_evidence_found": true,
        "fixture_cases": 3,
        "retrieval": "lexical",
        "model": null,
        "embedding_provider": null,
        "retrieval_latency_ms": latency,
        "estimated_response_tokens": hits["tokens_used"],
        "storage_bytes": bytes,
        "storage_scope": "disposable database directory"
    }))
}

fn includes(response: &J, koid: &str) -> Result<bool, String> {
    let items = response["items"]
        .as_array()
        .ok_or("recall response did not contain evidence items")?;
    Ok(items.iter().any(|item| item["koid"] == koid))
}

fn storage_bytes(path: &Path) -> std::io::Result<u64> {
    std::fs::read_dir(path)?.try_fold(0, |sum, entry| {
        let entry = entry?;
        let kind = entry.file_type()?;
        let size = if kind.is_dir() {
            storage_bytes(&entry.path())?
        } else if kind.is_file() {
            entry.metadata()?.len()
        } else {
            0
        };
        Ok(sum + size)
    })
}

struct Server {
    child: Child,
    input: ChildStdin,
    response: Receiver<J>,
    id: u64,
}

impl Server {
    fn start(dir: &Path) -> Result<Self, String> {
        let binary = std::env::current_exe().map_err(|error| error.to_string())?;
        let mut command = Command::new(binary);
        command
            .current_dir(dir)
            .env_clear()
            .env("HOME", dir)
            .env("USERPROFILE", dir)
            .env("AIKOQL_MEMORY_DIR", dir.join("memory"))
            .env("AIKOQL_MODEL_AUTO_INSTALL", "0");
        #[cfg(windows)]
        for variable in ["SystemRoot", "WINDIR"] {
            if let Some(value) = std::env::var_os(variable) {
                command.env(variable, value);
            }
        }
        let mut child = command
            .args([
                "serve",
                "db",
                "--config",
                "aikoql.toml",
                "--tool-profile",
                "code-memory",
                "--model-dir",
                "models",
                "--rerank-model",
                "none",
                "--entity-model",
                "none",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| format!("cannot start disposable MCP server: {error}"))?;
        let input = child.stdin.take().expect("piped input");
        let output = child.stdout.take().expect("piped output");
        let (sender, response) = mpsc::sync_channel(4);
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                if let Ok(value) = serde_json::from_str(&line) {
                    if sender.send(value).is_err() {
                        break;
                    }
                }
            }
        });
        let mut server = Self {
            child,
            input,
            response,
            id: 0,
        };
        server.call(
            "initialize",
            json!({
                "protocolVersion": crate::PROTOCOL_VERSION, "capabilities": {},
                "clientInfo": {"name": "aikoql-memory-doctor", "version": env!("CARGO_PKG_VERSION")}
            }),
        )?;
        server.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))?;
        let tools = server.call("tools/list", json!({}))?;
        let tools = tools["tools"]
            .as_array()
            .ok_or("disposable server returned an invalid tool list")?;
        for name in ["memory_store", "recall", "agent_memory"] {
            if !tools.iter().any(|tool| tool["name"] == name) {
                return Err(format!("disposable MCP server did not advertise {name}"));
            }
        }
        Ok(server)
    }

    fn send(&mut self, message: J) -> Result<(), String> {
        writeln!(self.input, "{message}")
            .and_then(|_| self.input.flush())
            .map_err(|error| format!("could not write to disposable MCP server: {error}"))
    }

    fn call(&mut self, method: &str, params: J) -> Result<J, String> {
        self.id += 1;
        self.send(json!({"jsonrpc":"2.0","id":self.id,"method":method,"params":params}))?;
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            let frame = self
                .response
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .map_err(|_| {
                    format!("disposable MCP server stopped or timed out during {method}")
                })?;
            if frame["id"] == self.id {
                return frame
                    .get("result")
                    .cloned()
                    .ok_or_else(|| format!("MCP rejected {method}"));
            }
        }
    }

    fn tool(&mut self, name: &str, args: J) -> Result<J, String> {
        let result = self.call("tools/call", json!({"name":name,"arguments":args}))?;
        if result["isError"] == true {
            return Err(format!("disposable MCP server rejected {name}"));
        }
        result["content"][0]["text"]
            .as_str()
            .and_then(|value| serde_json::from_str(value).ok())
            .ok_or_else(|| format!("disposable MCP server returned invalid output for {name}"))
    }

    fn session(&mut self, run: &str) -> Result<(), String> {
        let session = self.tool("session_init", json!({"agent_id":"doctor","run_id":run}))?;
        if session["established"] != true {
            return Err("could not initialize diagnostic session".into());
        }
        Ok(())
    }

    fn store(
        &mut self,
        name: &str,
        text: &str,
        workstream: &str,
        scope: &str,
    ) -> Result<String, String> {
        let result = self.tool(
            "memory_store",
            json!({
                "name": name, "description": text, "content": "Zephyr uses regional routing.",
                "workstream": workstream, "scope": scope, "trust": "user"
            }),
        )?;
        result["koid"]
            .as_str()
            .map(str::to_owned)
            .ok_or("diagnostic write returned no KOID".into())
    }

    fn recall(&mut self, query: &str, workstream: &str) -> Result<J, String> {
        self.tool(
            "recall",
            json!({
                "query": query, "workstream": workstream, "format": "references",
                "fusion": "text", "max_tokens": 512, "wait_for_freshness_ms": 2000
            }),
        )
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
