//! SDK-10: the structured stream row decoder and framing. Malformed
//! frames are PROTOCOL_ERROR, never skipped.

use aikoql_sdk::decode_stream_chunk;
use serde_json::json;

#[test]
fn decodes_frames_and_rejects_malformed() {
    let ch = decode_stream_chunk(&json!({"stream_id":"s","chunk":0,"total_chunks":2,
                                         "results":[{"a":1}],"future":1}))
    .expect("decodes");
    assert_eq!(ch.stream_id, "s");
    assert_eq!(ch.chunk, 0);
    assert!(!ch.done);
    assert_eq!(ch.total_chunks, Some(2));
    assert_eq!(ch.results.len(), 1);
    for bad in [
        json!({"chunk":0,"total_chunks":1,"results":[]}),
        json!({"stream_id":"","chunk":0,"total_chunks":1,"results":[]}),
        json!({"stream_id":"s","chunk":"x","total_chunks":1,"results":[]}),
        json!({"stream_id":"s","chunk":-1,"total_chunks":1,"results":[]}),
        json!({"stream_id":"s","chunk":0,"total_chunks":1,"results":"x"}),
        json!({"stream_id":"s","chunk":0,"done":"yes","results":[]}),
        json!({"stream_id":"s","chunk":0,"total_chunks":-1,"results":[]}),
    ] {
        let err = decode_stream_chunk(&bad).expect_err(&format!("rejects {bad}"));
        assert!(
            matches!(err, aikoql_sdk::Error::Mcp(ref m) if m.code == "PROTOCOL_ERROR"),
            "{err}"
        );
    }
}

#[test]
fn real_server_stream_rows_empty() {
    let Some(bin) = std::env::var_os("AIKOQL_MCP_BIN") else {
        eprintln!("AIKOQL_MCP_BIN not set — real-server test skipped");
        return;
    };
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .expect("free port")
        .local_addr()
        .expect("addr")
        .port();
    let dir = std::env::temp_dir().join(format!("aikoql-rs-stream-{}", std::process::id()));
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
        use tokio_stream::StreamExt;
        let mut rows = c
            .query_rows(aikoql_sdk::QueryParams {
                query: "MATCH person WHERE name == \"nobody\" RETURN *".into(),
                ..Default::default()
            })
            .await
            .expect("query_rows");
        let mut count = 0;
        while let Some(row) = rows.next().await {
            let row = row.expect("row");
            count += 1;
            assert_eq!(row.chunk, 0);
        }
        assert_eq!(count, 0, "empty stream must yield zero rows");
    });
    let _ = child.kill();
    let _ = child.wait();
}
