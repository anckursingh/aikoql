//! MCP tool implementations — extracted from main.rs (R7 modularization).
//! No behavior changes.

use crate::{
    discover_ontology_with, json, Arc, HashMap, Kernel, KnowledgeContext, KnowledgeObject,
    LifecycleState, Metadata, Mutex, SecurityDescriptor, Subject, Value, J, KOID, ONTOLOGY_TYPE,
};
use std::sync::LazyLock;

use crate::session::*;
/// Serializes service ontology writers while they select the active scope head
/// and publish. Storage excludes a second writer process; the kernel still
/// checks same-object expected versions under its own write lock.
pub(crate) static ONTOLOGY_WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());
/// The one indexed project, for a lookup that does not name it: an agent cannot be expected to know a 32-character id.
/// Nothing indexed, or several, is an error that says what to do.
fn only_indexed_project(k: &Kernel, args: &J) -> Result<String, String> {
    let snaps = k
        .scan_by_type(&subject_of(args), "aikoql:ingested-directory")
        .map_err(|e| e.to_string())?;
    match snaps.as_slice() {
        [] => Err("no project is indexed here: run `aikoql ingest-dir . <db>` first (see docs/AGENT-SETUP.md)".into()),
        [one] => Ok(one.koid.to_hex()),
        many => Err(format!(
            "several projects are indexed here, pass `koid`: {}",
            many.iter()
                .map(|ko| format!(
                    "{} ({})",
                    ko.koid.to_hex(),
                    match ko.properties.get("source_path") {
                        Some(Value::Text(t)) => t.as_str(),
                        _ => "?",
                    }
                ))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

pub(crate) fn tool_compile_context(k: &Kernel, args: &J, db_path: &str) -> Result<J, String> {
    // `koid` is optional when exactly one project is indexed
    let found;
    let (args, hex) = match args.get("koid").and_then(|v| v.as_str()) {
        Some(h) => (args, h),
        None => {
            found = only_indexed_project(k, args)?;
            let mut with = args.clone();
            with["koid"] = json!(found);
            return tool_compile_context_inner(k, &with, db_path, &found);
        }
    };
    tool_compile_context_inner(k, args, db_path, hex)
}

fn tool_compile_context_inner(k: &Kernel, args: &J, db_path: &str, hex: &str) -> Result<J, String> {
    let task = args
        .get("task")
        .and_then(|v| v.as_str())
        .ok_or("missing: task")?;
    let token_budget: usize = args
        .get("token_budget")
        .and_then(|v| v.as_u64())
        .unwrap_or(2000) as usize;

    // The snapshot object is read once (it holds the whole IR and every embedding: decoding it costs tens of ms).
    let snapshot = KOID::from_hex(hex)
        .ok()
        .and_then(|koid| k.get(KnowledgeContext::from(subject_of(args)), &koid).ok());
    let ir = match &snapshot {
        Some(ko) => cache_get_or_load(
            &IR_CACHE,
            (ir_cache_key(hex, &subject_of(args)), ko.commit_ts),
            2,
            || get_ir_for_koid(k, args, db_path),
        )?,
        None => Arc::new(get_ir_for_koid(k, args, db_path)?),
    };
    // v0.3 K5: append matched agent experiences — prior runs the caller is
    // allowed to read, gated by reuse conditions and ranked by confidence.
    // Bounded by `limit`; the IR budget governs the core package.
    //
    // Read FIRST: the temporal snapshot is taken at call start. The semantic
    // leg below can take seconds on a cold/uninstalled model load, and a
    // fresh short-TTL experience must not expire behind it.
    let experiences = k
        .match_experiences(subject_of(args), task, 5)
        .map_err(|e| e.to_string())?;
    // Semantic scores: embed the task and score every stored entity
    // embedding against it. Falls back to lexical-only when no provider
    // is wired or the snapshot predates embedding support. semantic_ran
    // makes the fallback detectable in the response (§36: a disabled
    // index must not be silently absorbed).
    //
    // T-44: only snapshots carrying entity_embeddings have anything to
    // score the task against — remember'd snapshots during catch-up never
    // do (ingest alone writes them). Skip the embed otherwise: a scalar-CPU
    // forward pass (~seconds) inside the caller's socket budget is pure
    // waste (device-eval: embed ran, scored nothing, client timed out).
    let semantic_possible = snapshot
        .as_ref()
        .is_some_and(|ko| entity_embedding_bytes(ko).is_some_and(|b| !b.is_empty()));
    // The model that made this index's embeddings (absent on indexes from before it was recorded).
    let recorded_model =
        snapshot
            .as_ref()
            .and_then(|ko| match ko.properties.get("embedding_model") {
                Some(Value::Text(t)) => Some(t.clone()),
                _ => None,
            });
    // Why the answer is keyword-only, when it is: never leave the caller guessing.
    let (semantic, semantic_ran, semantic_note) = if !semantic_possible {
        (
            None,
            false,
            Some(
                "this index has no embeddings (it was ingested without an embedding model)"
                    .to_string(),
            ),
        )
    } else if let Err(why) =
        semantic_compatibility(recorded_model.as_deref(), k.embedding_identity().as_deref())
    {
        (None, false, Some(why))
    } else {
        match crate::tools::query::embed_query(k, task) {
            (Some(task_emb), _) if !task_emb.is_empty() => {
                match semantic_scores(k, args, &task_emb) {
                    Some(scores) => (Some(scores), true, None),
                    None => (
                        None,
                        false,
                        Some("the index's stored embeddings could not be read".to_string()),
                    ),
                }
            }
            (Some(_), _) => (
                None,
                false,
                Some("the embedding model returned an empty vector".to_string()),
            ),
            (None, why) => (None, false, why),
        }
    };

    // Compile context package — cached per (task, budget, knowledge hash,
    // semantic fingerprint) so re-asked contexts are served without
    // recompiling (5 min TTL).
    let pkg = aikoql_ingestion::compile_context_cached_semantic(
        task,
        &ir,
        token_budget,
        300,
        semantic.as_ref(),
    );
    let mut md = aikoql_ingestion::render_context_markdown(&pkg);

    let mut experience_json = Vec::new();
    if !experiences.is_empty() {
        let mut section = String::from("\n## Previous Agent Experience\n\n");
        for (ko, score) in &experiences {
            let txt = |key: &str| match ko.properties.get(key) {
                Some(Value::Text(s)) => s.clone(),
                _ => String::new(),
            };
            let confidence = ko.confidence_context().map(|c| c.score).unwrap_or(0.0);
            section.push_str(&format!(
                "- **{}** (confidence {:.2}, reuse score {:.2})\n  - Goal: {}\n  - Action: {}\n  - Outcome: {}\n  - Lesson: {}\n",
                txt("actor"),
                confidence,
                score,
                txt("goal"),
                txt("action"),
                txt("outcome"),
                txt("lesson"),
            ));
            experience_json.push(json!({
                "koid": ko.koid.to_hex(),
                "score": score,
                "actor": txt("actor"),
                "goal": txt("goal"),
                "action": txt("action"),
                "outcome": txt("outcome"),
                "lesson": txt("lesson"),
                "confidence": confidence
            }));
        }
        md.push_str(&section);
    }

    let mut out = serde_json::json!({
        "context_markdown": md,
        "koid": hex,
        "task": task,
        "token_budget": token_budget,
        "semantic": semantic_ran,
        "experiences": experience_json,
    });
    if let Some(note) = semantic_note {
        out["semantic_note"] = serde_json::Value::String(note);
    }
    // An index lags the working tree: say what this answer was built from and when, so the agent can
    // decide whether to trust it (compare `source_revision` with the checkout's HEAD, or re-index).
    if let Some(ko) = &snapshot {
        let text = |key: &str| match ko.properties.get(key) {
            Some(Value::Text(t)) => json!(t),
            _ => J::Null,
        };
        out["index"] = json!({
            "source_path": text("source_path"),
            "source_revision": text("source_revision"),
            "indexed_at_ms": crate::helpers::commit_ts_millis(ko.commit_ts),
        });
    }
    // the structured package is about three times the size of the markdown and an
    // agent reading the markdown does not need it: `include_package: false` leaves it out
    if args
        .get("include_package")
        .and_then(|v| v.as_bool())
        .unwrap_or(true)
    {
        out["package"] =
            serde_json::to_value(&pkg).map_err(|e| format!("serialize package: {}", e))?;
    }
    Ok(out)
}

/// Cosine similarity of every stored entity embedding against the task
/// embedding, keyed "document_id::name" for compile_context_semantic.
/// The snapshot's `entity_embeddings` property is read once per directory
/// KO and cached in-process (parsing a ~10MB JSON string per call would
/// dominate the request).
pub(crate) type EmbeddingMap = HashMap<String, Vec<f32>>;

/// The snapshot's entity vectors: the binary property, or the JSON text older snapshots carry.
fn entity_embedding_bytes(ko: &aikoql_kernel::knowledge::kom::KnowledgeObject) -> Option<&[u8]> {
    match (
        ko.properties.get("entity_embeddings_f16"),
        ko.properties.get("entity_embeddings"),
    ) {
        (Some(Value::Bytes(b)), _) => Some(b),
        (_, Some(Value::Text(t))) => Some(t.as_bytes()),
        _ => None,
    }
}

pub(crate) fn semantic_scores(
    k: &Kernel,
    args: &J,
    task_emb: &[f32],
) -> Option<HashMap<String, f32>> {
    static EMB_CACHE: LazyLock<Mutex<HashMap<String, Arc<EmbeddingMap>>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    let hex = args.get("koid")?.as_str()?;
    // Cache hit: score directly. The guard must never span the kernel call
    // or the insert below — std Mutex is not reentrant, and a nested lock
    // on the same mutex self-deadlocks, wedging every later request.
    // justified: Mutex poison is unrecoverable
    if let Some(map) = EMB_CACHE.lock().unwrap().get(hex).cloned() {
        return Some(score_map(map, task_emb));
    }
    let koid = KOID::from_hex(hex).ok()?;
    let ctx = KnowledgeContext::from(subject_of(args));
    let ko = k.get(ctx, &koid).ok()?;
    // none: snapshot predates semantic ingest → lexical-only
    let parsed = aikoql_ingestion::decode_embeddings(entity_embedding_bytes(&ko)?)?;
    let arc = Arc::new(parsed);
    EMB_CACHE
        .lock()
        // justified: Mutex poison is unrecoverable
        .unwrap()
        .insert(hex.to_string(), arc.clone());
    Some(score_map(arc, task_emb))
}

/// An index is scored only with the model that made its embeddings: another
/// model of the same size gives plausible-looking, meaningless similarities.
/// An unrecorded or unknown identity (older index, provider that cannot say) is allowed.
fn semantic_compatibility(recorded: Option<&str>, served: Option<&str>) -> Result<(), String> {
    match (recorded.filter(|r| !r.is_empty()), served.filter(|s| !s.is_empty())) {
        (Some(r), Some(s)) if r != s => Err(format!(
            "keyword-only: this index was embedded with {r} but the server embeds questions with {s}; \
             serve with {r}, or re-ingest with {s}"
        )),
        _ => Ok(()),
    }
}

/// Cached values by (name, version), oldest first.
pub(crate) type KeyedCache<T> = Mutex<Vec<((String, u64), Arc<T>)>>;

/// A small most-recent-first cache keyed by (name, version): a hit returns the stored value, a different version
/// loads again, and at most `cap` entries are kept (the oldest goes first). A failed load stores nothing.
pub(crate) fn cache_get_or_load<T>(
    cache: &KeyedCache<T>,
    key: (String, u64),
    cap: usize,
    load: impl FnOnce() -> Result<T, String>,
) -> Result<Arc<T>, String> {
    // justified: Mutex poison is unrecoverable
    if let Some((_, v)) = cache.lock().unwrap().iter().find(|(k, _)| *k == key) {
        return Ok(v.clone());
    }
    let value = Arc::new(load()?);
    // justified: Mutex poison is unrecoverable
    let mut c = cache.lock().unwrap();
    c.push((key, value.clone()));
    while c.len() > cap {
        c.remove(0);
    }
    Ok(value)
}

/// The parsed IR of a snapshot, kept per (koid, commit time): parsing a 36,000-entity IR cost about 85 ms on every
/// lookup. Any re-ingest or update changes the commit time, so the cache can never serve older knowledge.
/// The parsed-index cache is process-wide, so its key names the caller as well as the project: an entry one subject loaded is never served to another (the
/// lookup is already gated on the caller being able to read the snapshot; this keeps it right if that gate ever moves).
pub(crate) fn ir_cache_key(hex: &str, subject: &crate::Subject) -> String {
    format!(
        "{hex}\u{1}{}\u{1}{}",
        subject.tenant.as_deref().unwrap_or(""),
        subject.name
    )
}

static IR_CACHE: LazyLock<KeyedCache<aikoql_ingestion::KnowledgeIr>> =
    LazyLock::new(|| Mutex::new(Vec::new()));

pub(crate) fn score_map(map: Arc<EmbeddingMap>, task_emb: &[f32]) -> HashMap<String, f32> {
    map.iter()
        .map(|(key, emb)| {
            (
                key.clone(),
                aikoql_ingestion::cosine_similarity(task_emb, emb),
            )
        })
        .collect()
}

// A8: Change Reconciliation — git diff → affected entities → impact report.
pub(crate) fn tool_reconcile(k: &Kernel, args: &J, db_path: &str) -> Result<J, String> {
    let hex = args
        .get("koid")
        .and_then(|v| v.as_str())
        .ok_or("missing: koid")?;
    let files: Vec<String> = args
        .get("files")
        .and_then(|v| v.as_array())
        .ok_or("missing: files")?
        .iter()
        .filter_map(|v| v.as_str().map(String::from))
        .collect();

    let ir = get_ir_for_koid(k, args, db_path)?;

    let report = aikoql_ingestion::reconcile(&files, &ir);
    let report_json =
        serde_json::to_value(&report).map_err(|e| format!("serialize report: {}", e))?;
    Ok(serde_json::json!({
        "report": report_json,
        "koid": hex,
    }))
}

// A9: Connector Bridge — convert connector metadata into KnowledgeIr.
pub(crate) fn tool_connector_bridge(_k: &Kernel, args: &J) -> Result<J, String> {
    let connector_type = args
        .get("connector_type")
        .and_then(|v| v.as_str())
        .ok_or("missing: connector_type")?;
    let label = args
        .get("label")
        .and_then(|v| v.as_str())
        .unwrap_or("default");

    let raw_tables = args.get("tables").and_then(|v| v.as_array());
    let raw_refs = args.get("references").and_then(|v| v.as_array());

    let meta = if let Some(tables) = raw_tables {
        // Parse tables from JSON
        let containers: Vec<aikoql_ingestion::ContainerInfo> = tables
            .iter()
            .map(|t| {
                let name = t["name"].as_str().unwrap_or("unknown").to_string();
                let fields: Vec<aikoql_ingestion::FieldInfo> = t["fields"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .map(|f| aikoql_ingestion::FieldInfo {
                                name: f["name"].as_str().unwrap_or("?").to_string(),
                                data_type: f["data_type"].as_str().unwrap_or("text").to_string(),
                                is_primary_key: f["is_primary_key"].as_bool().unwrap_or(false),
                                nullable: f["nullable"].as_bool().unwrap_or(true),
                                is_unique: f["is_unique"].as_bool().unwrap_or(false),
                                ..Default::default()
                            })
                            .collect()
                    })
                    // justified: absent fields array → empty field list
                    .unwrap_or_default();
                aikoql_ingestion::ContainerInfo {
                    name,
                    fields,
                    row_count: t["row_count"].as_u64(),
                    ..Default::default()
                }
            })
            .collect();

        let references: Vec<aikoql_ingestion::ReferenceInfo> = raw_refs
            .map(|a| {
                a.iter()
                    .map(|r| aikoql_ingestion::ReferenceInfo {
                        from_container: r["from_container"].as_str().unwrap_or("?").to_string(),
                        from_fields: r["from_fields"]
                            .as_array()
                            .map(|a| {
                                a.iter()
                                    .filter_map(|v| v.as_str().map(String::from))
                                    .collect()
                            })
                            // justified: absent from_fields array → empty field list
                            .unwrap_or_default(),
                        to_container: r["to_container"].as_str().unwrap_or("?").to_string(),
                        to_fields: r["to_fields"]
                            .as_array()
                            .map(|a| {
                                a.iter()
                                    .filter_map(|v| v.as_str().map(String::from))
                                    .collect()
                            })
                            // justified: absent to_fields array → empty field list
                            .unwrap_or_default(),
                        name: r["name"].as_str().map(String::from),
                    })
                    .collect()
            })
            // justified: absent references array → empty list
            .unwrap_or_default();

        aikoql_ingestion::ConnectorMetadata {
            connector_type: connector_type.to_string(),
            label: label.to_string(),
            containers,
            references,
            version: None,
            ..Default::default()
        }
    } else {
        // ponytail: empty metadata for unknown schemas — agent should call
        // connector's own introspection tool first
        aikoql_ingestion::ConnectorMetadata {
            connector_type: connector_type.to_string(),
            label: label.to_string(),
            ..Default::default()
        }
    };

    let ir = aikoql_ingestion::connector_metadata_to_ir(&meta);
    let ir_json =
        serde_json::to_value(&ir).map_err(|e| format!("serialize knowledge_ir: {}", e))?;
    Ok(serde_json::json!({
        "knowledge_ir": ir_json,
        "connector_type": connector_type,
        "label": label,
        "entity_count": ir.entities.len(),
        "fact_count": ir.facts.len(),
        "relation_count": ir.relations.len(),
    }))
}

// A6: Aikoql Agent Operations — 7 semantic query tools.
// All follow the same pattern: get koid → compile KnowledgeIr → run op.

pub(crate) fn get_ir_for_koid(
    k: &Kernel,
    args: &J,
    db_path: &str,
) -> Result<aikoql_ingestion::KnowledgeIr, String> {
    let hex = args
        .get("koid")
        .and_then(|v| v.as_str())
        .ok_or("missing: koid")?;
    let koid = KOID::from_hex(hex).map_err(|e| e.to_string())?;
    let ctx = KnowledgeContext::from(subject_of(args));
    let ko = k.get(ctx, &koid).map_err(|e| e.to_string())?;

    // Path 1: Document KO with sha256 → read artifact → re-compile.
    if let Some(Value::Text(sha256)) = ko.properties.get("sha256") {
        let mime_type = ko
            .properties
            .get("mime_type")
            .and_then(|v| match v {
                Value::Text(s) => Some(s.clone()),
                _ => None,
            })
            .unwrap_or_else(|| "application/octet-stream".into());
        let artifact_path = format!("{}.artifacts/{}", db_path, sha256);
        if !std::path::Path::new(&artifact_path).exists() {
            return Err(format!("artifact not found: {}", artifact_path));
        }
        let mut ir = if mime_type.contains("markdown")
            || mime_type == "text/md"
            || artifact_path.ends_with(".md")
        {
            let content = std::fs::read_to_string(&artifact_path)
                .map_err(|e| format!("read markdown: {}", e))?;
            aikoql_ingestion::compile_markdown_string(&content, Some(hex.to_string()))
                .map_err(|e| format!("markdown compile: {}", e))?
        } else if mime_type.contains("rust") || artifact_path.ends_with(".rs") {
            aikoql_ingestion::compile_rust_file(&artifact_path)
                .map_err(|e| format!("rust compile: {}", e))?
        } else {
            let asset_dir = format!("{}.assets", artifact_path);
            let doc =
                aikoql_ingestion::extract_document(&artifact_path, &mime_type, Some(&asset_dir))
                    .map_err(|e| format!("extract: {}", e))?;
            let cr =
                aikoql_ingestion::compile_document_mock_with_assets(&doc, &[], Some(&asset_dir));
            let cr_v = serde_json::to_value(&cr).map_err(|e| format!("serialize facts: {}", e))?;
            aikoql_ingestion::KnowledgeIr {
                facts: serde_json::from_value(cr_v).map_err(|e| format!("decode facts: {}", e))?,
                ..Default::default()
            }
        };
        // R8: the re-compiled IR inherits the document KO's trust level —
        // deploy_document stamps uploads Untrusted, so untrusted content
        // stays untrusted through the context pipeline.
        ir.content_trust = Some(ko.content_trust());
        return Ok(ir);
    }

    // Path 2: Direct KO with ir_json (from remember/ingest-dir) → deserialize.
    if let Some(Value::Text(ir_json)) = ko.properties.get("ir_json") {
        return serde_json::from_str(ir_json).map_err(|e| format!("deserialize ir_json: {}", e));
    }

    Err("INVALID_ARGUMENT: KO is not an ingested document or direct knowledge object — use document_ingest or ingest-dir first".into())
}

pub(crate) fn tool_explain_component(k: &Kernel, args: &J, db_path: &str) -> Result<J, String> {
    let name = args
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or("missing: name")?;
    let ir = get_ir_for_koid(k, args, db_path)?;
    let explanation = aikoql_ingestion::explain_component(name, &ir)
        .ok_or_else(|| format!("component '{}' not found", name))?;
    serde_json::to_value(&explanation).map_err(|e| format!("serialize explanation: {}", e))
}

pub(crate) fn tool_explain_decision(k: &Kernel, args: &J, db_path: &str) -> Result<J, String> {
    let name = args
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or("missing: name")?;
    let ir = get_ir_for_koid(k, args, db_path)?;
    let explanation = aikoql_ingestion::explain_decision(name, &ir)
        .ok_or_else(|| format!("decision '{}' not found", name))?;
    serde_json::to_value(&explanation).map_err(|e| format!("serialize explanation: {}", e))
}

pub(crate) fn tool_trace_requirement(k: &Kernel, args: &J, db_path: &str) -> Result<J, String> {
    let req_id = args
        .get("requirement")
        .and_then(|v| v.as_str())
        .ok_or("missing: requirement")?;
    let ir = get_ir_for_koid(k, args, db_path)?;
    let trace = aikoql_ingestion::trace_requirement(req_id, &ir);
    serde_json::to_value(&trace).map_err(|e| format!("serialize trace: {}", e))
}

pub(crate) fn tool_find_conflicts(k: &Kernel, args: &J, db_path: &str) -> Result<J, String> {
    let component = args
        .get("component")
        .and_then(|v| v.as_str())
        .ok_or("missing: component")?;
    let ir = get_ir_for_koid(k, args, db_path)?;
    let conflicts = aikoql_ingestion::find_conflicts(component, &ir);
    serde_json::to_value(&conflicts).map_err(|e| format!("serialize conflicts: {}", e))
}

pub(crate) fn tool_find_stale(k: &Kernel, args: &J, db_path: &str) -> Result<J, String> {
    let ir = get_ir_for_koid(k, args, db_path)?;
    let report = aikoql_ingestion::find_stale_documentation(&ir);
    serde_json::to_value(&report).map_err(|e| format!("serialize report: {}", e))
}

pub(crate) fn tool_validate_change(k: &Kernel, args: &J, db_path: &str) -> Result<J, String> {
    let description = args
        .get("change")
        .and_then(|v| v.as_str())
        .ok_or("missing: change")?;
    let ir = get_ir_for_koid(k, args, db_path)?;
    let validation = aikoql_ingestion::validate_change(description, &ir);
    serde_json::to_value(&validation).map_err(|e| format!("serialize validation: {}", e))
}

pub(crate) fn tool_propose_update(k: &Kernel, args: &J, db_path: &str) -> Result<J, String> {
    let action_str = args
        .get("action")
        .and_then(|v| v.as_str())
        .ok_or("missing: action")?;
    let action = match action_str {
        "add_fact" => aikoql_ingestion::ProposalAction::AddFact,
        "remove_fact" => aikoql_ingestion::ProposalAction::RemoveFact,
        "update_entity" => aikoql_ingestion::ProposalAction::UpdateEntity,
        "add_relation" => aikoql_ingestion::ProposalAction::AddRelation,
        "remove_relation" => aikoql_ingestion::ProposalAction::RemoveRelation,
        _ => return Err(format!("unknown action: {}", action_str)),
    };
    let target = args
        .get("target_entity")
        .and_then(|v| v.as_str())
        .map(String::from);
    let new_facts: Vec<String> = args
        .get("new_facts")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        // justified: absent new_facts param → empty list
        .unwrap_or_default();
    let remove_facts: Vec<String> = args
        .get("remove_facts")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        // justified: absent remove_facts param → empty list
        .unwrap_or_default();
    let new_relations: Vec<(String, String, String)> = args
        .get("new_relations")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| {
                    let arr = v.as_array()?;
                    Some((
                        arr.first()?.as_str()?.to_string(),
                        arr.get(1)?.as_str()?.to_string(),
                        arr.get(2)?.as_str()?.to_string(),
                    ))
                })
                .collect()
        })
        // justified: absent new_relations param → empty list
        .unwrap_or_default();
    let justification = args
        .get("justification")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let agent_id = args
        .get("agent_id")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_string();

    let ir = get_ir_for_koid(k, args, db_path)?;
    let proposal = aikoql_ingestion::propose_knowledge_update(
        action,
        target,
        new_facts,
        remove_facts,
        new_relations,
        justification,
        agent_id,
        &ir,
    );
    serde_json::to_value(&proposal).map_err(|e| format!("serialize proposal: {}", e))
}

