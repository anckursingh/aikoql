//! Ontology governance in the server: what a change affects outside the ontology.

use crate::{Kernel, Subject, Value, KOID};
use aikoql_kernel::knowledge::evolution::{Change, ChangeKind};
use aikoql_kernel::knowledge::governance::Dependent;
use std::collections::{BTreeMap, BTreeSet};

/// Saved artefacts by kind: the stored type and the fields holding query or prompt text.
const ARTEFACTS: &[(&str, &str, &[&str])] = &[
    ("view", "aikoql:view", &["query"]),
    ("report", "aikoql:report", &["template", "parameters"]),
    ("agent", "aikoql:agent", &["prompt", "skills", "tools"]),
    ("program", "aikoql:program", &["body"]),
    ("workflow", "aikoql:workflow", &["steps"]),
    ("benchmark", "aikoql:benchmark", &["target_query"]),
];

/// A trigger names the one class it fires on.
const TRIGGER: (&str, &str, &str) = ("trigger", "aikoql:trigger", "type_filter");

/// The most dependents one impact report lists.
pub(crate) const MAX_DEPENDENTS: usize = 500;
/// The most characters of one field that are read for names.
const MAX_TEXT: usize = 64 * 1024;

/// The name a query would use for a changed element, if it is one a query can name.
fn element_name(c: &Change) -> Option<String> {
    let base = c.element.split(" #").next().unwrap_or(&c.element);
    let name = match c.section {
        "relationships" => base.split(" on ").next()?,
        "mappings" => base.rsplit(" as ").next()?,
        "classes" | "property_defs" | "terms" | "metrics" | "dimensions" | "rules"
        | "constraints" => base,
        _ => return None,
    };
    Some(name.to_lowercase())
}

/// The words of `text` as the query language reads them: identifiers and keywords, never the
/// inside of a string or a comment. A field holding JSON is read string by string.
fn words(text: &str, out: &mut BTreeSet<String>) {
    use aikoql_compiler::parser::lexer::{Lexer, Token};
    fn lex(s: &str, out: &mut BTreeSet<String>) {
        let cut: String = s.chars().take(MAX_TEXT).collect();
        let mut lx = Lexer::new(&cut);
        // every token consumes at least one character, and an error token is skipped
        for _ in 0..=cut.chars().count() {
            match lx.next_token() {
                Token::Eof => break,
                _ => {
                    if let Some(w) = lx.last_word.take() {
                        out.insert(w.to_lowercase());
                    }
                }
            }
        }
    }
    fn strings(v: &serde_json::Value, out: &mut BTreeSet<String>) {
        match v {
            serde_json::Value::String(s) => lex(s, out),
            serde_json::Value::Array(a) => a.iter().for_each(|x| strings(x, out)),
            serde_json::Value::Object(o) => o.values().for_each(|x| strings(x, out)),
            _ => {}
        }
    }
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(v @ (serde_json::Value::Array(_) | serde_json::Value::Object(_))) => strings(&v, out),
        _ => lex(text, out),
    }
}

fn field_text(props: &crate::PropertyMap, key: &str) -> Option<String> {
    match props.get(key) {
        Some(Value::Text(t)) => Some(t.clone()),
        Some(v @ (Value::Map(_) | Value::List(_))) => {
            Some(crate::helpers::value_to_json(v).to_string())
        }
        _ => None,
    }
}

/// The saved views, reports, agents, programs, workflows, triggers and benchmarks `subject` can
/// read in the ontology's scope `tenant` (or shared, untenanted) that use an element `changes`
/// removed or changed, and whether the list may be incomplete: cut at its bound, or a text read
/// only in part. Uses are found by name, so one can be missed. The impact report is readable throughout the
/// scope, so it never names another scope's objects, whoever saves. A name is matched as the
/// query language reads it, ignoring case, so a use is reported rather than missed.
pub(crate) fn dependents(
    k: &Kernel,
    subject: &Subject,
    tenant: Option<&str>,
    changes: &[Change],
) -> Result<(Vec<Dependent>, bool), String> {
    let in_scope = |ko: &crate::KnowledgeObject| {
        ko.metadata
            .tenant
            .as_deref()
            .is_none_or(|t| Some(t) == tenant)
    };
    let mut changed: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for c in changes.iter().filter(|c| c.kind != ChangeKind::Added) {
        if let Some(name) = element_name(c) {
            changed
                .entry(name)
                .or_default()
                .insert(format!("{}/{}", c.section, c.element));
        }
    }
    if changed.is_empty() {
        return Ok((vec![], false));
    }
    let mut found = Vec::new();
    // a text longer than the scan reads may name a changed element past the cut
    let mut read_in_part = false;
    let mut record = |kind: &str, ko: &crate::KnowledgeObject, names: &BTreeSet<String>| {
        let uses: BTreeSet<String> = names
            .iter()
            .filter_map(|n| changed.get(n))
            .flatten()
            .cloned()
            .collect();
        if !uses.is_empty() {
            found.push(Dependent {
                kind: kind.into(),
                koid: ko.koid,
                uses: uses.into_iter().collect(),
            });
        }
    };
    for (kind, ty, fields) in ARTEFACTS {
        for ko in k.scan_by_type(subject, ty).map_err(|e| e.to_string())? {
            if !in_scope(&ko) {
                continue;
            }
            let mut names = BTreeSet::new();
            for f in *fields {
                if let Some(t) = field_text(&ko.properties, f) {
                    read_in_part |= t.len() > MAX_TEXT;
                    words(&t, &mut names);
                }
            }
            record(kind, &ko, &names);
        }
    }
    let (kind, ty, field) = TRIGGER;
    for ko in k.scan_by_type(subject, ty).map_err(|e| e.to_string())? {
        if !in_scope(&ko) {
            continue;
        }
        if let Some(Value::Text(t)) = ko.properties.get(field) {
            record(kind, &ko, &BTreeSet::from([t.to_lowercase()]));
        }
    }
    found.sort_by(|a, b| (&a.kind, a.koid).cmp(&(&b.kind, b.koid)));
    let cut = found.len() > MAX_DEPENDENTS || read_in_part;
    found.truncate(MAX_DEPENDENTS);
    Ok((found, cut))
}

/// POST /api/v1/ontology/rollback, MCP `rollback_ontology`: publish the content of an earlier
/// version of the scope's saved ontology as its next version. It is checked and versioned like any
/// save, against the current head named by `expected_version`; no earlier version changes.
pub(crate) fn tool_rollback_ontology(k: &Kernel, args: &crate::J) -> Result<crate::J, String> {
    crate::session::reject_empty_tenant(args)?;
    let tenant = args.get("tenant").and_then(|t| t.as_str());
    let to = args
        .get("to_version")
        .and_then(|v| v.as_u64())
        .ok_or("missing argument: to_version (the version to reinstate)")?;
    let (head, _) = crate::http::active_ontology_for(k, tenant)
        .filter(|(_, source)| *source == "manual")
        .ok_or("not found: no saved ontology in this scope to roll back")?;
    if to == 0 || to >= head.version {
        return Err(format!(
            "to_version must name an earlier version than the current {}",
            head.version
        ));
    }
    let mut subject = crate::session::subject_of(args);
    subject.tenant = tenant.map(str::to_string);
    let earlier = k
        .history(subject, &head.koid)
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|(_, ko)| ko.version == to)
        .map(|(_, ko)| ko)
        .ok_or_else(|| format!("version {to} of this ontology does not exist"))?;
    let mut content = earlier.properties;
    // the server sets these again for the new version
    for key in ["semantic_version", "origin", "origin_inferred"] {
        content.remove(key);
    }
    let mut save = args.clone();
    save["definition"] = crate::helpers::value_to_json(&Value::Map(content));
    crate::tools::save_ontology(k, &save, crate::tools::SaveOp::Rollback(to))
}

/// The most versions one history page lists.
const MAX_HISTORY: u64 = 1000;
/// The longest a certification holds, in days.
const MAX_VALID_DAYS: u64 = 3650;
const DAY_MILLIS: u64 = 86_400_000;

/// The scope's active ontology and the caller, confined to the scope's tenant.
fn scope(k: &Kernel, args: &crate::J) -> Result<(crate::KnowledgeObject, Subject), String> {
    let (head, subject) = scope_head(k, args)?;
    Ok((head.ok_or("not found: no ontology in this scope")?, subject))
}

/// The scope's active ontology head, None when the scope has none yet.
fn scope_head(
    k: &Kernel,
    args: &crate::J,
) -> Result<(Option<crate::KnowledgeObject>, Subject), String> {
    crate::session::reject_empty_tenant(args)?;
    let tenant = args.get("tenant").and_then(|t| t.as_str());
    let head = crate::http::active_ontology_for(k, tenant).map(|(head, _)| head);
    let mut subject = crate::session::subject_of(args);
    subject.tenant = tenant.map(str::to_string);
    Ok((head, subject))
}

