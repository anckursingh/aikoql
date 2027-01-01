//! MCP tool implementations — extracted from main.rs (R7 modularization).
//! No behavior changes.

use crate::helpers::*;
use crate::session::*;
use crate::{
    info_span, json, AssertionRequest, ConfidenceContext, ConflictResolution,
    ConflictResolutionRequest, ContradictionRequest, ConversationMessage, DeriveRequest, Direction,
    ExperienceRequest, ForgetMode, GraphEngineApi, InvalidationRequest, Kernel, KnowledgeObject,
    MergeRequest, MergeStrategy, Metadata, ObservationRequest, RelateRequest, RelationshipRef,
    RememberRequest, SplitRequest, SummarizeConversationRequest, SupersedeRequest, TraverseQuery,
    Value, VerificationRequest, J, KOID,
};
pub(crate) fn tool_relate(k: &Kernel, args: &J) -> Result<J, String> {
    let from = args
        .get("from")
        .and_then(|x| x.as_str())
        .ok_or("missing argument: from")?;
    let to = args
        .get("to")
        .and_then(|x| x.as_str())
        .ok_or("missing argument: to")?;
    let rel_type = args
        .get("rel_type")
        .and_then(|x| x.as_str())
        .ok_or("missing argument: rel_type")?;
    let req = RelateRequest::new(
        subject_of(args),
        KOID::from_hex(from).map_err(|e| e.to_string())?,
        KOID::from_hex(to).map_err(|e| e.to_string())?,
        rel_type,
    );
    let r = k.relate(req).map_err(|e| e.to_string())?;
    Ok(json!({
        "koid": r.koid.to_hex(),
        "version": r.version,
        "commit_ts": commit_ts_millis(r.commit_ts)
    }))
}

/// QA2-KNOW-006: split a merged entity in two. Side A keeps its KOID and
/// everything not moved; side B is a first-class derivation of A (DERIVED_FROM
/// edge + inherited evidence/confidence). Moving a relationship whose target
/// fails to parse is an error — a silent skip would leave the edge on A.
pub(crate) fn tool_split_entity(k: &Kernel, args: &J) -> Result<J, String> {
    let reason = args
        .get("reason")
        .and_then(|x| x.as_str())
        .ok_or("missing argument: reason")?;
    let mut req = SplitRequest {
        context: subject_of(args).into(),
        subject: koid_of(args)?,
        expected_version: args.get("expected_version").and_then(|v| v.as_u64()),
        b_properties: parse_properties(args)?,
        b_relationships: vec![],
        reason: reason.to_string(),
        idempotency_key: args
            .get("idempotency_key")
            .and_then(|v| v.as_str())
            .map(String::from),
    };
    if let Some(rels) = args.get("relationships").and_then(|r| r.as_array()) {
        for rel in rels {
            let rel_type = rel
                .get("rel_type")
                .and_then(|v| v.as_str())
                .ok_or("missing argument: relationships[].rel_type")?;
            let target = rel
                .get("target")
                .and_then(|v| v.as_str())
                .ok_or("missing argument: relationships[].target")?;
            req.b_relationships.push(RelationshipRef {
                rel_type: rel_type.into(),
                target: KOID::from_hex(target).map_err(|e| e.to_string())?,
                direction: Direction::Outbound,
            });
        }
    }
    let r = k.split(req).map_err(|e| e.to_string())?;
    Ok(json!({
        "original_koid": r.original.0.to_hex(),
        "original_version": r.original.1,
        "new_entity_koid": r.new_entity.0.to_hex(),
        "new_entity_version": r.new_entity.1,
    }))
}

pub(crate) fn tool_traverse(k: &Kernel, args: &J) -> Result<J, String> {
    let mut q = TraverseQuery::new(subject_of(args), koid_of(args)?);
    if let Some(rt) = args.get("rel_type").and_then(|x| x.as_str()) {
        q.rel_type = Some(rt.into());
    }
    if let Some(d) = args.get("depth").and_then(|x| x.as_u64()) {
        q.depth = d as usize;
    }
    let hits = k.traverse(q).map_err(|e| e.to_string())?;
    Ok(json!({
        "hits": hits.iter().map(|h| json!({
            "koid": h.koid.to_hex(),
            "depth": h.depth,
            "rel_type": h.rel_type,
            "direction": if h.direction == Direction::Outbound { "outbound" } else { "inbound" }
        })).collect::<Vec<_>>()
    }))
}

/// AIKOQL-005: the tags a native write sends. Provenance tags (`imported`, `source:*`, `src:*`)
/// are immutable through native writes: a create may not carry one, and an update may not add
/// one the stored version lacks. The kernel enforces the same rule on every write path
/// (`system_columns::provenance_checked`) and keeps the stored ones whatever an update sends;
/// this check runs first only to give the caller a plain answer. The stored version is read as the caller; for an object it
/// cannot read the requested provenance tags are dropped, so the update answers exactly as it
/// would without them and a tag never tells the caller anything about that object.
pub(crate) fn native_tags(
    k: &Kernel,
    subject: &crate::Subject,
    koid: Option<KOID>,
    requested: Option<Vec<String>>,
) -> Result<Vec<String>, String> {
    use aikoql_kernel::knowledge::system_columns::is_provenance_tag;
    let tags = requested.unwrap_or_default();
    if !tags.iter().any(|t| is_provenance_tag(t)) {
        return Ok(tags);
    }
    let refused = || {
        format!(
            "{}: remember: {}",
            crate::tool_registry::INVALID_ARGUMENT,
            crate::tool_registry::PROVENANCE_REFUSAL
        )
    };
    let Some(id) = koid else {
        return Err(refused());
    };
    let Ok(stored) = k.get(subject.clone(), &id) else {
        return Ok(tags.into_iter().filter(|t| !is_provenance_tag(t)).collect());
    };
    if tags
        .iter()
        .any(|t| is_provenance_tag(t) && !stored.metadata.tags.contains(t))
    {
        return Err(refused());
    }
    Ok(tags)
}

