//! Queries over ontology classes: canonical names, raw mode, aliases and joins across sources.

use crate::semantic_query::Mode;
use serde_json::{json, Value as J};

/// Two sources that name a customer differently, plus orders that point at one of them.
pub(crate) fn two_source_store(tag: &str) -> crate::Kernel {
    let k = crate::tests::m2_kernel(tag);
    crate::tools::tool_save_ontology(
        &k,
        &json!({"subject": "admin", "roles": ["admin"], "definition": {
            "namespace": "global", "version": "1",
            "classes": [
                {"name": "Customer", "properties": ["key", "email", "name"]},
                {"name": "Order", "properties": ["number", "customer_key"]},
            ],
            "property_defs": [
                {"name": "key", "type": "Text"},
                {"name": "email", "type": "Text"},
                {"name": "name", "type": "Text"},
                {"name": "number", "type": "Text"},
                {"name": "customer_key", "type": "Text"},
            ],
            "terms": [
                {"id": "client", "label": "Client", "refers_to": {"kind": "class", "class": "Customer"}, "status": "approved"},
            ],
            "mappings": [
                {"source": "kernel", "physical_type": "crm_customers", "class": "Customer",
                 "property_map": {"cust_id": "key", "email_address": "email", "full_name": "name"}},
                {"source": "kernel", "physical_type": "shop_clients", "class": "Customer",
                 "property_map": {"client_no": "key", "mail": "email", "name": "name"}},
                {"source": "kernel", "physical_type": "crm_orders", "class": "Order",
                 "property_map": {"order_no": "number", "buyer": "customer_key"}},
            ],
        }}),
    )
    .expect("ontology");
    let put = |ty: &str, props: J| {
        crate::tools::tool_remember(
            &k,
            &json!({"subject": "admin", "roles": ["admin"], "type_name": ty, "properties": props}),
        )
        .expect("remember");
    };
    put(
        "crm_customers",
        json!({"cust_id": "c1", "email_address": "ann@crm.io", "full_name": "Ann"}),
    );
    put(
        "crm_customers",
        json!({"cust_id": "c2", "email_address": "bob@crm.io", "full_name": "Bob"}),
    );
    put(
        "crm_customers",
        json!({"cust_id": "c3", "email_address": "cy@crm.io", "full_name": "Cy"}),
    );
    put(
        "shop_clients",
        json!({"client_no": "s1", "mail": "ann@shop.io", "name": "Ann S"}),
    );
    put(
        "shop_clients",
        json!({"client_no": "s2", "mail": "di@shop.io", "name": "Di"}),
    );
    put("crm_orders", json!({"order_no": "o1", "buyer": "c1"}));
    put("crm_orders", json!({"order_no": "o2", "buyer": "s2"}));
    put("crm_orders", json!({"order_no": "o3", "buyer": "c9"}));
    k
}

/// The queries the raw-mode golden pins: physical types, classes, filters, order, limits,
/// projection, grouping and joins.
pub(crate) const GOLDEN_QUERIES: &[&str] = &[
    "MATCH crm_customers RETURN *",
    "MATCH crm_customers WHERE email_address == \"ann@crm.io\" RETURN *",
    "MATCH Customer RETURN *",
    "MATCH Customer WHERE email == \"ann@crm.io\" RETURN *",
    "MATCH Customer ORDER BY name LIMIT 2 RETURN *",
    "MATCH Customer RETURN name",
    "MATCH Customer GROUP BY COUNT(*) RETURN *",
    "MATCH crm_orders JOIN crm_customers ON buyer == cust_id RETURN *",
    "MATCH crm_orders LEFT JOIN crm_customers ON buyer == cust_id RETURN *",
    "MATCH Order JOIN Customer ON customer_key == key RETURN *",
];

/// Ids replaced by their order of first appearance, so the golden does not depend on the clock.
pub(crate) fn normalise(v: &mut J, ids: &mut Vec<String>) {
    match v {
        J::Object(m) => {
            for (key, val) in m.iter_mut() {
                match val {
                    J::String(s) if key == "koid" => {
                        let n = ids.iter().position(|x| x == s).unwrap_or_else(|| {
                            ids.push(s.clone());
                            ids.len() - 1
                        });
                        *s = format!("k{n}");
                    }
                    _ => normalise(val, ids),
                }
            }
        }
        J::Array(a) => a.iter_mut().for_each(|x| normalise(x, ids)),
        _ => {}
    }
}

/// What REST answers for each golden query: the parsed reply, or the error.
fn rest_answers(k: &crate::Kernel) -> J {
    let subject = crate::Subject::with_roles("admin", &["admin"]);
    let empty = crate::OntologyRegistry::empty();
    let mut ids = Vec::new();
    let mut out = serde_json::Map::new();
    for q in GOLDEN_QUERIES {
        let mut reply = match crate::http::aikoql_endpoint(k, q, &subject, None, &empty, Mode::Raw)
        {
            Ok(body) => serde_json::from_str(&body).expect("json reply"),
            Err(e) => json!({"error": e}),
        };
        normalise(&mut reply, &mut ids);
        out.insert((*q).to_string(), reply);
    }
    J::Object(out)
}

const GOLDEN: &str = "tests/fixtures/semantic/raw-golden.json";

/// What REST returned for these queries before canonical names existed. Raw output must never
/// change; a query whose answer changes on purpose is updated here in the commit that changes it.
#[test]
fn raw_mode_unchanged() {
    let _serial = crate::http::ontology_serial();
    let k = two_source_store("raw-golden");
    let got = rest_answers(&k);
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(GOLDEN);
    if std::env::var_os("AIKOQL_UPDATE_GOLDEN").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, serde_json::to_string_pretty(&got).unwrap() + "\n").unwrap();
    }
    let want: J = serde_json::from_str(&std::fs::read_to_string(&path).expect("golden"))
        .expect("golden json");
    for q in GOLDEN_QUERIES {
        assert_eq!(got[q], want[q], "{q}");
    }
    assert_eq!(got, want);
}

/// Every result row of `query` over REST for `subject`, in `mode`.
fn rest(k: &crate::Kernel, query: &str, subject: &crate::Subject, mode: Mode) -> J {
    let empty = crate::OntologyRegistry::empty();
    match crate::http::aikoql_endpoint(k, query, subject, None, &empty, mode) {
        Ok(body) => serde_json::from_str(&body).unwrap(),
        Err(e) => json!({"error": e}),
    }
}

fn admin() -> crate::Subject {
    crate::Subject::with_roles("admin", &["admin"])
}

/// (type, properties) of each row, in order.
fn rows(reply: &J) -> Vec<(String, J)> {
    reply["results"]
        .as_array()
        .unwrap_or_else(|| panic!("no results: {reply}"))
        .iter()
        .map(|r| {
            (
                r["type_name"].as_str().unwrap().to_string(),
                r["properties"].clone(),
            )
        })
        .collect()
}

/// Over a class, every row carries the class's property names whichever source it came from,
/// and says which class and source it is.
#[test]
fn semantic_mode_returns_canonical_names() {
    let _serial = crate::http::ontology_serial();
    let k = two_source_store("semantic-names");
    let reply = rest(&k, "MATCH Customer RETURN *", &admin(), Mode::Semantic);
    let got = rows(&reply);
    assert_eq!(got.len(), 5);
    assert_eq!(
        got[0],
        (
            "crm_customers".to_string(),
            json!({"key": "c1", "email": "ann@crm.io", "name": "Ann"})
        )
    );
    assert_eq!(
        got[3],
        (
            "shop_clients".to_string(),
            json!({"key": "s1", "email": "ann@shop.io", "name": "Ann S"})
        )
    );
    for r in reply["results"].as_array().unwrap() {
        assert_eq!(r["class"], "Customer");
        assert_eq!(r["source"], "kernel");
    }
    // filters, projection and joins speak the same names
    let one = rest(
        &k,
        "MATCH Customer WHERE email == \"di@shop.io\" RETURN name",
        &admin(),
        Mode::Semantic,
    );
    assert_eq!(
        rows(&one),
        vec![("shop_clients".to_string(), json!({"name": "Di"}))]
    );
    let joined = rest(
        &k,
        "MATCH Order JOIN Customer ON customer_key == key RETURN *",
        &admin(),
        Mode::Semantic,
    );
    let pairs: Vec<(J, J)> = joined["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["properties"].clone(), r["joined"]["properties"].clone()))
        .collect();
    assert_eq!(
        pairs,
        vec![
            (
                json!({"number": "o1", "customer_key": "c1"}),
                json!({"key": "c1", "email": "ann@crm.io", "name": "Ann"})
            ),
            (
                json!({"number": "o2", "customer_key": "s2"}),
                json!({"key": "s2", "email": "di@shop.io", "name": "Di"})
            ),
        ]
    );
    assert_eq!(joined["results"][1]["joined"]["class"], "Customer");
}

/// A physical type answers identically in both modes.
#[test]
fn a_physical_type_answers_alike_in_both_modes() {
    let _serial = crate::http::ontology_serial();
    let k = two_source_store("physical-modes");
    for q in [
        "MATCH crm_customers RETURN *",
        "MATCH crm_orders LEFT JOIN crm_customers ON buyer == cust_id RETURN *",
    ] {
        assert_eq!(
            rest(&k, q, &admin(), Mode::Semantic),
            rest(&k, q, &admin(), Mode::Raw),
            "{q}"
        );
    }
}

/// ORDER BY and LIMIT apply once to the rows of every source, in canonical names.
#[test]
fn one_order_and_limit_over_every_source() {
    let _serial = crate::http::ontology_serial();
    let k = two_source_store("merged-limit");
    for mode in [Mode::Semantic, Mode::Raw] {
        let reply = rest(
            &k,
            "MATCH Customer ORDER BY name DESC LIMIT 2 OFFSET 1 RETURN *",
            &admin(),
            mode,
        );
        let keys: Vec<&str> = reply["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                let p = &r["properties"];
                p.get("key")
                    .or_else(|| p.get("cust_id"))
                    .or_else(|| p.get("client_no"))
                    .and_then(|v| v.as_str())
                    .unwrap()
            })
            .collect();
        // by name descending: Di, Cy, Bob, Ann S, Ann; skip one, take two
        assert_eq!(keys, vec!["c3", "c2"], "{mode:?}");
    }
}

