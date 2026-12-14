//! RED TEAM (PR #76 @ 52706e7e, AIKOQL-005), discovery claim: "every unique group, index and
//! reference that names [a reserved column] is left out (a key with a loader's column in it is
//! no business key)". A composite PRIMARY KEY is carried per field (`is_primary_key`), not as a
//! group, so the business view drops only the reserved field and keeps a truncated key.

use aikoql_ingestion::{
    definition_from_sources, discover_connector_schema, suggest_identities, SourceInput, NO_ADMIT,
};

fn input<'a>(
    name: &'a str,
    kind: &'a str,
    meta: &'a aikoql_ingestion::ConnectorMetadata,
) -> SourceInput<'a> {
    SourceInput {
        name,
        kind,
        meta,
        admit: &NO_ADMIT,
    }
}

/// PRIMARY KEY (id, _source_row_number): `id` alone is not unique in the source (the loader
/// keeps one row per load). Discovery must not propose `[id]` as the identity.
#[test]
fn rt_composite_primary_key_with_a_reserved_column_is_no_identity() {
    let m = discover_connector_schema(
        "postgres",
        "fab",
        &[(
            "customers",
            &[
                ("id", "integer", true, false, false),
                ("_source_row_number", "bigint", true, false, false),
                ("name", "text", false, true, false),
            ][..],
        )],
        &[],
    );
    let d = definition_from_sources(&[input("fab", "postgres", &m)], &[]);
    assert_eq!(d.excluded.len(), 1, "{:?}", d.excluded);
    let identity = d.definition["mappings"][0]["identity"].clone();
    assert!(
        identity.as_array().is_none_or(|i| i.is_empty()),
        "a truncated primary key (loader column dropped) was proposed as the identity: {identity}"
    );
    let ids = suggest_identities(&[input("fab", "postgres", &m)]);
    assert!(
        !format!("{ids:?}").contains("\"id\""),
        "identity suggestion on the truncated key: {ids:?}"
    );
}

/// Control: a business-only composite key stays the identity.
#[test]
fn rt_business_composite_primary_key_stays_the_identity() {
    let m = discover_connector_schema(
        "postgres",
        "fab",
        &[(
            "lines",
            &[
                ("order_id", "integer", true, false, false),
                ("line_no", "integer", true, false, false),
                ("_source_record_hash", "text", false, false, false),
            ][..],
        )],
        &[],
    );
    let d = definition_from_sources(&[input("fab", "postgres", &m)], &[]);
    let identity = d.definition["mappings"][0]["identity"].to_string();
    assert!(
        identity.contains("order") && identity.contains("line"),
        "{identity}"
    );
}

/// MongoDB: `_id` is the identity; a composite of `_id` with a loader column is not.
#[test]
fn rt_mongodb_id_plus_reserved_column_is_no_identity() {
    let m = discover_connector_schema(
        "mongodb",
        "m",
        &[(
            "events",
            &[
                ("_id", "objectId", true, false, false),
                ("_load_batch", "int", true, false, false),
                ("kind", "string", false, true, false),
            ][..],
        )],
        &[],
    );
    let d = definition_from_sources(&[input("m", "mongodb", &m)], &[]);
    let identity = d.definition["mappings"][0]["identity"].clone();
    assert!(
        identity.as_array().is_none_or(|i| i.is_empty()),
        "a truncated composite key (_id without the loader column) was proposed: {identity}"
    );
}
