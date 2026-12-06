//! `sample_docs` reads a bounded sample of a collection: `$limit` and an exclusion `$project` run on the
//! server, `maxTimeMS` bounds the time, a byte budget stops the cursor, and the database profiler's
//! `docsExamined` shows the collection was not read in full. Env-gated on
//! `AIKOQL_TEST_MONGO_URI`.

use aikoql_mongodb::MongoConnector;
use mongodb::bson::{doc, Document};

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Runtime::new().unwrap()
}

/// A fresh database for one test with `docs` in collection `c`; the URI and database name, or None.
fn db(tag: &str, docs: Vec<Document>) -> Option<(String, String)> {
    let uri = std::env::var("AIKOQL_TEST_MONGO_URI")
        .ok()
        .filter(|v| !v.trim().is_empty())?;
    let name = format!("sample_docs_{tag}_{}", std::process::id());
    rt().block_on(async {
        let client = mongodb::Client::with_uri_str(&uri).await.unwrap();
        let d = client.database(&name);
        d.drop().await.unwrap();
        for chunk in docs.chunks(10_000) {
            d.collection::<Document>("c")
                .insert_many(chunk.to_vec())
                .await
                .unwrap();
        }
    });
    Some((uri, name))
}

fn drop_db(uri: &str, name: &str) {
    rt().block_on(async {
        let client = mongodb::Client::with_uri_str(uri).await.unwrap();
        client.database(name).drop().await.unwrap();
    });
}

/// Turns on the profiler for this test's database only, so no other test's reads are counted.
fn profile_on(uri: &str, name: &str) {
    rt().block_on(async {
        let client = mongodb::Client::with_uri_str(uri).await.unwrap();
        client
            .database(name)
            .run_command(doc! {"profile": 2})
            .await
            .unwrap();
    });
}

/// Documents examined by the reads of collection `c` the profiler saw (aggregate and its getMores).
fn examined(uri: &str, name: &str) -> i64 {
    rt().block_on(async {
        let client = mongodb::Client::with_uri_str(uri).await.unwrap();
        let d = client.database(name);
        d.run_command(doc! {"profile": 0}).await.unwrap();
        let mut cur = d
            .collection::<Document>("system.profile")
            .find(doc! {"ns": format!("{name}.c"), "op": {"$in": ["command", "getmore"]}})
            .await
            .unwrap();
        let mut n = 0;
        while cur.advance().await.unwrap() {
            let e = cur.deserialize_current().unwrap();
            n += match e.get("docsExamined") {
                Some(mongodb::bson::Bson::Int32(x)) => i64::from(*x),
                Some(mongodb::bson::Bson::Int64(x)) => *x,
                _ => 0,
            };
        }
        n
    })
}

fn many(n: i64) -> Vec<Document> {
    (0..n)
        .map(|i| doc! {"_id": i, "name": format!("name {i}"), "note": format!("{:064x}", i * 7919)})
        .collect()
}

#[test]
fn profile_stays_within_budget() {
    let Some((uri, name)) = db("budget", many(50_000)) else {
        return;
    };
    let c = MongoConnector::connect_with_timeout(&uri, &name, Some(30_000)).unwrap();
    profile_on(&uri, &name);
    let s = c.sample_docs("c", &[], true, 50, 1 << 20, 60_000).unwrap();
    let examined = examined(&uri, &name);
    assert!(examined > 0, "the profiler saw the read");
    assert_eq!(s.docs.len(), 50);
    assert!(s.ordered && s.stopped.is_none());
    assert_eq!(s.docs[0].get_i64("_id").unwrap(), 0, "key order");
    assert!(examined < 5_000, "{examined} documents examined for 50");
    let first = c.sample_docs("c", &[], false, 50, 1 << 20, 60_000).unwrap();
    assert!(!first.ordered && first.docs.len() == 50);
    drop_db(&uri, &name);
}