/// A term answers exactly as its class, says so, and never falls back to a literal type scan.
#[test]
fn a_term_answers_as_its_class() {
    let _serial = crate::http::ontology_serial();
    let k = two_source_store("term-query");
    let direct = rest(&k, "MATCH Customer RETURN *", &admin(), Mode::Semantic);
    let via = rest(&k, "MATCH Client RETURN *", &admin(), Mode::Semantic);
    assert_eq!(via["results"], direct["results"]);
    assert_eq!(via["warnings"][0]["code"], "AIKOQL1050", "{via}");
    assert!(direct.get("warnings").is_none(), "{direct}");
}

/// MCP, its stream and REST answer a class query with the same rows.
#[test]
fn every_surface_answers_alike() {
    let _serial = crate::http::ontology_serial();
    let k = two_source_store("surfaces");
    for q in [
        "MATCH Customer RETURN *",
        "MATCH Client WHERE email == \"ann@crm.io\" RETURN *",
        "MATCH Customer ORDER BY name LIMIT 3 RETURN *",
        "MATCH Order JOIN Customer ON customer_key == key RETURN *",
    ] {
        let rest_rows = rest(&k, q, &admin(), Mode::Semantic)["results"].clone();
        let mcp = crate::tools::query::tool_aikoql(
            &k,
            &json!({"query": q, "subject": "admin", "roles": ["admin"]}),
        )
        .unwrap();
        let (chunks, _) = crate::tools::query::execute_stream_query(
            &k,
            q,
            "admin",
            &["admin".into()],
            None,
            Mode::Semantic,
        )
        .unwrap();
        let streamed: Vec<J> = chunks
            .iter()
            .flat_map(|c| c.as_array().unwrap().clone())
            .collect();
        let strip = |rows: &J| -> J {
            J::Array(
                rows.as_array()
                    .unwrap()
                    .iter()
                    .map(|r| {
                        let mut r = r.clone();
                        r.as_object_mut().unwrap().remove("extensions");
                        r
                    })
                    .collect(),
            )
        };
        assert_eq!(strip(&mcp["results"]), rest_rows, "mcp: {q}");
        assert_eq!(strip(&J::Array(streamed)), rest_rows, "stream: {q}");
        // PR 13: the provenance is the same on every ordinary surface
        assert_eq!(
            mcp["provenance"],
            rest(&k, q, &admin(), Mode::Semantic)["provenance"],
            "mcp provenance: {q}"
        );
    }
}

/// Another tenant's ontology is never used: its terms and classes mean nothing to a caller in
/// another tenant, which sees none of the tenant's rows.
#[test]
fn another_tenants_terms_and_mappings_are_never_used() {
    let _serial = crate::http::ontology_serial();
    let k = crate::tests::m2_kernel("tenant-terms");
    crate::tools::tool_save_ontology(
        &k,
        &json!({"subject": "admin", "roles": ["admin"], "tenant": "acme", "definition": {
            "namespace": "acme", "version": "1",
            "classes": [{"name": "Patron", "properties": ["email"]}],
            "property_defs": [{"name": "email", "type": "Text"}],
            "terms": [{"id": "guest", "label": "Guest", "refers_to": {"kind": "class", "class": "Patron"}, "status": "approved"}],
            "mappings": [{"source": "kernel", "physical_type": "acme_people", "class": "Patron",
                          "property_map": {"mail": "email"}}],
        }}),
    )
    .expect("acme ontology");
    crate::tools::tool_remember(
        &k,
        &json!({"subject": "admin", "roles": ["admin"], "tenant": "acme",
                "type_name": "acme_people", "properties": {"mail": "x@acme.io"}}),
    )
    .unwrap();
    let acme = crate::Subject::scoped("ann".into(), vec!["admin".into()], Some("acme".into()));
    let globex = crate::Subject::scoped("eve".into(), vec!["admin".into()], Some("globex".into()));
    let own = rest(&k, "MATCH Guest RETURN *", &acme, Mode::Semantic);
    assert_eq!(
        rows(&own),
        vec![("acme_people".to_string(), json!({"email": "x@acme.io"}))]
    );
    // PR 13 C4: the provenance names the caller's own ontology — acme's, and never another's
    assert_eq!(own["provenance"]["ontology"]["version"], json!(1), "{own}");
    assert_eq!(
        own["provenance"]["mappings"][0]["class"],
        json!("Patron"),
        "{own}"
    );
    for q in [
        "MATCH Guest RETURN *",
        "MATCH Patron RETURN *",
        "MATCH acme_people RETURN *",
    ] {
        let theirs = rest(&k, q, &globex, Mode::Semantic);
        let body = theirs.to_string();
        assert!(
            !body.contains("x@acme.io") && !body.contains("Patron\""),
            "{q}: {body}"
        );
        assert!(theirs.get("warnings").is_none(), "{q}: {body}");
    }
    // a JOIN onto another tenant's class name reads none of its sources
    crate::tools::tool_remember(
        &k,
        &json!({"subject": "admin", "roles": ["admin"], "tenant": "globex",
                "type_name": "globex_orders", "properties": {"who": "x@acme.io"}}),
    )
    .unwrap();
    for q in [
        "MATCH globex_orders JOIN Patron ON who == email RETURN *",
        "MATCH globex_orders LEFT JOIN Guest ON who == email RETURN *",
    ] {
        let theirs = rest(&k, q, &globex, Mode::Semantic);
        let body = theirs.to_string();
        assert!(
            !body.contains("acme_people") && !body.contains("Patron\""),
            "{q}: {body}"
        );
        if let Some(rs) = theirs["results"].as_array() {
            assert!(rs.iter().all(|r| r["joined"].is_null()), "{q}: {body}");
        }
    }
}

/// A property hidden from a reader stays hidden under its canonical name: it is absent from
/// the rows, and a filter or sort on the canonical name is refused as on the physical one.
#[test]
fn a_hidden_column_stays_hidden_under_its_canonical_name() {
    let _serial = crate::http::ontology_serial();
    let k = two_source_store("hidden-canonical");
    crate::tools::tool_remember(
        &k,
        &json!({"subject": "admin", "roles": ["admin"], "type_name": "aikoql:policy", "properties": {
            "name": "hide-crm-email", "effect": "deny", "principal": "bob", "action": "read",
            "resource_type": "crm_customers", "properties": ["email_address"]}}),
    )
    .unwrap();
    let bob = crate::Subject::with_roles("bob", &["admin"]);
    let reply = rest(&k, "MATCH Customer RETURN *", &bob, Mode::Semantic);
    let body = reply.to_string();
    assert!(!body.contains("@crm.io"), "{body}");
    assert!(body.contains("ann@shop.io"), "{body}");
    for q in [
        "MATCH Customer WHERE email == \"ann@crm.io\" RETURN *",
        "MATCH Customer ORDER BY email RETURN *",
        "MATCH Client RETURN email",
    ] {
        let refused = rest(&k, q, &bob, Mode::Semantic);
        assert!(refused.get("error").is_some(), "{q}: {refused}");
        assert!(!refused.to_string().contains("@crm.io"), "{q}");
    }
}

/// The ontology checks TRAVERSE only over what it describes: a class (or term, or mapped type)
/// with an undeclared relationship is refused, while any other type traverses its edges as it
/// did before ontologies, on every surface.
#[test]
fn traverse_is_checked_only_over_what_the_ontology_describes() {
    let _serial = crate::http::ontology_serial();
    let k = two_source_store("traverse-scope");
    // AIKOQL-004: a type is known once it holds an object; an unknown one is an error
    for ty in ["aikoql:note", "loose_rows"] {
        crate::tools::tool_remember(
            &k,
            &json!({"subject": "admin", "roles": ["admin"], "type_name": ty, "properties": {"n": "1"}}),
        )
        .expect("remember");
    }
    for q in [
        "MATCH aikoql:note TRAVERSE mentions DEPTH 1 RETURN *",
        "MATCH loose_rows TRAVERSE linked_to DEPTH 1 RETURN *",
    ] {
        let reply = rest(&k, q, &admin(), Mode::Semantic);
        assert!(reply.get("error").is_none(), "rest {q}: {reply}");
        crate::tools::query::tool_aikoql(
            &k,
            &json!({"query": q, "subject": "admin", "roles": ["admin"]}),
        )
        .unwrap_or_else(|e| panic!("mcp {q}: {e}"));
    }
    for q in [
        "MATCH Customer TRAVERSE bogus DEPTH 1 RETURN *",
        "MATCH Client TRAVERSE bogus DEPTH 1 RETURN *",
        "MATCH crm_customers TRAVERSE bogus DEPTH 1 RETURN *",
    ] {
        let err = crate::tools::query::tool_aikoql(
            &k,
            &json!({"query": q, "subject": "admin", "roles": ["admin"]}),
        )
        .unwrap_err();
        assert!(err.starts_with("AIKOQL1033"), "{q}: {err}");
    }
}

/// The ontology KO a fresh save left active in the global scope: (koid, version).
fn active_global(k: &crate::Kernel) -> (String, u64) {
    let (ko, _) = crate::http::active_ontology_for(k, None).expect("an active ontology");
    (ko.koid.to_hex(), ko.version)
}

fn explain_rest(k: &crate::Kernel, query: &str, subject: &crate::Subject) -> J {
    let body = crate::http::explain_endpoint(
        query,
        k,
        subject,
        None,
        &crate::OntologyRegistry::empty(),
        false,
    )
    .unwrap();
    serde_json::from_str(&body).unwrap()
}

