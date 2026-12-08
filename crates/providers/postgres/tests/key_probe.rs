//! `count_present` asks a parent's key how many of a child's sampled values it holds. The values are
//! bound parameters cast to the key's own type, so the index answers; a value that cannot be cast is
//! an error (unsupported, never "missing"); `statement_timeout` bounds the time, and a spent budget is
//! unknown, never a number. Env-gated on `AIKOQL_TEST_PG_DSN` (a `dbname=` DSN for a role that may
//! create databases).

use aikoql_postgres::PostgresConnector;
use postgres::{Client, NoTls};

fn db(tag: &str, setup: &str) -> Option<String> {
    let admin = std::env::var("AIKOQL_TEST_PG_DSN")
        .ok()
        .filter(|v| !v.trim().is_empty())?;
    let name = format!("key_probe_{tag}_{}", std::process::id());
    let mut a = Client::connect(&admin, NoTls).unwrap();
    a.batch_execute(&format!("DROP DATABASE IF EXISTS {name}"))
        .unwrap();
    a.batch_execute(&format!("CREATE DATABASE {name}")).unwrap();
    let dbname = admin
        .split_whitespace()
        .find(|kv| kv.starts_with("dbname="))
        .expect("the DSN names a dbname");
    let dsn = admin.replace(dbname, &format!("dbname={name}"));
    Client::connect(&dsn, NoTls)
        .unwrap()
        .batch_execute(setup)
        .unwrap();
    Some(dsn)
}

fn tuples(vals: &[&str]) -> Vec<Vec<String>> {
    vals.iter().map(|v| vec![v.to_string()]).collect()
}

fn connect(dsn: &str) -> PostgresConnector {
    let mut c = PostgresConnector::connect_with_timeout(dsn, Some(5_000)).unwrap();
    c.read_only_session().unwrap();
    c
}

#[test]
fn each_value_is_counted_once_as_the_engine_compares_it() {
    let Some(dsn) = db(
        "compare",
        "CREATE TABLE p (id INTEGER PRIMARY KEY, code TEXT UNIQUE, at TIMESTAMPTZ UNIQUE);
         INSERT INTO p VALUES (1, 'a', '2024-01-02 03:04:05+00'), (2, 'b', NULL), (3, 'c', NULL);",
    ) else {
        return;
    };
    let mut c = connect(&dsn);
    // "01" is the integer 1, as Postgres compares it
    let got = c
        .count_present(None, "p", &["id"], &tuples(&["1", "2", "9", "01"]), 5_000)
        .unwrap();
    assert_eq!(got.found, Some(3));
    let got = c
        .count_present(None, "p", &["code"], &tuples(&["a", "A", "z"]), 5_000)
        .unwrap();
    assert_eq!(got.found, Some(1));
    // the text a sample read back is cast back to the same instant
    let got = c
        .count_present(
            None,
            "p",
            &["at"],
            &tuples(&["2024-01-02 03:04:05+00"]),
            5_000,
        )
        .unwrap();
    assert_eq!(got.found, Some(1));
}

#[test]
fn a_value_the_key_cannot_hold_is_unsupported_never_missing() {
    let Some(dsn) = db(
        "uncastable",
        "CREATE TABLE p (id INTEGER PRIMARY KEY); INSERT INTO p VALUES (1);",
    ) else {
        return;
    };
    let mut c = connect(&dsn);
    assert!(c
        .count_present(None, "p", &["id"], &tuples(&["1", "not a number"]), 5_000)
        .is_err());
    // the connection is usable afterwards
    assert_eq!(
        c.count_present(None, "p", &["id"], &tuples(&["1"]), 5_000)
            .unwrap()
            .found,
        Some(1)
    );
}

