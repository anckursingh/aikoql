//! P1-1: Real, parameterized, read-only SQL pushdown for `storage: "federated"` mappings.
//!
//! Never copies an entire database into the kernel: validates every operator in the IR plan,
//! validates every column against the live table schema, binds every literal parameter,
//! enforces `src.timeout_secs` and `src.import_max_rows`, scrubs connection secrets from
//! errors, and fails closed on any unsupported operator or non-SQL source.

use super::introspect::{scrub, GATE};
use super::{container_of, find_source, SourceKind};
use aikoql_compiler::resolve::MappingUsed;
use aikoql_kernel::ir::{IrOp, IrPlan, Predicate, SortKey};
use aikoql_kernel::{Kernel, KnowledgeObject};
use std::time::{Duration, Instant};

#[derive(Debug)]
pub(crate) struct PushdownPlan {
    pub scan_subject: String,
    pub scan_roles: Vec<String>,
    pub scan_tenant: Option<String>,
    pub columns: Option<Vec<String>>,
    pub predicates: Vec<Predicate>,
    pub sort: Vec<SortKey>,
    pub limit: Option<u64>,
    pub offset: u64,
}

#[derive(Debug)]
pub(crate) struct FederatedOutcome {
    pub objects: Vec<KnowledgeObject>,
    pub truncated: bool,
    pub dialect: &'static str,
    pub table: String,
}

/// Extract a pushdown-safe single-table plan from `IrPlan`.
/// Enforces monotonic phase order `Scan -> Filter* -> Project? -> Sort? -> Limit?`
/// and fails closed on any unsupported, out-of-order, or duplicate operator.
pub(crate) fn extract_pushdown(plan: &IrPlan) -> Result<PushdownPlan, String> {
    let mut phase: u8 = 0; // 0=init, 1=scan/filter, 2=project, 3=sort, 4=limit
    let mut scan_subject = String::new();
    let mut scan_roles = Vec::new();
    let mut scan_tenant = None;
    let mut columns: Option<Vec<String>> = None;
    let mut predicates: Vec<Predicate> = Vec::new();
    let mut sort: Vec<SortKey> = Vec::new();
    let mut limit: Option<u64> = None;
    let mut offset: u64 = 0;

    for op in &plan.operators {
        match op {
            IrOp::Scan {
                subject,
                roles,
                tenant,
                ..
            } if phase == 0 => {
                scan_subject = subject.clone();
                scan_roles = roles.clone();
                scan_tenant = tenant.clone();
                phase = 1;
            }
            IrOp::Filter { predicates: preds } if phase == 1 => {
                predicates.extend(preds.iter().cloned());
            }
            IrOp::Project { fields } if (1..2).contains(&phase) => {
                columns = Some(fields.clone());
                phase = 2;
            }
            IrOp::Sort { keys } if (1..3).contains(&phase) => {
                sort = keys.clone();
                phase = 3;
            }
            IrOp::Limit {
                limit: lim,
                offset: off,
            } if (1..4).contains(&phase) => {
                limit = Some(*lim as u64);
                offset = *off as u64;
                phase = 4;
            }
            other => {
                return Err(format!(
                    "federated pushdown does not support operator {:?} at phase {phase}",
                    std::mem::discriminant(other)
                ));
            }
        }
    }
    if phase == 0 {
        return Err("federated pushdown requires a Scan operator".into());
    }
    Ok(PushdownPlan {
        scan_subject,
        scan_roles,
        scan_tenant,
        columns,
        predicates,
        sort,
        limit,
        offset,
    })
}

