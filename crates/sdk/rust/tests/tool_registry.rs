//! SDK-01: the versioned tool-registry artifact (protocol/tools.json) —
//! the live server's full-profile list_tools must match it name,
//! description and input_schema for every tool; a stale artifact is RED.

use serde_json::Value;

#[test]
fn registry_artifact_matches_live_list_tools() {
    let Some(bin) = std::env::var_os("AIKOQL_MCP_BIN") else {
        eprintln!("AIKOQL_MCP_BIN not set — real-server test skipped");
        return;
    };
    let art_path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../protocol/tools.json");
    let art: Value = serde_json::from_str(
        &std::fs::read_to_string(art_path).expect("protocol/tools.json exists"),
    )
    .expect("protocol/tools.json parses");
    assert_eq!(art["registry_version"], 1);
    assert_eq!(art["api_major"], 1);
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .expect("free port")
        .local_addr()
        .expect("addr")
        .port();
    let dir = std::env::temp_dir().join(format!("aikoql-rs-reg-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let mut child = std::process::Command::new(bin)
        .args([
            "serve",
            dir.join("db").to_str().unwrap(),
            "--listen",
            &format!("127.0.0.1:{port}"),
            "--tcp-token",
            "s3cret::admin",
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn server");
    for _ in 0..100 {
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(async {
        let c = aikoql_sdk::Client::dial(&format!("127.0.0.1:{port}"))
            .await
            .expect("dial")
            .with_token("s3cret");
        c.initialize().await.expect("initialize");
        let mut tools = c.list_tools().await.expect("list_tools");
        tools.sort_by(|a, b| a.name.cmp(&b.name));
        let want = art["tools"].as_array().expect("tools array");
        assert_eq!(
            want.len(),
            tools.len(),
            "artifact tool count differs from the server"
        );
        // the digest: sha256 over the canonical tools list — compact JSON
        // of [{name, description, inputSchema}] sorted by name, each schema
        // serialized with alphabetically sorted keys (serde_json's Map is
        // BTreeMap-backed, so Value serializes with sorted keys)
        #[derive(serde::Serialize)]
        struct CanonicalTool {
            name: String,
            description: String,
            #[serde(rename = "inputSchema")]
            input_schema: Value,
        }
        let canonical_list: Vec<CanonicalTool> = tools
            .iter()
            .map(|t| CanonicalTool {
                name: t.name.clone(),
                description: t.description.clone(),
                input_schema: t.input_schema.clone(),
            })
            .collect();
        let bytes = serde_json::to_vec(&canonical_list).expect("canonical serializes");
        let computed = format!("sha256:{}", sha256::digest(&bytes));
        assert_eq!(art["digest"], computed, "registry digest is stale");
        for (i, t) in tools.iter().enumerate() {
            assert_eq!(want[i]["name"], t.name);
            assert_eq!(want[i]["description"], t.description);
            assert_eq!(
                want[i]["inputSchema"], t.input_schema,
                "schema drift at {}",
                t.name
            );
        }
    });
    let _ = child.kill();
    let _ = child.wait();
}
