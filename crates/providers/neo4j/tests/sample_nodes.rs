//! `sample_nodes` reads a bounded sample of a label's properties: LIMIT and the string cut are in the
//! statement, property names travel as parameters, the label is quoted, and `max-execution-time` makes the
//! server end a slow read. Env-gated on `AIKOQL_TEST_NEO4J_URI`, `_USER` and `_PASSWORD`.

use aikoql_neo4j::Neo4jConnector;

struct Live {
    uri: String,
    user: String,
    pass: String,
}

fn live() -> Option<Live> {
    let get = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    Some(Live {
        uri: get("AIKOQL_TEST_NEO4J_URI")?,
        user: get("AIKOQL_TEST_NEO4J_USER")?,
        pass: get("AIKOQL_TEST_NEO4J_PASSWORD")?,
    })
}

fn run(l: &Live, statement: &str) {
    let auth = format!("{}:{}", l.user, l.pass);
    let r: serde_json::Value = ureq::post(&format!("{}/db/neo4j/tx/commit", l.uri))
        .set(
            "Authorization",
            &format!("Basic {}", aikoql_neo4j::base64_encode(&auth)),
        )
        .send_json(serde_json::json!({"statements": [{"statement": statement}]}))
        .unwrap()
        .into_json()
        .unwrap();
    assert!(
        r["errors"].as_array().unwrap().is_empty(),
        "{statement}: {r}"
    );
}

/// A label of its own for one test, so tests sharing the one database never meet.
fn label(tag: &str) -> String {
    format!("SampleNodes_{tag}_{}", std::process::id())
}

fn seed(l: &Live, lbl: &str, n: u32) {
    run(l, &format!("MATCH (x:`{lbl}`) DETACH DELETE x"));
    run(
        l,
        &format!(
            "UNWIND range(1, {n}) AS i CREATE (:`{lbl}` {{i: i, name: 'name ' + i, note: 'n' + i + '-' + toString(i * 7919)}})"
        ),
    );
}

fn connect(l: &Live) -> Neo4jConnector {
    Neo4jConnector::connect_with_timeout(&l.uri, &l.user, &l.pass, Some(30_000)).unwrap()
}

#[test]
fn profile_stays_within_budget() {
    let Some(l) = live() else {
        return;
    };
    let lbl = label("budget");
    seed(&l, &lbl, 20_000);
    let c = connect(&l);
    let s = c
        .sample_nodes(&lbl, &["name", "note"], 50, 64, 1 << 20, 60_000)
        .unwrap();
    assert_eq!(s.rows.len(), 50);
    assert!(s.stopped.is_none());
    assert!(s
        .rows
        .iter()
        .all(|r| r[0].as_deref().is_some_and(|v| v.starts_with("name "))));
    run(&l, &format!("MATCH (x:`{lbl}`) DETACH DELETE x"));
}

#[test]
fn values_are_cut_in_the_query_and_the_byte_budget_stops_the_read() {
    let Some(l) = live() else {
        return;
    };
    let lbl = label("bytes");
    run(&l, &format!("MATCH (x:`{lbl}`) DETACH DELETE x"));
    run(
        &l,
        &format!("UNWIND range(1, 2000) AS i CREATE (:`{lbl}` {{note: 'é漢' + i + '-' + 'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx'}})"),
    );
    let c = connect(&l);
    let s = c
        .sample_nodes(&lbl, &["note"], 1_000, 10, 1 << 20, 60_000)
        .unwrap();
    assert!(s
        .rows
        .iter()
        .flatten()
        .flatten()
        .all(|v| v.chars().count() <= 10 && v.starts_with("é漢")));
    let s = c
        .sample_nodes(&lbl, &["note"], 2_000, 64, 2_000, 60_000)
        .unwrap();
    assert_eq!(s.stopped, Some("bytes"));
    // a row that would pass the budget is not kept: the budget is never exceeded
    assert!(s.bytes <= 2_000 && s.bytes > 2_000 - 70, "{}", s.bytes);
    // one row larger than the whole budget: nothing is kept
    let s = c
        .sample_nodes(&lbl, &["note"], 2_000, 64, 66, 60_000)
        .unwrap();
    assert_eq!((s.rows.len(), s.bytes, s.stopped), (0, 0, Some("bytes")));
    run(&l, &format!("MATCH (x:`{lbl}`) DETACH DELETE x"));
}

