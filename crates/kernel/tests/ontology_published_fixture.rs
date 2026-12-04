//! A real published ontology: the device-intelligence case (scripts/case-device-intelligence) discovered from
//! ClickHouse and Postgres, previewed and published through the REST routes Studio uses, read back with
//! GET /api/v1/ontology, and stored here in the kernel's property-map form. The strict decoder must read every
//! stored value of it exactly; synthetic fixtures alone cannot show that the publish path writes what the
//! decoder accepts.
//!
//! Regenerate: seed the case (its README), then
//! `ontology_bench.py run-c --bin ... --label ... --out ... --fixture <this file>` with the two URLs in the
//! environment; a rerun reproduces it byte for byte.

use aikoql_kernel::knowledge::ontology::OntologyDef;
use aikoql_kernel::PropertyMap;

fn stored() -> PropertyMap {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/ontology-published/device_intel.json");
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("published fixture {} unreadable: {e}", path.display()));
    serde_json::from_str(&text).expect("the fixture is a property map")
}

#[test]
fn the_published_device_intel_ontology_decodes_under_the_strict_rules() {
    let def = OntologyDef::from_property_map(&stored())
        .unwrap_or_else(|e| panic!("a real published ontology no longer decodes: {e:?}"));
    let mut classes: Vec<&str> = def.classes.keys().map(String::as_str).collect();
    classes.sort_unstable();
    assert_eq!(
        classes,
        [
            "Account",
            "Device",
            "DeviceActivity",
            "RiskDecision",
            "Visit"
        ]
    );
    let links: usize = def.mappings.iter().map(|m| m.links.len()).sum();
    assert_eq!(links, 5, "the five published links survive decoding");
}

#[test]
fn the_published_ontology_round_trips_through_the_codec() {
    let def = OntologyDef::from_property_map(&stored()).expect("decodes");
    let again =
        OntologyDef::from_property_map(&def.to_property_map()).expect("re-encoded form decodes");
    assert_eq!(again, def);
    assert_eq!(again.to_property_map(), def.to_property_map());
}