fn opt_u64(args: &crate::J, key: &str) -> Result<Option<u64>, String> {
    match args.get(key) {
        None | Some(crate::J::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .map(Some)
            .ok_or_else(|| format!("bad {key}: a whole number")),
    }
}

fn opt_text(args: &crate::J, key: &str) -> Option<String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn req_text(args: &crate::J, key: &str) -> Result<String, String> {
    opt_text(args, key).ok_or_else(|| format!("missing argument: {key}"))
}

fn koid_arg(args: &crate::J, key: &str) -> Result<KOID, String> {
    KOID::from_hex(&req_text(args, key)?).map_err(|_| format!("bad {key}: not an object id"))
}

fn evidence(args: &crate::J) -> Result<Vec<KOID>, String> {
    let bad = || "bad evidence: a list of object ids".to_string();
    match args.get("evidence") {
        None | Some(crate::J::Null) => Ok(vec![]),
        Some(crate::J::Array(ids)) => ids
            .iter()
            .map(|id| {
                id.as_str()
                    .and_then(|h| KOID::from_hex(h).ok())
                    .ok_or_else(bad)
            })
            .collect(),
        Some(_) => Err(bad()),
    }
}

/// A governance record as the caller reads it: its properties and its id.
fn record_json(ko: &crate::KnowledgeObject) -> crate::J {
    let mut out = crate::helpers::value_to_json(&Value::Map(ko.properties.clone()));
    out["koid"] = serde_json::json!(ko.koid.to_hex());
    out
}

fn int(ko: &crate::KnowledgeObject, key: &str) -> Option<u64> {
    match ko.properties.get(key) {
        Some(Value::Int(v)) => u64::try_from(*v).ok(),
        _ => None,
    }
}

fn text(ko: &crate::KnowledgeObject, key: &str) -> Option<String> {
    match ko.properties.get(key) {
        Some(Value::Text(t)) => Some(t.clone()),
        _ => None,
    }
}

/// The records of type `ty` the caller reads that point at `ontology` by `rel`, keyed by the
/// version they name in `version_key`.
fn records_by_version(
    k: &Kernel,
    subject: &Subject,
    ontology: &KOID,
    rel: &str,
    ty: &str,
    owner_key: &str,
    version_key: &str,
) -> Result<BTreeMap<u64, crate::KnowledgeObject>, String> {
    let hex = ontology.to_hex();
    let mut out = BTreeMap::new();
    let edges = k
        .readable_edges(
            subject,
            ontology,
            Some(rel),
            aikoql_kernel::Direction::Inbound,
        )
        .map_err(|e| e.to_string())?;
    for (_, id) in edges {
        let Ok(ko) = k.get(subject.clone(), &id) else {
            continue;
        };
        // an edge anyone may write names only what it says it names
        if ko.metadata.type_name != ty || text(&ko, owner_key).as_deref() != Some(&hex) {
            continue;
        }
        if let Some(v) = int(&ko, version_key) {
            out.insert(v, ko);
        }
    }
    Ok(out)
}

/// POST /api/v1/ontology/history, MCP `ontology_history`: the scope's ontology versions, newest
/// first, each with its impact report and decision. `limit` (1 to 1000, default 100) and `before`
/// (a version) page through them; `version` reads one version with its definition.
pub(crate) fn tool_ontology_history(k: &Kernel, args: &crate::J) -> Result<crate::J, String> {
    use aikoql_kernel::knowledge::governance::{DECIDES, DECISION_TYPE, DESCRIBES, IMPACT_TYPE};
    let (head, subject) = scope_head(k, args)?;
    let limit = opt_u64(args, "limit")?.unwrap_or(100);
    if !(1..=MAX_HISTORY).contains(&limit) {
        return Err(format!("bad limit: 1 to {MAX_HISTORY}"));
    }
    let before = opt_u64(args, "before")?;
    if before == Some(0) {
        return Err("bad before: a version, from 1".into());
    }
    let only = opt_u64(args, "version")?;
    // AIKOQL-008: a scope with no ontology yet has an empty history (the caller's access to the
    // scope was decided before the tool runs); one version of it is still not found
    let Some(head) = head else {
        if let Some(v) = only {
            return Err(format!("not found: version {v} of this ontology"));
        }
        return Ok(serde_json::json!({"koid": null, "versions": [], "more": false}));
    };
    let mut versions = k
        .history(subject.clone(), &head.koid)
        .map_err(|e| e.to_string())?;
    versions.retain(|(_, ko)| {
        only.is_none_or(|v| ko.version == v) && before.is_none_or(|b| ko.version < b)
    });
    if let Some(v) = only {
        if versions.is_empty() {
            return Err(format!("not found: version {v} of this ontology"));
        }
    }
    versions.reverse();
    let more = versions.len() as u64 > limit;
    versions.truncate(limit as usize);
    let mut impacts = records_by_version(
        k,
        &subject,
        &head.koid,
        DESCRIBES,
        IMPACT_TYPE,
        "ontology",
        "ontology_version",
    )?;
    let mut decisions = records_by_version(
        k,
        &subject,
        &head.koid,
        DECIDES,
        DECISION_TYPE,
        "target",
        "target_version",
    )?;
    let listed: Vec<crate::J> = versions
        .into_iter()
        .map(|(committed_at, ko)| {
            let mut entry = serde_json::json!({
                "version": ko.version,
                "semantic_version": text(&ko, "semantic_version"),
                "committed_at": committed_at,
                "impact": impacts.remove(&ko.version).as_ref().map(record_json),
                "decision": decisions.remove(&ko.version).as_ref().map(record_json),
            });
            if entry["impact"].is_object() {
                // uses are matched by the names a text holds, not by compiling it
                entry["impact"]["dependents_found_by"] = serde_json::json!("name");
            }
            if only.is_some() {
                entry["definition"] = crate::helpers::value_to_json(&Value::Map(ko.properties));
            }
            entry
        })
        .collect();
    Ok(serde_json::json!({
        "koid": head.koid.to_hex(),
        "versions": listed,
        "more": more,
    }))
}

/// An element's certification, with the level its newest record gave it.
fn status_json(
    k: &Kernel,
    subject: &Subject,
    section: &str,
    element: &str,
    s: &aikoql_kernel::knowledge::governance::CertificationStatus,
) -> crate::J {
    let level = s
        .record
        .and_then(|r| k.get(subject.clone(), &r).ok())
        .and_then(|ko| text(&ko, "level"))
        .filter(|l| !l.is_empty());
    serde_json::json!({
        "section": section,
        "element": element,
        "state": s.state,
        "level": level,
        "record": s.record.map(|r| r.to_hex()),
        "ontology_version": s.ontology_version,
        "expires_at": s.expires_at,
        "diagnostics": s.diagnostics,
    })
}

/// POST /api/v1/ontology/certification, MCP `certification_status`: one element's certification
/// as of now (`section` and `element`), or every element of the scope's ontology that has a
/// certification record.
pub(crate) fn tool_certification_status(k: &Kernel, args: &crate::J) -> Result<crate::J, String> {
    let (head, subject) = scope(k, args)?;
    let status = |section: &str, element: &str| {
        k.certification(&subject, &head.koid, section, element)
            .map(|s| status_json(k, &subject, section, element, &s))
            .map_err(|e| e.to_string())
    };
    match (opt_text(args, "section"), opt_text(args, "element")) {
        (Some(section), Some(element)) => status(&section, &element),
        (None, None) => {
            let listed = k
                .certifications(&subject, &head.koid)
                .map_err(|e| e.to_string())?
                .iter()
                .map(|(s, e, st)| status_json(k, &subject, s, e, st))
                .collect::<Vec<_>>();
            Ok(serde_json::json!({ "koid": head.koid.to_hex(), "certifications": listed }))
        }
        _ => Err("missing argument: section and element go together".into()),
    }
}

/// POST /api/v1/ontology/certify, MCP `certify_element`: certify, renew or revoke one element of
/// the scope's ontology. Certify and renew hold for `valid_for_days` (1 to 3650).
pub(crate) fn tool_certify_element(k: &Kernel, args: &crate::J) -> Result<crate::J, String> {
    let out = tool_certify_element_inner(k, args);
    crate::observability::record_governance("certify", out.is_ok());
    out
}

fn tool_certify_element_inner(k: &Kernel, args: &crate::J) -> Result<crate::J, String> {
    use aikoql_kernel::knowledge::governance::{Certification, CertificationKind};
    let (head, subject) = scope(k, args)?;
    let section = req_text(args, "section")?;
    let element = req_text(args, "element")?;
    let kind = CertificationKind::from_text(&req_text(args, "kind")?)
        .ok_or("bad kind: certify, renew or revoke")?;
    let valid_for_millis = match kind {
        CertificationKind::Revoke => 0,
        CertificationKind::Certify | CertificationKind::Renew => {
            let days = opt_u64(args, "valid_for_days")?.ok_or_else(|| {
                format!("missing argument: valid_for_days (1 to {MAX_VALID_DAYS})")
            })?;
            if !(1..=MAX_VALID_DAYS).contains(&days) {
                return Err(format!("bad valid_for_days: 1 to {MAX_VALID_DAYS}"));
            }
            days * DAY_MILLIS
        }
    };
    let out = k
        .certify(Certification {
            context: subject.clone().into(),
            ontology: head.koid,
            section: section.clone(),
            element: element.clone(),
            kind,
            level: opt_text(args, "level").unwrap_or_default(),
            rationale: opt_text(args, "rationale"),
            evidence: evidence(args)?,
            valid_for_millis,
        })
        .map_err(|e| e.to_string())?;
    let status = k
        .certification(&subject, &head.koid, &section, &element)
        .map_err(|e| e.to_string())?;
    Ok(serde_json::json!({
        "record": out.record.to_hex(),
        "status": status_json(k, &subject, &section, &element, &status),
    }))
}

/// POST /api/v1/ontology/review, MCP `review_proposal`: ask for a proposal's review, approve it
/// or reject it.
pub(crate) fn tool_review_proposal(k: &Kernel, args: &crate::J) -> Result<crate::J, String> {
    let out = tool_review_proposal_inner(k, args);
    crate::observability::record_governance("review", out.is_ok());
    out
}

fn tool_review_proposal_inner(k: &Kernel, args: &crate::J) -> Result<crate::J, String> {
    use aikoql_kernel::knowledge::governance::{Review, ReviewKind};
    crate::session::reject_empty_tenant(args)?;
    let target = koid_arg(args, "proposal")?;
    let kind = ReviewKind::from_text(&req_text(args, "kind")?)
        .ok_or("bad kind: request_review, approve or reject")?;
    let mut subject = crate::session::subject_of(args);
    subject.tenant = args
        .get("tenant")
        .and_then(|t| t.as_str())
        .map(str::to_string);
    let expected_target = opt_u64(args, "expected_target_version")?;
    let mut expected_evidence = BTreeMap::new();
    if let Some(raw) = args.get("expected_evidence_versions") {
        let pins = raw
            .as_object()
            .ok_or("bad expected_evidence_versions: an object of id to version")?;
        if pins.len() > crate::sources::proposals::MAX_RUN_PROPOSALS {
            return Err("too many evidence versions".into());
        }
        for (hex, version) in pins {
            let id = KOID::from_hex(hex).map_err(|_| "bad evidence id")?;
            let version = version
                .as_u64()
                .filter(|v| *v > 0)
                .ok_or("bad evidence version")?;
            expected_evidence.insert(id, version);
        }
    }
    let out = k
        .review_with_expectations(
            Review {
                context: subject.into(),
                target,
                kind,
                rationale: opt_text(args, "rationale"),
                evidence: evidence(args)?,
            },
            expected_target,
            &expected_evidence,
        )
        .map_err(|e| e.to_string())?;
    Ok(serde_json::json!({ "decision": out.decision.to_hex(), "state": out.state }))
}

/// A bounded, authorized view of one recorded run or one proposal's evidence.
/// It never scans proposals by type or treats a caller-supplied proposal as run membership.
pub(crate) fn tool_review_run(k: &Kernel, args: &crate::J) -> Result<crate::J, String> {
    use aikoql_kernel::knowledge::proposal::{
        ProposalDef, RunDef, EVIDENCE_TYPE, PROPOSAL_TYPE, RUN_TYPE,
    };
    crate::session::reject_empty_tenant(args)?;
    let run_id = koid_arg(args, "run")?;
    let offset = opt_u64(args, "offset")?.unwrap_or(0);
    let limit = opt_u64(args, "limit")?.unwrap_or(20);
    if !(1..=100).contains(&limit) {
        return Err("bad limit: use 1–100".into());
    }
    let mut subject = crate::session::subject_of(args);
    subject.tenant = args
        .get("tenant")
        .and_then(|t| t.as_str())
        .map(str::to_string);
    let run_ko = k
        .get(subject.clone(), &run_id)
        .map_err(|_| "review run not found")?;
    if run_ko.metadata.type_name != RUN_TYPE || run_ko.metadata.tenant != subject.tenant {
        return Err("review run not found".into());
    }
    let run = RunDef::from_property_map(&run_ko.properties).map_err(|e| e.to_string())?;
    if run.proposal_ids.len() > crate::sources::proposals::MAX_RUN_PROPOSALS
        || run.proposal_count != run.proposal_ids.len() as u64
    {
        return Err("review run has no bounded proposal manifest".into());
    }
    let ids = if run.proposal_order.is_empty() {
        &run.proposal_ids
    } else {
        &run.proposal_order
    };
    if ids.len() != run.proposal_ids.len() {
        return Err("review run manifest is inconsistent".into());
    }
    let listed: BTreeSet<KOID> = run.proposal_ids.iter().copied().collect();
    let ordered: BTreeSet<KOID> = ids.iter().copied().collect();
    if listed.len() != ids.len() || listed != ordered {
        return Err("review run manifest is inconsistent".into());
    }
    let start = usize::try_from(offset).unwrap_or(usize::MAX).min(ids.len());
    let end = start.saturating_add(limit as usize).min(ids.len());
    if let Some(hex) = args.get("proposal") {
        let hex = hex.as_str().ok_or("bad proposal: not an object id")?;
        let id = KOID::from_hex(hex).map_err(|_| "bad proposal: not an object id")?;
        if !ids.contains(&id) {
            return Err("proposal not found in review run".into());
        }
        let ko = k
            .get(subject.clone(), &id)
            .map_err(|_| "proposal not found in review run")?;
        if ko.metadata.type_name != PROPOSAL_TYPE || ko.metadata.tenant != run_ko.metadata.tenant {
            return Err("proposal not found in review run".into());
        }
        let proposal = ProposalDef::from_property_map(&ko.properties).map_err(|e| e.to_string())?;
        // A content-addressed proposal can be reused by later runs. Its current
        // record then names the later run while this manifest still proves membership.
        if proposal.evidence_refs.len() > crate::sources::proposals::MAX_RUN_PROPOSALS {
            return Err("proposal evidence exceeds the run bound".into());
        }
        let evidence_start = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(proposal.evidence_refs.len());
        let evidence_end = evidence_start
            .saturating_add(limit as usize)
            .min(proposal.evidence_refs.len());
        let mut evidence = Vec::new();
        for id in &proposal.evidence_refs[evidence_start..evidence_end] {
            let observed = k
                .get(subject.clone(), id)
                .map_err(|_| "review evidence not found")?;
            if observed.metadata.type_name != EVIDENCE_TYPE
                || observed.metadata.tenant != ko.metadata.tenant
            {
                return Err("review evidence not found".into());
            }
            evidence.push(crate::helpers::ko_json(&observed));
        }
        let state = k.review_state(&subject, &id).map_err(|e| e.to_string())?;
        return Ok(serde_json::json!({
            "run": run_id.to_hex(), "proposal": crate::helpers::ko_json(&ko),
            "state": state, "evidence": evidence,
            "evidence_total": proposal.evidence_refs.len(), "offset": offset,
            "next_offset": (evidence_end < proposal.evidence_refs.len()).then_some(evidence_end),
        }));
    }
    let mut proposals = Vec::new();
    for id in &ids[start..end] {
        let ko = k
            .get(subject.clone(), id)
            .map_err(|_| "review proposal not found")?;
        if ko.metadata.type_name != PROPOSAL_TYPE || ko.metadata.tenant != run_ko.metadata.tenant {
            return Err("review proposal not found".into());
        }
        let def = ProposalDef::from_property_map(&ko.properties).map_err(|e| e.to_string())?;
        let state = k.review_state(&subject, id).map_err(|e| e.to_string())?;
        proposals.push(serde_json::json!({
            "koid": id.to_hex(), "version": ko.version, "kind": def.kind.as_str(),
            "state": state, "score": def.score, "evidence_total": def.evidence_refs.len(),
            "current_run": def.run.to_hex(),
        }));
    }
    Ok(serde_json::json!({
        "run": run_id.to_hex(), "total": ids.len(), "proposals": proposals,
        "offset": offset, "next_offset": (end < ids.len()).then_some(end),
    }))
}

/// POST /api/v1/ontology/adopt, MCP `adopt_term`: put an approved term proposal into the scope's
/// ontology as its next version, with the meaning `refers_to` gives it.
pub(crate) fn tool_adopt_term(k: &Kernel, args: &crate::J) -> Result<crate::J, String> {
    let out = tool_adopt_term_inner(k, args);
    crate::observability::record_governance("adopt", out.is_ok());
    out
}

fn tool_adopt_term_inner(k: &Kernel, args: &crate::J) -> Result<crate::J, String> {
    use aikoql_kernel::knowledge::definitions::SemanticRef;
    use aikoql_kernel::knowledge::governance::Adoption;
    let _ontology_write = crate::tools::ONTOLOGY_WRITE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let (head, subject) = scope(k, args)?;
    let proposal = koid_arg(args, "proposal")?;
    let refers_to = args
        .get("refers_to")
        .ok_or("missing argument: refers_to (what the term means)")?;
    let refers_to = crate::helpers::json_to_value(refers_to)
        .and_then(|v| SemanticRef::from_value(&v).map_err(|e| e.to_string()))
        .map_err(|e| format!("bad refers_to: {e}"))?;
    let out = k
        .adopt_term(Adoption {
            context: subject.into(),
            ontology: head.koid,
            proposal,
            refers_to,
            description: opt_text(args, "description"),
            rationale: opt_text(args, "rationale"),
        })
        .map_err(|e| e.to_string())?;
    crate::http::refresh_ontologies(k);
    Ok(serde_json::json!({
        "koid": out.koid.to_hex(),
        "version": out.version,
        "semantic_version": out.semantic_version,
        "impact": out.impact.to_hex(),
        "decision": out.decision.to_hex(),
    }))
}

/// P1-2: migration impact summary comparing two ontology definitions for renamed,
/// removed, merged/split classes, identity-key changes, and allow_duplicates flips.
pub(crate) fn migration_impact(
    old: &aikoql_kernel::OntologyDef,
    new: &aikoql_kernel::OntologyDef,
) -> crate::J {
    use std::collections::{BTreeMap, BTreeSet};
    let old_classes: BTreeSet<&str> = old.classes.keys().map(String::as_str).collect();
    let new_classes: BTreeSet<&str> = new.classes.keys().map(String::as_str).collect();
    let removed_classes: Vec<&str> = old_classes.difference(&new_classes).copied().collect();
    let added_classes: BTreeSet<&str> = new_classes.difference(&old_classes).copied().collect();

    let old_by_key: BTreeMap<(&str, &str, &str), &aikoql_kernel::MappingEntry> = old
        .mappings
        .iter()
        .map(|m| {
            (
                (
                    m.source.as_str(),
                    m.physical_type.as_str(),
                    m.class.as_str(),
                ),
                m,
            )
        })
        .collect();
    let new_by_key: BTreeMap<(&str, &str, &str), &aikoql_kernel::MappingEntry> = new
        .mappings
        .iter()
        .map(|m| {
            (
                (
                    m.source.as_str(),
                    m.physical_type.as_str(),
                    m.class.as_str(),
                ),
                m,
            )
        })
        .collect();
    let old_by_phys: BTreeMap<(&str, &str), Vec<&aikoql_kernel::MappingEntry>> = {
        let mut m: BTreeMap<(&str, &str), Vec<&aikoql_kernel::MappingEntry>> = BTreeMap::new();
        for e in &old.mappings {
            m.entry((e.source.as_str(), e.physical_type.as_str()))
                .or_default()
                .push(e);
        }
        m
    };
    let new_by_phys: BTreeMap<(&str, &str), Vec<&aikoql_kernel::MappingEntry>> = {
        let mut m: BTreeMap<(&str, &str), Vec<&aikoql_kernel::MappingEntry>> = BTreeMap::new();
        for e in &new.mappings {
            m.entry((e.source.as_str(), e.physical_type.as_str()))
                .or_default()
                .push(e);
        }
        m
    };

    let mut mapping_class_moves = Vec::new();
    let mut identity_changes = Vec::new();
    let mut allow_duplicates_changes = Vec::new();
    let mut renamed_pairs: BTreeSet<(String, String)> = BTreeSet::new();

    for (phys, olist) in &old_by_phys {
        let Some(nlist) = new_by_phys.get(phys) else {
            continue;
        };
        if olist.len() == 1 && nlist.len() == 1 {
            let (om, nm) = (olist[0], nlist[0]);
            if om.class != nm.class {
                mapping_class_moves.push(serde_json::json!({
                    "source": phys.0,
                    "physical_type": phys.1,
                    "from_class": om.class,
                    "to_class": nm.class,
                }));
                if !new_classes.contains(om.class.as_str())
                    && added_classes.contains(nm.class.as_str())
                {
                    renamed_pairs.insert((om.class.clone(), nm.class.clone()));
                }
            }
        }
    }
    for (key, om) in &old_by_key {
        let Some(nm) = new_by_key.get(key) else {
            continue;
        };
        if om.identity != nm.identity {
            identity_changes.push(serde_json::json!({
                "source": key.0,
                "physical_type": key.1,
                "class": nm.class,
                "old_identity": om.identity,
                "new_identity": nm.identity,
                "requires_reimport": true,
            }));
        }
        if om.allow_duplicates != nm.allow_duplicates {
            allow_duplicates_changes.push(serde_json::json!({
                "source": key.0,
                "physical_type": key.1,
                "class": nm.class,
                "old_allow_duplicates": om.allow_duplicates,
                "new_allow_duplicates": nm.allow_duplicates,
            }));
        }
    }

    // Term-aliased class renames (old class removed, new class added, term in `new` points at it)
    for t in &new.terms {
        if let aikoql_kernel::knowledge::definitions::SemanticRef::Class(target) = &t.refers_to {
            if !added_classes.contains(target.as_str()) {
                continue;
            }
            for text in
                std::iter::once(t.label.as_str()).chain(t.aliases.iter().map(|a| a.text.as_str()))
            {
                if old_classes.contains(text) && !new_classes.contains(text) {
                    renamed_pairs.insert((text.to_string(), target.clone()));
                }
            }
        }
    }

    let renamed_classes: Vec<crate::J> = renamed_pairs
        .into_iter()
        .map(|(from, to)| serde_json::json!({"from": from, "to": to}))
        .collect();

    serde_json::json!({
        "renamed_classes": renamed_classes,
        "removed_classes": removed_classes,
        "mapping_class_moves": mapping_class_moves,
        "identity_changes": identity_changes,
        "allow_duplicates_changes": allow_duplicates_changes,
    })
}

pub(crate) fn diff_json(
    old: &aikoql_kernel::OntologyDef,
    new: &aikoql_kernel::OntologyDef,
) -> crate::J {
    use aikoql_kernel::knowledge::evolution;
    let evo = evolution::classify(old, new);
    let level = evo
        .level
        .map(|l| format!("{l:?}").to_lowercase())
        .unwrap_or_else(|| "none".into());
    let changes: Vec<crate::J> = evo
        .changes
        .iter()
        .map(|c| {
            serde_json::json!({
                "section": c.section,
                "element": c.element,
                "kind": format!("{:?}", c.kind).to_lowercase(),
                "level": format!("{:?}", c.level).to_lowercase(),
                "fields": c.fields,
                "alias_removed": c.alias_removed,
            })
        })
        .collect();
    serde_json::json!({
        "level": level,
        "changes": changes,
        "migration_impact": migration_impact(old, new),
    })
}

fn decode_json_def(v: &crate::J) -> Result<aikoql_kernel::OntologyDef, String> {
    let map: aikoql_kernel::PropertyMap = v
        .as_object()
        .ok_or("definition must be a JSON object")?
        .iter()
        .map(|(k, val)| Ok((k.clone(), crate::helpers::json_to_value(val)?)))
        .collect::<Result<_, String>>()?;
    aikoql_kernel::OntologyDef::from_property_map(&map).map_err(|e| e.to_string())
}

fn def_to_json(def: &aikoql_kernel::OntologyDef) -> crate::J {
    crate::J::Object(
        def.to_property_map()
            .iter()
            .map(|(k, v)| (k.clone(), crate::helpers::value_to_json(v)))
            .collect(),
    )
}

fn diagnostics_json(def: &aikoql_kernel::OntologyDef) -> Vec<crate::J> {
    def.diagnostics()
        .iter()
        .map(|d| {
            serde_json::json!({
                "code": d.code(),
                "severity": d.severity().as_str(),
                "section": d.section(),
                "element": d.element(),
                "message": d.to_string(),
            })
        })
        .collect()
}

/// POST /api/v1/ontology/diff, MCP `ontology_diff` — read-only structural diff,
/// validation/compatibility diagnostics, dependents, and migration impact.
pub(crate) fn tool_ontology_diff(k: &Kernel, args: &crate::J) -> Result<crate::J, String> {
    crate::session::reject_empty_tenant(args)?;
    let tenant = args
        .get("tenant")
        .and_then(|t| t.as_str())
        .filter(|t| !t.is_empty());
    let mut reader = crate::session::subject_of(args);
    reader.tenant = tenant.map(str::to_string);
    let from_opt = opt_u64(args, "from_version")?;
    let to_opt = opt_u64(args, "to_version")?;
    let (base_version, base_koid, old_def, new_def) = match (from_opt, to_opt) {
        (Some(from_v), Some(to_v)) => {
            let (head, _) = crate::http::active_ontology_for(k, tenant)
                .ok_or("no active ontology in this scope")?;
            let hist = k
                .history(reader.clone(), &head.koid)
                .map_err(|e| e.to_string())?;
            let from_ko = hist
                .iter()
                .find(|(_, ko)| ko.version == from_v)
                .map(|(_, ko)| ko)
                .ok_or_else(|| format!("from_version {from_v}: version does not exist"))?;
            let to_ko = hist
                .iter()
                .find(|(_, ko)| ko.version == to_v)
                .map(|(_, ko)| ko)
                .ok_or_else(|| format!("to_version {to_v}: version does not exist"))?;
            (
                Some(from_v),
                Some(head.koid.to_hex()),
                aikoql_kernel::OntologyDef::from_property_map(&from_ko.properties)
                    .map_err(|e| e.to_string())?,
                aikoql_kernel::OntologyDef::from_property_map(&to_ko.properties)
                    .map_err(|e| e.to_string())?,
            )
        }
        (Some(_), None) | (None, Some(_)) => {
            return Err("both from_version and to_version are required".into());
        }
        (None, None) => {
            let raw = args
                .get("definition")
                .ok_or("provide either definition or from_version + to_version")?;
            let candidate = decode_json_def(raw)?;
            let active = crate::http::active_ontology_for(k, tenant);
            let (bv, bk, base_def) = match active {
                Some((ko, _)) => (
                    Some(ko.version),
                    Some(ko.koid.to_hex()),
                    aikoql_kernel::OntologyDef::from_property_map(&ko.properties)
                        .map_err(|e| e.to_string())?,
                ),
                None => (None, None, aikoql_kernel::OntologyDef::default()),
            };
            (bv, bk, base_def, candidate)
        }
    };
    let mut out = diff_json(&old_def, &new_def);
    let mut diags = diagnostics_json(&new_def);
    let source_diags = crate::sources::checks::check(k, &reader, tenant, &new_def)?;
    for d in &source_diags {
        diags.push(serde_json::json!({
            "code": d.code(),
            "severity": d.severity().as_str(),
            "section": d.section(),
            "element": d.element(),
            "message": d.to_string(),
        }));
    }
    let valid = !new_def
        .diagnostics()
        .iter()
        .chain(source_diags.iter())
        .any(|d| d.severity() == aikoql_kernel::knowledge::diagnostics::Severity::Error);
    let (deps, truncated) = dependents_of(k, &reader, tenant, &old_def, &new_def)?;
    out["base_version"] = serde_json::json!(base_version);
    out["base_koid"] = serde_json::json!(base_koid);
    out["valid"] = serde_json::json!(valid);
    out["diagnostics"] = serde_json::json!(diags);
    out["dependents"] = serde_json::json!(deps);
    out["dependents_truncated"] = serde_json::json!(truncated);
    Ok(out)
}

fn dependents_of(
    k: &Kernel,
    reader: &crate::Subject,
    tenant: Option<&str>,
    old: &aikoql_kernel::OntologyDef,
    new: &aikoql_kernel::OntologyDef,
) -> Result<(Vec<crate::J>, bool), String> {
    let evo = aikoql_kernel::knowledge::evolution::classify(old, new);
    let (deps, truncated) = dependents(k, reader, tenant, &evo.changes)?;
    let list = deps
        .into_iter()
        .map(|d| {
            serde_json::json!({
                "kind": d.kind,
                "koid": d.koid.to_hex(),
                "uses": d.uses,
            })
        })
        .collect();
    Ok((list, truncated))
}

/// POST /api/v1/ontology/edit, MCP `ontology_edit` — apply structured operations
/// to the active ontology (preview or publish with `expected_version` CAS).
pub(crate) fn tool_ontology_edit(k: &Kernel, args: &crate::J) -> Result<crate::J, String> {
    crate::session::reject_empty_tenant(args)?;
    use aikoql_kernel::knowledge::definitions::{DefinitionStatus, SemanticRef, TermDef};
    use aikoql_kernel::knowledge::ontology::{
        AssertDef, Cardinality, ClassDef, LinkDef, MappingEntry, PropertyDef, RelDef,
    };
    let ops = args
        .get("operations")
        .and_then(|v| v.as_array())
        .filter(|a| !a.is_empty() && a.len() <= 100)
        .ok_or("operations must be a list of 1-100 structured edit operations")?;
    let preview = args
        .get("preview")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let tenant = args
        .get("tenant")
        .and_then(|t| t.as_str())
        .filter(|t| !t.is_empty());
    let active = crate::http::active_ontology_for(k, tenant);
    let (base_version, base_def) = match &active {
        Some((ko, _)) => (
            Some(ko.version),
            aikoql_kernel::OntologyDef::from_property_map(&ko.properties)
                .map_err(|e| e.to_string())?,
        ),
        None => (
            None,
            aikoql_kernel::OntologyDef {
                namespace: tenant.unwrap_or("global").to_string(),
                version: "1".to_string(),
                ..Default::default()
            },
        ),
    };
    let mut def = base_def.clone();
    let req_str =
        |o: &serde_json::Map<String, crate::J>, key: &str, op: &str| -> Result<String, String> {
            o.get(key)
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string)
                .ok_or_else(|| format!("operation '{op}' missing string field '{key}'"))
        };
    let opt_str = |o: &serde_json::Map<String, crate::J>, key: &str| -> Option<String> {
        o.get(key).and_then(|v| v.as_str()).map(str::to_string)
    };
    for (idx, raw_op) in ops.iter().enumerate() {
        let o = raw_op
            .as_object()
            .ok_or_else(|| format!("operations[{idx}] must be an object"))?;
        let op = req_str(o, "op", &format!("operations[{idx}]"))?;
        match op.as_str() {
            "upsert_class" => {
                let name = req_str(o, "name", &op)?;
                let props: Vec<String> = o
                    .get("properties")
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                let entry = def.classes.entry(name.clone()).or_insert_with(|| ClassDef {
                    name: name.clone(),
                    ..Default::default()
                });
                if o.contains_key("parent") {
                    entry.parent = opt_str(o, "parent");
                }
                if o.contains_key("description") {
                    entry.description = opt_str(o, "description");
                }
                if o.contains_key("properties") {
                    entry.properties = props;
                }
                if o.contains_key("domain") {
                    entry.domain = opt_str(o, "domain");
                }
                if o.contains_key("classification") {
                    entry.classification = opt_str(o, "classification");
                }
                if o.contains_key("sensitivity") {
                    entry.sensitivity = opt_str(o, "sensitivity");
                }
            }
            "remove_class" => {
                let name = req_str(o, "name", &op)?;
                if def.classes.remove(&name).is_none() {
                    return Err(format!("class '{name}' not found"));
                }
            }
            "rename_class" => {
                let from = req_str(o, "from", &op)?;
                let to = req_str(o, "to", &op)?;
                let mut cls = def
                    .classes
                    .remove(&from)
                    .ok_or_else(|| format!("class '{from}' not found"))?;
                if def.classes.contains_key(&to) {
                    return Err(format!("target class '{to}' already exists"));
                }
                cls.name = to.clone();
                def.classes.insert(to.clone(), cls);
                for c in def.classes.values_mut() {
                    if c.parent.as_deref() == Some(from.as_str()) {
                        c.parent = Some(to.clone());
                    }
                }
                for m in &mut def.mappings {
                    if m.class == from {
                        m.class = to.clone();
                    }
                    for a in &mut m.asserts {
                        if a.class == from {
                            a.class = to.clone();
                        }
                    }
                }
                let old_rels: Vec<RelDef> = def.relationships.values().cloned().collect();
                def.relationships.clear();
                for mut r in old_rels {
                    if r.domain.as_deref() == Some(from.as_str()) {
                        r.domain = Some(to.clone());
                    }
                    if r.range.as_deref() == Some(from.as_str()) {
                        r.range = Some(to.clone());
                    }
                    let key = (r.name.clone(), r.domain.clone());
                    if def.relationships.contains_key(&key) {
                        return Err(format!(
                            "rename_class '{from}' -> '{to}' collides with existing relationship '{}'",
                            r.name
                        ));
                    }
                    def.insert_relationship(r);
                }
                let rewrite_ref = |sr: &mut SemanticRef| match sr {
                    SemanticRef::Class(c) if c == &from => *c = to.clone(),
                    SemanticRef::Property { class, .. } if class == &from => *class = to.clone(),
                    SemanticRef::Relationship {
                        domain: Some(d), ..
                    } if d == &from => *d = to.clone(),
                    _ => {}
                };
                fn rewrite_expr(
                    e: &mut aikoql_kernel::knowledge::metric::MetricExpr,
                    from: &str,
                    to: &str,
                ) {
                    use aikoql_kernel::knowledge::metric::MetricExpr;
                    match e {
                        MetricExpr::Property { class, .. } if class == from => {
                            *class = to.to_string()
                        }
                        MetricExpr::Arith { left, right, .. }
                        | MetricExpr::Compare { left, right, .. } => {
                            rewrite_expr(left, from, to);
                            rewrite_expr(right, from, to);
                        }
                        MetricExpr::And(items) | MetricExpr::Or(items) => {
                            for item in items {
                                rewrite_expr(item, from, to);
                            }
                        }
                        MetricExpr::Not(inner) => rewrite_expr(inner, from, to),
                        MetricExpr::If {
                            cond,
                            then,
                            otherwise,
                        } => {
                            rewrite_expr(cond, from, to);
                            rewrite_expr(then, from, to);
                            rewrite_expr(otherwise, from, to);
                        }
                        MetricExpr::Agg { arg, filter, .. } => {
                            rewrite_expr(arg, from, to);
                            if let Some(f) = filter {
                                rewrite_expr(f, from, to);
                            }
                        }
                        MetricExpr::Call { args, .. } => {
                            for a in args {
                                rewrite_expr(a, from, to);
                            }
                        }
                        _ => {}
                    }
                }
                for t in &mut def.terms {
                    rewrite_ref(&mut t.refers_to);
                }
                for d in &mut def.dimensions {
                    rewrite_ref(&mut d.property);
                    for lvl in &mut d.levels {
                        rewrite_ref(&mut lvl.property);
                    }
                }
                for cw in &mut def.crosswalks {
                    if cw.a.class == from {
                        cw.a.class = to.clone();
                    }
                    if cw.b.class == from {
                        cw.b.class = to.clone();
                    }
                }
                for r in &mut def.rules {
                    rewrite_ref(&mut r.applies_to);
                }
                for c in &mut def.constraints {
                    use aikoql_kernel::knowledge::definitions::ConstraintCheck;
                    match &mut c.check {
                        ConstraintCheck::AllowedValues { property, .. }
                        | ConstraintCheck::Required { property }
                        | ConstraintCheck::Range { property, .. } => rewrite_ref(property),
                        ConstraintCheck::Unique { class, .. }
                        | ConstraintCheck::RequiresMapping { class }
                            if class == &from =>
                        {
                            *class = to.clone();
                        }
                        ConstraintCheck::MaxCardinality { relationship, .. } => {
                            rewrite_ref(relationship)
                        }
                        _ => {}
                    }
                }
                for m in &mut def.metrics {
                    for g in &mut m.grain {
                        rewrite_ref(g);
                    }
                    rewrite_expr(&mut m.expression, &from, &to);
                    for f in &mut m.filters {
                        rewrite_expr(f, &from, &to);
                    }
                    if let Some(ts) = &mut m.time {
                        rewrite_ref(&mut ts.time);
                    }
                    if let Some(
                        aikoql_kernel::knowledge::definitions::Aggregation::SemiAdditive {
                            entity,
                            ..
                        },
                    ) = &mut m.aggregation
                    {
                        rewrite_ref(entity);
                    }
                }
                if o.get("keep_alias")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true)
                {
                    let base_id = format!("alias_{}", from.to_lowercase());
                    let mut alias_id = base_id.clone();
                    let mut n = 2u32;
                    while def.terms.iter().any(|t| t.id == alias_id) {
                        alias_id = format!("{base_id}_{n}");
                        n = n.saturating_add(1);
                    }
                    def.terms.push(TermDef {
                        id: alias_id,
                        label: from,
                        aliases: vec![],
                        description: None,
                        refers_to: SemanticRef::Class(to),
                        domain: None,
                        locale: None,
                        status: DefinitionStatus::Deprecated,
                        evidence_refs: vec![],
                    });
                }
            }
            "upsert_property" => {
                let name = req_str(o, "name", &op)?;
                let entry = def
                    .property_defs
                    .entry(name.clone())
                    .or_insert_with(|| PropertyDef {
                        name: name.clone(),
                        value_type: "Text".into(),
                        ..Default::default()
                    });
                if let Some(vt) = opt_str(o, "value_type").or_else(|| opt_str(o, "type")) {
                    entry.value_type = vt;
                }
                if let Some(b) = o.get("required").and_then(|v| v.as_bool()) {
                    entry.required = b;
                }
                if let Some(b) = o.get("nullable").and_then(|v| v.as_bool()) {
                    entry.nullable = b;
                }
                if o.contains_key("unit") {
                    entry.unit = opt_str(o, "unit");
                }
                if o.contains_key("currency") {
                    entry.currency = opt_str(o, "currency");
                }
                if o.contains_key("classification") {
                    entry.classification = opt_str(o, "classification");
                }
                if o.contains_key("sensitivity") {
                    entry.sensitivity = opt_str(o, "sensitivity");
                }
            }
            "remove_property" => {
                let name = req_str(o, "name", &op)?;
                if def.property_defs.remove(&name).is_none() {
                    return Err(format!("property '{name}' not found"));
                }
            }
            "upsert_mapping" => {
                let source = req_str(o, "source", &op)?;
                let physical_type = req_str(o, "physical_type", &op)?;
                let class = req_str(o, "class", &op)?;
                let pos = def
                    .mappings
                    .iter()
                    .position(|m| m.source == source && m.physical_type == physical_type);
                let m = match pos {
                    Some(i) => &mut def.mappings[i],
                    None => {
                        def.mappings.push(MappingEntry {
                            source: source.clone(),
                            physical_type: physical_type.clone(),
                            class: class.clone(),
                            ..Default::default()
                        });
                        def.mappings.last_mut().unwrap()
                    }
                };
                m.class = class;
                if let Some(pm) = o.get("property_map").and_then(|v| v.as_object()) {
                    m.property_map = pm
                        .iter()
                        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                        .collect();
                }
                if let Some(id) = o.get("identity").and_then(|v| v.as_array()) {
                    m.identity = id
                        .iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect();
                }
                if let Some(s) = opt_str(o, "storage") {
                    m.storage = s;
                }
                if o.contains_key("ttl_secs") {
                    m.ttl_secs = o.get("ttl_secs").and_then(|v| v.as_u64());
                }
                if o.contains_key("watermark") {
                    m.watermark = opt_str(o, "watermark");
                }
                if let Some(b) = o.get("allow_duplicates").and_then(|v| v.as_bool()) {
                    m.allow_duplicates = b;
                }
                if o.contains_key("domain") {
                    m.domain = opt_str(o, "domain");
                }
                if o.contains_key("classification") {
                    m.classification = opt_str(o, "classification");
                }
                if o.contains_key("sensitivity") {
                    m.sensitivity = opt_str(o, "sensitivity");
                }
                if o.contains_key("authority") {
                    m.authority = opt_str(o, "authority");
                }
            }
            "remove_mapping" => {
                let source = req_str(o, "source", &op)?;
                let physical_type = req_str(o, "physical_type", &op)?;
                let before = def.mappings.len();
                def.mappings
                    .retain(|m| !(m.source == source && m.physical_type == physical_type));
                if def.mappings.len() == before {
                    return Err(format!("mapping '{source}.{physical_type}' not found"));
                }
            }
            "set_identity" => {
                let source = req_str(o, "source", &op)?;
                let physical_type = req_str(o, "physical_type", &op)?;
                let cols: Vec<String> = match o.get("identity").and_then(|v| v.as_array()) {
                    Some(a) => a
                        .iter()
                        .map(|v| {
                            v.as_str()
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                                .ok_or_else(|| {
                                    "set_identity requires non-empty string entries in 'identity'"
                                        .to_string()
                                })
                        })
                        .collect::<Result<_, _>>()?,
                    None => return Err("set_identity requires array field 'identity'".into()),
                };
                let m = def
                    .mappings
                    .iter_mut()
                    .find(|m| m.source == source && m.physical_type == physical_type)
                    .ok_or_else(|| format!("mapping '{source}.{physical_type}' not found"))?;
                m.identity = cols;
            }
            "upsert_relationship" => {
                let name = req_str(o, "name", &op)?;
                let domain = opt_str(o, "domain");
                let range = opt_str(o, "range");
                let cardinality = match opt_str(o, "cardinality") {
                    None => None,
                    Some(c) => Some(
                        Cardinality::from_str(&c)
                            .ok_or_else(|| format!("invalid cardinality '{c}'"))?,
                    ),
                };
                let max_count = match o.get("max_count") {
                    None | Some(crate::J::Null) => None,
                    Some(v) => {
                        let n = v.as_u64().ok_or_else(|| {
                            "max_count must be a non-negative integer".to_string()
                        })?;
                        Some(
                            u32::try_from(n)
                                .map_err(|_| "max_count exceeds u32 maximum".to_string())?,
                        )
                    }
                };
                let dangling_policy = opt_str(o, "dangling_policy");
                let existing_extra = def
                    .relationships
                    .get(&(name.clone(), domain.clone()))
                    .map(|r| r.extra.clone())
                    .unwrap_or_default();
                def.insert_relationship(RelDef {
                    name,
                    domain,
                    range,
                    cardinality,
                    max_count,
                    dangling_policy,
                    extra: existing_extra,
                });
            }
            "remove_relationship" => {
                let name = req_str(o, "name", &op)?;
                let domain = opt_str(o, "domain");
                if def.relationships.remove(&(name.clone(), domain)).is_none() {
                    return Err(format!("relationship '{name}' not found"));
                }
            }
            "upsert_link" => {
                let source = req_str(o, "source", &op)?;
                let physical_type = req_str(o, "physical_type", &op)?;
                let name = req_str(o, "name", &op)?;
                let column = req_str(o, "column", &op)?;
                let target_source = req_str(o, "target_source", &op)?;
                let target_type = req_str(o, "target_type", &op)?;
                let target_column = req_str(o, "target_column", &op)?;
                let dangling_policy = opt_str(o, "dangling_policy");
                let m = def
                    .mappings
                    .iter_mut()
                    .find(|m| m.source == source && m.physical_type == physical_type)
                    .ok_or_else(|| format!("mapping '{source}.{physical_type}' not found"))?;
                let existing_extra = m
                    .links
                    .iter()
                    .find(|l| l.name == name)
                    .map(|l| l.extra.clone())
                    .unwrap_or_default();
                m.links.retain(|l| l.name != name);
                m.links.push(LinkDef {
                    name,
                    column,
                    target_source,
                    target_type,
                    target_column,
                    dangling_policy,
                    extra: existing_extra,
                });
            }
            "remove_link" => {
                let source = req_str(o, "source", &op)?;
                let physical_type = req_str(o, "physical_type", &op)?;
                let name = req_str(o, "name", &op)?;
                let m = def
                    .mappings
                    .iter_mut()
                    .find(|m| m.source == source && m.physical_type == physical_type)
                    .ok_or_else(|| format!("mapping '{source}.{physical_type}' not found"))?;
                m.links.retain(|l| l.name != name);
            }
            "upsert_assertion" => {
                let source = req_str(o, "source", &op)?;
                let physical_type = req_str(o, "physical_type", &op)?;
                let class = req_str(o, "class", &op)?;
                let key_column = req_str(o, "key_column", &op)?;
                let rank = match o.get("rank") {
                    None | Some(crate::J::Null) => AssertDef::DEFAULT_RANK,
                    Some(v) => {
                        let n = v
                            .as_u64()
                            .ok_or_else(|| "rank must be a non-negative integer".to_string())?;
                        u32::try_from(n).map_err(|_| "rank exceeds u32 maximum".to_string())?
                    }
                };
                let properties = o
                    .get("properties")
                    .and_then(|v| v.as_object())
                    .map(|p| {
                        p.iter()
                            .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                            .collect()
                    })
                    .unwrap_or_default();
                let m = def
                    .mappings
                    .iter_mut()
                    .find(|m| m.source == source && m.physical_type == physical_type)
                    .ok_or_else(|| format!("mapping '{source}.{physical_type}' not found"))?;
                let existing_extra = m
                    .asserts
                    .iter()
                    .find(|a| a.class == class)
                    .map(|a| a.extra.clone())
                    .unwrap_or_default();
                m.asserts.retain(|a| a.class != class);
                m.asserts.push(AssertDef {
                    class,
                    key_column,
                    properties,
                    rank,
                    extra: existing_extra,
                });
            }
            "remove_assertion" => {
                let source = req_str(o, "source", &op)?;
                let physical_type = req_str(o, "physical_type", &op)?;
                let class = req_str(o, "class", &op)?;
                let m = def
                    .mappings
                    .iter_mut()
                    .find(|m| m.source == source && m.physical_type == physical_type)
                    .ok_or_else(|| format!("mapping '{source}.{physical_type}' not found"))?;
                m.asserts.retain(|a| a.class != class);
            }
            "upsert_term" => {
                use aikoql_kernel::knowledge::definitions::TermAlias;
                let id = req_str(o, "id", &op)?;
                let label = req_str(o, "label", &op)?;
                let class = req_str(o, "class", &op)?;
                let status = match opt_str(o, "status").as_deref() {
                    None | Some("published") => DefinitionStatus::Published,
                    Some("certified") => DefinitionStatus::Certified,
                    Some("approved") => DefinitionStatus::Approved,
                    Some("review_required") => DefinitionStatus::ReviewRequired,
                    Some("draft") => DefinitionStatus::Draft,
                    Some("deprecated") => DefinitionStatus::Deprecated,
                    Some(other) => {
                        return Err(format!("invalid term status '{other}'"));
                    }
                };
                let aliases = match o.get("aliases") {
                    None | Some(crate::J::Null) => Vec::new(),
                    Some(crate::J::Array(arr)) => {
                        if arr.len() > 50 {
                            return Err("upsert_term allows at most 50 aliases per term".into());
                        }
                        let mut out = Vec::with_capacity(arr.len());
                        for item in arr {
                            let text = match item {
                                crate::J::String(s) => s.trim().to_string(),
                                crate::J::Object(m) => m
                                    .get("text")
                                    .and_then(|v| v.as_str())
                                    .map(|s| s.trim().to_string())
                                    .unwrap_or_default(),
                                _ => {
                                    return Err(
                                        "upsert_term aliases entries must be non-empty strings"
                                            .into(),
                                    );
                                }
                            };
                            if text.is_empty() {
                                return Err(
                                    "upsert_term aliases entries must be non-empty strings".into(),
                                );
                            }
                            out.push(TermAlias {
                                text,
                                locale: opt_str(o, "locale"),
                                preferred: false,
                                source: Some("ontology_edit".into()),
                            });
                        }
                        out
                    }
                    Some(_) => return Err("upsert_term field 'aliases' must be an array".into()),
                };
                let description = opt_str(o, "description");
                let domain = opt_str(o, "domain");
                let locale = opt_str(o, "locale");
                if let Some(existing) = def.terms.iter_mut().find(|t| t.id == id) {
                    existing.label = label;
                    existing.aliases = aliases;
                    existing.description = description;
                    existing.refers_to = SemanticRef::Class(class);
                    existing.domain = domain;
                    existing.locale = locale;
                    existing.status = status;
                } else {
                    def.terms.push(TermDef {
                        id,
                        label,
                        aliases,
                        description,
                        refers_to: SemanticRef::Class(class),
                        domain,
                        locale,
                        status,
                        evidence_refs: vec![],
                    });
                }
            }
            "remove_term" => {
                let id = req_str(o, "id", &op)?;
                let before = def.terms.len();
                def.terms.retain(|t| t.id != id);
                if def.terms.len() == before {
                    return Err(format!("term '{id}' not found"));
                }
            }
            other => return Err(format!("unknown ontology edit operation '{other}'")),
        }
    }

    let diff = diff_json(&base_def, &def);
    let mut diagnostics = diagnostics_json(&def);
    let mut reader = crate::session::subject_of(args);
    reader.tenant = tenant.map(str::to_string);
    let source_diags = crate::sources::checks::check(k, &reader, tenant, &def)?;
    for d in &source_diags {
        diagnostics.push(serde_json::json!({
            "code": d.code(),
            "severity": d.severity().as_str(),
            "section": d.section(),
            "element": d.element(),
            "message": d.to_string(),
        }));
    }
    let validate_err = def.validate().err().map(|e| e.to_string());
    if let Some(ref msg) = validate_err {
        diagnostics.push(serde_json::json!({
            "code": "ONT-VAL-001",
            "severity": "error",
            "section": "definition",
            "element": serde_json::Value::Null,
            "message": msg,
        }));
    }
    let valid = validate_err.is_none()
        && !source_diags
            .iter()
            .any(|d| d.severity() == aikoql_kernel::knowledge::diagnostics::Severity::Error);
    let (deps, deps_truncated) = dependents_of(k, &reader, tenant, &base_def, &def)?;
    if preview {
        return Ok(serde_json::json!({
            "preview": true,
            "base_version": base_version,
            "valid": valid,
            "definition": def_to_json(&def),
            "diff": diff,
            "diagnostics": diagnostics,
            "dependents": deps,
            "dependents_truncated": deps_truncated,
        }));
    }
    if let Err(e) = def.validate() {
        return Err(e.to_string());
    }
    let mut save_args = serde_json::json!({
        "definition": def_to_json(&def),
    });
    for key in [
        "subject",
        "roles",
        "tenant",
        "expected_version",
        "expected_active_version",
        "expected_active_koid",
        "rationale",
    ] {
        if let Some(v) = args.get(key) {
            save_args[key] = v.clone();
        }
    }
    let mut saved = crate::tools::tool_save_ontology(k, &save_args)?;
    saved["diff"] = diff;
    Ok(saved)
}