#[test]
fn the_byte_budget_stops_the_cursor() {
    let Some((uri, name)) = db("bytes", many(5_000)) else {
        return;
    };
    let c = MongoConnector::connect_with_timeout(&uri, &name, Some(30_000)).unwrap();
    let s = c.sample_docs("c", &[], true, 5_000, 2_000, 60_000).unwrap();
    assert_eq!(s.stopped, Some("bytes"));
    // a document that would pass the budget is not kept: the budget is never exceeded
    let size = mongodb::bson::to_vec(&s.docs[0]).unwrap().len() as u64;
    assert!(
        s.bytes <= 2_000 && s.bytes > 2_000 - size,
        "{} bytes",
        s.bytes
    );
    drop_db(&uri, &name);
}

#[test]
fn a_document_larger_than_the_budget_is_never_kept() {
    // one 5 MB document first: kept whole, it would pass a 1 MiB budget five times over
    let mut docs = vec![doc! {"_id": 0, "big": "x".repeat(5 << 20)}];
    docs.extend(many(10).into_iter().map(|mut d| {
        d.insert("_id", d.get_i64("_id").unwrap() + 1);
        d
    }));
    let Some((uri, name)) = db("huge", docs) else {
        return;
    };
    let c = MongoConnector::connect_with_timeout(&uri, &name, Some(30_000)).unwrap();
    let s = c.sample_docs("c", &[], true, 100, 1 << 20, 60_000).unwrap();
    assert_eq!((s.docs.len(), s.bytes, s.stopped), (0, 0, Some("bytes")));
    drop_db(&uri, &name);
}

#[test]
fn excluded_paths_never_leave_the_server() {
    let docs = vec![
        doc! {"_id": 1, "ssn": "CANARY-1", "p": {"secret": "CANARY-2", "city": "Oslo"}, "a": {"b": 1}},
        doc! {"_id": 2, "name": "x", "SSN": "kept: names are case-sensitive"},
    ];
    let Some((uri, name)) = db("exclude", docs) else {
        return;
    };
    let c = MongoConnector::connect_with_timeout(&uri, &name, Some(30_000)).unwrap();
    // "a" and "a.b" together would be a path collision on the server: the parent covers the child
    let s = c
        .sample_docs(
            "c",
            &["ssn", "p.secret", "a", "a.b"],
            true,
            10,
            1 << 20,
            60_000,
        )
        .unwrap();
    let text = format!("{:?}", s.docs);
    assert!(!text.contains("CANARY"), "{text}");
    assert_eq!(s.docs[0], doc! {"_id": 1, "p": {"city": "Oslo"}});
    assert!(s.docs[1].contains_key("SSN"));
    drop_db(&uri, &name);
}

#[test]
fn a_time_budget_gives_a_partial_sample_not_an_error() {
    let Some((uri, name)) = db("time", many(200_000)) else {
        return;
    };
    let c = MongoConnector::connect_with_timeout(&uri, &name, Some(30_000)).unwrap();
    let s = c.sample_docs("c", &[], false, 200_000, 1 << 30, 1).unwrap();
    assert_eq!(s.stopped, Some("time"));
    assert!(s.docs.len() < 200_000);
    drop_db(&uri, &name);
}

#[test]
fn only_stored_collections_are_sampled() {
    let Some((uri, name)) = db("stored", vec![doc! {"_id": 1, "v": "x"}]) else {
        return;
    };
    rt().block_on(async {
        let client = mongodb::Client::with_uri_str(&uri).await.unwrap();
        client
            .database(&name)
            .run_command(doc! {"create": "view", "viewOn": "c", "pipeline": [{"$match": {}}]})
            .await
            .unwrap();
    });
    let c = MongoConnector::connect_with_timeout(&uri, &name, Some(30_000)).unwrap();
    // a view runs a pipeline of its own
    let e = c
        .sample_docs("view", &[], false, 5, 1 << 20, 60_000)
        .unwrap_err();
    assert!(e.contains("not a stored collection"), "{e}");
    assert_eq!(
        c.sample_docs("c", &[], false, 5, 1 << 20, 60_000)
            .unwrap()
            .docs
            .len(),
        1
    );
    drop_db(&uri, &name);
}
