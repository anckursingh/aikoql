//! SDK-04: the discover_schema answer decodes into a typed SchemaProfile —
//! the server shape {types, type_info:{type:{count}}, total_types} — with
//! the exact payload kept in raw. Malformed payloads fail closed.

use aikoql_sdk::{decode_schema_profile, SchemaTypeInfo};
use serde_json::json;

#[test]
fn decodes_server_shape_and_keeps_raw() {
    let raw = json!({"types":["t"],"type_info":{"t":{"count":2,"future":1}},
                     "total_types":1,"future":true});
    let p = decode_schema_profile(&raw).expect("decodes");
    assert_eq!(p.types, vec!["t"]);
    assert_eq!(p.type_info["t"], SchemaTypeInfo { count: 2 });
    assert_eq!(p.total_types, 1);
    assert_eq!(p.raw, raw);
    let empty = decode_schema_profile(&json!({"types":[]})).expect("empty decodes");
    assert!(empty.types.is_empty());
    assert!(empty.type_info.is_empty());
    assert_eq!(empty.total_types, 0);
    let defaulted =
        decode_schema_profile(&json!({"types":["a","b"],"future":1})).expect("optional");
    assert_eq!(defaulted.total_types, 2);
}

#[test]
fn rejects_malformed_profiles() {
    for bad in [
        json!([1, 2]),
        json!("x"),
        json!({"types":"t"}),
        json!({"types":[1]}),
        json!({"types":["t"],"type_info":{"t":{"count":-1}}}),
        json!({"types":["t"],"type_info":{"t":{"count":1.5}}}),
        json!({"types":["t"],"type_info":{"t":{}}}),
        json!({"types":["t"],"type_info":"x"}),
        json!({"types":["t"],"total_types":"x"}),
        json!({"types":["t"],"total_types":-1}),
    ] {
        let err = decode_schema_profile(&bad).expect_err(&format!("rejects {bad}"));
        assert!(matches!(err, aikoql_sdk::Error::Mcp(_)), "{err}");
    }
}

#[test]
fn real_server_discover_schema_is_typed() {
    let Some(bin) = std::env::var_os("AIKOQL_MCP_BIN") else {
        eprintln!("AIKOQL_MCP_BIN not set — real-server test skipped");
        return;
    };
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").expect("free port");
        l.local_addr().expect("addr").port()
    };
    let dir = std::env::temp_dir().join(format!("aikoql-rs-schema-{}", std::process::id()));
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
        let empty = c.discover_schema().await.expect("discover_schema");
        assert!(empty.types.is_empty());
        assert!(!empty.raw.as_object().expect("object").is_empty());
        c.remember(aikoql_sdk::RememberParams {
            type_name: "sp_type".to_string(),
            properties: Some([("name".to_string(), json!("ada"))].into_iter().collect()),
            ..Default::default()
        })
        .await
        .expect("remember");
        let p = c.discover_schema().await.expect("discover_schema");
        assert!(p.types.iter().any(|t| t == "sp_type"));
        assert_eq!(p.type_info["sp_type"].count, 1);
        assert!(!p.raw.as_object().expect("object").is_empty());
    });
    let _ = child.kill();
    let _ = child.wait();
}