/// Explain names the ontology version a query compiled against, the mapping each plan reads
/// (with the physical column for each canonical name), the sources a JOIN reads, the merge,
/// and the term the query used. REST and the MCP tool's explain agree.
#[test]
fn explain_names_the_ontology_version_and_mappings() {
    let _serial = crate::http::ontology_serial();
    let k = two_source_store("explain");
    let (koid, version) = active_global(&k);
    let q = "MATCH Client WHERE email == \"ann@crm.io\" ORDER BY name LIMIT 2 RETURN *";
    let rest = explain_rest(&k, q, &admin());
    let s = &rest["semantic"];
    assert_eq!(s["ontology"]["koid"], koid, "{rest}");
    assert_eq!(s["ontology"]["version"], version);
    assert_eq!(s["class"], "Customer");
    let plans = s["plans"].as_array().unwrap();
    assert_eq!(plans.len(), 2);
    assert_eq!(plans[0]["physical_type"], "crm_customers");
    assert_eq!(plans[0]["source"], "kernel");
    assert_eq!(
        plans[0]["names"],
        json!({"email": "email_address", "key": "cust_id", "name": "full_name"})
    );
    assert_eq!(plans[1]["physical_type"], "shop_clients");
    // each plan's operators read its own source's names
    let ops = plans[0]["operators"].to_string();
    assert!(
        ops.contains("crm_customers") && ops.contains("email_address"),
        "{ops}"
    );
    assert_eq!(
        s["merge"],
        json!({"order": [{"field": "name", "desc": false}], "offset": 0, "limit": 2})
    );
    assert_eq!(s["warnings"][0]["code"], "AIKOQL1050");
    let mcp = crate::tools::query::tool_aikoql(
        &k,
        &json!({"query": q, "subject": "admin", "roles": ["admin"], "explain": true}),
    )
    .unwrap();
    assert_eq!(mcp["semantic"], rest["semantic"]);
    assert!(mcp.get("results").is_none(), "explain runs nothing: {mcp}");
    // a join names the sources its right-hand class reads
    let j = explain_rest(
        &k,
        "MATCH Order JOIN Customer ON customer_key == key RETURN *",
        &admin(),
    );
    let joined: Vec<&str> = j["semantic"]["plans"][0]["joined"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["physical_type"].as_str().unwrap())
        .collect();
    assert_eq!(joined, vec!["crm_customers", "shop_clients"]);
    // a new version is what the next explain names
    crate::tools::tool_save_ontology(
        &k,
        &json!({"subject": "admin", "roles": ["admin"], "expected_version": version,
                "definition": {"namespace": "global", "version": "2",
                    "classes": [{"name": "Customer", "properties": ["email"]}],
                    "property_defs": [{"name": "email", "type": "Text"}],
                    "mappings": [{"source": "kernel", "physical_type": "crm_customers",
                        "class": "Customer", "property_map": {"email_address": "email"}}]}}),
    )
    .expect("second version");
    let (_, next) = active_global(&k);
    assert!(next > version);
    let again = explain_rest(&k, "MATCH Customer RETURN *", &admin());
    assert_eq!(again["semantic"]["ontology"]["version"], next);
    assert!(
        again["semantic"]["ontology"]["semantic_version"].is_string(),
        "{again}"
    );
}

/// Explain for another tenant names none of a tenant's ontology: its id, mappings or terms.
#[test]
fn explain_never_names_another_tenants_ontology() {
    let _serial = crate::http::ontology_serial();
    let k = crate::tests::m2_kernel("explain-tenant");
    crate::tools::tool_save_ontology(
        &k,
        &json!({"subject": "admin", "roles": ["admin"], "tenant": "acme", "definition": {
            "namespace": "acme", "version": "1",
            "classes": [{"name": "Patron", "properties": ["email"]}],
            "property_defs": [{"name": "email", "type": "Text"}],
            "mappings": [{"source": "kernel", "physical_type": "acme_people", "class": "Patron",
                          "property_map": {"mail": "email"}}],
        }}),
    )
    .expect("acme ontology");
    let (acme, _) = crate::http::active_ontology_for(&k, Some("acme")).unwrap();
    let globex = crate::Subject::scoped("eve".into(), vec!["admin".into()], Some("globex".into()));
    for q in ["MATCH Patron RETURN *", "MATCH acme_people RETURN *"] {
        let explained = explain_rest(&k, q, &globex);
        let body = explained.to_string();
        let sem = &explained["semantic"];
        assert!(!body.contains(&acme.koid.to_hex()), "{q}: {body}");
        assert!(!body.contains("mail"), "{q}: {body}");
        assert!(
            sem["class"].is_null() && sem["ontology"].is_null(),
            "{q}: {body}"
        );
        assert!(
            sem["plans"]
                .as_array()
                .unwrap()
                .iter()
                .all(|p| p.get("source").is_none() && p.get("names").is_none()),
            "{q}: {body}"
        );
    }
}

/// A class renamed with its old name kept as a deprecated term: a query on the old name still
/// answers, from the same sources, as the new class, and says the name is deprecated; the save
/// grades the rename minor and its impact report still names what read the old name.
#[test]
fn rename_keeps_old_name_resolving() {
    let _serial = crate::http::ontology_serial();
    let k = two_source_store("rename");
    let view = crate::tools::deployment::tool_deploy_view(
        &k,
        &json!({"subject": "admin", "roles": ["admin"], "name": "customers",
                "query": "MATCH Customer RETURN *"}),
    )
    .unwrap()["koid"]
        .as_str()
        .unwrap()
        .to_string();
    let before = rest(&k, "MATCH Customer RETURN *", &admin(), Mode::Semantic);
    let (_, version) = active_global(&k);
    let saved = crate::tools::tool_save_ontology(
        &k,
        &json!({"subject": "admin", "roles": ["admin"], "expected_version": version,
            "definition": {
            "namespace": "global", "version": "2",
            "classes": [
                {"name": "Client", "properties": ["key", "email", "name"]},
                {"name": "Order", "properties": ["number", "customer_key"]},
            ],
            "property_defs": [
                {"name": "key", "type": "Text"},
                {"name": "email", "type": "Text"},
                {"name": "name", "type": "Text"},
                {"name": "number", "type": "Text"},
                {"name": "customer_key", "type": "Text"},
            ],
            "terms": [
                {"id": "customer", "label": "Customer", "refers_to": {"kind": "class", "class": "Client"},
                 "status": "deprecated"},
            ],
            "mappings": [
                {"source": "kernel", "physical_type": "crm_customers", "class": "Client",
                 "property_map": {"cust_id": "key", "email_address": "email", "full_name": "name"}},
                {"source": "kernel", "physical_type": "shop_clients", "class": "Client",
                 "property_map": {"client_no": "key", "mail": "email", "name": "name"}},
                {"source": "kernel", "physical_type": "crm_orders", "class": "Order",
                 "property_map": {"order_no": "number", "buyer": "customer_key"}},
            ],
        }}),
    )
    .expect("rename");
    assert!(
        saved["semantic_version"]
            .as_str()
            .is_some_and(|v| v.starts_with("1.")),
        "a rename that keeps the old name is not breaking: {saved}"
    );
    let impact = aikoql_kernel::KOID::from_hex(saved["impact"].as_str().unwrap()).unwrap();
    let impact = k.get(admin(), &impact).unwrap();
    let dependents = format!("{:?}", impact.properties.get("dependents"));
    assert!(dependents.contains(&view), "{dependents}");

    let after = rest(&k, "MATCH Customer RETURN *", &admin(), Mode::Semantic);
    let strip = |reply: &J| -> Vec<J> {
        reply["results"]
            .as_array()
            .unwrap_or_else(|| panic!("no results: {reply}"))
            .iter()
            .map(|r| json!([r["type_name"], r["source"], r["properties"]]))
            .collect()
    };
    assert_eq!(strip(&after), strip(&before));
    assert!(
        after["results"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["class"] == "Client"),
        "{after}"
    );
    let warning = &after["warnings"][0];
    assert_eq!(warning["code"], "AIKOQL1052", "{after}");
    let message = warning["message"].as_str().unwrap();
    assert!(
        message.contains("deprecated") && message.contains("Client"),
        "{message}"
    );
    let (_, now) = active_global(&k);
    let explained = explain_rest(&k, "MATCH Customer RETURN *", &admin());
    assert_eq!(explained["semantic"]["ontology"]["version"], now);
    assert_eq!(explained["semantic"]["class"], "Client");
}

/// One source of transactions whose columns the class names differently.
fn transactions_store(tag: &str) -> crate::Kernel {
    let k = crate::tests::m2_kernel(tag);
    crate::tools::tool_save_ontology(
        &k,
        &json!({"subject": "admin", "roles": ["admin"], "definition": {
            "namespace": "global", "version": "1",
            "classes": [{"name": "Transaction", "properties": ["customer", "amount"]}],
            "property_defs": [{"name": "customer", "type": "Text"}, {"name": "amount", "type": "Float"}],
            "mappings": [{"source": "kernel", "physical_type": "ledger", "class": "Transaction",
                          "property_map": {"cust": "customer", "transaction_amount": "amount"}}],
        }}),
    )
    .expect("ontology");
    for (cust, amount) in [("c1", 10.0), ("c1", 5.0), ("c2", 7.0)] {
        crate::tools::tool_remember(
            &k,
            &json!({"subject": "admin", "roles": ["admin"], "type_name": "ledger",
                    "properties": {"cust": cust, "transaction_amount": amount}}),
        )
        .expect("remember");
    }
    k
}

