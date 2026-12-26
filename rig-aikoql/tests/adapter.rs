use aikoql_sdk::Client;
use rig_aikoql::{
    AikoqlDocument, AikoqlEraseArgs, AikoqlEraseTool, AikoqlFilter, AikoqlGraphLineageArgs,
    AikoqlGraphLineageTool, AikoqlLink, AikoqlVectorStore,
};
use rig_core::{
    embeddings::Embedding,
    tool::{Tool, ToolContext},
    vector_store::{
        request::SearchFilter, request::VectorSearchRequest, InsertDocuments, VectorStoreIndex,
    },
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::time::Duration;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    task::JoinHandle,
};

const FIRST: &str = "0123456789abcdef0123456789abcdef";
const SECOND: &str = "1123456789abcdef0123456789abcdef";
const GRAPH: &str = "2123456789abcdef0123456789abcdef";

type Call = (&'static str, Value, Value);

async fn fixture(calls: Vec<Call>) -> (AikoqlVectorStore, JoinHandle<Vec<String>>) {
    principal_fixture("rig-agent", calls).await
}

async fn principal_fixture(
    principal: &'static str,
    calls: Vec<Call>,
) -> (AikoqlVectorStore, JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = Client::dial(&listener.local_addr().unwrap().to_string())
        .await
        .unwrap();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let (read, mut write) = socket.into_split();
        let mut lines = BufReader::new(read).lines();
        let init: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(init["method"], "initialize");
        let init_reply = json!({"id":init["id"],"result":{
            "serverInfo":{"version":"0.5.2"},
            "_meta":{"session":{"tenant":"tenant-a","agent_id":principal,"identity_source":"token"}}
        }});
        write
            .write_all(format!("{init_reply}\n").as_bytes())
            .await
            .unwrap();
        let mut calls = VecDeque::from(calls);
        let mut keys = Vec::new();
        while let Some((tool, expected, reply)) = calls.pop_front() {
            let frame = lines.next_line().await.unwrap().expect("tool request");
            let request: Value = serde_json::from_str(&frame).unwrap();
            assert_eq!(request["method"], "tools/call");
            assert_eq!(request["params"]["name"], tool);
            let args = &request["params"]["arguments"];
            for (key, value) in expected.as_object().unwrap() {
                assert_eq!(&args[key], value, "{tool}.{key}");
            }
            if tool == "remember" {
                assert_eq!(args.get("relationships"), expected.get("relationships"));
                let key = args["idempotency_key"].as_str().unwrap();
                assert!(key.starts_with("rig-aikoql:"));
                keys.push(key.to_owned());
            }
            let response = json!({"id":request["id"], "result":{
                "content":[{"text":reply.to_string()}],"isError":false
            }});
            write
                .write_all(format!("{response}\n").as_bytes())
                .await
                .unwrap();
        }
        keys
    });
    client.initialize().await.unwrap();
    let store = AikoqlVectorStore::new(client, "bge-large").with_tenant("tenant-a");
    (store, server)
}

async fn finish(server: JoinHandle<Vec<String>>) -> Vec<String> {
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("all expected requests completed")
        .unwrap()
}

fn hit(id: &str, score: f64) -> Value {
    json!({"koid":id, "version":1,"score":score})
}

fn record(id: &str, document: Value, tags: &[&str]) -> Call {
    (
        "get",
        json!({"koid":id,"tenant":"tenant-a"}),
        json!({
            "koid":id,"version":1,"type_name":"rig_document",
            "properties":{"rig_document":document.to_string(),"rig_tags":tags}
        }),
    )
}

#[derive(Debug, Deserialize)]
struct Policy {
    number: u64,
}