pub(crate) fn tool_filter_secrets(k: &Kernel, args: &J, db_path: &str) -> Result<J, String> {
    let ir = get_ir_for_koid(k, args, db_path)?;
    let (_redacted, findings) = aikoql_ingestion::filter_secrets(&ir);
    serde_json::to_value(&findings).map_err(|e| format!("serialize findings: {}", e))
}

// ---- Agent Experience Improvements (MRFC-0040) -------------------------

/// The tenant a discovery call is confined to: the call's `tenant` argument
/// (the session forces it for a tenant-scoped caller). None = platform level,
/// the unscoped admin's view across every tenant.
fn discovery_tenant(args: &J) -> Result<Option<String>, String> {
    crate::session::reject_empty_tenant(args)?;
    Ok(args
        .get("tenant")
        .and_then(|t| t.as_str())
        .map(String::from))
}

/// Discovery reads as an elevated reader, but a tenant scope still confines
/// it: the kernel's R9 rule denies a scoped subject every other tenant's rows
/// (and untenanted ones) even with the admin role.
fn discovery_subject(tenant: &Option<String>) -> Subject {
    Subject::scoped(
        "ontology-discovery".into(),
        vec!["admin".into()],
        tenant.clone(),
    )
    // names, value types and counts leave it, never values
    .internal()
}

