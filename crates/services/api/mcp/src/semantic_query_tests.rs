//! Queries over ontology classes: canonical names, raw mode, aliases and joins across sources.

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
        let mut reply = match crate::http::aikoql_endpoint(k, q, &subject, None, &empty) {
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
