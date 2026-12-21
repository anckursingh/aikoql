use super::{context, contracts, GenerationGate};
use crate::{json, Kernel, OntologyRegistry, Subject, J};
use sha2::{Digest, Sha256};
use std::time::{Duration, Instant};

const MAX_CANDIDATES: usize = 4096;
const MAX_RESPONSE_BYTES: usize = 512 * 1024;
const EXECUTION_TIMEOUT: Duration = Duration::from_secs(3);
static EXECUTION_GATE: GenerationGate = GenerationGate::new(2);

pub(super) struct ExecutedRead {
    pub(super) summary: J,
    pub(super) evidence: Vec<J>,
    pub(super) warnings: Vec<J>,
    pub(super) read_head: (u64, [u8; 32]),
}

pub(super) fn read(
    kernel: &Kernel,
    caller: &Subject,
    ontology: &OntologyRegistry,
    request: &contracts::IntelligenceRequest,
    query: &str,
    snapshot: &context::ContextSnapshot,
) -> Result<ExecutedRead, String> {
    let _permit = EXECUTION_GATE
        .try_acquire()
        .map_err(|_| "intelligence execution concurrency limit reached".to_string())?;
    let limit = super::validate_read_query(query)
        .ok()
        .and_then(|ast| ast.limit)
        .filter(|limit| *limit <= request.max_rows.unwrap_or(contracts::MAX_ROWS) as usize)
        .ok_or("invalid intelligence execution row limit")?;
    let plan = crate::semantic_query::compile_at(query, caller, ontology)
        .map_err(|_| "intelligence query could not be compiled for execution".to_string())?;
    let visible = snapshot
        .classes
        .iter()
        .find(|class| plan.class.as_deref() == Some(class.name.as_str()))
        .ok_or("execution requires a class in the caller-visible ontology")?;
    let read_head = journal_head(kernel)?;
    let deadline = Instant::now() + EXECUTION_TIMEOUT;
    let masked_before = aikoql_kernel::masked_on_this_thread();
    let mut rows = crate::semantic_query::run_bounded_read(kernel, &plan, MAX_CANDIDATES, deadline)
        .map_err(|_| {
            "intelligence query could not be completed within execution limits".to_string()
        })?;
    let partial = aikoql_kernel::masked_on_this_thread() != masked_before;
    for row in &mut rows.rows {
        if Instant::now() >= deadline {
            return Err("intelligence query could not be completed within execution limits".into());
        }
        confirm_readable_head(kernel, caller, row)?;
        if let Some(properties) = row["properties"].as_object_mut() {
            properties.retain(|name, _| visible.properties.iter().any(|p| p.name == *name));
        }
    }
    let warnings = rows
        .warnings
        .iter()
        .map(|warning| json!({"code": warning.code, "message": warning.message}))
        .collect();
    let (mut summary, evidence) = pack_rows(rows.rows, limit, snapshot)?;
    summary["partial"] = json!(partial);
    Ok(ExecutedRead {
        summary,
        evidence,
        warnings,
        read_head,
    })
}

pub(super) fn journal_head(kernel: &Kernel) -> Result<(u64, [u8; 32]), String> {
    kernel
        .journal_head()
        .map_err(|_| "intelligence execution could not verify its read boundary".into())
}

fn confirm_readable_head(kernel: &Kernel, caller: &Subject, row: &J) -> Result<(), String> {
    let changed =
        || "CONTEXT_CHANGED: a result record changed or is no longer readable; retry".to_string();
    let id = row["koid"]
        .as_str()
        .and_then(|value| crate::KOID::from_hex(value).ok())
        .ok_or_else(changed)?;
    let head = kernel
        .get(crate::KnowledgeContext::from(caller), &id)
        .map_err(|_| changed())?;
    if head.lifecycle.state == crate::LifecycleState::Deleted
        || row["version"].as_u64() != Some(head.version)
    {
        return Err(changed());
    }
    Ok(())
}

fn pack_rows(
    rows: Vec<J>,
    limit: usize,
    snapshot: &context::ContextSnapshot,
) -> Result<(J, Vec<J>), String> {
    if rows.len() > limit {
        return Err("intelligence execution exceeded its row budget".into());
    }
    let mut bytes = 0usize;
    let mut evidence = Vec::with_capacity(rows.len());
    let mut results = Vec::with_capacity(rows.len());
    for mut row in rows {
        if let Some(properties) = row.as_object_mut() {
            properties.remove("shadowed");
        }
        let citation = row_evidence(&row, snapshot)?;
        row["evidence_id"] = citation["evidence_id"].clone();
        bytes = bytes
            .saturating_add(
                serde_json::to_vec(&row)
                    .map_err(|_| "cannot encode execution row")?
                    .len(),
            )
            .saturating_add(
                serde_json::to_vec(&citation)
                    .map_err(|_| "cannot encode execution evidence")?
                    .len(),
            );
        if bytes > MAX_RESPONSE_BYTES {
            return Err("intelligence execution exceeded its response budget".into());
        }
        results.push(row);
        evidence.push(citation);
    }
    let count = results.len();
    Ok((
        json!({
            "kind": "database_rows",
            "rows": results,
            "row_count": count,
            "limit": limit,
            "limit_reached": count == limit,
        }),
        evidence,
    ))
}

fn row_evidence(row: &J, snapshot: &context::ContextSnapshot) -> Result<J, String> {
    let koid = row["koid"].as_str().ok_or("result lacks record identity")?;
    let version = row["version"]
        .as_u64()
        .ok_or("result lacks record version")?;
    let projected = row["properties"]
        .as_object()
        .ok_or("result lacks projected properties")?;
    let digest = Sha256::digest(
        serde_json::to_vec(&(koid, version, projected))
            .map_err(|_| "cannot encode evidence identity")?,
    );
    Ok(json!({
        "evidence_id": format!("row-{digest:x}"),
        "koid": koid,
        "version": version,
        "class": row["class"].as_str().or(row["type_name"].as_str()),
        "properties": projected,
        "source_ref": row["source"],
        "ontology_version": snapshot.ontology_version,
    }))
}
