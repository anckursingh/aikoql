//! `count_present` asks a parent's key how many of a child's sampled values it holds. Each value is a
//! query parameter cast to the key column's own type, so the primary index answers; a value the type
//! cannot hold, or two that cast to one value, fail the probe (unsupported, never "missing"). The time
//! limit throws instead of breaking, so a spent budget is unknown, never a partial count. Env-gated on
//! `AIKOQL_TEST_CLICKHOUSE_URL` (`http://user:password@host:8123`, a user that may create databases).

use aikoql_clickhouse::ClickHouseConnector;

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

fn db(tag: &str, setup: &str) -> Option<(String, String)> {
    let url = std::env::var("AIKOQL_TEST_CLICKHOUSE_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())?;
    let name = format!("key_probe_{tag}_{}", std::process::id());
    admin(&url, &format!("DROP DATABASE IF EXISTS {name}"));
    admin(&url, &format!("CREATE DATABASE {name}"));
    for stmt in setup.split(";;").filter(|s| !s.trim().is_empty()) {
        admin(&url, &stmt.replace("DB.", &format!("{name}.")));
    }
    Some((url, name))
}

fn connect(url: &str, db: &str) -> ClickHouseConnector {
    ClickHouseConnector::connect_with_timeout(url, db, Some(30_000)).unwrap()
}

fn tuples(vals: &[&str]) -> Vec<Vec<String>> {
    vals.iter().map(|v| vec![v.to_string()]).collect()
}

#[test]
fn each_value_is_counted_once_as_the_engine_compares_it() {
    let Some((url, name)) = db(
        "compare",
        "CREATE TABLE DB.p (id UInt64, code String) ENGINE = MergeTree ORDER BY id;;
         INSERT INTO DB.p VALUES (1, 'a'), (2, 'b'), (3, 'c')",
    ) else {
        return;
    };
    let c = connect(&url, &name);
    let got = c
        .count_present("p", &["id"], &tuples(&["1", "2", "9"]), 5_000)
        .unwrap();
    assert_eq!(got.found, Some(2));
    let got = c
        .count_present("p", &["code"], &tuples(&["a", "A", "z"]), 5_000)
        .unwrap();
    assert_eq!(got.found, Some(1));
}

#[test]
fn a_value_the_key_cannot_hold_is_unsupported_never_missing() {
    let Some((url, name)) = db(
        "uncastable",
        "CREATE TABLE DB.p (id UInt64) ENGINE = MergeTree ORDER BY id;;
         INSERT INTO DB.p VALUES (1)",
    ) else {
        return;
    };
    let c = connect(&url, &name);
    assert!(c
        .count_present("p", &["id"], &tuples(&["1", "not a number"]), 5_000)
        .is_err());
    // two texts of one value would be counted once: the probe cannot say how many were found
    assert!(c
        .count_present("p", &["id"], &tuples(&["1", "01"]), 5_000)
        .is_err());
    assert_eq!(
        c.count_present("p", &["id"], &tuples(&["1"]), 5_000)
            .unwrap()
            .found,
        Some(1)
    );
}

#[test]
fn a_composite_key_is_matched_column_for_column() {
    let Some((url, name)) = db(
        "composite",
        "CREATE TABLE DB.block (floor UInt32, code UInt32) ENGINE = MergeTree ORDER BY (floor, code);;
         INSERT INTO DB.block VALUES (1, 1), (1, 2), (2, 1)",
    ) else {
        return;
    };
    let c = connect(&url, &name);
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
    let Some((url, name)) = db(
        "hostile",
        "CREATE TABLE DB.`we``ird` (`k``ey` String) ENGINE = MergeTree ORDER BY `k``ey`;;
         INSERT INTO DB.`we``ird` VALUES ('x'), ('1\\'); DROP TABLE x;--')",
    ) else {
        return;
    };
    let c = connect(&url, &name);
    let evil = "1'); DROP TABLE x;--";
    let got = c
        .count_present(
            "we`ird",
            &["k`ey"],
            &tuples(&[evil, "x", "' OR 1=1 --", "}{p0:String}"]),
            5_000,
        )
        .unwrap();
    assert_eq!(got.found, Some(2));
}

#[test]
fn backslashes_and_control_characters_reach_the_server_as_they_are() {
    let Some((url, name)) = db(
        "escapes",
        "CREATE TABLE DB.p (k String) ENGINE = MergeTree ORDER BY k;;
         INSERT INTO DB.p VALUES ('a\\\\b'), ('x\\ty'), ('ends\\\\'), ('two\\nlines'), ('cr\\rx')",
    ) else {
        return;
    };
    let c = connect(&url, &name);
    let asked = tuples(&["a\\b", "x\ty", "ends\\", "two\nlines", "cr\rx", "a\\\\b"]);
    let got = c.count_present("p", &["k"], &asked, 5_000).unwrap();
    assert_eq!(got.found, Some(5), "{asked:?}");
}

#[test]
fn probe_stays_within_budget() {
    // an unordered table: each probe scans every row
    let Some((url, name)) = db(
        "budget",
        "CREATE TABLE DB.p (k UInt64) ENGINE = MergeTree ORDER BY tuple();;
         INSERT INTO DB.p SELECT number FROM numbers(100000000)",
    ) else {
        return;
    };
    let c = connect(&url, &name);
    let many: Vec<String> = (0..200).map(|i| format!("{}", 1_000_000_000 + i)).collect();
    let refs: Vec<&str> = many.iter().map(String::as_str).collect();
    let started = std::time::Instant::now();
    let got = c.count_present("p", &["k"], &tuples(&refs), 5).unwrap();
    assert_eq!(got.found, None, "a spent budget is unknown, never a count");
    assert!(
        started.elapsed() < std::time::Duration::from_millis(3_000),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn an_indexed_key_reads_about_as_many_granules_as_it_is_asked_about() {
    let Some((url, name)) = db(
        "indexed",
        "CREATE TABLE DB.p (k UInt64) ENGINE = MergeTree ORDER BY k;;
         INSERT INTO DB.p SELECT number + 1 FROM numbers(5000000);;
         OPTIMIZE TABLE DB.p FINAL",
    ) else {
        return;
    };
    let c = connect(&url, &name);
    let vals: Vec<String> = (1..=20).map(|i| (i * 7).to_string()).collect();
    let refs: Vec<&str> = vals.iter().map(String::as_str).collect();
    let got = c
        .count_present("p", &["k"], &tuples(&refs), 60_000)
        .unwrap();
    assert_eq!(got.found, Some(20));
    let reads = got.server_reads.expect("the server's own count");
    assert!(reads <= 100_000, "{reads} rows read for 20 lookups");
}

#[test]
fn nothing_to_ask_reads_nothing() {
    let Some((url, name)) = db(
        "empty",
        "CREATE TABLE DB.p (k UInt64) ENGINE = MergeTree ORDER BY k",
    ) else {
        return;
    };
    let c = connect(&url, &name);
    let got = c.count_present("p", &["k"], &[], 5_000).unwrap();
    assert_eq!(got.found, Some(0));
    assert!(c.count_present("p", &[], &tuples(&["1"]), 5_000).is_err());
    assert!(c
        .count_present("p", &["k"], &[vec!["1".into(), "2".into()]], 5_000)
        .is_err());
    assert!(c
        .count_present("p", &["nope"], &tuples(&["1"]), 5_000)
        .is_err());
}
