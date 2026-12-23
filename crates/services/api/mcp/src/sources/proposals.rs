//! Recording a discovery run: its proposals, the evidence behind them and the run itself, in one
//! kernel transaction, so a run is stored whole or not at all.

use aikoql_ingestion::proposal_adapters::Proposed;
use aikoql_kernel::knowledge::diagnostics::Diagnostic;
use aikoql_kernel::knowledge::kom::{EpistemicStatus, Origin};
use aikoql_kernel::knowledge::proposal::{
    EvidenceDef, ProposalDef, ProposalSet, RunDef, SourceRef, EVIDENCES, EVIDENCE_TYPE,
    PROPOSAL_TYPE, RUN_TYPE,
};
use aikoql_kernel::{
    Direction, KError, Kernel, KnowledgeContext, KnowledgeObject, Metadata, RelationshipRef,
    RememberRequest, TransactionOp, Value, KOID,
};
use std::collections::{BTreeMap, BTreeSet};

/// The most proposals one run records. A run is one transaction, so this bounds its size. All
/// 166 Spider databases in one run make 6,626 proposals and 6,770 pieces of evidence as
/// published, with their foreign keys, and 5,845 and 5,989 with the keys stripped
/// (benchmarks/results/ontology/2026-12-05-proposals.json); this allows about three times that.
pub(crate) const MAX_RUN_PROPOSALS: usize = 20_000;

/// One run to record.
pub(crate) struct RunInput {
    pub tenant: Option<String>,
    /// Each source the run read, with the snapshot it saw.
    pub sources: Vec<SourceRef>,
    pub policies: Vec<String>,
    pub created_at: u64,
    pub proposals: Vec<Proposed>,
    /// What the run skipped and why (bounded, no source values).
    pub warnings: Vec<String>,
}

/// What recording a run did.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RunReport {
    pub run: KOID,
    pub proposals: u64,
    pub evidence: u64,
    /// Objects created or updated by this call.
    pub written: usize,
    /// The run was already stored, so nothing was written.
    pub already_recorded: bool,
}

/// The writes one run needs, in the order they commit: evidence, proposals, then the run.
pub(crate) struct Plan {
    pub ops: Vec<TransactionOp>,
    pub report: RunReport,
}

fn meta(type_name: &str, tenant: Option<&str>) -> Metadata {
    Metadata {
        type_name: type_name.into(),
        tenant: tenant.map(String::from),
        schema_version: 1,
        tags: vec![],
    }
}

