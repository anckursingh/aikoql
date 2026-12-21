//! Real interoperability test importing Databricks Unity Catalog OSS's
//! `examples/knowledge-demo/ontology/acme-enterprise.ttl` fixture into AIKOQL.

use aikoql_ingestion::interchange::turtle_import::import_turtle;
use aikoql_ingestion::interchange::Disposition;
use aikoql_kernel::knowledge::ontology::Cardinality;

const UC_ACME_TTL: &str = include_str!("fixtures/uc-acme-enterprise.ttl");

#[test]
fn imports_real_uc_oss_acme_enterprise_turtle_fixture_with_explicit_loss_report() {
    let imported = import_turtle("uc_acme", "acme", "1.0", UC_ACME_TTL)
        .expect("UC OSS acme-enterprise.ttl should parse cleanly");

    let def = &imported.definition;
    // Classes
    for cls in ["Customer", "RetailCustomer", "Order", "Product", "Supplier"] {
        assert!(def.classes.contains_key(cls), "missing class {cls}");
    }
    // Single inheritance preserved
    assert_eq!(
        def.classes["RetailCustomer"].parent.as_deref(),
        Some("Customer")
    );
    // Domain preserved from skos:inScheme
    assert_eq!(def.classes["Customer"].domain.as_deref(), Some("customers"));
    // Definitions preserved from skos:definition
    assert!(def.classes["Customer"]
        .description
        .as_deref()
        .is_some_and(|d| d.contains("person or company")));
    // Table mappings grounded via uc:Table / uc:fullName / rdfs:label
    assert!(def
        .mappings
        .iter()
        .any(|m| m.class == "Customer" && m.physical_type == "acme_enterprise.sales.customers"));
    assert!(def
        .mappings
        .iter()
        .any(|m| m.class == "Order" && m.physical_type == "acme_enterprise.sales.orders"));
    assert!(def.mappings.iter().any(
        |m| m.class == "Product" && m.physical_type == "acme_enterprise.supply_chain.products"
    ));
    assert!(def
        .mappings
        .iter()
        .any(|m| m.class == "Supplier"
            && m.physical_type == "acme_enterprise.supply_chain.suppliers"));
    // Datatype properties mapped with XSD types and attached to domain class
    assert_eq!(def.property_defs["accountTier"].value_type, "Text");
    assert_eq!(def.property_defs["testAccount"].value_type, "Bool");
    assert_eq!(def.property_defs["orderTotal"].value_type, "Int");
    assert!(def.classes["Customer"]
        .properties
        .contains(&"accountTier".to_string()));
    // Object property cardinality preserved (owl:FunctionalProperty -> ManyToOne)
    let placed_by = def
        .relationships
        .get(&("placedBy".into(), Some("Order".into())))
        .expect("placedBy relationship must be imported");
    assert_eq!(placed_by.cardinality, Some(Cardinality::ManyToOne));
    assert_eq!(placed_by.range.as_deref(), Some("Customer"));
    // Deliberate owl:Restriction blank node MUST be loudly reported as Dropped (zero silent drops)
    assert!(imported.report.losses.iter().any(|e| {
        e.disposition == Disposition::Dropped && e.reason_code == "TTL_OWL_RESTRICTION_DROPPED"
    }));

    // Run deterministic Ontology Health Engine on the imported UC OSS showcase ontology
    let health = aikoql_kernel::knowledge::ontology_health::evaluate_ontology_health(def);
    assert_eq!(health.total_classes, 5);
    assert_eq!(health.mapped_classes, 4);

    // Export back out to RDF Turtle and JSON-LD (measuring exact loss counts)
    let encoded = def.to_property_map();
    let ttl_out = aikoql_ingestion::interchange::graph::export(
        &encoded,
        aikoql_ingestion::interchange::Format::RdfTurtle,
        true,
        true,
    )
    .expect("RDF Turtle export of imported UC OSS ontology should succeed");
    let jsonld_out = aikoql_ingestion::interchange::graph::export(
        &encoded,
        aikoql_ingestion::interchange::Format::JsonLd,
        true,
        true,
    )
    .expect("JSON-LD export of imported UC OSS ontology should succeed");

    let count_disp = |losses: &[aikoql_ingestion::interchange::LossEntry], d: Disposition| {
        losses.iter().filter(|e| e.disposition == d).count()
    };

    let summary = serde_json::json!({
        "fixture": "uc-acme-enterprise.ttl",
        "source_bytes": UC_ACME_TTL.len(),
        "import": {
            "classes": def.classes.len(),
            "properties": def.property_defs.len(),
            "relationships": def.relationships.len(),
            "mappings": def.mappings.len(),
            "dropped": count_disp(&imported.report.losses, Disposition::Dropped),
            "dropped_reason_codes": imported.report.losses.iter().map(|e| &e.reason_code).collect::<Vec<_>>(),
        },
        "health": {
            "overall_score": health.overall_score,
            "grade": health.grade,
            "pillars": health.pillars,
            "mapped_classes": health.mapped_classes,
            "unmapped_classes": health.unmapped_classes,
            "issue_count": health.issues.len(),
        },
        "export": {
            "rdf_turtle": {
                "mapped": count_disp(&ttl_out.report.losses, Disposition::Mapped),
                "approximated": count_disp(&ttl_out.report.losses, Disposition::Approximated),
                "dropped": count_disp(&ttl_out.report.losses, Disposition::Dropped),
                "unsupported": count_disp(&ttl_out.report.losses, Disposition::Unsupported),
            },
            "jsonld": {
                "mapped": count_disp(&jsonld_out.report.losses, Disposition::Mapped),
                "approximated": count_disp(&jsonld_out.report.losses, Disposition::Approximated),
                "dropped": count_disp(&jsonld_out.report.losses, Disposition::Dropped),
                "unsupported": count_disp(&jsonld_out.report.losses, Disposition::Unsupported),
            }
        }
    });
    println!(
        "CELL3_REPORT={}",
        serde_json::to_string_pretty(&summary).unwrap()
    );
}
