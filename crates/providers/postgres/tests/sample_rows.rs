//! `sample_rows` reads a bounded sample of a few columns from Postgres: LIMIT and the value cut are in the
//! statement, a cursor fetches in batches so the byte budget stops the server too, `statement_timeout`
//! bounds the time, and identifiers cannot escape their quotes. Env-gated on `AIKOQL_TEST_PG_DSN`
//! (a `dbname=` DSN for a role that may create databases).

use aikoql_postgres::PostgresConnector;
use postgres::{Client, NoTls};

/// A fresh database for one test, seeded with `setup`; its DSN, or None when no server is configured.
fn db(tag: &str, setup: &str) -> Option<String> {
    let admin = std::env::var("AIKOQL_TEST_PG_DSN")
        .ok()
        .filter(|v| !v.trim().is_empty())?;
    let name = format!("sample_rows_{tag}_{}", std::process::id());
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

fn big(tag: &str, rows: u32) -> Option<String> {
    db(
        tag,
        &format!(
            "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT, note TEXT);
             INSERT INTO t SELECT i, 'name ' || i, md5(i::text) || md5((i + 1)::text)
             FROM generate_series(1, {rows}) i;
             ANALYZE t;"
        ),
    )
}

fn connect(dsn: &str) -> PostgresConnector {
    let mut c = PostgresConnector::connect_with_timeout(dsn, Some(30_000)).unwrap();
    c.read_only_session().unwrap();
    c
}

#[test]
fn profile_stays_within_budget() {
    let Some(dsn) = big("budget", 200_000) else {
        return;
    };
    let mut c = connect(&dsn);
    let s = c
        .sample_rows(
            None,
            "t",
            &["name", "note"],
            &["id"],
            50,
            64,
            1 << 20,
            60_000,
        )
        .unwrap();
    assert_eq!(s.rows.len(), 50);
    assert!(s.ordered && s.stopped.is_none());
    assert_eq!(s.rows[0][0].as_deref(), Some("name 1"), "key order");
    // the server's own count of tuples this statement read: a full scan reads 200000
    let reads = s.server_reads.expect("counted inside the transaction");
    assert!(reads < 5_000, "{reads} tuples read for 50 rows");
    let first = c
        .sample_rows(None, "t", &["name"], &[], 50, 64, 1 << 20, 60_000)
        .unwrap();
    assert!(!first.ordered && first.rows.len() == 50);
    assert!(first.server_reads.unwrap() < 5_000);
}

#[test]
fn values_are_cut_in_the_query_and_the_byte_budget_stops_the_read() {
    let Some(dsn) = big("bytes", 5_000) else {
        return;
    };
    let mut c = connect(&dsn);
    let s = c
        .sample_rows(None, "t", &["note"], &[], 1_000, 10, 1 << 20, 60_000)
        .unwrap();
    assert!(s
        .rows
        .iter()
        .flatten()
        .flatten()
        .all(|v| v.chars().count() <= 10));
    let s = c
        .sample_rows(None, "t", &["note"], &["id"], 5_000, 64, 2_000, 60_000)
        .unwrap();
    assert_eq!(s.stopped, Some("bytes"));
    // a row that would pass the budget is not kept: the budget is never exceeded
    assert!(s.bytes <= 2_000 && s.bytes > 2_000 - 64, "{}", s.bytes);
    // the cursor fetches in small batches: the server stopped near the budget, not at the limit
    assert!(
        s.server_reads.unwrap() < 1_000,
        "{:?} tuples read",
        s.server_reads
    );
    // one row larger than the whole budget: nothing is kept
    let s = c
        .sample_rows(None, "t", &["note"], &["id"], 5_000, 64, 63, 60_000)
        .unwrap();
    assert_eq!((s.rows.len(), s.bytes, s.stopped), (0, 0, Some("bytes")));
}

#[test]
fn nulls_numbers_bytes_and_times_come_back_as_text_or_none() {
    let Some(dsn) = db(
        "types",
        "CREATE TABLE v (a INT, b NUMERIC, c BYTEA, d TIMESTAMPTZ, e TEXT);
         INSERT INTO v VALUES (NULL, 1.5, '\\x00ff10', '2026-01-02 03:04:05+05', 'é漢');",
    ) else {
        return;
    };
    let mut c = connect(&dsn);
    let s = c
        .sample_rows(
            None,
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
            Some("\\x00ff10".into()),
            Some("2026-01-01 22:04:05+00".into()),
            Some("é漢".into())
        ],
        "times in UTC whatever the server's zone"
    );
}

