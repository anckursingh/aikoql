//! `count_present` asks the parent's key how many of a child's sampled values it holds. The values are
//! bound parameters and SQLite compares them as it compares the columns, the time budget stops the
//! statement, and a spent budget is "unknown", never a number.

use aikoql_sqlite::SqliteConnector;

fn db(tag: &str, setup: &str) -> String {
    let path = std::env::temp_dir().join(format!("key-probe-{tag}-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let c = rusqlite::Connection::open(&path).unwrap();
    c.execute_batch(setup).unwrap();
    path.to_string_lossy().into_owned()
}

fn tuples(vals: &[&str]) -> Vec<Vec<String>> {
    vals.iter().map(|v| vec![v.to_string()]).collect()
}

#[test]
fn each_value_is_counted_once_as_the_engine_compares_it() {
    let path = db(
        "compare",
        "CREATE TABLE p (id INTEGER PRIMARY KEY, code TEXT);
         INSERT INTO p VALUES (1, 'a'), (2, 'b'), (3, 'c');",
    );
    let mut c = SqliteConnector::open_read_only(&path, 1_000).unwrap();
    // "1.0" is the real 1.0 a REAL child column reads as; SQLite finds it under the integer key 1
    let got = c
        .count_present("p", &["id"], &tuples(&["1", "2", "9", "1.0"]), 5_000)
        .unwrap();
    assert_eq!(got.found, Some(3));
    let got = c
        .count_present("p", &["code"], &tuples(&["a", "A", "z"]), 5_000)
        .unwrap();
    assert_eq!(got.found, Some(1));
}

#[test]
fn a_composite_key_is_matched_column_for_column() {
    let path = db(
        "composite",
        "CREATE TABLE block (floor INTEGER, code INTEGER, PRIMARY KEY (floor, code));
         INSERT INTO block VALUES (1, 1), (1, 2), (2, 1);",
    );
    let mut c = SqliteConnector::open_read_only(&path, 1_000).unwrap();
    let t = vec![
        vec!["1".to_string(), "2".to_string()],
        vec!["2".to_string(), "2".to_string()],
        vec!["2".to_string(), "1".to_string()],
    ];
    let got = c
        .count_present("block", &["floor", "code"], &t, 5_000)
        .unwrap();
    assert_eq!(got.found, Some(2));
}

#[test]
fn values_and_names_cannot_escape_into_the_statement() {
    let path = db(
        "hostile",
        r#"CREATE TABLE "we""ird" ("k""ey" TEXT PRIMARY KEY);
           INSERT INTO "we""ird" VALUES ('x'), ('1); DROP TABLE "we""ird";--');"#,
    );
    let mut c = SqliteConnector::open_read_only(&path, 1_000).unwrap();
    let evil = r#"1); DROP TABLE "we""ird";--"#;
    let got = c
        .count_present(
            "we\"ird",
            &["k\"ey"],
            &tuples(&[evil, "x", "' OR 1=1 --"]),
            5_000,
        )
        .unwrap();
    // the stored hostile key and "x" are found as plain values; the always-true text is just text
    assert_eq!(got.found, Some(2));
    // still there
    assert_eq!(
        c.count_present("we\"ird", &["k\"ey"], &tuples(&["x"]), 5_000)
            .unwrap()
            .found,
        Some(1)
    );
}

#[test]
fn probe_stays_within_budget() {
    // an unindexed key column: each probed value scans the table
    let path = db(
        "budget",
        "CREATE TABLE p (k INTEGER);
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 300000)
         INSERT INTO p SELECT i FROM n;",
    );
    let mut c = SqliteConnector::open_read_only(&path, 1_000).unwrap();
    let many: Vec<String> = (0..200).map(|i| format!("{}", 1_000_000 + i)).collect();
    let refs: Vec<&str> = many.iter().map(String::as_str).collect();
    let started = std::time::Instant::now();
    let got = c.count_present("p", &["k"], &tuples(&refs), 20).unwrap();
    assert_eq!(got.found, None, "a spent budget is unknown, never a count");
    assert!(
        started.elapsed() < std::time::Duration::from_millis(1_500),
        "{:?}",
        started.elapsed()
    );
    // the connection is usable afterwards, with no handler left behind
    assert_eq!(
        c.count_present("p", &["k"], &tuples(&["5"]), 60_000)
            .unwrap()
            .found,
        Some(1)
    );
}

#[test]
fn an_indexed_key_reads_about_as_many_rows_as_it_is_asked_about() {
    let path = db(
        "indexed",
        "CREATE TABLE p (k INTEGER PRIMARY KEY);
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 300000)
         INSERT INTO p SELECT i FROM n;",
    );
    let mut c = SqliteConnector::open_read_only(&path, 1_000).unwrap();
    let vals: Vec<String> = (1..=100).map(|i| (i * 7).to_string()).collect();
    let refs: Vec<&str> = vals.iter().map(String::as_str).collect();
    let got = c
        .count_present("p", &["k"], &tuples(&refs), 60_000)
        .unwrap();
    assert_eq!(got.found, Some(100));
    assert!(
        got.vm_steps < 20_000,
        "{} steps for 100 lookups",
        got.vm_steps
    );
}