/// Grouped rows over a class are named in the class's names: the group keys and every aggregate
/// over a mapped property (`sum(amount)`, never `sum(transaction_amount)`); raw mode keeps the
/// physical names; an aggregate the query wrote in physical names keeps the name it was written in.
#[test]
fn aggregates_are_named_in_canonical_names() {
    let _serial = crate::http::ontology_serial();
    let k = transactions_store("agg-names");
    let q = "MATCH Transaction GROUP BY customer, SUM(amount), AVG(amount), MIN(amount), \
             MAX(amount), COUNT(amount), COUNT(*) RETURN *";
    let by_customer = |reply: &J| -> std::collections::BTreeMap<String, J> {
        reply["results"]
            .as_array()
            .unwrap_or_else(|| panic!("no results: {reply}"))
            .iter()
            .map(|r| {
                let p = &r["properties"];
                let key = p["customer"].as_str().or(p["cust"].as_str()).unwrap();
                (key.to_string(), p.clone())
            })
            .collect()
    };
    let semantic = by_customer(&rest(&k, q, &admin(), Mode::Semantic));
    assert_eq!(
        semantic["c1"],
        json!({"customer": "c1", "sum(amount)": 15.0, "avg(amount)": 7.5, "min(amount)": 5.0,
               "max(amount)": 10.0, "count(amount)": 2, "count": 2})
    );
    assert_eq!(semantic["c2"]["sum(amount)"], 7.0);
    let raw = by_customer(&rest(&k, q, &admin(), Mode::Raw));
    assert_eq!(
        raw["c1"],
        json!({"cust": "c1", "sum(transaction_amount)": 15.0, "avg(transaction_amount)": 7.5,
               "min(transaction_amount)": 5.0, "max(transaction_amount)": 10.0,
               "count(transaction_amount)": 2, "count": 2})
    );
    // the same column named both ways: each output keeps the name the query used
    let both = by_customer(&rest(
        &k,
        "MATCH Transaction GROUP BY customer, SUM(amount), SUM(transaction_amount) RETURN *",
        &admin(),
        Mode::Semantic,
    ));
    assert_eq!(
        both["c1"],
        json!({"customer": "c1", "sum(amount)": 15.0, "sum(transaction_amount)": 15.0})
    );
}

/// Orders in two sources joined to customers in two sources, every key named differently: each
/// left row pairs with every matching right row of every source (union all, no deduplication); a
/// LEFT JOIN row with no match in any source gets one null; a match in one source yields no null.
#[test]
fn class_joins_across_several_sources_on_both_sides() {
    let _serial = crate::http::ontology_serial();
    let k = two_source_store("join-many");
    let (_, version) = active_global(&k);
    crate::tools::tool_save_ontology(
        &k,
        &json!({"subject": "admin", "roles": ["admin"], "expected_version": version, "definition": {
            "namespace": "global", "version": "2",
            "classes": [
                {"name": "Customer", "properties": ["key", "email", "name"]},
                {"name": "Order", "properties": ["number", "customer_key"]},
            ],
            "property_defs": [
                {"name": "key", "type": "Text"},
                {"name": "email", "type": "Text"},
                {"name": "name", "type": "Text"},
                {"name": "number", "type": "Text"},
                {"name": "customer_key", "type": "Text"},
            ],
            "mappings": [
                {"source": "kernel", "physical_type": "crm_customers", "class": "Customer",
                 "property_map": {"cust_id": "key", "email_address": "email", "full_name": "name"}},
                {"source": "kernel", "physical_type": "shop_clients", "class": "Customer",
                 "property_map": {"client_no": "key", "mail": "email", "name": "name"}},
                {"source": "kernel", "physical_type": "crm_orders", "class": "Order",
                 "property_map": {"order_no": "number", "buyer": "customer_key"}},
                {"source": "kernel", "physical_type": "shop_orders", "class": "Order",
                 "property_map": {"ref": "number", "client": "customer_key"}},
            ],
        }}),
    )
    .expect("orders in two sources");
    let put = |ty: &str, props: J| {
        crate::tools::tool_remember(
            &k,
            &json!({"subject": "admin", "roles": ["admin"], "type_name": ty, "properties": props}),
        )
        .expect("remember");
    };
    // c3 is a key in both customer sources: an order for c3 matches twice
    put(
        "shop_clients",
        json!({"client_no": "c3", "mail": "cy@shop.io", "name": "Cy S"}),
    );
    for (r, client) in [("r1", "c2"), ("r2", "s1"), ("r3", "zz"), ("r4", "c3")] {
        put("shop_orders", json!({"ref": r, "client": client}));
    }
    let pairs = |q: &str| -> Vec<(String, Option<String>)> {
        let reply = rest(&k, q, &admin(), Mode::Semantic);
        let mut v: Vec<(String, Option<String>)> = reply["results"]
            .as_array()
            .unwrap_or_else(|| panic!("{q}: {reply}"))
            .iter()
            .map(|r| {
                assert_eq!(r["class"], "Order", "{r}");
                let right = &r["joined"];
                if !right.is_null() {
                    assert_eq!(right["class"], "Customer", "{r}");
                }
                (
                    r["properties"]["number"].as_str().unwrap().to_string(),
                    right["properties"]["key"]
                        .as_str()
                        .map(|s| format!("{}:{s}", right["type_name"].as_str().unwrap())),
                )
            })
            .collect();
        v.sort();
        v
    };
    let s = |n: &str, r: Option<&str>| (n.to_string(), r.map(String::from));
    let left = pairs("MATCH Order LEFT JOIN Customer ON customer_key == key RETURN *");
    assert_eq!(
        left,
        vec![
            s("o1", Some("crm_customers:c1")),
            s("o2", Some("shop_clients:s2")),
            s("o3", None),
            s("r1", Some("crm_customers:c2")),
            s("r2", Some("shop_clients:s1")),
            s("r3", None),
            s("r4", Some("crm_customers:c3")),
            s("r4", Some("shop_clients:c3")),
        ]
    );
    let inner = pairs("MATCH Order JOIN Customer ON customer_key == key RETURN *");
    let want: Vec<_> = left.into_iter().filter(|(_, r)| r.is_some()).collect();
    assert_eq!(inner, want);
}

/// ORDER BY and GROUP BY after a JOIN read the left row's fields, on a class exactly as on a
/// physical type: ordering keeps each row's match (and a LEFT JOIN's null), LIMIT pages the
/// ordered joined rows, and grouping counts joined rows.
#[test]
fn joined_rows_order_and_group_by_the_left_rows_fields() {
    let _serial = crate::http::ontology_serial();
    let k = two_source_store("join-order");
    crate::tools::tool_remember(
        &k,
        &json!({"subject": "admin", "roles": ["admin"], "type_name": "crm_orders",
                "properties": {"order_no": "o4", "buyer": "c1"}}),
    )
    .unwrap();
    let results = |q: &str| -> Vec<J> {
        let reply = rest(&k, q, &admin(), Mode::Semantic);
        reply["results"]
            .as_array()
            .unwrap_or_else(|| panic!("{q}: {reply}"))
            .clone()
    };
    let ordered = |q: &str, key: &str, name: &str| -> Vec<(J, J)> {
        results(q)
            .iter()
            .map(|r| {
                (
                    r["properties"][key].clone(),
                    r["joined"]["properties"][name].clone(),
                )
            })
            .collect()
    };
    let pairs = |v: &[(&str, Option<&str>)]| -> Vec<(J, J)> {
        v.iter()
            .map(|(a, b)| (json!(a), b.map_or(J::Null, |b| json!(b))))
            .collect()
    };
    assert_eq!(
        ordered(
            "MATCH Order LEFT JOIN Customer ON customer_key == key ORDER BY number DESC RETURN *",
            "number",
            "name"
        ),
        pairs(&[
            ("o4", Some("Ann")),
            ("o3", None),
            ("o2", Some("Di")),
            ("o1", Some("Ann"))
        ])
    );
    assert_eq!(
        ordered(
            "MATCH crm_orders LEFT JOIN crm_customers ON buyer == cust_id ORDER BY order_no DESC RETURN *",
            "order_no",
            "full_name"
        ),
        pairs(&[("o4", Some("Ann")), ("o3", None), ("o2", None), ("o1", Some("Ann"))])
    );
    assert_eq!(
        ordered(
            "MATCH Order JOIN Customer ON customer_key == key ORDER BY number DESC LIMIT 2 RETURN *",
            "number",
            "name"
        ),
        pairs(&[("o4", Some("Ann")), ("o2", Some("Di"))])
    );
    let groups = |q: &str, key: &str| -> std::collections::BTreeMap<String, J> {
        results(q)
            .iter()
            .map(|r| {
                let p = &r["properties"];
                (
                    p[key]
                        .as_str()
                        .unwrap_or_else(|| panic!("{q}: {p}"))
                        .to_string(),
                    p["count"].clone(),
                )
            })
            .collect()
    };
    assert_eq!(
        groups(
            "MATCH Order JOIN Customer ON customer_key == key GROUP BY customer_key, COUNT(*) RETURN *",
            "customer_key"
        ),
        [("c1".to_string(), json!(2)), ("s2".to_string(), json!(1))].into()
    );
    assert_eq!(
        groups(
            "MATCH crm_orders JOIN crm_customers ON buyer == cust_id GROUP BY buyer, COUNT(*) RETURN *",
            "buyer"
        ),
        [("c1".to_string(), json!(2))].into()
    );
}

/// Two columns claiming one canonical name, and a column whose own name a canonical name takes:
/// the lexicographically first column carries the canonical name, the other keeps its own name,
/// the displaced column is kept under `shadowed`; every stored value appears once.
#[test]
fn colliding_columns_lose_no_value() {
    let _serial = crate::http::ontology_serial();
    let k = crate::tests::m2_kernel("collide");
    crate::tools::tool_save_ontology(
        &k,
        &json!({"subject": "admin", "roles": ["admin"], "definition": {
            "namespace": "global", "version": "1",
            "classes": [{"name": "Person", "properties": ["email", "name"]}],
            "property_defs": [{"name": "email", "type": "Text"}, {"name": "name", "type": "Text"}],
            "mappings": [{"source": "kernel", "physical_type": "people", "class": "Person",
                "property_map": {"mail_primary": "email", "mail_secondary": "email", "nick": "name"}}],
        }}),
    )
    .unwrap();
    crate::tools::tool_remember(
        &k,
        &json!({"subject": "admin", "roles": ["admin"], "type_name": "people", "properties": {
            "mail_primary": "a@one.io", "mail_secondary": "a@two.io", "nick": "Al", "name": "Albert"}}),
    )
    .unwrap();
    let semantic = rest(&k, "MATCH Person RETURN *", &admin(), Mode::Semantic);
    let row = &semantic["results"][0];
    assert_eq!(
        row["properties"],
        json!({"email": "a@one.io", "mail_secondary": "a@two.io", "name": "Al"})
    );
    assert_eq!(row["shadowed"], json!({"name": "Albert"}));
    let raw = rest(&k, "MATCH Person RETURN *", &admin(), Mode::Raw);
    let mut got: Vec<String> = ["properties", "shadowed"]
        .iter()
        .flat_map(|k| row[*k].as_object().unwrap().values().map(J::to_string))
        .collect();
    let mut want: Vec<String> = raw["results"][0]["properties"]
        .as_object()
        .unwrap()
        .values()
        .map(J::to_string)
        .collect();
    got.sort();
    want.sort();
    assert_eq!(got, want);
}