/// Execute a `storage: "federated"` single-class plan directly against its external SQL source.
pub(crate) fn execute_plan(
    k: &Kernel,
    mapping: &MappingUsed,
    plan: &IrPlan,
    tenant: Option<&str>,
) -> Result<FederatedOutcome, String> {
    let pd = extract_pushdown(plan)?;
    // Fail closed on tenant mismatch between caller scope and compiled scan.
    if pd.scan_tenant.as_deref() != tenant {
        return Err("federated pushdown: scan tenant does not match request tenant".into());
    }
    // Enforce hidden-column oracle protection before hitting the external source.
    k.refuse_hidden_plan(plan.operators.iter())
        .map_err(|e| e.to_string())?;
    let role_refs: Vec<&str> = pd.scan_roles.iter().map(String::as_str).collect();
    let mut caller = crate::Subject::with_roles(&pd.scan_subject, &role_refs);
    caller.tenant = pd.scan_tenant.clone();
    let mask = k
        .property_mask(&caller, tenant, &mapping.physical_type)
        .map_err(|e| e.to_string())?;

    let src = find_source(k, &mapping.source, tenant)?;
    let dialect = match src.kind {
        SourceKind::Sqlite => "sqlite",
        SourceKind::Postgres => "postgres",
        other => {
            return Err(format!(
                "federated pushdown is not supported for source kind '{}'",
                other.as_str()
            ))
        }
    };
    let table = container_of(&mapping.source, &mapping.physical_type).to_string();
    let conn = src.connection()?;
    let timeout = Duration::from_secs(src.timeout_secs.clamp(1, 120));
    let max_rows = src.import_max_rows.max(1);
    let effective_limit = pd.limit.map_or(max_rows, |l| l.min(max_rows));
    let phys = mapping.physical_type.clone();
    let tenant_owned = tenant.map(str::to_string);
    let kind = src.kind;
    let table_c = table.clone();
    let conn_c = conn.clone();

    let (mut objects, truncated) = GATE.run(timeout, move || -> Result<(Vec<KnowledgeObject>, bool), String> {
        let deadline = Instant::now() + timeout;
        let left = || deadline.saturating_duration_since(Instant::now());
        let ms = timeout.as_millis().min(u64::MAX as u128) as u64;
        match kind {
            SourceKind::Sqlite => {
                let c = aikoql_sqlite::SqliteConnector::open_read_only(&conn_c, ms)?
                    .with_deadline(left());
                let schema = c.introspect_table_with(&table_c, false)?;
                c.query_table_federated(
                    &schema,
                    &phys,
                    pd.columns.as_deref(),
                    &pd.predicates,
                    &pd.sort,
                    effective_limit,
                    pd.offset,
                    tenant_owned.as_deref(),
                )
            }
            SourceKind::Postgres => {
                let mut c = aikoql_postgres::PostgresConnector::connect_with_timeout(
                    &conn_c,
                    Some(ms),
                )?;
                c.read_only_session()?;
                let schema = c.introspect_table_with(&table_c, false)?;
                c.query_table_federated(
                    &schema,
                    &phys,
                    pd.columns.as_deref(),
                    &pd.predicates,
                    &pd.sort,
                    effective_limit,
                    pd.offset,
                    tenant_owned.as_deref(),
                )
            }
            _ => unreachable!("checked above"),
        }
    })
    .map_err(|e| scrub(&e, &conn))?;

    // Apply classification & PropertyMask to every returned row (matching kernel reads).
    for ko in &mut objects {
        if let Some(cl) = &mapping.classification {
            ko.security.classification = Some(cl.clone());
        }
        ko.properties.retain(|prop, _| !mask.hides(prop));
    }

    Ok(FederatedOutcome {
        objects,
        truncated,
        dialect,
        table,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json;
    use crate::sources::testkit::*;
    use crate::sources::with_test_sources;
    use aikoql_kernel::ir::{PredOp, Predicate};
    use aikoql_kernel::Value;

    #[test]
    fn p11_federated_sqlite_executes_without_importing_and_reports_lineage() {
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        let db = std::env::temp_dir().join(format!("p11-fed-{}.sqlite", std::process::id()));
        let _ = std::fs::remove_file(&db);
        {
            let c = rusqlite::Connection::open(&db).unwrap();
            c.execute_batch(
                "CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT, score INTEGER);
                 INSERT INTO customers VALUES (1, 'Alice', 90), (2, 'Bob', 50), (3, 'Carol', 85);",
            )
            .unwrap();
        }
        let s = sqlite_source("fedcrm", None);
        with_test_sources(vec![s], vec![("fedcrm".into(), conn(&db))], || {
            crate::tools::tool_save_ontology(
                &k,
                &json!({
                    "subject": "admin",
                    "roles": ["admin"],
                    "definition": {
                        "namespace": "p11fed",
                        "version": "1",
                        "classes": [{"name": "Customer", "properties": ["id", "name", "score"]}],
                        "property_defs": [
                            {"name": "id", "type": "Int"},
                            {"name": "name", "type": "Text"},
                            {"name": "score", "type": "Int"}
                        ],
                        "mappings": [{
                            "source": "fedcrm",
                            "physical_type": "fedcrm:customers",
                            "class": "Customer",
                            "identity": ["id"],
                            "storage": "federated",
                            "property_map": {"id": "id", "name": "name", "score": "score"}
                        }]
                    }
                }),
            )
            .unwrap();

            // Verify zero rows were imported into the kernel.
            let admin = crate::Subject::with_roles("admin", &["admin"]);
            assert!(k.scan_by_type(&admin, "fedcrm:customers").unwrap().is_empty());

            // Explain / query_plan reports federated pushdown.
            let plan = crate::tools::agent_knowledge::tool_query_plan(
                &k,
                &json!({
                    "query": "MATCH Customer WHERE score >= 80 RETURN name, score",
                    "subject": "admin",
                    "roles": ["admin"]
                }),
            )
            .unwrap();
            assert_eq!(plan["plan"]["plans"][0]["execution"], json!("federated"));
            assert_eq!(plan["plan"]["plans"][0]["pushdown_eligible"], json!(true));

            // Execute federated query directly against SQLite.
            let answer = crate::tools::query::tool_aikoql(
                &k,
                &json!({
                    "query": "MATCH Customer WHERE score >= 80 ORDER BY score DESC LIMIT 1 RETURN name, score",
                    "subject": "admin",
                    "roles": ["admin"]
                }),
            )
            .unwrap();
            let rows = answer["results"].as_array().unwrap();
            assert_eq!(rows.len(), 1, "{answer}");
            assert_eq!(rows[0]["properties"]["name"], json!("Alice"));
            assert_eq!(rows[0]["properties"]["score"], json!(90));
            assert_eq!(
                answer["provenance"]["mappings"][0]["execution"],
                json!("federated")
            );
            assert_eq!(
                answer["provenance"]["mappings"][0]["dialect"],
                json!("sqlite")
            );
            assert_eq!(
                answer["provenance"]["mappings"][0]["table"],
                json!("customers")
            );

            // Kernel still holds ZERO imported rows.
            assert!(k.scan_by_type(&admin, "fedcrm:customers").unwrap().is_empty());

            // Parameterized filter blocks SQL injection payload.
            let inj = crate::tools::query::tool_aikoql(
                &k,
                &json!({
                    "query": "MATCH Customer WHERE name == \"' OR '1'='1\" RETURN name",
                    "subject": "admin",
                    "roles": ["admin"]
                }),
            )
            .unwrap();
            assert!(inj["results"].as_array().unwrap().is_empty(), "{inj}");

            // Unsupported join fails closed.
            assert!(crate::tools::query::tool_aikoql(
                &k,
                &json!({
                    "query": "MATCH Customer JOIN Customer ON id == id RETURN name",
                    "subject": "admin",
                    "roles": ["admin"]
                }),
            )
            .is_err());
        });
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn p11_extract_pushdown_fails_closed_on_unsupported_operators() {
        let bad = IrPlan {
            operators: vec![
                IrOp::Scan {
                    type_name: "fedcrm:customers".into(),
                    subject: "admin".into(),
                    roles: vec!["admin".into()],
                    tenant: None,
                },
                IrOp::Traverse {
                    start_koid: "00000000000000000000000000000000".into(),
                    rel_type: None,
                    depth: 1,
                },
            ],
            version: 1,
            description: None,
        };
        assert!(extract_pushdown(&bad).is_err());

        // Out-of-order Limit before Sort must fail closed (never silently reorder).
        let reordered = IrPlan {
            operators: vec![
                IrOp::Scan {
                    type_name: "fedcrm:customers".into(),
                    subject: "admin".into(),
                    roles: vec!["admin".into()],
                    tenant: None,
                },
                IrOp::Limit {
                    limit: 5,
                    offset: 0,
                },
                IrOp::Sort {
                    keys: vec![SortKey {
                        field: "score".into(),
                        desc: true,
                    }],
                },
            ],
            version: 1,
            description: None,
        };
        assert!(extract_pushdown(&reordered).is_err());

        let ok = IrPlan {
            operators: vec![
                IrOp::Scan {
                    type_name: "fedcrm:customers".into(),
                    subject: "admin".into(),
                    roles: vec!["admin".into()],
                    tenant: None,
                },
                IrOp::Filter {
                    predicates: vec![Predicate::Cmp {
                        property: "score".into(),
                        op: PredOp::Gte,
                        value: Value::Int(80),
                    }],
                },
                IrOp::Project {
                    fields: vec!["name".into()],
                },
                IrOp::Limit {
                    limit: 10,
                    offset: 0,
                },
            ],
            version: 1,
            description: None,
        };
        let pd = extract_pushdown(&ok).unwrap();
        assert_eq!(pd.columns, Some(vec!["name".into()]));
        assert_eq!(pd.limit, Some(10));
    }
}
