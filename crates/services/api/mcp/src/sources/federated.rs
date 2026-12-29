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
        .property_mask_strict(&caller, tenant, &mapping.physical_type)
        .map_err(|e| e.to_string())?;

    let src = find_source(k, &mapping.source, tenant)?;
    let dialect = match src.kind {
        SourceKind::Sqlite => "sqlite",
        SourceKind::Postgres => "postgres",
        SourceKind::Clickhouse => "clickhouse",
        SourceKind::Mongodb => "mongodb",
        SourceKind::Neo4j => "neo4j",
    };
    let database = src.database.clone().unwrap_or_default();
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

    let (mut objects, truncated) = GATE
        .run(
            timeout,
            move || -> Result<(Vec<KnowledgeObject>, bool), String> {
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
                    SourceKind::Clickhouse => {
                        let c = aikoql_clickhouse::ClickHouseConnector::connect_with_timeout(
                            &conn_c,
                            &database,
                            Some(ms),
                        )?;
                        let schema = c.introspect_table(&table_c)?;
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
                    SourceKind::Mongodb => {
                        let c = aikoql_mongodb::MongoConnector::connect_with_timeout(
                            &conn_c,
                            &database,
                            Some(ms),
                        )?
                        .with_deadline(left());
                        c.query_collection_federated(
                            &table_c,
                            &phys,
                            pd.columns.as_deref(),
                            &pd.predicates,
                            &pd.sort,
                            effective_limit,
                            pd.offset,
                            tenant_owned.as_deref(),
                        )
                    }
                    SourceKind::Neo4j => {
                        let c = super::introspect::neo4j_connector(&conn_c, ms)?;
                        c.query_nodes_federated(
                            &table_c,
                            &phys,
                            pd.columns.as_deref(),
                            &pd.predicates,
                            &pd.sort,
                            effective_limit,
                            pd.offset,
                            tenant_owned.as_deref(),
                        )
                    }
                }
            },
        )
        .map_err(|e| scrub(&e, &conn))?;

    // Apply classification, authorize Read (Deny/ACL), and enforce strict PropertyMask on every row.
    for ko in &mut objects {
        if let Some(cl) = &mapping.classification {
            ko.security.classification = Some(cl.clone());
        }
        // Allow least-privilege reads within the tenant; Deny policies still win.
        if !ko.security.acl.iter().any(|e| {
            e.principal == "*"
                && e.action == aikoql_kernel::Action::Read
                && e.effect == aikoql_kernel::Effect::Allow
        }) {
            ko.security.acl.push(aikoql_kernel::AclEntry {
                principal: "*".into(),
                action: aikoql_kernel::Action::Read,
                effect: aikoql_kernel::Effect::Allow,
            });
        }
        k.authorize_read_object(&caller, ko)
            .map_err(|e| e.to_string())?;
        ko.properties.retain(|prop, _| !mask.hides(prop));
    }

    Ok(FederatedOutcome {
        objects,
        truncated,
        dialect,
        table,
    })
}

/// Outcome of a federated `Join` or `Aggregate` pipeline.
pub(crate) struct FederatedPipelineOutcome {
    pub row_set: aikoql_runtime::RowSet,
    pub left_dialect: Option<&'static str>,
    pub left_table: Option<String>,
    pub left_rows: usize,
    pub left_truncated: bool,
    pub join_execution: Option<&'static str>,
    pub aggregate_execution: Option<&'static str>,
    pub right_executions: Vec<(String, &'static str, String, String, usize)>, // (source, dialect, physical_type, table, rows)
}

/// Check whether a plan can run through the federated pipeline (single-table pushdown,
/// federated `Aggregate`, or multi-source `federated_hash` `Join`).
pub(crate) fn is_pipeline_eligible(plan: &IrPlan) -> Result<&'static str, String> {
    if extract_pushdown(plan).is_ok() {
        return Ok("pushdown");
    }
    let has_join = plan
        .operators
        .iter()
        .any(|op| matches!(op, IrOp::Join { .. }));
    let has_agg = plan
        .operators
        .iter()
        .any(|op| matches!(op, IrOp::Aggregate { .. }));
    if !has_join && !has_agg {
        return Err(extract_pushdown(plan).unwrap_err());
    }
    // Validate strictly: Scan -> Filter* -> Join? -> Aggregate? -> Project? -> Sort? -> Limit?
    let mut phase: u8 = 0; // 0=init, 1=scan/filter, 2=join, 3=agg, 4=project, 5=sort, 6=limit
    for op in &plan.operators {
        match op {
            IrOp::Scan { .. } if phase == 0 => phase = 1,
            IrOp::Filter { .. } if phase == 1 => {}
            IrOp::Join { .. } if phase == 1 => phase = 2,
            IrOp::Aggregate { .. } if (1..=2).contains(&phase) => phase = 3,
            IrOp::Project { .. } if (1..=3).contains(&phase) => phase = 4,
            IrOp::Sort { .. } if (1..=4).contains(&phase) => phase = 5,
            IrOp::Limit { .. } if (1..=5).contains(&phase) => phase = 6,
            other => {
                return Err(format!(
                    "federated pipeline does not support operator {:?} at phase {phase}",
                    std::mem::discriminant(other)
                ));
            }
        }
    }
    if phase == 0 {
        return Err("federated pipeline requires a Scan operator".into());
    }
    Ok(if has_join {
        "federated_hash"
    } else {
        "federated_aggregate"
    })
}