#[test]
fn hostile_identifiers_and_schemas_stay_identifiers() {
    let Some(dsn) = db(
        "hostile",
        r#"CREATE TABLE "we""ird; DROP TABLE x" ("co""l`;
--" TEXT, safe TEXT); INSERT INTO "we""ird; DROP TABLE x" VALUES ('v1', 'v2');
           CREATE TABLE x (y INT);
           CREATE SCHEMA hr; CREATE TABLE hr.staff (id INT PRIMARY KEY, name TEXT);
           INSERT INTO hr.staff VALUES (1, 'ann');"#,
    ) else {
        return;
    };
    let mut c = connect(&dsn);
    let s = c
        .sample_rows(
            None,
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
    let staff = c
        .sample_rows(
            Some("hr"),
            "staff",
            &["name"],
            &["id"],
            5,
            64,
            1 << 20,
            60_000,
        )
        .unwrap();
    assert_eq!(staff.rows, vec![vec![Some("ann".to_string())]]);
    assert!(c
        .sample_rows(None, "no_such", &["a"], &[], 5, 64, 1 << 20, 60_000)
        .is_err());
    // the connector still works after a failed sample, and nothing was dropped
    assert!(c.list_tables().unwrap().contains(&"x".to_string()));
}

#[test]
fn a_time_budget_gives_a_partial_sample_not_an_error() {
    let Some(dsn) = big("time", 300_000) else {
        return;
    };
    let mut c = connect(&dsn);
    // ordering by a column with no index sorts the whole table first; 1 ms is not enough for it
    let s = c
        .sample_rows(None, "t", &["name"], &["note"], 10, 64, 1 << 20, 1)
        .unwrap();
    assert_eq!(s.stopped, Some("time"));
    assert!(s.rows.is_empty());
    assert!(c.list_tables().is_ok(), "the session is usable afterwards");
}

#[test]
fn a_time_budget_spent_before_the_read_is_still_a_time_stop() {
    let Some(dsn) = db(
        "locked",
        "CREATE TABLE t (id INT PRIMARY KEY, v TEXT); INSERT INTO t VALUES (1, 'x');",
    ) else {
        return;
    };
    // another session holds the table: planning the read waits on its lock until the budget runs out
    let mut holder = Client::connect(&dsn, NoTls).unwrap();
    let mut lock = holder.transaction().unwrap();
    lock.batch_execute("LOCK TABLE t IN ACCESS EXCLUSIVE MODE")
        .unwrap();
    let mut c = connect(&dsn);
    let s = c
        .sample_rows(None, "t", &["v"], &["id"], 10, 64, 1 << 20, 200)
        .expect("a budget that ran out is a partial sample, not an error");
    assert_eq!(s.stopped, Some("time"));
    assert!(s.rows.is_empty());
    lock.rollback().unwrap();
    assert!(c.list_tables().is_ok(), "the session is usable afterwards");
}

#[test]
fn time_spent_waiting_on_a_lock_comes_out_of_the_read_budget() {
    // each row's text form costs ~10 ms to build: the read alone runs past the budget
    let Some(dsn) = db(
        "deadline",
        "CREATE TABLE t (id INT PRIMARY KEY, a INT[]);
         INSERT INTO t SELECT i, array(SELECT generate_series(1, 500000)) FROM generate_series(1, 60) i;",
    ) else {
        return;
    };
    let mut holder = Client::connect(&dsn, NoTls).unwrap();
    let mut lock = holder.transaction().unwrap();
    lock.batch_execute("LOCK TABLE t IN ACCESS EXCLUSIVE MODE")
        .unwrap();
    let mut c = connect(&dsn);
    let budget = 600u64;
    let started = std::time::Instant::now();
    let s = std::thread::scope(|scope| {
        let read = scope.spawn(|| {
            c.sample_rows(None, "t", &["a"], &["id"], 60, 64, 1 << 20, budget)
                .unwrap()
        });
        // the lock is let go two thirds into the budget: the read gets only what is left
        std::thread::sleep(std::time::Duration::from_millis(budget * 2 / 3));
        lock.rollback().unwrap();
        read.join().unwrap()
    });
    let took = started.elapsed().as_millis() as u64;
    assert_eq!(s.stopped, Some("time"));
    assert!(took < budget * 4 / 3, "{took} ms for a {budget} ms budget");
}

#[test]
fn only_stored_tables_are_sampled() {
    let Some(dsn) = db(
        "stored",
        "CREATE TABLE t (id INT PRIMARY KEY, v TEXT); INSERT INTO t VALUES (1, 'x');
         CREATE VIEW v AS SELECT id, v FROM t;
         CREATE MATERIALIZED VIEW m AS SELECT id, v FROM t;",
    ) else {
        return;
    };
    let mut c = connect(&dsn);
    // a view runs a query of its own (a foreign table calls another server): neither is a harmless read
    let e = c
        .sample_rows(None, "v", &["v"], &[], 5, 64, 1 << 20, 60_000)
        .unwrap_err();
    assert!(e.contains("not a stored table"), "{e}");
    for stored in ["t", "m"] {
        let s = c
            .sample_rows(None, stored, &["v"], &[], 5, 64, 1 << 20, 60_000)
            .unwrap();
        assert_eq!(s.rows, vec![vec![Some("x".to_string())]], "{stored}");
    }
}
