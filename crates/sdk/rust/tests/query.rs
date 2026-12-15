//! SDK-05/06: the canonical typed query API. QueryParams carries query
//! (required), params, subject, mode (semantic|raw) and explain; invalid
//! values are INVALID_ARGUMENT client-side (no wire call); a server whose
//! aikoql schema lacks mode/explain is VERSION_MISMATCH (no query sent);
//! plain queries never probe tools/list. Rust native supports Mode and
//! refuses Explain.

use aikoql_sdk::{QueryMode, QueryParams};
use serde_json::json;

#[test]
fn query_args_carry_options() {
    let cases = [
        (
            QueryParams {
                query: "MATCH x RETURN *".into(),
                ..Default::default()
            },
            json!({"query":"MATCH x RETURN *"}),
        ),
        (
            QueryParams {
                query: "q".into(),
                params: Some(json!({"who":"ada"})),
                ..Default::default()
            },
            json!({"query":"q","params":{"who":"ada"}}),
        ),
        (
            QueryParams {
                query: "q".into(),
                subject: Some("alice".into()),
                ..Default::default()
            },
            json!({"query":"q","subject":"alice"}),
        ),
        (
            QueryParams {
                query: "q".into(),
                mode: Some(QueryMode::Semantic),
                ..Default::default()
            },
            json!({"query":"q","mode":"semantic"}),
        ),
        (
            QueryParams {
                query: "q".into(),
                mode: Some(QueryMode::Raw),
                ..Default::default()
            },
            json!({"query":"q","mode":"raw"}),
        ),
        (
            QueryParams {
                query: "q".into(),
                explain: true,
                ..Default::default()
            },
            json!({"query":"q","explain":true}),
        ),
        (
            QueryParams {
                query: "q".into(),
                explain: false,
                ..Default::default()
            },
            json!({"query":"q"}),
        ),
        (
            QueryParams {
                query: "q".into(),
                subject: Some("".into()),
                ..Default::default()
            },
            json!({"query":"q"}),
        ),
    ];
    for (p, want) in cases {
        assert_eq!(
            aikoql_sdk::query_args(&p).expect("valid params"),
            want,
            "{p:?}"
        );
    }
    for bad in [
        QueryParams {
            ..Default::default()
        },
        QueryParams {
            query: "q".into(),
            params: Some(json!("not-an-object")),
            ..Default::default()
        },
    ] {
        let err = aikoql_sdk::query_args(&bad).expect_err(&format!("{bad:?}"));
        assert!(
            matches!(err, aikoql_sdk::Error::Mcp(ref m) if m.code == "INVALID_ARGUMENT"),
            "{err}"
        );
    }
}

#[test]
fn real_server_typed_query_explain_mode_subject() {
    let Some(bin) = std::env::var_os("AIKOQL_MCP_BIN") else {
        eprintln!("AIKOQL_MCP_BIN not set — real-server test skipped");
        return;
    };
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .expect("free port")
        .local_addr()
        .expect("addr")
        .port();
    let dir = std::env::temp_dir().join(format!("aikoql-rs-query-{}", std::process::id()));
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
        c.remember(aikoql_sdk::RememberParams {
            type_name: "person".into(),
            properties: Some([("name".into(), json!("ada"))].into_iter().collect()),
            ..Default::default()
        })
        .await
        .expect("remember");
        let explain = c
            .query(QueryParams {
                query: "MATCH person RETURN *".into(),
                explain: true,
                ..Default::default()
            })
            .await
            .expect("explain");
        assert!(explain.get("semantic").is_some(), "{explain}");
        assert!(explain.get("results").is_none(), "{explain}");
        for mode in [QueryMode::Semantic, QueryMode::Raw] {
            let typed = c
                .query(QueryParams {
                    query: "MATCH person RETURN *".into(),
                    mode: Some(mode),
                    ..Default::default()
                })
                .await
                .expect("typed");
            let generic = c
                .call_tool(
                    "aikoql",
                    Some(json!({"query":"MATCH person RETURN *","mode": mode})),
                )
                .await
                .expect("generic");
            assert_eq!(typed, generic);
        }
    });
    let _ = child.kill();
    let _ = child.wait();
}