#[tokio::test]
async fn native_auto_keeps_flat_rank_and_returns_separate_graph_context() {
    let mut ranked_graph_hit = hit(SECOND, 0.8);
    ranked_graph_hit["graph"] = json!({"seed_id":FIRST,"relation":"cites","depth":1});
    let (store, server) = fixture(vec![
        (
            "find_similar",
            json!({"text":"related policies","k":2,"route":"auto",
          "type_name":"rig_document","embedding_model":"bge-large","tenant":"tenant-a"}),
            json!({"results":[hit(FIRST, 0.9),ranked_graph_hit],"graph_context":[hit(GRAPH, 1.0)]}),
        ),
        record(FIRST, json!({"number":u64::MAX}), &[]),
        record(SECOND, json!({"number":2}), &[]),
        record(GRAPH, json!({"number":3}), &[]),
    ])
    .await;
    assert_eq!(<AikoqlVectorStore as Tool>::NAME, "search_vector_store");
    let request = VectorSearchRequest::builder()
        .query("related policies")
        .samples(2)
        .build();
    let results = store
        .top_n::<AikoqlDocument<Policy>>(request)
        .await
        .unwrap();
    assert_eq!(
        results
            .iter()
            .map(|row| row.id.as_str())
            .collect::<Vec<_>>(),
        [FIRST, SECOND]
    );
    assert_eq!(results[0].document.document.number, u64::MAX);
    let context = &results[0].document.graph_context;
    assert_eq!(context.len(), 2);
    assert_eq!(context[0]["koid"], SECOND);
    assert_eq!(context[0]["edge"]["relation"], "cites");
    assert_eq!(context[1]["koid"], GRAPH);
    assert!(results[1].document.graph_context.is_empty());
    finish(server).await;
}

#[tokio::test]
async fn tag_filter_and_route_override_apply_to_id_reads() {
    let (store, server) = fixture(vec![
        (
            "find_similar",
            json!({"route":"vector","k":100}),
            json!({"results":[hit(FIRST, 0.9),hit(SECOND, 0.8)],"graph_context":[]}),
        ),
        record(FIRST, json!({"number":1}), &["legal"]),
        (
            "get",
            json!({"koid":SECOND,"tenant":"tenant-a"}),
            json!({"koid":SECOND,"version":1,"properties":{"rig_tags":["legal","current"]}}),
        ),
    ])
    .await;
    let filter = AikoqlFilter::eq("tag", json!("legal"))
        .and(AikoqlFilter::eq("tag", json!("current")))
        .and(AikoqlFilter::eq("route", json!("vector")));
    let request = VectorSearchRequest::builder()
        .query("policy")
        .samples(1)
        .filter(filter)
        .build();
    let results = store.top_n_ids(request).await.unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].id, SECOND);
    finish(server).await;
}

#[tokio::test]
async fn inserts_links_and_supplied_embedding_in_one_record_request() {
    let doc = json!({"number":u64::MAX,"nested":[{"published":true}]});
    let (store, server) = fixture(vec![(
        "remember",
        json!({
            "type_name":"rig_document","tenant":"tenant-a","tags":["legal"],
            "properties":{"rig_document":doc.to_string(),"text":"Policy 2","rig_tags":["legal"]},
            "semantic":{"embedding_model":"bge-large","embedding":[0.25,0.5]},
            "relationships":[{"rel_type":"references","target":SECOND}]
        }),
        json!({"koid":FIRST}),
    )])
    .await;
    let embedding = Embedding {
        document: "Policy 2".into(),
        vec: vec![0.25, 0.5],
    };
    let store = store.with_tags(vec!["legal".into()]);
    let links = [AikoqlLink {
        rel_type: "references".into(),
        target: SECOND.into(),
    }];
    assert_eq!(
        store
            .insert_with_links(&doc, &embedding, &links)
            .await
            .unwrap(),
        FIRST
    );
    finish(server).await;
}