fn value_key(v: &aikoql_kernel::Value) -> Option<String> {
    use aikoql_kernel::Value;
    match v {
        Value::Null => None,
        Value::Float(f) if f.is_nan() => None,
        Value::Float(f) if *f == 0.0 => Some("Float(0.0)".into()),
        other => Some(format!("{other:?}")),
    }
}

fn join_value_key(v: &aikoql_kernel::Value) -> Option<String> {
    aikoql_kernel::knowledge::kom::join_key(Some(v)).and_then(|key| value_key(key.as_ref()))
}

fn compute_agg(
    func: &aikoql_kernel::ir::AggFunc,
    field: &Option<String>,
    rows: &[&KnowledgeObject],
) -> Result<aikoql_kernel::Value, String> {
    use aikoql_kernel::ir::AggFunc;
    use aikoql_kernel::Value;
    let vals: Vec<&Value> = match field {
        Some(f) => rows
            .iter()
            .filter_map(|ko| ko.properties.get(f))
            .filter(|v| **v != Value::Null)
            .collect(),
        None => Vec::new(),
    };
    match func {
        AggFunc::Count => Ok(match field {
            None => Value::Int(rows.len() as i64),
            Some(_) => Value::Int(vals.len() as i64),
        }),
        AggFunc::Sum | AggFunc::Avg => {
            if vals.is_empty() {
                return Ok(Value::Null);
            }
            let mut sum = 0.0f64;
            let mut all_int = true;
            let mut isum = 0i128;
            for v in &vals {
                match v {
                    Value::Int(i) => {
                        sum += *i as f64;
                        isum += i128::from(*i);
                    }
                    Value::Float(f) => {
                        all_int = false;
                        sum += *f;
                    }
                    other => {
                        return Err(format!(
                            "federated aggregate {func:?} expects numeric values, got {other:?}"
                        ));
                    }
                }
            }
            if matches!(func, AggFunc::Sum) {
                Ok(if all_int {
                    Value::Int(
                        i64::try_from(isum)
                            .map_err(|_| "federated aggregate SUM overflowed i64".to_string())?,
                    )
                } else {
                    Value::Float(sum)
                })
            } else {
                Ok(Value::Float(sum / vals.len() as f64))
            }
        }
        AggFunc::Min | AggFunc::Max => {
            if vals.is_empty() {
                return Ok(Value::Null);
            }
            let mut best = vals[0].clone();
            for v in &vals[1..] {
                let ord =
                    aikoql_runtime::compare_values(Some(v), Some(&best)).ok_or_else(|| {
                        format!(
                            "federated aggregate {func:?}: incomparable values {best:?} and {v:?}"
                        )
                    })?;
                let replace = match func {
                    AggFunc::Min => ord == std::cmp::Ordering::Less,
                    AggFunc::Max => ord == std::cmp::Ordering::Greater,
                    _ => unreachable!(),
                };
                if replace {
                    best = (*v).clone();
                }
            }
            Ok(best)
        }
    }
}