/// May discovery read `ko`? A tenant scope is confined by the kernel; with no tenant named, only the
/// platform view reads every tenant, and anyone else the untenanted rows.
/// Anyone but the platform view must also be able to read the object itself: discovery reads
/// unmasked (for property names), but never counts or names an object its caller may not see.
fn discovery_sees(k: &Kernel, args: &J, tenant: &Option<String>, ko: &KnowledgeObject) -> bool {
    if platform_caller(args) {
        return true;
    }
    (tenant.is_some() || ko.metadata.tenant.is_none())
        && k.get(KnowledgeContext::from(subject_of(args)), &ko.koid)
            .is_ok()
}

pub(crate) fn tool_discover_schema(k: &Kernel, args: &J) -> Result<J, String> {
    let tenant = discovery_tenant(args)?;
    let subject = discovery_subject(&tenant);
    let heads = k.scan_heads().map_err(|e| e.to_string())?;
    let mut type_info = serde_json::Map::new();
    let mut type_counts: HashMap<String, usize> = HashMap::new();
    for (koid, _ver, _ts, state) in &heads {
        if *state == LifecycleState::Deleted {
            continue;
        }
        if let Some(ko) = k
            .get(KnowledgeContext::from(subject.clone()), koid)
            .ok()
            .filter(|ko| discovery_sees(k, args, &tenant, ko))
        {
            *type_counts
                .entry(ko.metadata.type_name.clone())
                .or_insert(0) += 1;
        }
    }
    // A tenant-confined caller is told only the types it can see; the
    // platform view keeps the kernel's full type list.
    let types: Vec<String> = if tenant.is_some() || !platform_caller(args) {
        let mut t: Vec<String> = type_counts.keys().cloned().collect();
        t.sort();
        t
    } else {
        k.list_types().map_err(|e| e.to_string())?
    };
    for t in &types {
        type_info.insert(
            t.clone(),
            json!({"count": type_counts.get(t).copied().unwrap_or(0)}),
        );
    }
    Ok(json!({"types": types, "type_info": type_info, "total_types": types.len()}))
}

/// Discover an ontology from all stored Knowledge Objects (MRFC-0041).
pub(crate) fn tool_discover_ontology(k: &Kernel, args: &J) -> Result<J, String> {
    let tenant = discovery_tenant(args)?;
    let subject = discovery_subject(&tenant);
    // `preview`: return the proposal and write nothing (the Studio shows it
    // for review before an explicit save).
    let preview = args
        .get("preview")
        .and_then(|p| p.as_bool())
        .unwrap_or(false);
    let heads = k.scan_heads().map_err(|e| e.to_string())?;
    let mut kos: Vec<KnowledgeObject> = Vec::new();
    for (koid, _ver, _ts, state) in &heads {
        if *state == LifecycleState::Deleted {
            continue;
        }
        if let Ok(ko) = k.get(KnowledgeContext::from(subject.clone()), koid) {
            if discovery_sees(k, args, &tenant, &ko) {
                kos.push(ko);
            }
        }
    }
    let (mut def, excluded) =
        discover_ontology_with(&kos, &crate::sources::reserved::admitted_in_kb(k));
    let (excluded, excluded_cut) = crate::sources::reserved::listed_kb(&excluded);
    def.origin = Some(aikoql_kernel::OntologyOrigin::Discovered);
    let summary = |saved: bool, koid: Option<String>, version: Option<u64>, changed: bool| {
        json!({
            "saved": saved,
            "preview": preview,
            "changed": changed,
            "koid": koid,
            "version": version,
            "tenant": tenant,
            "namespace": def.namespace,
            "classes": def.classes.len(),
            "relationships": def.relationships.len(),
            "mappings": def.mappings.len(),
            "types_discovered": def.classes.keys().cloned().collect::<Vec<_>>(),
            "excluded": excluded,
            "excluded_cut": excluded_cut,
        })
    };
    if preview {
        return Ok(summary(false, None, None, false));
    }
    let _ontology_write = ONTOLOGY_WRITE.lock().unwrap_or_else(|e| e.into_inner());
    crate::http::refuse_newer_ontology_in_scope(k, tenant.as_deref())?;
    // nothing to discover: an ontology without classes is not an ontology
    if def.classes.is_empty() {
        return Ok(summary(false, None, None, false));
    }
    // Re-discovery updates the scope's existing auto-discovered Ontology KO
    // in place (CAS on its version); identical content writes nothing.
    let existing = k
        .scan_by_type(&subject, ONTOLOGY_TYPE)
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter(|ko| {
            ko.metadata.tags.iter().any(|t| t == "auto-discovered") && ko.metadata.tenant == tenant
        })
        .max_by_key(|ko| ko.commit_ts);
    // replacing a discovered ontology this build cannot read would drop whatever definitions it holds,
    // unseen: discovery refuses, and an explicit publish is the way over it
    let head = match &existing {
        Some(ko) => Some(
            aikoql_kernel::OntologyDef::decode(&ko.properties).map_err(|e| {
                format!(
                    "the discovered ontology {} cannot be read ({e}); repair it, or publish over it explicitly, before discovering again",
                    ko.koid.to_hex()
                )
            })?,
        ),
        None => None,
    };
    // definitions someone added to the discovered ontology stay while what they read still exists
    let mut sections_dropped = false;
    if let Some(head) = head.clone().filter(|h| {
        !(h.terms.is_empty()
            && h.metrics.is_empty()
            && h.dimensions.is_empty()
            && h.rules.is_empty()
            && h.constraints.is_empty()
            && h.crosswalks.is_empty())
    }) {
        def.terms = head.terms;
        def.metrics = head.metrics;
        def.dimensions = head.dimensions;
        def.rules = head.rules;
        def.constraints = head.constraints;
        // adopted crosswalks are operator-approved joins: rediscovery never drops them, and the
        // stored version that section requires rides along
        def.crosswalks = head.crosswalks;
        def.schema_version = head.schema_version;
        if def.validate().is_err() {
            sections_dropped = true;
            def.terms.clear();
            def.metrics.clear();
            def.dimensions.clear();
            def.rules.clear();
            def.constraints.clear();
            def.crosswalks.clear();
        }
    }
    let summary = |saved: bool, koid: Option<String>, version: Option<u64>, changed: bool| {
        let mut j = summary(saved, koid, version, changed);
        j["sections_dropped"] = json!(sections_dropped);
        j
    };
    let props = def.to_property_map();
    if let Some(ko) = &existing {
        // the server's version number is not part of what discovery found
        let mut stored = ko.properties.clone();
        stored.remove("semantic_version");
        if stored == props {
            return Ok(summary(
                true,
                Some(ko.koid.to_hex()),
                Some(ko.version),
                false,
            ));
        }
    }
    // what the change breaks outside the ontology, against the version it replaces
    let changes = head
        .as_ref()
        .map(|old| aikoql_kernel::knowledge::evolution::classify(old, &def).changes)
        .unwrap_or_default();
    let (dependents, dependents_truncated) =
        crate::tools::governance::dependents(k, &subject, tenant.as_deref(), &changes)?;
    let mut publication = aikoql_kernel::knowledge::governance::Publication::direct(
        subject.clone(),
        existing.as_ref().map(|ko| ko.koid),
        existing.as_ref().map_or(0, |ko| ko.version),
        Metadata {
            type_name: ONTOLOGY_TYPE.into(),
            tenant: tenant.clone(),
            schema_version: 1,
            tags: vec!["auto-discovered".into()],
        },
        props,
    );
    // readable by everyone in the scope, like a saved ontology: reviewers certify it there
    publication.security = Some(SecurityDescriptor {
        owner: "system".into(),
        acl: vec![aikoql_kernel::AclEntry {
            principal: "*".into(),
            action: aikoql_kernel::Action::Read,
            effect: aikoql_kernel::Effect::Allow,
        }],
        classification: None,
    });
    publication.note = Some("Auto-discovered from stored Knowledge Objects".into());
    // the server checks a save runs, reported: discovery describes what is stored, so what the
    // sources' schemas or the caller's property rules say about it never refuses it
    let mut found = def.diagnostics();
    found.extend(crate::sources::checks::check(
        k,
        &subject,
        tenant.as_deref(),
        &def,
    )?);
    crate::observability::record_ontology_findings(&found);
    let warnings: Vec<String> = found.iter().map(ToString::to_string).collect();
    publication.decision.kind = "rediscover".into();
    publication.decision.policy = aikoql_kernel::knowledge::governance::DISCOVERY_POLICY.into();
    publication.dependents = dependents;
    publication.dependents_truncated = dependents_truncated;
    let r = k.publish_ontology(publication);
    crate::observability::record_governance("rediscover", r.is_ok());
    let r = r.map_err(|e| e.to_string())?;
    // S-8 (POC-4): republish the compile-time registries right away — the
    // query editor resolves the new classes without a server restart. A
    // tenant's ontology governs only that tenant's queries.
    crate::http::refresh_ontologies(k);
    let mut out = summary(true, Some(r.koid.to_hex()), Some(r.version), true);
    out["semantic_version"] = json!(r.semantic_version);
    out["impact"] = json!(r.impact.to_hex());
    out["decision"] = json!(r.decision.to_hex());
    out["warnings"] = json!(warnings);
    Ok(out)
}

