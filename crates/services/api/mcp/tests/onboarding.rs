use serde_json::{json, Value};
use std::path::Path;
use std::process::{Command, Output};

fn run(repository: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_aikoql"))
        .current_dir(repository)
        .env_remove("AIKOQL_MCP_BEARER_TOKEN")
        .args(args)
        .output()
        .unwrap()
}

fn result(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&output.stdout)))
}

#[test]
fn repository_init_is_repeatable_and_keeps_the_existing_binding() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    let created = result(run(repo, &["init", "--workstream", "release"]));
    assert_eq!(created["workstream"], "release");
    let binding = repo.join(".aikoql/memory.json");
    let before = std::fs::read(&binding).unwrap();

    let again = result(run(repo, &["memory", "init", "--repository", "."]));
    assert_eq!(again["workstream"], "release");
    assert!(!run(repo, &["init", "--workstream", "different"])
        .status
        .success());
    assert_eq!(std::fs::read(binding).unwrap(), before);
}

#[test]
fn antigravity_adds_only_aikoql_and_preserves_a_conflicting_configuration() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mcp_config.json");
    let prior =
        json!({"mcpServers":{"other":{"command":"node","args":["server.js"]}},"custom":true});
    std::fs::write(&path, prior.to_string()).unwrap();
    let args = [
        "connect",
        "antigravity",
        "--config",
        path.to_str().unwrap(),
        "--endpoint",
        "https://project.example.test/mcp",
    ];
    result(run(dir.path(), &args));
    let before = std::fs::read(&path).unwrap();
    let after: Value = serde_json::from_slice(&before).unwrap();
    assert_eq!(after["mcpServers"]["other"], prior["mcpServers"]["other"]);
    assert_eq!(after["custom"], true);
    assert_eq!(
        after["mcpServers"]["aikoql"]["serverUrl"],
        "https://project.example.test/mcp"
    );
    result(run(dir.path(), &args));
    assert_eq!(std::fs::read(&path).unwrap(), before);

    let mut conflicting = args;
    conflicting[5] = "https://example.test/mcp";
    assert!(!run(dir.path(), &conflicting).status.success());
    assert_eq!(std::fs::read(&path).unwrap(), before);

    std::fs::write(&path, "{broken").unwrap();
    assert!(!run(dir.path(), &args).status.success());
    assert_eq!(std::fs::read(&path).unwrap(), b"{broken");
}

#[test]
fn doctor_does_not_send_an_environment_token_to_a_repository_endpoint() {
    let dir = tempfile::tempdir().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/mcp", listener.local_addr().unwrap());
    result(run(dir.path(), &["init", "--endpoint", &endpoint]));
    let output = Command::new(env!("CARGO_BIN_EXE_aikoql"))
        .current_dir(dir.path())
        .env("AIKOQL_MCP_BEARER_TOKEN", "test-token")
        .args(["memory", "doctor"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--endpoint"));
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn disposable_evaluation_returns_expected_evidence_after_server_restart() {
    let dir = tempfile::tempdir().unwrap();
    let report = result(run(dir.path(), &["memory", "evaluate"]));
    assert_eq!(report["persistence_after_restart"], true);
    assert_eq!(report["session_isolation"], true);
    assert_eq!(report["workstream_filter"], true);
    assert_eq!(report["required_evidence_found"], true);
    assert!(report["retrieval_latency_ms"].is_number());
    assert!(report["storage_bytes"].as_u64().unwrap() > 0);
    assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());
}

#[test]
fn memory_help_lists_the_doctor_flags_without_starting_a_server() {
    let dir = tempfile::tempdir().unwrap();
    let output = run(dir.path(), &["memory", "doctor", "--help"]);
    assert!(output.status.success());
    let help = String::from_utf8_lossy(&output.stdout);
    assert!(help.contains("memory doctor --local") && help.contains("--expect-koid"));
    assert!(!help.contains("Server options (serve mode)"));
    assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());
}

#[test]
fn doctor_requires_explicit_destination_for_evidence_without_a_bearer() {
    let dir = tempfile::tempdir().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/mcp", listener.local_addr().unwrap());
    result(run(dir.path(), &["init", "--endpoint", &endpoint]));
    let output = run(
        dir.path(),
        &[
            "memory",
            "doctor",
            "--query",
            "repository decision",
            "--expect-koid",
            "00000000000000000000000000000001",
        ],
    );
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--endpoint"));
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn concurrent_antigravity_writer_refuses_to_change_locked_config() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mcp_config.json");
    let lock = std::fs::OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .open(dir.path().join("mcp_config.json.aikoql.lock"))
        .unwrap();
    lock.lock().unwrap();
    std::fs::write(&path, r#"{ "mcpServers": {} }"#).unwrap();
    let args = [
        "connect",
        "antigravity",
        "--config",
        path.to_str().unwrap(),
        "--endpoint",
        "https://project.example.test/mcp",
    ];
    let output = run(dir.path(), &args);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("lock client configuration"));
    assert_eq!(std::fs::read(&path).unwrap(), br#"{ "mcpServers": {} }"#);
    drop(lock);
    assert_eq!(result(run(dir.path(), &args))["state"], "added");
}

#[test]
fn cloud_memory_uses_an_explicit_project_endpoint() {
    let dir = tempfile::tempdir().unwrap();
    let pending = result(run(dir.path(), &["init", "--workstream", "release"]));
    assert!(pending["endpoint"].is_null());
    let wrong = run(
        dir.path(),
        &["init", "--endpoint", "https://mcp.aikoql.com/mcp"],
    );
    assert!(!wrong.status.success());
    assert!(String::from_utf8_lossy(&wrong.stderr).contains("read-only"));
    let endpoint = "https://project.example.test/mcp";
    let bound = result(run(dir.path(), &["init", "--endpoint", endpoint]));
    assert_eq!(bound["workstream"], "release");
    assert_eq!(bound["endpoint"], endpoint);
    let doctor = run(dir.path(), &["connect", "codex"]);
    assert!(!doctor.status.success());
    assert!(String::from_utf8_lossy(&doctor.stderr).contains("Quick Connect"));
}

#[test]
fn antigravity_configures_a_project_token_only_in_the_native_user_profile() {
    let dir = tempfile::tempdir().unwrap();
    let command = |extra: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_aikoql"))
            .current_dir(dir.path())
            .env("HOME", dir.path())
            .env("USERPROFILE", dir.path())
            .env("AIKOQL_MCP_TOKEN", "test-project-token-not-a-secret")
            .args([
                "connect",
                "antigravity",
                "--endpoint",
                "https://project.example.test/mcp",
                "--token-env",
                "AIKOQL_MCP_TOKEN",
            ])
            .args(extra)
            .output()
            .unwrap()
    };
    let failed = command(&["--config", "repo-mcp.json"]);
    assert!(!failed.status.success());
    assert!(!dir.path().join("repo-mcp.json").exists());
    let output = command(&[]);
    assert!(!String::from_utf8_lossy(&output.stdout).contains("test-project-token-not-a-secret"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("test-project-token-not-a-secret"));
    let configured = result(output);
    let path = dir.path().join(".gemini/config/mcp_config.json");
    let config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(configured["token_env"], "AIKOQL_MCP_TOKEN");
    assert_eq!(
        config["mcpServers"]["aikoql"]["headers"]["Authorization"],
        "Bearer test-project-token-not-a-secret"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = || std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(), 0o600);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(result(command(&[]))["state"], "configured");
        assert_eq!(mode(), 0o600);
    }
}
