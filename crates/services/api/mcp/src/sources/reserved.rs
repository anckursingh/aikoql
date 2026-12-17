//! AIKOQL-005 on the server: system, ingestion and provenance columns are never ontology
//! candidates, on any discovery path (sources/ontology preview and publish, record_discovery_run,
//! a profile run's link checks, discover_ontology over imported objects); what was left out is
//! reported by name and reason; a column the operator re-admits (`[sources.admit_reserved]`) is
//! proposed, and the re-admission is visible in the response and the audit line.

use crate::{json, J};
use aikoql_ingestion::{excluded_columns, ExcludedColumn, SourceInput, NO_ADMIT};

/// Most columns one report lists; the rest are counted in `excluded_cut` / `readmitted_cut`.
const MAX_REPORTED: usize = 1_000;

fn listed(cols: &[ExcludedColumn]) -> J {
    cols.iter()
        .take(MAX_REPORTED)
        .map(|e| {
            json!({"source": e.source, "container": e.container, "field": e.field,
                   "reason": e.reason.as_str()})
        })
        .collect()
}

/// Put what discovery left out of `inputs` (and what the operator re-admitted) on `reply`:
/// names and a reason, never a value. Returns both counts, for the audit line.
pub(crate) fn add_report(reply: &mut J, inputs: &[SourceInput]) -> (usize, usize) {
    let excluded = excluded_columns(inputs);
    let unadmitted: Vec<SourceInput> = inputs
        .iter()
        .map(|s| SourceInput {
            name: s.name,
            kind: s.kind,
            meta: s.meta,
            admit: &NO_ADMIT,
        })
        .collect();
    let readmitted: Vec<ExcludedColumn> = excluded_columns(&unadmitted)
        .into_iter()
        .filter(|e| !excluded.contains(e))
        .collect();
    reply["excluded"] = listed(&excluded);
    reply["excluded_cut"] = json!(excluded.len().saturating_sub(MAX_REPORTED));
    reply["readmitted"] = listed(&readmitted);
    reply["readmitted_cut"] = json!(readmitted.len().saturating_sub(MAX_REPORTED));
    (excluded.len(), readmitted.len())
}

/// The audit words for a report on `reply` (zeros when it has none, e.g. an error).
pub(crate) fn audit_counts(reply: &J) -> String {
    let n = |k: &str| {
        reply[k].as_array().map_or(0, Vec::len) as u64
            + reply[format!("{k}_cut")].as_u64().unwrap_or(0)
    };
    format!("excluded={} readmitted={}", n("excluded"), n("readmitted"))
}

/// Discovery over stored objects: does the operator re-admit `property` of an object of the
/// imported type `<source>:<container>`? Only the source's own tenant's objects (a global source:
/// untenanted objects), as `find_source` sees sources.
pub(crate) fn admitted_in_kb(k: &crate::Kernel) -> impl Fn(&aikoql_kernel::Metadata, &str) -> bool {
    let sources = super::configured(k);
    move |m: &aikoql_kernel::Metadata, property: &str| {
        sources.iter().any(|s| {
            s.tenant.as_deref() == m.tenant.as_deref()
                && m.type_name
                    .strip_prefix(s.name.as_str())
                    .and_then(|rest| rest.strip_prefix(':'))
                    .and_then(|container| s.admit_reserved.get(container))
                    .is_some_and(|cols| cols.iter().any(|c| c == property))
        })
    }
}

/// [`listed`] for discovery over stored objects.
pub(crate) fn listed_kb(cols: &[ExcludedColumn]) -> (J, usize) {
    (listed(cols), cols.len().saturating_sub(MAX_REPORTED))
}

#[cfg(test)]
mod tests {
    use crate::json;
    use crate::sources::import::tool_sources_import;
    use crate::sources::ontology::tool_sources_ontology;
    use crate::sources::proposals::tool_sources_proposals;
    use crate::sources::service::tool_sources_discover;
    use crate::sources::testkit::*;
    use crate::sources::{store, with_test_sources, SourceConfig};
    use crate::J;
    use std::collections::BTreeMap;

