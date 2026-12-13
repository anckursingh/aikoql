use crate::{json, Kernel, Subject, J};
use aikoql_ingestion::{compile_context, Evidence, FactCandidate, KnowledgeIr};

/// The model never sees the document excerpts on this path. Compile only
/// redacted, caller-visible evidence already fetched by Ask retrieval.
pub(super) fn answer(kernel: &Kernel, caller: &Subject, question: &str) -> Result<J, String> {
    let candidates = crate::chat::context::try_retrieve_fallback(
        kernel,
        &caller.name,
        &caller.roles,
        caller.tenant.as_deref(),
        question,
    )?;
    let ir = KnowledgeIr {
        facts: candidates
            .into_iter()
            .map(|fact| FactCandidate {
                statement: fact.statement,
                confidence: 1.0,
                evidence: Evidence {
                    document_id: Some(fact.koid),
                    extractor: "stored_record_excerpt".into(),
                    ..Evidence::default()
                },
                ..FactCandidate::default()
            })
            .collect(),
        ..KnowledgeIr::default()
    };
    let context = compile_context(question, &ir, 2000);
    let evidence: Vec<J> = context
        .facts
        .into_iter()
        .filter_map(|fact| {
            let source = fact.evidence?.document_id?;
            Some(json!({"koid": source, "properties": {"excerpt": fact.statement}}))
        })
        .collect();
    Ok(json!({
        "status": "completed",
        "execution": {"kind": "document_evidence", "row_count": evidence.len(), "trimmed": context.trimmed},
        "evidence": evidence,
    }))
}
