//! Class queries under real conditions: two SQLite sources on disk that name one customer
//! differently (one has a column whose name another column's canonical name takes), ten thousand
//! imported rows in an on-disk store, a restart, and the class renamed part way through. Times are
//! printed for the record; the assertions are about answers, never about how long they took.

use crate::semantic_query::Mode;
use crate::sources::import::tool_sources_import;
use crate::sources::service::tool_sources_discover;
use crate::sources::testkit::{conn, make, sqlite_source, tmp_db};
use crate::{Kernel, Subject};
use serde_json::{json, Value as J};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

const PER_SOURCE: usize = 5_000;

fn open(path: &Path) -> Kernel {
    let engine =
        Arc::new(aikoql_storage_v2::AikoqlStorageEngineV2::open(path).expect("open store"));
    Kernel::open(engine, Arc::new(crate::SystemClock), 0).expect("open kernel")
}

fn admin() -> Subject {
    Subject::with_roles("admin", &["admin"])
}

/// A SQLite file with `table`'s rows, one per `row(i)` of values.
fn source_db(tag: &str, create: &str, table: &str, row: impl Fn(usize) -> String) -> String {
    let p = tmp_db(tag);
    let mut sql = format!("{create}; BEGIN;");
    for i in 0..PER_SOURCE {
        sql.push_str(&format!("INSERT INTO {table} VALUES ({});", row(i)));
    }
    sql.push_str("COMMIT;");
    make(&p, &sql);
    conn(&p)
}

fn definition(class: &str, terms: J) -> J {
    json!({
        "namespace": "global", "version": "1",
        "classes": [{"name": class, "properties": ["key", "email", "name"]}],
        "property_defs": [
            {"name": "key", "type": "Int"},
            {"name": "email", "type": "Text"},
            {"name": "name", "type": "Text"},
        ],
        "terms": terms,
        "mappings": [
            {"source": "crm", "physical_type": "crm:customers", "class": class,
             "property_map": {"id": "key", "email_address": "email", "full_name": "name"}},
            // `email` is an old column the shop no longer fills; `mail` carries the address
            {"source": "shop", "physical_type": "shop:clients", "class": class,
             "property_map": {"client_no": "key", "mail": "email", "name": "name"}},
        ],
    })
}

fn save(k: &Kernel, def: J) -> J {
    let mut args = json!({"subject": "admin", "roles": ["admin"], "definition": def});
    if let Some((ko, _)) = crate::http::active_ontology_for(k, None) {
        args["expected_version"] = json!(ko.version);
    }
    crate::tools::tool_save_ontology(k, &args).expect("save ontology")
}

fn query(k: &Kernel, q: &str, mode: Mode) -> J {
    let started = Instant::now();
    let empty = crate::OntologyRegistry::empty();
    let body = crate::http::aikoql_endpoint(k, q, &admin(), None, &empty, mode)
        .unwrap_or_else(|e| panic!("{q}: {e}"));
    println!("{q} ({mode:?}): {:?}", started.elapsed());
    serde_json::from_str(&body).unwrap()
}

fn results(reply: &J) -> &Vec<J> {
    reply["results"]
        .as_array()
        .unwrap_or_else(|| panic!("no results: {reply}"))
}

/// What a class query answers, by row: (type, properties, shadowed), sorted, without ids or the
/// class (which a rename changes).
fn answer(reply: &J) -> Vec<String> {
    let mut rows: Vec<String> = results(reply)
        .iter()
        .map(|r| json!([r["type_name"], r["source"], r["properties"], r["shadowed"]]).to_string())
        .collect();
    rows.sort();
    rows
}

/// Every answer a reader of the class depends on.
fn answers(k: &Kernel, class: &str) -> Vec<Vec<String>> {
    [
        format!("MATCH {class} RETURN *"),
        format!("MATCH {class} WHERE email == \"c42@crm.test\" RETURN *"),
        format!("MATCH {class} WHERE email == \"s42@shop.test\" RETURN *"),
        format!("MATCH {class} ORDER BY name LIMIT 5 RETURN *"),
    ]
    .iter()
    .map(|q| answer(&query(k, q, Mode::Semantic)))
    .collect()
}