#[test]
fn nothing_to_ask_reads_nothing() {
    let path = db("empty", "CREATE TABLE p (k INTEGER PRIMARY KEY);");
    let mut c = SqliteConnector::open_read_only(&path, 1_000).unwrap();
    let got = c.count_present("p", &["k"], &[], 5_000).unwrap();
    assert_eq!((got.found, got.vm_steps), (Some(0), 0));
    assert!(c.count_present("p", &[], &tuples(&["1"]), 5_000).is_err());
    assert!(c
        .count_present("p", &["k"], &[vec!["1".into(), "2".into()]], 5_000)
        .is_err());
}

#[test]
fn more_values_than_one_statement_may_bind_are_all_counted() {
    // four key columns x 10 000 tuples = 40 000 values, past SQLite's limit for one statement
    let path = db(
        "many",
        "CREATE TABLE p (a INTEGER, b INTEGER, c INTEGER, d INTEGER, PRIMARY KEY (a, b, c, d));
         WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 9999)
         INSERT INTO p SELECT i, i + 1, i + 2, i + 3 FROM n;",
    );
    let mut c = SqliteConnector::open_read_only(&path, 1_000).unwrap();
    let mut t: Vec<Vec<String>> = (0..10_000u64)
        .map(|i| (0..4).map(|k| (i + k).to_string()).collect())
        .collect();
    t.push(vec!["-1".into(), "0".into(), "1".into(), "2".into()]);
    let got = c
        .count_present("p", &["a", "b", "c", "d"], &t, 60_000)
        .unwrap();
    assert_eq!(got.found, Some(10_000));
}

#[test]
fn observed_key_proof_rejects_nulls_and_duplicates() {
    let path = db("unique", "CREATE TABLE p (k INTEGER, d INTEGER, n INTEGER); INSERT INTO p VALUES (1, 8, 1), (2, 8, NULL), (3, 9, 3);");
    let mut c = SqliteConnector::open_read_only(&path, 1000).unwrap();
    assert_eq!(c.column_is_unique("p", "k", 1000).unwrap(), Some(true));
    assert_eq!(c.column_is_unique("p", "d", 1000).unwrap(), Some(false));
    assert_eq!(c.column_is_unique("p", "n", 1000).unwrap(), Some(false));
    assert_eq!(c.column_is_unique("p", "k", 0).unwrap(), None);
}

#[test]
fn full_reference_counts_deduplicate_child_values_and_ignore_nulls() {
    let path = db("full-relationship", "CREATE TABLE p (k INTEGER); CREATE TABLE c (r INTEGER); INSERT INTO p VALUES (1), (2); INSERT INTO c VALUES (1), (1), (2), (3), (NULL);");
    let mut c = SqliteConnector::open_read_only(&path, 1000).unwrap();
    assert_eq!(
        c.relationship_counts("c", "r", "p", "k", 1000).unwrap(),
        Some((3, 2))
    );
    assert_eq!(c.relationship_counts("c", "r", "p", "k", 0).unwrap(), None);
}