/// A query compiled against one ontology version runs against that version's mappings even when a
/// newer version is published before it runs: one query never mixes two versions.
#[test]
fn a_compiled_query_keeps_its_ontology_version() {
    let _serial = crate::http::ontology_serial();
    let k = transactions_store("pinned");
    let subject = admin();
    let empty = crate::OntologyRegistry::empty();
    let compiled =
        crate::semantic_query::compile("MATCH Transaction RETURN *", &subject, None, &empty)
            .unwrap();
    let (_, before) = active_global(&k);
    assert_eq!(compiled.ontology.as_ref().unwrap().version, before);
    // the next version reads `amount` from another column
    crate::tools::tool_save_ontology(
        &k,
        &json!({"subject": "admin", "roles": ["admin"], "expected_version": before, "definition": {
            "namespace": "global", "version": "2",
            "classes": [{"name": "Transaction", "properties": ["customer", "amount"]}],
            "property_defs": [{"name": "customer", "type": "Text"}, {"name": "amount", "type": "Float"}],
            "mappings": [{"source": "kernel", "physical_type": "ledger", "class": "Transaction",
                          "property_map": {"cust": "amount"}}],
        }}),
    )
    .unwrap();
    let answer = crate::semantic_query::run(
        &k,
        &compiled,
        Mode::Semantic,
        crate::semantic_query::Shape {
            extensions: false,
            per_row_provenance: false,
        },
        None,
    )
    .unwrap()
    .to_json();
    // PR 13 C3: the v1-compiled answer names the version it was compiled against, even though
    // v2 is already published — the provenance is the compiled identity, never re-read
    assert_eq!(
        answer["provenance"]["ontology"]["version"],
        json!(before),
        "{answer}"
    );
    assert_eq!(
        answer["provenance"]["mappings"][0]["names"],
        json!({"amount": "transaction_amount", "customer": "cust"}),
        "the v1 names, not the v2 change: {answer}"
    );
    for r in answer["results"].as_array().unwrap() {
        assert!(r["properties"]["amount"].is_number(), "{r}");
        assert!(r["properties"]["customer"].is_string(), "{r}");
    }
    let next = crate::semantic_query::compile("MATCH Transaction RETURN *", &subject, None, &empty)
        .unwrap();
    assert!(next.ontology.unwrap().version > before);
}

/// The ontology the two-source store holds, with only the CRM's customers mapped.
fn without_the_shop(k: &crate::Kernel) {
    let (ko, _) = crate::http::active_ontology_for(k, None).expect("an ontology");
    crate::tools::tool_save_ontology(
        k,
        &json!({"subject": "admin", "roles": ["admin"], "expected_version": ko.version, "definition": {
            "namespace": "global", "version": "2",
            "classes": [
                {"name": "Customer", "properties": ["key", "email", "name"]},
                {"name": "Order", "properties": ["number", "customer_key"]},
            ],
            "property_defs": [
                {"name": "key", "type": "Text"},
                {"name": "email", "type": "Text"},
                {"name": "name", "type": "Text"},
                {"name": "number", "type": "Text"},
                {"name": "customer_key", "type": "Text"},
            ],
            "mappings": [
                {"source": "kernel", "physical_type": "crm_customers", "class": "Customer",
                 "property_map": {"cust_id": "key", "email_address": "email", "full_name": "name"}},
                {"source": "kernel", "physical_type": "crm_orders", "class": "Order",
                 "property_map": {"order_no": "number", "buyer": "customer_key"}},
            ],
        }}),
    )
    .expect("save v2");
}