#[test]
fn two_sources_ten_thousand_rows_a_restart_and_a_rename() {
    let _serial = crate::http::ontology_serial();
    let crm = source_db(
        "rw-crm",
        "CREATE TABLE customers (id INTEGER PRIMARY KEY, email_address TEXT, full_name TEXT)",
        "customers",
        |i| format!("{i}, 'c{i}@crm.test', 'crm {i:05}'"),
    );
    let shop = source_db(
        "rw-shop",
        "CREATE TABLE clients (client_no INTEGER PRIMARY KEY, mail TEXT, name TEXT, email TEXT)",
        "clients",
        |i| format!("{i}, 's{i}@shop.test', 'shop {i:05}', 'stale{i}@old.test'"),
    );
    let store = std::env::temp_dir().join(format!("aikoql-semantic-rw-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&store);
    let sources = vec![sqlite_source("crm", None), sqlite_source("shop", None)];
    let connections = vec![("crm".to_string(), crm), ("shop".to_string(), shop)];
    let before = crate::sources::with_test_sources(sources, connections, || {
        let k = open(&store);
        let started = Instant::now();
        for (source, table) in [("crm", "customers"), ("shop", "clients")] {
            tool_sources_discover(&k, &json!({"source": source}), "x").unwrap();
            let r = tool_sources_import(&k, &json!({"source": source, "containers": [table]}), "x")
                .unwrap();
            assert_eq!(r["imported"][table], PER_SOURCE, "{r}");
        }
        println!("import of {} rows: {:?}", 2 * PER_SOURCE, started.elapsed());
        save(&k, definition("Customer", json!([])));
        let all = query(&k, "MATCH Customer RETURN *", Mode::Semantic);
        let rows = results(&all);
        assert_eq!(rows.len(), 2 * PER_SOURCE);
        for r in rows {
            let p = &r["properties"];
            assert!(
                p["email"].is_string() && p["name"].is_string() && p["key"].is_number(),
                "{r}"
            );
            assert!(
                p.get("mail").is_none() && p.get("email_address").is_none(),
                "{r}"
            );
        }
        // the shop's old `email` column is kept, under its own name, beside the canonical one
        let shop_row = rows.iter().find(|r| r["source"] == "shop").unwrap();
        assert!(shop_row["properties"]["email"]
            .as_str()
            .unwrap()
            .ends_with("@shop.test"));
        assert!(shop_row["shadowed"]["email"]
            .as_str()
            .unwrap()
            .ends_with("@old.test"));
        assert_eq!(
            all["warnings"][0]["code"], "AIKOQL1051",
            "{}",
            all["warnings"]
        );
        let first = query(
            &k,
            "MATCH Customer ORDER BY name LIMIT 5 RETURN *",
            Mode::Semantic,
        );
        let names: Vec<&str> = results(&first)
            .iter()
            .map(|r| r["properties"]["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "crm 00000",
                "crm 00001",
                "crm 00002",
                "crm 00003",
                "crm 00004"
            ]
        );
        let raw = query(&k, "MATCH Customer RETURN *", Mode::Raw);
        assert_eq!(results(&raw).len(), 2 * PER_SOURCE);
        assert!(results(&raw).iter().all(|r| r.get("class").is_none()));
        // the structural cost of canonical names: one plan per mapping, the rows raw mode reads,
        // and every stored value exactly once (renamed or shadowed, never copied or dropped)
        let compiled = crate::semantic_query::compile(
            "MATCH Customer RETURN *",
            &admin(),
            None,
            &crate::OntologyRegistry::empty(),
        )
        .unwrap();
        assert_eq!(compiled.plans.len(), 2);
        let values = |r: &J, keys: &[&str]| -> Vec<String> {
            let mut v: Vec<String> = keys
                .iter()
                .filter_map(|k| r[*k].as_object())
                .flat_map(|m| m.values().map(J::to_string))
                .collect();
            v.sort();
            v
        };
        let by_koid =
            |reply: &J, keys: &[&str]| -> std::collections::BTreeMap<String, Vec<String>> {
                results(reply)
                    .iter()
                    .map(|r| (r["koid"].as_str().unwrap().to_string(), values(r, keys)))
                    .collect()
            };
        assert_eq!(
            by_koid(&all, &["properties", "shadowed"]),
            by_koid(&raw, &["properties"]),
            "semantic rows carry exactly the raw values"
        );
        let mut ratio = vec![];
        for _ in 0..5 {
            let t = Instant::now();
            query(&k, "MATCH Customer RETURN *", Mode::Raw);
            let r = t.elapsed();
            let t = Instant::now();
            query(&k, "MATCH Customer RETURN *", Mode::Semantic);
            ratio.push(t.elapsed().as_secs_f64() / r.as_secs_f64());
        }
        ratio.sort_by(f64::total_cmp);
        println!(
            "semantic / raw wall time over {} rows, 5 samples (debug, {}): median {:.2}",
            2 * PER_SOURCE,
            std::env::consts::ARCH,
            ratio[2]
        );
        answers(&k, "Customer")
    });
    assert_eq!(before[1].len(), 1);
    assert_eq!(before[2].len(), 1);
    assert_eq!(before[3].len(), 5);

    // a restart answers the same
    let k = open(&store);
    assert_eq!(answers(&k, "Customer"), before, "after a restart");

    // the class is renamed, its old name kept as a deprecated term
    let saved = save(
        &k,
        definition(
            "Client",
            json!([{"id": "customer", "label": "Customer",
                    "refers_to": {"kind": "class", "class": "Client"}, "status": "deprecated"}]),
        ),
    );
    assert!(
        saved["semantic_version"]
            .as_str()
            .is_some_and(|v| v.starts_with("1.")),
        "{saved}"
    );
    assert_eq!(answers(&k, "Client"), before, "under the new name");
    assert_eq!(answers(&k, "Customer"), before, "under the old name");
    drop(k);

    // and after another restart, both names still answer the same
    let k = open(&store);
    assert_eq!(answers(&k, "Customer"), before, "old name after a restart");
    assert_eq!(answers(&k, "Client"), before, "new name after a restart");
    let old = query(&k, "MATCH Customer RETURN *", Mode::Semantic);
    let codes: Vec<&str> = old["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["code"].as_str().unwrap())
        .collect();
    assert!(codes.contains(&"AIKOQL1052"), "{codes:?}");
    assert!(results(&old).iter().all(|r| r["class"] == "Client"));
    drop(k);
    let _ = std::fs::remove_dir_all(&store);
}

/// PR 13 C1 (AIKOQL-002): the ordinary query response carries row-set provenance — the schema
/// version, the granularity label, the ontology that supplied the mappings (koid, version,
/// semantic_version) and every executed plan's mapping. A raw query carries NO provenance block.
#[test]
fn a_semantic_query_carries_row_set_provenance_and_a_raw_one_carries_none() {
    let _serial = crate::http::ontology_serial();
    let crm = source_db(
        "prov-crm",
        "CREATE TABLE customers (id INTEGER PRIMARY KEY, email_address TEXT, full_name TEXT)",
        "customers",
        |i| format!("{i}, 'c{i}@crm.test', 'crm {i:05}'"),
    );
    let store = std::env::temp_dir().join(format!("aikoql-prov-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&store);
    crate::sources::with_test_sources(
        vec![sqlite_source("crm", None)],
        vec![("crm".into(), crm.clone())],
        || {
            let k = open(&store);
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            crate::sources::import::tool_sources_import(
                &k,
                &json!({"source": "crm", "containers": ["customers"]}),
                "x",
            )
            .unwrap();
            save(&k, definition("Customer", json!([])));
            let reply = query(&k, "MATCH Customer RETURN *", Mode::Semantic);
            let prov = &reply["provenance"];
            assert!(
                prov.is_object(),
                "a semantic query carries provenance: {reply}"
            );
            assert_eq!(prov["granularity"], json!("row_set"));
            assert_eq!(prov["schema_version"], json!(1));
            let ont = &prov["ontology"];
            assert!(
                ont["koid"].is_string() && ont["version"].is_number(),
                "{ont}"
            );
            // every executed plan's mapping, in plan order — the shop plan ran too (zero rows)
            let mappings = prov["mappings"].as_array().expect("mappings");
            assert_eq!(mappings.len(), 2, "{prov}");
            assert_eq!(mappings[0]["source"], json!("crm"), "{prov}");
            assert_eq!(mappings[0]["class"], json!("Customer"), "{prov}");
            assert_eq!(mappings[1]["source"], json!("shop"), "{prov}");
            // a raw query: no provenance key
            let raw = query(&k, "MATCH crm:customers RETURN *", Mode::Raw);
            assert!(
                raw.get("provenance").is_none(),
                "a raw query carries none: {raw}"
            );
        },
    )
}

/// PR 13 C3 (AIKOQL-002): a mapping change is traceable — the provenance names the ontology
/// version that supplied the mapping and the mapping's names at that version.
#[test]
fn a_mapping_change_is_traceable_in_the_provenance() {
    let _serial = crate::http::ontology_serial();
    let crm = source_db(
        "prov-ver",
        "CREATE TABLE customers (id INTEGER PRIMARY KEY, email_address TEXT, full_name TEXT)",
        "customers",
        |i| format!("{i}, 'c{i}@crm.test', 'crm {i:05}'"),
    );
    let store = std::env::temp_dir().join(format!("aikoql-provver-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&store);
    crate::sources::with_test_sources(
        vec![sqlite_source("crm", None)],
        vec![("crm".into(), crm.clone())],
        || {
            let k = open(&store);
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            crate::sources::import::tool_sources_import(
                &k,
                &json!({"source": "crm", "containers": ["customers"]}),
                "x",
            )
            .unwrap();
            save(&k, definition("Customer", json!([])));
            let first = query(&k, "MATCH Customer RETURN *", Mode::Semantic);
            assert_eq!(
                first["provenance"]["ontology"]["version"],
                json!(1),
                "{first}"
            );
            assert_eq!(
                first["provenance"]["mappings"][0]["names"]["key"],
                json!("id"),
                "{first}"
            );
            // v2 keeps the same mapping but drops the shop source's: the traceable change
            let v2 = json!({
                "namespace": "global", "version": "2",
                "classes": [{"name": "Customer", "properties": ["key", "email", "name"]}],
                "property_defs": [
                    {"name": "key", "type": "Int"},
                    {"name": "email", "type": "Text"},
                    {"name": "name", "type": "Text"},
                ],
                "terms": [],
                "mappings": [
                    {"source": "crm", "physical_type": "crm:customers", "class": "Customer",
                     "property_map": {"id": "key", "email_address": "email", "full_name": "name"}},
                ],
            });
            save(&k, v2);
            let second = query(&k, "MATCH Customer RETURN *", Mode::Semantic);
            assert_eq!(
                second["provenance"]["ontology"]["version"],
                json!(2),
                "{second}"
            );
            assert_eq!(
                second["provenance"]["mappings"][0]["source"],
                json!("crm"),
                "the single mapping at v2: {second}"
            );
        },
    )
}
