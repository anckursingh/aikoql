//! `sample_rows` reads a bounded sample of a few columns: the LIMIT is in the statement (SQLite's own step
//! counter proves it), values are cut in the query, a byte budget stops the read, and identifiers cannot
//! escape their quotes.

use aikoql_sqlite::SqliteConnector;

fn db(tag: &str, setup: &str) -> String {
    let path =
        std::env::temp_dir().join(format!("sample-rows-{tag}-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let c = rusqlite::Connection::open(&path).unwrap();
    c.execute_batch(setup).unwrap();
    path.to_string_lossy().into_owned()
}

fn big(tag: &str, rows: u32) -> String {
    db(
        tag,
        &format!(
            "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT, note TEXT);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {rows})
             INSERT INTO t SELECT i, 'name ' || i, hex(randomblob(40)) FROM n;"
        ),
    )
}

#[test]
fn profile_stays_within_budget() {
    let path = big("budget", 200_000);
    let mut c = SqliteConnector::open_read_only(&path, 1_000).unwrap();
    let s = c
        .sample_rows("t", &["name", "note"], &["id"], 50, 64, 1 << 20, 60_000)
        .unwrap();
    assert_eq!(s.rows.len(), 50);
    assert!(s.ordered && s.stopped.is_none());
    // SQLite's own count of virtual-machine steps: a statement that read the whole table takes millions
    assert!(s.vm_steps < 5_000, "{} steps for 50 rows", s.vm_steps);
    assert_eq!(s.rows[0][0].as_deref(), Some("name 1"), "key order");
    assert_eq!(
        s.bytes,
        s.rows
            .iter()
            .flatten()
            .flatten()
            .map(|v| v.len() as u64)
            .sum::<u64>()
    );
    let _ = std::fs::remove_file(path);
}

#[test]
fn values_are_cut_in_the_query_and_the_byte_budget_stops_the_read() {
    let path = big("bytes", 1_000);
    let mut c = SqliteConnector::open_read_only(&path, 1_000).unwrap();
    let s = c
        .sample_rows("t", &["note"], &[], 1_000, 10, 1 << 20, 60_000)
        .unwrap();
    assert!(s
        .rows
        .iter()
        .flatten()
        .flatten()
        .all(|v| v.chars().count() <= 10));
    assert!(!s.ordered, "no key named: first rows");
    let s = c
        .sample_rows("t", &["note"], &["id"], 1_000, 80, 2_010, 60_000)
        .unwrap();
    assert_eq!(s.stopped, Some("bytes"));
    // a row that would pass the budget is not kept: the budget is never exceeded
    assert!(s.bytes <= 2_010 && s.bytes > 2_010 - 80, "{}", s.bytes);
    assert!(s.rows.len() < 1_000);
    // one row larger than the whole budget: nothing is kept
    let s = c
        .sample_rows("t", &["note"], &["id"], 1_000, 80, 79, 60_000)
        .unwrap();
    assert_eq!((s.rows.len(), s.bytes, s.stopped), (0, 0, Some("bytes")));
    let _ = std::fs::remove_file(path);
}

#[test]
fn nulls_numbers_and_blobs_come_back_as_text_or_none() {
    let path = db(
        "types",
        "CREATE TABLE v (a, b, c); INSERT INTO v VALUES (NULL, 1.5, x'00ff10'), (7, 'x', 'é漢');",
    );
    let mut c = SqliteConnector::open_read_only(&path, 1_000).unwrap();
    let s = c
        .sample_rows("v", &["a", "b", "c"], &[], 10, 64, 1 << 20, 60_000)
        .unwrap();
    assert_eq!(
        s.rows[0],
        vec![None, Some("1.5".into()), Some("00ff10".into())]
    );
    assert_eq!(
        s.rows[1],
        vec![Some("7".into()), Some("x".into()), Some("é漢".into())]
    );
    let _ = std::fs::remove_file(path);
}

#[test]
fn hostile_identifiers_stay_identifiers() {
    let path = db(
        "hostile",
        r#"CREATE TABLE "we""ird; DROP TABLE x" ("co""l`;
--" TEXT, safe TEXT); INSERT INTO "we""ird; DROP TABLE x" VALUES ('v1', 'v2');
           CREATE TABLE x (y);"#,
    );
    let mut c = SqliteConnector::open_read_only(&path, 1_000).unwrap();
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
    assert!(c.list_tables().unwrap().contains(&"x".to_string()));
    let _ = std::fs::remove_file(path);
}

#[test]
fn a_time_budget_gives_a_partial_sample_not_an_error() {
    let path = big("time", 300_000);
    let mut c = SqliteConnector::open_read_only(&path, 1_000).unwrap();
    // ordering by a column with no index makes SQLite sort the whole table first; no time is left for it
    let s = c
        .sample_rows("t", &["name"], &["note"], 10, 64, 1 << 20, 0)
        .unwrap();
    assert_eq!(s.stopped, Some("time"));
    assert!(s.rows.is_empty());
    let _ = std::fs::remove_file(path);
}

#[test]
fn a_wide_table_of_nulls_still_uses_up_the_byte_budget() {
    // every cell costs memory even when it holds nothing, so a NULL counts as a byte
    let cols: Vec<String> = (0..500).map(|i| format!("c{i}")).collect();
    let path = db(
        "nulls",
        &format!(
            "CREATE TABLE w (id INTEGER PRIMARY KEY, {});
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 2000)
             INSERT INTO w (id) SELECT i FROM n;",
            cols.join(", ")
        ),
    );
    let mut c = SqliteConnector::open_read_only(&path, 1_000).unwrap();
    let names: Vec<&str> = cols.iter().map(String::as_str).collect();
    let s = c
        .sample_rows("w", &names, &["id"], 2_000, 64, 10_000, 60_000)
        .unwrap();
    assert_eq!(s.stopped, Some("bytes"));
    assert_eq!(s.rows.len(), 20, "500 one-byte cells a row, 10000 bytes");
    assert_eq!(s.bytes, 0, "bytes counts value bytes only");
    let _ = std::fs::remove_file(path);
}
