//! SDK-02 against a real server: list_tools returns the tools the server dispatches, each with
//! a description and an object input schema, and preflight names only what is missing.

use aikoql_sdk::Client;
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct Server(Child, std::path::PathBuf);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
        let _ = std::fs::remove_dir_all(&self.1);
    }
}

fn spawn(bin: &str) -> (Server, String) {
    spawn_with(bin, "--listen")
}

fn spawn_with(bin: &str, flag: &str) -> (Server, String) {
    for _ in 0..3 {
        let probe = TcpListener::bind("127.0.0.1:0").expect("probe port");
        let addr = probe.local_addr().expect("probe addr").to_string();
        drop(probe);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("caps-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let child = Command::new(bin)
            .arg("serve")
            .arg(flag)
            .arg(&addr)
            .arg("--tcp-token")
            .arg("rust-sdk02:acme:admin")
            .arg(dir.join("db"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn aikoql");
        let srv = Server(child, dir);
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if TcpStream::connect(&addr).is_ok() {
                return (srv, addr);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    panic!("server did not come up after 3 attempts");
}

#[tokio::test]
async fn list_tools_and_preflight_on_a_real_server() {
    let Some(bin) = std::env::var_os("AIKOQL_MCP_BIN") else {
        eprintln!("AIKOQL_MCP_BIN not set — real-server capability test skipped");
        return;
    };
    let (_srv, addr) = spawn(&bin.to_string_lossy());
    let c = Client::dial(&addr).await.unwrap().with_token("rust-sdk02");
    c.initialize().await.unwrap();
    let tools = c.list_tools().await.unwrap();
    assert!(tools.len() >= 50, "only {} tools listed", tools.len());
    let mut seen = std::collections::HashSet::new();
    for t in &tools {
        assert!(seen.insert(t.name.clone()), "{} listed twice", t.name);
        assert_eq!(t.input_schema["type"], "object", "{}: bad schema", t.name);
        assert!(!t.description.is_empty(), "{}: no description", t.name);
    }
    let missing = c
        .preflight(&["health", "remember", "no_such_tool_sdk02"])
        .await
        .unwrap();
    assert_eq!(missing, ["no_such_tool_sdk02"]);
    assert_eq!(c.identity().and_then(|i| i.tenant).as_deref(), Some("acme"));
    c.call_tool("health", None).await.unwrap();
}

/// Over the native protocol there is no tools/list: list_tools refuses before sending, the way an
/// old server answers (rpc_code -32601), never an empty or invented listing.
#[tokio::test]
async fn list_tools_over_the_native_protocol_is_a_typed_error() {
    let Some(bin) = std::env::var_os("AIKOQL_MCP_BIN") else {
        eprintln!("AIKOQL_MCP_BIN not set — real-server capability test skipped");
        return;
    };
    let (_srv, addr) = spawn_with(&bin.to_string_lossy(), "--native-port");
    let c = Client::connect_native(&addr)
        .await
        .unwrap()
        .with_token("rust-sdk02");
    c.initialize().await.unwrap();
    match c.list_tools().await {
        Err(aikoql_sdk::Error::Mcp(e)) => assert_eq!(e.rpc_code, -32601, "{e}"),
        other => panic!("native list_tools: want a typed error, got {other:?}"),
    }
    assert!(c.preflight(&["health"]).await.is_err());
    // an unknown tool over native is named as over MCP (AIKOQL-011), not by its JSON-RPC number
    match c.call_tool("no_such_tool_native", None).await {
        Err(aikoql_sdk::Error::Mcp(e)) => {
            assert_eq!(e.code, aikoql_sdk::codes::UNKNOWN_TOOL, "{e}");
            // the server never repeats the caller's tool name
            assert!(!e.message.contains("no_such_tool_native"), "{e}");
        }
        other => panic!(
            "native unknown tool: want {}, got {other:?}",
            aikoql_sdk::codes::UNKNOWN_TOOL
        ),
    }
    // a native call naming another tenant than its token's (acme) is refused, not answered in acme
    match c
        .call_tool(
            "get",
            Some(serde_json::json!({"koid": "01a2", "tenant": "other"})),
        )
        .await
    {
        Err(aikoql_sdk::Error::Mcp(e)) => assert_eq!(e.code, "ACCESS_DENIED", "{e}"),
        other => panic!("native tenant override: want ACCESS_DENIED, got {other:?}"),
    }
    match c
        .call_tool(
            "get",
            Some(serde_json::json!({"koid": "01a2", "tenant": "acme"})),
        )
        .await
    {
        Err(aikoql_sdk::Error::Mcp(e)) => assert_ne!(e.code, "ACCESS_DENIED", "own tenant: {e}"),
        Ok(_) => {}
        Err(e) => panic!("own tenant: {e:?}"),
    }
}

/// AIKOQL-001: the typed source calls reach the server's source tools, over MCP and over the
/// native protocol. The test server has no [source_registration] allow-list, so a registration
/// is refused there by design; a literal connection never leaves the client.
#[tokio::test]
async fn the_typed_source_calls_reach_the_source_tools_over_mcp_and_native() {
    let Some(bin) = std::env::var_os("AIKOQL_MCP_BIN") else {
        eprintln!("AIKOQL_MCP_BIN not set — real-server capability test skipped");
        return;
    };
    let code = |r: Result<serde_json::Value, aikoql_sdk::Error>| match r {
        Err(aikoql_sdk::Error::Mcp(e)) => (e.code.clone(), e.to_string()),
        other => panic!("want a typed refusal, got {other:?}"),
    };
    for flag in ["--listen", "--native-port"] {
        let (_srv, addr) = spawn_with(&bin.to_string_lossy(), flag);
        let c = if flag == "--listen" {
            Client::dial(&addr).await.unwrap()
        } else {
            Client::connect_native(&addr).await.unwrap()
        }
        .with_token("rust-sdk02");
        c.initialize().await.unwrap();
        let list = c.source_list(None).await.unwrap();
        assert!(list.is_array(), "{flag}: source_list answered {list}");
        let p = aikoql_sdk::SourceParams {
            name: "crm".into(),
            kind: "sqlite".into(),
            connection: "env:SDK_SOURCE_CRM".into(),
            ..Default::default()
        };
        assert_eq!(
            code(c.source_register(&p).await).0,
            "VALIDATION_ERROR",
            "{flag}"
        );
        assert_eq!(
            code(c.source_remove("no_such_source", None).await).0,
            "NOT_FOUND",
            "{flag}"
        );
        let literal = aikoql_sdk::SourceParams {
            connection: "postgres://u:pw@h/x".into(),
            kind: "postgres".into(),
            ..p
        };
        let (c0, msg) = code(c.source_register(&literal).await);
        assert_eq!(c0, "INVALID_ARGUMENT", "{flag}");
        assert!(!msg.contains("pw@h"), "{flag}: {msg}");
    }
}
