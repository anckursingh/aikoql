//! The `code` tool profile: what a coding agent that only wants to look code up should pay for.
//! Every MCP tool definition is sent to the model on every turn, so 111 tools cost about 14,000
//! tokens a turn, more than the lookup saves. `--tool-profile code` lists only what a code lookup
//! needs.

use serde_json::{json, Value as J};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

fn tools_list(extra: &[&str]) -> Vec<J> {
    let db = std::env::temp_dir().join(format!(
        "codeprofile-{}-{}",
        std::process::id(),
        extra.join("")
    ));
    let _ = std::fs::remove_dir_all(&db);
    let mut child = Command::new(env!("CARGO_BIN_EXE_aikoql"))
        .arg("serve")
        .arg(&db)
        .args(extra)
        .env("HOME", std::env::temp_dir().join("codeprofile-home"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut call = |id: u64, method: &str, params: J| -> J {
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
        )
        .unwrap();
        stdin.flush().unwrap();
        loop {
            let mut line = String::new();
            assert!(
                out.read_line(&mut line).unwrap() > 0,
                "server closed stdout"
            );
            if let Ok(f) = serde_json::from_str::<J>(line.trim()) {
                if f["id"] == id {
                    return f;
                }
            }
        }
    };
    call(
        1,
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": {}}),
    );
    let tools = call(2, "tools/list", json!({}))["result"]["tools"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let health = call(3, "tools/call", json!({"name": "health", "arguments": {}}));
    assert!(
        health.get("error").is_none(),
        "health answers under this profile: {health}"
    );
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&db);
    tools
}

#[test]
fn the_code_profile_lists_only_what_a_code_lookup_needs() {
    let tools = tools_list(&["--tool-profile", "code"]);
    let mut names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    names.sort();
    assert_eq!(
        names,
        ["compile_context", "health", "memory_search", "memory_store"]
    );
    let tokens = serde_json::to_string(&tools).unwrap().len() / 4;
    assert!(
        tokens < 1500,
        "the definitions are paid for on every turn: {tokens} tokens"
    );
}

#[test]
fn the_default_profile_is_unchanged_and_the_unknown_profile_is_refused() {
    let full = tools_list(&[]);
    assert!(
        full.len() > 100,
        "the full surface stays the default: {} tools",
        full.len()
    );
    let out = Command::new(env!("CARGO_BIN_EXE_aikoql"))
        .args(["serve", "--tool-profile", "everything"])
        .output()
        .unwrap();
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !out.status.success() && all.contains("code"),
        "names the choices including code: {all}"
    );
}

#[test]
fn the_help_names_the_profile_flag_and_its_choices() {
    let out = Command::new(env!("CARGO_BIN_EXE_aikoql"))
        .arg("--help")
        .output()
        .unwrap();
    let help = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        help.contains("--tool-profile"),
        "a flag the setup depends on must be discoverable: {help}"
    );
    assert!(
        help.contains("code") && help.contains("core") && help.contains("full"),
        "{help}"
    );
}