/// POST /api/v1/ontology/validate — check the scope's active ontology, or a draft `definition`,
/// without saving anything: its diagnostics (as the caller's property rules see it), every
/// metric's type, and the lineage of one `metric` when asked.
pub(crate) fn tool_validate_ontology(k: &Kernel, args: &J) -> Result<J, String> {
    use aikoql_kernel::knowledge::diagnostics::Severity;
    use aikoql_kernel::knowledge::metric::Kind;
    let tenant = discovery_tenant(args)?;
    let mut subject = subject_of(args);
    subject.tenant = tenant.clone();
    let props = match args.get("definition") {
        Some(d) if d.is_object() => crate::helpers::parse_properties(&json!({ "properties": d }))?,
        Some(_) => return Err("bad argument: definition must be an ontology object".into()),
        None => match crate::http::active_ontology_for(k, tenant.as_deref()) {
            Some((ko, _)) => ko.properties,
            None => return Ok(json!({"active": null})),
        },
    };
    let def =
        aikoql_kernel::OntologyDef::decode(&props).map_err(|e| format!("invalid ontology: {e}"))?;
    let mut diags = def.diagnostics();
    // the structural checks that predate diagnostic codes refuse outright
    if !diags.iter().any(|d| d.severity() == Severity::Error) {
        def.validate()
            .map_err(|e| format!("invalid ontology: {e}"))?;
    }
    diags.extend(crate::sources::checks::check(
        k,
        &subject,
        tenant.as_deref(),
        &def,
    )?);
    crate::observability::record_ontology_findings(&diags);
    let diagnostics: Vec<J> = diags
        .iter()
        .map(|d| {
            json!({
                "code": d.code(),
                "severity": d.severity().as_str(),
                "section": d.section(),
                "item": d.element(),
                "message": d.to_string(),
                "remediation": d.remediation(),
            })
        })
        .collect();
    let metric_types: serde_json::Map<String, J> = def
        .metric_types()
        .into_iter()
        .map(|(id, t)| {
            let (kind, shape) = match t.kind {
                Kind::Int => ("int", None),
                Kind::Decimal { precision, scale } => ("decimal", Some((precision, scale))),
                Kind::Float => ("float", None),
                Kind::Text => ("text", None),
                Kind::Bool => ("bool", None),
                Kind::Date => ("date", None),
                Kind::Timestamp => ("timestamp", None),
                Kind::Null => ("null", None),
            };
            let mut j = json!({
                "kind": kind,
                "unit": t.unit,
                "currency": t.currency,
                "nullable": t.nullable,
            });
            if let Some((p, s)) = shape {
                j["precision"] = json!(p);
                j["scale"] = json!(s);
            }
            (id, j)
        })
        .collect();
    let health = aikoql_kernel::knowledge::ontology_health::evaluate_ontology_health(&def);
    let valid = !diags.iter().any(|d| d.severity() == Severity::Error);
    let mut out = json!({
        "valid": valid,
        "diagnostics": diagnostics,
        "metric_types": metric_types,
        "health": health,
    });
    if !valid {
        out["health_note"] = json!(
            "Structural health score does not override Error diagnostics; fix diagnostics until valid=true."
        );
    }
    if let Some(id) = args.get("metric").and_then(|m| m.as_str()) {
        let l = def
            .lineage(id)
            .ok_or_else(|| format!("metric not found: {id}"))?;
        out["lineage"] = json!({
            "metric": id,
            "properties": l.properties.iter().map(|(c, p)| json!([c, p])).collect::<Vec<_>>(),
            "metrics": l.metrics,
        });
    }
    Ok(out)
}

/// GET /api/v1/ontology — the active ontology, exactly as the compiler sees
/// it (so Studio never shows one ontology while queries compile against
/// another).
pub(crate) fn tool_get_ontology(k: &Kernel, args: &J) -> Result<J, String> {
    let tenant = discovery_tenant(args)?;
    match crate::http::active_ontology_for(k, tenant.as_deref()) {
        None => Ok(json!({"active": null})),
        Some((ko, source)) => {
            let mut j = crate::helpers::ko_json(&ko);
            j["source"] = json!(source);
            // a malformed origin is reported by the decoder when the ontology loads
            if let Ok((origin, inferred)) = aikoql_kernel::knowledge::ontology::origin_of(&ko) {
                j["origin"] = json!(origin.as_str());
                j["origin_inferred"] = json!(inferred);
                if inferred {
                    let d = aikoql_kernel::knowledge::diagnostics::Diagnostic::new(
                        "ONT-MIGRATE-001",
                        Some(&ko.koid),
                        "origin",
                    )
                    .expect("a code and section in the table");
                    j["diagnostics"] = json!([{
                        "code": d.code(),
                        "severity": d.severity().as_str(),
                        "message": d.to_string(),
                    }]);
                }
            }
            Ok(j)
        }
    }
}

/// GET /api/v1/ontology/context — the active ontology summarised for an agent:
/// version/freshness, counts, class names, relationship edges and source names.
/// Read-only; the summary is bounded and never carries raw row values or secrets.
pub(crate) fn tool_ontology_context(k: &Kernel, args: &J) -> Result<J, String> {
    let tenant = discovery_tenant(args)?;
    match crate::http::active_ontology_for(k, tenant.as_deref()) {
        None => Ok(json!({"active": null})),
        Some((ko, source)) => {
            let def = aikoql_kernel::OntologyDef::decode(&ko.properties)
                .map_err(|e| format!("the active ontology cannot be read: {e}"))?;
            Ok(ontology_context_json(
                &ko.koid.to_hex(),
                ko.version,
                ko.commit_ts,
                source,
                &def,
            ))
        }
    }
}