fn parse_relationships(args: &J) -> Result<Vec<RelationshipRef>, String> {
    let Some(value) = args.get("relationships").filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    value
        .as_array()
        .ok_or("relationships must be an array")?
        .iter()
        .map(|pair| {
            let rel_type = pair["rel_type"]
                .as_str()
                .filter(|value| !value.trim().is_empty())
                .ok_or("relationships[].rel_type must be a nonempty string")?;
            let target = pair["target"]
                .as_str()
                .filter(|target| {
                    target.len() == 32 && target.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
                .and_then(|target| KOID::from_hex(target).ok())
                .ok_or("relationships[].target must be a valid KOID")?;
            Ok(RelationshipRef {
                rel_type: rel_type.into(),
                target,
                direction: Direction::Outbound,
            })
        })
        .collect()
}

pub(crate) fn tool_remember(k: &Kernel, args: &J) -> Result<J, String> {
    remember_with_projection(k, args, None)
}

pub(crate) fn remember_projection(k: &Kernel, args: &J, managed: bool) -> Result<J, String> {
    remember_with_projection(k, args, Some(managed))
}

fn remember_with_projection(k: &Kernel, args: &J, managed: Option<bool>) -> Result<J, String> {
    let _span = info_span!(
        "remember",
        type_name = args
            .get("type_name")
            .and_then(|t| t.as_str())
            .unwrap_or("?")
    )
    .entered();
    let subject = subject_of(args);
    reject_empty_tenant(args)?;
    let type_name = args
        .get("type_name")
        .and_then(|t| t.as_str())
        .ok_or("missing argument: type_name")?;
    let metadata = Metadata {
        type_name: type_name.into(),
        tenant: args
            .get("tenant")
            .and_then(|t| t.as_str())
            .map(String::from),
        schema_version: args
            .get("schema_version")
            .and_then(|v| v.as_u64())
            .unwrap_or(1) as u32,
        tags: Vec::new(),
    };
    let koid = match args.get("koid").and_then(|x| x.as_str()) {
        Some(hex) => Some(KOID::from_hex(hex).map_err(|e| e.to_string())?),
        None => None,
    };
    let requested = args.get("tags").and_then(|t| t.as_array()).map(|a| {
        a.iter()
            .filter_map(|x| x.as_str().map(String::from))
            .collect()
    });
    let metadata = Metadata {
        tags: native_tags(k, &subject, koid, requested)?,
        ..metadata
    };
    let mut req = match koid {
        Some(id) => RememberRequest::update(subject, id, metadata),
        None => RememberRequest::create(subject, metadata),
    };
    req.properties = parse_properties(args)?;
    req.semantic = parse_semantic(args)?;
    // v0.3 K1: extensions may be declared at the protocol boundary
    // (epistemic status, authority, scope, canonical evidence).
    req.extensions = parse_extensions(args)?;
    // AG-33: the trust class of the content's source; the top-level spelling
    // wins over the extensions object. Absent → the KO reads as undeclared
    // (untrusted), the conservative default.
    if let Some(t) = args.get("trust").and_then(|v| v.as_str()) {
        req.extensions.insert(
            KnowledgeObject::EXT_TRUST.into(),
            Value::Text(t.to_string()),
        );
    }
    // T-60 (POC-3 MINOR): remember accepts a top-level `valid_from` — the
    // observe/assert_knowledge spelling. It lands in the same extension the
    // kernel honors (EXT_VALID_FROM is deliberately not kernel-managed:
    // callers declare their own claim's temporal start). The extension wins
    // when both are given.
    if !req.extensions.contains_key(KnowledgeObject::EXT_VALID_FROM) {
        if let Some(vf) = args.get("valid_from").and_then(|v| v.as_u64()) {
            req.extensions.insert(
                KnowledgeObject::EXT_VALID_FROM.into(),
                Value::Int(vf as i64),
            );
        }
    }
    req.relationships = parse_relationships(args)?;
    // AG-11: visibility — private (owner only) or shared (every principal in
    // the tenant may read; only the owner writes). Absent: the kernel's
    // default on create, the current descriptor on update.
    if let Some(v) = args.get("visibility").and_then(|v| v.as_str()) {
        let acl = match v {
            "private" => vec![],
            "shared" => vec![aikoql_kernel::AclEntry {
                principal: "*".into(),
                action: aikoql_kernel::knowledge::kom::Action::Read,
                effect: aikoql_kernel::knowledge::kom::Effect::Allow,
            }],
            other => {
                return Err(format!(
                    "visibility must be private or shared, got {other:?}"
                ))
            }
        };
        let (owner, classification) = match req.koid {
            Some(id) => {
                let head = k
                    .get(req.context.subject.clone(), &id)
                    .map_err(|e| e.to_string())?;
                (head.security.owner, head.security.classification)
            }
            None => (req.context.subject.name.clone(), None),
        };
        req.security = Some(aikoql_kernel::knowledge::kom::SecurityDescriptor {
            owner,
            acl,
            classification,
        });
    }
    req.origin = parse_origin(args);
    req.note = args.get("note").and_then(|n| n.as_str()).map(String::from);
    req.expected_version = args.get("expected_version").and_then(|v| v.as_u64());
    req.idempotency_key = args
        .get("idempotency_key")
        .and_then(|v| v.as_str())
        .map(String::from);
    let embed_requested = args.get("embed").and_then(|v| v.as_bool()).unwrap_or(false);
    let retention_ms = args.get("retention_ms").and_then(|v| v.as_u64());
    let r = match (managed, req.relationships.is_empty(), retention_ms) {
        (Some(managed), true, None) => k.remember_named_memory(req, managed),
        (_, false, retention_ms) => k.remember_with_readable_links(req, retention_ms),
        (_, true, Some(ms)) => k.remember_retained(req, ms),
        (None, true, None) => k.remember(req),
    }
    .map_err(|e| e.to_string())?;
    let mut resp = json!({
        "koid": r.koid.to_hex(),
        "version": r.version,
        "commit_ts": commit_ts_millis(r.commit_ts),
        // P3-008: per-op journal marker — AS_OF JOURNAL checkpoints need no
        // client-side wall-clock synthesis.
        "journal_seq": r.journal_seq
    });
    if embed_requested {
        resp["embed"] = json!({
            "requested": true,
            "status": "pending",
            "note": "SemanticEngine will enrich this KO asynchronously. Use get() to check for embeddings."
        });
    }
    Ok(resp)
}

/// G13 §38–39: summarize a conversation into a structured summary KO.
/// The kernel extracts verbatim only — the summary cannot invent facts —
/// and every item carries speaker/message-range/timestamp provenance.
pub(crate) fn tool_summarize_conversation(k: &Kernel, args: &J) -> Result<J, String> {
    let subject = subject_of(args);
    let conversation_id = args
        .get("conversation_id")
        .and_then(|x| x.as_str())
        .ok_or("missing argument: conversation_id")?;
    let messages = args
        .get("messages")
        .and_then(|m| m.as_array())
        .ok_or("missing argument: messages")?
        .iter()
        .map(|m| {
            let speaker = m
                .get("speaker")
                .and_then(|s| s.as_str())
                .ok_or("each message needs a speaker")?;
            let ts_ms = m
                .get("ts_ms")
                .and_then(|t| t.as_u64())
                .ok_or("each message needs ts_ms")?;
            let text = m
                .get("text")
                .and_then(|t| t.as_str())
                .ok_or("each message needs text")?;
            Ok(ConversationMessage {
                speaker: speaker.to_string(),
                timestamp_ms: ts_ms,
                text: text.to_string(),
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    // AG-12b: with a sampling client the model proposes facts (a fixed JSON
    // schema in the prompt) and the server judges them like remember_facts
    // does; anything unusable degrades to the deterministic summary below.
    let sampled = if crate::sampling::client_sampling() {
        match crate::sampling::ask(args.get("messages").unwrap_or(&json!([])), SAMPLING_PROMPT) {
            Ok(facts) if facts.len() <= crate::tools::facts::MAX_FACTS => {
                let judged = crate::tools::facts::judge_extracted(k, args, conversation_id, &facts)
                    .map_err(|e| e.to_string())?;
                Some(judged)
            }
            Ok(facts) => {
                tracing::warn!(
                    facts = facts.len(),
                    "sampled facts exceed MAX_FACTS — deterministic fallback"
                );
                None
            }
            Err(e) => {
                tracing::warn!("sampling failed ({e}) — deterministic fallback");
                None
            }
        }
    } else {
        None
    };
    let req = SummarizeConversationRequest {
        context: subject.into(),
        conversation_id: conversation_id.to_string(),
        messages,
        evidence: parse_evidence(args)?,
        note: args.get("note").and_then(|n| n.as_str()).map(String::from),
    };
    let r = k.summarize_conversation(req).map_err(|e| e.to_string())?;
    let mut resp = json!({
        "koid": r.koid.to_hex(),
        "version": r.version,
        "type_name": "aikoql:conversation_summary",
        "message_count": args
            .get("messages")
            .and_then(|m| m.as_array())
            .map(|a| a.len())
            .unwrap_or(0),
    });
    if let Some(judged) = sampled {
        resp["sampling"] = json!(true);
        resp["facts"] = json!(judged);
    }
    Ok(resp)
}

/// AG-12b: the extraction contract the client's model is asked to follow.
const SAMPLING_PROMPT: &str = "Extract every user-stated fact from this \
conversation and answer with a JSON array only, no prose. Each fact: \
{\"statement\": \"what was said\", \"key\": \"person.<name>.<attribute>\", \
\"value\": \"...\", \"speaker\": \"user|assistant\", \"messages\": [first, last]} \
— the 1-based numbers of the messages the fact rests on.";

pub(crate) fn tool_forget(k: &Kernel, args: &J) -> Result<J, String> {
    tool_forget_at(k, args, None)
}

/// `forget`, with the store path for an erased document's uploaded bytes (`{db}.artifacts`). AK-7: an erase also erases
/// what was derived from the record alone (down the chain; one with another premise stays) and, for a document, every
/// object saved from it; all as the caller, and what the caller may not erase is listed, not forced.
pub(crate) fn tool_forget_at(k: &Kernel, args: &J, db_path: Option<&str>) -> Result<J, String> {
    let mode = match args
        .get("mode")
        .and_then(|m| m.as_str())
        .unwrap_or("tombstone")
    {
        "tombstone" => ForgetMode::Tombstone,
        "erase" => ForgetMode::Erase,
        other => return Err(format!("invalid forget mode: {}", other)),
    };
    let koid = koid_of(args)?;
    let _memory_write = if matches!(mode, ForgetMode::Erase) {
        Some(crate::tools::memory::lock_memory_maintenance()?)
    } else {
        None
    };
    // AK-7: an erased memory's file goes with it (read first: the record is gone after the erase); the directory is the
    // record's tenant's, not the caller's (an untenanted admin erasing a tenant's memory)
    let memory_file = match mode {
        ForgetMode::Erase => match k.memory_mirror_for_delete(subject_of(args), &koid) {
            Ok(Some(target)) if crate::tools::memory::valid_slug(&target.name) => {
                let dir = crate::tools::memory::memory_dir_for_owner(
                    args,
                    target.tenant.as_deref(),
                    &target.owner,
                )?;
                let legacy =
                    crate::tools::memory::legacy_mirror_for_erase(k, args, &koid, &target, &dir);
                Some((dir, target.name, legacy))
            }
            Ok(_) | Err(aikoql_kernel::KError::NotFound(_)) => None,
            Err(error) => return Err(error.to_string()),
        },
        ForgetMode::Tombstone => None,
    };
    // read before the erase: its edges and the document go with it
    let (derived, document) = match mode {
        ForgetMode::Erase => (
            k.outbound_edges(&koid, Some(aikoql_kernel::DERIVED_FROM))
                .map_err(|e| e.to_string())?
                .into_iter()
                .map(|(_, d)| d)
                .collect::<Vec<_>>(),
            k.get(subject_of(args), &koid)
                .ok()
                .filter(|ko| ko.metadata.type_name == "aikoql:document")
                .map(|ko| {
                    let sha = match ko.properties.get("sha256") {
                        Some(Value::Text(s)) => s.clone(),
                        _ => String::new(),
                    };
                    (crate::tools::doc_graph::saved_koids(k, &ko), sha)
                }),
        ),
        ForgetMode::Tombstone => (vec![], None),
    };
    let f = k
        .forget(
            subject_of(args),
            &koid,
            mode,
            args.get("expected_version").and_then(|v| v.as_u64()),
            args.get("note").and_then(|n| n.as_str()).map(String::from),
        )
        .map_err(|e| e.to_string())?;
    let mut out = json!({"koid": f.koid.to_hex(), "version": f.version, "commit_ts": commit_ts_millis(f.commit_ts)});
    if matches!(mode, ForgetMode::Erase) {
        let (mut cascaded, mut not_erased) = (Vec::new(), Vec::new());
        // the primary erase is done and cannot be retried (the record is gone): a later failure is reported with what
        // was erased so far, never returned as if nothing had happened
        let r = erase_cascade(
            k,
            args,
            derived,
            document,
            db_path,
            &mut cascaded,
            &mut not_erased,
        );
        out["cascaded"] = json!(cascaded);
        if !not_erased.is_empty() {
            out["not_erased"] = json!(not_erased);
        }
        match r {
            Ok(Some(n)) => out["artifacts_removed"] = json!(n),
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(koid = %koid.to_hex(), error = %e, "erase cascade incomplete");
                out["cascade_error"] = json!(e);
            }
        }
    }
    if let Some((dir, name, legacy)) = memory_file {
        let mut errors = Vec::new();
        if let Err(error) = crate::tools::memory::remove_record_mirror(&dir, &name, koid) {
            errors.push(format!("{dir}/{name}.md: {error}"));
        }
        match legacy {
            Ok(Some(legacy)) => {
                if let Err(error) = crate::tools::memory::remove_record_mirror(&legacy, &name, koid)
                {
                    errors.push(format!("{legacy}/{name}.md: {error}"));
                }
            }
            Err(error) => errors.push(error),
            Ok(None) => {}
        }
        if !errors.is_empty() {
            tracing::warn!(memory = %name, ?errors, "erased memory's file cleanup was incomplete");
            out["memory_file_left"] = json!(errors.join(", "));
        }
    }
    Ok(out)
}

/// AK-7: after an erase, erase what was derived from the record alone (down the chain, a visited set against cycles)
/// and, for a document, every object saved from it, then its uploaded bytes; all as the caller. Returns the number
/// of artifact files removed (None when there was no document or no store path).
fn erase_cascade(
    k: &Kernel,
    args: &J,
    derived: Vec<aikoql_kernel::KOID>,
    document: Option<(Vec<aikoql_kernel::KOID>, String)>,
    db_path: Option<&str>,
    cascaded: &mut Vec<String>,
    not_erased: &mut Vec<String>,
) -> Result<Option<usize>, String> {
    let mut erase = |x: &aikoql_kernel::KOID| -> Result<bool, String> {
        match k.forget(subject_of(args), x, ForgetMode::Erase, None, None) {
            Ok(_) => {
                cascaded.push(x.to_hex());
                Ok(true)
            }
            Err(aikoql_kernel::KError::AccessDenied { .. }) => {
                not_erased.push(x.to_hex());
                Ok(false)
            }
            Err(aikoql_kernel::KError::NotFound(_)) => Ok(false),
            Err(e) => Err(format!("erasing {} failed: {e}", x.to_hex())),
        }
    };
    // derived from the erased record alone: its premise edges went with the erase, so none left means none live
    let (mut todo, mut seen) = (derived, std::collections::HashSet::new());
    while let Some(d) = todo.pop() {
        if !seen.insert(d)
            || !k
                .inbound_edges(&d, Some(aikoql_kernel::DERIVED_FROM))
                .map_err(|e| e.to_string())?
                .is_empty()
        {
            continue;
        }
        let next: Vec<_> = k
            .outbound_edges(&d, Some(aikoql_kernel::DERIVED_FROM))
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|(_, x)| x)
            .collect();
        if erase(&d)? {
            todo.extend(next);
        }
    }
    let Some((saved, sha)) = document else {
        return Ok(None);
    };
    for s in &saved {
        erase(s)?;
    }
    match db_path {
        Some(db) => crate::tools::doc_graph::remove_artifacts(k, db, &sha).map(Some),
        None => Ok(None),
    }
}

pub(crate) fn tool_evolve(k: &Kernel, args: &J) -> Result<J, String> {
    let e = k
        .evolve(
            subject_of(args),
            &koid_of(args)?,
            parse_state(args)?,
            parse_origin(args),
            args.get("expected_version").and_then(|v| v.as_u64()),
            args.get("note").and_then(|n| n.as_str()).map(String::from),
        )
        .map_err(|e| e.to_string())?;
    Ok(json!({
        "koid": e.koid.to_hex(),
        "version": e.version,
        "commit_ts": commit_ts_millis(e.commit_ts),
        "state": e.state.to_string()
    }))
}

pub(crate) fn tool_derive(k: &Kernel, args: &J) -> Result<J, String> {
    // v0.3 K3: first-class derivation through the protocol — premises are
    // validated, the derivation record + DERIVED_FROM edges are stamped by
    // the kernel (anti-CRUD-cosplay: this is not a bare remember()).
    let subject = subject_of(args);
    let type_name = args
        .get("type_name")
        .and_then(|t| t.as_str())
        .ok_or("missing argument: type_name")?;
    let mut req = DeriveRequest::new(subject.clone(), type_name);
    req.properties = parse_properties(args)?;
    if let Some(srcs) = args.get("sources").and_then(|s| s.as_array()) {
        for s in srcs {
            let hex = s.as_str().ok_or("sources must be KOID hex strings")?;
            req.sources
                .push(KOID::from_hex(hex).map_err(|e| e.to_string())?);
        }
    }
    req.operation = args
        .get("operation")
        .and_then(|o| o.as_str())
        .unwrap_or("derivation")
        .into();
    // Review P1-9: the provenance actor is the authenticated session
    // identity — args arrive session-injected (dispatcher), so `subject` IS
    // who performed the derivation. A caller-supplied "actor" arg cannot
    // spoof provenance.
    req.actor = subject.name;
    req.model = args.get("model").and_then(|m| m.as_str()).map(String::from);
    req.reason = args
        .get("reason")
        .and_then(|r| r.as_str())
        .map(String::from);
    req.evidence = parse_evidence(args)?;
    // Review P1-7: the protocol boundary validates the confidence object —
    // out-of-range scores are rejected here, not trusted to the kernel.
    if let Some(c) = args.get("confidence").and_then(|c| c.as_object()) {
        req.confidence = Some(
            ConfidenceContext::new(
                c.get("score").and_then(|s| s.as_f64()).unwrap_or(0.0) as f32,
                c.get("confirmations").and_then(|n| n.as_u64()).unwrap_or(0) as u32,
                c.get("last_verified").and_then(|v| v.as_u64()),
            )
            .map_err(|e| e.to_string())?,
        );
    }
    let r = k.derive(req).map_err(|e| e.to_string())?;
    Ok(json!({
        "koid": r.koid.to_hex(),
        "version": r.version,
        "commit_ts": commit_ts_millis(r.commit_ts)
    }))
}

pub(crate) fn tool_verify(k: &Kernel, args: &J) -> Result<J, String> {
    k.verify(subject_of(args), &koid_of(args)?, parse_action(args)?)
        .map_err(|e| e.to_string())?;
    Ok(json!({"allowed": true}))
}

// ---------------------------------------------------------------------------
// v0.3 K4 — knowledge transactions over MCP. Each tool is a first-class
// kernel op (anti-CRUD-cosplay): evidence is mandatory, provenance is
// stamped, conflict resolution never silently picks a side.
// ---------------------------------------------------------------------------

pub(crate) fn tool_observe(k: &Kernel, args: &J) -> Result<J, String> {
    let type_name = args
        .get("type_name")
        .and_then(|t| t.as_str())
        .ok_or("missing argument: type_name")?;
    let mut req = ObservationRequest::new(subject_of(args), type_name);
    req.properties = parse_properties(args)?;
    req.evidence = parse_evidence(args)?;
    req.valid_from = args.get("valid_from").and_then(|v| v.as_u64());
    req.note = args.get("note").and_then(|n| n.as_str()).map(String::from);
    let r = k.observe(req).map_err(|e| e.to_string())?;
    Ok(json!({
        "koid": r.koid.to_hex(),
        "version": r.version,
        "commit_ts": commit_ts_millis(r.commit_ts)
    }))
}

pub(crate) fn tool_assert_knowledge(k: &Kernel, args: &J) -> Result<J, String> {
    let type_name = args
        .get("type_name")
        .and_then(|t| t.as_str())
        .ok_or("missing argument: type_name")?;
    let mut req = AssertionRequest::new(subject_of(args), type_name);
    req.properties = parse_properties(args)?;
    req.authority = args
        .get("authority")
        .and_then(|a| a.as_str())
        .map(String::from);
    req.evidence = parse_evidence(args)?;
    req.valid_from = args.get("valid_from").and_then(|v| v.as_u64());
    req.note = args.get("note").and_then(|n| n.as_str()).map(String::from);
    let r = k.assert_knowledge(req).map_err(|e| e.to_string())?;
    Ok(json!({
        "koid": r.koid.to_hex(),
        "version": r.version,
        "commit_ts": commit_ts_millis(r.commit_ts)
    }))
}

pub(crate) fn tool_verify_knowledge(k: &Kernel, args: &J) -> Result<J, String> {
    let mut req = VerificationRequest::new(subject_of(args), koid_of(args)?);
    req.evidence = parse_evidence(args)?;
    req.confidence = args
        .get("confidence")
        .and_then(|c| c.as_f64())
        .map(|c| c as f32);
    req.note = args.get("note").and_then(|n| n.as_str()).map(String::from);
    let r = k.verify_knowledge(req).map_err(|e| e.to_string())?;
    Ok(json!({
        "koid": r.koid.to_hex(),
        "version": r.version,
        "commit_ts": commit_ts_millis(r.commit_ts),
        "status": r.status.as_str(),
        "confirmations": r.confirmations,
        "last_verified": r.last_verified
    }))
}

pub(crate) fn tool_contradict(k: &Kernel, args: &J) -> Result<J, String> {
    let claim_hex = args
        .get("claim")
        .and_then(|c| c.as_str())
        .ok_or("missing argument: claim")?;
    let mut req = ContradictionRequest::new(
        subject_of(args),
        KOID::from_hex(claim_hex).map_err(|e| e.to_string())?,
    );
    if let Some(t) = args.get("counter_type").and_then(|t| t.as_str()) {
        req.counter_type = t.into();
    }
    req.counter_props = parse_properties(args)?;
    req.authority = args
        .get("authority")
        .and_then(|a| a.as_str())
        .map(String::from);
    req.evidence = parse_evidence(args)?;
    req.note = args.get("note").and_then(|n| n.as_str()).map(String::from);
    let r = k.contradict(req).map_err(|e| e.to_string())?;
    Ok(json!({
        "counter": r.counter.to_hex(),
        "conflict": r.conflict.to_hex()
    }))
}

pub(crate) fn tool_supersede(k: &Kernel, args: &J) -> Result<J, String> {
    let old_hex = args
        .get("old")
        .and_then(|o| o.as_str())
        .ok_or("missing argument: old")?;
    // An existing successor (superseded_by) supersedes without creating a new
    // generation; type_name/properties are only needed for the create path.
    let superseded_by = match args.get("superseded_by").and_then(|s| s.as_str()) {
        Some(hex) => Some(KOID::from_hex(hex).map_err(|e| e.to_string())?),
        None => None,
    };
    let type_name = match (
        superseded_by,
        args.get("type_name").and_then(|t| t.as_str()),
    ) {
        (None, Some(t)) => t,
        (None, None) => return Err("missing argument: type_name".into()),
        (Some(_), t) => t.unwrap_or("Claim"),
    };
    let mut req = SupersedeRequest::new(
        subject_of(args),
        KOID::from_hex(old_hex).map_err(|e| e.to_string())?,
        type_name,
    );
    req.superseded_by = superseded_by;
    req.retract = args
        .get("retract")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    req.properties = parse_properties(args)?;
    req.evidence = parse_evidence(args)?;
    req.observed_at_ms = args
        .get("observed_at_ms")
        .and_then(|v| v.as_u64())
        // B3-1 (POC-3): extensions.valid_from is the remember-compatible
        // spelling of the successor's asserted validity start — honor it
        // exactly as remember does; commit time stays the fallback (F7).
        .or_else(|| {
            args.get("extensions")
                .and_then(|e| e.get("valid_from"))
                .and_then(|v| v.as_u64())
        });
    // T-65 (POC-3 Stage B3-1): extensions.valid_to is the asserted closure
    // instant for the predecessor (the correction op's tx) — the BETWEEN
    // arm's closure, not the wall valid_to.
    req.predecessor_valid_to_ms = args
        .get("extensions")
        .and_then(|e| e.get("valid_to"))
        .and_then(|v| v.as_u64());
    req.reason = args
        .get("reason")
        .and_then(|r| r.as_str())
        .map(String::from);
    req.note = args.get("note").and_then(|n| n.as_str()).map(String::from);
    // T-57 (P3-008): per-op idempotency so an ordered replay re-sending a
    // correction/retraction converges instead of erroring.
    req.idempotency_key = args
        .get("idempotency_key")
        .and_then(|v| v.as_str())
        .map(String::from);
    let r = k.supersede(req).map_err(|e| e.to_string())?;
    Ok(json!({
        "old": r.old.to_hex(),
        // B3-3: null for a retraction — no successor was created.
        "new": r.new.map(|k| k.to_hex()),
        "invalidated_dependents": r
            .invalidated_dependents
            .iter()
            .map(|d| d.to_hex())
            .collect::<Vec<_>>(),
        // Review P1-5: the sweep outcome is surfaced — a partial sweep is
        // visible, never silent.
        "completed": r.completed,
        "failed": r
            .failed
            .iter()
            .map(|f| json!({"koid": f.koid.to_hex(), "error": f.error}))
            .collect::<Vec<_>>(),
        // P3-008: per-op journal marker, matching the remember side.
        "journal_seq": r.journal_seq
    }))
}

pub(crate) fn tool_merge(k: &Kernel, args: &J) -> Result<J, String> {
    let type_name = args
        .get("type_name")
        .and_then(|t| t.as_str())
        .ok_or("missing argument: type_name")?;
    let sources = args
        .get("sources")
        .and_then(|s| s.as_array())
        .ok_or("missing argument: sources")?
        .iter()
        .map(|s| {
            let hex = s.as_str().ok_or("sources must be KOID hex strings")?;
            KOID::from_hex(hex).map_err(|e| e.to_string())
        })
        .collect::<Result<Vec<KOID>, String>>()?;
    let mut req = MergeRequest::new(subject_of(args), type_name, sources);
    req.properties = match args.get("properties").and_then(|p| p.as_object()) {
        Some(_) => Some(parse_properties(args)?),
        None => None,
    };
    req.strategy = match args
        .get("strategy")
        .and_then(|s| s.as_str())
        .unwrap_or("manual")
    {
        "manual" => MergeStrategy::Manual,
        "newest_wins" => MergeStrategy::NewestWins,
        "authority_wins" => MergeStrategy::AuthorityWins,
        other => return Err(format!("invalid merge strategy: {}", other)),
    };
    req.evidence = parse_evidence(args)?;
    req.reason = args
        .get("reason")
        .and_then(|r| r.as_str())
        .map(String::from);
    req.note = args.get("note").and_then(|n| n.as_str()).map(String::from);
    let r = k.merge(req).map_err(|e| e.to_string())?;
    Ok(json!({
        "koid": r.koid.to_hex(),
        "version": r.version,
        "commit_ts": commit_ts_millis(r.commit_ts)
    }))
}

pub(crate) fn tool_invalidate(k: &Kernel, args: &J) -> Result<J, String> {
    let mut req = InvalidationRequest::new(subject_of(args), koid_of(args)?);
    req.evidence = parse_evidence(args)?;
    req.reason = args
        .get("reason")
        .and_then(|r| r.as_str())
        .map(String::from);
    req.note = args.get("note").and_then(|n| n.as_str()).map(String::from);
    let r = k.invalidate(req).map_err(|e| e.to_string())?;
    Ok(json!({
        "invalidated": r.invalidated.iter().map(|k| k.to_hex()).collect::<Vec<_>>(),
        // Review P1-5: the sweep outcome is surfaced — a partial sweep is
        // visible, never silent.
        "completed": r.completed,
        "failed": r
            .failed
            .iter()
            .map(|f| json!({"koid": f.koid.to_hex(), "error": f.error}))
            .collect::<Vec<_>>()
    }))
}

pub(crate) fn tool_resolve_conflict(k: &Kernel, args: &J) -> Result<J, String> {
    let decision = args
        .get("decision")
        .and_then(|d| d.as_str())
        .ok_or("missing argument: decision")?;
    let decision = ConflictResolution::from_str(decision)
        .ok_or_else(|| format!("unknown resolution decision: {}", decision))?;
    let rationale = args
        .get("rationale")
        .and_then(|r| r.as_str())
        .ok_or("missing argument: rationale")?;
    let replacement = match args.get("replacement").and_then(|r| r.as_str()) {
        Some(hex) => Some(KOID::from_hex(hex).map_err(|e| e.to_string())?),
        None => None,
    };
    // P2-2: epoch-millis validity partition for resolved_both_valid — the
    // kernel validates it against the decision (error, never ignored).
    let split_at = args.get("split_at").and_then(|s| s.as_u64());
    let out = k
        .resolve_conflict(ConflictResolutionRequest {
            context: subject_of(args).into(),
            conflict: koid_of(args)?,
            decision,
            rationale: rationale.into(),
            replacement,
            split_at,
        })
        .map_err(|e| e.to_string())?;
    Ok(json!({
        "conflict": out.conflict.to_hex(),
        "decision": out.decision.as_str(),
        "effects": out
            .effects
            .iter()
            .map(|(k, st)| json!({"koid": k.to_hex(), "status": st.as_str()}))
            .collect::<Vec<_>>(),
        // Review P1-5: the replacement sweep outcome is surfaced.
        "completed": out.completed,
        "failed": out
            .failed
            .iter()
            .map(|f| json!({"koid": f.koid.to_hex(), "error": f.error}))
            .collect::<Vec<_>>()
    }))
}

pub(crate) fn tool_resolve_conflict_by_authority(k: &Kernel, args: &J) -> Result<J, String> {
    let rationale = args
        .get("rationale")
        .and_then(|r| r.as_str())
        .ok_or("missing argument: rationale")?;
    let out = k
        .resolve_conflict_by_authority(subject_of(args), koid_of(args)?, rationale.into())
        .map_err(|e| e.to_string())?;
    Ok(json!({
        "conflict": out.conflict.to_hex(),
        "decision": out.decision.as_str(),
        "effects": out
            .effects
            .iter()
            .map(|(k, st)| json!({"koid": k.to_hex(), "status": st.as_str()}))
            .collect::<Vec<_>>(),
        // Review P1-5: the replacement sweep outcome is surfaced.
        "completed": out.completed,
        "failed": out
            .failed
            .iter()
            .map(|f| json!({"koid": f.koid.to_hex(), "error": f.error}))
            .collect::<Vec<_>>()
    }))
}

pub(crate) fn tool_get(k: &Kernel, args: &J) -> Result<J, String> {
    let subject = subject_of(args);
    let koid = koid_of(args)?;
    let version = args
        .get("version")
        .map(|value| {
            value
                .as_u64()
                .filter(|v| *v > 0)
                .ok_or("version must be a positive integer")
        })
        .transpose()?;
    let mut ko = k.get(subject.clone(), &koid).map_err(|e| e.to_string())?;
    if let Some(version) = version.filter(|version| *version != ko.version) {
        let unavailable = || format!("version {version} not found for {koid}");
        let commit = usize::try_from(version - 1)
            .ok()
            .and_then(|index| ko.event_refs.get(index))
            .ok_or_else(unavailable)?;
        // Event refs retain the exact commit timestamp, including when versions share a millisecond.
        let record =
            k.get_at(subject, &koid, commit.commit_ts)
                .map_err(|error| match error {
                    aikoql_kernel::KError::NotFound(_)
                    | aikoql_kernel::KError::AccessDenied { .. } => unavailable(),
                    other => other.to_string(),
                })?;
        if record.version != version || record.metadata.tenant != ko.metadata.tenant {
            return Err(unavailable());
        }
        ko = record;
    }
    if !crate::tools::memory::in_this_session(&ko, args)
        || (version.is_some() && ko.lifecycle.state == aikoql_kernel::LifecycleState::Deleted)
    {
        return Err(format!("object {koid} not found"));
    }
    let mut result = ko_json(&ko);
    if version.is_some() {
        let fence = trust_is_untrusted(ko.trust_class()).then(Fence::new);
        for field in ["properties", "extensions", "semantic"] {
            mask_credentials(&mut result[field]);
            if let Some(fence) = &fence {
                fence_text_values(&mut result[field], fence);
            }
        }
        if let Some(fence) = fence {
            fence_text_values(&mut result["type_name"], &fence);
            if let Some(relationships) = result["relationships"].as_array_mut() {
                for relationship in relationships {
                    fence_text_values(&mut relationship["rel_type"], &fence);
                }
            }
            result["fence"] = fence.json();
        }
    } else if ko.metadata.type_name == "aikoql:handoff" {
        if let Some(engineering) = result["properties"].get_mut("engineering") {
            mask_credentials(engineering);
            let fence = Fence::new();
            fence_text_values(engineering, &fence);
            result["fence"] = fence.json();
        }
    }
    Ok(result)
}

/// Dogfood (EI ingest, 2026-09-29): the adapter's external-id lookup ran a
/// full MATCH scan of ExternalIDIndex per object — ~600 ms at 150K objects,
/// O(n) and growing. The idempotency key is already an O(1) engine lookup
/// (get_idem); this exposes it read-only. A miss classifies to NOT_FOUND.
pub(crate) fn tool_get_by_idem(k: &Kernel, args: &J) -> Result<J, String> {
    let key = args
        .get("key")
        .and_then(|v| v.as_str())
        .ok_or("missing argument: key")?;
    match k
        .resolve_idempotency_scoped(subject_of(args).tenant.as_deref(), key)
        .map_err(|e| format!("idempotency lookup: {e}"))?
    {
        Some((koid, _, _)) => {
            let ko = k.get(subject_of(args), &koid).map_err(|e| e.to_string())?;
            if !crate::tools::memory::in_this_session(&ko, args) {
                return Err(format!("not found: idempotency key '{key}'"));
            }
            Ok(ko_json(&ko))
        }
        None => Err(format!("not found: idempotency key '{key}'")),
    }
}

// ---------------------------------------------------------------------------
// v0.3 K5 — Agent Experience
// ---------------------------------------------------------------------------

fn string_array(args: &J, key: &str) -> Vec<String> {
    args.get(key)
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn tool_record_experience(k: &Kernel, args: &J) -> Result<J, String> {
    let goal = args
        .get("goal")
        .and_then(|g| g.as_str())
        .ok_or("missing argument: goal")?;
    let action = args
        .get("action")
        .and_then(|a| a.as_str())
        .ok_or("missing argument: action")?;
    let outcome = args
        .get("outcome")
        .and_then(|o| o.as_str())
        .ok_or("missing argument: outcome")?;
    let subject = subject_of(args);
    let mut req = ExperienceRequest::new(subject.clone(), goal, action, outcome);
    // Review P1-9: the provenance actor is the authenticated session
    // identity (args arrive session-injected); a caller-supplied "actor"
    // arg cannot spoof who performed the run.
    req.actor = subject.name;
    req.preconditions = string_array(args, "preconditions");
    req.causal_explanation = args
        .get("causal_explanation")
        .and_then(|c| c.as_str())
        .map(String::from);
    req.lesson = args
        .get("lesson")
        .and_then(|l| l.as_str())
        .map(String::from);
    req.reuse_conditions = string_array(args, "reuse_conditions");
    req.evidence = parse_evidence(args)?;
    req.confidence = args
        .get("confidence")
        .and_then(|c| c.as_f64())
        .map(|c| c as f32);
    req.ttl_seconds = args.get("ttl_seconds").and_then(|t| t.as_u64());
    req.shared_with = string_array(args, "shared_with");
    req.note = args.get("note").and_then(|n| n.as_str()).map(String::from);
    let r = k.record_experience(req).map_err(|e| e.to_string())?;
    Ok(json!({
        "koid": r.experience.koid.to_hex(),
        "version": r.experience.version,
        "commit_ts": commit_ts_millis(r.experience.commit_ts),
        // AG-14: a carried lesson is also materialized as a first-class
        // aikoql:lesson KO (recallable beside the experience).
        "lesson_koid": r.lesson.map(|l| l.koid.to_hex())
    }))
}

pub(crate) fn tool_find_experiences(k: &Kernel, args: &J) -> Result<J, String> {
    let task = args
        .get("task")
        .and_then(|t| t.as_str())
        .ok_or("missing argument: task")?;
    let limit = args
        .get("limit")
        .and_then(|l| l.as_u64())
        .unwrap_or(5)
        .min(50) as usize;
    let mode = args.get("mode").and_then(J::as_str).unwrap_or("reuse");
    if mode == "evidence" {
        return find_experience_evidence(k, args, task, limit);
    }
    if mode != "reuse" {
        return Err("mode must be reuse or evidence".into());
    }
    let matches = k
        .match_experiences(subject_of(args), task, limit)
        .map_err(|e| e.to_string())?;
    Ok(json!({
        "task": task,
        "matches": matches
            .iter()
            .map(|(ko, score)| json!({
                "koid": ko.koid.to_hex(),
                "score": score,
                "actor": ko.properties.get("actor").map(value_to_json),
                "goal": ko.properties.get("goal").map(value_to_json),
                "action": ko.properties.get("action").map(value_to_json),
                "outcome": ko.properties.get("outcome").map(value_to_json),
                "lesson": ko.properties.get("lesson").map(value_to_json),
                "confidence": ko.confidence_context().map(|c| c.score)
            }))
            .collect::<Vec<_>>()
    }))
}

fn find_experience_evidence(k: &Kernel, args: &J, task: &str, limit: usize) -> Result<J, String> {
    let matches = k
        .search_experience_evidence(subject_of(args), task, limit)
        .map_err(|e| e.to_string())?;
    let fence = Fence::new();
    let mut rows = Vec::new();
    for (ko, score) in matches {
        let content = |key| {
            ko.properties.get(key).map(value_to_json).map(|mut value| {
                mask_credentials(&mut value);
                if trust_is_untrusted(ko.trust_class()) {
                    fence_text_values(&mut value, &fence);
                }
                value
            })
        };
        let mut row = json!({
            "koid": ko.koid.to_hex(), "version": ko.version, "relevance": score,
            "actor": content("actor"), "goal": content("goal"), "action": content("action"),
            "outcome": content("outcome"), "lesson": content("lesson"),
            "causal_explanation": content("causal_explanation"), "preconditions": content("preconditions"),
            "reuse_conditions": content("reuse_conditions"),
            "epistemic_status": ko.epistemic_status().as_str(), "authority": ko.extensions.get("authority").map(value_to_json),
            "confidence": ko.confidence_context().map(|c| c.score), "trust": ko.trust_class(),
            "valid_from": ko.valid_from(), "valid_to": ko.valid_to(),
            "evidence": ko.extensions.get(KnowledgeObject::EXT_EVIDENCE).map(value_to_json)
        });
        mask_credentials(&mut row);
        if trust_is_untrusted(ko.trust_class()) {
            if let Some(items) = row.get_mut("evidence").and_then(J::as_array_mut) {
                for item in items {
                    for field in ["source_artifact", "location", "revision"] {
                        if let Some(value) = item.get_mut(field) {
                            fence_text_values(value, &fence);
                        }
                    }
                }
            }
        }
        rows.push(row);
    }
    Ok(json!({"task": task, "mode": "evidence", "matches": rows, "fence": fence.json()}))
}

fn fence_text_values(value: &mut J, fence: &Fence) {
    match value {
        J::String(text) => *text = fence.wrap(text),
        J::Array(items) => items
            .iter_mut()
            .for_each(|item| fence_text_values(item, fence)),
        J::Object(fields) => fields
            .values_mut()
            .for_each(|field| fence_text_values(field, fence)),
        _ => {}
    }
}

#[derive(serde::Deserialize)]
struct MemoryEvidenceWire {
    source_id: String,
    event_id: Option<String>,
    content: String,
    modality: String,
    kind: Option<String>,
    observed_at_ms: Option<u64>,
    #[serde(default)]
    entities: Vec<String>,
    asset_sha256: Option<String>,
    vector: Option<aikoql_kernel::MemoryVector>,
}

fn parse_memory_record(value: &J) -> Result<aikoql_kernel::MemoryEvidenceRecord, String> {
    let wire: MemoryEvidenceWire =
        serde_json::from_value(value.clone()).map_err(|_| "invalid memory evidence record")?;
    if let Some(items) = value.get("evidence").and_then(J::as_array) {
        for item in items {
            if item
                .get("confidence")
                .is_some_and(|c| c.as_f64().is_none_or(|v| !(0.0..=1.0).contains(&v)))
            {
                return Err("invalid memory evidence confidence".into());
            }
        }
    }
    Ok(aikoql_kernel::MemoryEvidenceRecord {
        source_id: wire.source_id,
        event_id: wire.event_id,
        content: wire.content,
        modality: wire.modality,
        kind: wire.kind,
        observed_at_ms: wire.observed_at_ms,
        entities: wire.entities,
        asset_sha256: wire.asset_sha256,
        vector: wire.vector,
        evidence: parse_evidence(value)?,
    })
}

pub(crate) fn tool_append_memory_evidence(k: &Kernel, args: &J) -> Result<J, String> {
    let id = args
        .get("batch_id")
        .and_then(J::as_str)
        .ok_or("batch_id is required")?;
    let rows = args
        .get("records")
        .and_then(J::as_array)
        .ok_or("records are required")?;
    if rows.len() > 500 {
        return Err("memory batch exceeds 500 records".into());
    }
    let records = rows
        .iter()
        .map(parse_memory_record)
        .collect::<Result<Vec<_>, _>>()?;
    let result = k
        .append_memory_evidence(subject_of(args), id, records)
        .map_err(|e| e.to_string())?;
    Ok(json!(result))
}

pub(crate) fn tool_memory_lexical_backfill(
    k: &Kernel,
    args: &J,
    admin: Option<&dyn aikoql_storage_v2::engine::StorageAdminApi>,
) -> Result<J, String> {
    if admin.is_some_and(|storage| storage.fence_reason().is_some()) {
        return Err("lexical backfill requires an unfenced primary".into());
    }
    let field_bool = |key: &str, default| -> Result<bool, String> {
        args.get(key)
            .map(|value| {
                value
                    .as_bool()
                    .ok_or_else(|| format!("{key} must be a boolean"))
            })
            .transpose()
            .map(|value| value.unwrap_or(default))
    };
    let target_tenant = args
        .get("target_tenant")
        .filter(|value| !value.is_null())
        .map(|value| {
            value
                .as_str()
                .map(str::to_owned)
                .ok_or("target_tenant must be a string")
        })
        .transpose()?;
    let after = args
        .get("after")
        .filter(|value| !value.is_null())
        .map(|value| {
            let text = value.as_str().ok_or("after must be a KOID")?;
            KOID::from_hex(text).map_err(|_| "after must be a KOID")
        })
        .transpose()?;
    let query = aikoql_kernel::MemoryLexicalBackfillQuery {
        target_tenant,
        dry_run: field_bool("dry_run", true)?,
        after,
        restart: field_bool("restart", false)?,
    };
    let result = k
        .backfill_memory_lexical(&subject_of(args), &query)
        .map_err(|err| err.to_string())?;
    Ok(json!(result))
}

fn memory_passage_json(ko: &KnowledgeObject, fence: &Fence) -> J {
    let mut row = json!({"koid":ko.koid.to_hex(),"version":ko.version,"epistemic_status":ko.epistemic_status().as_str(),"trust":"untrusted","verification_eligible":false});
    for key in [
        "content",
        "event_id",
        "modality",
        "kind",
        "observed_at_ms",
        "entities",
        "asset_sha256",
    ] {
        if let Some(value) = ko.properties.get(key) {
            row[key] = value_to_json(value);
        }
    }
    row["evidence"] = ko
        .extensions
        .get(KnowledgeObject::EXT_EVIDENCE)
        .map(value_to_json)
        .unwrap_or(J::Null);
    let original_content = row.get("content").cloned();
    mask_credentials(&mut row);
    let complete = original_content
        .as_ref()
        .is_some_and(|value| value.is_string() && row.get("content") == Some(value));
    row["model_assessment_eligible"] = json!(
        complete
            && matches!(ko.properties.get("kind"), Some(Value::Text(kind)) if kind == "observation")
            && !ko.evidence().is_empty()
    );
    for key in ["content", "event_id", "entities"] {
        if let Some(value) = row.get_mut(key) {
            fence_text_values(value, fence);
        }
    }
    if let Some(items) = row.get_mut("evidence").and_then(J::as_array_mut) {
        for item in items {
            for key in ["source_artifact", "location", "revision"] {
                if let Some(value) = item.get_mut(key) {
                    fence_text_values(value, fence);
                }
            }
        }
    }
    row
}

pub(crate) fn tool_search_memory_evidence(k: &Kernel, args: &J) -> Result<J, String> {
    let mut args = args.clone();
    if args.get("limit").is_none() {
        args["limit"] = json!(10);
    }
    let query: aikoql_kernel::MemoryEvidenceQuery =
        serde_json::from_value(args.clone()).map_err(|_| "invalid memory evidence query")?;
    let result = k
        .search_memory_evidence_with_diagnostics(subject_of(&args), &query)
        .map_err(|e| e.to_string())?;
    let diagnostics = result.diagnostics;
    let hits = result.sources;
    let fence = Fence::new();
    let sources: Vec<_> = hits
        .into_iter()
        .map(|hit| {
            let mut source = json!(hit.source_id);
            mask_credentials(&mut source);
            fence_text_values(&mut source, &fence);
            let passages: Vec<_> = hit
                .passages
                .iter()
                .map(|ko| memory_passage_json(ko, &fence))
                .collect();
            json!({"source_id":source,"source_key":hit.source_key,"score":hit.score,"passages":passages})
        })
        .collect();
    let mut response = json!({"sources":sources,"fence":fence.json()});
    if args.get("diagnostics").and_then(J::as_bool) == Some(true) {
        response["diagnostics"] = json!(diagnostics);
    }
    Ok(response)
}

pub(crate) fn tool_walk_memory_context(k: &Kernel, args: &J) -> Result<J, String> {
    let query: aikoql_kernel::MemoryContextQuery =
        serde_json::from_value(args.clone()).map_err(|_| "invalid memory context query")?;
    let result = k
        .walk_memory_context(subject_of(args), &query)
        .map_err(|e| e.to_string())?;
    let fence = Fence::new();
    let nodes:Vec<_>=result.nodes.into_iter().map(|node| {
        let mut entities=json!(node.shared_entities);
        mask_credentials(&mut entities);
        fence_text_values(&mut entities,&fence);
        json!({"evidence":memory_passage_json(&node.evidence,&fence),"source_key":node.source_key,"parent_koid":node.parent_koid.map(|id|id.to_hex()),"relation":node.relation,"hop":node.hop,"shared_entities":entities})
    }).collect();
    Ok(json!({"nodes":nodes,"fence":fence.json()}))
}

pub(crate) fn tool_assess_memory_evidence(k: &Kernel, args: &J) -> Result<J, String> {
    let query: aikoql_kernel::MemoryAssessmentQuery =
        serde_json::from_value(args.clone()).map_err(|_| "invalid memory assessment query")?;
    let result = k
        .assess_memory_evidence(subject_of(args), &query)
        .map_err(|e| e.to_string())?;
    let mut response = json!(result);
    mask_credentials(&mut response);
    Ok(response)
}