/// Execute a federated pipeline supporting single-table pushdown, `Aggregate`, and
/// multi-source `federated_hash` `Join` (federated-federated or federated-materialized).
pub(crate) fn execute_pipeline(
    k: &Kernel,
    left_mapping: &MappingUsed,
    joined_mappings: &[MappingUsed],
    plan: &IrPlan,
    tenant: Option<&str>,
) -> Result<FederatedPipelineOutcome, String> {
    let mode = is_pipeline_eligible(plan)?;
    let left_is_ext_fed = left_mapping.storage == "federated"
        && left_mapping.source != "kernel"
        && left_mapping.source != "native";
    if mode == "pushdown" {
        let out = execute_plan(k, left_mapping, plan, tenant)?;
        let n = out.objects.len();
        return Ok(FederatedPipelineOutcome {
            row_set: aikoql_runtime::RowSet::Objects(out.objects),
            left_dialect: Some(out.dialect),
            left_table: Some(out.table),
            left_rows: n,
            left_truncated: out.truncated,
            join_execution: None,
            aggregate_execution: None,
            right_executions: Vec::new(),
        });
    }

    // Split into left_ops (Scan + Filter*), optional Join, optional Aggregate, Project, Sort, Limit.
    let mut left_ops = Vec::new();
    let mut join_op: Option<&IrOp> = None;
    let mut agg_op: Option<(&Vec<String>, &Vec<aikoql_kernel::ir::AggCall>)> = None;
    let mut project_fields: Option<&Vec<String>> = None;
    let mut sort_keys: Option<&Vec<SortKey>> = None;
    let mut limit_spec: Option<(usize, usize)> = None;

    for op in &plan.operators {
        match op {
            IrOp::Scan { .. } | IrOp::Filter { .. } => left_ops.push(op.clone()),
            IrOp::Join { .. } => join_op = Some(op),
            IrOp::Aggregate { keys, aggs } => agg_op = Some((keys, aggs)),
            IrOp::Project { fields } => project_fields = Some(fields),
            IrOp::Sort { keys } => sort_keys = Some(keys),
            IrOp::Limit { limit, offset } => limit_spec = Some((*limit, *offset)),
            _ => unreachable!("checked by is_pipeline_eligible"),
        }
    }

    // Enforce hidden-column oracle check on the FULL plan before fetching any side.
    k.refuse_hidden_plan(plan.operators.iter())
        .map_err(|e| e.to_string())?;

    let left_plan = IrPlan {
        version: plan.version,
        operators: left_ops,
        description: None,
    };
    let left_pd = extract_pushdown(&left_plan)?;
    let role_refs: Vec<&str> = left_pd.scan_roles.iter().map(String::as_str).collect();
    let mut caller = crate::Subject::with_roles(&left_pd.scan_subject, &role_refs);
    caller.tenant = left_pd.scan_tenant.clone();

    let (left_dialect, left_table, mut base_objects): (
        Option<&'static str>,
        Option<String>,
        Vec<KnowledgeObject>,
    ) = if left_is_ext_fed {
        let left_out = execute_plan(k, left_mapping, &left_plan, tenant)?;
        if left_out.truncated {
            return Err(
                "federated join/aggregate refused: left source exceeded row cap (truncated result would be incomplete)"
                    .into(),
            );
        }
        (
            Some(left_out.dialect),
            Some(left_out.table),
            left_out.objects,
        )
    } else {
        // Materialized left side joining a federated right side: execute left pipeline in kernel.
        let rs = aikoql_runtime::Interpreter::execute(k, &left_plan).map_err(|e| e.to_string())?;
        let kos = match rs {
            aikoql_runtime::RowSet::Objects(kos) => kos,
            _ => {
                return Err(
                    "federated join requires object rows from materialized left side".into(),
                )
            }
        };
        (None, None, kos)
    };
    let left_rows = base_objects.len();
    let mut right_executions = Vec::new();
    let mut join_execution = None;
    let mut aggregate_execution = None;
    let mut joined_pairs: Option<Vec<(KnowledgeObject, Option<KnowledgeObject>)>> = None;
    let mut agg_left_mult: Option<Vec<usize>> = None;

    const MAX_FEDERATED_JOIN_OUTPUT_ROWS: usize = 100_000;
    const MAX_FEDERATED_JOIN_OUTPUT_BYTES: usize = 64 * 1024 * 1024;
    fn estimate_join_val_bytes(v: &aikoql_kernel::Value) -> usize {
        match v {
            aikoql_kernel::Value::Text(s) => s.len(),
            aikoql_kernel::Value::Bytes(b) => b.len(),
            aikoql_kernel::Value::List(xs) => {
                xs.iter().map(estimate_join_val_bytes).sum::<usize>() + 8
            }
            aikoql_kernel::Value::Map(m) => {
                m.iter()
                    .map(|(k, v)| k.len() + estimate_join_val_bytes(v))
                    .sum::<usize>()
                    + 8
            }
            _ => 16,
        }
    }
    fn estimate_join_ko_bytes(ko: &KnowledgeObject) -> usize {
        ko.metadata.type_name.len()
            + ko.properties
                .iter()
                .map(|(k, v)| k.len() + estimate_join_val_bytes(v) + 16)
                .sum::<usize>()
            + ko.relationships.len() * 64
            + 128
    }

    if let Some(IrOp::Join {
        right_type,
        on_left,
        on_right,
        kind,
        also,
    }) = join_op
    {
        join_execution = Some("federated_hash");
        let mut sides: Vec<(String, Vec<KnowledgeObject>)> = Vec::with_capacity(1 + also.len());
        for (ty, on) in std::iter::once((right_type, on_right))
            .chain(also.iter().map(|s| (&s.right_type, &s.on_right)))
        {
            let jm = joined_mappings.iter().find(|m| m.physical_type == *ty);
            let rows = if let Some(rm) = jm.filter(|m| {
                m.storage == "federated" && m.source != "kernel" && m.source != "native"
            }) {
                let rplan = IrPlan {
                    version: plan.version,
                    operators: vec![IrOp::Scan {
                        type_name: rm.physical_type.clone(),
                        subject: left_pd.scan_subject.clone(),
                        roles: left_pd.scan_roles.clone(),
                        tenant: left_pd.scan_tenant.clone(),
                    }],
                    description: None,
                };
                let rout = execute_plan(k, rm, &rplan, tenant)?;
                if rout.truncated {
                    return Err(format!(
                        "federated join refused: right source '{}' exceeded row cap (truncated result would be incomplete)",
                        rm.source
                    ));
                }
                right_executions.push((
                    rm.source.clone(),
                    rout.dialect,
                    rm.physical_type.clone(),
                    rout.table,
                    rout.objects.len(),
                ));
                rout.objects
            } else {
                let mut rows = k.scan_by_type(&caller, ty).map_err(|e| e.to_string())?;
                let now = k.clock_now();
                rows.retain(|ko| ko.valid_at(now));
                rows
            };
            sides.push((on.clone(), rows));
        }

        // Build hash indexes for every right-hand side (NULL and NaN keys never match).
        let mut indexed: Vec<std::collections::HashMap<String, Vec<usize>>> =
            Vec::with_capacity(sides.len());
        for (on_col, rows) in &sides {
            let mut map: std::collections::HashMap<String, Vec<usize>> =
                std::collections::HashMap::new();
            for (idx, ko) in rows.iter().enumerate() {
                if let Some(key) = ko.properties.get(on_col).and_then(join_value_key) {
                    map.entry(key).or_default().push(idx);
                }
            }
            indexed.push(map);
        }

        // Pre-flight exact join output cardinality with checked arithmetic BEFORE
        // cloning any KnowledgeObject so skewed joins fail explicitly without OOM.
        let is_left = matches!(kind, aikoql_kernel::ir::JoinKind::Left);
        let mut total_pairs: usize = 0;
        let mut mults: Vec<usize> = if agg_op.is_some() {
            Vec::with_capacity(base_objects.len())
        } else {
            Vec::new()
        };
        for l in &base_objects {
            let mut count: usize = 0;
            if let Some(key) = l.properties.get(on_left).and_then(join_value_key) {
                for map in &indexed {
                    if let Some(hits) = map.get(&key) {
                        count = count.checked_add(hits.len()).ok_or_else(|| {
                            format!(
                                "federated join refused: output cardinality overflowed (cap {MAX_FEDERATED_JOIN_OUTPUT_ROWS})"
                            )
                        })?;
                    }
                }
            }
            if count == 0 && is_left {
                count = 1;
            }
            total_pairs = total_pairs.checked_add(count).ok_or_else(|| {
                format!(
                    "federated join refused: output cardinality overflowed (cap {MAX_FEDERATED_JOIN_OUTPUT_ROWS})"
                )
            })?;
            if total_pairs > MAX_FEDERATED_JOIN_OUTPUT_ROWS {
                return Err(format!(
                    "federated join refused: output cardinality {total_pairs} exceeds cap {MAX_FEDERATED_JOIN_OUTPUT_ROWS} (skewed join fan-out)"
                ));
            }
            if agg_op.is_some() {
                mults.push(count);
            }
        }

        if agg_op.is_some() {
            // Aggregation only reads left-side properties: avoid cloning any left or right KO.
            agg_left_mult = Some(mults);
        } else {
            let mut pairs = Vec::with_capacity(total_pairs);
            let mut output_bytes: usize = 0;
            for l in &base_objects {
                let lbytes = estimate_join_ko_bytes(l);
                let mut matched = false;
                if let Some(key) = l.properties.get(on_left).and_then(join_value_key) {
                    for (side_idx, (_, rrows)) in sides.iter().enumerate() {
                        if let Some(hits) = indexed[side_idx].get(&key) {
                            for &ridx in hits {
                                let pair_bytes =
                                    lbytes.saturating_add(estimate_join_ko_bytes(&rrows[ridx]));
                                output_bytes =
                                    output_bytes.checked_add(pair_bytes).ok_or_else(|| {
                                        format!(
                                            "federated join refused: output bytes overflowed (cap {MAX_FEDERATED_JOIN_OUTPUT_BYTES})"
                                        )
                                    })?;
                                if output_bytes > MAX_FEDERATED_JOIN_OUTPUT_BYTES {
                                    return Err(format!(
                                        "federated join refused: estimated output size {output_bytes} bytes exceeds cap {MAX_FEDERATED_JOIN_OUTPUT_BYTES}"
                                    ));
                                }
                                pairs.push((l.clone(), Some(rrows[ridx].clone())));
                                matched = true;
                            }
                        }
                    }
                }
                if !matched && is_left {
                    output_bytes = output_bytes.checked_add(lbytes).ok_or_else(|| {
                        format!(
                            "federated join refused: output bytes overflowed (cap {MAX_FEDERATED_JOIN_OUTPUT_BYTES})"
                        )
                    })?;
                    if output_bytes > MAX_FEDERATED_JOIN_OUTPUT_BYTES {
                        return Err(format!(
                            "federated join refused: estimated output size {output_bytes} bytes exceeds cap {MAX_FEDERATED_JOIN_OUTPUT_BYTES}"
                        ));
                    }
                    pairs.push((l.clone(), None));
                }
            }
            joined_pairs = Some(pairs);
            base_objects = Vec::new();
        }
    }

    if let Some((keys, aggs)) = agg_op {
        aggregate_execution = Some("federated_exact");
        let left_refs: Vec<&KnowledgeObject> = match agg_left_mult.take() {
            Some(mults) => {
                let mut refs = Vec::new();
                for (ko, mult) in base_objects.iter().zip(mults) {
                    for _ in 0..mult {
                        refs.push(ko);
                    }
                }
                refs
            }
            None => base_objects.iter().collect(),
        };
        let mut groups: Vec<(Vec<aikoql_kernel::Value>, Vec<&KnowledgeObject>)> = Vec::new();
        if keys.is_empty() {
            groups.push((Vec::new(), left_refs));
        } else {
            let mut idx: std::collections::HashMap<String, usize> =
                std::collections::HashMap::new();
            for ko in left_refs {
                let key: Vec<aikoql_kernel::Value> = keys
                    .iter()
                    .map(|col| {
                        ko.properties
                            .get(col)
                            .cloned()
                            .unwrap_or(aikoql_kernel::Value::Null)
                    })
                    .collect();
                let kh: String = key
                    .iter()
                    .map(|v| value_key(v).unwrap_or_else(|| format!("{v:?}")))
                    .collect::<Vec<_>>()
                    .join("\u{1f}");
                let i = match idx.get(&kh) {
                    Some(&i) => i,
                    None => {
                        idx.insert(kh, groups.len());
                        groups.push((key, Vec::new()));
                        groups.len() - 1
                    }
                };
                groups[i].1.push(ko);
            }
        }
        let mut out_groups: Vec<aikoql_kernel::PropertyMap> = Vec::with_capacity(groups.len());
        for (key, rows) in &groups {
            let mut row = aikoql_kernel::PropertyMap::new();
            for (col, val) in keys.iter().zip(key) {
                row.insert(col.clone(), val.clone());
            }
            for call in aggs {
                row.insert(
                    aikoql_runtime::agg_name(&call.func, &call.field),
                    compute_agg(&call.func, &call.field, rows)?,
                );
            }
            out_groups.push(row);
        }
        // Sort and Limit before Project so sorting by a non-projected field works accurately.
        if let Some(skeys) = sort_keys {
            out_groups.sort_by(|a, b| aikoql_runtime::compare_by_keys(skeys, a, b));
        }
        if let Some((lim, off)) = limit_spec {
            let end = off.saturating_add(lim);
            out_groups = out_groups.into_iter().take(end).skip(off).collect();
        }
        if let Some(fields) = project_fields {
            if !fields.is_empty() && !fields.iter().any(|f| f == "*") {
                for row in &mut out_groups {
                    row.retain(|k, _| fields.contains(k));
                }
            }
        }
        return Ok(FederatedPipelineOutcome {
            row_set: aikoql_runtime::RowSet::Grouped(out_groups),
            left_dialect,
            left_table,
            left_rows,
            left_truncated: false,
            join_execution,
            aggregate_execution,
            right_executions,
        });
    }

    // Joined without Aggregate: Sort and Limit before Project, respecting "*".
    let mut pairs = joined_pairs.unwrap_or_default();
    if let Some(skeys) = sort_keys {
        pairs.sort_by(|(la, _), (lb, _)| {
            aikoql_runtime::compare_by_keys(skeys, &la.properties, &lb.properties)
        });
    }
    if let Some((lim, off)) = limit_spec {
        let end = off.saturating_add(lim);
        pairs = pairs.into_iter().take(end).skip(off).collect();
    }
    if let Some(fields) = project_fields {
        if !fields.is_empty() && !fields.iter().any(|f| f == "*") {
            for (l, r) in &mut pairs {
                l.properties.retain(|k, _| fields.contains(k));
                if let Some(ro) = r {
                    ro.properties.retain(|k, _| fields.contains(k));
                }
            }
        }
    }
    Ok(FederatedPipelineOutcome {
        row_set: aikoql_runtime::RowSet::Joined(pairs),
        left_dialect,
        left_table,
        left_rows,
        left_truncated: false,
        join_execution,
        aggregate_execution,
        right_executions,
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
            assert!(k
                .scan_by_type(&admin, "fedcrm:customers")
                .unwrap()
                .is_empty());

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
            assert!(k
                .scan_by_type(&admin, "fedcrm:customers")
                .unwrap()
                .is_empty());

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

            // Federated self-join executes via federated_hash without importing any rows.
            let joined = crate::tools::query::tool_aikoql(
                &k,
                &json!({
                    "query": "MATCH Customer JOIN Customer ON id == id RETURN name",
                    "subject": "admin",
                    "roles": ["admin"]
                }),
            )
            .unwrap();
            assert_eq!(joined["results"].as_array().unwrap().len(), 3, "{joined}");
            assert_eq!(
                joined["provenance"]["mappings"][0]["join_execution"],
                json!("federated_hash")
            );
            assert!(k
                .scan_by_type(&admin, "fedcrm:customers")
                .unwrap()
                .is_empty());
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

    #[test]
    fn p11_federated_cross_db_hash_join_and_group_by_aggregate() {
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        let pid = std::process::id();
        let db_orders = std::env::temp_dir().join(format!("p11-fed-orders-{pid}.sqlite"));
        let db_custs = std::env::temp_dir().join(format!("p11-fed-custs-{pid}.sqlite"));
        let _ = std::fs::remove_file(&db_orders);
        let _ = std::fs::remove_file(&db_custs);
        {
            let c1 = rusqlite::Connection::open(&db_orders).unwrap();
            c1.execute_batch(
                "CREATE TABLE orders (order_id INTEGER PRIMARY KEY, cust_id TEXT, region TEXT, amount INTEGER);
                 INSERT INTO orders VALUES (1, '10', 'west', 100), (2, '10', 'west', 50), (3, '20', 'east', 200), (4, '99', 'east', 25);",
            )
            .unwrap();
            let c2 = rusqlite::Connection::open(&db_custs).unwrap();
            c2.execute_batch(
                "CREATE TABLE customers (id INTEGER PRIMARY KEY, cname TEXT);
                 INSERT INTO customers VALUES (10, 'Acme'), (20, 'Beta');",
            )
            .unwrap();
        }
        let s_orders = sqlite_source("ordsrc", None);
        let s_custs = sqlite_source("custsrc", None);
        with_test_sources(
            vec![s_orders, s_custs],
            vec![
                ("ordsrc".into(), conn(&db_orders)),
                ("custsrc".into(), conn(&db_custs)),
            ],
            || {
                crate::tools::tool_save_ontology(
                    &k,
                    &json!({
                        "subject": "admin",
                        "roles": ["admin"],
                        "definition": {
                            "namespace": "p11fedjoin",
                            "version": "1",
                            "classes": [
                                {"name": "Order", "properties": ["order_id", "cust_id", "region", "amount"]},
                                {"name": "Customer", "properties": ["id", "cname"]}
                            ],
                            "property_defs": [
                                {"name": "order_id", "type": "Int"},
                                {"name": "cust_id", "type": "Int"},
                                {"name": "region", "type": "Text"},
                                {"name": "amount", "type": "Int"},
                                {"name": "id", "type": "Int"},
                                {"name": "cname", "type": "Text"}
                            ],
                            "mappings": [
                                {
                                    "source": "ordsrc",
                                    "physical_type": "ordsrc:orders",
                                    "class": "Order",
                                    "identity": ["order_id"],
                                    "storage": "federated",
                                    "property_map": {"order_id": "order_id", "cust_id": "cust_id", "region": "region", "amount": "amount"}
                                },
                                {
                                    "source": "custsrc",
                                    "physical_type": "custsrc:customers",
                                    "class": "Customer",
                                    "identity": ["id"],
                                    "storage": "federated",
                                    "property_map": {"id": "id", "cname": "cname"}
                                }
                            ]
                        }
                    }),
                )
                .unwrap();

                // 1. Cross-DB INNER JOIN (zero rows imported into kernel).
                let inner = crate::tools::query::tool_aikoql(
                    &k,
                    &json!({
                        "query": "MATCH Order JOIN Customer ON cust_id == id RETURN *",
                        "subject": "admin",
                        "roles": ["admin"]
                    }),
                )
                .unwrap();
                assert_eq!(inner["results"].as_array().unwrap().len(), 3, "{inner}");
                assert_eq!(
                    inner["provenance"]["mappings"][0]["join_execution"],
                    json!("federated_hash")
                );
                assert_eq!(
                    inner["provenance"]["joins"][0]["joined"][0]["execution"],
                    json!("federated")
                );

                // 2. Cross-DB JOIN + GROUP BY + COUNT(*) + SUM(amount).
                let grp = crate::tools::query::tool_aikoql(
                    &k,
                    &json!({
                        "query": "MATCH Order JOIN Customer ON cust_id == id GROUP BY region, COUNT(*), SUM(amount) RETURN *",
                        "subject": "admin",
                        "roles": ["admin"]
                    }),
                )
                .unwrap();
                let groups = grp["results"].as_array().unwrap();
                assert_eq!(groups.len(), 2, "{grp}");
                assert_eq!(
                    grp["provenance"]["mappings"][0]["aggregate_execution"],
                    json!("federated_exact")
                );
                let west = groups
                    .iter()
                    .find(|g| g["properties"]["region"] == "west")
                    .unwrap();
                assert_eq!(west["properties"]["count"], json!(2));
                assert_eq!(west["properties"]["sum(amount)"], json!(150));

                // 3. Single-source GROUP BY without JOIN.
                let solo = crate::tools::query::tool_aikoql(
                    &k,
                    &json!({
                        "query": "MATCH Order GROUP BY region, COUNT(*), SUM(amount) RETURN *",
                        "subject": "admin",
                        "roles": ["admin"]
                    }),
                )
                .unwrap();
                let solo_east = solo["results"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|g| g["properties"]["region"] == "east")
                    .unwrap();
                assert_eq!(solo_east["properties"]["count"], json!(2));
                assert_eq!(solo_east["properties"]["sum(amount)"], json!(225));
            },
        );
        let _ = std::fs::remove_file(&db_orders);
        let _ = std::fs::remove_file(&db_custs);
    }

    #[test]
    fn red_team_federated_agg_overflow_nan_and_mixed_types() {
        use aikoql_kernel::ir::AggFunc;
        use aikoql_kernel::Value;
        // -0.0 and 0.0 match; NaN never matches.
        assert_eq!(
            value_key(&Value::Float(-0.0)),
            value_key(&Value::Float(0.0))
        );
        assert_eq!(value_key(&Value::Float(f64::NAN)), None);
        assert_eq!(value_key(&Value::Null), None);

        let make_ko = |v: Value| {
            let mut ko = KnowledgeObject {
                koid: aikoql_kernel::KOID([1; 16]),
                version: 0,
                commit_ts: 0,
                metadata: aikoql_kernel::Metadata {
                    type_name: "t".into(),
                    tenant: None,
                    schema_version: 1,
                    tags: vec![],
                },
                properties: aikoql_kernel::PropertyMap::from([("v".into(), v)]),
                semantic: None,
                relationships: vec![],
                event_refs: vec![],
                security: aikoql_kernel::SecurityDescriptor {
                    owner: "a".into(),
                    acl: vec![],
                    classification: None,
                },
                lifecycle: aikoql_kernel::Lifecycle {
                    state: aikoql_kernel::LifecycleState::Active,
                    origin: aikoql_kernel::Origin::Human,
                },
                extensions: aikoql_kernel::ExtensionMap::new(),
            };
            ko.koid = aikoql_kernel::KOID([2; 16]);
            ko
        };
        let a = make_ko(Value::Int(i64::MAX));
        let b = make_ko(Value::Int(1));
        assert!(compute_agg(&AggFunc::Sum, &Some("v".into()), &[&a, &b]).is_err());

        let t = make_ko(Value::Text("z".into()));
        let n = make_ko(Value::Int(1));
        assert!(compute_agg(&AggFunc::Min, &Some("v".into()), &[&t, &n]).is_err());
    }

    #[test]
    fn p11_materialized_left_join_federated_right() {
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        let pid = std::process::id();
        let db_custs = std::env::temp_dir().join(format!("p11-mat-fed-custs-{pid}.sqlite"));
        let _ = std::fs::remove_file(&db_custs);
        {
            let c = rusqlite::Connection::open(&db_custs).unwrap();
            c.execute_batch(
                "CREATE TABLE customers (id INTEGER PRIMARY KEY, cname TEXT);
                 INSERT INTO customers VALUES (10, 'Acme'), (20, 'Beta');",
            )
            .unwrap();
        }
        let s_custs = sqlite_source("custsrc", None);
        with_test_sources(
            vec![s_custs],
            vec![("custsrc".into(), conn(&db_custs))],
            || {
                crate::tools::tool_save_ontology(
                    &k,
                    &json!({
                        "subject": "admin",
                        "roles": ["admin"],
                        "definition": {
                            "namespace": "p11matfed",
                            "version": "1",
                            "classes": [
                                {"name": "LocalOrder", "properties": ["order_id", "cust_id"]},
                                {"name": "RemoteCustomer", "properties": ["id", "cname"]}
                            ],
                            "property_defs": [
                                {"name": "order_id", "type": "Int"},
                                {"name": "cust_id", "type": "Int"},
                                {"name": "id", "type": "Int"},
                                {"name": "cname", "type": "Text"}
                            ],
                            "mappings": [
                                {
                                    "source": "kernel",
                                    "physical_type": "local_orders",
                                    "class": "LocalOrder",
                                    "property_map": {"order_id": "order_id", "cust_id": "cust_id"}
                                },
                                {
                                    "source": "custsrc",
                                    "physical_type": "custsrc:customers",
                                    "class": "RemoteCustomer",
                                    "identity": ["id"],
                                    "storage": "federated",
                                    "property_map": {"id": "id", "cname": "cname"}
                                }
                            ]
                        }
                    }),
                )
                .unwrap();
                crate::tools::tool_remember(
                &k,
                &json!({"subject": "admin", "roles": ["admin"], "type_name": "local_orders", "properties": {"order_id": 1, "cust_id": 10}}),
            )
            .unwrap();
                crate::tools::tool_remember(
                &k,
                &json!({"subject": "admin", "roles": ["admin"], "type_name": "local_orders", "properties": {"order_id": 2, "cust_id": 99}}),
            )
            .unwrap();
                let ans = crate::tools::query::tool_aikoql(
                    &k,
                    &json!({
                        "query": "MATCH LocalOrder JOIN RemoteCustomer ON cust_id == id RETURN *",
                        "subject": "admin",
                        "roles": ["admin"]
                    }),
                )
                .unwrap();
                let rows = ans["results"].as_array().unwrap();
                assert_eq!(rows.len(), 1, "{ans}");
                assert_eq!(rows[0]["properties"]["order_id"], json!(1));
                assert_eq!(
                    ans["provenance"]["joins"][0]["joined"][0]["execution"],
                    json!("federated")
                );
                assert_eq!(
                    ans["provenance"]["joins"][0]["joined"][0]["dialect"],
                    json!("sqlite")
                );
            },
        );
        let _ = std::fs::remove_file(&db_custs);
    }

    #[test]
    fn red_team_federated_skewed_join_is_refused_before_cloning() {
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        let pid = std::process::id();
        let db_skew = std::env::temp_dir().join(format!("p01-fed-skew-{pid}.sqlite"));
        let _ = std::fs::remove_file(&db_skew);
        {
            let c = rusqlite::Connection::open(&db_skew).unwrap();
            c.execute_batch("CREATE TABLE r (id INTEGER PRIMARY KEY, dept TEXT);")
                .unwrap();
            let mut stmt = c
                .prepare("INSERT INTO r (id, dept) VALUES (?1, 'SAME')")
                .unwrap();
            for i in 1..=500i64 {
                stmt.execute([i]).unwrap();
            }
        }
        let s_skew = sqlite_source("skewsrc", None);
        with_test_sources(
            vec![s_skew],
            vec![("skewsrc".into(), conn(&db_skew))],
            || {
                crate::tools::tool_save_ontology(
                    &k,
                    &json!({
                        "subject": "admin",
                        "roles": ["admin"],
                        "definition": {
                            "namespace": "p01skew",
                            "version": "1",
                            "classes": [
                                {"name": "SkewLeft", "properties": ["dept"]},
                                {"name": "SkewRight", "properties": ["id", "dept"]}
                            ],
                            "property_defs": [
                                {"name": "id", "type": "Int"},
                                {"name": "dept", "type": "Text"}
                            ],
                            "mappings": [
                                {
                                    "source": "kernel",
                                    "physical_type": "skew_left",
                                    "class": "SkewLeft",
                                    "property_map": {"dept": "dept"}
                                },
                                {
                                    "source": "skewsrc",
                                    "physical_type": "skewsrc:r",
                                    "class": "SkewRight",
                                    "identity": ["id"],
                                    "storage": "federated",
                                    "property_map": {"id": "id", "dept": "dept"}
                                }
                            ]
                        }
                    }),
                )
                .unwrap();
                for _ in 0..500 {
                    crate::tools::tool_remember(
                        &k,
                        &json!({
                            "subject": "admin",
                            "roles": ["admin"],
                            "type_name": "skew_left",
                            "properties": {"dept": "SAME"}
                        }),
                    )
                    .unwrap();
                }
                let err = crate::tools::query::tool_aikoql(
                    &k,
                    &json!({
                        "query": "MATCH SkewLeft JOIN SkewRight ON dept == dept RETURN *",
                        "subject": "admin",
                        "roles": ["admin"]
                    }),
                )
                .expect_err("500x500 skewed join (250,000 pairs) must be refused");
                assert!(
                    err.contains("exceeds cap 100000 (skewed join fan-out)"),
                    "unexpected error: {err}"
                );
            },
        );
        let _ = std::fs::remove_file(&db_skew);
    }
}