/// The JSON an agent reads for `ontology_context`, kept pure so a unit test can
/// pin the counts and names without a live kernel.
fn ontology_context_json(
    koid_hex: &str,
    version: u64,
    commit_ts: u64,
    source: &str,
    def: &aikoql_kernel::OntologyDef,
) -> J {
    use std::collections::BTreeSet;
    let mut classes: Vec<String> = def.classes.keys().cloned().collect();
    classes.sort();
    let mut relationships: Vec<J> = def
        .relationships
        .values()
        .map(|r| {
            json!({
                "name": r.name,
                "domain": r.domain,
                "range": r.range,
                "cardinality": r.cardinality.as_ref().map(|c| c.as_str().to_string()),
            })
        })
        .collect();
    relationships.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    let sources: Vec<String> = def
        .mappings
        .iter()
        .map(|m| m.source.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut domains = BTreeSet::new();
    let mut classifications = BTreeSet::new();
    let mut sensitivities = BTreeSet::new();
    for c in def.classes.values() {
        if let Some(d) = &c.domain {
            domains.insert(d.clone());
        }
        if let Some(cl) = &c.classification {
            classifications.insert(cl.clone());
        }
        if let Some(s) = &c.sensitivity {
            sensitivities.insert(s.clone());
        }
    }
    for p in def.property_defs.values() {
        if let Some(cl) = &p.classification {
            classifications.insert(cl.clone());
        }
        if let Some(s) = &p.sensitivity {
            sensitivities.insert(s.clone());
        }
    }
    for m in &def.mappings {
        if let Some(d) = &m.domain {
            domains.insert(d.clone());
        }
        if let Some(cl) = &m.classification {
            classifications.insert(cl.clone());
        }
        if let Some(s) = &m.sensitivity {
            sensitivities.insert(s.clone());
        }
    }
    let class_properties: usize = def.classes.values().map(|c| c.properties.len()).sum();
    json!({
        "active": true,
        "koid": koid_hex,
        "version": version,
        "as_of": commit_ts,
        "namespace": def.namespace,
        "label": def.version,
        "source": source,
        "counts": {
            "classes": def.classes.len(),
            "properties": def.property_defs.len(),
            "class_properties": class_properties,
            "relationships": def.relationships.len(),
            "mappings": def.mappings.len(),
            "terms": def.terms.len(),
            "metrics": def.metrics.len(),
            "dimensions": def.dimensions.len(),
            "rules": def.rules.len(),
            "constraints": def.constraints.len(),
            "crosswalks": def.crosswalks.len(),
        },
        "classes": classes,
        "relationships": relationships,
        "sources": sources,
        "policy_metadata": {
            "domains": domains.into_iter().collect::<Vec<_>>(),
            "classifications": classifications.into_iter().collect::<Vec<_>>(),
            "sensitivities": sensitivities.into_iter().collect::<Vec<_>>(),
        },
    })
}

/// POST /api/v1/ontology/search — names a query matches across the active
/// ontology (classes, properties, relationships, metrics, dimensions, terms,
/// sources), so an agent can discover canonical names before planning a query.
pub(crate) fn tool_ontology_search(k: &Kernel, args: &J) -> Result<J, String> {
    let tenant = discovery_tenant(args)?;
    let query = args
        .get("query")
        .and_then(|q| q.as_str())
        .map(str::to_lowercase)
        .unwrap_or_default();
    match crate::http::active_ontology_for(k, tenant.as_deref()) {
        None => Ok(json!({"active": null, "query": query})),
        Some((ko, _)) => {
            let def = aikoql_kernel::OntologyDef::decode(&ko.properties)
                .map_err(|e| format!("the active ontology cannot be read: {e}"))?;
            Ok(ontology_search_json(&def, &query))
        }
    }
}

fn ontology_search_json(def: &aikoql_kernel::OntologyDef, query: &str) -> J {
    let q = query.to_lowercase();
    let hits = |s: &str| s.to_lowercase().contains(&q);
    let mut classes: Vec<J> = def
        .classes
        .values()
        .filter(|c| hits(&c.name) || c.description.as_deref().is_some_and(hits))
        .map(|c| json!({"class": c.name, "description": c.description}))
        .collect();
    classes.sort_by(|a, b| a["class"].as_str().cmp(&b["class"].as_str()));
    let mut properties: Vec<String> = def
        .property_defs
        .keys()
        .filter(|p| hits(p))
        .cloned()
        .collect();
    properties.sort();
    let mut relationships: Vec<J> = def
        .relationships
        .values()
        .filter(|r| hits(&r.name))
        .map(|r| json!({"name": r.name, "domain": r.domain, "range": r.range}))
        .collect();
    relationships.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    let mut metrics: Vec<String> = def
        .metrics
        .iter()
        .filter(|m| hits(&m.id) || hits(&m.name))
        .map(|m| m.id.clone())
        .collect();
    metrics.sort();
    let mut dimensions: Vec<String> = def
        .dimensions
        .iter()
        .filter(|d| hits(&d.id) || hits(&d.name))
        .map(|d| d.id.clone())
        .collect();
    dimensions.sort();
    let mut terms_matched = Vec::new();
    let mut alias_classes = std::collections::BTreeSet::new();
    for t in &def.terms {
        let matched = hits(&t.id)
            || hits(&t.label)
            || t.description.as_deref().is_some_and(hits)
            || t.aliases.iter().any(|a| hits(&a.text));
        if matched {
            terms_matched.push(t.id.clone());
            if matches!(
                t.status,
                aikoql_kernel::knowledge::definitions::DefinitionStatus::Certified
                    | aikoql_kernel::knowledge::definitions::DefinitionStatus::Published
            ) {
                if let aikoql_kernel::knowledge::definitions::SemanticRef::Class(ref cname) =
                    t.refers_to
                {
                    alias_classes.insert(cname.clone());
                }
            }
        }
    }
    terms_matched.sort();
    let terms = terms_matched;
    let existing_classes: std::collections::BTreeSet<String> = classes
        .iter()
        .filter_map(|c| c["class"].as_str().map(str::to_string))
        .collect();
    for cname in alias_classes {
        if !existing_classes.contains(&cname) {
            if let Some(c) = def.classes.get(&cname) {
                classes.push(json!({"class": c.name, "description": c.description}));
            }
        }
    }
    classes.sort_by(|a, b| a["class"].as_str().cmp(&b["class"].as_str()));
    let sources: Vec<String> = def
        .mappings
        .iter()
        .filter(|m| hits(&m.source) || hits(&m.class) || hits(&m.physical_type))
        .map(|m| m.source.clone())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    json!({
        "active": true,
        "query": query,
        "classes": classes,
        "properties": properties,
        "relationships": relationships,
        "metrics": metrics,
        "dimensions": dimensions,
        "terms": terms,
        "sources": sources,
    })
}

/// POST /api/v1/ontology/describe — one class, with its properties, identity,
/// relationship edges and source mappings, bounded and read-only.
pub(crate) fn tool_describe_class(k: &Kernel, args: &J) -> Result<J, String> {
    let tenant = discovery_tenant(args)?;
    let class = args
        .get("class")
        .and_then(|c| c.as_str())
        .ok_or("missing argument: class")?;
    match crate::http::active_ontology_for(k, tenant.as_deref()) {
        None => Ok(json!({"active": null, "class": class, "found": false})),
        Some((ko, _)) => {
            let def = aikoql_kernel::OntologyDef::decode(&ko.properties)
                .map_err(|e| format!("the active ontology cannot be read: {e}"))?;
            let mut out = describe_class_json(&def, class);
            // P1-1: attach each mapping's recorded import freshness (run id, truncated, counts),
            // when a source import recorded one — never invented.
            let subject = {
                let s = crate::Subject::with_roles("describe-class", &["admin"]).internal();
                match &tenant {
                    Some(t) => s.in_tenant(t.clone()),
                    None => s,
                }
            };
            if let Some(arr) = out.get_mut("mappings").and_then(|m| m.as_array_mut()) {
                for m in arr {
                    if let (Some(source), Some(pt)) = (
                        m.get("source").and_then(|s| s.as_str()),
                        m.get("physical_type").and_then(|p| p.as_str()),
                    ) {
                        if let Some(mut fresh) =
                            crate::sources::import::container_freshness(k, &subject, source, pt)
                        {
                            // P1-1: a `cached` mapping past its TTL is reported stale.
                            let ttl = m.get("ttl_secs").and_then(|v| v.as_u64());
                            if m.get("storage").and_then(|s| s.as_str()) == Some("cached")
                                && crate::sources::import::freshness_is_stale(
                                    &fresh,
                                    ttl,
                                    crate::sources::import::now_ms(),
                                )
                            {
                                fresh["stale"] = json!(true);
                            }
                            m["freshness"] = fresh;
                        }
                    }
                }
            }
            Ok(out)
        }
    }
}

fn describe_class_json(def: &aikoql_kernel::OntologyDef, class: &str) -> J {
    let Some(c) = def.classes.get(class) else {
        return json!({"class": class, "found": false});
    };
    let mut properties: Vec<J> = c
        .properties
        .iter()
        .filter_map(|p| def.property_defs.get(p))
        .map(|p| {
            let mut j = json!({
                "name": p.name,
                "value_type": p.value_type,
                "required": p.required,
                "nullable": p.nullable,
                "unit": p.unit,
                "currency": p.currency,
            });
            if let Some(cl) = &p.classification {
                j["classification"] = json!(cl);
            }
            if let Some(s) = &p.sensitivity {
                j["sensitivity"] = json!(s);
            }
            j
        })
        .collect();
    properties.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    let mut mappings: Vec<J> = def
        .mappings
        .iter()
        .filter(|m| m.class == class)
        .map(|m| {
            let mut j = json!({
                "source": m.source,
                "physical_type": m.physical_type,
                "property_map": m.property_map,
                "identity": m.identity,
                "storage": m.storage(),
                "allow_duplicates": m.allow_duplicates,
                "links": m.links.iter().map(|l| json!({
                    "name": l.name, "column": l.column, "target_source": l.target_source,
                    "target_type": l.target_type, "target_column": l.target_column,
                })).collect::<Vec<_>>(),
            });
            if let Some(ttl) = m.ttl_secs {
                j["ttl_secs"] = json!(ttl);
            }
            if let Some(w) = &m.watermark {
                j["watermark"] = json!(w);
            }
            if let Some(d) = &m.domain {
                j["domain"] = json!(d);
            }
            if let Some(cl) = &m.classification {
                j["classification"] = json!(cl);
            }
            if let Some(s) = &m.sensitivity {
                j["sensitivity"] = json!(s);
            }
            if let Some(a) = &m.authority {
                j["authority"] = json!(a);
            }
            if !m.asserts.is_empty() {
                j["asserts"] = json!(m
                    .asserts
                    .iter()
                    .map(|a| json!({
                        "class": a.class,
                        "key_column": a.key_column,
                        "properties": a.properties,
                        "rank": a.rank,
                    }))
                    .collect::<Vec<_>>());
            }
            j
        })
        .collect();
    mappings.sort_by(|a, b| {
        a["source"]
            .as_str()
            .cmp(&b["source"].as_str())
            .then_with(|| {
                a["physical_type"]
                    .as_str()
                    .cmp(&b["physical_type"].as_str())
            })
    });
    let mut outbound: Vec<J> = def
        .relationships
        .values()
        .filter(|r| r.domain.as_deref() == Some(class))
        .map(|r| json!({"name": r.name, "range": r.range, "cardinality": r.cardinality.as_ref().map(|c| c.as_str().to_string())}))
        .collect();
    outbound.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    let mut inbound: Vec<J> = def
        .relationships
        .values()
        .filter(|r| r.range.as_deref() == Some(class))
        .map(|r| json!({"name": r.name, "domain": r.domain, "cardinality": r.cardinality.as_ref().map(|c| c.as_str().to_string())}))
        .collect();
    inbound.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    let mut out = json!({
        "class": class,
        "found": true,
        "parent": c.parent,
        "description": c.description,
        "properties": properties,
        "mappings": mappings,
        "outbound_relationships": outbound,
        "inbound_relationships": inbound,
    });
    if let Some(d) = &c.domain {
        out["domain"] = json!(d);
    }
    if let Some(cl) = &c.classification {
        out["classification"] = json!(cl);
    }
    if let Some(s) = &c.sensitivity {
        out["sensitivity"] = json!(s);
    }
    out
}

/// POST /api/v1/ontology/path — declared relationship edges and common-key join
/// hints between two classes, bounded to direct and one-hop paths.
pub(crate) fn tool_relationship_path(k: &Kernel, args: &J) -> Result<J, String> {
    let tenant = discovery_tenant(args)?;
    let from = args
        .get("from")
        .and_then(|f| f.as_str())
        .ok_or("missing argument: from")?;
    let to = args
        .get("to")
        .and_then(|t| t.as_str())
        .ok_or("missing argument: to")?;
    match crate::http::active_ontology_for(k, tenant.as_deref()) {
        None => Ok(json!({"active": null, "from": from, "to": to, "paths": []})),
        Some((ko, _)) => {
            let def = aikoql_kernel::OntologyDef::decode(&ko.properties)
                .map_err(|e| format!("the active ontology cannot be read: {e}"))?;
            Ok(relationship_path_json(&def, from, to))
        }
    }
}

fn relationship_path_json(def: &aikoql_kernel::OntologyDef, from: &str, to: &str) -> J {
    let props = |cls: &str| -> Vec<String> {
        def.classes
            .get(cls)
            .map(|c| c.properties.clone())
            .unwrap_or_default()
    };
    let mut paths: Vec<J> = Vec::new();
    for r in def.relationships.values() {
        if r.domain.as_deref() == Some(from) && r.range.as_deref() == Some(to) {
            paths.push(json!({"kind": "relationship", "edges": [r.name], "via": to}));
        }
        if r.range.as_deref() == Some(from) && r.domain.as_deref() == Some(to) {
            paths.push(
                json!({"kind": "relationship", "edges": [r.name], "reverse": true, "via": to}),
            );
        }
    }
    let left_props = props(from);
    let right_props = props(to);
    let common: Vec<&String> = left_props
        .iter()
        .filter(|p| right_props.contains(p))
        .collect();
    if !common.is_empty() {
        paths.push(json!({"kind": "join", "keys": common, "via": null}));
    }
    for first in def.relationships.values() {
        if first.domain.as_deref() != Some(from) {
            continue;
        }
        let Some(mid) = first.range.as_deref() else {
            continue;
        };
        for second in def.relationships.values() {
            if second.domain.as_deref() == Some(mid) && second.range.as_deref() == Some(to) {
                paths.push(
                    json!({"kind": "relationship", "edges": [first.name, second.name], "via": mid}),
                );
            }
        }
    }
    json!({"from": from, "to": to, "paths": paths})
}

/// POST /api/v1/ontology/plan — compile a query against the active ontology and
/// return its explain plan without reading a row.
pub(crate) fn tool_query_plan(k: &Kernel, args: &J) -> Result<J, String> {
    let _ = k;
    let query = args
        .get("query")
        .and_then(|q| q.as_str())
        .ok_or("missing argument: query")?;
    let tenant = discovery_tenant(args)?;
    // P1-5: compile with the caller's actual subject/roles instead of hardcoded admin.
    let who = args
        .get("subject")
        .and_then(|s| s.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("query-user");
    let roles: Vec<String> = args
        .get("roles")
        .and_then(|r| r.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let role_refs: Vec<&str> = roles.iter().map(String::as_str).collect();
    let subject = crate::Subject::with_roles(who, &role_refs);
    let subject = match &tenant {
        Some(t) => subject.in_tenant(t),
        None => subject,
    };
    let fallback = aikoql_kernel::OntologyRegistry::empty();
    let compiled = crate::semantic_query::compile_with_registry(
        query,
        &subject,
        tenant.as_deref(),
        crate::http::registry_for_strict(subject.tenant.as_deref().or(tenant.as_deref())),
        &fallback,
    )?;
    Ok(json!({"query": query, "plan": crate::semantic_query::explain(&compiled)}))
}

/// GET /api/v1/capability-manifest — the agent-readable tool surface, with the
/// schema list and group catalogue, so an agent can discover what it may call.
pub(crate) fn tool_capability_manifest(k: &Kernel, args: &J) -> Result<J, String> {
    let _ = k;
    let tools = crate::tool_registry::tools_list();
    let subject = subject_of(args);
    let is_admin = subject.roles.iter().any(|r| r == "admin");
    let mut limitations = vec![
        "ontology_import is proposal-only and never publishes an ontology without explicit adoption",
        "federated query pushdown is strictly read-only",
        "lossy interchange export/import refuses implicit drops and approximations",
    ];
    if !is_admin {
        limitations.push(
            "caller lacks admin role: import, adopt, publish, and administrative tools are denied",
        );
    }
    Ok(json!({
        "tools": tools["tools"],
        "groups": tools["groups"],
        "caller": {
            "tenant": subject.tenant,
            "roles": subject.roles,
            "is_admin": is_admin,
        },
        "interchange": {
            "export_formats": ["ossie_0_3", "dbt_1_12", "odcs_3_1", "odcs_3_0", "datahub", "openmetadata", "jsonld", "rdf_turtle"],
            "import_formats": ["ossie_0_3", "dbt_1_12", "odcs_3_1", "odcs_3_0", "datahub", "openmetadata"],
            "odcs_import_versions": ["v3.1.x", "v3.0.x", "v2.2.x"],
            "export_yaml_formats": ["ossie_0_3", "odcs_3_1", "odcs_3_0"],
            "duplicate_key_guard": true,
        },
        "federation": {
            "supported_source_kinds": ["sqlite", "postgres", "clickhouse", "mongodb", "neo4j"],
            "join_strategies": ["federated_hash", "materialized_left_federated_right"],
            "aggregate_strategy": "federated_exact",
        },
        "p2_connectors": aikoql_p2_connectors::list_p2_connectors(),
        "budgets": {
            "max_document_bytes": aikoql_ingestion::interchange::MAX_DOCUMENT_BYTES,
            "max_output_bytes": aikoql_ingestion::interchange::MAX_OUTPUT_BYTES,
            "max_constructs": aikoql_ingestion::interchange::MAX_CONSTRUCTS,
            "max_depth": aikoql_ingestion::interchange::MAX_DEPTH,
        },
        "guarantees": {
            "proposal_only_import": true,
            "no_silent_loss": true,
            "strict_json_unique_keys": true,
            "read_only_federation": true,
        },
        "limitations": limitations,
    }))
}

/// POST /api/v1/ontology — save the manual ontology. The definition is
/// validated by the kernel decoder first (nothing invalid is stored); an
/// existing manual ontology is updated in place under a CAS on its version,
/// so a concurrent or stale editor cannot overwrite it silently.
pub(crate) fn tool_save_ontology(k: &Kernel, args: &J) -> Result<J, String> {
    save_ontology(k, args, SaveOp::Edit)
}

/// The operation behind an ontology save, which sets its origin. Never read from the request: a
/// REST caller can only edit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SaveOp {
    /// A person edited the definition (Studio, the REST API).
    Edit,
    /// Source publishing merged reviewed source classes into the active ontology.
    Publish,
    /// A person reinstated the content of an earlier version.
    Rollback(u64),
}

/// The origin a save records, from its operation and the scope's active ontology. An operation may
/// add machine provenance but never remove it, and an edit keeps an inferred origin marked.
fn origin_for_save(
    op: SaveOp,
    active: Option<&(KnowledgeObject, &str)>,
) -> (aikoql_kernel::OntologyOrigin, bool) {
    use aikoql_kernel::OntologyOrigin as O;
    match (op, active) {
        (SaveOp::Publish, _) => (O::Hybrid, false),
        (SaveOp::Edit | SaveOp::Rollback(_), None) => (O::Manual, false),
        // the editor starts from the active ontology, here a discovered one
        (SaveOp::Edit | SaveOp::Rollback(_), Some((_, "auto-discovered"))) => (O::Hybrid, false),
        // a stored origin that can't be read is repaired as an inferred manual one
        (SaveOp::Edit | SaveOp::Rollback(_), Some((ko, _))) => {
            match aikoql_kernel::knowledge::ontology::origin_of(ko).unwrap_or((O::Manual, true)) {
                (O::Discovered | O::Imported | O::Hybrid, _) => (O::Hybrid, false),
                kept => kept,
            }
        }
    }
}

pub(crate) fn save_ontology(k: &Kernel, args: &J, op: SaveOp) -> Result<J, String> {
    let tenant = discovery_tenant(args)?;
    let mut subject = subject_of(args);
    subject.tenant = tenant.clone();
    let def_json = args
        .get("definition")
        .filter(|d| d.is_object())
        .ok_or("missing argument: definition (an ontology object)")?;
    let mut props = crate::helpers::parse_properties(&json!({ "properties": def_json }))?;
    // a crosswalks section requires the stored version it ships with: the server stamps it, so
    // the caller's JSON never names a version
    if let Some(Value::List(cw)) = props.get("crosswalks") {
        if !cw.is_empty() {
            props.insert(
                "schema_version".into(),
                Value::Int(aikoql_kernel::knowledge::ontology::SCHEMA_VERSION.into()),
            );
        }
    }
    // the server owns the origin: whatever the caller sent is replaced below
    props.remove("origin");
    props.remove("origin_inferred");
    let def = aikoql_kernel::OntologyDef::from_property_map(&props).map_err(|e| {
        crate::observability::record_ontology_refusal();
        format!("invalid ontology: {e}")
    })?;
    // Include rediscovery and adoption in this lock: they can otherwise move
    // the active auto-discovered head after a first manual edit checks its pin.
    let _ontology_write = ONTOLOGY_WRITE.lock().unwrap_or_else(|e| e.into_inner());
    crate::http::refuse_newer_ontology_in_scope(k, tenant.as_deref())?;
    let active = crate::http::active_ontology_for(k, tenant.as_deref());
    // A first manual edit may be based on an auto-discovered head. It has no
    // manual expected_version yet, so pin the active object separately while
    // the save lock is held. Older callers may omit this pair.
    if let Some(raw_version) = args.get("expected_active_version") {
        let version = raw_version
            .as_u64()
            .ok_or("bad expected_active_version: a whole number")?;
        let expected_id = match args.get("expected_active_koid") {
            Some(J::String(hex)) => {
                Some(crate::KOID::from_hex(hex).map_err(|_| "bad expected_active_koid")?)
            }
            Some(J::Null) | None if version == 0 => None,
            _ => return Err("bad expected_active_koid: required with an active version".into()),
        };
        let current = active.as_ref().map(|(ko, _)| (ko.koid, ko.version));
        if current != expected_id.map(|id| (id, version)) {
            return Err(
                "VERSION_CONFLICT: active ontology changed; reload before publishing".into(),
            );
        }
    }
    let (origin, inferred) = origin_for_save(op, active.as_ref());
    props.insert("origin".into(), Value::Text(origin.as_str().into()));
    if inferred {
        props.insert("origin_inferred".into(), Value::Bool(true));
    }
    let warnings = source_findings(k, &subject, tenant.as_deref(), &def, active.as_ref())?;
    let existing = active.filter(|(_, source)| *source == "manual");
    if matches!(op, SaveOp::Rollback(_)) && existing.is_none() {
        return Err("not found: no saved ontology in this scope to roll back".into());
    }
    let metadata = Metadata {
        type_name: ONTOLOGY_TYPE.into(),
        tenant: tenant.clone(),
        schema_version: 1,
        tags: vec![],
    };
    let (koid, expected) = match &existing {
        Some((ko, _)) => {
            let expected = args
                .get("expected_version")
                .and_then(|v| v.as_u64())
                .ok_or_else(|| {
                    format!(
                        "expected_version required: the current version is {}",
                        ko.version
                    )
                })?;
            (Some(ko.koid), expected)
        }
        None => (None, 0),
    };
    // what the change breaks outside the ontology, against the version it replaces
    // a version this build cannot read cannot say what the change removes: its dependents are
    // unknown, never "none"
    let old = existing
        .as_ref()
        .map(|(ko, _)| aikoql_kernel::OntologyDef::decode(&ko.properties));
    let changes = match &old {
        Some(Ok(old)) => aikoql_kernel::knowledge::evolution::classify(old, &def).changes,
        _ => Vec::new(),
    };
    let (dependents, mut dependents_truncated) =
        crate::tools::governance::dependents(k, &subject, tenant.as_deref(), &changes)?;
    dependents_truncated |= matches!(old, Some(Err(_)));
    let owner = subject.name.clone();
    let mut publication = aikoql_kernel::knowledge::governance::Publication::direct(
        subject, koid, expected, metadata, props,
    );
    // the scope's ontology is what every query in the scope compiles against, and the console
    // shows it to everyone signed in to the scope: its versions, impact reports and decisions are
    // readable there too, so reviewers can certify and review it (the tenant still confines them)
    publication.security = Some(aikoql_kernel::SecurityDescriptor {
        owner,
        acl: vec![aikoql_kernel::AclEntry {
            principal: "*".into(),
            action: aikoql_kernel::Action::Read,
            effect: aikoql_kernel::Effect::Allow,
        }],
        classification: None,
    });
    publication.dependents = dependents;
    publication.dependents_truncated = dependents_truncated;
    if let SaveOp::Rollback(v) = op {
        publication.rolled_back_from = Some(v);
        publication.decision.kind = "rollback".into();
    }
    publication.decision.rationale = args
        .get("rationale")
        .and_then(|r| r.as_str())
        .map(str::to_string);
    let act = if matches!(op, SaveOp::Rollback(_)) {
        "rollback"
    } else {
        "publish"
    };
    let r = k.publish_ontology(publication);
    crate::observability::record_governance(act, r.is_ok());
    let r = r.map_err(|e| e.to_string())?;
    crate::http::refresh_ontologies(k);
    Ok(json!({
        "koid": r.koid.to_hex(),
        "version": r.version,
        "semantic_version": r.semantic_version,
        "impact": r.impact.to_hex(),
        "decision": r.decision.to_hex(),
        "source": "manual",
        "origin": origin.as_str(),
        "namespace": def.namespace,
        "warnings": warnings,
    }))
}

/// The findings a save reports, or the refusal. A source or security finding is an error only for
/// a mapping this save adds or changes: a source that drifted under an unchanged mapping is
/// reported, but never blocks an unrelated edit.
fn source_findings(
    k: &Kernel,
    subject: &aikoql_kernel::Subject,
    tenant: Option<&str>,
    def: &aikoql_kernel::OntologyDef,
    active: Option<&(KnowledgeObject, &str)>,
) -> Result<Vec<String>, String> {
    use aikoql_kernel::knowledge::diagnostics::Severity;
    let before = active
        .and_then(|(ko, _)| aikoql_kernel::OntologyDef::decode(&ko.properties).ok())
        .unwrap_or_default();
    let previous = &before.mappings;
    // a column-type finding also depends on the types of the properties the mapping fills
    let same_types = |m: &aikoql_kernel::MappingEntry| {
        def.classes.get(&m.class).is_none_or(|c| {
            c.properties
                .iter()
                .all(|p| before.property_defs.get(p) == def.property_defs.get(p))
        })
    };
    let mut found = def.diagnostics();
    found.extend(crate::sources::checks::check(k, subject, tenant, def)?);
    crate::observability::record_ontology_findings(&found);
    let mut warnings = Vec::new();
    for d in found {
        let unchanged = d.section() == "mappings"
            && d.element()
                .and_then(|i| def.mappings.get(i))
                .is_some_and(|m| {
                    previous.contains(m) && (d.code() != "ONT-MAP-005" || same_types(m))
                });
        if d.severity() == Severity::Error && !unchanged {
            crate::observability::record_ontology_refusal();
            return Err(format!("invalid ontology: {d}"));
        }
        warnings.push(d.to_string());
    }
    Ok(warnings)
}

#[cfg(test)]
mod embedding_identity_tests {
    use super::semantic_compatibility;

    #[test]
    fn an_index_from_another_model_is_not_scored_with_this_one() {
        // Same dimension, different model: the cosines would be noise.
        let e = semantic_compatibility(Some("a/model-one"), Some("b/model-two")).unwrap_err();
        assert!(
            e.contains("a/model-one") && e.contains("b/model-two"),
            "{e}"
        );
        assert!(e.contains("re-ingest"), "says how to fix it: {e}");
    }

    #[test]
    fn matching_unknown_or_unrecorded_identities_are_compatible() {
        assert!(semantic_compatibility(Some("m"), Some("m")).is_ok());
        // an index from before identities were recorded, or a provider that cannot say:
        assert!(semantic_compatibility(None, Some("m")).is_ok());
        assert!(semantic_compatibility(Some("m"), None).is_ok());
        assert!(semantic_compatibility(Some(""), Some("m")).is_ok());
        assert!(semantic_compatibility(Some("m"), Some("")).is_ok());
    }
}

#[cfg(test)]
mod keyed_cache_tests {
    use super::cache_get_or_load;
    use std::sync::{Arc, Mutex};

    /// Codex review: the parsed-index cache is process-wide; its key names the caller as well as the project, so one subject's entry is never served to another.
    #[test]
    fn the_ir_cache_key_names_the_caller() {
        use super::ir_cache_key;
        let alice = crate::Subject::with_roles("alice", &["agent"]).in_tenant("acme");
        let bob = crate::Subject::with_roles("bob", &["agent"]).in_tenant("acme");
        let bob_other = crate::Subject::with_roles("bob", &["agent"]).in_tenant("globex");
        let k = |h: &str, s: &crate::Subject| ir_cache_key(h, s);
        assert_eq!(k("abc", &alice), k("abc", &alice));
        assert_ne!(
            k("abc", &alice),
            k("abc", &bob),
            "two subjects of one tenant"
        );
        assert_ne!(
            k("abc", &bob),
            k("abc", &bob_other),
            "one name in two tenants"
        );
        assert_ne!(k("abc", &alice), k("abd", &alice), "two projects");
    }

    #[test]
    fn a_cached_value_is_reused_until_its_version_changes_and_the_oldest_is_evicted() {
        let cache: super::KeyedCache<String> = Mutex::new(Vec::new());
        let loads = Mutex::new(0u32);
        let load = |v: &str| {
            let loads = &loads;
            let v = v.to_string();
            move || {
                *loads.lock().unwrap() += 1;
                Ok::<String, String>(v)
            }
        };
        let a1 = cache_get_or_load(&cache, ("kb".into(), 1), 2, load("v1")).unwrap();
        let a2 = cache_get_or_load(&cache, ("kb".into(), 1), 2, load("never loaded")).unwrap();
        assert!(
            Arc::ptr_eq(&a1, &a2) && *loads.lock().unwrap() == 1,
            "same key: no second load"
        );
        // the snapshot was re-ingested: a new commit time must not serve the old value
        let b = cache_get_or_load(&cache, ("kb".into(), 2), 2, load("v2")).unwrap();
        assert_eq!(*b, "v2");
        cache_get_or_load(&cache, ("other".into(), 1), 2, load("o")).unwrap();
        assert_eq!(cache.lock().unwrap().len(), 2, "bounded");
        // ("kb", 1) was the oldest: gone, so it loads again
        cache_get_or_load(&cache, ("kb".into(), 1), 2, load("v1 again")).unwrap();
        assert_eq!(*loads.lock().unwrap(), 4);
        // a failed load is an error and caches nothing
        let err = cache_get_or_load::<String>(&cache, ("bad".into(), 9), 2, || Err("boom".into()));
        assert!(err.is_err() && cache.lock().unwrap().iter().all(|((k, _), _)| k != "bad"));
    }
}

#[cfg(test)]
mod ontology_context_tests {
    use super::ontology_context_json;
    use aikoql_kernel::knowledge::ontology::{ClassDef, CrosswalkDef, MappingEntry, PropertyDef};
    use aikoql_kernel::OntologyDef;

    #[test]
    fn context_counts_classes_properties_mappings_sources_and_relationships() {
        let mut def = OntologyDef {
            namespace: "gov".into(),
            version: "v1".into(),
            ..Default::default()
        };
        def.classes.insert(
            "RestaurantInspection".into(),
            ClassDef {
                name: "RestaurantInspection".into(),
                parent: None,
                description: Some("food-safety inspection".into()),
                properties: vec!["row_id".into()],
                domain: None,
                classification: None,
                sensitivity: None,
                extra: Default::default(),
            },
        );
        def.property_defs.insert(
            "row_id".into(),
            PropertyDef {
                name: "row_id".into(),
                value_type: "Text".into(),
                required: true,
                nullable: false,
                unit: None,
                currency: None,
                currency_property: None,
                decimal: None,
                classification: None,
                sensitivity: None,
                extra: Default::default(),
            },
        );
        def.mappings.push(MappingEntry {
            ttl_secs: None,
            watermark: None,
            allow_duplicates: false,
            source: "nyc_food".into(),
            physical_type: "nyc_food:restaurant_inspections".into(),
            class: "RestaurantInspection".into(),
            property_map: Default::default(),
            identity: vec!["row_id".into()],
            storage: "cached".into(),

            links: vec![],
            asserts: vec![],
            domain: None,
            classification: None,
            sensitivity: None,
            authority: None,
            extra: Default::default(),
        });

        let j = ontology_context_json("abc", 7, 42, "auto-discovered", &def);
        assert_eq!(j["active"], true);
        assert_eq!(j["koid"], "abc");
        assert_eq!(j["version"], 7);
        assert_eq!(j["as_of"], 42);
        assert_eq!(j["namespace"], "gov");
        assert_eq!(j["label"], "v1");
        assert_eq!(j["source"], "auto-discovered");
        assert_eq!(j["counts"]["classes"], 1);
        assert_eq!(j["counts"]["properties"], 1);
        assert_eq!(j["counts"]["class_properties"], 1);
        assert_eq!(j["counts"]["mappings"], 1);
        assert_eq!(j["counts"]["relationships"], 0);
        assert_eq!(j["classes"], serde_json::json!(["RestaurantInspection"]));
        assert_eq!(j["sources"], serde_json::json!(["nyc_food"]));
    }

    #[test]
    fn context_reports_crosswalks_without_raw_values() {
        let mut def = OntologyDef::default();
        def.crosswalks.push(CrosswalkDef::default());
        let j = ontology_context_json("k", 1, 2, "manual", &def);
        assert_eq!(j["counts"]["crosswalks"], 1);
        assert_eq!(j["classes"], serde_json::json!([]));
        assert!(!j.to_string().contains("password"));
    }

    fn two_class_def() -> OntologyDef {
        let mut def = OntologyDef::default();
        for (name, prop) in [
            ("RestaurantInspection", "row_id"),
            ("PostalArea", "zipcode"),
        ] {
            def.classes.insert(
                name.into(),
                ClassDef {
                    name: name.into(),
                    parent: None,
                    description: Some(format!("class {name}")),
                    properties: vec![prop.into()],
                    domain: None,
                    classification: None,
                    sensitivity: None,
                    extra: Default::default(),
                },
            );
            def.property_defs.insert(
                prop.into(),
                PropertyDef {
                    name: prop.into(),
                    value_type: "Text".into(),
                    required: true,
                    nullable: false,
                    unit: None,
                    currency: None,
                    currency_property: None,
                    decimal: None,
                    classification: None,
                    sensitivity: None,
                    extra: Default::default(),
                },
            );
        }
        def
    }

    #[test]
    fn ontology_search_matches_class_property_and_description() {
        let def = two_class_def();
        let j = super::ontology_search_json(&def, "restaurant");
        assert_eq!(
            j["classes"],
            serde_json::json!([{"class": "RestaurantInspection", "description": "class RestaurantInspection"}])
        );
        assert_eq!(j["properties"], serde_json::json!([]));
        let j = super::ontology_search_json(&def, "zipcode");
        assert_eq!(j["classes"], serde_json::json!([]));
        assert_eq!(j["properties"], serde_json::json!(["zipcode"]));
    }

    #[test]
    fn describe_class_reports_properties_identity_and_relationships() {
        use aikoql_kernel::knowledge::ontology::{Cardinality, RelDef};
        let mut def = two_class_def();
        def.mappings.push(MappingEntry {
            ttl_secs: None,
            watermark: None,
            allow_duplicates: false,
            source: "nyc_food".into(),
            physical_type: "nyc_food:restaurant_inspections".into(),
            class: "RestaurantInspection".into(),
            property_map: Default::default(),
            identity: vec!["row_id".into()],
            storage: "cached".into(),

            links: vec![],
            asserts: vec![],
            domain: None,
            classification: None,
            sensitivity: None,
            authority: None,
            extra: Default::default(),
        });
        def.relationships.insert(
            (
                "in_postal_area".to_string(),
                Some("RestaurantInspection".to_string()),
            ),
            RelDef {
                name: "in_postal_area".into(),
                domain: Some("RestaurantInspection".into()),
                range: Some("PostalArea".into()),
                cardinality: Some(Cardinality::ManyToOne),
                max_count: None,
                dangling_policy: None,
                extra: Default::default(),
            },
        );
        let j = super::describe_class_json(&def, "RestaurantInspection");
        assert_eq!(j["found"], true);
        assert_eq!(j["mappings"][0]["identity"], serde_json::json!(["row_id"]));
        assert_eq!(j["mappings"][0]["storage"], "cached");
        assert_eq!(j["mappings"][0]["allow_duplicates"], false);
        assert_eq!(j["outbound_relationships"][0]["range"], "PostalArea");
        assert_eq!(super::describe_class_json(&def, "Ghost")["found"], false);
    }

    #[test]
    fn describe_class_attaches_recorded_import_freshness() {
        use aikoql_kernel::Value;
        use std::collections::BTreeMap;
        let k = crate::tests::m2_kernel("describe-freshness");
        super::tool_save_ontology(
            &k,
            &serde_json::json!({"subject": "admin", "roles": ["admin"], "definition": {
                "namespace": "global", "version": "1",
                "classes": [{"name": "Item", "properties": ["id"]}],
                "property_defs": [{"name": "id", "type": "Text"}],
                "mappings": [
                    {"source": "crm", "physical_type": "crm:items", "class": "Item", "property_map": {}},
                ],
            }}),
        )
        .expect("ontology");
        let subject = crate::Subject::with_roles("admin", &["admin"]).internal();
        let mut props = BTreeMap::new();
        props.insert("source".into(), Value::Text("crm".into()));
        props.insert("physical_type".into(), Value::Text("crm:items".into()));
        props.insert("run_id".into(), Value::Text("r1".into()));
        props.insert("truncated".into(), Value::Bool(true));
        props.insert("imported".into(), Value::Int(7));
        props.insert("as_of_ms".into(), Value::Int(123));
        k.write_source_freshness(&subject, "crm", "crm:items", props)
            .unwrap();

        let out = super::tool_describe_class(
            &k,
            &serde_json::json!({"class": "Item", "subject": "admin", "roles": ["admin"]}),
        )
        .unwrap();
        assert_eq!(
            out["mappings"][0]["freshness"]["run_id"],
            serde_json::json!("r1"),
            "{out}"
        );
        assert_eq!(
            out["mappings"][0]["freshness"]["truncated"],
            serde_json::json!(true),
            "{out}"
        );
        assert_eq!(
            out["mappings"][0]["freshness"]["imported"],
            serde_json::json!(7),
            "{out}"
        );
        assert!(
            out["mappings"][0]["freshness"]["as_of_ms"].is_number(),
            "{out}"
        );
    }

    #[test]
    fn describe_class_surfaces_cached_ttl_and_reports_stale_when_expired() {
        use aikoql_kernel::Value;
        use std::collections::BTreeMap;
        let k = crate::tests::m2_kernel("describe-stale");
        super::tool_save_ontology(
            &k,
            &serde_json::json!({"subject": "admin", "roles": ["admin"], "definition": {
                "namespace": "global", "version": "1",
                "classes": [{"name": "Inspection", "properties": ["id"]}],
                "property_defs": [{"name": "id", "type": "Text"}],
                "mappings": [
                    {"source": "crm", "physical_type": "crm:inspections", "class": "Inspection",
                     "property_map": {}, "storage": "cached", "ttl_secs": 1, "watermark": "inspection_date"},
                ],
            }}),
        )
        .expect("ontology");
        let subject = crate::Subject::with_roles("admin", &["admin"]).internal();
        let mut props = BTreeMap::new();
        props.insert("source".into(), Value::Text("crm".into()));
        props.insert(
            "physical_type".into(),
            Value::Text("crm:inspections".into()),
        );
        props.insert("run_id".into(), Value::Text("r1".into()));
        props.insert("truncated".into(), Value::Bool(false));
        props.insert("imported".into(), Value::Int(9));
        // 10 seconds ago, far past the 1-second TTL
        props.insert(
            "as_of_ms".into(),
            Value::Int(crate::sources::import::now_ms() - 10_000),
        );
        k.write_source_freshness(&subject, "crm", "crm:inspections", props)
            .unwrap();

        let out = super::tool_describe_class(
            &k,
            &serde_json::json!({"class": "Inspection", "subject": "admin", "roles": ["admin"]}),
        )
        .unwrap();
        assert_eq!(
            out["mappings"][0]["ttl_secs"],
            serde_json::json!(1),
            "{out}"
        );
        assert_eq!(
            out["mappings"][0]["watermark"],
            serde_json::json!("inspection_date"),
            "{out}"
        );
        assert_eq!(
            out["mappings"][0]["freshness"]["stale"],
            serde_json::json!(true),
            "{out}"
        );
    }

    #[test]
    fn relationship_path_reports_declared_and_common_key_paths() {
        use aikoql_kernel::knowledge::ontology::{Cardinality, RelDef};
        let mut def = two_class_def();
        def.relationships.insert(
            (
                "in_postal_area".to_string(),
                Some("RestaurantInspection".to_string()),
            ),
            RelDef {
                name: "in_postal_area".into(),
                domain: Some("RestaurantInspection".into()),
                range: Some("PostalArea".into()),
                cardinality: Some(Cardinality::ManyToOne),
                max_count: None,
                dangling_policy: None,
                extra: Default::default(),
            },
        );
        let j = super::relationship_path_json(&def, "RestaurantInspection", "PostalArea");
        let paths = j["paths"].as_array().unwrap();
        assert!(paths
            .iter()
            .any(|p| p["kind"] == "relationship" && p["edges"][0] == "in_postal_area"));
    }

    #[test]
    fn ontology_search_matches_term_aliases_and_respects_status() {
        use aikoql_kernel::knowledge::definitions::{
            DefinitionStatus, SemanticRef, TermAlias, TermDef,
        };
        let mut def = two_class_def();
        def.terms.push(TermDef {
            id: "term_inspection".into(),
            label: "Audit".into(),
            aliases: vec![
                TermAlias {
                    text: "Health Check".into(),
                    locale: None,
                    preferred: false,
                    source: None,
                },
                TermAlias {
                    text: "Food Safety Visit".into(),
                    locale: None,
                    preferred: false,
                    source: None,
                },
            ],
            description: Some("Official municipal hygiene verification".into()),
            refers_to: SemanticRef::Class("RestaurantInspection".into()),
            locale: None,
            domain: None,
            evidence_refs: vec![],
            status: DefinitionStatus::Published,
        });
        def.terms.push(TermDef {
            id: "term_draft_area".into(),
            label: "Zip".into(),
            aliases: vec![TermAlias {
                text: "SecretDraftAlias".into(),
                locale: None,
                preferred: false,
                source: None,
            }],
            description: None,
            refers_to: SemanticRef::Class("PostalArea".into()),
            locale: None,
            domain: None,
            evidence_refs: vec![],
            status: DefinitionStatus::Draft,
        });

        // Case-insensitive alias match surfaces both term and published class.
        let r = super::ontology_search_json(&def, "health check");
        assert_eq!(r["terms"], serde_json::json!(["term_inspection"]));
        assert_eq!(
            r["classes"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| c["class"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["RestaurantInspection"]
        );

        // Description match also surfaces term and class.
        let d = super::ontology_search_json(&def, "hygiene verification");
        assert_eq!(d["terms"], serde_json::json!(["term_inspection"]));
        assert_eq!(d["classes"].as_array().unwrap().len(), 1);
        assert_eq!(d["classes"][0]["class"], "RestaurantInspection");

        // No duplicate class when both class name and alias match.
        let dup = super::ontology_search_json(&def, "restaurant");
        let cls_names: Vec<&str> = dup["classes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["class"].as_str().unwrap())
            .collect();
        assert_eq!(cls_names, vec!["RestaurantInspection"]);

        // Draft term is searchable in `terms` but must NOT surface into `classes`.
        let draft = super::ontology_search_json(&def, "secretdraftalias");
        assert_eq!(draft["terms"], serde_json::json!(["term_draft_area"]));
        assert!(draft["classes"].as_array().unwrap().is_empty());

        // Non-matching query returns empty sets.
        let miss = super::ontology_search_json(&def, "zzz_no_such_synonym");
        assert!(miss["terms"].as_array().unwrap().is_empty());
        assert!(miss["classes"].as_array().unwrap().is_empty());
    }
}