/// The stored object at `id`, if there is one. One of another type there is refused: these ids
/// come from content, so only a forged write puts something else at one.
fn existing(
    k: &Kernel,
    ctx: &KnowledgeContext,
    id: &KOID,
    ty: &str,
) -> Result<Option<KnowledgeObject>, String> {
    match k.get(ctx.clone(), id) {
        Ok(ko) if ko.metadata.type_name == ty => Ok(Some(ko)),
        Ok(_) => Err(format!("object {} is not a {ty} record", id.to_hex())),
        Err(KError::NotFound(_)) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

/// A new record. Discovery derived it: the caller only asked for it to be recorded and approved
/// nothing, so the kernel stamps it from origin Reason (inferred, agent_derived, global).
/// Reviewers read what they decide on: the record grants the reviewer role read access.
fn create(ctx: &KnowledgeContext, ty: &str, tenant: Option<&str>, id: KOID) -> RememberRequest {
    let mut r = RememberRequest::create(ctx.clone(), meta(ty, tenant));
    r.koid = Some(id);
    r.origin = Origin::Reason;
    r.security = Some(aikoql_kernel::SecurityDescriptor {
        owner: ctx.subject.name.clone(),
        acl: vec![aikoql_kernel::AclEntry {
            principal: aikoql_kernel::knowledge::governance::REVIEWER_ROLE.into(),
            action: aikoql_kernel::Action::Read,
            effect: aikoql_kernel::Effect::Allow,
        }],
        classification: None,
    });
    r
}

/// The edges that say which evidence backs a proposal: evidence -> proposal.
fn evidences(p: &ProposalDef) -> Vec<RelationshipRef> {
    p.evidence_refs
        .iter()
        .map(|e| RelationshipRef {
            rel_type: EVIDENCES.into(),
            target: *e,
            direction: Direction::Inbound,
        })
        .collect()
}

/// The writes that record `input`, or none when the run is already stored. Proposals already
/// stored by another run take this run's evidence (one new version); one that would gain
/// nothing but a newer time is left alone.
pub(crate) fn plan_run(
    k: &Kernel,
    ctx: &KnowledgeContext,
    input: &RunInput,
    cap: usize,
) -> Result<Plan, String> {
    let tenant = input.tenant.as_deref();
    if ctx.subject.tenant.is_some() && ctx.subject.tenant.as_deref() != tenant {
        return Err("a run is recorded only in the caller's own tenant".into());
    }
    let mut run = RunDef {
        sources: input.sources.clone(),
        policies: input.policies.clone(),
        created_at: input.created_at,
        warnings: input.warnings.clone(),
        ..Default::default()
    };
    let run_id = run.id(tenant);
    if input.proposals.len() > cap {
        let d = Diagnostic::new("ONT-GOV-002", Some(&run_id), "record").expect("in the table");
        return Err(d.to_string());
    }
    if input.proposals.iter().any(|p| p.proposal.run != run_id) {
        return Err("a proposal names another discovery run than the one recorded".into());
    }
    let import_run = input
        .proposals
        .iter()
        .any(|proposed| proposed.proposal.method.ends_with("_import"));
    let existing_run = existing(k, ctx, &run_id, RUN_TYPE)?;
    if let Some(ko) = existing_run.as_ref().filter(|_| !import_run) {
        // Generic discovery keeps its established retry contract: the first
        // run wins even if a model later suggests different candidates.
        // Older runs also have no proposal_ids manifest.
        let stored = RunDef::from_property_map(&ko.properties).map_err(|e| e.to_string())?;
        return Ok(Plan {
            ops: Vec::new(),
            report: RunReport {
                run: run_id,
                proposals: stored.proposal_count,
                evidence: stored.evidence_count,
                written: 0,
                already_recorded: true,
            },
        });
    }
    let err = |e: KError| e.to_string();
    let mut set = ProposalSet::new(tenant);
    let mut evidence: BTreeMap<KOID, &EvidenceDef> = BTreeMap::new();
    for p in &input.proposals {
        set.add(p.proposal.clone()).map_err(err)?;
        for e in &p.evidence {
            evidence.insert(e.id(tenant).map_err(err)?, e);
        }
    }
    run.proposal_count = set.len() as u64;
    run.proposal_ids = set.iter().map(|(id, _)| *id).collect();
    if import_run {
        run.proposal_order = input
            .proposals
            .iter()
            .map(|proposed| proposed.proposal.id(tenant).map_err(err))
            .collect::<Result<Vec<_>, _>>()?;
        if run.proposal_order.len() != run.proposal_ids.len() {
            return Err("import run repeats a candidate".into());
        }
    }
    run.evidence_count = evidence.len() as u64;
    if let Some(ko) = existing_run {
        let mut stored = RunDef::from_property_map(&ko.properties).map_err(|e| e.to_string())?;
        stored.created_at = run.created_at;
        // Runs written before ordered manifests retain their unchanged retry
        // contract. They cannot acquire an invented order on an old record.
        if stored.proposal_order.is_empty() {
            run.proposal_order.clear();
        }
        if stored != run {
            return Err("existing discovery run does not match the planned proposal batch".into());
        }
        for (id, proposed) in set.iter() {
            let Some(record) = existing(k, ctx, id, PROPOSAL_TYPE)? else {
                return Err("existing import run is missing a proposal".into());
            };
            let mut saved = ProposalDef::from_property_map(&record.properties).map_err(err)?;
            saved.created_at = proposed.created_at;
            let mut saved_properties = saved.to_property_map();
            // The governance seal stamps this kernel-owned pin on write.
            saved_properties.remove("governance_policy");
            if saved_properties != proposed.to_property_map() {
                return Err("existing import proposal differs from the planned candidate".into());
            }
        }
        for (id, planned) in &evidence {
            let Some(record) = existing(k, ctx, id, EVIDENCE_TYPE)? else {
                return Err("existing import run is missing evidence".into());
            };
            let mut saved = EvidenceDef::from_property_map(&record.properties).map_err(err)?;
            saved.observed_at = planned.observed_at;
            if saved != **planned {
                return Err("existing import evidence differs from the planned observation".into());
            }
        }
        return Ok(Plan {
            ops: Vec::new(),
            report: RunReport {
                run: run_id,
                proposals: run.proposal_count,
                evidence: run.evidence_count,
                written: 0,
                already_recorded: true,
            },
        });
    }
    let mut ops = Vec::new();
    for (id, e) in &evidence {
        if let Some(record) = existing(k, ctx, id, EVIDENCE_TYPE)? {
            if import_run {
                let mut saved = EvidenceDef::from_property_map(&record.properties).map_err(err)?;
                saved.observed_at = e.observed_at;
                if saved != **e {
                    return Err(
                        "existing import evidence differs from the planned observation".into(),
                    );
                }
            }
        } else {
            let mut r = create(ctx, EVIDENCE_TYPE, tenant, *id);
            r.properties = e.to_property_map();
            // evidence says what was seen in a source's schema, not what was concluded from it
            r.extensions.insert(
                KnowledgeObject::EXT_EPISTEMIC_STATUS.into(),
                Value::Text(EpistemicStatus::Observed.as_str().into()),
            );
            ops.push(TransactionOp::new(ctx.clone(), r));
        }
    }
    for (id, p) in set.iter() {
        if let Some(missing) = p.evidence_refs.iter().find(|e| !evidence.contains_key(e)) {
            return Err(format!(
                "a proposal points at evidence {} it doesn't bring",
                missing.to_hex()
            ));
        }
        let r = match existing(k, ctx, id, PROPOSAL_TYPE)? {
            None => {
                let mut r = create(ctx, PROPOSAL_TYPE, tenant, *id);
                r.properties = p.to_property_map();
                r.relationships = evidences(p);
                r
            }
            Some(ko) => {
                let stored = ProposalDef::from_property_map(&ko.properties).map_err(err)?;
                let merged = stored.merge(p).map_err(err)?;
                let mut unchanged = merged.clone();
                unchanged.created_at = stored.created_at;
                unchanged.run = stored.run;
                if unchanged == stored {
                    continue;
                }
                let mut r = RememberRequest::update(ctx.clone(), *id, meta(PROPOSAL_TYPE, tenant));
                r.expected_version = Some(ko.version);
                // a write replaces the vector as given, as remember does: keep the stored one
                r.semantic = ko.semantic.clone();
                r.properties = merged.to_property_map();
                r.relationships = evidences(&merged);
                r
            }
        };
        ops.push(TransactionOp::new(ctx.clone(), r));
    }
    let mut r = create(ctx, RUN_TYPE, tenant, run_id);
    r.properties = run.to_property_map();
    ops.push(TransactionOp::new(ctx.clone(), r));
    let report = RunReport {
        run: run_id,
        proposals: run.proposal_count,
        evidence: run.evidence_count,
        written: ops.len(),
        already_recorded: false,
    };
    Ok(Plan { ops, report })
}

/// Records a run in one transaction: all of it, or nothing. Recording the same run again writes
/// nothing and reports what is stored.
pub(crate) fn record_run(
    k: &Kernel,
    ctx: &KnowledgeContext,
    input: &RunInput,
) -> Result<RunReport, String> {
    let plan = plan_run(k, ctx, input, MAX_RUN_PROPOSALS)?;
    if !plan.ops.is_empty() {
        if let Err(write_error) = k.transact_records(plan.ops) {
            // Another caller may have committed the same deterministic run
            // after planning. Only an observed complete run turns this exact
            // retry into success; unrelated transaction errors stay errors.
            let after = plan_run(k, ctx, input, MAX_RUN_PROPOSALS)?;
            if after.report.already_recorded {
                return Ok(after.report);
            }
            return Err(write_error.to_string());
        }
    }
    Ok(plan.report)
}

/// Records the drift of the `tenant` scope's published mappings from its recorded schemas as
/// change proposals, in one run; the published ontology itself is never touched.
pub(crate) fn record_drift(
    k: &Kernel,
    ctx: &KnowledgeContext,
    tenant: Option<&str>,
) -> Result<crate::J, String> {
    use aikoql_kernel::knowledge::proposal::{
        run_id, Basis, CompatibilityImpact, EvidenceKind, ProposalKind,
    };
    let mut reply = serde_json::json!({
        "proposals": 0, "written": 0, "already_recorded": false, "warnings": [],
    });
    // only a published (manual) ontology is held to its mappings; rediscovery refreshes its own
    let Some((ko, "manual")) = crate::http::active_ontology_for(k, tenant) else {
        return Ok(reply);
    };
    let def = aikoql_kernel::OntologyDef::from_ko(&ko).map_err(|e| e.to_string())?;
    let drift = super::checks::drift(k, tenant, &def)?;
    if drift.unknown {
        reply["warnings"] = serde_json::json!(["ONT-MAP-003"]);
    }
    if drift.gone.is_empty() {
        return Ok(reply);
    }
    // the run reads every recorded schema of the scope and the published version it checks
    let mut snapshots: Vec<(super::SourceConfig, String)> = Vec::new();
    for src in super::configured(k, tenant)?
        .into_iter()
        .filter(|s| s.tenant.as_deref() == tenant)
    {
        if let Some(meta) = super::store::latest_snapshot(k, &src)? {
            snapshots.push((src, meta.fingerprint()));
        }
    }
    snapshots.sort_by(|a, b| a.0.name.cmp(&b.0.name));
    let mut sources: Vec<SourceRef> = snapshots
        .iter()
        .map(|(s, f)| SourceRef {
            source: s.name.clone(),
            snapshot: Some(f.clone()),
            ..Default::default()
        })
        .collect();
    sources.push(SourceRef {
        source: PUBLISHED.into(),
        snapshot: Some(format!("{}@{}", ko.koid.to_hex(), ko.version)),
        ..Default::default()
    });
    let policies = vec![DRIFT_POLICY.to_string()];
    let run = run_id(tenant, &sources, &policies);
    let created_at = k.clock_now();
    let err = |e: KError| e.to_string();
    let mut proposals = Vec::new();
    for g in &drift.gone {
        let mut candidate = BTreeMap::from([
            (
                "drift".to_string(),
                Value::Text(
                    if g.field.is_some() {
                        "field_removed"
                    } else {
                        "container_removed"
                    }
                    .into(),
                ),
            ),
            ("source".to_string(), Value::Text(g.source.clone())),
            ("container".to_string(), Value::Text(g.container.clone())),
            ("class".to_string(), Value::Text(g.class.clone())),
        ]);
        if let Some(f) = &g.field {
            candidate.insert("field".to_string(), Value::Text(f.clone()));
        }
        // the source the mapping names is where the container was looked for (every source of
        // the kind, for a mapping that names a kind)
        let refs: Vec<SourceRef> = snapshots
            .iter()
            .filter(|(s, _)| s.name == g.source || s.kind.as_str() == g.source)
            .map(|(s, f)| SourceRef {
                source: s.name.clone(),
                container: Some(g.container.clone()),
                field: g.field.clone(),
                snapshot: Some(f.clone()),
                ..Default::default()
            })
            .collect();
        let subject = match &g.field {
            Some(f) => format!("{}.{f}", g.container),
            None => g.container.clone(),
        };
        let evidence: Vec<EvidenceDef> = refs
            .iter()
            .map(|r| EvidenceDef {
                subject: subject.clone(),
                kind: EvidenceKind::DeclaredSchema,
                source_ref: Some(r.clone()),
                method: DRIFT_METHOD.into(),
                method_version: "1".into(),
                observed_at: created_at,
                summary: BTreeMap::from([("absent".to_string(), Value::Text(subject.clone()))]),
                ..Default::default()
            })
            .collect();
        let evidence_refs = evidence
            .iter()
            .map(|e| e.id(tenant))
            .collect::<Result<_, _>>()
            .map_err(err)?;
        let proposal = ProposalDef {
            namespace: def.namespace.clone(),
            kind: ProposalKind::Mapping,
            candidate: Value::Map(candidate),
            source_refs: refs,
            evidence_refs,
            method: DRIFT_METHOD.into(),
            method_version: "1".into(),
            basis: Basis::ObservedFact,
            policy_version: DRIFT_POLICY.into(),
            created_at,
            run,
            warnings: vec![g.code.to_string()],
            impact: CompatibilityImpact::ConflictsWithPublished,
            ..Default::default()
        };
        proposals.push(Proposed { proposal, evidence });
    }
    let input = RunInput {
        tenant: tenant.map(String::from),
        sources,
        policies,
        created_at,
        proposals,
        warnings: Vec::new(),
    };
    let r = record_run(k, ctx, &input)?;
    reply["run"] = serde_json::json!(r.run.to_hex());
    reply["proposals"] = serde_json::json!(r.proposals);
    reply["written"] = serde_json::json!(r.written);
    reply["already_recorded"] = serde_json::json!(r.already_recorded);
    Ok(reply)
}

/// The policy that holds a published ontology's mappings to the recorded schemas.
const DRIFT_POLICY: &str = "schema_drift/1";
const DRIFT_METHOD: &str = "schema_drift";

/// The policies one recorded run applies, in the order they propose; the term rule follows them, named
/// with its dictionary version.
const POLICIES: [&str; 4] = [
    "suggest_identities/1",
    "suggest_links/3",
    "suggest_merges/1",
    "definition_from_sources/1",
];

/// The published ontology a run compares against is one of its inputs: a publish in between
/// makes the next run a new one.
const PUBLISHED: &str = "aikoql:published-ontology";

/// `POST /api/v1/sources/proposals {sources, tenant?}`: record what the named sources propose,
/// with the evidence behind it, as one run. Only what discovery itself proposes is recorded; the
/// owner's merges, keys, links and assertions are decisions, made on publish.
/// The most sources one recorded run may name; the run itself is bounded by its proposal cap.
const MAX_RUN_SOURCES: usize = 200;

/// The time a requested type model gets by default, and at most, in milliseconds.
const TYPE_MODEL_BUDGET_MS: u64 = 30_000;
const TYPE_MODEL_BUDGET_MAX_MS: u64 = 120_000;

#[cfg(test)]
static TEST_TYPE_MODEL: std::sync::Mutex<Option<std::sync::Arc<dyn aikoql_ingestion::TypeModel>>> =
    std::sync::Mutex::new(None);

/// Run `f` with `model` as the configured type model (tests only).
#[cfg(test)]
pub(crate) fn with_type_model<R>(
    model: Option<std::sync::Arc<dyn aikoql_ingestion::TypeModel>>,
    f: impl FnOnce() -> R,
) -> R {
    *TEST_TYPE_MODEL.lock().unwrap_or_else(|e| e.into_inner()) = model;
    let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    *TEST_TYPE_MODEL.lock().unwrap_or_else(|e| e.into_inner()) = None;
    match out {
        Ok(v) => v,
        Err(p) => std::panic::resume_unwind(p),
    }
}

/// The type model the server is configured with: the `[chat]` endpoint, if any.
fn configured_type_model() -> Option<std::sync::Arc<dyn aikoql_ingestion::TypeModel>> {
    #[cfg(test)]
    {
        TEST_TYPE_MODEL
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    #[cfg(not(test))]
    {
        use crate::chat::{client::HttpModel, types::ChatTypeModel};
        crate::chat::client::runtime_config().map(|runtime| {
            let model = HttpModel::new_with_key(runtime.config.clone(), runtime.api_key.clone());
            std::sync::Arc::new(ChatTypeModel::new(model, &runtime.config.model))
                as std::sync::Arc<dyn aikoql_ingestion::TypeModel>
        })
    }
}

/// `meta` with the source's stored profiles attached to its containers and fields.
fn with_profiles(
    k: &Kernel,
    src: &super::SourceConfig,
    meta: &aikoql_ingestion::ConnectorMetadata,
) -> Result<aikoql_ingestion::ConnectorMetadata, String> {
    let mut out = meta.clone();
    super::introspect::attach_profiles(&mut out, super::store::latest_profiles(k, src)?);
    Ok(out)
}

/// `type_model` and `type_model_budget_ms`: whether the caller asks a model, and for how long.
fn type_model_args(
    o: &serde_json::Map<String, crate::J>,
) -> Result<Option<std::time::Duration>, String> {
    use super::INVALID;
    let on = match o.get("type_model") {
        None | Some(crate::J::Null) => false,
        Some(crate::J::Bool(b)) => *b,
        Some(_) => return Err(format!("{INVALID}type_model must be true or false")),
    };
    let ms = match o.get("type_model_budget_ms") {
        None | Some(crate::J::Null) => TYPE_MODEL_BUDGET_MS,
        Some(v) => match v.as_u64() {
            Some(ms) if (1..=TYPE_MODEL_BUDGET_MAX_MS).contains(&ms) => ms,
            _ => {
                return Err(format!(
                    "{INVALID}type_model_budget_ms must be 1-{TYPE_MODEL_BUDGET_MAX_MS}"
                ))
            }
        },
    };
    Ok(on.then(|| std::time::Duration::from_millis(ms)))
}

pub(crate) fn tool_sources_proposals(
    k: &Kernel,
    args: &crate::J,
    db_path: &str,
) -> Result<crate::J, String> {
    let result = record_sources(k, args);
    let sources = args
        .get("sources")
        .map(|s| s.to_string())
        .unwrap_or_default();
    match &result {
        Ok(r) => super::audit(
            db_path,
            args,
            "recorded",
            &format!(
                "{} sources={sources} run={} written={}",
                super::reserved::audit_counts(r),
                r["run"],
                r["written"]
            ),
        ),
        Err(e) => super::audit(
            db_path,
            args,
            "error",
            &format!(
                "sources={sources} reason={}",
                e.chars().take(50).collect::<String>()
            ),
        ),
    }
    result
}

fn record_sources(k: &Kernel, args: &crate::J) -> Result<crate::J, String> {
    use super::{args_obj, find_source, name_arg, store, tenant_arg, INVALID, NO_SCHEMA};
    use aikoql_ingestion::proposal_adapters::{
        class_merge_proposals, draft_proposals, identity_proposals, link_proposals, term_proposals,
        ProposalContext,
    };
    use aikoql_ingestion::{
        definition_from_sources, suggest_identities, suggest_links, suggest_merges_counted,
        SourceInput,
    };
    use aikoql_kernel::knowledge::proposal::{run_id, CompatibilityImpact, ProposalKind};
    use aikoql_kernel::Value;

    let o = args_obj(args)?;
    let tenant = tenant_arg(o)?;
    let model = match type_model_args(o)? {
        None => None,
        Some(budget) => Some((
            configured_type_model().ok_or_else(|| {
                format!("{INVALID}type_model was requested but no type model is configured ([chat] in the server config)")
            })?,
            budget,
        )),
    };
    let mut names: Vec<String> = match o.get("sources") {
        Some(crate::J::Array(a)) if !a.is_empty() && a.len() <= MAX_RUN_SOURCES => a
            .iter()
            .map(|n| name_arg(Some(n), "sources[]"))
            .collect::<Result<_, _>>()?,
        _ => {
            return Err(format!(
                "{INVALID}sources must be a list of 1-{MAX_RUN_SOURCES} source names"
            ))
        }
    };
    names.sort();
    names.dedup();
    let mut snapshots = Vec::new();
    for n in &names {
        let src = find_source(k, n, tenant.as_deref())?;
        let meta = store::latest_snapshot(k, &src)?
            .ok_or_else(|| format!("source {n} has {NO_SCHEMA} - discover it first"))?;
        snapshots.push((src, meta));
    }
    let inputs: Vec<SourceInput> = snapshots
        .iter()
        .map(|(s, m)| SourceInput {
            name: &s.name,
            kind: s.kind.as_str(),
            meta: m,
            admit: &s.admit_reserved,
        })
        .collect();
    let fingerprints: BTreeMap<String, String> = snapshots
        .iter()
        .map(|(s, m)| (s.name.clone(), m.fingerprint()))
        .collect();

    let existing = crate::http::active_ontology_for(k, tenant.as_deref());
    let existing_json = existing.as_ref().map(|(ko, _)| {
        crate::J::Object(
            ko.properties
                .iter()
                .map(|(k, v)| (k.clone(), crate::helpers::value_to_json(v)))
                .collect(),
        )
    });
    let published = aikoql_ingestion::published_view(existing_json.as_ref(), &inputs);
    let mut sources: Vec<SourceRef> = fingerprints
        .iter()
        .map(|(s, f)| SourceRef {
            source: s.clone(),
            snapshot: Some(f.clone()),
            ..Default::default()
        })
        .collect();
    let base = existing.as_ref().map_or("none".to_string(), |(ko, _)| {
        format!("{}@{}", ko.koid.to_hex(), ko.version)
    });
    sources.push(SourceRef {
        source: PUBLISHED.into(),
        snapshot: Some(base),
        ..Default::default()
    });
    let mut policies: Vec<String> = POLICIES
        .iter()
        .map(|p| p.to_string())
        .chain([
            format!("terms/{}", aikoql_ingestion::TERMS_VERSION),
            "identity_overlap/1".to_string(),
        ])
        .collect();
    // a model run that completed is its own run; one that failed or ran late is the deterministic run
    // the stored profiles joined onto a copy of each snapshot: they never move a fingerprint,
    // and the deterministic proposers other than the identity one never see them
    let mut identity_warnings: Vec<String> = Vec::new();
    let mut profiled: Vec<(String, aikoql_ingestion::ConnectorMetadata)> = Vec::new();
    for (src, meta) in &snapshots {
        match with_profiles(k, src, meta) {
            Ok(p) => profiled.push((src.name.clone(), p)),
            Err(e) => identity_warnings.push(format!(
                "identity_overlap: source {} profiles unreadable; the source is not compared ({e})",
                src.name
            )),
        }
    }
    let asked = match model {
        None => None,
        Some((m, budget)) => {
            // paired by NAME, never by position: a source whose profiles failed to load is
            // absent from `profiled`, and a zip would hand its schema to its neighbor
            let profiled_inputs: Vec<SourceInput> = snapshots
                .iter()
                .map(|(s, meta)| {
                    let m = profiled
                        .iter()
                        .find(|(n, _)| *n == s.name)
                        .map(|(_, p)| p)
                        .unwrap_or(meta);
                    SourceInput {
                        name: &s.name,
                        kind: s.kind.as_str(),
                        meta: m,
                        admit: &s.admit_reserved,
                    }
                })
                .collect();
            let gaps = aikoql_ingestion::model_columns(&profiled_inputs);
            let run = aikoql_ingestion::run_type_model(std::sync::Arc::clone(&m), &gaps, budget);
            Some((m.identity(), gaps, run))
        }
    };
    if let Some((who, _, run)) = &asked {
        if run.completed() && run.calls > 0 {
            policies.push(format!(
                "type_model/{}:{}",
                aikoql_ingestion::TYPE_PROMPT_VERSION,
                who.model
            ));
        }
    }
    let keys = suggest_identities(&inputs);
    let declared = keys
        .iter()
        .map(|s| (s.container.clone(), s.columns.clone()))
        .collect();
    let chosen = store::choose_links(k, &snapshots, suggest_links(&inputs, &declared))?;
    // a link check is one of the run's inputs: a new verdict on the same schema is a new run
    if !chosen.checks.is_empty() {
        policies.push(aikoql_ingestion::LINKS_POLICY.to_string());
        policies.extend(
            chosen
                .checks
                .iter()
                .map(|(_, _, policy)| policy.clone())
                .collect::<BTreeSet<_>>(),
        );
        sources.extend(chosen.checks.iter().map(|(s, digest, _)| SourceRef {
            source: s.clone(),
            container: Some(store::T_LINKS.into()),
            snapshot: Some(digest.clone()),
            ..Default::default()
        }));
    }
    let created_at = k.clock_now();
    let ctx = ProposalContext {
        tenant: tenant.as_deref(),
        namespace: "sources",
        run: run_id(tenant.as_deref(), &sources, &policies),
        created_at,
        sources: &inputs,
        snapshots: &fingerprints,
    };
    let err = |e: aikoql_kernel::KError| e.to_string();
    let mut proposals = identity_proposals(&keys, &ctx).map_err(err)?;
    proposals.extend(link_proposals(&chosen.links, &ctx).map_err(err)?);
    proposals.extend(link_proposals(&chosen.composite, &ctx).map_err(err)?);
    let (merges, merges_cut) = suggest_merges_counted(&inputs);
    proposals.extend(class_merge_proposals(&merges, &ctx).map_err(err)?);
    proposals.extend(draft_proposals(&definition_from_sources(&inputs, &[]), &ctx).map_err(err)?);
    proposals.extend(term_proposals(&ctx).map_err(err)?);
    proposals.extend(
        aikoql_ingestion::proposal_adapters::identity_overlap_proposals(
            &ctx,
            &profiled
                .iter()
                .map(|(n, m)| (n.as_str(), m))
                .collect::<Vec<_>>(),
            &mut identity_warnings,
        )
        .map_err(err)?,
    );
    if let Some((who, gaps, run)) = &asked {
        proposals.extend(
            aikoql_ingestion::proposal_adapters::type_model_proposals(&ctx, gaps, run, who)
                .map_err(err)?,
        );
    }

    // what publishing each would do, against the ontology this run read
    let text = |v: &Value, key: &str| match v {
        Value::Map(m) => match m.get(key) {
            Some(Value::Text(t)) => t.clone(),
            _ => String::new(),
        },
        _ => String::new(),
    };
    let classes: Vec<String> = existing_json
        .as_ref()
        .and_then(|d| d["classes"].as_array())
        .map(|a| {
            a.iter()
                .filter_map(|c| c["name"].as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    for p in &mut proposals {
        let c = &p.proposal.candidate;
        p.proposal.impact = match p.proposal.kind {
            ProposalKind::Identity => {
                // the naming shapes keep the identity view; the cross-source pair shape (a/b
                // endpoints) is New until the published crosswalks view lands (PR 12 C5)
                if matches!(c, Value::Map(m) if m.contains_key("a") && m.contains_key("b")) {
                    CompatibilityImpact::New
                } else {
                    let held = &published["identities"][text(c, "container")];
                    let columns: Vec<crate::J> = match c {
                        Value::Map(m) => match m.get("columns") {
                            Some(Value::List(l)) => {
                                l.iter().map(crate::helpers::value_to_json).collect()
                            }
                            _ => Vec::new(),
                        },
                        _ => Vec::new(),
                    };
                    if held.is_null() {
                        CompatibilityImpact::New
                    } else if *held == crate::J::Array(columns) {
                        CompatibilityImpact::AlreadyPublished
                    } else {
                        CompatibilityImpact::ConflictsWithPublished
                    }
                }
            }
            ProposalKind::Relationship if !text(c, "from").is_empty() => {
                let links = published["links"].as_array().cloned().unwrap_or_default();
                let same = |l: &crate::J| {
                    l["name"] == text(c, "name").as_str() && l["from"] == text(c, "from").as_str()
                };
                match links.iter().find(|l| same(l)) {
                    None => CompatibilityImpact::New,
                    Some(l) if l["to"] == text(c, "to").as_str() => {
                        CompatibilityImpact::AlreadyPublished
                    }
                    Some(_) => CompatibilityImpact::ConflictsWithPublished,
                }
            }
            ProposalKind::Class if classes.contains(&text(c, "name")) => {
                CompatibilityImpact::AlreadyPublished
            }
            _ => CompatibilityImpact::New,
        };
    }

    let input = RunInput {
        tenant: tenant.clone(),
        sources,
        policies,
        created_at,
        proposals,
        warnings: identity_warnings.clone(),
    };
    let ctx = KnowledgeContext::new(crate::session::subject_of(args));
    let r = record_run(k, &ctx, &input)?;
    let mut warnings: Vec<String> = super::merges_cut_warning(merges_cut).into_iter().collect();
    // bounded: whatever a hostile schema triggers, the reply and the run record stay small
    const WARNINGS_MAX: usize = 64;
    if identity_warnings.len() > WARNINGS_MAX {
        let cut = identity_warnings.len() - WARNINGS_MAX;
        identity_warnings.truncate(WARNINGS_MAX);
        identity_warnings.push(format!("... and {cut} more"));
    }
    warnings.extend(identity_warnings);
    let mut reply = serde_json::json!({
        "run": r.run.to_hex(), "proposals": r.proposals, "evidence": r.evidence,
        "written": r.written, "already_recorded": r.already_recorded,
        "fingerprints": fingerprints,
    });
    if let Some((who, _, run)) = asked {
        reply["type_model"] = serde_json::json!({
            "provider": who.provider, "model": who.model,
            "prompt_version": aikoql_ingestion::TYPE_PROMPT_VERSION,
            "completed": run.completed(), "calls": run.calls,
            "accepted": if run.completed() { run.accepted.len() } else { 0 },
            "skipped": run.skipped,
        });
        warnings.extend(run.warnings);
    }
    reply["warnings"] = serde_json::json!(warnings);
    super::reserved::add_report(&mut reply, &inputs);
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::testkit::kernel;
    use aikoql_ingestion::proposal_adapters::{
        draft_proposals, identity_proposals, link_proposals, ProposalContext,
    };
    use aikoql_ingestion::{
        definition_from_sources, discover_connector_schema, suggest_identities, suggest_links,
        ConnectorMetadata, SourceInput,
    };
    use aikoql_kernel::knowledge::proposal::{
        run_id, EvidenceDef, ProposalDef, RunDef, EVIDENCE_TYPE, PROPOSAL_TYPE, RUN_TYPE,
    };
    use aikoql_kernel::{Direction, Kernel, KnowledgeObject, Subject};
    use std::collections::{BTreeMap, BTreeSet};

    type Col = (&'static str, &'static str, bool, bool, bool);
    const CUSTOMERS: &[Col] = &[
        ("id", "integer", true, false, true),
        ("email", "text", false, false, true),
    ];
    const ORDERS: &[Col] = &[
        ("id", "integer", true, false, true),
        ("customer_id", "integer", false, true, false),
    ];
    const CLIENTS: &[Col] = &[
        ("id", "integer", true, false, true),
        ("email", "text", false, false, true),
    ];

    fn metas() -> Vec<ConnectorMetadata> {
        vec![
            discover_connector_schema(
                "postgres",
                "db",
                &[("customers", CUSTOMERS), ("orders", ORDERS)],
                &[],
            ),
            discover_connector_schema("sqlite", "db", &[("clients", CLIENTS)], &[]),
        ]
    }

    fn admin(tenant: Option<&str>) -> Subject {
        let s = Subject::with_roles("test", &["admin"]);
        match tenant {
            Some(t) => s.in_tenant(t),
            None => s,
        }
    }

    /// A run over `crm` and `shop`, `crm` read at `crm_snapshot`.
    fn input(tenant: Option<&str>, crm_snapshot: &str, created_at: u64) -> RunInput {
        let metas = metas();
        let inputs: Vec<SourceInput> = [("crm", "postgres"), ("shop", "sqlite")]
            .iter()
            .zip(&metas)
            .map(|((name, kind), meta)| SourceInput {
                name,
                kind,
                meta,
                admit: &aikoql_ingestion::NO_ADMIT,
            })
            .collect();
        let snapshots = BTreeMap::from([
            ("crm".to_string(), crm_snapshot.to_string()),
            ("shop".to_string(), "fp-shop".to_string()),
        ]);
        let sources: Vec<SourceRef> = snapshots
            .iter()
            .map(|(s, f)| SourceRef {
                source: s.clone(),
                snapshot: Some(f.clone()),
                ..Default::default()
            })
            .collect();
        let policies: Vec<String> = [
            "suggest_identities/1",
            "suggest_links/3",
            "definition_from_sources/1",
        ]
        .map(String::from)
        .to_vec();
        let ctx = ProposalContext {
            tenant,
            namespace: "sources",
            run: run_id(tenant, &sources, &policies),
            created_at,
            sources: &inputs,
            snapshots: &snapshots,
        };
        let keys = suggest_identities(&inputs);
        let declared = keys
            .iter()
            .map(|k| (k.container.clone(), k.columns.clone()))
            .collect();
        let mut proposals = identity_proposals(&keys, &ctx).unwrap();
        proposals.extend(link_proposals(&suggest_links(&inputs, &declared), &ctx).unwrap());
        proposals.extend(draft_proposals(&definition_from_sources(&inputs, &[]), &ctx).unwrap());
        assert!(proposals.len() > 5, "the fixture proposes too little");
        RunInput {
            tenant: tenant.map(String::from),
            sources,
            policies,
            created_at,
            proposals,
            warnings: Vec::new(),
        }
    }

    fn ctx(tenant: Option<&str>) -> KnowledgeContext {
        KnowledgeContext::new(admin(tenant))
    }

    fn head(k: &Kernel) -> u64 {
        k.journal_head().unwrap().0
    }

    fn stored(k: &Kernel, tenant: Option<&str>, ty: &str) -> Vec<KnowledgeObject> {
        k.scan_by_type(&admin(tenant), ty).unwrap()
    }

    fn reserved(k: &Kernel, tenant: Option<&str>) -> usize {
        [PROPOSAL_TYPE, EVIDENCE_TYPE, RUN_TYPE]
            .iter()
            .map(|ty| stored(k, tenant, ty).len())
            .sum()
    }

    /// Proposal id -> evidence ids the edges say back it.
    fn edges(ko: &KnowledgeObject) -> BTreeSet<KOID> {
        ko.relationships
            .iter()
            .filter(|r| r.rel_type == "EVIDENCES" && r.direction == Direction::Inbound)
            .map(|r| r.target)
            .collect()
    }

    #[test]
    fn a_run_records_every_proposal_and_its_evidence() {
        for tenant in [None, Some("acme")] {
            let k = kernel();
            let run = input(tenant, "fp-crm", 1_000);
            let report = record_run(&k, &ctx(tenant), &run).unwrap();
            let id = run_id(tenant, &run.sources, &run.policies);
            assert_eq!(report.run, id);
            assert!(!report.already_recorded);

            let mut want_evidence = BTreeSet::new();
            for p in &run.proposals {
                let pid = p.proposal.id(tenant).unwrap();
                let ko = k.get(ctx(tenant), &pid).unwrap();
                assert_eq!(ko.metadata.type_name, PROPOSAL_TYPE);
                assert_eq!(ko.metadata.tenant.as_deref(), tenant);
                assert_eq!(ko.version, 1);
                let back = ProposalDef::from_property_map(&ko.properties).unwrap();
                assert_eq!(back.id(tenant).unwrap(), pid);
                let refs: BTreeSet<KOID> = back.evidence_refs.iter().copied().collect();
                assert_eq!(edges(&ko), refs, "edges follow evidence_refs");
                for e in &p.evidence {
                    let eid = e.id(tenant).unwrap();
                    let eko = k.get(ctx(tenant), &eid).unwrap();
                    assert_eq!(EvidenceDef::from_property_map(&eko.properties).unwrap(), *e);
                    want_evidence.insert(eid);
                }
            }
            let run_ko = k.get(ctx(tenant), &id).unwrap();
            let def = RunDef::from_property_map(&run_ko.properties).unwrap();
            assert_eq!(def.proposal_count, run.proposals.len() as u64);
            assert_eq!(def.evidence_count, want_evidence.len() as u64);
            assert_eq!(report.evidence, want_evidence.len() as u64);
            assert_eq!(stored(&k, tenant, EVIDENCE_TYPE).len(), want_evidence.len());
            assert_eq!(stored(&k, tenant, RUN_TYPE).len(), 1);
        }
    }

    #[test]
    fn existing_run_with_different_manifest_cannot_suppress_import_proposals() {
        let k = kernel();
        let mut input = input(None, "fp-crm", 1_000);
        input.policies = vec!["ossie_0_3_import/0.3.0.dev0/document".into()];
        let import_run_id = run_id(None, &input.sources, &input.policies);
        for proposed in &mut input.proposals {
            proposed.proposal.run = import_run_id;
            proposed.proposal.method = "ossie_0_3_import".into();
            proposed.proposal.policy_version = input.policies[0].clone();
        }
        let context = ctx(None);
        let mut run = RunDef {
            sources: input.sources.clone(),
            policies: input.policies.clone(),
            created_at: input.created_at,
            proposal_count: 1,
            ..RunDef::default()
        };
        run.proposal_ids = vec![input.proposals[0].proposal.id(None).unwrap()];
        let run_id = run.id(None);
        let mut request = create(&context, RUN_TYPE, None, run_id);
        request.properties = run.to_property_map();
        k.transact_records(vec![TransactionOp::new(context.clone(), request)])
            .unwrap();

        assert!(
            record_run(&k, &context, &input).is_err(),
            "same-ID run with a different manifest must not claim the import was recorded"
        );
        assert!(stored(&k, None, PROPOSAL_TYPE).is_empty());
    }

    #[test]
    fn previous_release_discovery_run_without_manifest_retries_after_upgrade() {
        let k = kernel();
        let input = input(None, "fp-crm", 1_000);
        let context = ctx(None);
        let mut previous_release = plan_run(&k, &context, &input, MAX_RUN_PROPOSALS).unwrap();
        for op in &mut previous_release.ops {
            if op.request.metadata.type_name == RUN_TYPE {
                op.request.properties.remove("proposal_ids");
            }
        }
        k.transact_records(previous_release.ops).unwrap();
        let retry = record_run(&k, &context, &input).unwrap();
        assert!(retry.already_recorded);
        assert_eq!(retry.written, 0);
    }

    #[test]
    fn generic_discovery_retry_keeps_first_run_when_model_output_changes() {
        let k = kernel();
        let first = input(None, "fp-crm", 1_000);
        let context = ctx(None);
        let recorded = record_run(&k, &context, &first).unwrap();
        let mut changed = input(None, "fp-crm", 2_000);
        changed.proposals.pop();
        let retry = record_run(&k, &context, &changed).unwrap();
        assert_eq!(retry.run, recorded.run);
        assert!(retry.already_recorded);
        assert_eq!(retry.written, 0);
        assert_eq!(retry.proposals, recorded.proposals);
    }

    #[test]
    fn import_retry_rejects_changed_review_material_under_same_ids() {
        for which in ["evidence", "proposal"] {
            let k = kernel();
            let mut input = input(None, "fp-crm", 1_000);
            for proposed in &mut input.proposals {
                proposed.proposal.method = "ossie_0_3_import".into();
            }
            let context = ctx(None);
            record_run(&k, &context, &input).unwrap();
            record_run(&k, &context, &input).unwrap();
            let target = if which == "evidence" {
                input.proposals[0].evidence[0].id(None).unwrap()
            } else {
                input.proposals[0].proposal.id(None).unwrap()
            };
            let stored = k.get(context.clone(), &target).unwrap();
            let mut request =
                RememberRequest::update(context.clone(), target, stored.metadata.clone());
            request.expected_version = Some(stored.version);
            request.properties = if which == "evidence" {
                let mut changed = EvidenceDef::from_property_map(&stored.properties).unwrap();
                changed.verification = Some("unreviewed mutation".into());
                changed.to_property_map()
            } else {
                let mut changed = ProposalDef::from_property_map(&stored.properties).unwrap();
                changed.warnings.push("unreviewed mutation".into());
                changed.to_property_map()
            };
            k.transact_records(vec![TransactionOp::new(context.clone(), request)])
                .unwrap();
            assert!(
                record_run(&k, &context, &input).is_err(),
                "{which} mutation must not be reported as the original import"
            );
        }
    }

    #[test]
    fn new_import_run_refuses_reused_evidence_with_changed_review_material() {
        let k = kernel();
        let context = ctx(None);
        let mut first = input(None, "fp-crm", 1_000);
        for proposed in &mut first.proposals {
            proposed.proposal.method = "ossie_0_3_import".into();
        }
        record_run(&k, &context, &first).unwrap();
        let mut second = first;
        second.sources[1].snapshot = Some("fp-shop-2".into());
        let new_run = run_id(None, &second.sources, &second.policies);
        for proposed in &mut second.proposals {
            proposed.proposal.run = new_run;
        }
        let evidence_id = second.proposals[0].evidence[0].id(None).unwrap();
        let stored_evidence = k.get(context.clone(), &evidence_id).unwrap();
        let mut changed = EvidenceDef::from_property_map(&stored_evidence.properties).unwrap();
        changed.verification = Some("unreviewed mutation".into());
        let mut update =
            RememberRequest::update(context.clone(), evidence_id, stored_evidence.metadata);
        update.expected_version = Some(stored_evidence.version);
        update.properties = changed.to_property_map();
        k.transact_records(vec![TransactionOp::new(context.clone(), update)])
            .unwrap();
        let before = head(&k);
        assert!(record_run(&k, &context, &second).is_err());
        assert_eq!(
            head(&k),
            before,
            "a refused run must not write partial records"
        );
        assert!(matches!(k.get(context, &new_run), Err(KError::NotFound(_))));
    }

    /// Nobody approved what discovery proposes: its records are machine-derived, never stamped as
    /// a person's assertion, and a later run's merge keeps that. Evidence records what was seen.
    #[test]
    fn discovery_records_are_machine_derived_not_human_approved() {
        use aikoql_kernel::knowledge::kom::Origin;
        use aikoql_kernel::SemanticBlock;
        let k = kernel();
        record_run(&k, &ctx(None), &input(None, "fp-crm", 1_000)).unwrap();
        // the embedder has reached every proposal before the next run merges into them
        let vector = SemanticBlock {
            embedding_model: Some("m".into()),
            embedding: Some(vec![0.5, 0.25]),
            confidence: None,
            source: None,
            summary: None,
        };
        for ko in stored(&k, None, PROPOSAL_TYPE) {
            k.attach_semantic(ctx(None), ko.koid, vector.clone(), Some(ko.version))
                .unwrap();
        }
        record_run(&k, &ctx(None), &input(None, "fp-crm-2", 2_000)).unwrap();
        let merged = stored(&k, None, PROPOSAL_TYPE)
            .into_iter()
            .filter(|ko| ko.version > 2)
            .collect::<Vec<_>>();
        assert!(!merged.is_empty(), "the second run merged nothing");
        for ko in &merged {
            assert_eq!(
                ko.semantic.as_ref(),
                Some(&vector),
                "a merge dropped the vector"
            );
        }
        let text = |ko: &KnowledgeObject, key: &str| match ko.extensions.get(key) {
            Some(Value::Text(t)) => t.clone(),
            other => panic!("{key}: {other:?}"),
        };
        for (ty, status) in [
            (PROPOSAL_TYPE, "inferred"),
            (RUN_TYPE, "inferred"),
            (EVIDENCE_TYPE, "observed"),
        ] {
            let all = stored(&k, None, ty);
            assert!(!all.is_empty(), "{ty}");
            for ko in all {
                let what = format!("{ty} v{}", ko.version);
                assert_eq!(ko.lifecycle.origin, Origin::Reason, "{what}");
                assert_eq!(text(&ko, "authority"), "agent_derived", "{what}");
                assert_eq!(text(&ko, "scope"), "global", "{what}");
                assert_eq!(
                    text(&ko, KnowledgeObject::EXT_EPISTEMIC_STATUS),
                    status,
                    "{what}"
                );
            }
        }
    }

    #[test]
    fn retry_does_not_duplicate() {
        let k = kernel();
        let first = record_run(&k, &ctx(None), &input(None, "fp-crm", 1_000)).unwrap();
        let before = head(&k);
        let count = reserved(&k, None);
        // a real retry comes later: a new time, the same inputs
        let again = record_run(&k, &ctx(None), &input(None, "fp-crm", 5_000)).unwrap();
        assert!(again.already_recorded);
        assert_eq!(again.run, first.run);
        assert_eq!(again.written, 0);
        assert_eq!(head(&k), before, "a retry wrote something");
        assert_eq!(reserved(&k, None), count);
        for ko in stored(&k, None, PROPOSAL_TYPE) {
            assert_eq!(ko.version, 1);
        }
    }

    /// R61-02: identical recordings racing each other write one run and one copy of each record;
    /// every racer reports the same run, and no run record exists without its whole graph.
    #[test]
    fn concurrent_identical_recordings_write_one_run() {
        for round in 0..10 {
            let k = kernel();
            let n = 6;
            let gate = std::sync::Barrier::new(n);
            let reports: Vec<RunReport> = std::thread::scope(|s| {
                let hs: Vec<_> = (0..n)
                    .map(|i| {
                        let (k, gate) = (&k, &gate);
                        s.spawn(move || {
                            let input = input(None, "fp-crm", 1_000 + i as u64);
                            gate.wait();
                            record_run(k, &ctx(None), &input)
                        })
                    })
                    .collect();
                hs.into_iter()
                    .map(|h| h.join().unwrap().expect("identical retry must succeed"))
                    .collect()
            });
            assert!(!reports.is_empty(), "round {round}: someone recorded");
            assert!(
                reports.iter().all(|r| r.run == reports[0].run),
                "round {round}"
            );
            assert_eq!(stored(&k, None, RUN_TYPE).len(), 1, "round {round}");
            let wrote = reports.iter().filter(|r| !r.already_recorded).count();
            assert!(
                wrote <= 1,
                "round {round}: {wrote} racers each wrote the run"
            );
            // the run's whole graph is there: every proposal, each with its evidence
            for p in stored(&k, None, PROPOSAL_TYPE) {
                assert_eq!(p.version, 1, "round {round}: a racer rewrote a proposal");
                assert!(
                    !edges(&p).is_empty(),
                    "round {round}: a proposal without evidence"
                );
            }
        }
    }

    /// R61-02: a recording whose transaction fails part-way writes nothing: no run record, no
    /// proposal, no evidence.
    #[test]
    fn a_recording_that_fails_part_way_writes_nothing() {
        let k = kernel();
        let mut plan = plan_run(
            &k,
            &ctx(None),
            &input(None, "fp-crm", 1_000),
            MAX_RUN_PROPOSALS,
        )
        .unwrap();
        assert!(plan.ops.len() > 2);
        // the run record is last; break an op in the middle so the batch dies there
        let mid = plan.ops.len() / 2;
        plan.ops[mid]
            .request
            .properties
            .insert("schema_version".into(), aikoql_kernel::Value::Int(-1));
        let before = head(&k);
        assert!(k.transact_records(plan.ops).is_err());
        assert_eq!(reserved(&k, None), 0, "a partial recording was stored");
        assert_eq!(head(&k), before);
    }

    /// R61-03: recording proposals is not publishing them: the active ontology, the stored
    /// ontology versions and the compile registry are exactly as before.
    #[test]
    fn recording_proposals_changes_no_ontology() {
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        crate::tools::tool_save_ontology(
            &k,
            &serde_json::json!({"subject": "admin", "roles": ["admin"], "definition":
                {"namespace": "n", "version": "1", "classes": [{"name": "Kept"}]}}),
        )
        .unwrap();
        // the compiler's registry is built from the active ontology alone; the process-wide copy is
        // shared with parallel tests, so the kernel's own state is what is compared
        let state = |k: &Kernel| {
            let active = crate::http::active_ontology_for(k, None);
            let versions: Vec<(KOID, u64)> = stored(k, None, crate::ONTOLOGY_TYPE)
                .iter()
                .map(|ko| (ko.koid, ko.version))
                .collect();
            (active, versions)
        };
        let before = state(&k);
        let report = record_run(&k, &ctx(None), &input(None, "fp-crm", 1_000)).unwrap();
        assert!(report.written > 0);
        assert_eq!(state(&k), before, "recording changed the ontology");
    }

    #[test]
    fn a_later_run_merges_into_what_is_stored() {
        let k = kernel();
        let a = input(None, "fp-crm", 1_000);
        record_run(&k, &ctx(None), &a).unwrap();
        // crm read again at another snapshot: another run, the same proposals, new evidence
        let b = input(None, "fp-crm-2", 2_000);
        let report = record_run(&k, &ctx(None), &b).unwrap();
        assert!(!report.already_recorded);
        assert_ne!(report.run, run_id(None, &a.sources, &a.policies));
        assert_eq!(stored(&k, None, RUN_TYPE).len(), 2);
        let (mut grew, mut kept) = (0, 0);
        for (pa, pb) in a.proposals.iter().zip(&b.proposals) {
            let id = pa.proposal.id(None).unwrap();
            assert_eq!(id, pb.proposal.id(None).unwrap());
            let ko = k.get(ctx(None), &id).unwrap();
            let back = ProposalDef::from_property_map(&ko.properties).unwrap();
            let union: BTreeSet<KOID> = pa
                .proposal
                .evidence_refs
                .iter()
                .chain(&pb.proposal.evidence_refs)
                .copied()
                .collect();
            assert_eq!(
                back.evidence_refs.iter().copied().collect::<BTreeSet<_>>(),
                union
            );
            assert_eq!(edges(&ko), union);
            let seen_at = |p: &ProposalDef| -> BTreeSet<_> {
                p.source_refs
                    .iter()
                    .map(|r| (r.source.clone(), r.snapshot.clone()))
                    .collect()
            };
            let new_refs = seen_at(&pb.proposal)
                .difference(&seen_at(&pa.proposal))
                .count()
                > 0;
            if union.len() > pa.proposal.evidence_refs.len() || new_refs {
                assert_eq!(ko.version, 2);
                grew += 1;
            } else {
                assert_eq!(ko.version, 1, "nothing new, nothing written");
                kept += 1;
            }
        }
        assert!(grew > 0 && kept > 0, "grew {grew}, kept {kept}");
    }

    fn old_name_link_input() -> RunInput {
        let mut old = input(None, "fp-crm", 1_000);
        old.policies[1] = "suggest_links/1".into();
        let old_id = run_id(None, &old.sources, &old.policies);
        for proposed in &mut old.proposals {
            proposed.proposal.run = old_id;
            if proposed.proposal.method == "suggest_links" {
                proposed.proposal.policy_version = "suggest_links/1".into();
                proposed.proposal.method_version = "1".into();
                for signal in &mut proposed.proposal.signals {
                    signal.version = "1".into();
                }
                for evidence in &mut proposed.evidence {
                    evidence.method_version = "1".into();
                }
                proposed.proposal.evidence_refs = proposed
                    .evidence
                    .iter()
                    .map(|evidence| evidence.id(None).unwrap())
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect();
            }
        }
        old
    }

    #[test]
    fn new_name_link_policy_records_beside_an_old_run_on_the_same_snapshot() {
        let k = kernel();
        let old = old_name_link_input();
        let old_id = run_id(None, &old.sources, &old.policies);
        assert!(!record_run(&k, &ctx(None), &old).unwrap().already_recorded);
        let current = input(None, "fp-crm", 2_000);
        assert_eq!(current.sources, old.sources);
        let report = record_run(&k, &ctx(None), &current).unwrap();
        assert!(!report.already_recorded);
        assert_ne!(report.run, old_id);
        assert_eq!(stored(&k, None, RUN_TYPE).len(), 2);
        let prior = k.get(ctx(None), &old_id).unwrap();
        let prior = RunDef::from_property_map(&prior.properties).unwrap();
        assert!(prior.policies.contains(&"suggest_links/1".to_string()));
        assert!(
            record_run(&k, &ctx(None), &current)
                .unwrap()
                .already_recorded
        );
    }

    #[test]
    fn shared_evidence_is_stored_once() {
        let k = kernel();
        let mut run = input(None, "fp-crm", 1_000);
        let shared = run.proposals[0].evidence[0].clone();
        let sid = shared.id(None).unwrap();
        let p = &mut run.proposals[1];
        p.evidence.push(shared);
        p.proposal.evidence_refs.push(sid);
        p.proposal.evidence_refs.sort();
        p.proposal.evidence_refs.dedup();
        record_run(&k, &ctx(None), &run).unwrap();
        let holders = stored(&k, None, PROPOSAL_TYPE)
            .iter()
            .filter(|ko| edges(ko).contains(&sid))
            .count();
        assert_eq!(holders, 2);
        let copies = stored(&k, None, EVIDENCE_TYPE)
            .iter()
            .filter(|ko| ko.koid == sid)
            .count();
        assert_eq!(copies, 1);
    }

    #[test]
    fn a_proposal_from_another_run_is_refused() {
        let k = kernel();
        let mut run = input(None, "fp-crm", 1_000);
        run.proposals[2].proposal.run = KOID([9; 16]);
        let before = head(&k);
        let e = record_run(&k, &ctx(None), &run).unwrap_err();
        assert!(e.contains("run"), "{e}");
        assert_eq!(head(&k), before);
    }

    #[test]
    fn an_oversize_run_is_refused_with_a_code() {
        let k = kernel();
        let run = input(None, "fp-crm", 1_000);
        let before = head(&k);
        let e = plan_run(&k, &ctx(None), &run, run.proposals.len() - 1)
            .err()
            .expect("the cap was ignored");
        assert!(e.contains("ONT-GOV-002"), "{e}");
        assert_eq!(head(&k), before);
        assert!(plan_run(&k, &ctx(None), &run, run.proposals.len()).is_ok());
    }

    /// For every position in the run's one transaction, a write that fails there leaves nothing
    /// of the run behind, and recording it again afterwards stores what a clean run stores.
    #[test]
    fn cancel_leaves_no_partial_publish() {
        let run = input(None, "fp-crm", 1_000);
        let clean = kernel();
        record_run(&clean, &ctx(None), &run).unwrap();
        let want: BTreeSet<(KOID, u64)> = [PROPOSAL_TYPE, EVIDENCE_TYPE, RUN_TYPE]
            .iter()
            .flat_map(|ty| stored(&clean, None, ty))
            .map(|ko| (ko.koid, ko.version))
            .collect();

        let n = plan_run(&kernel(), &ctx(None), &run, usize::MAX)
            .unwrap()
            .ops
            .len();
        assert_eq!(n, want.len(), "one write per stored object");
        for at in 0..n {
            let k = kernel();
            let mut plan = plan_run(&k, &ctx(None), &run, usize::MAX).unwrap();
            // the write at `at` names an object that isn't what it holds: the kernel refuses it
            plan.ops[at].request.koid = Some(KOID([0xAB; 16]));
            let before = head(&k);
            assert!(
                k.transact_records(plan.ops).is_err(),
                "write {at} was accepted"
            );
            assert_eq!(head(&k), before, "write {at}: something landed");
            assert_eq!(
                reserved(&k, None),
                0,
                "write {at}: a partial run is visible"
            );

            record_run(&k, &ctx(None), &run).unwrap();
            let got: BTreeSet<(KOID, u64)> = [PROPOSAL_TYPE, EVIDENCE_TYPE, RUN_TYPE]
                .iter()
                .flat_map(|ty| stored(&k, None, ty))
                .map(|ko| (ko.koid, ko.version))
                .collect();
            assert_eq!(got, want, "write {at}: the retry differs from a clean run");
        }
    }

    fn all_records(k: &Kernel, tenant: Option<&str>) -> Vec<KnowledgeObject> {
        [PROPOSAL_TYPE, EVIDENCE_TYPE, RUN_TYPE]
            .iter()
            .flat_map(|ty| stored(k, tenant, ty))
            .collect()
    }

    /// Every surface a caller writes through refuses these records and their edges, by code.
    #[test]
    fn a_forged_record_is_refused_on_every_surface() {
        use crate::tools::knowledge::{tool_relate, tool_remember};
        use crate::tools::query::tool_aikoql;
        let k = kernel();
        let run = input(None, "fp-crm", 1_000);
        record_run(&k, &ctx(None), &run).unwrap();
        let p = &run.proposals[0];
        let pid = p.proposal.id(None).unwrap().to_hex();
        let admin = serde_json::json!(["admin"]);
        let note = tool_remember(
            &k,
            &serde_json::json!({"type_name": "note", "properties": {"n": 1}, "roles": admin}),
        )
        .unwrap()["koid"]
            .as_str()
            .unwrap()
            .to_string();
        let before = head(&k);
        let mut attempts = Vec::new();
        for (ty, props) in [
            (PROPOSAL_TYPE, p.proposal.to_property_map()),
            (EVIDENCE_TYPE, p.evidence[0].to_property_map()),
            (RUN_TYPE, RunDef::default().to_property_map()),
        ] {
            let props: serde_json::Map<String, serde_json::Value> = props
                .iter()
                .map(|(k, v)| (k.clone(), crate::helpers::value_to_json(v)))
                .collect();
            attempts.push((
                format!("remember {ty}"),
                tool_remember(
                    &k,
                    &serde_json::json!({"type_name": ty, "properties": props, "roles": admin}),
                ),
            ));
        }
        attempts.push((
            "query CREATE".into(),
            tool_aikoql(
                &k,
                &serde_json::json!({"query": "CREATE aikoql:proposal kind == \"class\"", "roles": admin}),
            ),
        ));
        for (from, to, rel) in [(&note, &pid, "EVIDENCES"), (&pid, &note, "RELATED")] {
            attempts.push((
                format!("relate {rel}"),
                tool_relate(
                    &k,
                    &serde_json::json!({"from": from, "to": to, "rel_type": rel, "roles": admin}),
                ),
            ));
        }
        for (what, res) in attempts {
            let e = res.expect_err(&what);
            // the query language can't name a reserved type; any other path is refused by code
            if what != "query CREATE" || !e.contains("parse") {
                assert!(e.contains("ONT-SEC-001"), "{what}: {e}");
            }
        }
        assert_eq!(head(&k), before, "a refused write landed");
    }

    /// Row values never reach a stored record, a report or an error: what is recorded comes from
    /// names, types and counts. Sample mode included, where documents are read.
    #[test]
    fn no_row_value_reaches_a_stored_record() {
        use crate::sources::introspect::{introspect_with, map_mongo, Mode};
        use crate::sources::testkit::{make, sqlite_source, tmp_db};
        const CANARY: &str = "canary-row-9b1e";
        let path = tmp_db("canary");
        let mut sql = String::from(
            "CREATE TABLE accounts (id INTEGER PRIMARY KEY, status TEXT NOT NULL, owner_id INTEGER);
             CREATE TABLE owners (id INTEGER PRIMARY KEY, email TEXT UNIQUE);",
        );
        for i in 1..=30 {
            sql.push_str(&format!(
                "INSERT INTO accounts VALUES ({i}, '{CANARY}', {i});
                 INSERT INTO owners VALUES ({i}, '{CANARY}-{i}@x.test');"
            ));
        }
        make(&path, &sql);
        let crm = introspect_with(
            &sqlite_source("crm", None),
            path.to_str().unwrap(),
            Mode::Sample,
        )
        .unwrap();
        let docs: Vec<mongodb::bson::Document> = (0..30)
            .map(|i| mongodb::bson::doc! {"_id": i, "status": CANARY, "account_id": i, "note": format!("{CANARY} {i}")})
            .collect();
        let events = ConnectorMetadata {
            connector_type: "mongodb".into(),
            label: "db".into(),
            containers: vec![map_mongo(
                "visits",
                &aikoql_mongodb::profile_from_docs(&docs, usize::MAX).0,
                Mode::Sample,
            )],
            ..Default::default()
        };
        let metas = [crm, events];
        let inputs: Vec<SourceInput> = [("crm", "sqlite"), ("events", "mongodb")]
            .iter()
            .zip(&metas)
            .map(|((name, kind), meta)| SourceInput {
                name,
                kind,
                meta,
                admit: &aikoql_ingestion::NO_ADMIT,
            })
            .collect();
        let snapshots = BTreeMap::from([
            ("crm".to_string(), "fp-crm".to_string()),
            ("events".to_string(), "fp-events".to_string()),
        ]);
        let sources: Vec<SourceRef> = snapshots
            .iter()
            .map(|(s, f)| SourceRef {
                source: s.clone(),
                snapshot: Some(f.clone()),
                ..Default::default()
            })
            .collect();
        let policies = vec!["all/1".to_string()];
        let pctx = ProposalContext {
            tenant: None,
            namespace: "sources",
            run: run_id(None, &sources, &policies),
            created_at: 1,
            sources: &inputs,
            snapshots: &snapshots,
        };
        let keys = suggest_identities(&inputs);
        let declared = keys
            .iter()
            .map(|k| (k.container.clone(), k.columns.clone()))
            .collect();
        let mut proposals = identity_proposals(&keys, &pctx).unwrap();
        proposals.extend(link_proposals(&suggest_links(&inputs, &declared), &pctx).unwrap());
        proposals.extend(
            aikoql_ingestion::proposal_adapters::class_merge_proposals(
                &aikoql_ingestion::suggest_merges(&inputs),
                &pctx,
            )
            .unwrap(),
        );
        proposals.extend(draft_proposals(&definition_from_sources(&inputs, &[]), &pctx).unwrap());
        let mut run = RunInput {
            tenant: None,
            sources,
            policies,
            created_at: 1,
            proposals,
            warnings: Vec::new(),
        };
        let k = kernel();
        let report = record_run(&k, &ctx(None), &run).unwrap();
        assert!(report.proposals > 3, "{report:?}");
        let mut seen = format!("{report:?}");
        for ko in all_records(&k, None) {
            seen.push_str(&format!(
                "{:?}{:?}{:?}",
                ko.properties, ko.metadata, ko.relationships
            ));
        }
        run.proposals[0].proposal.run = KOID([9; 16]);
        seen.push_str(&record_run(&k, &ctx(None), &run).unwrap_err());
        assert!(!seen.contains(CANARY), "a row value was recorded");
        assert!(
            seen.contains("accounts") && seen.contains("visits"),
            "the run saw nothing"
        );
    }

    #[test]
    fn tenants_never_share_a_record() {
        let k = kernel();
        let a = record_run(&k, &ctx(Some("acme")), &input(Some("acme"), "fp-crm", 1)).unwrap();
        let b = record_run(
            &k,
            &ctx(Some("globex")),
            &input(Some("globex"), "fp-crm", 1),
        )
        .unwrap();
        assert_ne!(a.run, b.run);
        let ids =
            |t| -> BTreeSet<KOID> { all_records(&k, Some(t)).iter().map(|ko| ko.koid).collect() };
        let (mine, theirs) = (ids("acme"), ids("globex"));
        assert_eq!(mine.len(), theirs.len());
        assert!(mine.is_disjoint(&theirs), "two tenants share a record");

        // another tenant's run looks exactly like one that was never recorded
        let hidden = k.get(ctx(Some("globex")), &a.run).unwrap_err().to_string();
        let never = k
            .get(ctx(Some("globex")), &KOID([0x5A; 16]))
            .unwrap_err()
            .to_string();
        let shape = |e: &str, id: &KOID| {
            e.replace(&id.to_hex(), "<id>")
                .replace(&format!("{id:?}"), "<id>")
        };
        assert_eq!(shape(&hidden, &a.run), shape(&never, &KOID([0x5A; 16])));

        // a caller can't record a run into a tenant it isn't in
        let e = record_run(
            &k,
            &ctx(Some("globex")),
            &input(Some("acme"), "fp-crm-2", 2),
        )
        .unwrap_err();
        assert!(e.contains("tenant"), "{e}");
    }

    /// A record someone forgot doesn't stop later runs. After an erase, a later run that sees
    /// the same thing proposes it again; a tombstoned record stays readable and takes evidence.
    #[test]
    fn a_forgotten_record_does_not_break_later_runs() {
        use aikoql_kernel::ForgetMode;
        for mode in [ForgetMode::Tombstone, ForgetMode::Erase] {
            for which in ["evidence", "proposal", "run"] {
                let k = kernel();
                let first = input(None, "fp-crm", 1_000);
                let r = record_run(&k, &ctx(None), &first).unwrap();
                let target = match which {
                    "evidence" => first.proposals[0].evidence[0].id(None).unwrap(),
                    "proposal" => first.proposals[0].proposal.id(None).unwrap(),
                    _ => r.run,
                };
                k.forget(ctx(None), &target, mode, None, None).unwrap();
                let what = format!("{mode:?} {which}");
                record_run(&k, &ctx(None), &input(None, "fp-crm", 2_000)).expect(&what);
                record_run(&k, &ctx(None), &input(None, "fp-crm-2", 3_000)).expect(&what);
                if mode == ForgetMode::Erase && which != "evidence" {
                    assert!(
                        k.get(ctx(None), &target).is_ok(),
                        "{what}: not recorded again"
                    );
                }
            }
        }
    }

    /// One run may cover a whole estate of sources (Spider has 166 databases): up to 200 names
    /// pass the list check, and more are refused before any source is read.
    #[test]
    fn a_run_may_name_up_to_200_sources() {
        let k = kernel();
        let names = |n: usize| -> Vec<String> { (0..n).map(|i| format!("s{i:03}")).collect() };
        let list_error = "must be a list of 1-200 source names";
        let e = tool_sources_proposals(&k, &serde_json::json!({"sources": names(200)}), "x")
            .unwrap_err();
        assert!(!e.contains("must be a list"), "200 names refused: {e}");
        let e = tool_sources_proposals(&k, &serde_json::json!({"sources": names(201)}), "x")
            .unwrap_err();
        assert!(
            e.starts_with(crate::sources::INVALID) && e.contains(list_error),
            "{e}"
        );
    }

    /// A recorded run holds every link the preview shows, and more: links to keys the same run
    /// only suggests. Each of those names its target key, which the run proposes too.
    #[test]
    fn the_route_records_the_preview_links_and_links_to_keys_it_proposes() {
        use crate::sources::ontology::tool_sources_ontology;
        use crate::sources::service::tool_sources_discover;
        use crate::sources::testkit::{conn, crm_db, make, shop_db, sqlite_source, tmp_db};
        use crate::sources::with_test_sources;
        type Link = (String, String, String);
        // no declared keys: every key is a guess, and so is every link to one
        let (a, b) = (tmp_db("links-a"), tmp_db("links-b"));
        make(&a, "CREATE TABLE customer (customer_id INTEGER, email TEXT);\n             CREATE TABLE invoice (invoice_id INTEGER, customer_id INTEGER, total REAL);");
        make(
            &b,
            "CREATE TABLE shipment (shipment_id INTEGER, invoice_id INTEGER, customer_id INTEGER);",
        );
        let (crm, shop) = (crm_db("links-crm"), shop_db("links-shop"));
        let _serial = crate::http::ontology_serial();
        for (names, dbs, extra_wanted) in [
            (["a", "b"], [&a, &b], true),
            (["crm", "shop"], [&crm, &shop], false),
        ] {
            with_test_sources(
                names.iter().map(|n| sqlite_source(n, None)).collect(),
                names
                    .iter()
                    .zip(dbs)
                    .map(|(n, p)| (n.to_string(), conn(p)))
                    .collect(),
                || {
                    let k = kernel();
                    for s in names {
                        tool_sources_discover(&k, &serde_json::json!({"source": s}), "x").unwrap();
                    }
                    let preview = tool_sources_ontology(
                        &k,
                        &serde_json::json!({"sources": names, "preview": true}),
                        "x",
                    )
                    .unwrap();
                    let shown: BTreeSet<Link> = preview["links"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|l| {
                            let f = |k: &str| l[k].as_str().unwrap().to_string();
                            (f("from"), f("name"), f("to"))
                        })
                        .collect();
                    let admin = serde_json::json!({"sources": names, "subject": "admin", "roles": ["admin"]});
                    tool_sources_proposals(&k, &admin, "x").unwrap();
                    let all: Vec<ProposalDef> = stored(&k, None, PROPOSAL_TYPE)
                        .iter()
                        .map(|ko| ProposalDef::from_property_map(&ko.properties).unwrap())
                        .collect();
                    let field = |p: &ProposalDef, k: &str| match &p.candidate {
                        Value::Map(m) => m.get(k).cloned(),
                        _ => None,
                    };
                    let text = |p: &ProposalDef, k: &str| match field(p, k) {
                        Some(Value::Text(t)) => t,
                        other => panic!("{k}: {other:?}"),
                    };
                    let recorded: BTreeSet<Link> = all
                        .iter()
                        .filter(|p| p.method == "suggest_links")
                        .map(|p| (text(p, "from"), text(p, "name"), text(p, "to")))
                        .collect();
                    let keys: Vec<(String, Vec<Value>)> = all
                        .iter()
                        .filter(|p| {
                            p.kind == aikoql_kernel::knowledge::proposal::ProposalKind::Identity
                        })
                        .map(|p| match field(p, "columns") {
                            Some(Value::List(c)) => (text(p, "container"), c),
                            other => panic!("columns: {other:?}"),
                        })
                        .collect();
                    assert!(
                        recorded.is_superset(&shown),
                        "{names:?}: {recorded:?} vs {shown:?}"
                    );
                    let extra: Vec<&Link> = recorded.difference(&shown).collect();
                    assert_eq!(!extra.is_empty(), extra_wanted, "{names:?}: {extra:?}");
                    for (_, _, to) in extra {
                        let (container, column) = to.rsplit_once('.').unwrap();
                        let key = (container.to_string(), vec![Value::Text(column.into())]);
                        assert!(keys.contains(&key), "{to}: no key proposal in {keys:?}");
                    }
                },
            );
        }
    }

    /// More merge suggestions than the cap: the preview and the record say how many were left
    /// out, with a code, instead of dropping them silently.
    #[test]
    fn merges_past_the_cap_are_reported_by_preview_and_record() {
        use crate::sources::ontology::tool_sources_ontology;
        use crate::sources::service::tool_sources_discover;
        use crate::sources::testkit::{conn, make, sqlite_source, tmp_db};
        use crate::sources::with_test_sources;
        let names: Vec<String> = (0..21).map(|i| format!("m{i:02}")).collect();
        let dbs: Vec<_> = names
            .iter()
            .map(|n| {
                let p = tmp_db(&format!("cap-{n}"));
                make(
                    &p,
                    "CREATE TABLE orders (id INTEGER PRIMARY KEY, total REAL, note TEXT);",
                );
                p
            })
            .collect();
        let _serial = crate::http::ontology_serial();
        with_test_sources(
            names.iter().map(|n| sqlite_source(n, None)).collect(),
            names
                .iter()
                .zip(&dbs)
                .map(|(n, p)| (n.clone(), conn(p)))
                .collect(),
            || {
                let k = kernel();
                for n in &names {
                    tool_sources_discover(&k, &serde_json::json!({"source": n}), "x").unwrap();
                }
                let cut = |v: &serde_json::Value| {
                    v["warnings"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|w| w.as_str())
                        .filter(|w| w.contains("ONT-GOV-003") && w.contains(" 10 "))
                        .count()
                };
                let preview = tool_sources_ontology(
                    &k,
                    &serde_json::json!({"sources": names, "preview": true}),
                    "x",
                )
                .unwrap();
                assert_eq!(cut(&preview), 1, "{}", preview["warnings"]);
                let admin =
                    serde_json::json!({"sources": names, "subject": "admin", "roles": ["admin"]});
                let recorded = tool_sources_proposals(&k, &admin, "x").unwrap();
                assert_eq!(cut(&recorded), 1, "{recorded}");
            },
        );
    }

    /// A name read through an abbreviation in one source and written out in the next is recorded as one
    /// Term proposal, with a naming-match evidence for each place.
    #[test]
    fn the_route_records_a_term_read_through_an_abbreviation() {
        use crate::sources::service::tool_sources_discover;
        use crate::sources::testkit::{conn, crm_db, make, sqlite_source, tmp_db};
        use crate::sources::with_test_sources;
        use aikoql_kernel::knowledge::proposal::ProposalKind;
        let crm = crm_db("term-crm");
        let shop = tmp_db("term-shop");
        make(
            &shop,
            "CREATE TABLE Orders (OrderID INTEGER PRIMARY KEY, cust_id INTEGER, total REAL);",
        );
        let _serial = crate::http::ontology_serial();
        with_test_sources(
            vec![sqlite_source("crm", None), sqlite_source("shop", None)],
            vec![("crm".into(), conn(&crm)), ("shop".into(), conn(&shop))],
            || {
                let k = kernel();
                for s in ["crm", "shop"] {
                    tool_sources_discover(&k, &serde_json::json!({"source": s}), "x").unwrap();
                }
                let admin = serde_json::json!({"sources": ["crm", "shop"], "subject": "admin", "roles": ["admin"]});
                tool_sources_proposals(&k, &admin, "x").unwrap();
                let terms: Vec<ProposalDef> = stored(&k, None, PROPOSAL_TYPE)
                    .iter()
                    .map(|ko| ProposalDef::from_property_map(&ko.properties).unwrap())
                    .filter(|p| p.kind == ProposalKind::Term)
                    .collect();
                // a published ontology holds no terms yet, so publishing a term is always new
                assert!(terms
                    .iter()
                    .all(|p| p.impact
                        == aikoql_kernel::knowledge::proposal::CompatibilityImpact::New));
                let terms: Vec<String> =
                    terms.iter().map(|p| format!("{:?}", p.candidate)).collect();
                // crm.orders.customer_id and shop.Orders.cust_id; crm.orders and shop.Orders differ only in
                // formatting and propose nothing
                assert!(
                    terms
                        .iter()
                        .any(|c| c.contains("\"customer id\"") && c.contains("cust_id")),
                    "{terms:?}"
                );
                assert!(!terms.iter().any(|c| c.contains("\"orders\"")), "{terms:?}");
                // the term rule is one of the run's policies, so a store recorded before it, or under an
                // older dictionary, records the terms as a new run instead of reading the run as done
                let runs = stored(&k, None, RUN_TYPE);
                let run = RunDef::from_property_map(&runs[0].properties).unwrap();
                let want = format!("terms/{}", aikoql_ingestion::TERMS_VERSION);
                assert!(run.policies.contains(&want), "{:?}", run.policies);
            },
        );
    }

    /// The route records what the sources propose, against the published ontology it read: a
    /// retry records nothing, the preview never writes, and a publish makes the next record a
    /// new run that knows what is already published.
    #[test]
    fn the_route_records_what_the_sources_propose() {
        use crate::sources::ontology::tool_sources_ontology;
        use crate::sources::service::tool_sources_discover;
        use crate::sources::testkit::{conn, crm_db, shop_db, sqlite_source};
        use crate::sources::with_test_sources;
        use aikoql_kernel::knowledge::proposal::{CompatibilityImpact, ProposalKind};
        let (crm, shop) = (crm_db("route-crm"), shop_db("route-shop"));
        let _serial = crate::http::ontology_serial();
        with_test_sources(
            vec![sqlite_source("crm", None), sqlite_source("shop", None)],
            vec![("crm".into(), conn(&crm)), ("shop".into(), conn(&shop))],
            || {
                let k = kernel();
                for s in ["crm", "shop"] {
                    tool_sources_discover(&k, &serde_json::json!({"source": s}), "x").unwrap();
                }
                let admin = serde_json::json!({"sources": ["crm", "shop"], "subject": "admin", "roles": ["admin"]});
                let before = head(&k);
                let preview = tool_sources_ontology(
                    &k,
                    &serde_json::json!({"sources": ["crm", "shop"], "preview": true}),
                    "x",
                )
                .unwrap();
                assert_eq!(head(&k), before, "the preview wrote");

                let first = tool_sources_proposals(&k, &admin, "x").unwrap();
                assert_eq!(first["already_recorded"], false, "{first}");
                assert!(first["proposals"].as_u64().unwrap() > 3, "{first}");
                assert_eq!(first["fingerprints"], preview["fingerprints"]);
                let after = head(&k);
                let again = tool_sources_proposals(&k, &admin, "x").unwrap();
                assert_eq!(
                    (again["already_recorded"].clone(), again["run"].clone()),
                    (serde_json::json!(true), first["run"].clone())
                );
                assert_eq!(head(&k), after, "a retry wrote");

                let identity = |k: &Kernel| -> CompatibilityImpact {
                    stored(k, None, PROPOSAL_TYPE)
                        .iter()
                        .map(|ko| ProposalDef::from_property_map(&ko.properties).unwrap())
                        .find(|p| {
                            p.kind == ProposalKind::Identity
                                && format!("{:?}", p.candidate).contains("crm.customers")
                        })
                        .expect("a key proposal for crm.customers")
                        .impact
                };
                assert_eq!(identity(&k), CompatibilityImpact::New);

                // publish the key: the published ontology the next run reads has changed
                let pin = serde_json::json!({"sources": ["crm", "shop"], "preview": false, "fingerprints": preview["fingerprints"],
                    "identities": {"crm.customers": ["id"]}, "subject": "admin", "roles": ["admin"]});
                tool_sources_ontology(&k, &pin, "x").expect("publish");
                let next = tool_sources_proposals(&k, &admin, "x").unwrap();
                assert_eq!(next["already_recorded"], false, "{next}");
                assert_ne!(next["run"], first["run"]);
                assert_eq!(identity(&k), CompatibilityImpact::AlreadyPublished);

                let e = tool_sources_proposals(&k, &serde_json::json!({"sources": []}), "x")
                    .unwrap_err();
                assert!(e.starts_with(crate::sources::INVALID), "{e}");
                let e = tool_sources_proposals(&k, &serde_json::json!({"sources": ["nope"], "subject": "admin", "roles": ["admin"]}), "x").unwrap_err();
                assert!(!e.is_empty());
            },
        );
    }

    /// A proposal's compatibility impact agrees with the grade publishing it gets: one that
    /// conflicts with the published ontology is a major change, a new one a minor change.
    #[test]
    fn a_proposals_impact_agrees_with_the_grade_of_publishing_it() {
        use crate::sources::ontology::tool_sources_ontology;
        use crate::sources::service::tool_sources_discover;
        use crate::sources::testkit::{conn, crm_db, shop_db, sqlite_source};
        use crate::sources::with_test_sources;
        use crate::tools::governance::tool_ontology_history;
        use aikoql_kernel::knowledge::proposal::{CompatibilityImpact, ProposalKind};
        let (crm, shop) = (crm_db("grade-crm"), shop_db("grade-shop"));
        let _serial = crate::http::ontology_serial();
        with_test_sources(
            vec![sqlite_source("crm", None), sqlite_source("shop", None)],
            vec![("crm".into(), conn(&crm)), ("shop".into(), conn(&shop))],
            || {
                let k = kernel();
                for s in ["crm", "shop"] {
                    tool_sources_discover(&k, &serde_json::json!({"source": s}), "x").unwrap();
                }
                let admin = || serde_json::json!({"subject": "admin", "roles": ["admin"]});
                let publish = |sources: serde_json::Value, identities: serde_json::Value| {
                    let preview = tool_sources_ontology(
                        &k,
                        &serde_json::json!({"sources": sources, "preview": true}),
                        "x",
                    )
                    .unwrap();
                    let mut args = admin();
                    args["sources"] = sources;
                    args["preview"] = serde_json::json!(false);
                    args["fingerprints"] = preview["fingerprints"].clone();
                    args["identities"] = identities;
                    if let Some((ko, _)) = crate::http::active_ontology_for(&k, None) {
                        args["expected_version"] = serde_json::json!(ko.version);
                    }
                    tool_sources_ontology(&k, &args, "x").expect("publish");
                    let mut h = admin();
                    h["limit"] = serde_json::json!(1);
                    let h = tool_ontology_history(&k, &h).unwrap();
                    // the newest version, and each of its changes as (section, element, level)
                    let changes = h["versions"][0]["impact"]["changes"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|c| {
                            let t = |f: &str| c[f].as_str().unwrap_or_default().to_string();
                            (t("section"), t("element"), t("level"))
                        })
                        .collect::<Vec<_>>();
                    (h["versions"][0]["version"].clone(), changes)
                };
                let change =
                    |s: &str, e: &str, l: &str| (s.to_string(), e.to_string(), l.to_string());
                // publish one source, with a key the sources will not propose
                publish(
                    serde_json::json!(["crm"]),
                    serde_json::json!({"crm.customers": ["email"]}),
                );
                let mut run = admin();
                run["sources"] = serde_json::json!(["crm", "shop"]);
                tool_sources_proposals(&k, &run, "x").unwrap();
                let keys: Vec<(String, serde_json::Value, CompatibilityImpact)> =
                    stored(&k, None, PROPOSAL_TYPE)
                        .iter()
                        .map(|ko| ProposalDef::from_property_map(&ko.properties).unwrap())
                        .filter(|p| p.kind == ProposalKind::Identity)
                        .map(|p| {
                            let c = crate::helpers::value_to_json(&p.candidate);
                            (
                                c["container"].as_str().unwrap_or_default().to_string(),
                                c["columns"].clone(),
                                p.impact,
                            )
                        })
                        .collect();
                let find = |impact: CompatibilityImpact| {
                    keys.iter()
                        .find(|(_, _, i)| *i == impact)
                        .cloned()
                        .unwrap_or_else(|| panic!("a {impact:?} key proposal: {keys:?}"))
                };
                let (conflict, columns, _) = find(CompatibilityImpact::ConflictsWithPublished);
                assert_eq!(conflict, "crm.customers", "{keys:?}");
                let (new, new_columns, _) = find(CompatibilityImpact::New);
                assert!(new.starts_with("shop."), "{keys:?}");
                let mut pins = serde_json::json!({});
                pins[&conflict] = columns;
                // the conflicting key is the only change, and it is major
                let (version, changes) = publish(serde_json::json!(["crm"]), pins.clone());
                assert_eq!(
                    changes,
                    vec![change("mappings", "crm as Customer", "major")],
                    "publishing a conflicting key"
                );
                assert!(version.is_u64(), "{version}");
                // a key already published writes no new version
                assert_eq!(publish(serde_json::json!(["crm"]), pins.clone()).0, version);
                pins[&new] = new_columns;
                let (_, added) = publish(serde_json::json!(["crm", "shop"]), pins);
                assert!(
                    added.contains(&change("mappings", "shop as Client", "minor")),
                    "publishing a new key adds its mapping as a minor change: {added:?}"
                );
                assert!(
                    added.iter().all(|(_, _, l)| l == "minor"),
                    "nothing published changes: {added:?}"
                );
            },
        );
    }

    /// MCP records a run too, as `record_discovery_run`: admin only, and in the session's own
    /// tenant whatever tenant the call names; a retry over REST finds the same run.
    #[test]
    fn mcp_records_a_run_as_admin_in_the_sessions_tenant() {
        use crate::session::{inject_for_session, McpSession, TrustMode};
        use crate::sources::service::tool_sources_discover;
        use crate::sources::testkit::{conn, crm_db, shop_db, sqlite_source};
        use crate::sources::with_test_sources;
        let (crm, shop) = (crm_db("mcp-crm"), shop_db("mcp-shop"));
        let _serial = crate::http::ontology_serial();
        with_test_sources(
            vec![
                sqlite_source("crm", Some("acme")),
                sqlite_source("shop", Some("acme")),
            ],
            vec![("crm".into(), conn(&crm)), ("shop".into(), conn(&shop))],
            || {
                let k = kernel();
                for s in ["crm", "shop"] {
                    tool_sources_discover(
                        &k,
                        &serde_json::json!({"source": s, "tenant": "acme"}),
                        "x",
                    )
                    .unwrap();
                }
                let txns: crate::tools::TxnRegistry = crate::Mutex::new(crate::HashMap::new());
                let call_as = |tenant: Option<&str>, roles: &[&str]| {
                    let mut session = McpSession {
                        agent_id: "probe".into(),
                        tenant: tenant.map(String::from),
                        roles: roles.iter().map(|r| r.to_string()).collect(),
                        trust_mode: TrustMode::Tcp,
                        ..Default::default()
                    };
                    // naming another tenant over the network is refused (asserted below); the
                    // session's tenant applies
                    let args = inject_for_session(
                        &serde_json::json!({"sources": ["crm", "shop"]}),
                        &session,
                    )
                    .unwrap();
                    crate::tool_registry::call_tool(
                        &k,
                        "record_discovery_run",
                        &args,
                        "x",
                        &mut session,
                        None,
                        &txns,
                    )
                };
                let call = |roles: &[&str]| call_as(Some("acme"), roles);
                let acme = McpSession {
                    tenant: Some("acme".into()),
                    trust_mode: TrustMode::Tcp,
                    ..Default::default()
                };
                assert!(inject_for_session(
                    &serde_json::json!({"sources": ["crm", "shop"], "tenant": "globex"}),
                    &acme
                )
                .is_err());
                // an untenanted token sees no tenant: acme's sources are not found outside acme
                let untenanted = format!("{:?}", call_as(None, &["admin"]));
                assert!(untenanted.contains("source not found"), "{untenanted}");
                assert_eq!(reserved(&k, None), 0, "an untenanted call wrote");
                for roles in [&["developer"][..], &["operator"], &["agent"], &["viewer"]] {
                    let denied = call(roles);
                    let text = format!("{denied:?}");
                    assert!(
                        text.contains("capability denied"),
                        "{roles:?} recorded a run: {text}"
                    );
                }
                assert_eq!(reserved(&k, Some("acme")), 0, "a refused call wrote");

                let out = call(&["admin"]).expect("admin records");
                assert_eq!(out["isError"], false, "{out}");
                let body: serde_json::Value =
                    serde_json::from_str(out["content"][0]["text"].as_str().unwrap()).unwrap();
                assert!(body["proposals"].as_u64().unwrap() > 3, "{body}");
                assert_eq!(stored(&k, Some("acme"), RUN_TYPE).len(), 1);
                assert_eq!(stored(&k, Some("globex"), RUN_TYPE).len(), 0);
                let again = tool_sources_proposals(
                    &k,
                    &serde_json::json!({"sources": ["crm", "shop"], "tenant": "acme",
                        "subject": "admin", "roles": ["admin"]}),
                    "x",
                )
                .unwrap();
                assert_eq!(
                    (again["already_recorded"].clone(), again["run"].clone()),
                    (serde_json::json!(true), body["run"].clone())
                );
            },
        );
    }

    /// A reviewer reads the discovery records of their own tenant, so they can decide on them; a
    /// reviewer of another tenant, or a reader without the role, reads none of them.
    #[test]
    fn only_the_tenants_reviewers_read_its_discovery_records() {
        use crate::sources::service::tool_sources_discover;
        use crate::sources::testkit::{conn, crm_db, shop_db, sqlite_source};
        use crate::sources::with_test_sources;
        let (crm, shop) = (crm_db("rev-crm"), shop_db("rev-shop"));
        let _serial = crate::http::ontology_serial();
        with_test_sources(
            vec![
                sqlite_source("crm", Some("acme")),
                sqlite_source("shop", Some("acme")),
            ],
            vec![("crm".into(), conn(&crm)), ("shop".into(), conn(&shop))],
            || {
                let k = kernel();
                for s in ["crm", "shop"] {
                    tool_sources_discover(
                        &k,
                        &serde_json::json!({"source": s, "tenant": "acme"}),
                        "x",
                    )
                    .unwrap();
                }
                tool_sources_proposals(
                    &k,
                    &serde_json::json!({"sources": ["crm", "shop"], "tenant": "acme",
                        "subject": "admin", "roles": ["admin"]}),
                    "x",
                )
                .unwrap();
                let ids: Vec<KOID> = [PROPOSAL_TYPE, EVIDENCE_TYPE, RUN_TYPE]
                    .iter()
                    .flat_map(|ty| stored(&k, Some("acme"), ty))
                    .filter(|ko| ko.metadata.tenant.as_deref() == Some("acme"))
                    .map(|ko| ko.koid)
                    .collect();
                assert!(ids.len() > 5, "{}", ids.len());
                let reads = |s: crate::Subject| {
                    ids.iter().filter(|id| k.get(s.clone(), id).is_ok()).count()
                };
                let as_ = |name: &str, roles: &[&str], tenant: &str| {
                    crate::Subject::with_roles(name, roles).in_tenant(tenant)
                };
                assert_eq!(reads(as_("bob", &["ontology-reviewer"], "acme")), ids.len());
                assert_eq!(reads(as_("eve", &["ontology-reviewer"], "globex")), 0);
                assert_eq!(reads(as_("eve", &["admin"], "globex")), 0);
                assert_eq!(reads(as_("carol", &["viewer"], "acme")), 0);
                assert_eq!(reads(as_("dan", &["editor"], "acme")), 0);
            },
        );
    }

    /// A model fake for the route: records every request, answers `enumeration` for the first column
    /// asked about, or blocks until the test releases it.
    struct FakeTypeModel {
        calls: std::sync::Mutex<Vec<String>>,
        gate: Option<std::sync::Mutex<std::sync::mpsc::Receiver<()>>>,
    }

    impl aikoql_ingestion::TypeModel for FakeTypeModel {
        fn identity(&self) -> aikoql_ingestion::ModelIdentity {
            aikoql_ingestion::ModelIdentity {
                provider: "fake".into(),
                model: "fake-1".into(),
            }
        }
        fn suggest(
            &self,
            columns: &[aikoql_ingestion::ModelColumn],
        ) -> Result<Vec<aikoql_ingestion::ModelSuggestion>, String> {
            self.calls
                .lock()
                .unwrap()
                .push(serde_json::to_string(columns).unwrap());
            if let Some(g) = &self.gate {
                g.lock().unwrap().recv().ok();
            }
            Ok(vec![serde_json::from_value(
                serde_json::json!({"id": columns[0].id, "type": "enumeration"}),
            )
            .unwrap()])
        }
    }

    fn fake_model(gate: Option<std::sync::mpsc::Receiver<()>>) -> std::sync::Arc<FakeTypeModel> {
        std::sync::Arc::new(FakeTypeModel {
            calls: std::sync::Mutex::new(Vec::new()),
            gate: gate.map(std::sync::Mutex::new),
        })
    }

    /// Discover the CRM in profile mode, install `model`, and run `f` against the kernel.
    fn with_profiled_crm<R>(
        tag: &str,
        model: Option<std::sync::Arc<FakeTypeModel>>,
        f: impl FnOnce(&Kernel) -> R,
    ) -> R {
        use crate::sources::service::tool_sources_discover;
        use crate::sources::testkit::{conn, crm_db, sqlite_source};
        use crate::sources::with_test_sources;
        let crm = crm_db(tag);
        let _serial = crate::http::ontology_serial();
        with_test_sources(
            vec![sqlite_source("crm", None)],
            vec![("crm".into(), conn(&crm))],
            || {
                let k = kernel();
                tool_sources_discover(
                    &k,
                    &serde_json::json!({"source": "crm", "mode": "profile"}),
                    "x",
                )
                .unwrap();
                let m = model.map(|m| m as std::sync::Arc<dyn aikoql_ingestion::TypeModel>);
                super::with_type_model(m, || f(&k))
            },
        )
    }

    fn record(k: &Kernel, extra: serde_json::Value) -> Result<serde_json::Value, String> {
        let mut args =
            serde_json::json!({"sources": ["crm"], "subject": "admin", "roles": ["admin"]});
        for (key, v) in extra.as_object().unwrap() {
            args[key] = v.clone();
        }
        tool_sources_proposals(k, &args, "x")
    }

    fn kinds(k: &Kernel) -> Vec<(ProposalDef, KOID)> {
        stored(k, None, PROPOSAL_TYPE)
            .iter()
            .map(|ko| {
                (
                    ProposalDef::from_property_map(&ko.properties).unwrap(),
                    ko.koid,
                )
            })
            .collect()
    }

    #[test]
    fn no_model_requested_sends_nothing() {
        let model = fake_model(None);
        with_profiled_crm("tm-off", Some(model.clone()), |k| {
            let r = record(k, serde_json::json!({})).unwrap();
            assert!(r.get("type_model").is_none(), "{r}");
            assert!(kinds(k)
                .iter()
                .all(|(p, _)| p.kind
                    != aikoql_kernel::knowledge::proposal::ProposalKind::SemanticType));
        });
        assert!(model.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn a_requested_model_records_model_assisted_types() {
        use aikoql_kernel::knowledge::proposal::{Basis, ProposalKind};
        let model = fake_model(None);
        with_profiled_crm("tm-on", Some(model.clone()), |k| {
            let r = record(k, serde_json::json!({"type_model": true})).unwrap();
            assert_eq!(r["type_model"]["completed"], true, "{r}");
            assert_eq!(r["type_model"]["accepted"], 1, "{r}");
            let typed: Vec<ProposalDef> = kinds(k)
                .into_iter()
                .map(|(p, _)| p)
                .filter(|p| p.kind == ProposalKind::SemanticType)
                .collect();
            assert_eq!(typed.len(), 1);
            assert_eq!(typed[0].basis, Basis::ModelAssisted);
            let run = RunDef::from_property_map(&stored(k, None, RUN_TYPE)[0].properties).unwrap();
            let want = format!(
                "type_model/{}:fake-1",
                aikoql_ingestion::TYPE_PROMPT_VERSION
            );
            assert!(run.policies.contains(&want), "{:?}", run.policies);
        });
        // the CRM's email column has a type; only the others were asked about, by name, type and shape
        let calls = model.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert!(!calls[0].contains("\"email\""), "{}", calls[0]);
        assert!(!calls[0].contains("a@x.test"), "{}", calls[0]);
    }

    #[test]
    fn a_model_run_is_its_own_run() {
        let model = fake_model(None);
        with_profiled_crm("tm-runs", Some(model), |k| {
            let off = record(k, serde_json::json!({})).unwrap();
            let on = record(k, serde_json::json!({"type_model": true})).unwrap();
            assert_ne!(off["run"], on["run"]);
            assert_eq!(on["already_recorded"], false, "{on}");
            let again = record(k, serde_json::json!({"type_model": true})).unwrap();
            assert_eq!(again["run"], on["run"]);
            assert_eq!(again["already_recorded"], true, "{again}");
        });
    }

    #[test]
    fn a_late_model_leaves_the_deterministic_run() {
        let (release, gate) = std::sync::mpsc::channel();
        let model = fake_model(Some(gate));
        with_profiled_crm("tm-late", Some(model), |k| {
            let off = record(k, serde_json::json!({})).unwrap();
            let late = record(
                k,
                serde_json::json!({"type_model": true, "type_model_budget_ms": 50}),
            )
            .unwrap();
            assert_eq!(
                late["run"], off["run"],
                "a late model is the deterministic run"
            );
            assert_eq!(late["already_recorded"], true);
            assert_eq!(late["type_model"]["completed"], false);
            let w = late["warnings"].to_string();
            assert!(w.contains("time budget"), "{w}");
        });
        release.send(()).unwrap();
    }

    #[test]
    fn deterministic_proposals_are_identical_with_the_model_on_or_off() {
        use aikoql_kernel::knowledge::proposal::ProposalKind;
        let ids = |on: bool, tag: &str| {
            with_profiled_crm(tag, Some(fake_model(None)), |k| {
                record(k, serde_json::json!({"type_model": on})).unwrap();
                let mut v: Vec<KOID> = kinds(k)
                    .into_iter()
                    .filter(|(p, _)| p.kind != ProposalKind::SemanticType)
                    .map(|(_, id)| id)
                    .collect();
                v.sort();
                v
            })
        };
        let off = ids(false, "tm-same-off");
        assert!(!off.is_empty());
        assert_eq!(off, ids(true, "tm-same-on"));
    }

    #[test]
    fn a_type_model_request_needs_a_model_and_a_sane_budget() {
        with_profiled_crm("tm-none", None, |k| {
            let e = record(k, serde_json::json!({"type_model": true})).unwrap_err();
            assert!(e.contains("no type model"), "{e}");
        });
        with_profiled_crm("tm-budget", Some(fake_model(None)), |k| {
            for bad in [
                serde_json::json!({"type_model": true, "type_model_budget_ms": 0}),
                serde_json::json!({"type_model": true, "type_model_budget_ms": 10_000_000}),
                serde_json::json!({"type_model": "yes"}),
            ] {
                assert!(record(k, bad.clone()).is_err(), "{bad}");
            }
        });
    }

    /// What a model names is a proposal and nothing more: the preview, the publish and the published
    /// ontology are the same whether a model was asked or not, and its proposals stay proposed.
    #[test]
    fn model_candidate_is_never_published_unreviewed() {
        use crate::sources::ontology::tool_sources_ontology;
        use aikoql_kernel::knowledge::proposal::{ProposalKind, ProposalStatus};
        let go = |on: bool, tag: &str| {
            with_profiled_crm(tag, Some(fake_model(None)), |k| {
                let ask = |a: serde_json::Value| tool_sources_ontology(k, &a, "x").unwrap();
                let before = ask(serde_json::json!({"sources": ["crm"], "preview": true}));
                let r = record(k, serde_json::json!({"type_model": on})).unwrap();
                let preview = ask(serde_json::json!({"sources": ["crm"], "preview": true}));
                assert_eq!(before, preview, "recording a run changed the preview");
                let published = ask(serde_json::json!({
                    "sources": ["crm"], "preview": false, "fingerprints": preview["fingerprints"]
                }));
                let after = ask(serde_json::json!({"sources": ["crm"], "preview": true}));
                let typed: Vec<ProposalDef> = kinds(k)
                    .into_iter()
                    .map(|(p, _)| p)
                    .filter(|p| p.kind == ProposalKind::SemanticType)
                    .collect();
                assert_eq!(typed.len(), usize::from(on), "{r}");
                assert!(typed.iter().all(|p| p.status == ProposalStatus::Proposed));
                (preview, published, after)
            })
        };
        let off = go(false, "c7-off");
        let on = go(true, "c7-on");
        assert_eq!(off.0, on.0, "preview");
        assert_eq!(off.1, on.1, "publish");
        assert_eq!(off.2, on.2, "the published ontology");
    }

    /// customers: 1,000 keys; orders: 300 rows pointing at keys 400-699, past the 100 a profile
    /// reads; returns: 5 rows pointing at no order. Every note carries a canary value.
    fn links_shop(tag: &str) -> std::path::PathBuf {
        use crate::sources::testkit::{make, tmp_db};
        let p = tmp_db(tag);
        make(
            &p,
            "CREATE TABLE customers (customer_id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE orders (order_id INTEGER PRIMARY KEY, customer_id INTEGER, note TEXT);
             CREATE TABLE returns (return_id INTEGER PRIMARY KEY, order_id INTEGER);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1000)
             INSERT INTO customers SELECT i, 'zz_canary_c' || i FROM n;
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 300)
             INSERT INTO orders SELECT i, 399 + i, 'zz_canary_' || i FROM n;
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 5)
             INSERT INTO returns SELECT i, 900000 + i FROM n;",
        );
        p
    }

    /// Run `f` with source `shop` (and, when given, the same database as `shop` in tenant `t2`).
    fn with_shop<R>(
        db: &std::path::Path,
        configure: impl Fn(&mut crate::sources::SourceConfig),
        f: impl FnOnce(&Kernel) -> R,
    ) -> R {
        use crate::sources::testkit::{conn, sqlite_source};
        let _serial = crate::http::ontology_serial();
        let mut s = sqlite_source("shop", None);
        configure(&mut s);
        let mut t2 = sqlite_source("shop", Some("t2"));
        configure(&mut t2);
        crate::sources::with_test_sources(vec![s, t2], vec![("shop".into(), conn(db))], || {
            f(&kernel())
        })
    }

    fn discover(k: &Kernel, mode: &str, tenant: Option<&str>) -> serde_json::Value {
        let mut a = serde_json::json!({"source": "shop", "mode": mode});
        if let Some(t) = tenant {
            a["tenant"] = t.into();
        }
        crate::sources::service::tool_sources_discover(k, &a, "x").unwrap()
    }

    fn preview(k: &Kernel, tenant: Option<&str>) -> serde_json::Value {
        let mut a = serde_json::json!({"sources": ["shop"], "preview": true});
        if let Some(t) = tenant {
            a["tenant"] = t.into();
        }
        crate::sources::ontology::tool_sources_ontology(k, &a, "x").unwrap()
    }

    fn record_shop(k: &Kernel) -> serde_json::Value {
        tool_sources_proposals(
            k,
            &serde_json::json!({"sources": ["shop"], "subject": "admin", "roles": ["admin"]}),
            "x",
        )
        .unwrap()
    }

    fn link_in<'a>(links: &'a serde_json::Value, from: &str) -> Option<&'a serde_json::Value> {
        links.as_array()?.iter().find(|l| l["from"] == from)
    }

    fn link_proposals_of(k: &Kernel) -> Vec<ProposalDef> {
        stored(k, None, PROPOSAL_TYPE)
            .iter()
            .map(|ko| ProposalDef::from_property_map(&ko.properties).unwrap())
            .filter(|p| p.method == "suggest_links")
            .collect()
    }

    fn cand(p: &ProposalDef, key: &str) -> String {
        match &p.candidate {
            Value::Map(m) => match m.get(key) {
                Some(Value::Text(t)) => t.clone(),
                _ => String::new(),
            },
            _ => String::new(),
        }
    }

    #[test]
    fn a_profile_runs_verified_links_replace_the_name_rule_in_preview_and_record() {
        let db = links_shop("verified-links");
        with_shop(
            &db,
            |_| {},
            |k| {
                // schema mode alone: the name rule's links, which say nothing checked them
                discover(k, "schema", None);
                let before = preview(k, None);
                let named = link_in(&before["links"], "shop.orders.customer_id").unwrap();
                assert_eq!(named["verification"]["status"], "unchecked", "{named}");

                let reply = discover(k, "profile", None);
                assert_eq!(reply["links"]["verified"], 1, "{reply}");
                assert_eq!(reply["links"]["rejected"], 1, "{reply}");
                let p = preview(k, None);
                let l = link_in(&p["links"], "shop.orders.customer_id").unwrap();
                assert_eq!(l["to"], "shop.customers.customer_id");
                assert_eq!(l["verification"]["status"], "verified", "{l}");
                assert_eq!(l["verification"]["method"], "probe", "{l}");
                assert_eq!(l["policy_version"], "suggest_links/2");
                // the dangling link is shown apart, with its reason, and never offered
                assert!(
                    link_in(&p["links"], "shop.returns.order_id").is_none(),
                    "{p}"
                );
                let r = link_in(&p["rejected_links"], "shop.returns.order_id").unwrap();
                assert_eq!(r["verification"]["reason"], "dangling");
                // a rejected link carries what was measured, never a score to sort or accept it by
                assert!(
                    r.get("score").is_none() && r.get("confidence").is_none(),
                    "{r}"
                );
                assert!(r["verification"]["found"].is_u64(), "{r}");

                record_shop(k);
                let recorded = link_proposals_of(k);
                let froms: BTreeSet<String> = recorded.iter().map(|p| cand(p, "from")).collect();
                let shown: BTreeSet<String> = p["links"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|l| l["from"].as_str().unwrap().to_string())
                    .collect();
                assert_eq!(froms, shown, "preview and record choose the same links");
                let v = recorded
                    .iter()
                    .find(|p| cand(p, "from") == "shop.orders.customer_id")
                    .unwrap();
                assert_eq!(v.policy_version, "suggest_links/2");
                assert_eq!(
                    v.status,
                    aikoql_kernel::knowledge::proposal::ProposalStatus::Proposed
                );

                // no row value anywhere a record or a reply holds
                let text = format!(
                    "{reply}{p}{:?}",
                    all_records(k, None)
                        .iter()
                        .map(|ko| format!("{:?}", ko.properties))
                        .collect::<String>()
                );
                assert!(!text.contains("zz_canary"), "a row value leaked");
            },
        );
    }

    #[test]
    fn unverified_score_is_never_promoted() {
        let db = links_shop("unverified");
        // the parent key is excluded: the link can never be checked
        let exclude = |s: &mut crate::sources::SourceConfig| {
            s.exclude
                .insert("customers".into(), vec!["customer_id".into()]);
        };
        with_shop(&db, exclude, |k| {
            discover(k, "schema", None);
            let named = link_in(&preview(k, None)["links"], "shop.orders.customer_id")
                .unwrap()
                .clone();
            discover(k, "profile", None);
            let p = preview(k, None);
            let l = link_in(&p["links"], "shop.orders.customer_id").unwrap();
            assert_eq!(l["verification"]["status"], "unverified", "{l}");
            assert_eq!(l["verification"]["reason"], "excluded", "{l}");
            assert!(l["verification"]["found"].is_null(), "{l}");
            let signals: Vec<&str> = l["signals"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| s["name"].as_str().unwrap())
                .collect();
            assert!(!signals.contains(&"inclusion"), "{signals:?}");
            assert!(
                l["confidence"].as_f64() <= named["confidence"].as_f64(),
                "an unchecked link scores no higher than its name: {l} vs {named}"
            );
            record_shop(k);
            let recorded = link_proposals_of(k);
            let v = recorded
                .iter()
                .find(|p| cand(p, "from") == "shop.orders.customer_id")
                .unwrap();
            assert_eq!(
                v.status,
                aikoql_kernel::knowledge::proposal::ProposalStatus::Proposed
            );
            assert!(
                v.score.unwrap_or(0.0) <= named["confidence"].as_f64().unwrap() + 1e-6,
                "{v:?} {l}"
            );
            assert!(
                !v.signals.iter().any(|s| s.name == "inclusion"),
                "{:?}",
                v.signals
            );
        });
    }

    #[test]
    fn changed_data_gives_a_new_run_and_the_same_data_the_same_run() {
        let db = links_shop("changed-data");
        with_shop(
            &db,
            |_| {},
            |k| {
                discover(k, "profile", None);
                let first = record_shop(k)["run"].clone();
                // the same data again: a new observation time, the same run
                discover(k, "profile", None);
                let again = record_shop(k);
                assert_eq!(again["run"], first);
                assert_eq!(again["already_recorded"], true);
                // new orders point at no customer: the schema is the same, the verdict is not
                let c = rusqlite::Connection::open(&db).unwrap();
                c.execute_batch(
                    "UPDATE orders SET customer_id = customer_id + 100000 WHERE order_id <= 100;",
                )
                .unwrap();
                drop(c);
                let reply = discover(k, "profile", None);
                assert_eq!(reply["changed"], false, "the schema did not change");
                let changed = record_shop(k);
                assert_ne!(changed["run"], first, "a new verdict is a new run");
            },
        );
    }

    #[test]
    fn a_tenants_verification_is_its_own() {
        let db = links_shop("tenant-links");
        with_shop(
            &db,
            |_| {},
            |k| {
                discover(k, "profile", None);
                discover(k, "schema", Some("t2"));
                let theirs = preview(k, Some("t2"));
                let l = link_in(&theirs["links"], "shop.orders.customer_id").unwrap();
                assert_eq!(l["verification"]["status"], "unchecked", "{l}");
                assert!(
                    theirs
                        .get("rejected_links")
                        .is_none_or(|r| r.as_array().is_some_and(|a| a.is_empty())),
                    "{theirs}"
                );
            },
        );
    }

    #[test]
    fn a_profile_run_never_hides_a_name_rule_link_its_check_did_not_consider() {
        use crate::sources::testkit::{make, tmp_db};
        // no declared key: the name rule links to a guessed key the check does not take as a parent
        let db = tmp_db("unconsidered");
        make(
            &db,
            "CREATE TABLE customer (customer_id INTEGER, email TEXT);
             CREATE TABLE invoice (invoice_id INTEGER, customer_id INTEGER, total REAL);
             INSERT INTO customer VALUES (1, 'a'), (2, 'b');
             INSERT INTO invoice VALUES (1, 1, 2.5), (2, 2, 3.5);",
        );
        let froms = |k: &Kernel| -> BTreeSet<String> {
            link_proposals_of(k)
                .iter()
                .map(|p| cand(p, "from"))
                .collect()
        };
        with_shop(
            &db,
            |_| {},
            |k| {
                // a recorded run proposes links to guessed keys too (preview shows declared ones only);
                // a fresh kernel per mode
                discover(k, "schema", None);
                record_shop(k);
                let named = froms(k);
                assert!(named.contains("shop.invoice.customer_id"), "{named:?}");
                let k2 = kernel();
                discover(&k2, "profile", None);
                record_shop(&k2);
                let after = froms(&k2);
                assert!(named.is_subset(&after), "{named:?} vs {after:?}");
            },
        );
    }

    #[test]
    fn a_check_of_one_parent_never_hides_the_name_rule_link_to_another() {
        use crate::sources::testkit::{make, tmp_db};
        // the child's text column cannot be compared with the integer key the name rule points at,
        // so the check only tries a parent picked by values, and rejects it
        let db = tmp_db("other-parent");
        make(
            &db,
            "CREATE TABLE wrestler (wrestler_id INT, name TEXT, PRIMARY KEY (wrestler_id));
             CREATE TABLE elimination (elimination_id TEXT, wrestler_id TEXT, team TEXT,
                                       PRIMARY KEY (elimination_id));
             INSERT INTO wrestler VALUES (1, 'a'), (2, 'b'), (3, 'c'), (4, 'd'), (5, 'e'), (6, 'f'),
                                         (7, 'g'), (8, 'h'), (9, 'i'), (10, 'j');
             INSERT INTO elimination VALUES ('1', '1', 'x'), ('2', '2', 'x'), ('3', '4', 'y'),
                                            ('4', '5', 'y'), ('5', '7', 'x'), ('6', '9', 'y');",
        );
        let pairs = |k: &Kernel| -> BTreeSet<(String, String)> {
            preview(k, None)["links"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|l| {
                    (
                        l["from"].as_str().unwrap().into(),
                        l["to"].as_str().unwrap().into(),
                    )
                })
                .collect()
        };
        with_shop(
            &db,
            |_| {},
            |k| {
                discover(k, "schema", None);
                let named = pairs(k);
                let want = (
                    "shop.elimination.wrestler_id".to_string(),
                    "shop.wrestler.wrestler_id".to_string(),
                );
                assert!(named.contains(&want), "{named:?}");
                let k2 = kernel();
                discover(&k2, "profile", None);
                let p = preview(&k2, None);
                assert!(pairs(&k2).contains(&want), "{p}");
            },
        );
    }

    #[test]
    fn a_profile_only_unverified_candidate_is_not_offered_or_recorded() {
        use crate::sources::testkit::{make, tmp_db};
        let db = tmp_db("unverified-parents");
        make(
            &db,
            "CREATE TABLE wrestler (wrestler_id TEXT PRIMARY KEY);
             CREATE TABLE wrestlers (wrestler_id TEXT PRIMARY KEY);
             CREATE TABLE elimination (elimination_id TEXT PRIMARY KEY, wrestler_id TEXT);
             INSERT INTO wrestler VALUES ('1'), ('2'), ('3');
             INSERT INTO wrestlers SELECT * FROM wrestler;
             INSERT INTO elimination VALUES ('a', '1'), ('b', '2'), ('c', '3');",
        );
        with_shop(
            &db,
            |_| {},
            |k| {
                let from = "shop.elimination.wrestler_id";
                discover(k, "schema", None);
                assert!(link_in(&preview(k, None)["links"], from).is_none());
                let reply = discover(k, "profile", None);
                assert!(reply["links"]["unverified"].as_u64().unwrap_or(0) >= 2);
                assert!(link_in(&preview(k, None)["links"], from).is_none());
                record_shop(k);
                assert!(link_proposals_of(k).iter().all(|p| cand(p, "from") != from));
            },
        );
    }

    #[test]
    fn links_offered_from_one_table_never_share_a_name() {
        use crate::sources::testkit::{make, tmp_db};
        // Two profile checks evaluate the same child column against distinct parent tables.
        // Their proposed names must stay unique without relying on an ambiguous name rule.
        let db = tmp_db("two-parents");
        make(
            &db,
            "CREATE TABLE wrestler (wrestler_id TEXT, name TEXT, PRIMARY KEY (wrestler_id));
             CREATE TABLE wrestlers (wrestler_id TEXT, alias TEXT, PRIMARY KEY (wrestler_id));
             CREATE TABLE elimination (elimination_id TEXT, wrestler_id TEXT, PRIMARY KEY (elimination_id));
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<12)
             INSERT INTO wrestler SELECT CAST(i AS TEXT), 'name' || i FROM n;
             INSERT INTO wrestlers SELECT wrestler_id, name FROM wrestler;
             INSERT INTO elimination SELECT 'e' || wrestler_id, wrestler_id FROM wrestler;",
        );
        with_shop(
            &db,
            |_| {},
            |k| {
                discover(k, "profile", None);
                let p = preview(k, None);
                let mut seen = BTreeSet::new();
                for l in p["links"].as_array().unwrap() {
                    let from = l["from"].as_str().unwrap();
                    let table = from.rsplit_once('.').unwrap().0.to_string();
                    if from == "shop.elimination.wrestler_id" {
                        assert_eq!(l["policy_version"], "suggest_links/2");
                        assert_eq!(l["verification"]["method"], "in_memory");
                        assert!(l["verification"]["checked"].as_u64().unwrap_or(0) > 0);
                    }
                    assert!(
                        seen.insert((table, l["name"].as_str().unwrap().to_string())),
                        "two links from one table share a name: {}",
                        p["links"]
                    );
                }
                let to: BTreeSet<&str> = p["links"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|l| l["from"] == "shop.elimination.wrestler_id")
                    .filter_map(|l| l["to"].as_str())
                    .collect();
                assert_eq!(
                    to,
                    BTreeSet::from(["shop.wrestler.wrestler_id", "shop.wrestlers.wrestler_id"]),
                    "{}",
                    p["links"]
                );
                // both are recorded as their own proposals
                record_shop(k);
                let recorded: BTreeSet<(String, String)> = link_proposals_of(k)
                    .iter()
                    .map(|p| (cand(p, "from"), cand(p, "to")))
                    .filter(|(f, _)| f == "shop.elimination.wrestler_id")
                    .collect();
                assert_eq!(recorded.len(), 2, "{recorded:?}");
                // accepting both publishes both
                let both: Vec<serde_json::Value> = p["links"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|l| l["from"] == "shop.elimination.wrestler_id")
                    .map(|l| serde_json::json!({"name": l["name"], "from": l["from"], "to": l["to"]}))
                    .collect();
                let r = crate::sources::ontology::tool_sources_ontology(
                    k,
                    &serde_json::json!({"sources": ["shop"], "preview": false,
                        "fingerprints": p["fingerprints"], "relationships": both}),
                    "x",
                )
                .unwrap();
                assert_eq!(r["saved"], true, "{r}");
                let q = preview(k, None);
                let published: BTreeSet<(String, String)> = q["published"]["links"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|l| l["from"] == "shop.elimination.wrestler_id")
                    .map(|l| {
                        (
                            l["name"].as_str().unwrap().into(),
                            l["to"].as_str().unwrap().into(),
                        )
                    })
                    .collect();
                assert_eq!(published.len(), 2, "{}", q["published"]);
            },
        );
    }

    #[test]
    fn a_composite_link_is_never_offered_as_a_one_column_link() {
        use crate::sources::testkit::{make, tmp_db};
        let db = tmp_db("composite-link");
        make(
            &db,
            "CREATE TABLE block (floor INTEGER, code INTEGER, PRIMARY KEY (floor, code));
             CREATE TABLE room (room_id INTEGER PRIMARY KEY, floor INTEGER, code INTEGER);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<12)
             INSERT INTO block SELECT i, i+1 FROM n;
             INSERT INTO room SELECT floor, floor, code FROM block;",
        );
        with_shop(
            &db,
            |_| {},
            |k| {
                discover(k, "profile", None);
                let p = preview(k, None);
                // Accept publishes {name, from, to}: a link must be whole in those three
                for l in p["links"].as_array().unwrap() {
                    let cols = l["join"]["from"].as_array().map_or(1, Vec::len);
                    assert_eq!(cols, 1, "a composite link offered as one column: {l}");
                }
                let c = p["composite_links"]
                    .as_array()
                    .and_then(|a| a.iter().find(|l| l["join"]["to"][0] == "shop.block.floor"))
                    .unwrap_or_else(|| panic!("{p}"));
                assert_eq!(c["join"]["from"].as_array().unwrap().len(), 2, "{c}");
                // still recorded, with the whole join
                record_shop(k);
                let recorded = link_proposals_of(k);
                assert!(
                    recorded.iter().any(|p| match &p.candidate {
                        Value::Map(m) =>
                            matches!(m.get("join_from"), Some(Value::List(l)) if l.len() == 2),
                        _ => false,
                    }),
                    "{recorded:?}"
                );
            },
        );
    }
}

#[cfg(test)]
mod identity_real_world_tests {
    use super::*;

    /// PR 12 C6: the lgd/udyam shape end to end — two sqlite sources whose district-code columns
    /// share a code list, profiled with the columns revealed, yield one identity_overlap proposal
    /// naming both endpoints, through the real proposals tool.
    #[test]
    fn lgd_and_udyam_district_codes_propose_one_identity() {
        use crate::sources::testkit::{conn, make, sqlite_source, tmp_db};
        let lgd = tmp_db("lgd-identity");
        make(
            &lgd,
            "CREATE TABLE lgd_district (district_code TEXT PRIMARY KEY, name TEXT);
             INSERT INTO lgd_district VALUES
               ('101','A'),('102','B'),('103','C'),('104','D'),('105','E'),('106','F'),('107','G'),('108','H');",
        );
        let udyam = tmp_db("udyam-identity");
        make(
            &udyam,
            "CREATE TABLE udyam_units (unit_id INTEGER PRIMARY KEY, district_code TEXT);
             INSERT INTO udyam_units VALUES
               (1,'102'),(2,'103'),(3,'104'),(4,'105'),(5,'106'),(6,'107'),(7,'108'),(8,'109');",
        );
        let reveal = |name: &str, table: &str| {
            let mut s = sqlite_source(name, None);
            s.reveal =
                std::collections::BTreeMap::from([(table.into(), vec!["district_code".into()])]);
            s
        };
        crate::sources::with_test_sources(
            vec![
                reveal("lgd", "lgd_district"),
                reveal("udyam", "udyam_units"),
            ],
            vec![("lgd".into(), conn(&lgd)), ("udyam".into(), conn(&udyam))],
            || {
                let k = crate::sources::testkit::kernel();
                for s in ["lgd", "udyam"] {
                    crate::sources::service::tool_sources_discover(
                        &k,
                        &serde_json::json!({"source": s, "mode": "profile"}),
                        "x",
                    )
                    .unwrap();
                }
                let out = super::tool_sources_proposals(
                    &k,
                    &serde_json::json!({"sources": ["lgd", "udyam"], "subject": "admin", "roles": ["admin"]}),
                    "x",
                )
                .unwrap();
                let written = out["written"].as_u64().unwrap();
                assert!(written >= 1, "{out}");
                let proposals = k
                    .scan_by_type(
                        &crate::Subject::with_roles("admin", &["admin"]),
                        aikoql_kernel::knowledge::proposal::PROPOSAL_TYPE,
                    )
                    .unwrap();
                for s in ["lgd", "udyam"] {
                    let src = crate::sources::configured(&k, None)
                        .unwrap()
                        .into_iter()
                        .find(|c| c.name == s)
                        .unwrap();
                    let meta = crate::sources::store::latest_snapshot(&k, &src)
                        .unwrap()
                        .unwrap();
                    let profiled = super::with_profiles(&k, &src, &meta).unwrap();
                    for c in &profiled.containers {
                        for f in &c.fields {
                            eprintln!(
                                "PROBE2 {s}.{}.{} code_list={:?}",
                                c.name,
                                f.name,
                                f.profile
                                    .as_ref()
                                    .and_then(|p| p.code_list.as_ref())
                                    .map(|l| l.len())
                            );
                        }
                    }
                }
                let identity: Vec<_> = proposals
                    .iter()
                    .filter(|ko| {
                        ko.properties.get("inference_method")
                            == Some(&Value::Text("identity_overlap".into()))
                    })
                    .collect();
                assert_eq!(identity.len(), 1, "one identity proposal");
                let ko = identity[0];
                assert_eq!(
                    ko.properties.get("kind"),
                    Some(&Value::Text("identity".into()))
                );
                // the endpoints name both sources, and never a measured stat in the candidate
                let Value::Map(candidate) = ko.properties.get("candidate_definition").unwrap()
                else {
                    panic!("the candidate is the endpoint pair");
                };
                for key in ["a", "b"] {
                    let Value::Map(e) = candidate.get(key).unwrap() else {
                        panic!("{key} is an endpoint");
                    };
                    assert!(
                        e.contains_key("source")
                            && e.contains_key("container")
                            && e.contains_key("field")
                    );
                }
                let text = format!("{candidate:?}");
                assert!(text.contains("lgd") && text.contains("udyam"), "{text}");
                assert!(!text.contains("jaccard"), "stats never enter the candidate");
            },
        )
    }
}