#[cfg(test)]
mod real_world;

#[cfg(test)]
mod pr16_review_tests {
    use super::{tool_review_proposal, tool_review_run};
    use crate::sources::proposals::tool_sources_proposals;
    use crate::sources::service::tool_sources_discover;
    use crate::sources::testkit::{conn, kernel, make, sqlite_source, tmp_db};
    use crate::sources::with_test_sources;
    use serde_json::json;

    #[test]
    fn first_manual_edit_rejects_a_stale_discovered_head() {
        use crate::tools::{tool_discover_ontology, tool_save_ontology};
        use crate::{Metadata, RememberRequest, Subject};
        let k = kernel();
        k.remember(RememberRequest::create(
            Subject::with_roles("admin", &["admin"]),
            Metadata {
                type_name: "Widget".into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
        ))
        .unwrap();
        let _discovered =
            tool_discover_ontology(&k, &json!({"subject":"admin","roles":["admin"]})).unwrap();
        let active = crate::http::active_ontology_for(&k, None).unwrap().0;
        let definition = json!({"namespace":"ns","version":"1","classes":[{"name":"Widget"}],"relationships":[],"mappings":[]});
        let stale = tool_save_ontology(
            &k,
            &json!({
                "subject":"admin","roles":["admin"], "definition": definition,
                "expected_active_koid": active.koid.to_hex(),
                "expected_active_version": active.version + 1
            }),
        );
        assert!(
            stale.is_err(),
            "a stale discovered head must not be overwritten: {stale:?}"
        );
        let accepted = tool_save_ontology(
            &k,
            &json!({
                "subject":"admin","roles":["admin"], "definition": definition,
                "expected_active_koid": active.koid.to_hex(),
                "expected_active_version": active.version
            }),
        );
        assert!(
            accepted.is_ok(),
            "the matching discovered head can be edited: {accepted:?}"
        );
    }

    #[test]
    fn run_detail_is_bounded_and_review_requires_the_displayed_versions() {
        let db = tmp_db("pr16-review");
        make(
            &db,
            "CREATE TABLE Customers (id INTEGER PRIMARY KEY, name TEXT);",
        );
        let _serial = crate::http::ontology_serial();
        with_test_sources(
            vec![sqlite_source("crm", None)],
            vec![("crm".into(), conn(&db))],
            || {
                let k = kernel();
                tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
                let created = tool_sources_proposals(
                    &k,
                    &json!({"sources": ["crm"], "subject": "admin", "roles": ["admin"]}),
                    "x",
                )
                .unwrap();
                let run = created["run"].as_str().unwrap();
                let page = tool_review_run(
                    &k,
                    &json!({"run": run, "subject": "admin", "roles": ["admin"], "limit": 1}),
                )
                .unwrap();
                assert_eq!(page["proposals"].as_array().unwrap().len(), 1);
                assert!(page["total"].as_u64().unwrap() >= 1);
                let proposal = page["proposals"][0]["koid"].as_str().unwrap();
                let detail = tool_review_run(&k, &json!({"run": run, "proposal": proposal, "subject": "admin", "roles": ["admin"]})).unwrap();
                assert_eq!(detail["proposal"]["koid"], proposal);
                assert!(detail["proposal"]["version"].as_u64().is_some());
                assert!(detail["evidence_total"].as_u64().unwrap() > 0);
                let evidence = detail["evidence"][0]["koid"].as_str().unwrap();
                let evidence_version = detail["evidence"][0]["version"].as_u64().unwrap();
                let mut pins = serde_json::Map::new();
                pins.insert(evidence.to_string(), json!(evidence_version));
                let mut stale_pins = pins.clone();
                stale_pins.insert(evidence.to_string(), json!(evidence_version + 1));
                let bad = tool_review_run(
                    &k,
                    &json!({"run": run, "proposal": run, "subject": "admin", "roles": ["admin"]}),
                );
                assert!(bad.is_err(), "a forged run member must be refused");
                let wrong_scope = tool_review_run(
                    &k,
                    &json!({"run": run, "tenant": "other", "subject": "admin", "roles": ["admin"]}),
                );
                assert_eq!(wrong_scope.unwrap_err(), "review run not found");
                let wrong = tool_review_proposal(
                    &k,
                    &json!({
                        "proposal": proposal, "kind": "approve", "subject": "admin", "roles": ["admin"],
                        "expected_target_version": 9999
                    }),
                );
                assert!(
                    wrong.is_err(),
                    "stale displayed proposal must not be approved"
                );
                let wrong_evidence = tool_review_proposal(
                    &k,
                    &json!({
                        "proposal": proposal, "kind": "approve", "subject": "admin", "roles": ["admin"],
                        "expected_target_version": detail["proposal"]["version"],
                        "evidence": [evidence],
                        "expected_evidence_versions": stale_pins
                    }),
                );
                assert!(
                    wrong_evidence.is_err(),
                    "stale displayed evidence must not be approved"
                );
                let exact = detail["proposal"]["version"].as_u64().unwrap();
                let approved = tool_review_proposal(
                    &k,
                    &json!({
                        "proposal": proposal, "kind": "approve", "subject": "admin", "roles": ["admin"],
                        "expected_target_version": exact, "evidence": [evidence],
                        "expected_evidence_versions": pins
                    }),
                );
                assert_eq!(approved.unwrap()["state"], "approved");
                assert!(tool_review_run(
                    &k,
                    &json!({"run": run, "subject": "admin", "roles": ["admin"], "limit": 101})
                )
                .is_err());
                make(&db, "CREATE TABLE Orders (id INTEGER PRIMARY KEY);");
                tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
                let later = tool_sources_proposals(
                    &k,
                    &json!({"sources": ["crm"], "subject": "admin", "roles": ["admin"]}),
                    "x",
                )
                .unwrap();
                let later_run = later["run"].as_str().unwrap();
                assert_ne!(later_run, run);
                let reused = tool_review_run(
                    &k,
                    &json!({"run": later_run, "subject": "admin", "roles": ["admin"], "limit": 100}),
                );
                assert!(reused.is_ok(), "a later run must still show proposals it shares with an earlier run: {reused:?}");
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use crate::sources::testkit::kernel;
    use crate::tools::{tool_deploy_trigger, tool_deploy_view, tool_save_ontology};
    use crate::{Kernel, Value, KOID};
    use serde_json::json;

    fn admin(tenant: Option<&str>) -> serde_json::Value {
        let mut a = json!({"subject": "admin", "roles": ["admin"]});
        if let Some(t) = tenant {
            a["tenant"] = json!(t);
        }
        a
    }

    fn with(base: &serde_json::Value, extra: serde_json::Value) -> serde_json::Value {
        let mut a = base.clone();
        for (k, v) in extra.as_object().unwrap() {
            a[k] = v.clone();
        }
        a
    }

    fn view(k: &Kernel, tenant: Option<&str>, name: &str, query: &str) -> String {
        tool_deploy_view(
            k,
            &with(&admin(tenant), json!({"name": name, "query": query})),
        )
        .unwrap()["koid"]
            .as_str()
            .unwrap()
            .to_string()
    }

    fn save(
        k: &Kernel,
        tenant: Option<&str>,
        classes: &[&str],
        expected: Option<u64>,
    ) -> serde_json::Value {
        let classes: Vec<_> = classes.iter().map(|c| json!({"name": c})).collect();
        let mut a = with(
            &admin(tenant),
            json!({"definition": {"namespace": "shop", "version": "1", "classes": classes}}),
        );
        if let Some(v) = expected {
            a["expected_version"] = json!(v);
        }
        tool_save_ontology(k, &a).unwrap()
    }

    /// `(kind, koid, uses)` of every dependent in the impact report `out` names.
    fn reported(k: &Kernel, out: &serde_json::Value) -> (Vec<(String, String, Vec<String>)>, bool) {
        let id = KOID::from_hex(out["impact"].as_str().unwrap()).unwrap();
        let ko = k
            .get(crate::Subject::with_roles("admin", &["admin"]), &id)
            .unwrap();
        let Some(Value::List(deps)) = ko.properties.get("dependents") else {
            panic!("dependents")
        };
        let text = |v: Option<&Value>| match v {
            Some(Value::Text(t)) => t.clone(),
            other => panic!("{other:?}"),
        };
        let deps = deps
            .iter()
            .map(|d| {
                let Value::Map(m) = d else {
                    panic!("a dependent")
                };
                let Some(Value::List(uses)) = m.get("uses") else {
                    panic!("uses")
                };
                (
                    text(m.get("kind")),
                    text(m.get("koid")),
                    uses.iter().map(|u| text(Some(u))).collect(),
                )
            })
            .collect();
        let cut = matches!(
            ko.properties.get("dependents_truncated"),
            Some(Value::Bool(true))
        );
        (deps, cut)
    }

    /// A save over a version this build cannot read cannot tell what it changes: its impact report
    /// says the dependents are unknown, never that nothing depends on it.
    #[test]
    fn a_save_over_an_unreadable_version_reports_its_dependents_unknown() {
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        view(&k, None, "big_customers", "MATCH Customer RETURN *");
        // the scope's ontology, as a restore left it: one this build cannot read
        let raw = k
            .clone_handle()
            .with_ungoverned_ontology_writes(true)
            .with_unvalidated_ontology_writes(true);
        let stored = crate::tools::tool_remember(
            &raw,
            &json!({
                "subject": "admin", "roles": ["admin"], "type_name": "Ontology",
                "properties": {"namespace": "shop", "version": "1",
                               "classes": ["CANARY-5d1e"]},
            }),
        )
        .expect("stored as it is");
        drop(raw);
        let v = stored["version"].as_u64().unwrap();
        let out = save(&k, None, &["Order"], Some(v));
        let (deps, unknown) = reported(&k, &out);
        assert!(
            unknown,
            "the dependents of a change from an unreadable version were reported as known: {deps:?}"
        );
    }

    /// A view and a trigger that use a removed class are named in the impact report; a view that
    /// does not, or that only mentions the name inside a string, is not.
    #[test]
    fn the_impact_names_what_a_change_breaks() {
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        let first = save(&k, None, &["Customer", "Order"], None);
        let uses = view(&k, None, "big_customers", "MATCH Customer RETURN *");
        let unrelated = view(&k, None, "orders", "MATCH Order RETURN *");
        let quoted = view(
            &k,
            None,
            "quoted",
            "MATCH Order WHERE note = \"Customer\" RETURN *",
        );
        let program = view(&k, None, "program", "MATCH Order RETURN *");
        let trigger = tool_deploy_trigger(
            &k,
            &with(
                &admin(None),
                json!({"name": "on_customer", "event_kind": "created", "type_filter": "Customer", "program_koid": program}),
            ),
        )
        .unwrap()["koid"]
            .as_str()
            .unwrap()
            .to_string();
        let next = save(&k, None, &["Order"], first["version"].as_u64());
        let (deps, cut) = reported(&k, &next);
        assert!(!cut);
        let mut named: Vec<_> = deps
            .iter()
            .map(|(kind, koid, _)| (kind.clone(), koid.clone()))
            .collect();
        named.sort();
        let mut want = vec![("trigger".to_string(), trigger), ("view".to_string(), uses)];
        want.sort();
        assert_eq!(named, want, "{deps:?}");
        assert!(
            deps.iter()
                .all(|(_, _, u)| u == &vec!["classes/Customer".to_string()]),
            "{deps:?}"
        );
        assert!(!deps
            .iter()
            .any(|(_, koid, _)| *koid == unrelated || *koid == quoted));
        let impact = KOID::from_hex(next["impact"].as_str().unwrap()).unwrap();
        let ko = k
            .get(crate::Subject::with_roles("admin", &["admin"]), &impact)
            .unwrap();
        assert!(
            matches!(ko.properties.get("diagnostics"), Some(Value::List(c)) if c.contains(&Value::Text("ONT-COMPAT-003".into()))),
            "a broken dependent is reported"
        );
    }

    /// Rediscovery reports what its change breaks too: a class gone from the store takes it out of
    /// the discovered ontology, and the view that reads it is named in the impact report.
    #[test]
    fn a_rediscovery_names_what_it_breaks() {
        use crate::tools::tool_discover_ontology;
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        let root = crate::Subject::with_roles("admin", &["admin"]);
        let store = |ty: &str| {
            let mut r = crate::RememberRequest::create(
                root.clone(),
                crate::Metadata {
                    type_name: ty.into(),
                    tenant: None,
                    schema_version: 1,
                    tags: vec![],
                },
            );
            r.properties
                .insert("name".into(), Value::Text(format!("a {ty}")));
            k.remember(r).unwrap().koid
        };
        let customer = store("Customer");
        store("Order");
        let first = tool_discover_ontology(&k, &admin(None)).unwrap();
        assert_eq!(first["saved"], true, "{first}");
        let uses = view(&k, None, "big_customers", "MATCH Customer RETURN *");
        k.forget(
            root.clone(),
            &customer,
            crate::ForgetMode::Tombstone,
            None,
            None,
        )
        .unwrap();
        let next = tool_discover_ontology(&k, &admin(None)).unwrap();
        assert_eq!(next["changed"], true, "{next}");
        let (deps, _) = reported(&k, &next);
        assert_eq!(
            deps,
            vec![(
                "view".to_string(),
                uses,
                // the class and the native mapping discovery wrote for it both went
                vec![
                    "classes/Customer".to_string(),
                    "mappings/native as Customer".to_string()
                ]
            )],
        );
    }

    /// A rename of a mapped class keeps the old name resolving through a term, so it is not
    /// breaking; the view that reads the old name is still named, for its owner to move to the new
    /// one. A class no source is mapped to stores its objects under its own name, so renaming it
    /// breaks its readers.
    #[test]
    fn a_rename_still_names_the_readers_of_the_old_name() {
        let _serial = crate::http::ontology_serial();
        for (mapped, want) in [(true, "1."), (false, "2.")] {
            let k = kernel();
            let def = |class: &str, terms: serde_json::Value| {
                let mappings = if mapped {
                    json!([{"source": "kernel", "physical_type": "crm_customers", "class": class}])
                } else {
                    json!([])
                };
                json!({"namespace": "shop", "version": "1",
                       "classes": [{"name": class}, {"name": "Order"}],
                       "terms": terms, "mappings": mappings})
            };
            let first = tool_save_ontology(
                &k,
                &with(
                    &admin(None),
                    json!({"definition": def("Customer", json!([]))}),
                ),
            )
            .unwrap();
            let uses = view(&k, None, "big_customers", "MATCH Customer RETURN *");
            let a = with(
                &admin(None),
                json!({"expected_version": first["version"], "definition": def("Client", json!([
                    {"id": "customer", "label": "Customer",
                     "refers_to": {"kind": "class", "class": "Client"}, "status": "deprecated"}]))}),
            );
            let next = tool_save_ontology(&k, &a).unwrap();
            assert!(
                next["semantic_version"]
                    .as_str()
                    .is_some_and(|v| v.starts_with(want)),
                "mapped {mapped}: {next}"
            );
            let (deps, _) = reported(&k, &next);
            assert!(
                deps.iter()
                    .any(|(kind, koid, _)| kind == "view" && *koid == uses),
                "mapped {mapped}: {deps:?}"
            );
        }
    }

    /// A tenant's impact report never names another tenant's views.
    #[test]
    fn the_impact_never_names_another_tenants_views() {
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        let first = save(&k, Some("acme"), &["Customer", "Order"], None);
        let own = view(&k, Some("acme"), "mine", "MATCH Customer RETURN *");
        let other = view(&k, Some("globex"), "theirs", "MATCH Customer RETURN *");
        let next = save(&k, Some("acme"), &["Order"], first["version"].as_u64());
        let (deps, _) = reported(&k, &next);
        let koids: Vec<_> = deps.iter().map(|(_, koid, _)| koid.clone()).collect();
        assert!(koids.contains(&own), "{deps:?}");
        assert!(!koids.contains(&other), "another tenant's view: {deps:?}");
    }

    /// Seeded fuzz: any text, JSON or not, with quotes, comments and any characters, is read without
    /// a panic, and never reports a word that only appears inside a string.
    #[test]
    fn the_word_reader_takes_any_text() {
        let alphabet: Vec<char> = "ab Zq_\"'{}[]:,-/*#\n\\é😀0".chars().collect();
        // a seeded linear congruential generator: the same rounds every run
        let mut state: u64 = 0x0060_7e44;
        let mut next = |n: usize| {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) as usize % n
        };
        for round in 0..3000 {
            let len = next(200);
            let text: String = (0..len).map(|_| alphabet[next(alphabet.len())]).collect();
            let mut out = std::collections::BTreeSet::new();
            super::words(&text, &mut out);
            let quoted = format!("MATCH a WHERE b = \"zqhidden{round}\" RETURN *");
            let mut out = std::collections::BTreeSet::new();
            super::words(&quoted, &mut out);
            assert!(
                !out.iter().any(|w| w.starts_with("zqhidden")),
                "round {round}: {out:?}"
            );
        }
    }

    /// The list is bounded, and the report says it was cut.
    #[test]
    fn the_dependents_list_is_bounded() {
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        let first = save(&k, None, &["Customer", "Order"], None);
        for i in 0..=super::MAX_DEPENDENTS {
            view(&k, None, &format!("v{i}"), "MATCH Customer RETURN *");
        }
        let next = save(&k, None, &["Order"], first["version"].as_u64());
        let (deps, cut) = reported(&k, &next);
        assert_eq!(deps.len(), super::MAX_DEPENDENTS);
        assert!(cut);
    }

    /// A field longer than the scan reads may use a changed element past the cut: the report
    /// says the list may be incomplete, and history says how uses are found.
    #[test]
    fn a_text_read_only_in_part_marks_the_list_incomplete() {
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        let first = save(&k, None, &["Customer", "Order"], None);
        let long = format!("MATCH {}Customer RETURN *", " ".repeat(super::MAX_TEXT));
        view(&k, None, "long", &long);
        let next = save(&k, None, &["Order"], first["version"].as_u64());
        let (deps, cut) = reported(&k, &next);
        assert!(deps.is_empty(), "{deps:?}");
        assert!(cut, "the long view was read only in part");
        let h = super::tool_ontology_history(&k, &admin(None)).unwrap();
        let im = &h["versions"][0]["impact"];
        assert_eq!(im["dependents_found_by"], "name", "{h}");
    }

    /// Every stored version of `koids`, as it reads back: what no later operation may change.
    type Versions = Vec<(String, u64, u64, crate::PropertyMap, crate::Metadata)>;

    fn versions(k: &Kernel, koids: &[KOID]) -> Versions {
        let admin = crate::Subject::with_roles("admin", &["admin"]);
        let mut out = Vec::new();
        for koid in koids {
            for (ts, ko) in k.history(admin.clone(), koid).unwrap() {
                let at = k
                    .get_at(admin.clone(), koid, ts)
                    .expect("readable at its time");
                assert_eq!(at.properties, ko.properties, "get_at and history agree");
                out.push((koid.to_hex(), ts, ko.version, ko.properties, ko.metadata));
            }
        }
        out
    }

    /// A published version, its impact report and its decision read back the same after every
    /// other write path is tried on them, after purge, compaction and a checkpoint, after a later
    /// publication and after a restart.
    #[test]
    fn published_version_never_mutates() {
        use aikoql_kernel::{
            Evidence, EvidenceMethod, ForgetMode, LifecycleState, MergeRequest, Origin,
            SupersedeRequest,
        };
        let _serial = crate::http::ontology_serial();
        let db = std::env::temp_dir().join(format!("aikoql-gov-immutable-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&db);
        let open = || {
            let engine = std::sync::Arc::new(
                aikoql_storage_v2::AikoqlStorageEngineV2::open(&db).expect("open store"),
            );
            let k = Kernel::open(engine.clone(), std::sync::Arc::new(crate::SystemClock), 0)
                .expect("open kernel");
            (k, engine)
        };
        let (k, engine) = open();
        let mut out = save(&k, None, &["A"], None);
        let koid = KOID::from_hex(out["koid"].as_str().unwrap()).unwrap();
        let mut records = vec![koid];
        for classes in [vec!["A", "B"], vec!["A", "B", "C"], vec!["A", "C"]] {
            records.push(KOID::from_hex(out["impact"].as_str().unwrap()).unwrap());
            records.push(KOID::from_hex(out["decision"].as_str().unwrap()).unwrap());
            out = save(&k, None, &classes, out["version"].as_u64());
        }
        let before = versions(&k, &records);
        assert_eq!(before.iter().filter(|v| v.0 == koid.to_hex()).count(), 4);

        let admin = crate::Subject::with_roles("admin", &["admin"]);
        let ev = || Evidence::new("doc/review.md", EvidenceMethod::DocExtraction);
        for target in &records {
            let head = k.get(admin.clone(), target).unwrap();
            let mut r = aikoql_kernel::RememberRequest::update(
                admin.clone(),
                *target,
                head.metadata.clone(),
            );
            r.properties = head.properties.clone();
            r.properties
                .insert("namespace".into(), Value::Text("changed".into()));
            r.expected_version = Some(head.version);
            let attempts: Vec<(&str, Result<(), String>)> = vec![
                (
                    "remember",
                    k.remember(r.clone()).map(drop).map_err(|e| e.to_string()),
                ),
                (
                    "transact",
                    k.transact(vec![aikoql_kernel::TransactionOp::new(admin.clone(), r)])
                        .map(drop)
                        .map_err(|e| e.to_string()),
                ),
                (
                    "tombstone",
                    k.forget(admin.clone(), target, ForgetMode::Tombstone, None, None)
                        .map(drop)
                        .map_err(|e| e.to_string()),
                ),
                (
                    "erase",
                    k.forget(admin.clone(), target, ForgetMode::Erase, None, None)
                        .map(drop)
                        .map_err(|e| e.to_string()),
                ),
                (
                    "erase_many",
                    k.erase_many(admin.clone(), &[*target])
                        .pop()
                        .unwrap()
                        .1
                        .map(drop)
                        .map_err(|e| e.to_string()),
                ),
                ("supersede", {
                    let mut sup = SupersedeRequest::new(
                        admin.clone(),
                        *target,
                        head.metadata.type_name.clone(),
                    );
                    sup.properties = head.properties.clone();
                    sup.evidence = vec![ev()];
                    k.supersede(sup).map(drop).map_err(|e| e.to_string())
                }),
                ("merge", {
                    let mut m = MergeRequest::new(
                        admin.clone(),
                        head.metadata.type_name.clone(),
                        records[..2].to_vec(),
                    );
                    m.properties = Some(head.properties.clone());
                    m.evidence = vec![ev()];
                    k.merge(m).map(drop).map_err(|e| e.to_string())
                }),
                (
                    "evolve",
                    k.evolve(
                        admin.clone(),
                        target,
                        LifecycleState::Active,
                        Origin::System,
                        None,
                        None,
                    )
                    .map(drop)
                    .map_err(|e| e.to_string()),
                ),
            ];
            for (what, r) in attempts {
                assert!(
                    r.is_err(),
                    "{what} on {} went through",
                    head.metadata.type_name
                );
            }
        }
        use aikoql_storage_v2::engine::StorageAdminApi;
        engine.storage_purge().expect("purge");
        engine.storage_compact().expect("compact");
        engine.storage_checkpoint().expect("checkpoint");
        assert_eq!(
            versions(&k, &records),
            before,
            "a write path or compaction changed history"
        );

        let later = save(&k, None, &["A"], out["version"].as_u64());
        assert_eq!(later["semantic_version"], "3.0.0", "{later}");
        let mut after = versions(&k, &records);
        after.retain(|v| !(v.0 == koid.to_hex() && v.2 == 5));
        assert_eq!(
            after, before,
            "a later publication changed an earlier version"
        );

        drop(k);
        drop(engine);
        let (k, _engine) = open();
        let mut reopened = versions(&k, &records);
        reopened.retain(|v| !(v.0 == koid.to_hex() && v.2 == 5));
        assert_eq!(reopened, before, "history changed across a restart");
        drop(k);
        let _ = std::fs::remove_dir_all(&db);
    }

    fn classes_of(k: &Kernel, koid: &str) -> Vec<String> {
        let ko = k
            .get(
                crate::Subject::with_roles("admin", &["admin"]),
                &KOID::from_hex(koid).unwrap(),
            )
            .unwrap();
        let def = aikoql_kernel::OntologyDef::from_property_map(&ko.properties).unwrap();
        def.classes.keys().cloned().collect()
    }

    /// A rollback is a new version holding an earlier version's content, with its own semantic
    /// version, impact report and decision; every earlier version stays as it was.
    #[test]
    fn rollback_is_new_version() {
        use super::tool_rollback_ontology;
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        let v1 = save(&k, None, &["A"], None);
        let v2 = save(&k, None, &["A", "B"], v1["version"].as_u64());
        let v3 = save(&k, None, &["A", "B", "C"], v2["version"].as_u64());
        assert_eq!(v3["semantic_version"], "1.2.0");
        let koid = v1["koid"].as_str().unwrap().to_string();
        let ids = |o: &serde_json::Value| KOID::from_hex(o["impact"].as_str().unwrap()).unwrap();
        let records = [KOID::from_hex(&koid).unwrap(), ids(&v1), ids(&v2), ids(&v3)];
        let before = versions(&k, &records);

        let refused = |a: serde_json::Value, what: &str| {
            let e = tool_rollback_ontology(&k, &with(&admin(None), a)).expect_err(what);
            assert!(!e.is_empty(), "{what}");
        };
        refused(json!({"to_version": 1}), "names no expected version");
        refused(
            json!({"to_version": 1, "expected_version": 2}),
            "a stale head",
        );
        refused(
            json!({"to_version": 9, "expected_version": 3}),
            "a version that does not exist",
        );
        refused(
            json!({"to_version": 3, "expected_version": 3}),
            "the head itself",
        );
        assert_eq!(versions(&k, &records), before, "a refused rollback wrote");

        let out = tool_rollback_ontology(
            &k,
            &with(
                &admin(None),
                json!({"to_version": 1, "expected_version": 3, "rationale": "B and C were wrong"}),
            ),
        )
        .unwrap();
        assert_eq!(out["koid"], koid.as_str());
        assert_eq!(out["version"], 4, "{out}");
        assert_eq!(
            out["semantic_version"], "2.0.0",
            "removing B and C is major: {out}"
        );
        assert_eq!(classes_of(&k, &koid), vec!["A".to_string()]);
        let admin_s = crate::Subject::with_roles("admin", &["admin"]);
        let impact = k.get(admin_s.clone(), &ids(&out)).unwrap();
        assert_eq!(
            impact.properties.get("rolled_back_from"),
            Some(&Value::Int(1))
        );
        let decision = k
            .get(
                admin_s,
                &KOID::from_hex(out["decision"].as_str().unwrap()).unwrap(),
            )
            .unwrap();
        assert_eq!(
            decision.properties.get("kind"),
            Some(&Value::Text("rollback".into()))
        );
        assert_eq!(
            decision.properties.get("rationale"),
            Some(&Value::Text("B and C were wrong".into()))
        );
        let mut after = versions(&k, &records);
        after.retain(|v| !(v.0 == koid && v.2 == 4));
        assert_eq!(after, before, "a rollback changed history");
    }

    /// A rollback reaches only the caller's own tenant's ontology.
    #[test]
    fn a_rollback_stays_in_its_tenant() {
        use super::tool_rollback_ontology;
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        let v1 = save(&k, Some("acme"), &["A"], None);
        let _v2 = save(&k, Some("acme"), &["A", "B"], v1["version"].as_u64());
        let e = tool_rollback_ontology(
            &k,
            &with(
                &admin(Some("globex")),
                json!({"to_version": 1, "expected_version": 2}),
            ),
        )
        .expect_err("globex has no ontology to roll back");
        assert!(!e.contains(v1["koid"].as_str().unwrap()), "{e}");
        assert_eq!(classes_of(&k, v1["koid"].as_str().unwrap()), vec!["A", "B"]);
    }

    fn as_who(name: &str, roles: &[&str], tenant: Option<&str>) -> serde_json::Value {
        let mut a = json!({"subject": name, "roles": roles});
        if let Some(t) = tenant {
            a["tenant"] = json!(t);
        }
        a
    }

    /// History lists the scope's versions newest first, each with the impact report and the
    /// decision that published it, in pages; one version also carries its definition.
    #[test]
    fn history_names_each_version_with_its_impact_and_decision() {
        use super::{tool_ontology_history, tool_rollback_ontology};
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        let v1 = save(&k, Some("acme"), &["A"], None);
        let v2 = save(&k, Some("acme"), &["A", "B"], v1["version"].as_u64());
        let v3 = tool_rollback_ontology(
            &k,
            &with(
                &admin(Some("acme")),
                json!({"to_version": 1, "expected_version": 2, "rationale": "B was wrong"}),
            ),
        )
        .unwrap();
        let h = tool_ontology_history(&k, &admin(Some("acme"))).unwrap();
        assert_eq!(h["koid"], v1["koid"], "{h}");
        let versions = h["versions"].as_array().unwrap();
        let numbers: Vec<_> = versions.iter().map(|v| v["version"].clone()).collect();
        assert_eq!(numbers, vec![json!(3), json!(2), json!(1)], "{h}");
        assert_eq!(h["more"], false);
        let (newest, middle, first) = (&versions[0], &versions[1], &versions[2]);
        assert_eq!(newest["semantic_version"], v3["semantic_version"]);
        assert_eq!(newest["impact"]["koid"], v3["impact"]);
        assert_eq!(newest["impact"]["level"], "major");
        assert_eq!(newest["impact"]["rolled_back_from"], 1);
        assert_eq!(newest["decision"]["koid"], v3["decision"]);
        assert_eq!(newest["decision"]["kind"], "rollback");
        assert_eq!(newest["decision"]["rationale"], "B was wrong");
        assert_eq!(newest["decision"]["actor"], "admin");
        assert_eq!(middle["impact"]["koid"], v2["impact"]);
        assert_eq!(middle["impact"]["level"], "minor");
        assert_eq!(
            middle["impact"]["changes"],
            json!([{"section": "classes", "element": "B", "kind": "added", "level": "minor", "fields": []}]),
            "{middle}"
        );
        assert_eq!(first["impact"]["level"], "initial");
        assert_eq!(first["decision"]["kind"], "publish");
        assert!(
            versions.iter().all(|v| v.get("definition").is_none()),
            "a page carries no definitions"
        );
        // pages: the newest `limit`, then those before a version
        let page =
            tool_ontology_history(&k, &with(&admin(Some("acme")), json!({"limit": 1}))).unwrap();
        assert_eq!(page["versions"].as_array().unwrap().len(), 1);
        assert_eq!(page["versions"][0]["version"], 3);
        assert_eq!(page["more"], true);
        let page =
            tool_ontology_history(&k, &with(&admin(Some("acme")), json!({"before": 3}))).unwrap();
        let numbers: Vec<_> = page["versions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["version"].clone())
            .collect();
        assert_eq!(numbers, vec![json!(2), json!(1)]);
        // one version, with its definition
        let one =
            tool_ontology_history(&k, &with(&admin(Some("acme")), json!({"version": 2}))).unwrap();
        assert_eq!(one["versions"].as_array().unwrap().len(), 1);
        let classes: Vec<_> = one["versions"][0]["definition"]["classes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].clone())
            .collect();
        assert_eq!(classes, vec![json!("A"), json!("B")]);
        // bad pages are refused
        for bad in [
            json!({"limit": 0}),
            json!({"limit": 1001}),
            json!({"limit": "ten"}),
            json!({"before": 0}),
            json!({"version": 9}),
        ] {
            assert!(
                tool_ontology_history(&k, &with(&admin(Some("acme")), bad.clone())).is_err(),
                "{bad}"
            );
        }
        // AIKOQL-008: a scope with no ontology has an empty history, not an error, and is told
        // nothing of acme's
        let h = tool_ontology_history(&k, &admin(Some("globex"))).expect("an empty history");
        assert_eq!(h, json!({"koid": null, "versions": [], "more": false}));
        // one version of an empty history is still not found; bad pages are still refused
        for bad in [
            json!({"version": 1}),
            json!({"limit": 0}),
            json!({"before": 0}),
        ] {
            let e = tool_ontology_history(&k, &with(&admin(Some("globex")), bad.clone()))
                .expect_err("refused");
            assert!(!e.contains(v1["koid"].as_str().unwrap()), "{bad}: {e}");
        }
        let e = tool_ontology_history(&k, &with(&admin(Some("globex")), json!({"version": 1})))
            .unwrap_err();
        assert!(e.starts_with("not found"), "{e}");
        // the unscoped (global) scope has no ontology either: the same exact empty shape, and
        // malformed pages or versions are refused there too, never an empty success
        let h = tool_ontology_history(&k, &admin(None)).expect("an empty global history");
        assert_eq!(h, json!({"koid": null, "versions": [], "more": false}));
        for bad in [
            json!({"version": 1}),
            json!({"version": "1"}),
            json!({"limit": "ten"}),
            json!({"limit": -1}),
            json!({"before": 0}),
            json!({"before": "x"}),
        ] {
            assert!(
                tool_ontology_history(&k, &with(&admin(None), bad.clone())).is_err(),
                "global {bad}"
            );
            assert!(
                tool_ontology_history(&k, &with(&admin(Some("globex")), bad.clone())).is_err(),
                "globex {bad}"
            );
        }
    }

    /// A reviewer certifies an element through the tool; the status reads it back, then reads
    /// stale once the element changes, and revoked once withdrawn.
    #[test]
    fn certification_through_the_tools() {
        use super::{tool_certification_status, tool_certify_element};
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        let v1 = save(&k, Some("acme"), &["A", "B"], None);
        let bob = as_who("bob", &["ontology-reviewer"], Some("acme"));
        let status = |el: &str| {
            tool_certification_status(
                &k,
                &with(&bob, json!({"section": "classes", "element": el})),
            )
            .unwrap()
        };
        assert_eq!(status("A")["state"], "uncertified");
        let out = tool_certify_element(
            &k,
            &with(
                &bob,
                json!({"section": "classes", "element": "A", "kind": "certify", "level": "gold",
                       "valid_for_days": 30, "rationale": "checked against the ledger"}),
            ),
        )
        .unwrap();
        assert!(out["record"].as_str().is_some(), "{out}");
        assert_eq!(out["status"]["state"], "certified", "{out}");
        let s = status("A");
        assert_eq!(s["state"], "certified");
        assert_eq!(s["record"], out["record"]);
        assert_eq!(s["level"], "gold");
        assert_eq!(s["ontology_version"], 1);
        assert!(s["expires_at"].as_u64().is_some(), "{s}");
        // the list names every element with a record, and only those
        let all = tool_certification_status(&k, &bob).unwrap();
        let listed: Vec<_> = all["certifications"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                (
                    c["section"].clone(),
                    c["element"].clone(),
                    c["state"].clone(),
                )
            })
            .collect();
        assert_eq!(
            listed,
            vec![(json!("classes"), json!("A"), json!("certified"))]
        );
        // refusals a caller can act on
        let refused = |a: serde_json::Value, code: &str| {
            let e = tool_certify_element(&k, &a).expect_err(code);
            assert!(e.contains(code), "{code}: {e}");
        };
        let act = |extra: serde_json::Value| with(&bob, extra);
        refused(
            act(
                json!({"section": "classes", "element": "A", "kind": "certify", "level": "gold", "valid_for_days": 30}),
            ),
            "ONT-GOV-008",
        );
        refused(
            act(
                json!({"section": "classes", "element": "Nope", "kind": "certify", "level": "gold", "valid_for_days": 30}),
            ),
            "ONT-GOV-008",
        );
        refused(
            with(
                &as_who("eve", &["editor"], Some("acme")),
                json!({"section": "classes", "element": "B", "kind": "certify", "level": "gold", "valid_for_days": 30}),
            ),
            "ONT-GOV-004",
        );
        refused(
            with(
                &as_who("bot", &["agent", "ontology-reviewer"], Some("acme")),
                json!({"section": "classes", "element": "B", "kind": "certify", "level": "gold", "valid_for_days": 30}),
            ),
            "ONT-GOV-007",
        );
        for bad in [
            json!({"section": "classes", "element": "B", "kind": "bless", "level": "gold", "valid_for_days": 30}),
            json!({"section": "classes", "element": "B", "kind": "certify", "level": "gold"}),
            json!({"section": "classes", "element": "B", "kind": "certify", "level": "gold", "valid_for_days": 0}),
            json!({"section": "classes", "element": "B", "kind": "certify", "level": "gold", "valid_for_days": 3651}),
            json!({"element": "B", "kind": "certify", "level": "gold", "valid_for_days": 30}),
            json!({"section": "classes", "element": "B", "kind": "certify", "level": "gold", "valid_for_days": 30, "evidence": ["zz"]}),
        ] {
            assert!(
                tool_certify_element(&k, &act(bad.clone())).is_err(),
                "{bad}"
            );
        }
        assert!(
            tool_certification_status(&k, &with(&bob, json!({"section": "classes"}))).is_err(),
            "a section without an element"
        );
        // the element changes: the certification is stale until renewed
        let mut changed = with(
            &admin(Some("acme")),
            json!({"definition": {"namespace": "shop", "version": "1",
                "classes": [{"name": "A", "description": "now different"}, {"name": "B"}]},
                "expected_version": v1["version"]}),
        );
        changed["expected_version"] = v1["version"].clone();
        crate::tools::tool_save_ontology(&k, &changed).unwrap();
        assert_eq!(status("A")["state"], "stale");
        tool_certify_element(
            &k,
            &act(json!({"section": "classes", "element": "A", "kind": "revoke"})),
        )
        .unwrap();
        assert_eq!(status("A")["state"], "revoked");
        // another tenant reads nothing and certifies nothing here
        let eve = as_who("eve", &["admin", "ontology-reviewer"], Some("globex"));
        assert!(tool_certification_status(&k, &eve).is_err());
        assert!(tool_certify_element(
            &k,
            &with(
                &eve,
                json!({"section": "classes", "element": "B", "kind": "certify", "level": "gold", "valid_for_days": 30})
            )
        )
        .is_err());
        assert_eq!(status("B")["state"], "uncertified");
    }

    /// Discovery proposes a term; one person asks for its review, another approves it, and the
    /// term is adopted into the ontology's next version, which the history names.
    #[test]
    fn a_discovered_term_is_reviewed_and_adopted_through_the_tools() {
        use super::{tool_adopt_term, tool_ontology_history, tool_review_proposal};
        use crate::sources::proposals::tool_sources_proposals;
        use crate::sources::service::tool_sources_discover;
        use crate::sources::testkit::{conn, crm_db, make, sqlite_source, tmp_db};
        use crate::sources::with_test_sources;
        use aikoql_kernel::knowledge::proposal::{ProposalDef, ProposalKind, PROPOSAL_TYPE};
        let crm = crm_db("adopt-crm");
        let shop = tmp_db("adopt-shop");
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
                    tool_sources_discover(&k, &json!({"source": s}), "x").unwrap();
                }
                tool_sources_proposals(
                    &k,
                    &json!({"sources": ["crm", "shop"], "subject": "admin", "roles": ["admin"]}),
                    "x",
                )
                .unwrap();
                let admin_s = crate::Subject::with_roles("admin", &["admin"]);
                let term = k
                    .scan_by_type(&admin_s, PROPOSAL_TYPE)
                    .unwrap()
                    .into_iter()
                    .find(|ko| {
                        let p = ProposalDef::from_property_map(&ko.properties).unwrap();
                        p.kind == ProposalKind::Term
                            && format!("{:?}", p.candidate).contains("\"customer id\"")
                    })
                    .expect("a term proposal")
                    .koid
                    .to_hex();
                let out = tool_save_ontology(
                    &k,
                    &with(
                        &admin(None),
                        json!({"definition": {"namespace": "sources", "version": "1",
                            "classes": [{"name": "Customer"}]}}),
                    ),
                )
                .unwrap();
                let alice = as_who("alice", &["editor", "ontology-reviewer"], None);
                let bob = as_who("bob", &["ontology-reviewer"], None);
                let review = |who: &serde_json::Value, kind: &str| {
                    tool_review_proposal(
                        &k,
                        &with(
                            who,
                            json!({"proposal": term, "kind": kind, "rationale": "seen in both"}),
                        ),
                    )
                };
                // an unapproved proposal is not adopted
                let adopt = |who: &serde_json::Value| {
                    tool_adopt_term(
                        &k,
                        &with(
                            who,
                            json!({"proposal": term, "refers_to": {"kind": "class", "class": "Customer"},
                                   "description": "who buys", "rationale": "both sources say so"}),
                        ),
                    )
                };
                assert!(adopt(&admin(None)).is_err());
                let asked = review(&alice, "request_review").unwrap();
                assert_eq!(asked["state"], "review_required", "{asked}");
                assert!(asked["decision"].as_str().is_some());
                // the one who asked may not approve
                let e = review(&alice, "approve").expect_err("self-approval");
                assert!(e.contains("ONT-GOV-005"), "{e}");
                // without the reviewer role a proposal is not even readable
                let e = review(&as_who("carl", &["editor"], None), "approve").expect_err("no role");
                assert!(e.contains("ACCESS_DENIED"), "{e}");
                assert!(review(&bob, "bless").is_err(), "an unknown kind");
                let approved = review(&bob, "approve").unwrap();
                assert_eq!(approved["state"], "approved");
                // a meaning the codec cannot read is refused, naming no stored value
                let e = tool_adopt_term(
                    &k,
                    &with(
                        &admin(None),
                        json!({"proposal": term, "refers_to": {"kind": "nothing"}}),
                    ),
                )
                .expect_err("a bad meaning");
                assert!(e.contains("refers_to"), "{e}");
                let adopted = adopt(&admin(None)).unwrap();
                assert_eq!(adopted["koid"], out["koid"]);
                assert_eq!(adopted["version"], 2, "{adopted}");
                // adopted once
                assert!(adopt(&admin(None)).is_err());
                let h = tool_ontology_history(&k, &admin(None)).unwrap();
                let newest = &h["versions"][0];
                assert_eq!(newest["decision"]["kind"], "adopt", "{newest}");
                assert_eq!(newest["decision"]["proposal"], term.as_str());
                assert_eq!(newest["decision"]["policy"], "review");
                assert_eq!(
                    newest["impact"]["changes"][0]["section"], "terms",
                    "{newest}"
                );
                let one =
                    tool_ontology_history(&k, &with(&admin(None), json!({"version": 2}))).unwrap();
                let terms = &one["versions"][0]["definition"]["terms"];
                assert_eq!(terms[0]["id"], "customer_id", "{terms}");
                assert_eq!(terms[0]["description"], "who buys", "{terms}");
                // a bad proposal id is refused as one
                assert!(tool_review_proposal(
                    &k,
                    &with(&bob, json!({"proposal": "not-hex", "kind": "approve"}))
                )
                .is_err());
            },
        );
    }

    /// Every governance act counts once, by act and outcome; the labels are fixed words, never
    /// ontology content.
    #[test]
    fn governance_acts_are_counted() {
        use super::{tool_certify_element, tool_review_proposal, tool_rollback_ontology};
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        let count = |text: &str, act: &str, outcome: &str| -> u64 {
            let line =
                format!("aikoql_ontology_governance_total{{act=\"{act}\",outcome=\"{outcome}\"}} ");
            text.lines()
                .find_map(|l| l.strip_prefix(&line))
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or_else(|| panic!("no {line} in {text}"))
        };
        let before = crate::observability::prometheus_governance_metrics();
        let v1 = save(&k, Some("acme"), &["A"], None);
        save(&k, Some("acme"), &["A", "B"], v1["version"].as_u64());
        tool_rollback_ontology(
            &k,
            &with(
                &admin(Some("acme")),
                json!({"to_version": 1, "expected_version": 2}),
            ),
        )
        .unwrap();
        let cert = json!({"section": "classes", "element": "A", "kind": "certify", "level": "gold", "valid_for_days": 1});
        tool_certify_element(&k, &with(&admin(Some("acme")), cert.clone())).unwrap();
        tool_certify_element(&k, &with(&admin(Some("acme")), cert)).expect_err("twice");
        tool_review_proposal(
            &k,
            &with(
                &admin(Some("acme")),
                json!({"proposal": "00000000271000000099000000c0ffee", "kind": "approve"}),
            ),
        )
        .expect_err("nothing there");
        let after = crate::observability::prometheus_governance_metrics();
        for (act, outcome, n) in [
            ("publish", "ok", 2),
            ("rollback", "ok", 1),
            ("certify", "ok", 1),
            ("certify", "refused", 1),
            ("review", "refused", 1),
        ] {
            assert!(
                count(&after, act, outcome) >= count(&before, act, outcome) + n,
                "{act} {outcome}: {after}"
            );
        }
        // every line renders from the start, and nothing else is a label
        for act in [
            "publish",
            "rediscover",
            "rollback",
            "adopt",
            "review",
            "certify",
        ] {
            for outcome in ["ok", "refused"] {
                count(&after, act, outcome);
            }
        }
        assert!(
            !after.contains("acme") && !after.contains("\"A\""),
            "{after}"
        );
    }

    /// A global ontology's impact report, which everyone may read, names only shared objects:
    /// an untenanted admin's save never names a tenant's view, and another tenant reads none of
    /// its ids in the history.
    #[test]
    fn a_global_impact_names_no_tenants_objects() {
        use super::tool_ontology_history;
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        let first = save(&k, None, &["Customer", "Order"], None);
        let shared = view(&k, None, "everyone", "MATCH Customer RETURN *");
        let acme = view(&k, Some("acme"), "acme-only", "MATCH Customer RETURN *");
        let next = save(&k, None, &["Order"], first["version"].as_u64());
        let (deps, _) = reported(&k, &next);
        let koids: Vec<_> = deps.iter().map(|(_, koid, _)| koid.clone()).collect();
        assert!(koids.contains(&shared), "{deps:?}");
        assert!(!koids.contains(&acme), "a tenant's view: {deps:?}");
        let h = tool_ontology_history(&k, &as_who("eve", &["viewer"], None)).unwrap();
        assert!(!h.to_string().contains(&acme), "{h}");
    }

    /// A discovered ontology is readable in its scope like a saved one, so a reviewer certifies
    /// its elements and reads its history.
    #[test]
    fn a_reviewer_certifies_a_discovered_ontology() {
        use super::{tool_certify_element, tool_ontology_history};
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        crate::tools::tool_remember(
            &k,
            &with(
                &admin(None),
                json!({"type_name": "Customer", "properties": {"name": "Ada"}}),
            ),
        )
        .unwrap();
        crate::tools::tool_discover_ontology(&k, &admin(None)).unwrap();
        let bob = as_who("bob", &["ontology-reviewer"], None);
        let out = tool_certify_element(
            &k,
            &with(
                &bob,
                json!({"section": "classes", "element": "Customer", "kind": "certify",
                       "level": "gold", "valid_for_days": 30}),
            ),
        )
        .unwrap();
        assert_eq!(out["status"]["state"], "certified", "{out}");
        let h = tool_ontology_history(&k, &bob).unwrap();
        assert_eq!(h["versions"][0]["decision"]["kind"], "rediscover", "{h}");
    }
}

#[cfg(test)]
mod identity_crosswalk_tests {
    use crate::sources::testkit::kernel;
    use crate::tools::tool_save_ontology;
    use serde_json::json;

    fn admin(tenant: Option<&str>) -> serde_json::Value {
        let mut a = json!({"subject": "admin", "roles": ["admin"]});
        if let Some(t) = tenant {
            a["tenant"] = json!(t);
        }
        a
    }

    fn crosswalk() -> serde_json::Value {
        json!({"a": {"class": "Customer", "source": "lgd", "container": "lgd_district", "field": "district_code"},
               "b": {"class": "Customer", "source": "udyam", "container": "udyam_units", "field": "district_code"}})
    }

    /// PR 12 C5: a save carrying a crosswalk is stamped to schema_version 2 by the server (the
    /// decode passes), and the kernel's adoption gate then refuses it — a crosswalk enters only
    /// through an approved identity adoption, which the save tool cannot carry.
    #[test]
    fn a_crosswalk_save_is_stamped_and_the_adoption_gate_refuses_it() {
        let k = kernel();
        let a = {
            let mut a = admin(None);
            a["definition"] = json!({"namespace": "shop", "version": "1",
                "classes": [{"name": "Customer"}],
                "crosswalks": [crosswalk()]});
            a
        };
        let r = tool_save_ontology(&k, &a);
        let e = r.expect_err("the adoption gate refuses a crosswalk save");
        assert!(
            e.contains("ONT-GOV-008"),
            "the refusal is the governance code, not a version error: {e}"
        );
    }
}

#[cfg(test)]
mod identity_rediscovery_tests {
    use crate::sources::testkit::kernel;
    use crate::tools::tool_discover_ontology;
    use aikoql_kernel::knowledge::governance::{
        DecisionInput, Publication, Review, ReviewKind, DIRECT_POLICY,
    };
    use aikoql_kernel::knowledge::ontology::{
        CrosswalkDef, CrosswalkEndpoint, ONTOLOGY_TYPE, SCHEMA_VERSION,
    };
    use aikoql_kernel::knowledge::proposal::{ProposalDef, ProposalKind, RunDef, PROPOSAL_TYPE};
    use aikoql_kernel::*;
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    fn admin(tenant: Option<&str>) -> serde_json::Value {
        let mut a = json!({"subject": "admin", "roles": ["admin"]});
        if let Some(t) = tenant {
            a["tenant"] = json!(t);
        }
        a
    }

    fn who(name: &str, roles: &[&str]) -> Subject {
        Subject::with_roles(name, roles)
    }

    fn everyone() -> Option<SecurityDescriptor> {
        Some(SecurityDescriptor {
            owner: "admin".into(),
            acl: vec![AclEntry {
                principal: "*".into(),
                action: Action::Read,
                effect: Effect::Allow,
            }],
            classification: None,
        })
    }

    fn identity_proposal(k: &Kernel) -> KOID {
        let run = RunDef {
            created_at: 1_000,
            proposal_count: 1,
            ..Default::default()
        };
        let endpoint = |source: &str, container: &str, field: &str| {
            Value::Map(BTreeMap::from([
                ("source".to_string(), Value::Text(source.into())),
                ("container".to_string(), Value::Text(container.into())),
                ("field".to_string(), Value::Text(field.into())),
            ]))
        };
        let p = ProposalDef {
            namespace: "discovered".into(),
            kind: ProposalKind::Identity,
            candidate: Value::Map(BTreeMap::from([
                (
                    "a".to_string(),
                    endpoint("lgd", "lgd_district", "district_code"),
                ),
                (
                    "b".to_string(),
                    endpoint("udyam", "udyam_units", "district_code"),
                ),
            ])),
            method: "identity_overlap".into(),
            method_version: "1".into(),
            policy_version: "identity_overlap/1".into(),
            created_at: 1_000,
            run: run.id(None),
            ..Default::default()
        };
        let id = p.id(None).unwrap();
        let mut r = RememberRequest::create(
            who("admin", &["admin"]),
            Metadata {
                type_name: PROPOSAL_TYPE.into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
        );
        r.koid = Some(id);
        r.properties = p.to_property_map();
        r.security = everyone();
        k.transact_records(vec![TransactionOp::new(r.context.clone(), r)])
            .unwrap();
        id
    }

    /// PR 12: rediscovery keeps adopted crosswalks (the reviewer's drop hole).
    #[test]
    fn rediscovery_keeps_adopted_crosswalks() {
        let k = kernel();
        let mut def = OntologyDef {
            namespace: "discovered".into(),
            version: "1".into(),
            ..Default::default()
        };
        def.classes.insert(
            "Note".into(),
            aikoql_kernel::knowledge::ontology::ClassDef {
                name: "Note".into(),
                ..Default::default()
            },
        );
        def.crosswalks = vec![CrosswalkDef {
            a: CrosswalkEndpoint {
                class: "Note".into(),
                source: "lgd".into(),
                container: "lgd_district".into(),
                field: "district_code".into(),
                extra: Default::default(),
            },
            b: CrosswalkEndpoint {
                class: "Note".into(),
                source: "udyam".into(),
                container: "udyam_units".into(),
                field: "district_code".into(),
                extra: Default::default(),
            },
            extra: Default::default(),
        }];
        def.schema_version = Some(SCHEMA_VERSION);
        let p = identity_proposal(&k);
        k.review(Review {
            context: who("bob", &["ontology-reviewer"]).into(),
            target: p,
            kind: ReviewKind::Approve,
            rationale: Some("checked".into()),
            evidence: vec![],
        })
        .unwrap();
        let first = k
            .publish_ontology(Publication {
                context: who("alice", &["admin"]).into(),
                koid: None,
                expected_version: 0,
                metadata: Metadata {
                    type_name: ONTOLOGY_TYPE.into(),
                    tenant: None,
                    schema_version: 1,
                    tags: vec!["auto-discovered".into()],
                },
                properties: def.to_property_map(),
                security: everyone(),
                note: None,
                decision: DecisionInput {
                    kind: "adopt".into(),
                    policy: DIRECT_POLICY.into(),
                    policy_version: 1,
                    rationale: None,
                    evidence: vec![],
                    evidence_versions: Default::default(),
                    expected_policy_generation: None,
                    proposal: Some(p),
                },
                dependents: vec![],
                dependents_truncated: false,
                rolled_back_from: None,
                idempotency_key: None,
            })
            .unwrap();
        let before = OntologyDef::decode(
            &k.get(who("admin", &["admin"]), &first.koid)
                .unwrap()
                .properties,
        )
        .unwrap();
        assert_eq!(before.crosswalks.len(), 1);
        // a stored object gives discovery something to build from, so the rediscovery path runs
        k.remember(RememberRequest::create(
            who("admin", &["admin"]),
            Metadata {
                type_name: "Note".into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
        ))
        .unwrap();
        // rediscovery over the auto-discovered ontology must not drop the adopted crosswalk
        let out = tool_discover_ontology(&k, &admin(None)).unwrap();
        assert_eq!(out["sections_dropped"], json!(false), "{out}");
        let after = crate::http::active_ontology_for(&k, None)
            .map(|(ko, _)| OntologyDef::decode(&ko.properties).unwrap());
        assert_eq!(
            after.map(|d| d.crosswalks.len()),
            Some(1),
            "rediscovery keeps adopted crosswalks"
        );
        let _ = Arc::new(());
    }

    #[test]
    fn p12_ontology_edit_and_diff_preview_cas_rename_and_validation() {
        use crate::tools::governance::{tool_ontology_diff, tool_ontology_edit};
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        // Preview on empty scope creates v1 candidate without writing.
        let before_head = k.journal_head().unwrap().0;
        let p = tool_ontology_edit(
            &k,
            &json!({
                "preview": true,
                "operations": [
                    {"op": "upsert_property", "name": "id", "value_type": "Text"},
                    {"op": "upsert_property", "name": "name", "value_type": "Text"},
                    {"op": "upsert_class", "name": "Customer", "properties": ["id", "name"]},
                    {"op": "upsert_mapping", "source": "crm", "physical_type": "crm:customers", "class": "Customer", "identity": ["id"]}
                ]
            }),
        )
        .unwrap();
        assert_eq!(p["preview"], json!(true));
        assert_eq!(p["valid"], json!(true));
        assert_eq!(k.journal_head().unwrap().0, before_head);

        // Apply v1.
        let v1 = tool_ontology_edit(
            &k,
            &json!({
                "subject": "admin",
                "roles": ["admin"],
                "operations": [
                    {"op": "upsert_property", "name": "id", "value_type": "Text"},
                    {"op": "upsert_property", "name": "name", "value_type": "Text"},
                    {"op": "upsert_class", "name": "Customer", "properties": ["id", "name"]},
                    {"op": "upsert_mapping", "source": "crm", "physical_type": "crm:customers", "class": "Customer", "identity": ["id"]},
                    {"op": "upsert_assertion", "source": "crm", "physical_type": "crm:customers", "class": "Customer", "key_column": "id", "properties": {"name": "name"}, "rank": 10}
                ]
            }),
        )
        .unwrap();
        let v1_num = v1["version"].as_u64().unwrap();

        // Stale expected_version fails closed.
        assert!(tool_ontology_edit(
            &k,
            &json!({
                "subject": "admin",
                "roles": ["admin"],
                "expected_version": v1_num + 99,
                "operations": [
                    {"op": "upsert_class", "name": "Note", "properties": []}
                ]
            })
        )
        .is_err());

        // Rename class with alias + update authority rank on assertion.
        let v2 = tool_ontology_edit(
            &k,
            &json!({
                "subject": "admin",
                "roles": ["admin"],
                "expected_version": v1_num,
                "operations": [
                    {"op": "rename_class", "from": "Customer", "to": "Client", "keep_alias": true},
                    {"op": "upsert_assertion", "source": "crm", "physical_type": "crm:customers", "class": "Client", "key_column": "id", "properties": {"name": "name"}, "rank": 20}
                ]
            }),
        )
        .unwrap();
        let v2_num = v2["version"].as_u64().unwrap();

        // Version-to-version diff reports renamed_classes.
        let diff = tool_ontology_diff(
            &k,
            &json!({
                "subject": "admin",
                "roles": ["admin"],
                "from_version": v1_num,
                "to_version": v2_num
            }),
        )
        .unwrap();
        assert_eq!(diff["valid"], json!(true));
        let renames = diff["migration_impact"]["renamed_classes"]
            .as_array()
            .unwrap();
        assert!(
            renames
                .iter()
                .any(|r| r["from"] == "Customer" && r["to"] == "Client"),
            "missing rename in {diff}"
        );
    }

    #[test]
    fn red_team_rename_class_refuses_rel_collision_and_overflow_rank() {
        use crate::tools::governance::tool_ontology_edit;
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        tool_ontology_edit(
            &k,
            &json!({
                "subject": "admin",
                "roles": ["admin"],
                "operations": [
                    {"op": "upsert_property", "name": "id", "value_type": "Text"},
                    {"op": "upsert_class", "name": "A", "properties": ["id"]},
                    {"op": "upsert_class", "name": "B", "properties": ["id"]},
                    {"op": "upsert_class", "name": "X", "properties": ["id"]},
                    {"op": "upsert_relationship", "name": "owns", "domain": "A", "range": "X"},
                    {"op": "upsert_relationship", "name": "owns", "domain": "B", "range": "X"},
                    {"op": "upsert_mapping", "source": "crm", "physical_type": "crm:a", "class": "A", "identity": ["id"]}
                ]
            }),
        )
        .unwrap();
        // Overflow rank must be rejected, not silently truncated to 0.
        assert!(tool_ontology_edit(
            &k,
            &json!({
                "preview": true,
                "operations": [
                    {"op": "upsert_assertion", "source": "crm", "physical_type": "crm:a", "class": "A", "key_column": "id", "properties": {"id": "id"}, "rank": 4294967296_u64}
                ]
            })
        )
        .is_err());
        // Non-string identity entry must be rejected, not silently cleared.
        assert!(tool_ontology_edit(
            &k,
            &json!({
                "preview": true,
                "operations": [
                    {"op": "set_identity", "source": "crm", "physical_type": "crm:a", "identity": [123]}
                ]
            })
        )
        .is_err());
    }
}
