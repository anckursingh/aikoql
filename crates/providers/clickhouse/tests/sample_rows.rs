//! `sample_rows` reads a bounded sample of a few columns from ClickHouse. Server settings bound the read:
//! time, rows scanned and result bytes all `break` into a partial result instead of failing. LIMIT and the
//! value cut are in the statement, and the server's own `read_rows` is the evidence. Env-gated on
//! `AIKOQL_TEST_CLICKHOUSE_URL` (`http://user:password@host:8123`, a user that may create databases).

use aikoql_clickhouse::ClickHouseConnector;

/// Run one admin statement against the server (the connector itself is read-only).
fn admin(url: &str, sql: &str) {
    let rest = url.strip_prefix("http://").unwrap();
    let (auth, host) = rest.split_once('@').unwrap();
    let (user, pass) = auth.split_once(':').unwrap();
    ureq::post(&format!("http://{host}/"))
        .set("X-ClickHouse-User", user)
        .set("X-ClickHouse-Key", pass)
        .send_string(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// A fresh database for one test, seeded with `setup` (statements separated by `;;`); the URL and its
/// database name, or None when no server is configured.
fn db(tag: &str, setup: &str) -> Option<(String, String)> {
    let url = std::env::var("AIKOQL_TEST_CLICKHOUSE_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())?;
    let name = format!("sample_rows_{tag}_{}", std::process::id());
    admin(&url, &format!("DROP DATABASE IF EXISTS {name}"));
    admin(&url, &format!("CREATE DATABASE {name}"));
    for stmt in setup.split(";;").filter(|s| !s.trim().is_empty()) {
        admin(&url, &stmt.replace("DB.", &format!("{name}.")));
    }
    Some((url, name))
}

fn big(tag: &str, rows: u64) -> Option<(String, String)> {
    db(
        tag,
        &format!(
            "CREATE TABLE DB.t (id UInt64, name String, note String) ENGINE = MergeTree ORDER BY id;;
             INSERT INTO DB.t SELECT number + 1, concat('name ', toString(number + 1)),
                 concat(hex(MD5(toString(number))), hex(MD5(toString(number + 1))))
             FROM numbers({rows})"
        ),
    )
}

fn connect(url: &str, db: &str) -> ClickHouseConnector {
    ClickHouseConnector::connect_with_timeout(url, db, Some(30_000)).unwrap()
}

#[test]
fn profile_stays_within_budget() {
    let Some((url, name)) = big("budget", 200_000) else {
        return;
    };
    let c = connect(&url, &name);
    let s = c
        .sample_rows("t", &["name", "note"], &["id"], 50, 64, 1 << 20, 60_000)
        .unwrap();
    assert_eq!(s.rows.len(), 50);
    assert!(s.ordered && s.stopped.is_none(), "{:?}", s.stopped);
    assert_eq!(s.rows[0][0].as_deref(), Some("name 1"), "key order");
    // the server's own read_rows: a full scan reads 200000
    let reads = s.server_reads.expect("the summary header");
    assert!(reads < 50_000, "{reads} rows read for 50");
    let first = c
        .sample_rows("t", &["name"], &[], 50, 64, 1 << 20, 60_000)
        .unwrap();
    assert!(!first.ordered && first.rows.len() == 50);
    assert!(first.server_reads.unwrap() < 50_000);
    admin(&url, &format!("DROP DATABASE {name}"));
}

#[test]
fn values_are_cut_in_the_query_and_the_byte_budget_stops_the_read() {
    let Some((url, name)) = db(
        "bytes",
        "CREATE TABLE DB.t (id UInt64, note String) ENGINE = MergeTree ORDER BY id;;
         INSERT INTO DB.t SELECT number, concat('é漢', repeat('x', 80)) FROM numbers(5000)",
    ) else {
        return;
    };
    let c = connect(&url, &name);
    let s = c
        .sample_rows("t", &["note"], &[], 1_000, 10, 1 << 20, 60_000)
        .unwrap();
    // cut by characters, so a multi-byte character is never split
    assert!(s
        .rows
        .iter()
        .flatten()
        .flatten()
        .all(|v| v.chars().count() <= 10 && v.starts_with("é漢")));
    let s = c
        .sample_rows("t", &["note"], &["id"], 5_000, 64, 2_000, 60_000)
        .unwrap();
    assert_eq!(s.stopped, Some("bytes"));
    // a row that would pass the budget is not kept: the budget is never exceeded
    assert!(s.bytes <= 2_000 && s.bytes > 2_000 - 70, "{}", s.bytes);
    // one row larger than the whole budget: nothing is kept
    let s = c
        .sample_rows("t", &["note"], &["id"], 5_000, 64, 66, 60_000)
        .unwrap();
    assert_eq!((s.rows.len(), s.bytes, s.stopped), (0, 0, Some("bytes")));
    admin(&url, &format!("DROP DATABASE {name}"));
}

#[test]
fn bytes_that_are_not_utf8_come_back_as_hex_never_replaced() {
    let Some((url, name)) = db(
        "utf8",
        "CREATE TABLE DB.b (id UInt64, s String) ENGINE = MergeTree ORDER BY id;;
         INSERT INTO DB.b VALUES (1, unhex('FFFE00C3')), (2, 'é漢'), (3, unhex(repeat('80', 100)))",
    ) else {
        return;
    };
    let c = connect(&url, &name);
    let s = c
        .sample_rows("b", &["s"], &["id"], 10, 10, 1 << 20, 60_000)
        .unwrap();
    // written as Postgres writes bytea, cut to the same 10 characters; a valid string is left alone
    let got: Vec<Option<String>> = s.rows.into_iter().map(|r| r[0].clone()).collect();
    assert_eq!(
        got,
        vec![
            Some("\\xfffe00c3".into()),
            Some("é漢".into()),
            Some("\\x80808080".into())
        ]
    );
    admin(&url, &format!("DROP DATABASE {name}"));
}

#[test]
fn nulls_numbers_and_times_come_back_as_text_or_none() {
    let Some((url, name)) = db(
        "types",
        "CREATE TABLE DB.v (a Nullable(Int32), b Float64, c DateTime('UTC'), d Array(UInt8), e String)
             ENGINE = MergeTree ORDER BY tuple();;
         INSERT INTO DB.v VALUES (NULL, 1.5, '2026-01-02 03:04:05', [1, 2], 'é漢')",
    ) else {
        return;
    };
    let c = connect(&url, &name);
    let s = c
        .sample_rows(
            "v",
            &["a", "b", "c", "d", "e"],
            &[],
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
            Some("2026-01-02 03:04:05".into()),
            Some("[1,2]".into()),
            Some("é漢".into())
        ]
    );
    admin(&url, &format!("DROP DATABASE {name}"));
}

#[test]
fn hostile_identifiers_stay_identifiers() {
    let Some((url, name)) = db(
        "hostile",
        "CREATE TABLE DB.`we\"ird; DROP TABLE x` (`co\"l``;\n--` String, safe String)
             ENGINE = MergeTree ORDER BY safe;;
         INSERT INTO DB.`we\"ird; DROP TABLE x` VALUES ('v1', 'v2');;
         CREATE TABLE DB.x (y UInt8) ENGINE = MergeTree ORDER BY y",
    ) else {
        return;
    };
    let c = connect(&url, &name);
    let s = c
        .sample_rows(
            "we\"ird; DROP TABLE x",
            &["co\"l`;\n--", "safe"],
            &["safe"],
            5,
            64,
            1 << 20,
            60_000,
        )
        .unwrap();
    assert_eq!(
        s.rows,
        vec![vec![Some("v1".to_string()), Some("v2".to_string())]]
    );
    assert!(c
        .sample_rows("no_such", &["a"], &[], 5, 64, 1 << 20, 60_000)
        .is_err());
    let tables = c.introspect_all(10).unwrap();
    assert!(tables.iter().any(|t| t.name == "x"));
    admin(&url, &format!("DROP DATABASE {name}"));
}

#[test]
fn a_time_budget_gives_a_partial_sample_not_an_error() {
    let Some((url, name)) = big("time", 3_000_000) else {
        return;
    };
    let c = connect(&url, &name);
    // ordering by a column outside the sorting key sorts what was read; 1 ms is not enough
    let s = c
        .sample_rows("t", &["name"], &["note"], 10, 64, 1 << 20, 1)
        .unwrap();
    assert_eq!(s.stopped, Some("time"));
    // the server broke off its own scan: it did not read the whole table and sort it
    let reads = s.server_reads.expect("the summary header");
    assert!(reads < 3_000_000, "{reads} rows read");
    admin(&url, &format!("DROP DATABASE {name}"));
}

#[test]
fn only_stored_tables_are_sampled() {
    let Some((url, name)) = db(
        "stored",
        "CREATE TABLE DB.t (v String) ENGINE = MergeTree ORDER BY v;;
         INSERT INTO DB.t VALUES ('x');;
         CREATE TABLE DB.mem (v String) ENGINE = Memory;;
         INSERT INTO DB.mem VALUES ('x');;
         CREATE TABLE DB.nothing (v String) ENGINE = Null;;
         CREATE TABLE DB.remote (v String) ENGINE = URL('http://127.0.0.1:9/never', CSV);;
         CREATE VIEW DB.view AS SELECT v FROM DB.t",
    ) else {
        return;
    };
    let c = connect(&url, &name);
    // an integration engine calls out to another system; a view runs a query of its own
    for refused in ["nothing", "remote", "view"] {
        let e = c
            .sample_rows(refused, &["v"], &[], 5, 64, 1 << 20, 60_000)
            .unwrap_err();
        assert!(e.contains("not a stored table"), "{refused}: {e}");
    }
    for stored in ["t", "mem"] {
        let s = c
            .sample_rows(stored, &["v"], &[], 5, 64, 1 << 20, 60_000)
            .unwrap();
        assert_eq!(s.rows, vec![vec![Some("x".to_string())]], "{stored}");
    }
    admin(&url, &format!("DROP DATABASE {name}"));
}