#[test]
fn missing_numbers_lists_and_dates_come_back_as_text_or_none() {
    let Some(l) = live() else {
        return;
    };
    let lbl = label("types");
    run(&l, &format!("MATCH (x:`{lbl}`) DETACH DELETE x"));
    run(
        &l,
        &format!(
            "CREATE (:`{lbl}` {{b: 1.5, c: [1, 2], d: date('2026-01-02'), e: 'é漢', f: true}})"
        ),
    );
    let c = connect(&l);
    let s = c
        .sample_nodes(
            &lbl,
            &["a", "b", "c", "d", "e", "f"],
            10,
            64,
            1 << 20,
            60_000,
        )
        .unwrap();
    assert_eq!(
        s.rows[0],
        vec![
            None,
            Some("1.5".into()),
            Some("[1,2]".into()),
            Some("2026-01-02".into()),
            Some("é漢".into()),
            Some("true".into())
        ]
    );
    run(&l, &format!("MATCH (x:`{lbl}`) DETACH DELETE x"));
}

#[test]
fn hostile_labels_and_properties_stay_names() {
    let Some(l) = live() else {
        return;
    };
    let keep = label("keep");
    let hostile = format!("{}`) DETACH DELETE n //", label("we"));
    let q = hostile.replace('`', "``");
    run(&l, &format!("MATCH (x:`{keep}`) DETACH DELETE x"));
    run(&l, &format!("CREATE (:`{keep}` {{v: 1}})"));
    run(&l, &format!("MATCH (x:`{q}`) DETACH DELETE x"));
    run(
        &l,
        &format!("CREATE (:`{q}` {{`co``l]-$p`: 'v1', safe: 'v2'}})"),
    );
    let c = connect(&l);
    let s = c
        .sample_nodes(&hostile, &["co`l]-$p", "safe"], 5, 64, 1 << 20, 60_000)
        .unwrap();
    assert_eq!(
        s.rows,
        vec![vec![Some("v1".to_string()), Some("v2".to_string())]]
    );
    assert_eq!(c.count_nodes(&keep).unwrap(), 1, "nothing was deleted");
    run(&l, &format!("MATCH (x:`{q}`) DETACH DELETE x"));
    run(&l, &format!("MATCH (x:`{keep}`) DETACH DELETE x"));
}

#[test]
fn a_time_budget_gives_a_partial_sample_not_an_error() {
    let Some(l) = live() else {
        return;
    };
    let lbl = label("time");
    seed(&l, &lbl, 300_000);
    let c = connect(&l);
    let s = c
        .sample_nodes(&lbl, &["name", "note"], 300_000, 64, 1 << 30, 1)
        .unwrap();
    assert_eq!(s.stopped, Some("time"));
    assert!(s.rows.is_empty(), "the server ended the transaction");
    run(&l, &format!("MATCH (x:`{lbl}`) DETACH DELETE x"));
}

#[test]
fn a_reply_far_past_the_byte_budget_is_refused_not_read() {
    let Some(l) = live() else {
        return;
    };
    let lbl = label("huge");
    run(&l, &format!("MATCH (x:`{lbl}`) DETACH DELETE x"));
    // a list is not cut in the statement: about 2.4 MB of JSON for one node
    run(&l, &format!("CREATE (:`{lbl}` {{big: range(1, 300000)}})"));
    let c = connect(&l);
    let e = c
        .sample_nodes(&lbl, &["big"], 10, 64, 1_000, 60_000)
        .unwrap_err();
    assert!(e.contains("too large"), "{e}");
    run(&l, &format!("MATCH (x:`{lbl}`) DETACH DELETE x"));
}
