//! Keyless tables must keep every row addressable (AIKOQL-016). Env-gated on
//! `AIKOQL_TEST_PG_DSN` (a `dbname=` DSN for a role that may create databases).

use aikoql_postgres::PostgresConnector;
use postgres::{Client, NoTls};
use std::collections::HashSet;

fn db(tag: &str, setup: &str) -> Option<String> {
    let admin = std::env::var("AIKOQL_TEST_PG_DSN")
        .ok()
        .filter(|v| !v.trim().is_empty())?;
    let name = format!("keyless_import_{tag}_{}", std::process::id());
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

#[test]
fn keyless_rows_are_not_collapsed_including_identical_rows() {
    let Some(dsn) = db(
        "dup",
        "CREATE TABLE notes (body TEXT, n INTEGER);
         INSERT INTO notes VALUES ('same', 1), ('same', 1), ('other', 2);",
    ) else {
        return;
    };
    let mut c = PostgresConnector::connect_with_timeout(&dsn, Some(5_000)).unwrap();
    c.read_only_session().unwrap();
    let schema = c.introspect_table_with("notes", false).unwrap();
    assert!(
        schema.primary_keys.is_empty(),
        "fixture table must be keyless: {:?}",
        schema.primary_keys
    );
    let (objects, cut) = c.import_table_limited(&schema, None, 100).unwrap();
    assert_eq!((objects.len(), cut), (3, false), "every row imported");
    let unique: HashSet<_> = objects.iter().map(|o| o.koid).collect();
    assert_eq!(unique.len(), 3, "no two rows share a KOID");

    // Re-importing the same rows yields the same deterministic identities.
    let (again, _) = c.import_table_limited(&schema, None, 100).unwrap();
    let unique_again: HashSet<_> = again.iter().map(|o| o.koid).collect();
    assert_eq!(unique, unique_again);
}