#[test]
fn a_composite_key_is_matched_column_for_column() {
    let Some(dsn) = db(
        "composite",
        "CREATE TABLE block (floor INTEGER, code INTEGER, PRIMARY KEY (floor, code));
         INSERT INTO block VALUES (1, 1), (1, 2), (2, 1);",
    ) else {
        return;
    };
    let mut c = connect(&dsn);
    let t = vec![
        vec!["1".to_string(), "2".to_string()],
        vec!["2".to_string(), "2".to_string()],
        vec!["2".to_string(), "1".to_string()],
    ];
    let got = c
        .count_present(None, "block", &["floor", "code"], &t, 5_000)
        .unwrap();
    assert_eq!(got.found, Some(2));
}

#[test]
fn values_and_names_cannot_escape_into_the_statement() {
    let Some(dsn) = db(
        "hostile",
        r#"CREATE TABLE "we""ird" ("k""ey" TEXT PRIMARY KEY);
           INSERT INTO "we""ird" VALUES ('x'), ('1); DROP TABLE "we""ird";--');"#,
    ) else {
        return;
    };
    let mut c = connect(&dsn);
    let evil = r#"1); DROP TABLE "we""ird";--"#;
    let got = c
        .count_present(
            None,
            "we\"ird",
            &["k\"ey"],
            &tuples(&[evil, "x", "' OR 1=1 --"]),
            5_000,
        )
        .unwrap();
    assert_eq!(got.found, Some(2));
    assert_eq!(
        c.count_present(None, "we\"ird", &["k\"ey"], &tuples(&["x"]), 5_000)
            .unwrap()
            .found,
        Some(1)
    );
}

#[test]
fn probe_stays_within_budget() {
    // an unindexed key column: each probed value scans the table
    let Some(dsn) = db(
        "budget",
        "CREATE TABLE p (k INTEGER);
         INSERT INTO p SELECT i FROM generate_series(1, 2000000) i;",
    ) else {
        return;
    };
    let mut c = connect(&dsn);
    let many: Vec<String> = (0..200).map(|i| format!("{}", 10_000_000 + i)).collect();
    let refs: Vec<&str> = many.iter().map(String::as_str).collect();
    let started = std::time::Instant::now();
    let got = c
        .count_present(None, "p", &["k"], &tuples(&refs), 20)
        .unwrap();
    assert_eq!(got.found, None, "a spent budget is unknown, never a count");
    assert!(
        started.elapsed() < std::time::Duration::from_millis(1_500),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(
        c.count_present(None, "p", &["k"], &tuples(&["5"]), 60_000)
            .unwrap()
            .found,
        Some(1)
    );
}

#[test]
fn an_indexed_key_reads_about_as_many_rows_as_it_is_asked_about() {
    let Some(dsn) = db(
        "indexed",
        "CREATE TABLE p (k INTEGER PRIMARY KEY);
         INSERT INTO p SELECT i FROM generate_series(1, 300000) i;
         ANALYZE p;",
    ) else {
        return;
    };
    let mut c = connect(&dsn);
    let vals: Vec<String> = (1..=100).map(|i| (i * 7).to_string()).collect();
    let refs: Vec<&str> = vals.iter().map(String::as_str).collect();
    let got = c
        .count_present(None, "p", &["k"], &tuples(&refs), 60_000)
        .unwrap();
    assert_eq!(got.found, Some(100));
    let reads = got.server_reads.expect("the server's own count");
    assert!(reads <= 1_000, "{reads} rows read for 100 lookups");
}

#[test]
fn nothing_to_ask_reads_nothing() {
    let Some(dsn) = db("empty", "CREATE TABLE p (k INTEGER PRIMARY KEY);") else {
        return;
    };
    let mut c = connect(&dsn);
    let got = c.count_present(None, "p", &["k"], &[], 5_000).unwrap();
    assert_eq!(got.found, Some(0));
    assert!(c
        .count_present(None, "p", &[], &tuples(&["1"]), 5_000)
        .is_err());
    assert!(c
        .count_present(None, "p", &["k"], &[vec!["1".into(), "2".into()]], 5_000)
        .is_err());
    assert!(c
        .count_present(None, "p", &["nope"], &tuples(&["1"]), 5_000)
        .is_err());
}