/// A program over a class reads every source mapped to it, in the class's names, as a query
/// does; a program over a physical type reads it as written.
#[test]
fn a_program_reads_a_class_through_the_ontology() {
    let _serial = crate::http::ontology_serial();
    let k = two_source_store("prog-class");
    let deploy = |name: &str, body: &str| -> String {
        crate::tools::tool_deploy_program(
            &k,
            &json!({"subject": "admin", "roles": ["admin"], "name": name, "body": body, "language": "aikoql"}),
        )
        .expect("deploy")["koid"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let run = |koid: &str| {
        crate::tools::tool_execute_program(
            &k,
            &json!({"subject": "admin", "roles": ["admin"], "koid": koid}),
        )
        .expect("runs")
    };
    let r = run(&deploy("customers", "MATCH Customer ORDER BY key RETURN *"));
    let keys: Vec<&J> = r["results"]
        .as_array()
        .unwrap_or_else(|| panic!("{r}"))
        .iter()
        .map(|row| &row["properties"]["key"])
        .collect();
    assert_eq!(
        keys,
        [
            &json!("c1"),
            &json!("c2"),
            &json!("c3"),
            &json!("s1"),
            &json!("s2")
        ],
        "{r}"
    );
    assert_eq!(r["count"], 5, "{r}");
    assert_eq!(r["results"][0]["class"], "Customer", "{r}");
    let raw = run(&deploy("crm", "MATCH crm_customers RETURN *"));
    assert_eq!(raw["count"], 3, "{raw}");
}

/// A cached skill is compiled against the ontology it ran under: once a new version maps the
/// class differently, the next run compiles again and reads what the new version maps.
#[test]
fn a_cached_skill_recompiles_when_the_ontology_changes() {
    let _serial = crate::http::ontology_serial();
    let k = two_source_store("prog-cache");
    crate::tools::tool_deploy_program(
        &k,
        &json!({"subject": "admin", "roles": ["admin"], "name": "AllCustomers",
                "body": "MATCH Customer RETURN *", "language": "aikoql"}),
    )
    .expect("deploy");
    let agent = crate::tools::tool_deploy_agent(
        &k,
        &json!({"subject": "admin", "roles": ["admin"], "name": "lister", "prompt": "list",
                "skills": ["AllCustomers"]}),
    )
    .expect("agent");
    let koid = crate::KOID::from_hex(agent["koid"].as_str().unwrap()).unwrap();
    let cache = crate::knowledge_runtime::ProgramCache::new();
    let subject = crate::Subject::with_roles("admin", &["admin"]);
    let run = || {
        crate::knowledge_runtime::execute_agent(&k, &koid, &subject, Some(&cache))
            .expect("runs")
            .join("\n")
    };
    let first = run();
    assert!(first.contains("OK: 5 results"), "{first}");
    let again = run();
    assert!(
        again.contains("(cache hit)") && again.contains("OK: 5 results"),
        "{again}"
    );
    without_the_shop(&k);
    let after = run();
    assert!(
        !after.contains("(cache hit)"),
        "a new ontology version compiles again: {after}"
    );
    assert!(after.contains("OK: 3 results"), "{after}");
}

/// PREPARE validates a query the way QUERY compiles it: through the session's ontology.
#[test]
fn prepare_refuses_what_the_ontology_refuses() {
    let _serial = crate::http::ontology_serial();
    let _k = two_source_store("prepare");
    let roles = vec!["admin".to_string()];
    let p = |q: &str| crate::native::prepare(q, "admin", &roles, None);
    assert_eq!(p("MATCH Customer RETURN *")["prepared"], true);
    let grouped = p("MATCH Customer GROUP BY key, COUNT(*) RETURN *");
    assert_eq!(grouped["prepared"], false, "{grouped}");
    assert!(
        grouped["error"].as_str().unwrap().contains("AIKOQL1036"),
        "{grouped}"
    );
}

/// After a JOIN, ORDER BY and GROUP BY read the left row: a key only the joined class has would
/// read null on every row, so it is refused (AIKOQL1037) rather than answered in scan order or as
/// one null group. A key the left class has still runs.
#[test]
fn ordering_or_grouping_by_a_joined_class_field_is_refused() {
    let _serial = crate::http::ontology_serial();
    let k = two_source_store("join-right-key");
    for q in [
        "MATCH Order JOIN Customer ON customer_key == key ORDER BY name RETURN *",
        "MATCH Order JOIN Customer ON customer_key == key ORDER BY full_name RETURN *",
        "MATCH Order LEFT JOIN Customer ON customer_key == key GROUP BY email, COUNT(*) RETURN *",
        "MATCH Order JOIN Customer ON customer_key == key GROUP BY customer_key, COUNT(name) RETURN *",
    ] {
        let reply = rest(&k, q, &admin(), Mode::Semantic);
        let e = reply["error"].as_str().unwrap_or_else(|| panic!("{q}: {reply}"));
        assert!(e.contains("AIKOQL1037"), "{q}: {e}");
    }
    let ok = rest(
        &k,
        "MATCH Order JOIN Customer ON customer_key == key ORDER BY number RETURN *",
        &admin(),
        Mode::Semantic,
    );
    assert!(ok["results"].is_array(), "{ok}");
}

/// AIKOQL-004: a MATCH type nothing knows is an error with a stable code; a known type with no
/// matching row is a successful empty answer; another tenant's type is exactly as unknown as one
/// that never existed, so the error says nothing about what the other tenant stores.
#[test]
fn an_unknown_match_type_is_an_error_and_a_known_empty_one_is_not() {
    let _serial = crate::http::ontology_serial();
    let k = crate::tests::m2_kernel("unknown-type");
    crate::tools::tool_save_ontology(
        &k,
        &json!({"subject": "admin", "roles": ["admin"], "tenant": "acme", "definition": {
            "namespace": "acme", "version": "1",
            "classes": [{"name": "Vacancy", "properties": ["title"]}],
            "property_defs": [{"name": "title", "type": "Text"}],
            "mappings": [{"source": "kernel", "physical_type": "acme_vacancies", "class": "Vacancy",
                          "property_map": {"t": "title"}}],
        }}),
    )
    .expect("acme ontology");
    crate::tools::tool_remember(
        &k,
        &json!({"subject": "admin", "roles": ["admin"], "tenant": "acme",
                "type_name": "probe_object", "properties": {"probe_name": "a"}}),
    )
    .unwrap();
    let ask = |tenant: &str, q: &str| {
        crate::tools::query::tool_aikoql(
            &k,
            &json!({"query": q, "subject": "ann", "roles": ["admin"], "tenant": tenant}),
        )
    };
    let code = |e: String| crate::error_codes::wrap_result(Err(e))["error"]["code"].clone();
    // known, with rows
    let rows = ask("acme", "MATCH probe_object RETURN *").unwrap();
    assert_eq!(rows["results"].as_array().map(Vec::len), Some(1), "{rows}");
    // known, no row matches: a successful empty answer
    let empty = ask(
        "acme",
        r#"MATCH probe_object WHERE probe_name == "zzz" RETURN *"#,
    )
    .unwrap();
    assert_eq!(empty["results"], json!([]), "{empty}");
    // an ontology class with no objects yet is known too
    let class = ask("acme", "MATCH Vacancy RETURN *").unwrap();
    assert_eq!(class["results"], json!([]), "{class}");
    // unknown: an error with a stable code, never an empty answer
    let unknown = ask("acme", "MATCH ProbeTypeThatDoesNotExist RETURN *").unwrap_err();
    assert_eq!(
        code(unknown.clone()),
        "UNKNOWN_ONTOLOGY_CONCEPT",
        "{unknown}"
    );
    // another tenant's stored type and class read exactly like a name nobody uses
    let shape = |e: String, name: &str| e.replace(name, "<T>");
    let never = shape(
        ask("globex", "MATCH nobody_uses_this RETURN *").unwrap_err(),
        "nobody_uses_this",
    );
    for theirs in ["probe_object", "Vacancy", "acme_vacancies"] {
        let e = ask("globex", &format!("MATCH {theirs} RETURN *")).unwrap_err();
        assert_eq!(shape(e, theirs), never, "{theirs}");
    }
    // a registered schema counts as known store-wide; that is no signal only because a tenant
    // can never register one
    assert!(crate::authz::check_server_wide(Some("acme"), "register_schema").is_err());
    // the streaming query answers the same
    let streamed = crate::tools::query::execute_stream_query(
        &k,
        "MATCH ProbeTypeThatDoesNotExist RETURN *",
        "ann",
        &["admin".to_string()],
        Some("acme"),
        Mode::Semantic,
    );
    assert!(streamed.is_err(), "streamed unknown type: {streamed:?}");
    // the REST query answers the same
    let acme = crate::Subject::scoped("ann".into(), vec!["admin".into()], Some("acme".into()));
    let rest = crate::http::aikoql_endpoint(
        &k,
        "MATCH ProbeTypeThatDoesNotExist RETURN *",
        &acme,
        Some("acme"),
        &crate::OntologyRegistry::empty(),
        Mode::Semantic,
    )
    .unwrap_err();
    assert_eq!(code(rest.clone()), "UNKNOWN_ONTOLOGY_CONCEPT", "{rest}");
    // forgetting every object of a type leaves it known: an empty answer, not an error
    let gone = crate::tools::tool_remember(
        &k,
        &json!({"subject": "admin", "roles": ["admin"], "tenant": "acme",
                "type_name": "probe_gone", "properties": {"probe_name": "g"}}),
    )
    .unwrap();
    crate::tools::tool_forget(
        &k,
        &json!({"subject": "admin", "roles": ["admin"], "tenant": "acme", "koid": gone["koid"]}),
    )
    .unwrap();
    let forgotten = ask("acme", "MATCH probe_gone RETURN *").unwrap();
    assert_eq!(forgotten["results"], json!([]), "{forgotten}");
}

/// AIKOQL-004 follow-up: the built-in `aikoql:` types are known before they hold an object —
/// the product defines that namespace, so naming one says nothing about any tenant. Studio's
/// reconcile panel asks for `aikoql:contradiction` on a store that may have none.
#[test]
fn a_built_in_type_with_no_objects_is_an_empty_answer() {
    let _serial = crate::http::ontology_serial();
    let k = crate::tests::m2_kernel("builtin-empty");
    let q = r#"MATCH aikoql:contradiction WHERE class == "Customer" RETURN *"#;
    let mcp = crate::tools::query::tool_aikoql(
        &k,
        &json!({"query": q, "subject": "ann", "roles": ["admin"], "tenant": "acme"}),
    )
    .expect("MCP: a built-in type is known");
    assert_eq!(mcp["results"], json!([]), "{mcp}");
    let acme = crate::Subject::scoped("ann".into(), vec!["admin".into()], Some("acme".into()));
    let rest = crate::http::aikoql_endpoint(
        &k,
        q,
        &acme,
        Some("acme"),
        &crate::OntologyRegistry::empty(),
        Mode::Semantic,
    )
    .expect("REST: a built-in type is known");
    let rest: serde_json::Value = serde_json::from_str(&rest).unwrap();
    assert_eq!(rest["results"], json!([]), "{rest}");
}

/// AIKOQL-003: asking for semantic mode over a type no ontology class covers says so, with a
/// stable code; leaving the mode out, or asking for raw, changes nothing.
#[test]
fn an_explicit_semantic_mode_with_no_class_says_it_was_not_applied() {
    let _serial = crate::http::ontology_serial();
    let k = crate::tests::m2_kernel("semantic-unapplied");
    crate::tools::tool_remember(
        &k,
        &json!({"subject": "admin", "roles": ["admin"], "type_name": "loose_rows", "properties": {"n": "1"}}),
    )
    .unwrap();
    let ask = |extra: J| {
        let mut args =
            json!({"query": "MATCH loose_rows RETURN *", "subject": "admin", "roles": ["admin"]});
        for (key, v) in extra.as_object().unwrap() {
            args[key] = v.clone();
        }
        crate::tools::query::tool_aikoql(&k, &args).unwrap()
    };
    let semantic = ask(json!({"mode": "semantic"}));
    assert_eq!(
        semantic["results"].as_array().map(Vec::len),
        Some(1),
        "{semantic}"
    );
    assert_eq!(semantic["warnings"][0]["code"], "AIKOQL1054", "{semantic}");
    assert!(
        semantic["warnings"][0]["message"]
            .as_str()
            .unwrap_or("")
            .contains("loose_rows"),
        "{semantic}"
    );
    for quiet in [json!({}), json!({"mode": "raw"})] {
        let out = ask(quiet.clone());
        assert!(out.get("warnings").is_none(), "{quiet}: {out}");
    }
}

/// PR 13 C4 (AIKOQL-002): explain and the ordinary response agree — the same mapping fields;
/// a TRAVERSE and a physical type carry no provenance block; a masked answer's provenance is
/// identical (names are schema, never values).
#[test]
fn explain_and_the_ordinary_response_agree_and_unmapped_surfaces_carry_none() {
    let _serial = crate::http::ontology_serial();
    let k = two_source_store("prov-agree");
    let (_, version) = active_global(&k);
    crate::tools::tool_save_ontology(
        &k,
        &json!({"subject": "admin", "roles": ["admin"], "expected_version": version, "definition": {
            "namespace": "global", "version": "2",
            "classes": [{"name": "Customer", "properties": ["key", "email", "name"]}],
            "property_defs": [
                {"name": "key", "type": "Text"},
                {"name": "email", "type": "Text"},
                {"name": "name", "type": "Text"},
            ],
            "mappings": [
                {"source": "kernel", "physical_type": "crm_customers", "class": "Customer",
                 "property_map": {"cust_id": "key", "email_address": "email", "full_name": "name"}},
                {"source": "kernel", "physical_type": "shop_clients", "class": "Customer",
                 "property_map": {"client_no": "key", "mail": "email", "name": "name"}},
            ],
        }}),
    )
    .expect("ontology");
    let reply = rest(&k, "MATCH Customer RETURN *", &admin(), Mode::Semantic);
    let compiled = crate::semantic_query::compile(
        "MATCH Customer RETURN *",
        &admin(),
        None,
        &crate::OntologyRegistry::empty(),
    )
    .unwrap();
    let exp = crate::semantic_query::explain(&compiled);
    // agreement: the ordinary mappings equal the explain's per-plan mappings
    let ordinary = reply["provenance"]["mappings"].as_array().unwrap();
    let explained: Vec<&J> = exp["plans"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["source"].is_string())
        .collect();
    assert_eq!(ordinary.len(), explained.len(), "{exp}");
    for (o, e) in ordinary.iter().zip(explained) {
        for k in ["source", "physical_type", "class", "names"] {
            assert_eq!(&o[k], &e[k], "agree on {k}: {o} vs {e}");
        }
    }
    assert_eq!(
        exp["ontology"]["semantic_version"], reply["provenance"]["ontology"]["semantic_version"],
        "explain and the response name the same ontology: {exp}"
    );
    // a class with no mappings carries no provenance block
    let (_, ver3) = active_global(&k);
    crate::tools::tool_save_ontology(
        &k,
        &json!({"subject": "admin", "roles": ["admin"], "expected_version": ver3, "definition": {
            "namespace": "global", "version": "3",
            "classes": [
                {"name": "Customer", "properties": ["key", "email", "name"]},
                {"name": "Vendor", "properties": ["key", "email"]},
            ],
            "property_defs": [
                {"name": "key", "type": "Text"},
                {"name": "email", "type": "Text"},
                {"name": "name", "type": "Text"},
            ],
            "mappings": [
                {"source": "kernel", "physical_type": "crm_customers", "class": "Customer",
                 "property_map": {"cust_id": "key", "email_address": "email", "full_name": "name"}},
            ],
        }}),
    )
    .unwrap();
    let nomap = rest(&k, "MATCH Vendor RETURN *", &admin(), Mode::Semantic);
    assert!(nomap.get("provenance").is_none(), "{nomap}");
    // a TRAVERSE and a physical type carry no provenance block
    let traverse = rest(&k, "TRAVERSE Customer RETURN *", &admin(), Mode::Semantic);
    assert!(traverse.get("provenance").is_none(), "{traverse}");
    let physical = rest(&k, "MATCH crm_customers RETURN *", &admin(), Mode::Semantic);
    assert!(physical.get("provenance").is_none(), "{physical}");
    // a masked answer's provenance is identical: the names are schema, never values
    k.deploy_property_policy(
        "hide-emails",
        "deny",
        "masked-reader",
        "read",
        "crm_customers",
        "properties",
        &aikoql_kernel::Value::List(vec![aikoql_kernel::Value::Text("email_address".into())]),
        &crate::Subject::with_roles("admin", &["admin"]),
    )
    .unwrap();
    // captured at the CURRENT ontology version (v3 after the no-mapping save above)
    let full = rest(&k, "MATCH Customer RETURN *", &admin(), Mode::Semantic)["provenance"].clone();
    let masked_subject = crate::Subject::with_roles("m", &["masked-reader"]);
    let masked = crate::semantic_query::compile(
        "MATCH Customer RETURN *",
        &masked_subject,
        None,
        &crate::OntologyRegistry::empty(),
    )
    .and_then(|c| {
        crate::semantic_query::run(
            &k,
            &c,
            Mode::Semantic,
            crate::semantic_query::Shape {
                extensions: false,
                per_row_provenance: false,
            },
            None,
        )
        .map(|a| a.to_json())
    })
    .expect("the masked reader can query");
    // the deny is in force: the masked reader sees no rows (the rows are unreadable), yet the
    // provenance is byte-identical — it names schema, never a value
    assert!(
        masked["results"].as_array().unwrap().is_empty(),
        "the deny really masks: {masked}"
    );
    assert_eq!(
        masked["provenance"], full,
        "masked provenance is unchanged: {masked}"
    );
}

/// PR 13 C2 (AIKOQL-002): a JOIN's provenance names the query-written ON keys and the kind,
/// with the right side's mappings under `joined`; the left mappings stay in `mappings`. A
/// physical right side carries no join record, and a physical LEFT side with a mapped right
/// side still carries the block — nothing fabricated, nothing dropped.
#[test]
fn a_join_provenance_names_the_on_keys_and_the_joined_mappings() {
    let _serial = crate::http::ontology_serial();
    let k = two_source_store("join-prov");
    let (_, version) = active_global(&k);
    crate::tools::tool_save_ontology(
        &k,
        &json!({"subject": "admin", "roles": ["admin"], "expected_version": version, "definition": {
            "namespace": "global", "version": "2",
            "classes": [
                {"name": "Customer", "properties": ["key", "email", "name"]},
                {"name": "Order", "properties": ["number", "customer_key"]},
            ],
            "property_defs": [
                {"name": "key", "type": "Text"},
                {"name": "email", "type": "Text"},
                {"name": "name", "type": "Text"},
                {"name": "number", "type": "Text"},
                {"name": "customer_key", "type": "Text"},
            ],
            "mappings": [
                {"source": "kernel", "physical_type": "crm_customers", "class": "Customer",
                 "property_map": {"cust_id": "key", "email_address": "email", "full_name": "name"}},
                {"source": "kernel", "physical_type": "shop_clients", "class": "Customer",
                 "property_map": {"client_no": "key", "mail": "email", "name": "name"}},
                {"source": "kernel", "physical_type": "crm_orders", "class": "Order",
                 "property_map": {"order_no": "number", "buyer": "customer_key"}},
                {"source": "kernel", "physical_type": "shop_orders", "class": "Order",
                 "property_map": {"ref": "number", "client": "customer_key"}},
            ],
        }}),
    )
    .expect("orders in two sources");
    let reply = rest(
        &k,
        "MATCH Order JOIN Customer ON customer_key == key RETURN *",
        &admin(),
        Mode::Semantic,
    );
    let prov = &reply["provenance"];
    assert!(prov.is_object(), "{reply}");
    // the left mappings in plan order, the right mappings under the join
    let mappings = prov["mappings"].as_array().expect("mappings");
    assert_eq!(mappings.len(), 2, "{prov}");
    assert_eq!(mappings[0]["physical_type"], json!("crm_orders"), "{prov}");
    assert_eq!(mappings[1]["physical_type"], json!("shop_orders"), "{prov}");
    let joins = prov["joins"].as_array().expect("joins");
    assert_eq!(joins.len(), 1, "{prov}");
    let j = &joins[0];
    assert_eq!(j["kind"], json!("inner"), "{prov}");
    assert_eq!(j["on_left"], json!("customer_key"), "{prov}");
    assert_eq!(j["on_right"], json!("key"), "{prov}");
    let joined = j["joined"].as_array().expect("joined mappings");
    assert_eq!(joined.len(), 2, "{prov}");
    assert_eq!(joined[0]["physical_type"], json!("crm_customers"), "{prov}");
    assert_eq!(joined[1]["physical_type"], json!("shop_clients"), "{prov}");
    // a physical right side: no join record, nothing fabricated
    let raw_right = rest(
        &k,
        "MATCH Order JOIN crm_customers ON customer_key == cust_id RETURN *",
        &admin(),
        Mode::Semantic,
    );
    let prov = &raw_right["provenance"];
    assert!(
        prov.get("joins").is_none() || prov["joins"].as_array().unwrap().is_empty(),
        "{prov}"
    );
    // a physical LEFT side with a mapped right side: the block survives — the join record
    // carries the right mappings, and the left adds no fabricated mapping
    let mixed = rest(
        &k,
        "MATCH crm_orders JOIN Customer ON buyer == key RETURN *",
        &admin(),
        Mode::Semantic,
    );
    let prov = &mixed["provenance"];
    assert!(
        prov.is_object(),
        "the block survives a physical left side: {mixed}"
    );
    assert_eq!(prov["mappings"].as_array().unwrap().len(), 0, "{prov}");
    let joins = prov["joins"].as_array().expect("joins");
    assert_eq!(joins.len(), 1, "{prov}");
    assert_eq!(joins[0]["on_left"], json!("buyer"), "{prov}");
    assert_eq!(joins[0]["joined"].as_array().unwrap().len(), 2, "{prov}");
}

/// PR 13 C4: a tenant without its own ontology queries the GLOBAL one — the provenance names
/// the global ontology, never anything fabricated for the tenant.
#[test]
fn a_tenant_without_its_own_ontology_names_the_global_one() {
    let _serial = crate::http::ontology_serial();
    let k = crate::tests::m2_kernel("global-fallback");
    crate::tools::tool_save_ontology(
        &k,
        &json!({"subject": "admin", "roles": ["admin"], "definition": {
            "namespace": "global", "version": "1",
            "classes": [{"name": "Customer", "properties": ["key", "email"]}],
            "property_defs": [
                {"name": "key", "type": "Text"},
                {"name": "email", "type": "Text"},
            ],
            "mappings": [{"source": "kernel", "physical_type": "customers", "class": "Customer",
                          "property_map": {"cust_id": "key", "mail": "email"}}],
        }}),
    )
    .expect("global ontology");
    let other = crate::Subject::scoped("eve".into(), vec!["admin".into()], Some("other".into()));
    let reply = rest(&k, "MATCH Customer RETURN *", &other, Mode::Semantic);
    let prov = &reply["provenance"];
    assert!(prov.is_object(), "{reply}");
    assert_eq!(
        prov["ontology"]["version"],
        json!(1),
        "the global ontology: {prov}"
    );
    assert_eq!(prov["mappings"][0]["class"], json!("Customer"), "{prov}");
}

/// P1-3 (AIKOQL-002): opt-in `provenance: "row"` carries each mapped row's source mapping and
/// source row id; the ordinary answer stays exactly as it was, and the row-set provenance block
/// is untouched.
#[test]
fn per_row_provenance_carries_source_mapping_and_row_id() {
    let _serial = crate::http::ontology_serial();
    let k = crate::tests::m2_kernel("per-row-provenance");
    crate::tools::tool_save_ontology(
        &k,
        &json!({"subject": "admin", "roles": ["admin"], "definition": {
            "namespace": "global", "version": "1",
            "classes": [{"name": "Customer", "properties": ["key", "email"]}],
            "property_defs": [
                {"name": "key", "type": "Text"},
                {"name": "email", "type": "Text"},
            ],
            "mappings": [
                {"source": "kernel", "physical_type": "crm_customers", "class": "Customer",
                 "property_map": {"cust_id": "key", "email_address": "email"},
                 "identity": ["cust_id"]},
            ],
        }}),
    )
    .expect("ontology");
    for (id, email) in [("c1", "ann@crm.io"), ("c2", "bob@crm.io")] {
        crate::tools::tool_remember(
            &k,
            &json!({"subject": "admin", "roles": ["admin"], "type_name": "crm_customers",
                    "properties": {"cust_id": id, "email_address": email}}),
        )
        .expect("remember");
    }

    let plain = crate::tools::query::tool_aikoql(
        &k,
        &json!({"query": "MATCH Customer RETURN *", "subject": "admin", "roles": ["admin"]}),
    )
    .unwrap();
    for r in plain["results"].as_array().unwrap() {
        assert!(
            r.get("source_mapping").is_none(),
            "plain row must stay bare: {r}"
        );
        assert!(
            r.get("source_row_id").is_none(),
            "plain row must stay bare: {r}"
        );
    }

    let rowed = crate::tools::query::tool_aikoql(
        &k,
        &json!({"query": "MATCH Customer RETURN *", "subject": "admin", "roles": ["admin"],
                "provenance": "row"}),
    )
    .unwrap();
    let rows = rowed["results"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{rowed}");
    for r in rows {
        assert_eq!(
            r["source_mapping"],
            json!({"source": "kernel", "physical_type": "crm_customers", "class": "Customer"}),
            "{r}"
        );
        assert!(
            r.get("source_row_id").is_some(),
            "a row with an identity key names it: {r}"
        );
    }
    let ids: Vec<String> = rows
        .iter()
        .map(|r| r["source_row_id"].as_str().unwrap().to_string())
        .collect();
    assert!(ids.contains(&"c1".into()), "{ids:?}");
    assert!(ids.contains(&"c2".into()), "{ids:?}");
    // the row-set provenance block is still present and unchanged by the opt-in
    assert_eq!(
        rowed["provenance"]["mappings"][0]["class"],
        json!("Customer"),
        "{rowed}"
    );
}

/// P1-1 (storage mode): a mapping's declared `storage` mode is named in the row-set
/// provenance block (and defaults to `materialized` when undeclared).
#[test]
fn a_mapping_storage_mode_is_named_in_row_set_provenance() {
    let _serial = crate::http::ontology_serial();
    let k = crate::tests::m2_kernel("storage-provenance");
    crate::tools::tool_save_ontology(
        &k,
        &json!({"subject": "admin", "roles": ["admin"], "definition": {
            "namespace": "global", "version": "1",
            "classes": [{"name": "Customer", "properties": ["key"]}],
            "property_defs": [{"name": "key", "type": "Text"}],
            "mappings": [
                {"source": "kernel", "physical_type": "crm_customers", "class": "Customer",
                 "property_map": {"cust_id": "key"}, "storage": "federated"},
            ],
        }}),
    )
    .expect("ontology");
    crate::tools::tool_remember(
        &k,
        &json!({"subject": "admin", "roles": ["admin"], "type_name": "crm_customers",
                "properties": {"cust_id": "c1"}}),
    )
    .expect("row");

    let answer = crate::tools::query::tool_aikoql(
        &k,
        &json!({"query": "MATCH Customer RETURN *", "subject": "admin", "roles": ["admin"]}),
    )
    .unwrap();
    assert_eq!(
        answer["provenance"]["mappings"][0]["storage"],
        json!("federated"),
        "{answer}"
    );

    // the default remains materialized when the mapping declares nothing
    let plain = crate::tools::query::tool_aikoql(
        &crate::semantic_query_tests::two_source_store("storage-default"),
        &json!({"query": "MATCH Customer RETURN *", "subject": "admin", "roles": ["admin"]}),
    )
    .unwrap();
    assert_eq!(
        plain["provenance"]["mappings"][0]["storage"],
        json!("materialized"),
        "{plain}"
    );
}

// ---- P1-3 / P1-1 red-team: adversarial tests that try to break the new surfaces. ----

/// An unknown `provenance` value is refused, never silently treated as "no per-row
/// provenance" (a typo like "rows" must not vanish without a trace).
#[test]
fn red_team_provenance_unknown_value_is_refused() {
    let _serial = crate::http::ontology_serial();
    let k = crate::tests::m2_kernel("rt-provenance-arg");
    let err = crate::tools::query::tool_aikoql(
        &k,
        &json!({"query": "MATCH Customer RETURN *", "subject": "admin", "roles": ["admin"],
                "provenance": "rows"}),
    )
    .unwrap_err();
    assert!(err.contains("provenance"), "{err}");
    let err = crate::tools::query::tool_aikoql(
        &k,
        &json!({"query": "MATCH Customer RETURN *", "subject": "admin", "roles": ["admin"],
                "provenance": 7}),
    )
    .unwrap_err();
    assert!(err.contains("provenance"), "{err}");
}

/// `provenance: "row"` never fabricates per-row fields on a raw query: the raw surface
/// stays exactly as it always was.
#[test]
fn red_team_provenance_row_never_leaks_into_raw_mode() {
    let _serial = crate::http::ontology_serial();
    let k = crate::semantic_query_tests::two_source_store("rt-raw");
    let raw = crate::tools::query::tool_aikoql(
        &k,
        &json!({"query": "MATCH crm_customers RETURN *", "mode": "raw", "provenance": "row",
                "subject": "admin", "roles": ["admin"]}),
    )
    .unwrap();
    for r in raw["results"].as_array().unwrap() {
        assert!(
            r.get("source_mapping").is_none(),
            "raw row must stay bare: {r}"
        );
        assert!(
            r.get("source_row_id").is_none(),
            "raw row must stay bare: {r}"
        );
    }
}

/// A composite identity is emitted only when every declared column is present and non-null:
/// a partial row id is not a row id (it can collide), so it is omitted, never guessed.
#[test]
fn red_team_per_row_composite_identity_omits_incomplete_rows() {
    let _serial = crate::http::ontology_serial();
    let k = crate::tests::m2_kernel("rt-composite-identity");
    crate::tools::tool_save_ontology(
        &k,
        &json!({"subject": "admin", "roles": ["admin"], "definition": {
            "namespace": "global", "version": "1",
            "classes": [{"name": "Customer", "properties": ["key", "region"]}],
            "property_defs": [
                {"name": "key", "type": "Text"},
                {"name": "region", "type": "Text"},
            ],
            "mappings": [
                {"source": "kernel", "physical_type": "crm_customers", "class": "Customer",
                 "property_map": {"cust_id": "key", "region": "region"},
                 "identity": ["cust_id", "region"]},
            ],
        }}),
    )
    .expect("ontology");
    crate::tools::tool_remember(
        &k,
        &json!({"subject": "admin", "roles": ["admin"], "type_name": "crm_customers",
                "properties": {"cust_id": "c1", "region": "north"}}),
    )
    .expect("complete row");
    crate::tools::tool_remember(
        &k,
        &json!({"subject": "admin", "roles": ["admin"], "type_name": "crm_customers",
                "properties": {"cust_id": "c2"}}),
    )
    .expect("row missing a composite part");

    let rowed = crate::tools::query::tool_aikoql(
        &k,
        &json!({"query": "MATCH Customer RETURN *", "subject": "admin", "roles": ["admin"],
                "provenance": "row"}),
    )
    .unwrap();
    let rows = rowed["results"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{rowed}");
    let ids: Vec<Option<String>> = rows
        .iter()
        .map(|r| {
            r.get("source_row_id")
                .and_then(|v| v.as_str())
                .map(String::from)
        })
        .collect();
    // the complete row names both parts in key order; the incomplete row omits the id
    assert!(ids.contains(&Some("c1|north".into())), "{ids:?}");
    assert!(
        ids.contains(&None),
        "an incomplete identity must omit source_row_id: {ids:?}"
    );
}

/// P1-1: a mapping's recorded import freshness is named in the row-set provenance block.
#[test]
fn a_mapping_freshness_is_named_in_row_set_provenance() {
    use aikoql_kernel::Value;
    use std::collections::BTreeMap;
    let _serial = crate::http::ontology_serial();
    let k = crate::tests::m2_kernel("freshness-provenance");
    crate::tools::tool_save_ontology(
        &k,
        &json!({"subject": "admin", "roles": ["admin"], "definition": {
            "namespace": "global", "version": "1",
            "classes": [{"name": "Item", "properties": ["id"]}],
            "property_defs": [{"name": "id", "type": "Text"}],
            "mappings": [
                {"source": "crm", "physical_type": "crm:items", "class": "Item", "property_map": {}},
            ],
        }}),
    )
    .expect("ontology");
    crate::tools::tool_remember(
        &k,
        &json!({"subject": "admin", "roles": ["admin"], "type_name": "crm:items",
                "properties": {"id": "1"}}),
    )
    .expect("row");
    let subject = crate::Subject::with_roles("admin", &["admin"]).internal();
    let mut props = BTreeMap::new();
    props.insert("source".into(), Value::Text("crm".into()));
    props.insert("physical_type".into(), Value::Text("crm:items".into()));
    props.insert("run_id".into(), Value::Text("r1".into()));
    props.insert("truncated".into(), Value::Bool(true));
    props.insert("imported".into(), Value::Int(3));
    props.insert("as_of_ms".into(), Value::Int(123));
    k.write_source_freshness(&subject, "crm", "crm:items", props)
        .unwrap();

    let answer = crate::tools::query::tool_aikoql(
        &k,
        &json!({"query": "MATCH Item RETURN *", "subject": "admin", "roles": ["admin"]}),
    )
    .unwrap();
    assert_eq!(
        answer["provenance"]["mappings"][0]["freshness"]["run_id"],
        json!("r1"),
        "{answer}"
    );
    assert_eq!(
        answer["provenance"]["mappings"][0]["freshness"]["truncated"],
        json!(true),
        "{answer}"
    );
}

/// P1-1: a `cached` mapping past its TTL is reported stale in the query-provenance block.
#[test]
fn a_cached_mapping_past_its_ttl_is_stale_in_provenance() {
    use aikoql_kernel::Value;
    use std::collections::BTreeMap;
    let _serial = crate::http::ontology_serial();
    let k = crate::tests::m2_kernel("stale-provenance");
    crate::tools::tool_save_ontology(
        &k,
        &json!({"subject": "admin", "roles": ["admin"], "definition": {
            "namespace": "global", "version": "1",
            "classes": [{"name": "Item", "properties": ["id"]}],
            "property_defs": [{"name": "id", "type": "Text"}],
            "mappings": [
                {"source": "crm", "physical_type": "crm:items", "class": "Item",
                 "property_map": {}, "storage": "cached", "ttl_secs": 1, "watermark": "updated_at"},
            ],
        }}),
    )
    .expect("ontology");
    crate::tools::tool_remember(
        &k,
        &json!({"subject": "admin", "roles": ["admin"], "type_name": "crm:items",
                "properties": {"id": "1"}}),
    )
    .expect("row");
    let subject = crate::Subject::with_roles("admin", &["admin"]).internal();
    let mut props = BTreeMap::new();
    props.insert("source".into(), Value::Text("crm".into()));
    props.insert("physical_type".into(), Value::Text("crm:items".into()));
    props.insert("run_id".into(), Value::Text("r1".into()));
    props.insert("truncated".into(), Value::Bool(false));
    props.insert("imported".into(), Value::Int(3));
    props.insert(
        "as_of_ms".into(),
        Value::Int(crate::sources::import::now_ms() - 10_000),
    );
    k.write_source_freshness(&subject, "crm", "crm:items", props)
        .unwrap();

    let answer = crate::tools::query::tool_aikoql(
        &k,
        &json!({"query": "MATCH Item RETURN *", "subject": "admin", "roles": ["admin"]}),
    )
    .unwrap();
    assert_eq!(
        answer["provenance"]["mappings"][0]["ttl_secs"],
        json!(1),
        "{answer}"
    );
    assert_eq!(
        answer["provenance"]["mappings"][0]["watermark"],
        json!("updated_at"),
        "{answer}"
    );
    assert_eq!(
        answer["provenance"]["mappings"][0]["freshness"]["stale"],
        json!(true),
        "{answer}"
    );
}