    /// Fixture A as the Fabric loader writes it: every table carries `_source_row_number` (with a
    /// unique index) and `_source_record_hash`; the business columns share a district code.
    fn fabric_db(tag: &str) -> std::path::PathBuf {
        let p = tmp_db(tag);
        make(
            &p,
            "CREATE TABLE raw_lgd_district (district_code TEXT, district_name TEXT,
                 _source_row_number INTEGER NOT NULL, _source_record_hash TEXT NOT NULL);
             CREATE UNIQUE INDEX raw_lgd_rn ON raw_lgd_district(_source_row_number);
             CREATE TABLE raw_udyam_unit (unit_id TEXT, district_code TEXT,
                 _source_row_number INTEGER NOT NULL, _source_record_hash TEXT NOT NULL);
             CREATE UNIQUE INDEX raw_udyam_rn ON raw_udyam_unit(_source_row_number);
             INSERT INTO raw_lgd_district VALUES ('D1', 'North', 1, 'h1'), ('D2', 'South', 2, 'h2');
             INSERT INTO raw_udyam_unit VALUES ('U1', 'D1', 1, 'h9'), ('U2', 'D2', 2, 'h8');",
        );
        p
    }

    fn with<R>(src: SourceConfig, db: &std::path::Path, f: impl FnOnce() -> R) -> R {
        let name = src.name.clone();
        with_test_sources(vec![src], vec![(name, conn(db))], f)
    }

    /// The response with its own report removed: nothing else may name a reserved column.
    fn without_report(mut r: J) -> String {
        if let Some(o) = r.as_object_mut() {
            o.remove("excluded");
            o.remove("readmitted");
        }
        r.to_string()
    }

    fn report(r: &J, key: &str) -> Vec<(String, String, String, String)> {
        r[key]
            .as_array()
            .unwrap_or_else(|| panic!("no {key}: {r}"))
            .iter()
            .map(|e| {
                let s = |k: &str| {
                    e[k].as_str()
                        .unwrap_or_else(|| panic!("{k}: {e}"))
                        .to_string()
                };
                (s("source"), s("container"), s("field"), s("reason"))
            })
            .collect()
    }

    fn row(c: &str, f: &str) -> (String, String, String, String) {
        ("fab".into(), c.into(), f.into(), "reserved_prefix".into())
    }

    fn last_audit(db_path: &str) -> String {
        let log = std::fs::read_to_string(crate::audit::audit_log_path(db_path)).unwrap();
        let line: J = serde_json::from_str(log.lines().last().unwrap()).unwrap();
        line["detail"].as_str().unwrap().to_string()
    }

    #[test]
    fn bb16_sources_ontology_leaves_out_loader_columns_and_reports_them() {
        let (k, db) = (kernel(), fabric_db("a005-onto"));
        let audit_db = tmp_db("a005-onto-audit");
        let audit_db = audit_db.to_str().unwrap();
        with(sqlite_source("fab", None), &db, || {
            tool_sources_discover(&k, &json!({"source": "fab"}), "x").unwrap();
            // the snapshot records the source as it is
            let src = crate::sources::find_source(&k, "fab", None).unwrap();
            let snap = store::latest_snapshot(&k, &src).unwrap().unwrap();
            assert!(snap
                .containers
                .iter()
                .all(|c| c.fields.iter().any(|f| f.name == "_source_row_number")));
            let r = tool_sources_ontology(&k, &json!({"sources": ["fab"]}), audit_db).unwrap();
            assert_eq!(
                report(&r, "excluded"),
                vec![
                    row("raw_lgd_district", "_source_record_hash"),
                    row("raw_lgd_district", "_source_row_number"),
                    row("raw_udyam_unit", "_source_record_hash"),
                    row("raw_udyam_unit", "_source_row_number"),
                ]
            );
            assert_eq!(report(&r, "readmitted"), vec![]);
            let rest = without_report(r.clone());
            assert!(!rest.contains("_source_"), "{rest}");
            assert!(!rest.contains("source_row_number"), "{rest}");
            for kept in ["district_code", "district_name", "unit_id"] {
                assert!(rest.contains(kept), "{kept}: {rest}");
            }
            // the loader's unique index is no identity, and no link joins the tables through it
            assert!(r["identities"]
                .as_array()
                .unwrap()
                .iter()
                .all(|i| !i["columns"].to_string().contains("_source")));
            let detail = last_audit(audit_db);
            assert!(detail.contains("excluded=4 readmitted=0"), "{detail}");
        });
    }

    #[test]
    fn bb16_record_discovery_run_proposes_no_loader_column() {
        let (k, db) = (kernel(), fabric_db("a005-run"));
        let audit_db = tmp_db("a005-run-audit");
        let audit_db = audit_db.to_str().unwrap();
        with(sqlite_source("fab", None), &db, || {
            tool_sources_discover(&k, &json!({"source": "fab"}), "x").unwrap();
            let r = tool_sources_proposals(&k, &json!({"sources": ["fab"]}), audit_db).unwrap();
            assert_eq!(report(&r, "excluded").len(), 4, "{r}");
            let admin = aikoql_kernel::Subject::with_roles("test", &["admin"]);
            let proposals = k
                .scan_by_type(&admin, aikoql_kernel::knowledge::proposal::PROPOSAL_TYPE)
                .unwrap();
            assert!(!proposals.is_empty());
            for p in &proposals {
                let text = format!("{:?}", p.properties);
                assert!(!text.contains("_source_"), "{text}");
            }
            assert!(last_audit(audit_db).contains("excluded=4 readmitted=0"));
        });
    }

    #[test]
    fn bb16_profile_link_checks_never_join_through_a_loader_column() {
        let (k, db) = (kernel(), fabric_db("a005-prof"));
        with(sqlite_source("fab", None), &db, || {
            let r = tool_sources_discover(&k, &json!({"source": "fab", "mode": "profile"}), "x")
                .unwrap();
            // every table shares `_source_row_number`, unique in each: before AIKOQL-005 that was
            // a verified many-to-one link between every pair of loaded tables
            let l = &r["links"];
            assert_eq!(
                (l["verified"].as_u64(), l["unverified"].as_u64()),
                (Some(0), Some(0)),
                "{r}"
            );
            let o = tool_sources_ontology(&k, &json!({"sources": ["fab"]}), "x").unwrap();
            let rest = without_report(o);
            assert!(!rest.contains("_source_"), "{rest}");
        });
    }

    /// A link check stored before AIKOQL-005, on the schema that is still current (same
    /// fingerprint), holds a verified link, a rejected link, a considered pair and a junction
    /// through `_source_row_number`. Reusing it must not bring the loader column back: what names a
    /// reserved column is left out (unless the operator re-admits it), the rest of the record
    /// stands.
    #[test]
    fn bb16_a_stored_link_check_never_brings_back_a_loader_column() {
        let legacy = |status: &str, from: &str, to: &str| {
            aikoql_ingestion::link_from_json(&json!({
                "name": "raw_lgd_district", "from": from, "to": to, "confidence": 0.9,
                "evidence": ["values"], "predicate": "raw_lgd_district",
                "join": {"from": [from], "to": [to], "cardinality": "many_to_one"},
                "signals": [], "score": 0.9,
                "verification": {"status": status, "reason": null, "method": "probe",
                                 "checked": 2, "found": 2, "observed_at": 1}
            }))
            .expect("a link as link_json writes it")
        };
        let rn = |c: &str| format!("fab.{c}._source_row_number");
        let record = crate::sources::introspect::LinkRecord {
            verified: aikoql_ingestion::Verified {
                links: vec![
                    legacy("verified", &rn("raw_udyam_unit"), &rn("raw_lgd_district")),
                    legacy(
                        "verified",
                        "fab.raw_udyam_unit.district_code",
                        "fab.raw_lgd_district.district_code",
                    ),
                ],
                rejected: vec![legacy(
                    "rejected",
                    &rn("raw_lgd_district"),
                    &rn("raw_udyam_unit"),
                )],
                junctions: vec!["fab.raw_udyam_unit".into()],
                ..Default::default()
            },
            considered: vec![(rn("raw_udyam_unit"), "fab.raw_lgd_district".into())],
            ..Default::default()
        };
        let preview = |src: SourceConfig, tag: &str| {
            let (k, db) = (kernel(), fabric_db(tag));
            with(src.clone(), &db, || {
                tool_sources_discover(&k, &json!({"source": "fab"}), "x").unwrap();
                let meta = store::latest_snapshot(&k, &src).unwrap().unwrap();
                assert!(store::record_links(&k, &src, &meta.fingerprint(), &record).unwrap());
                tool_sources_ontology(&k, &json!({"sources": ["fab"]}), "x").unwrap()
            })
        };
        let r = preview(sqlite_source("fab", None), "a005-legacy");
        let rest = without_report(r.clone());
        assert!(!rest.contains("_source_row_number"), "{rest}");
        assert_eq!(r["junctions"], json!([]), "{r}");
        assert!(
            r["links"]
                .to_string()
                .contains("fab.raw_udyam_unit.district_code"),
            "the record's business link stands: {r}"
        );
        // the operator re-admits the column in both tables: the stored link is theirs again
        let mut src = sqlite_source("fab", None);
        src.admit_reserved = ["raw_lgd_district", "raw_udyam_unit"]
            .map(|c| (c.to_string(), vec!["_source_row_number".to_string()]))
            .into();
        let r = preview(src, "a005-legacy-admit");
        // the stored, verified link itself (the name rule's own link would be unchecked)
        let stored_back = r["links"].as_array().unwrap().iter().any(|l| {
            l["from"] == json!(rn("raw_udyam_unit")) && l["verification"]["status"] == "verified"
        });
        assert!(stored_back, "re-admitted: {r}");
    }

    #[test]
    fn bb16_operator_readmits_a_reserved_column_and_the_audit_says_so() {
        let (k, db) = (kernel(), fabric_db("a005-admit"));
        let audit_db = tmp_db("a005-admit-audit");
        let audit_db = audit_db.to_str().unwrap();
        let mut src = sqlite_source("fab", None);
        src.admit_reserved = BTreeMap::from([(
            "raw_lgd_district".to_string(),
            vec!["_source_record_hash".to_string()],
        )]);
        with(src, &db, || {
            tool_sources_discover(&k, &json!({"source": "fab"}), "x").unwrap();
            let r = tool_sources_ontology(&k, &json!({"sources": ["fab"]}), audit_db).unwrap();
            assert_eq!(
                report(&r, "readmitted"),
                vec![row("raw_lgd_district", "_source_record_hash")]
            );
            assert_eq!(report(&r, "excluded").len(), 3);
            let maps = r["mappings"].to_string();
            assert!(maps.contains("_source_record_hash"), "{maps}");
            assert!(!maps.contains("_source_row_number"), "{maps}");
            assert!(last_audit(audit_db).contains("excluded=3 readmitted=1"));
        });
    }

    /// PR #76 review: a re-admission is read from the source configuration in force when the
    /// ontology is built, never from the one discovery ran under. A source recreated without it,
    /// removed, or moved to another tenant after discovery re-admits nothing.
    #[test]
    fn bb16_readmission_follows_the_source_configuration_in_force() {
        let (k, db) = (kernel(), fabric_db("a005-stale-admit"));
        let audit_db = tmp_db("a005-stale-admit-audit");
        let audit_db = audit_db.to_str().unwrap();
        let admitting = |tenant: Option<&str>| {
            let mut src = sqlite_source("fab", tenant);
            src.admit_reserved = BTreeMap::from([(
                "raw_lgd_district".to_string(),
                vec!["_source_record_hash".to_string()],
            )]);
            src
        };
        let readmits = |r: &J| r["mappings"].to_string().contains("_source_record_hash");
        with(admitting(None), &db, || {
            tool_sources_discover(&k, &json!({"source": "fab"}), "x").unwrap();
            let r = tool_sources_ontology(&k, &json!({"sources": ["fab"]}), audit_db).unwrap();
            assert!(readmits(&r), "the configured re-admission applies: {r}");
        });
        // recreated under the same name, without the re-admission
        with(sqlite_source("fab", None), &db, || {
            let r = tool_sources_ontology(&k, &json!({"sources": ["fab"]}), audit_db).unwrap();
            assert!(!readmits(&r), "{r}");
            assert!(report(&r, "readmitted").is_empty(), "{r}");
        });
        // removed
        with_test_sources(vec![], vec![], || {
            let r = tool_sources_ontology(&k, &json!({"sources": ["fab"]}), audit_db);
            assert!(r.is_err(), "{r:?}");
        });
        // moved to another tenant, still re-admitting: nothing of it reaches the untenanted scope
        with(admitting(Some("tenant-b")), &db, || {
            let r = tool_sources_ontology(&k, &json!({"sources": ["fab"]}), audit_db);
            assert!(r.as_ref().map_or(true, |r| !readmits(r)), "{r:?}");
        });
    }

    #[test]
    fn bb16_discover_ontology_over_imported_objects_leaves_out_loader_columns() {
        let (k, db) = (kernel(), fabric_db("a005-kos"));
        let mut src = sqlite_source("fab", None);
        src.admit_reserved = BTreeMap::from([(
            "raw_udyam_unit".to_string(),
            vec!["_source_record_hash".to_string()],
        )]);
        with(src, &db, || {
            tool_sources_discover(&k, &json!({"source": "fab"}), "x").unwrap();
            tool_sources_import(
                &k,
                &json!({"source": "fab", "containers": ["raw_lgd_district", "raw_udyam_unit"]}),
                "x",
            )
            .unwrap();
            let r = crate::tools::tool_discover_ontology(&k, &json!({})).unwrap();
            let got: Vec<(String, String)> = r["excluded"]
                .as_array()
                .unwrap_or_else(|| panic!("{r}"))
                .iter()
                .map(|e| {
                    (
                        e["container"].as_str().unwrap().to_string(),
                        e["field"].as_str().unwrap().to_string(),
                    )
                })
                .collect();
            // the configured source's name, not the kind (`sqlite`) the object's tag also carries
            let sources: Vec<&str> = r["excluded"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| e["source"].as_str().unwrap())
                .collect();
            assert_eq!(sources, ["fab", "fab", "fab"], "{r}");
            let pair = |c: &str, f: &str| (c.to_string(), f.to_string());
            assert_eq!(
                got,
                vec![
                    pair("fab:raw_lgd_district", "_source_record_hash"),
                    pair("fab:raw_lgd_district", "_source_row_number"),
                    pair("fab:raw_udyam_unit", "_source_row_number"),
                ]
            );
            let saved = crate::http::active_ontology_for(&k, None).unwrap().0;
            let pdefs = format!("{:?}", saved.properties.get("property_defs"));
            assert!(pdefs.contains("district_code"), "{pdefs}");
            assert!(
                pdefs.contains("_source_record_hash"),
                "re-admitted: {pdefs}"
            );
            assert!(!pdefs.contains("_source_row_number"), "{pdefs}");
        });
    }

    /// Two tenants: tenant A's source re-admits `_source_record_hash` of `fab:raw_udyam_unit`;
    /// tenant B holds objects of the same type name. B's discovery names only B's columns, and A's
    /// re-admission never applies to B's objects (nor to the platform's untenanted ones).
    #[test]
    fn bb16_readmission_is_the_owning_tenants_only_and_reports_never_cross_tenants() {
        let (k, db) = (kernel(), fabric_db("a005-tenants"));
        let mut src = sqlite_source("fab", Some("tenant-a"));
        src.admit_reserved = BTreeMap::from([(
            "raw_udyam_unit".to_string(),
            vec!["_source_record_hash".to_string()],
        )]);
        with(src, &db, || {
            let a = json!({"source": "fab", "tenant": "tenant-a"});
            tool_sources_discover(&k, &a, "x").unwrap();
            tool_sources_import(
                &k,
                &json!({"source": "fab", "tenant": "tenant-a",
                        "containers": ["raw_lgd_district", "raw_udyam_unit"]}),
                "x",
            )
            .unwrap();
            // rows an import left in tenant B and in the untenanted scope, written through the
            // importer's own path (a native write may not carry provenance tags)
            let admin = aikoql_kernel::Subject::with_roles("admin", &["admin"]);
            let sink =
                crate::imports::ImportSink::importer(&k, "b-run".into(), admin.clone(), vec![]);
            for (n, tenant) in [(1u8, Some("tenant-b")), (2, None)] {
                let mut ko = aikoql_kernel::KnowledgeObject::new(
                    aikoql_kernel::KOID([n; 16]),
                    aikoql_kernel::Metadata {
                        type_name: "fab:raw_udyam_unit".into(),
                        tenant: tenant.map(String::from),
                        schema_version: 1,
                        tags: vec!["imported".into(), "source:sqlite".into()],
                    },
                    aikoql_kernel::SecurityDescriptor {
                        owner: "admin".into(),
                        acl: vec![],
                        classification: None,
                    },
                );
                for (key, v) in [
                    ("unit_id", aikoql_kernel::Value::Text("B1".into())),
                    (
                        "_source_record_hash",
                        aikoql_kernel::Value::Text("hb".into()),
                    ),
                    ("_b_only", aikoql_kernel::Value::Int(1)),
                ] {
                    ko.properties.insert(key.into(), v);
                }
                sink.put(ko, "cli", "rows a CLI import left").unwrap();
            }
            let discover = |tenant: &str| {
                crate::tools::tool_discover_ontology(
                    &k,
                    &json!({"subject": "admin", "roles": ["admin"], "tenant": tenant,
                            "preview": true}),
                )
                .unwrap()
            };
            let fields = |r: &J| -> Vec<String> {
                r["excluded"]
                    .as_array()
                    .unwrap_or_else(|| panic!("{r}"))
                    .iter()
                    .map(|e| {
                        format!(
                            "{}.{}",
                            e["container"].as_str().unwrap(),
                            e["field"].as_str().unwrap()
                        )
                    })
                    .collect()
            };
            // B: its own columns only, and A's re-admission does not apply to them
            assert_eq!(
                fields(&discover("tenant-b")),
                [
                    "fab:raw_udyam_unit._b_only",
                    "fab:raw_udyam_unit._source_record_hash"
                ]
            );
            // A: its own columns, the re-admitted one not among them, nothing of B's
            let ra = fields(&discover("tenant-a"));
            assert!(!ra.iter().any(|f| f.ends_with("._b_only")), "{ra:?}");
            assert!(
                !ra.contains(&"fab:raw_udyam_unit._source_record_hash".to_string()),
                "{ra:?}"
            );
            assert!(
                ra.contains(&"fab:raw_udyam_unit._source_row_number".to_string()),
                "{ra:?}"
            );
        });
    }

    /// Stored-object discovery leaves loader columns out only on objects tagged `imported`: the
    /// production import paths must set it. The server import (`sources/import`) and the CLI import
    /// (`aikoql import sqlite`) both store `imported` and `source:<kind>` (and the server its
    /// `src:<source>`), and discovery over what they stored proposes no loader column.
    #[test]
    fn production_imports_tag_rows_imported_with_their_kind() {
        let tags_of = |ko: &aikoql_kernel::KnowledgeObject| ko.metadata.tags.clone();
        let admin = aikoql_kernel::Subject::with_roles("admin", &["admin"]);
        // the server import
        let (k, db) = (kernel(), fabric_db("a005-tags-server"));
        with(sqlite_source("fab", None), &db, || {
            tool_sources_discover(&k, &json!({"source": "fab"}), "x").unwrap();
            tool_sources_import(
                &k,
                &json!({"source": "fab", "containers": ["raw_lgd_district"]}),
                "x",
            )
            .unwrap();
        });
        let rows = k.scan_by_type(&admin, "fab:raw_lgd_district").unwrap();
        assert_eq!(rows.len(), 2);
        for ko in &rows {
            let t = tags_of(ko);
            for want in ["imported", "source:sqlite", "src:fab"] {
                assert!(t.iter().any(|x| x == want), "server import: {t:?}");
            }
        }
        // the CLI import, into a store it opens itself
        let src = fabric_db("a005-tags-cli");
        let target = tmp_db("a005-tags-cli-target").with_file_name("store");
        let target = target.to_str().unwrap();
        crate::imports::run_sqlite_import(src.to_str().unwrap(), target, None, None);
        let (k, _) = crate::engine::open_kernel_auto(target).unwrap();
        let rows = k.scan_by_type(&admin, "raw_lgd_district").unwrap();
        assert_eq!(rows.len(), 2);
        for ko in &rows {
            let t = tags_of(ko);
            for want in ["imported", "source:sqlite"] {
                assert!(t.iter().any(|x| x == want), "CLI import: {t:?}");
            }
        }
        let r = crate::tools::tool_discover_ontology(
            &k,
            &json!({"subject": "admin", "roles": ["admin"], "preview": true}),
        )
        .unwrap();
        let fields: Vec<&str> = r["excluded"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["field"].as_str().unwrap())
            .collect();
        assert!(fields.contains(&"_source_row_number"), "{r}");
        // a CLI import has no configured source: the kind is the source
        assert!(
            r["excluded"]
                .as_array()
                .unwrap()
                .iter()
                .all(|e| e["source"] == "sqlite"),
            "{r}"
        );
        drop(k);
        for p in [std::path::Path::new(target), src.as_path(), db.as_path()] {
            let _ = std::fs::remove_dir_all(p.parent().unwrap());
        }
    }

    /// The fab rows imported through the server: (kernel, koid hex of one row, its tags).
    fn imported_row(
        tag: &str,
        tenant: Option<&str>,
    ) -> (std::sync::Arc<aikoql_kernel::Kernel>, String, Vec<String>) {
        let (k, db) = (kernel(), fabric_db(tag));
        with(sqlite_source("fab", tenant), &db, || {
            let mut a = json!({"source": "fab"});
            if let Some(t) = tenant {
                a["tenant"] = json!(t);
            }
            tool_sources_discover(&k, &a, "x").unwrap();
            a["containers"] = json!(["raw_lgd_district"]);
            tool_sources_import(&k, &a, "x").unwrap();
        });
        let admin = aikoql_kernel::Subject::scoped(
            "admin".into(),
            vec!["admin".into()],
            tenant.map(String::from),
        );
        let ko = k
            .scan_by_type(&admin, "fab:raw_lgd_district")
            .unwrap()
            .remove(0);
        let tags = ko.metadata.tags.clone();
        (k, ko.koid.to_hex(), tags)
    }

    fn stored_tags(k: &aikoql_kernel::Kernel, hex: &str, tenant: Option<&str>) -> Vec<String> {
        let admin = aikoql_kernel::Subject::scoped(
            "admin".into(),
            vec!["admin".into()],
            tenant.map(String::from),
        );
        let id = aikoql_kernel::KOID::from_hex(hex).unwrap();
        k.get(aikoql_kernel::KnowledgeContext::from(admin), &id)
            .unwrap()
            .metadata
            .tags
    }

    fn provenance(tags: &[String]) -> Vec<String> {
        let mut p: Vec<String> = tags
            .iter()
            .filter(|t| aikoql_kernel::knowledge::system_columns::is_provenance_tag(t))
            .cloned()
            .collect();
        p.sort();
        p
    }

    /// Provenance is immutable through native writes. remember's update replaces the tag list
    /// (the kernel stores the request's metadata), so the handler keeps the stored provenance
    /// tags: an update may send them back, may leave `tags` out, or may send only its own tags,
    /// and the object stays `imported` with its `source:` / `src:` tags.
    #[test]
    fn a_remember_update_keeps_an_imported_objects_provenance() {
        let (k, hex, tags) = imported_row("a005-upd-keep", None);
        let prov = provenance(&tags);
        assert_eq!(prov, ["imported", "source:sqlite", "src:fab"]);
        let update = |extra: J| {
            let mut a = json!({"subject": "admin", "roles": ["admin"], "koid": hex,
                               "type_name": "fab:raw_lgd_district",
                               "properties": {"district_code": "D1", "district_name": "North"}});
            for (key, v) in extra.as_object().unwrap() {
                a[key] = v.clone();
            }
            crate::tools::tool_remember(&k, &a).unwrap_or_else(|e| panic!("{extra}: {e}"))
        };
        // the stored tags sent back, plus one of the caller's own
        let mut back = tags.clone();
        back.push("reviewed".into());
        update(json!({"tags": back}));
        let now = stored_tags(&k, &hex, None);
        assert_eq!(provenance(&now), prov);
        assert!(now.contains(&"reviewed".to_string()), "{now:?}");
        // no tags argument: provenance intact
        update(json!({}));
        assert_eq!(provenance(&stored_tags(&k, &hex, None)), prov);
        // only the caller's own tags: provenance kept, not stripped
        update(json!({"tags": ["mine"]}));
        let now = stored_tags(&k, &hex, None);
        assert_eq!(provenance(&now), prov);
        assert!(now.contains(&"mine".to_string()), "{now:?}");
        // a provenance tag the stored version lacks is never added
        let e = crate::tools::tool_remember(
            &k,
            &json!({"subject": "admin", "roles": ["admin"], "koid": hex,
                    "type_name": "fab:raw_lgd_district", "tags": ["src:secret-other"]}),
        )
        .unwrap_err();
        assert!(e.starts_with("INVALID_ARGUMENT"), "{e}");
        assert!(!e.contains("secret-other"), "{e}");
        assert_eq!(provenance(&stored_tags(&k, &hex, None)), prov);
    }

    /// A native object never gains provenance through an update, by remember or a batch.
    #[test]
    fn an_update_never_adds_provenance_to_a_native_object() {
        let k = kernel();
        let made = crate::tools::tool_remember(
            &k,
            &json!({"subject": "admin", "roles": ["admin"], "type_name": "A005Own",
                    "properties": {"_draft": 1}, "tags": ["mine"]}),
        )
        .unwrap();
        let hex = made["koid"].as_str().unwrap().to_string();
        for tag in ["imported", "source:neo4j", "src:secret-crm"] {
            let e = crate::tools::tool_remember(
                &k,
                &json!({"subject": "admin", "roles": ["admin"], "koid": hex,
                        "type_name": "A005Own", "tags": ["mine", tag]}),
            )
            .unwrap_err();
            assert!(e.starts_with("INVALID_ARGUMENT"), "{e}");
            assert!(!e.contains("secret-crm") && !e.contains("neo4j"), "{e}");
            let b = crate::tool_registry::tool_batch(
                &k,
                &json!({"subject": "admin", "roles": ["admin"], "operations": [
                    {"op": "remember", "koid": hex, "type_name": "A005Own", "tags": [tag],
                     "subject": "admin", "roles": ["admin"]}]}),
                "",
            );
            assert!(
                b.as_ref()
                    .err()
                    .is_some_and(|e| e.contains("INVALID_ARGUMENT"))
                    || b.as_ref()
                        .ok()
                        .is_some_and(|r| r.to_string().contains("INVALID_ARGUMENT")),
                "batch: {b:?}"
            );
        }
        assert_eq!(stored_tags(&k, &hex, None), ["mine"]);
    }

    /// A batch update and a transaction update reach the same rule: an imported object keeps its
    /// provenance (a staged update carries no tags of its own).
    #[test]
    fn batch_and_transaction_updates_keep_provenance() {
        let (k, hex, tags) = imported_row("a005-upd-batch", None);
        let prov = provenance(&tags);
        let b = crate::tool_registry::tool_batch(
            &k,
            &json!({"subject": "admin", "roles": ["admin"], "operations": [
                {"op": "remember", "koid": hex, "type_name": "fab:raw_lgd_district",
                 "properties": {"district_code": "D1"}, "tags": ["batch-own"],
                 "subject": "admin", "roles": ["admin"]}]}),
            "",
        )
        .unwrap();
        assert!(!b.to_string().contains("\"error\""), "{b}");
        let now = stored_tags(&k, &hex, None);
        assert_eq!(provenance(&now), prov, "batch");
        assert!(now.contains(&"batch-own".to_string()), "{now:?}");
        let mut session = crate::session::McpSession::default();
        let txns: crate::tools::txn::TxnRegistry = Default::default();
        let mut call = |name: &str, args: J| {
            let mut a = args;
            a["subject"] = json!("admin");
            a["roles"] = json!(["admin"]);
            crate::tool_registry::call_tool(&k, name, &a, "", &mut session, None, &txns)
                .expect("dispatched")
        };
        call("txn_begin", json!({"txn_id": "a005"}));
        let staged = call(
            "txn_stage",
            json!({"txn_id": "a005", "op": {"action": "update", "koid": hex,
                   "type_name": "fab:raw_lgd_district", "properties": {"district_code": "D9"}}}),
        );
        assert_eq!(staged["isError"], false, "{staged}");
        let commit = call("txn_commit", json!({"txn_id": "a005"}));
        assert_eq!(commit["isError"], false, "{commit}");
        assert_eq!(
            provenance(&stored_tags(&k, &hex, None)),
            prov,
            "transaction"
        );
    }

    /// A caller of another tenant learns nothing about an object it cannot read: an update naming
    /// it with provenance tags fails exactly as one naming an id nothing is stored under, whether
    /// the object carries provenance or not.
    #[test]
    fn another_tenant_cannot_probe_an_objects_provenance() {
        let (k, imported, tags) = imported_row("a005-upd-oracle", Some("tenant-a"));
        let native = crate::tools::tool_remember(
            &k,
            &json!({"subject": "admin", "roles": ["admin"], "tenant": "tenant-a",
                    "type_name": "fab:raw_lgd_district", "properties": {"x": 1}}),
        )
        .unwrap()["koid"]
            .as_str()
            .unwrap()
            .to_string();
        let missing = "0123456789abcdef0123456789abcdef".to_string();
        let as_b = |hex: &str, tags: &[String]| {
            let e = crate::tools::tool_remember(
                &k,
                &json!({"subject": "bob", "roles": ["admin"], "tenant": "tenant-b",
                        "koid": hex, "type_name": "fab:raw_lgd_district", "tags": tags}),
            )
            .unwrap_err();
            e.replace(hex, "<koid>")
        };
        let imported_back = as_b(&imported, &tags);
        let imported_added = as_b(&imported, &["src:other".to_string()]);
        let native_added = as_b(&native, &["imported".to_string()]);
        let nothing = as_b(&missing, &["imported".to_string()]);
        assert_eq!(imported_back, nothing);
        assert_eq!(imported_added, nothing);
        assert_eq!(native_added, nothing);
        assert!(!nothing.contains("INVALID_ARGUMENT"), "{nothing}");
    }

    /// Codex re-review: a provenance tag never changes the answer for an object the caller cannot
    /// read, in its own tenant too (another user's private object) — the update answers exactly as
    /// the same update without the tag, and an absent id likewise.
    #[test]
    fn a_provenance_tag_never_changes_the_answer_for_an_unreadable_object() {
        let k = kernel();
        let private = crate::tools::tool_remember(
            &k,
            &json!({"subject": "alice", "roles": ["editor"], "tenant": "acme",
                    "type_name": "A005Private", "properties": {"x": 1}, "visibility": "private"}),
        )
        .unwrap()["koid"]
            .as_str()
            .unwrap()
            .to_string();
        let missing = "0123456789abcdef0123456789abcdef".to_string();
        let as_bob = |hex: &str, tags: J| {
            crate::tools::tool_remember(
                &k,
                &json!({"subject": "bob", "roles": ["editor"], "tenant": "acme", "koid": hex,
                        "type_name": "A005Private", "properties": {"x": 2}, "tags": tags}),
            )
            .unwrap_err()
            .replace(hex, "<koid>")
        };
        for hex in [&private, &missing] {
            let plain = as_bob(hex, json!(["mine"]));
            for tag in ["imported", "source:sqlite", "src:crm"] {
                assert_eq!(as_bob(hex, json!(["mine", tag])), plain, "{tag} on {hex}");
            }
        }
        // (an unreadable object and an absent id already answer differently with no tag at all —
        // "cannot write" against not found, the kernel's behaviour before AIKOQL-005; a tag adds
        // nothing to that)
    }

    /// A caller who may write an object it cannot read (a write-only grant) never adds provenance:
    /// the requested tag is dropped (refusing it would tell the caller the object lacks it).
    #[test]
    fn a_write_only_caller_never_adds_provenance() {
        use aikoql_kernel::knowledge::kom::{Action, Effect};
        let k = kernel();
        let alice = aikoql_kernel::Subject::with_roles("alice", &["editor"]);
        let mut req = aikoql_kernel::RememberRequest::create(
            alice.clone(),
            aikoql_kernel::Metadata {
                type_name: "A005WriteOnly".into(),
                tenant: None,
                schema_version: 1,
                tags: vec!["mine".into()],
            },
        );
        req.security = Some(aikoql_kernel::SecurityDescriptor {
            owner: "alice".into(),
            acl: vec![aikoql_kernel::AclEntry {
                principal: "bob".into(),
                action: Action::Write,
                effect: Effect::Allow,
            }],
            classification: None,
        });
        let hex = k.remember(req).unwrap().koid.to_hex();
        let bob = aikoql_kernel::Subject::with_roles("bob", &["editor"]);
        let id = aikoql_kernel::KOID::from_hex(&hex).unwrap();
        assert!(k.get(bob, &id).is_err(), "bob cannot read it");
        let r = crate::tools::tool_remember(
            &k,
            &json!({"subject": "bob", "roles": ["editor"], "koid": hex,
                    "type_name": "A005WriteOnly", "tags": ["mine", "imported"]}),
        );
        let tags = k.get(alice, &id).unwrap().metadata.tags;
        assert!(!tags.contains(&"imported".to_string()), "{r:?} {tags:?}");
    }

    /// AIKOQL-005: the remember handler itself refuses a provenance tag, so no path that reaches
    /// it (a client that skipped the protocol check included) can make a native object look
    /// imported and hide its own `_draft`, `labels` or `rel:*` from discovery.
    #[test]
    fn remember_refuses_provenance_tags_and_writes_nothing() {
        let k = kernel();
        for tag in ["imported", "source:neo4j", "src:secret-crm"] {
            let e = crate::tools::tool_remember(
                &k,
                &json!({"subject": "admin", "roles": ["admin"], "type_name": "A005Native",
                        "properties": {"_draft": 1, "labels": "mine"}, "tags": [tag]}),
            )
            .unwrap_err();
            assert!(e.starts_with("INVALID_ARGUMENT"), "{e}");
            assert!(!e.contains("secret-crm") && !e.contains("neo4j"), "{e}");
        }
        let admin = aikoql_kernel::Subject::with_roles("admin", &["admin"]);
        assert!(k.scan_by_type(&admin, "A005Native").unwrap().is_empty());
    }

    /// Leaving a column out of the ontology hides nothing: it stays on the imported objects, and a
    /// query of the physical type, and of the published class in raw and in semantic mode (an
    /// unmapped column passes through under its own name), still returns it.
    #[test]
    fn bb16_published_class_hides_nothing_from_raw_reads() {
        let (k, db) = (kernel(), fabric_db("a005-read"));
        with(sqlite_source("fab", None), &db, || {
            tool_sources_discover(&k, &json!({"source": "fab"}), "x").unwrap();
            let p = tool_sources_ontology(&k, &json!({"sources": ["fab"]}), "x").unwrap();
            let r = tool_sources_ontology(
                &k,
                &json!({"sources": ["fab"], "preview": false, "fingerprints": p["fingerprints"],
                        "roles": ["admin"]}),
                "x",
            )
            .unwrap();
            assert_eq!(r["saved"], true, "{r}");
            tool_sources_import(
                &k,
                &json!({"source": "fab", "containers": ["raw_lgd_district"]}),
                "x",
            )
            .unwrap();
            let q = |query: &str, mode: Option<&str>| {
                let mut a = json!({"query": query, "roles": ["admin"]});
                if let Some(m) = mode {
                    a["mode"] = json!(m);
                }
                crate::tools::tool_aikoql(&k, &a).unwrap().to_string()
            };
            let physical = q("MATCH fab:raw_lgd_district RETURN *", None);
            assert!(physical.contains("_source_row_number"), "{physical}");
            let raw = q("MATCH RawLgdDistrict RETURN *", Some("raw"));
            assert!(raw.contains("_source_row_number"), "{raw}");
            let semantic = q("MATCH RawLgdDistrict RETURN *", Some("semantic"));
            assert!(semantic.contains("district_code"), "{semantic}");
            assert!(semantic.contains("\"_source_row_number\":"), "{semantic}");
        });
    }

    #[test]
    fn admit_reserved_parses_and_its_names_are_checked() {
        let cfg: SourceConfig = toml::from_str(
            r#"
name = "fab"
kind = "postgres"
url_env = "FAB"
[admit_reserved]
raw_lgd_district = ["_source_record_hash"]
"#,
        )
        .unwrap();
        assert!(cfg.validate().is_ok());
        assert_eq!(
            cfg.admit_reserved["raw_lgd_district"],
            ["_source_record_hash"]
        );
        for bad in [String::new(), "a\nb".to_string(), "x".repeat(129)] {
            let mut c = cfg.clone();
            c.admit_reserved = BTreeMap::from([("t".to_string(), vec![bad.clone()])]);
            assert!(c.validate().is_err(), "{bad:?}");
        }
    }
}
