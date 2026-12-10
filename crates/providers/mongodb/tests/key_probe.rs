//! `count_present` asks a parent's key field how many of a child's sampled values it holds. A value is
//! sent as the BSON type the parent field holds (`bson_from_text`): a text that type cannot read, a
//! field of mixed types, or two values Mongo compares equal fail the probe (unsupported, never
//! "missing"). `maxTimeMS` bounds the time and a spent budget is unknown, never a count. Env-gated on
//! `AIKOQL_TEST_MONGO_URI`.

use aikoql_mongodb::{bson_from_text, MongoConnector};
use mongodb::bson::{doc, oid::ObjectId, Bson, Document};

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Runtime::new().unwrap()
}

fn db(tag: &str, docs: Vec<Document>) -> Option<(String, String)> {
    let uri = std::env::var("AIKOQL_TEST_MONGO_URI")
        .ok()
        .filter(|v| !v.trim().is_empty())?;
    let name = format!("key_probe_{tag}_{}", std::process::id());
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

fn connect(uri: &str, name: &str) -> MongoConnector {
    MongoConnector::connect_with_timeout(uri, name, Some(30_000)).unwrap()
}

fn types(t: &[&str]) -> Vec<String> {
    t.iter().map(|s| s.to_string()).collect()
}

#[test]
fn text_becomes_the_type_the_parent_holds_or_nothing() {
    let oid = ObjectId::new();
    assert_eq!(
        bson_from_text(&oid.to_hex(), &types(&["ObjectId"])),
        Some(Bson::ObjectId(oid))
    );
    assert_eq!(bson_from_text("not hex", &types(&["ObjectId"])), None);
    assert_eq!(
        bson_from_text("abc", &types(&["String", "Null"])),
        Some(Bson::String("abc".into()))
    );
    assert_eq!(
        bson_from_text("7", &types(&["Int32"])),
        Some(Bson::Int64(7))
    );
    assert_eq!(
        bson_from_text("1.5", &types(&["Int32", "Double"])),
        Some(Bson::Double(1.5))
    );
    assert_eq!(bson_from_text("x", &types(&["Int64"])), None);
    assert_eq!(bson_from_text("NaN", &types(&["Double"])), None);
    // a field of mixed kinds, or of none, cannot say what a text stands for
    assert_eq!(bson_from_text("1", &types(&["String", "Int32"])), None);
    assert_eq!(bson_from_text("1", &types(&[])), None);
    assert_eq!(bson_from_text("true", &types(&["Boolean"])), None);
}

#[test]
fn each_value_is_counted_once_as_the_engine_compares_it() {
    let ids: Vec<ObjectId> = (0..3).map(|_| ObjectId::new()).collect();
    let mut docs: Vec<Document> = ids.iter().map(|i| doc! {"_id": i, "n": 1}).collect();
    docs.push(doc! {"_id": ObjectId::new(), "code": "a", "num": 1_i32});
    docs.push(doc! {"_id": ObjectId::new(), "code": "b", "num": 2.0_f64});
    let Some((uri, name)) = db("compare", docs) else {
        return;
    };
    let c = connect(&uri, &name);
    let asked = vec![
        Bson::ObjectId(ids[0]),
        Bson::ObjectId(ids[2]),
        Bson::ObjectId(ObjectId::new()),
    ];
    assert_eq!(
        c.count_present("c", "_id", &asked, 5_000).unwrap().found,
        Some(2)
    );
    // numbers compare by value whatever their BSON width
    let nums = vec![Bson::Int64(1), Bson::Int64(2), Bson::Int64(3)];
    assert_eq!(
        c.count_present("c", "num", &nums, 5_000).unwrap().found,
        Some(2)
    );
    let codes = vec![Bson::String("a".into()), Bson::String("A".into())];
    assert_eq!(
        c.count_present("c", "code", &codes, 5_000).unwrap().found,
        Some(1)
    );
}

#[test]
fn two_values_mongo_compares_equal_fail_the_probe() {
    let Some((uri, name)) = db("dup", vec![doc! {"num": 1_i32}]) else {
        return;
    };
    let c = connect(&uri, &name);
    let dup = vec![Bson::Int64(1), Bson::Double(1.0)];
    assert!(c.count_present("c", "num", &dup, 5_000).is_err());
}

#[test]
fn operators_in_values_and_names_stay_data() {
    let Some((uri, name)) = db(
        "hostile",
        vec![
            doc! {"k": "x"},
            doc! {"k": "{\"$gt\": \"\"}"},
            doc! {"k": "y"},
        ],
    ) else {
        return;
    };
    let c = connect(&uri, &name);
    let asked = vec![
        Bson::String("{\"$gt\": \"\"}".into()),
        Bson::String("x".into()),
        Bson::String("$where".into()),
    ];
    assert_eq!(
        c.count_present("c", "k", &asked, 5_000).unwrap().found,
        Some(2)
    );
    // a field name that would be an operator or an expression is refused, never run
    assert!(c.count_present("c", "$where", &asked, 5_000).is_err());
    assert!(c.count_present("c", "", &asked, 5_000).is_err());
}

#[test]
fn probe_stays_within_budget() {
    let docs: Vec<Document> = (0..400_000_i64)
        .map(|i| doc! {"k": i, "pad": "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"})
        .collect();
    let Some((uri, name)) = db("budget", docs) else {
        return;
    };
    let c = connect(&uri, &name);
    let asked: Vec<Bson> = (0..200_i64).map(|i| Bson::Int64(10_000_000 + i)).collect();
    let started = std::time::Instant::now();
    let got = c.count_present("c", "k", &asked, 1).unwrap();
    assert_eq!(got.found, None, "a spent budget is unknown, never a count");
    assert!(
        started.elapsed() < std::time::Duration::from_millis(3_000),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn nothing_to_ask_reads_nothing() {
    let Some((uri, name)) = db("empty", vec![doc! {"k": 1}]) else {
        return;
    };
    let c = connect(&uri, &name);
    assert_eq!(
        c.count_present("c", "k", &[], 5_000).unwrap().found,
        Some(0)
    );
    assert!(c
        .count_present("nope", "k", &[Bson::Int64(1)], 5_000)
        .is_err());
}

#[test]
fn an_indexed_key_reads_about_as_many_documents_as_it_is_asked_about() {
    let docs: Vec<Document> = (0..300_000_i64).map(|i| doc! {"k": i}).collect();
    let Some((uri, name)) = db("indexed", docs) else {
        return;
    };
    // the database's own profiler counts what this one probe examined; other tests use other databases
    rt().block_on(async {
        let d = mongodb::Client::with_uri_str(&uri).await.unwrap().database(&name);
        d.run_command(doc! {"createIndexes": "c", "indexes": [{"key": {"k": 1}, "name": "k", "unique": true}]})
            .await
            .unwrap();
        d.run_command(doc! {"profile": 2}).await.unwrap();
    });
    let c = connect(&uri, &name);
    let asked: Vec<Bson> = (1..=100_i64).map(|i| Bson::Int64(i * 7)).collect();
    let got = c.count_present("c", "k", &asked, 60_000).unwrap();
    assert_eq!(got.found, Some(100));
    let (docs, keys) = rt().block_on(async {
        use futures_util::StreamExt;
        let d = mongodb::Client::with_uri_str(&uri)
            .await
            .unwrap()
            .database(&name);
        let mut cur = d
            .collection::<Document>("system.profile")
            .find(doc! {"op": "command", "command.aggregate": "c"})
            .await
            .unwrap();
        let p = cur.next().await.expect("the probe was profiled").unwrap();
        d.run_command(doc! {"profile": 0}).await.unwrap();
        let n = |k: &str| {
            p.get(k)
                .and_then(Bson::as_i64)
                .or_else(|| p.get_i32(k).ok().map(i64::from))
        };
        (
            n("docsExamined").unwrap_or(-1),
            n("keysExamined").unwrap_or(-1),
        )
    });
    assert!(
        (0..=1_000).contains(&docs) && (0..=1_000).contains(&keys),
        "{docs} documents and {keys} keys examined for 100 lookups"
    );
}