#[tokio::test]
async fn lineage_and_erase_use_the_governed_sdk_operations() {
    let (store, server) = fixture(vec![
        (
            "find_similar",
            json!({"text":FIRST,"linked_entities":[FIRST],"rel_type":"supersedes",
          "max_hops":1,"route":"graph","k":10}),
            json!({"results":[hit(SECOND, 1.0)],"graph_context":[]}),
        ),
        record(SECOND, json!({"number":2}), &[]),
        (
            "forget",
            json!({"koid":SECOND,"mode":"erase","tenant":"tenant-a"}),
            json!({"koid":SECOND,"version":2,"commit_ts":123,"cascaded":[]}),
        ),
    ])
    .await;
    let context = &mut ToolContext::default();
    let lineage = AikoqlGraphLineageTool(store.clone());
    let result = lineage
        .call(
            context,
            AikoqlGraphLineageArgs {
                seed: FIRST.into(),
                relation: Some("supersedes".into()),
                limit: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(result[0]["koid"], SECOND);
    let eraser = AikoqlEraseTool(store);
    assert_eq!(eraser.annotations().destructive_hint, Some(true));
    let reply = eraser
        .call(
            context,
            AikoqlEraseArgs {
                koid: SECOND.into(),
            },
        )
        .await
        .unwrap();
    assert_eq!(reply["koid"], SECOND);
    assert_eq!(reply["version"], 2);
    finish(server).await;
}

#[tokio::test]
async fn incompatible_filters_and_invalid_erase_id_are_rejected() {
    let (store, server) = fixture(vec![]).await;
    for filter in [
        AikoqlFilter::eq("tenant", json!("other")),
        AikoqlFilter::eq("tag", json!("a")).or(AikoqlFilter::eq("tag", json!("b"))),
    ] {
        let request = VectorSearchRequest::builder()
            .query("policy")
            .samples(1)
            .filter(filter)
            .build();
        assert!(store.top_n_ids(request).await.is_err());
    }
    let tool = AikoqlEraseTool(store);
    assert!(tool
        .call(
            &mut ToolContext::default(),
            AikoqlEraseArgs {
                koid: "not-a-koid".into()
            }
        )
        .await
        .is_err());
    finish(server).await;
}

#[tokio::test]
async fn rig_batch_validation_and_principal_scoped_retries() {
    let remember = || {
        (
            "remember",
            json!({
                "properties":{"rig_document":"\"Policy\"","text":"Policy","rig_tags":[]},
                "semantic":{"embedding_model":"bge-large","embedding":[0.25,0.5]}
            }),
            json!({"koid":FIRST}),
        )
    };
    let (alice, alice_server) = principal_fixture("alice", vec![remember(), remember()]).await;
    let (bob, bob_server) = principal_fixture("bob", vec![remember()]).await;
    let document = || {
        (
            "Policy".to_owned(),
            vec![Embedding {
                document: "Policy".into(),
                vec: vec![0.25, 0.5],
            }],
        )
    };

    let error = alice
        .insert_documents(vec![document(), ("no embedding".into(), vec![])])
        .await
        .unwrap_err();
    assert!(error.to_string().contains("exactly one embedding"));
    alice.insert_documents(vec![document()]).await.unwrap();
    alice.insert_documents(vec![document()]).await.unwrap();
    bob.insert_documents(vec![document()]).await.unwrap();
    let alice_keys = finish(alice_server).await;
    let bob_keys = finish(bob_server).await;
    assert_eq!(alice_keys[0], alice_keys[1]);
    assert_ne!(alice_keys[0], bob_keys[0]);
}

#[tokio::test]
async fn custom_type_name_applies_to_writes_and_reads_and_blank_type_is_rejected() {
    let doc = json!({"number":7});
    let (store, server) = fixture(vec![
        (
            "remember",
            json!({
                "type_name":"phone_file","tenant":"tenant-a",
                "properties":{"rig_document":doc.to_string(),"text":"Warranty PDF","rig_tags":[]},
                "semantic":{"embedding_model":"bge-large","embedding":[0.25,0.5]}
            }),
            json!({"koid":FIRST}),
        ),
        (
            "find_similar",
            json!({"text":"warranty","k":1,"route":"auto","type_name":"phone_file",
                   "embedding_model":"bge-large","tenant":"tenant-a"}),
            json!({"results":[hit(FIRST, 0.95)],"graph_context":[]}),
        ),
        (
            "get",
            json!({"koid":FIRST,"tenant":"tenant-a"}),
            json!({
                "koid":FIRST,"version":1,"type_name":"phone_file",
                "properties":{"rig_document":doc.to_string(),"rig_tags":[]}
            }),
        ),
    ])
    .await;

    let store = store.with_type_name("phone_file");
    assert_eq!(store.type_name(), "phone_file");
    let embedding = Embedding {
        document: "Warranty PDF".into(),
        vec: vec![0.25, 0.5],
    };
    assert_eq!(
        store
            .insert_with_links(&doc, &embedding, &[])
            .await
            .unwrap(),
        FIRST
    );

    let req = VectorSearchRequest::builder()
        .query("warranty")
        .samples(1)
        .build();
    let hits = store.top_n::<AikoqlDocument<Policy>>(req).await.unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, FIRST);
    assert_eq!(hits[0].document.document.number, 7);

    let blank = store.with_type_name("   ");
    let write_err = blank
        .insert_with_links(&doc, &embedding, &[])
        .await
        .unwrap_err();
    assert!(write_err.to_string().contains("type name"));
    let read_err = blank
        .top_n_ids(
            VectorSearchRequest::builder()
                .query("warranty")
                .samples(1)
                .build(),
        )
        .await
        .unwrap_err();
    assert!(read_err.to_string().contains("type name"));

    finish(server).await;
}
