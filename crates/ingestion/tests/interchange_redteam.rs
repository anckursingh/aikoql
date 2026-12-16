//! Stage-2 tests of the documented public ontology interchange adapter.

use aikoql_ingestion::interchange::{self, ossie, Format};
use serde_json::{json, Value};
use std::collections::BTreeMap;

fn import_ossie(document: &Value, allow_drop: bool) -> ossie::Import {
    let text = serde_json::to_string(document).unwrap();
    assert!(text.len() < interchange::MAX_DOCUMENT_BYTES);
    let parsed = interchange::preflight_import(Format::Ossie03, &text).unwrap();
    let bindings = BTreeMap::from([("orders".to_owned(), "registered_orders".to_owned())]);
    ossie::import(&parsed, &bindings, true, allow_drop).unwrap()
}

#[test]
fn skipped_metadata_report_respects_output_budget() {
    // One bounded input expands into repeated JSON-pointer paths in the loss report.
    for branch_count in [140, 160, 180] {
        let mut branches = serde_json::Map::new();
        for branch in 0..branch_count {
            let mut node = json!("leaf");
            for depth in (0..25).rev() {
                let key = format!(
                    "branch_{branch:03}_level_{depth:02}_abcdefghijklmnopqrstuvwxyz0123456789"
                );
                node = json!({key: node});
            }
            branches.insert(format!("metadata_{branch:03}"), node);
        }
        let document = json!({
            "version": "0.3.0.dev0", "name": "review",
            "datasets": [{"name": "orders", "source": "orders", "ai_context": branches}]
        });
        let text = serde_json::to_string(&document).unwrap();
        assert!(text.len() < interchange::MAX_DOCUMENT_BYTES);
        let parsed = interchange::preflight_import(Format::Ossie03, &text).unwrap();
        let bindings = BTreeMap::from([("orders".to_owned(), "registered_orders".to_owned())]);
        match ossie::import(&parsed, &bindings, true, true) {
            Ok(imported) => {
                let size = serde_json::to_vec(&imported.report).unwrap().len();
                assert!(size <= interchange::MAX_OUTPUT_BYTES);
            }
            Err(failure) if failure.error.code == "INTERCHANGE_OUTPUT_TOO_LARGE" => {
                assert_eq!(branch_count, 180, "unexpected budget threshold");
                return;
            }
            Err(failure) => panic!("unexpected import refusal: {:?}", failure.error),
        }
    }
    panic!("180-branch input did not trigger the report output budget");
}

#[test]
fn physical_alias_collision_is_refused_in_both_orders() {
    let fields = [
        json!({"name":"id", "expression":{"sql":"\"physical_id\""}, "datatype":"Integer"}),
        json!({"name":"other_id", "expression":{"sql":"\"physical_id\""}, "datatype":"Integer"}),
    ];
    for order in [fields.clone(), [fields[1].clone(), fields[0].clone()]] {
        let document = json!({"version":"0.3.0.dev0", "name":"review", "datasets":[{
            "name":"orders", "source":"orders", "fields":order, "primary_key":["id"]
        }]});
        let text = serde_json::to_string(&document).unwrap();
        let parsed = interchange::preflight_import(Format::Ossie03, &text).unwrap();
        let bindings = BTreeMap::from([("orders".to_owned(), "registered_orders".to_owned())]);
        let failure = ossie::import(&parsed, &bindings, true, true).unwrap_err();
        assert_eq!(failure.error.code, "INTERCHANGE_ALIAS_CONFLICT");
    }
}

#[test]
fn nested_metadata_loss_names_the_leaf_path() {
    let document = json!({"version":"0.3.0.dev0", "name":"review", "datasets":[{
        "name":"orders", "source":"orders", "fields":[{
            "name":"id", "expression":{"sql":"\"id\""}, "datatype":"Integer",
            "ai_context":{"instructions":"Use only for tests", "custom":{"nested":"discard me"}}
        }]
    }]});
    let imported = import_ossie(&document, true);
    assert!(imported.report.losses.iter().any(|entry| {
        entry.path == "/datasets/0/fields/0/ai_context/custom/nested"
            && entry.reason_code == "FIELD_METADATA_UNSUPPORTED"
    }));
}
