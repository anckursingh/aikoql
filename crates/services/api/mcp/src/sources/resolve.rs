//! `POST /api/v1/sources/resolve {class}`: reconcile what several sources assert about
//! one canonical entity (docs/ONTOLOGY-IN-PRACTICE.md, Phase C).
//!
//! Rows are claims. Each container that declares an assertion for the class says which
//! column holds the entity's key and which columns assert which canonical properties;
//! rows with an exactly equal key are about the same entity. Resolution writes, under
//! reserved `aikoql:` types so it never collides with an imported container:
//! `aikoql:canonical` (one per entity), `aikoql:source-identity` (one claim per source
//! row, with a RESOLVES_TO edge) and `aikoql:contradiction` (one per property the
//! sources disagree about, with the rule that decides). Ids are deterministic, so a
//! repeat run changes nothing and the order the sources were imported in is irrelevant.

use super::import::key_text;
use super::{args_obj, audit, tenant_arg, INVALID};
use crate::derived_ids::match_key;
use crate::derived_ids::{identity_koid, live_koid};
use crate::imports::{fresh_run_id, ImportSink};
use crate::{
    json, ExtensionMap, Kernel, Lifecycle, LifecycleState, Metadata, Origin, RelationshipRef,
    SecurityDescriptor, Subject, J,
};
use aikoql_kernel::{
    AssertDef, Direction, KnowledgeObject, MappingEntry, OntologyDef, Value, KOID,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

const T_CANONICAL: &str = "aikoql:canonical";
const T_CLAIM: &str = "aikoql:source-identity";
const T_CONTRADICTION: &str = "aikoql:contradiction";
/// More rows than this in one asserting container: refuse rather than hold them all.
const MAX_ROWS: usize = 200_000;

/// One source row's assertions about one entity.
struct Claim {
    /// `<source kind>.<container>`
    label: String,
    kind: String,
    container: String,
    object: KOID,
    rank: u32,
    /// the key as it prints (what a person reads)
    key: String,
    /// the key with its type (what decides which entity a row is about)
    id: String,
    key_type: &'static str,
    /// canonical property -> asserted value (nulls omitted)
    values: BTreeMap<String, Value>,
}

/// The `g`th generation of a derived object's id (0 = the first; later ones only after a
/// tombstone), in `tenant` (each its own field: no tenant, class or key can run into another).
fn gen_koid(ty: &str, tenant: Option<&str>, scope: &str, parts: &[String], g: u32) -> KOID {
    let mut p = vec![
        tenant.map_or_else(String::new, |t| format!("tenant {t}")),
        scope.to_string(),
    ];
    p.extend_from_slice(parts);
    if g > 0 {
        p.push(format!("generation {g}"));
    }
    identity_koid(ty, "resolution", &p)
}

/// `POST /api/v1/sources/resolve {class, tenant?}`.
pub(crate) fn tool_sources_resolve(k: &Kernel, args: &J, db_path: &str) -> Result<J, String> {
    let result = run(k, args);
    audit(
        db_path,
        args,
        if result.is_ok() { "resolved" } else { "error" },
        &match &result {
            Ok(r) => format!(
                "class={} entities={}",
                r["class"].as_str().unwrap_or(""),
                r["entities"]
            ),
            Err(e) => format!("resolve reason={}", e.chars().take(60).collect::<String>()),
        },
    );
    result
}

/// `GET /api/v1/sources/entity-claims {class, key?}` — read the canonical
/// entities, source-identity claims and contradictions the last resolve wrote,
/// without writing. Agent-facing completion of the P0-4 contract.
pub(crate) fn tool_entity_claims(k: &Kernel, args: &J) -> Result<J, String> {
    let o = args_obj(args)?;
    let class = match o.get("class") {
        Some(J::String(c)) if !c.trim().is_empty() && c.chars().count() <= 128 => c.clone(),
        _ => {
            return Err(format!(
                "{INVALID}class must be a string of 1-128 characters"
            ))
        }
    };
    let tenant = tenant_arg(o)?;
    let key = o.get("key").and_then(|k| k.as_str()).map(String::from);
    // P1-5: run entity_claims as the caller's actual subject so deployed Deny and
    // PropertyMask policies are respected rather than bypassed by internal admin.
    let who = o
        .get("subject")
        .and_then(|s| s.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("mcp-agent");
    let roles: Vec<String> = o
        .get("roles")
        .and_then(|r| r.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let role_refs: Vec<&str> = roles.iter().map(String::as_str).collect();
    let subject = Subject::with_roles(who, &role_refs);
    let subject = match &tenant {
        Some(t) => subject.in_tenant(t),
        None => subject,
    };
    let in_scope = |ko: &KnowledgeObject| {
        ko.metadata.tenant.as_deref() == tenant.as_deref()
            && matches!(ko.properties.get("class"), Some(Value::Text(c)) if c.as_str() == class.as_str())
            && key
                .as_deref()
                .map(
                    |k| matches!(ko.properties.get("key"), Some(Value::Text(v)) if v.as_str() == k),
                )
                .unwrap_or(true)
    };
    let claim_json = |ko: &KnowledgeObject| {
        json!({
            "koid": ko.koid.to_hex(),
            "key": ko.properties.get("key").cloned().unwrap_or(Value::Null),
            "source": ko.properties.get("source").cloned().unwrap_or(Value::Null),
            "container": ko.properties.get("container").cloned().unwrap_or(Value::Null),
            "source_object": ko.properties.get("source_object").cloned().unwrap_or(Value::Null),
            "rank": ko.properties.get("rank").cloned().unwrap_or(Value::Null),
            "canonical": ko.properties.get("canonical").cloned().unwrap_or(Value::Null),
        })
    };
    let contradiction_json = |ko: &KnowledgeObject| {
        json!({
            "koid": ko.koid.to_hex(),
            "key": ko.properties.get("key").cloned().unwrap_or(Value::Null),
            "property": ko.properties.get("property").cloned().unwrap_or(Value::Null),
            "status": ko.properties.get("status").cloned().unwrap_or(Value::Null),
            "rule": ko.properties.get("rule").cloned().unwrap_or(Value::Null),
            "winner": ko.properties.get("winner").cloned().unwrap_or(Value::Null),
        })
    };
    let claims: Vec<J> = k
        .scan_by_type(&subject, T_CLAIM)
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter(&in_scope)
        .map(|ko| claim_json(&ko))
        .collect();
    let contradictions: Vec<J> = k
        .scan_by_type(&subject, T_CONTRADICTION)
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter(&in_scope)
        .map(|ko| contradiction_json(&ko))
        .collect();
    let entities: Vec<J> = k
        .scan_by_type(&subject, T_CANONICAL)
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter(&in_scope)
        .map(|ko| {
            json!({
                "koid": ko.koid.to_hex(),
                "key": ko.properties.get("key").cloned().unwrap_or(Value::Null),
                "values": ko.properties.get("values").cloned().unwrap_or(Value::Null),
                "chosen": ko.properties.get("chosen").cloned().unwrap_or(Value::Null),
                "sources": ko.properties.get("sources").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
    Ok(json!({
        "class": class,
        "key": key,
        "count": entities.len(),
        "entities": entities,
        "claims": claims,
        "contradictions": contradictions,
    }))
}

const MAX_ENTITY_QUERY_FIELDS: usize = 8;
const MAX_ENTITY_TERM_CHARS: usize = 128;
const MAX_ENTITY_QUERY_CHARS: usize = 512;
const MAX_RELATED_DOCS_K: usize = 50;
const MAX_RELATED_DOCS_VECTOR_DIM: usize = 4096;
const MAX_RELATED_DOCS_WAIT_MS: u64 = 5_000;

/// `POST /api/v1/sources/entity-related-docs` — P2 hybrid KG retrieval bridging
/// a structured entity KO to unstructured/document KOs (BM25 text search plus
/// optional vector ANN + RRF fusion), strictly respecting caller ACLs, tenant
/// isolation, and `property_mask_strict`. Never returns raw entity values.
pub(crate) fn tool_entity_related_docs(k: &Kernel, args: &J) -> Result<J, String> {
    let o = args_obj(args)?;
    let koid_hex = match o.get("entity_koid") {
        Some(J::String(s)) if !s.trim().is_empty() && s == s.trim() && s.len() <= 128 => s.as_str(),
        _ => {
            return Err(format!(
                "{INVALID}entity_koid must be a valid KOID hex string"
            ))
        }
    };
    let entity_koid = crate::KOID::from_hex(koid_hex)
        .map_err(|_| format!("{INVALID}entity_koid is not a valid KOID"))?;
    let doc_type = match o.get("document_type") {
        Some(J::String(s))
            if !s.trim().is_empty()
                && s == s.trim()
                && s.chars().count() <= 128
                && !s.starts_with("aikoql:")
                && !s.chars().any(char::is_control) =>
        {
            s.as_str()
        }
        _ => {
            return Err(format!(
                "{INVALID}document_type must be a non-reserved string of 1-128 printable characters"
            ))
        }
    };
    let k_req = match o.get("k") {
        None => 5usize,
        Some(v) => {
            let n = v
                .as_u64()
                .ok_or_else(|| format!("{INVALID}k must be a positive integer"))?;
            if n == 0 || (n as usize) > MAX_RELATED_DOCS_K {
                return Err(format!(
                    "{INVALID}k must be between 1 and {MAX_RELATED_DOCS_K}"
                ));
            }
            n as usize
        }
    };
    let requested_fields: Option<Vec<String>> = match o.get("fields") {
        None => None,
        Some(J::Array(arr)) => {
            if arr.is_empty() || arr.len() > MAX_ENTITY_QUERY_FIELDS {
                return Err(format!(
                    "{INVALID}fields must contain 1-{MAX_ENTITY_QUERY_FIELDS} field names"
                ));
            }
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let s = item
                    .as_str()
                    .filter(|s| {
                        !s.trim().is_empty()
                            && *s == s.trim()
                            && s.chars().count() <= 128
                            && !s.chars().any(char::is_control)
                    })
                    .ok_or_else(|| {
                        format!(
                            "{INVALID}each entry in fields must be a non-empty trimmed printable string"
                        )
                    })?;
                if out.iter().any(|x| x == s) {
                    return Err(format!("{INVALID}fields must not contain duplicates"));
                }
                out.push(s.to_owned());
            }
            Some(out)
        }
        Some(_) => return Err(format!("{INVALID}fields must be an array of strings")),
    };
    let vector: Option<Vec<f32>> = match o.get("vector") {
        None | Some(J::Null) => None,
        Some(J::Array(arr)) if !arr.is_empty() && arr.len() <= MAX_RELATED_DOCS_VECTOR_DIM => {
            let mut vec = Vec::with_capacity(arr.len());
            for v in arr {
                let f = v
                    .as_f64()
                    .filter(|n| n.is_finite())
                    .ok_or_else(|| format!("{INVALID}vector entries must be finite numbers"))?;
                vec.push(f as f32);
            }
            Some(vec)
        }
        Some(_) => {
            return Err(format!(
                "{INVALID}vector must be an array of 1-{MAX_RELATED_DOCS_VECTOR_DIM} finite numbers"
            ))
        }
    };
    let embedding_model = match o.get("embedding_model") {
        None | Some(J::Null) => None,
        Some(J::String(s))
            if !s.trim().is_empty()
                && s == s.trim()
                && s.chars().count() <= 128
                && !s.chars().any(char::is_control) =>
        {
            Some(s.to_owned())
        }
        Some(_) => {
            return Err(format!(
                "{INVALID}embedding_model must be a non-empty trimmed string of 1-128 characters"
            ))
        }
    };
    if let Some(raw_ms) = o.get("wait_for_freshness_ms") {
        let ms = raw_ms.as_u64().ok_or_else(|| {
            format!(
                "{INVALID}wait_for_freshness_ms must be an integer 0..={MAX_RELATED_DOCS_WAIT_MS}"
            )
        })?;
        if ms > MAX_RELATED_DOCS_WAIT_MS {
            return Err(format!(
                "{INVALID}wait_for_freshness_ms must be between 0 and {MAX_RELATED_DOCS_WAIT_MS}"
            ));
        }
        crate::tools::wait_fresh(k, ms);
    }

    let tenant = tenant_arg(o)?;
    let who = o
        .get("subject")
        .and_then(|s| s.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("mcp-agent");
    let roles: Vec<String> = o
        .get("roles")
        .and_then(|r| r.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let role_refs: Vec<&str> = roles.iter().map(String::as_str).collect();
    let subject = Subject::with_roles(who, &role_refs);
    let subject = match &tenant {
        Some(t) => subject.in_tenant(t),
        None => subject,
    };

    // Read entity as caller's subject and enforce tenant isolation with an opaque error
    // so callers cannot probe nonexistent vs ACL-denied vs cross-tenant KOIDs.
    let entity = k
        .get(&subject, &entity_koid)
        .map_err(|_| "ACCESS_DENIED: entity is not accessible".to_string())?;
    if entity.metadata.tenant.as_deref() != tenant.as_deref() {
        return Err("ACCESS_DENIED: entity is not accessible".into());
    }
    // Fail closed if caller cannot inspect property masks on the target document type.
    let _doc_mask = k
        .property_mask_strict(&subject, tenant.as_deref(), doc_type)
        .map_err(|_| "ACCESS_DENIED: document type is not accessible".to_string())?;

    // Never include masked property names or values in the search query.
    let masked = k
        .property_mask_strict(&subject, tenant.as_deref(), &entity.metadata.type_name)
        .map_err(|e| format!("ACCESS_DENIED: {e}"))?;
    let candidate_keys: Vec<String> = match requested_fields {
        Some(fields) => fields,
        None => entity
            .properties
            .keys()
            .filter(|key| !key.starts_with('_'))
            .cloned()
            .collect(),
    };

    let mut matched_via_fields = Vec::new();
    let mut query_terms = Vec::new();
    let mut total_chars = 0usize;
    for field in candidate_keys {
        if matched_via_fields.len() >= MAX_ENTITY_QUERY_FIELDS
            || total_chars >= MAX_ENTITY_QUERY_CHARS
        {
            break;
        }
        if masked.hides(&field) {
            continue;
        }
        let raw_term = match entity.properties.get(&field) {
            Some(Value::Text(s)) => s.trim().to_owned(),
            Some(Value::Int(i)) => i.to_string(),
            _ => continue,
        };
        if raw_term.is_empty() {
            continue;
        }
        let term: String = raw_term.chars().take(MAX_ENTITY_TERM_CHARS).collect();
        let remaining = MAX_ENTITY_QUERY_CHARS.saturating_sub(total_chars);
        let clipped: String = term.chars().take(remaining).collect();
        if clipped.is_empty() {
            break;
        }
        total_chars += clipped.chars().count().saturating_add(1);
        query_terms.push(clipped);
        matched_via_fields.push(field);
    }

    if query_terms.is_empty() {
        return Err(format!(
            "{INVALID}NO_SEARCHABLE_FIELDS: entity has no accessible non-masked scalar fields to query"
        ));
    }

    let query_text = query_terms.join(" ");
    let mut ops = vec![crate::IrOp::Scan {
        type_name: doc_type.to_owned(),
        subject: who.to_owned(),
        roles: roles.clone(),
        tenant: tenant.clone(),
    }];
    let mode = if let Some(ref v) = vector {
        ops.push(crate::IrOp::AnnSearch {
            vector: v.clone(),
            query_text: None,
            embedding_model,
            k: k_req,
        });
        ops.push(crate::IrOp::TextSearch {
            query: query_text,
            k: k_req,
            scoring: Some("bm25".to_owned()),
        });
        ops.push(crate::IrOp::Fuse {
            mode: crate::FuseMode::Rrf { k0: 60 },
        });
        "hybrid_rrf"
    } else {
        ops.push(crate::IrOp::TextSearch {
            query: query_text,
            k: k_req,
            scoring: Some("bm25".to_owned()),
        });
        "bm25"
    };

    let raw =
        crate::IrPlan::new(ops).with_description(format!("entity_related_docs type={doc_type}"));
    let plan = aikoql_compiler::planner::Planner::optimize(&raw);
    let result = aikoql_runtime::Interpreter::execute(k, &plan).map_err(|e| e.to_string())?;
    let lag_ms: Option<u64> = k.index_maintainer().and_then(|m| m.lag(k).ok());

    let scored = match result {
        aikoql_runtime::RowSet::Scored(scored) => scored,
        _ => {
            return Err("INTERNAL: entity_related_docs expected scored similarity results".into());
        }
    };
    let mut results = Vec::new();
    for (doc_koid, score, tn, version) in scored {
        // Defense-in-depth: verify caller can read each document inside the caller tenant.
        let Ok(doc) = k.get(&subject, &doc_koid) else {
            continue;
        };
        if doc.metadata.tenant.as_deref() != tenant.as_deref() || doc.metadata.type_name != doc_type
        {
            continue;
        }
        results.push(json!({
            "koid": doc_koid.to_hex(),
            "type_name": tn,
            "version": version,
            "score": score,
            "index_lag_ms": lag_ms,
            "provenance": {
                "entity_koid": entity_koid.to_hex(),
                "matched_via_fields": matched_via_fields,
                "retrieval_mode": mode,
            }
        }));
    }

    Ok(json!({
        "entity": {
            "koid": entity_koid.to_hex(),
            "type_name": entity.metadata.type_name,
            "version": entity.version,
            "tenant": entity.metadata.tenant,
            "matched_via_fields": matched_via_fields,
        },
        "document_type": doc_type,
        "mode": mode,
        "index_lag_ms": lag_ms,
        "count": results.len(),
        "results": results,
        "provenance_boundary": "entity_to_document_similarity",
    }))
}

fn mappings_with(k: &Kernel, tenant: Option<&str>, class: &str) -> Vec<(MappingEntry, AssertDef)> {
    let Some((ko, _)) = crate::http::active_ontology_for(k, tenant) else {
        return Vec::new();
    };
    let Ok(def) = OntologyDef::from_property_map(&ko.properties) else {
        return Vec::new();
    };
    def.mappings
        .into_iter()
        .flat_map(|m| {
            let hits: Vec<AssertDef> = m
                .asserts
                .iter()
                .filter(|a| a.class == class)
                .cloned()
                .collect();
            hits.into_iter().map(move |a| (m.clone(), a))
        })
        .collect()
}

fn run(k: &Kernel, args: &J) -> Result<J, String> {
    let o = args_obj(args)?;
    let class = match o.get("class") {
        Some(J::String(c)) if !c.trim().is_empty() && c.chars().count() <= 128 => c.clone(),
        _ => {
            return Err(format!(
                "{INVALID}class must be a string of 1-128 characters"
            ))
        }
    };
    let tenant = tenant_arg(o)?;
    let asserting = mappings_with(k, tenant.as_deref(), &class);
    if asserting.is_empty() {
        let shown: String = class
            .chars()
            .take(40)
            .flat_map(char::escape_debug)
            .collect();
        return Err(format!(
            "{INVALID}no mapping in the active ontology asserts properties of class '{shown}' - publish assertions first"
        ));
    }
    let scan = Subject::with_roles("system", &["admin"]).internal();
    let scan = match &tenant {
        Some(t) => scan.in_tenant(t),
        None => scan,
    };
    // ---- gather the claims -----------------------------------------------------------
    let (mut claims, mut ambiguous, mut no_key) = (Vec::<Claim>::new(), 0u64, 0u64);
    for (m, a) in &asserting {
        let rows: Vec<KnowledgeObject> = k
            .scan_by_type(&scan, &m.physical_type)
            .map_err(|e| e.to_string())?
            .into_iter()
            .filter(|ko| ko.metadata.tenant.as_deref() == tenant.as_deref())
            .collect();
        if rows.len() > MAX_ROWS {
            return Err(format!(
                "{} holds more than {MAX_ROWS} rows; resolve a smaller set (import fewer rows)",
                m.physical_type
            ));
        }
        let mut per_key: HashMap<String, Vec<Claim>> = HashMap::new();
        for ko in rows {
            let Some(key) = ko
                .properties
                .get(&a.key_column)
                .filter(|v| !matches!(v, Value::Null))
            else {
                no_key += 1;
                continue;
            };
            let (id, key, key_type) = (match_key(key), key_text(key), key.type_name());
            let values = a
                .properties
                .iter()
                .filter_map(|(col, canon)| {
                    ko.properties
                        .get(col)
                        .filter(|v| !matches!(v, Value::Null))
                        .map(|v| (canon.clone(), v.clone()))
                })
                .collect();
            per_key.entry(id.clone()).or_default().push(Claim {
                label: format!(
                    "{}.{}",
                    m.source,
                    super::container_of(&m.source, &m.physical_type)
                ),
                kind: m.source.clone(),
                container: m.physical_type.clone(),
                object: ko.koid,
                rank: a.rank,
                key,
                id,
                key_type,
                values,
            });
        }
        for (_, mut group) in per_key {
            // a source that gives one key several rows is saying several things: it says nothing
            if group.len() > 1 {
                ambiguous += 1;
            } else {
                claims.append(&mut group);
            }
        }
    }
    let mut by_key: BTreeMap<String, Vec<&Claim>> = BTreeMap::new();
    for c in &claims {
        by_key.entry(c.id.clone()).or_default().push(c);
    }

    // ---- build what the claims say ---------------------------------------------------
    let mut subject = Subject::new("resolver").internal();
    if let Some(t) = &tenant {
        subject = subject.in_tenant(t);
    }
    let sink = ImportSink::new(k, fresh_run_id(), subject.clone(), vec![]);
    // ids are tenant-scoped: two tenants with identical data must not share an object
    let tenant_id = tenant.as_deref();
    let build = |ty: &str,
                 koid: KOID,
                 props: BTreeMap<String, Value>,
                 rels: Vec<RelationshipRef>| KnowledgeObject {
        koid,
        version: 0,
        commit_ts: 0,
        metadata: Metadata {
            type_name: ty.into(),
            tenant: tenant.clone(),
            schema_version: 1,
            tags: vec!["resolution".into()],
        },
        properties: props,
        semantic: None,
        relationships: rels,
        event_refs: vec![],
        security: SecurityDescriptor {
            owner: "resolver".into(),
            // P1-5: readable by least-privilege roles within the same tenant;
            // tenant confinement and deployed Deny/PropertyMask policies still apply.
            acl: vec![aikoql_kernel::AclEntry {
                principal: "*".into(),
                action: aikoql_kernel::Action::Read,
                effect: aikoql_kernel::Effect::Allow,
            }],
            classification: None,
        },
        lifecycle: Lifecycle {
            state: LifecycleState::Draft,
            origin: Origin::Human,
        },
        extensions: ExtensionMap::new(),
    };
    let text = |s: &str| Value::Text(s.to_string());
    let (mut present, mut written) = ([HashSet::new(), HashSet::new(), HashSet::new()], 0u64);
    let (mut open, mut resolved) = (0u64, 0u64);
    for (id, group) in &by_key {
        let key = &group[0].key;
        let canonical = live_koid(k, |g| {
            gen_koid(T_CANONICAL, tenant_id, &class, std::slice::from_ref(id), g)
        });
        // each claim's id, by the source row it is: a chosen value names the claim it came from
        let claim_id: HashMap<KOID, KOID> = group
            .iter()
            .map(|c| {
                let koid = live_koid(k, |g| {
                    gen_koid(
                        T_CLAIM,
                        tenant_id,
                        &c.label,
                        &[class.clone(), id.clone()],
                        g,
                    )
                });
                (c.object, koid)
            })
            .collect();
        // per canonical property, who says what
        let mut said: BTreeMap<&str, Vec<(&Claim, &Value)>> = BTreeMap::new();
        for c in group {
            for (p, v) in &c.values {
                said.entry(p.as_str()).or_default().push((c, v));
            }
        }
        let (mut values, mut chosen) = (BTreeMap::new(), BTreeMap::new());
        for (prop, says) in &said {
            let distinct: BTreeSet<String> = says.iter().map(|(_, v)| match_key(v)).collect();
            let best = says.iter().map(|(c, _)| c.rank).min().unwrap_or(0);
            let top: Vec<_> = says.iter().filter(|(c, _)| c.rank == best).collect();
            let top_values: BTreeSet<String> = top.iter().map(|(_, v)| match_key(v)).collect();
            // the value nobody outranks, if the top rank agrees with itself
            let winner = (top_values.len() == 1).then(|| top[0]);
            if let Some((c, v)) = winner {
                values.insert((*prop).to_string(), (*v).clone());
                chosen.insert(
                    (*prop).to_string(),
                    Value::Map(BTreeMap::from([
                        ("source".to_string(), text(&c.label)),
                        ("rank".to_string(), Value::Int(i64::from(c.rank))),
                        ("claim".to_string(), text(&claim_id[&c.object].to_hex())),
                    ])),
                );
            }
            if distinct.len() < 2 {
                continue;
            }
            let koid = live_koid(k, |g| {
                gen_koid(
                    T_CONTRADICTION,
                    tenant_id,
                    &class,
                    &[id.clone(), (*prop).to_string()],
                    g,
                )
            });
            let rule = match winner {
                Some((c, _)) => format!(
                    "authority rank: {} (rank {best}) outranks the other sources",
                    c.label
                ),
                None => format!(
                    "authority rank: sources of equal rank {best} disagree; nothing outranks"
                ),
            };
            let listed = says
                .iter()
                .map(|(c, v)| {
                    Value::Map(BTreeMap::from([
                        ("source".to_string(), text(&c.label)),
                        ("value".to_string(), text(&key_text(v))),
                        ("rank".to_string(), Value::Int(i64::from(c.rank))),
                        ("object".to_string(), text(&c.object.to_hex())),
                    ]))
                })
                .collect();
            let mut props = BTreeMap::from([
                ("class".to_string(), text(&class)),
                ("key".to_string(), text(key)),
                ("property".to_string(), text(prop)),
                (
                    "status".to_string(),
                    text(if winner.is_some() { "resolved" } else { "open" }),
                ),
                ("rule".to_string(), text(&rule)),
                ("values".to_string(), Value::List(listed)),
            ]);
            if let Some((c, _)) = winner {
                props.insert("winner".into(), text(&c.label));
                resolved += 1;
            } else {
                open += 1;
            }
            let about = RelationshipRef {
                rel_type: "ABOUT".into(),
                target: canonical,
                direction: Direction::Outbound,
            };
            present[2].insert(koid);
            written += u64::from(
                sink.put(
                    build(T_CONTRADICTION, koid, props, vec![about]),
                    "resolver",
                    "contradiction",
                )
                .map_err(|e| e.to_string())?,
            );
        }
        let sources: Vec<Value> = group.iter().map(|c| text(&c.label)).collect();
        let props = BTreeMap::from([
            ("class".to_string(), text(&class)),
            ("key".to_string(), text(key)),
            ("values".to_string(), Value::Map(values)),
            ("chosen".to_string(), Value::Map(chosen)),
            ("sources".to_string(), Value::List(sources)),
        ]);
        present[0].insert(canonical);
        written += u64::from(
            sink.put(
                build(T_CANONICAL, canonical, props, vec![]),
                "resolver",
                "canonical entity",
            )
            .map_err(|e| e.to_string())?,
        );
        for c in group {
            let koid = claim_id[&c.object];
            let props = BTreeMap::from([
                ("class".to_string(), text(&class)),
                ("key".to_string(), text(key)),
                ("source".to_string(), text(&c.kind)),
                ("container".to_string(), text(&c.container)),
                ("source_object".to_string(), text(&c.object.to_hex())),
                ("rank".to_string(), Value::Int(i64::from(c.rank))),
                ("canonical".to_string(), text(&canonical.to_hex())),
                ("rule".to_string(), text("exact-key")),
                ("confidence".to_string(), Value::Float(1.0)),
            ]);
            let edge = RelationshipRef {
                rel_type: "RESOLVES_TO".into(),
                target: canonical,
                direction: Direction::Outbound,
            };
            present[1].insert(koid);
            written += u64::from(
                sink.put(
                    build(T_CLAIM, koid, props, vec![edge]),
                    "resolver",
                    "source identity claim",
                )
                .map_err(|e| e.to_string())?,
            );
        }
    }

    // ---- retire what the sources no longer support (this tenant, this class only) -----
    let mine = |ko: &KnowledgeObject| {
        ko.metadata.tenant.as_deref() == tenant.as_deref()
            && matches!(ko.properties.get("class"), Some(Value::Text(c)) if *c == class)
    };
    let mut pruned = [0usize; 3];
    for (n, ty) in [T_CANONICAL, T_CLAIM, T_CONTRADICTION].iter().enumerate() {
        pruned[n] = sink
            .prune_missing_where(ty, &present[n], mine)
            .map_err(|e| e.to_string())?;
    }

    // ---- near matches: proposals, never merges --------------------------------------
    // keys that differ only in case, surrounding whitespace or type (the number 1, the text "1")
    let mut spellings: BTreeMap<String, BTreeSet<(&str, &'static str)>> = BTreeMap::new();
    for group in by_key.values() {
        let c = group[0];
        spellings
            .entry(c.key.trim().to_lowercase())
            .or_default()
            .insert((c.key.as_str(), c.key_type));
    }
    let proposals: Vec<J> = spellings
        .values()
        .filter(|v| v.len() > 1)
        .take(100)
        .map(|v| {
            let keys: Vec<J> = v
                .iter()
                .map(|(k, t)| json!({"key": k, "type": t}))
                .collect();
            json!({"class": class, "keys": keys,
                   "rule": "key equal but for case, whitespace or value type", "confidence": 0.5})
        })
        .collect();

    Ok(json!({
        "class": class,
        "entities": by_key.len(),
        "claims": claims.len(),
        "contradictions": {"open": open, "resolved": resolved},
        "written": written,
        "pruned": {"entities": pruned[0], "claims": pruned[1], "contradictions": pruned[2]},
        "ambiguous": ambiguous,
        "no_key": no_key,
        "proposals": proposals,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::import::tool_sources_import;
    use crate::sources::ontology::tool_sources_ontology;
    use crate::sources::service::tool_sources_discover;
    use crate::sources::testkit::*;
    use crate::sources::{with_test_sources, SourceConfig};
    use aikoql_kernel::{KnowledgeObject, Value, KOID};

    const ACCOUNTS: &str = "CREATE TABLE accounts (id TEXT PRIMARY KEY, status TEXT);
                            CREATE TABLE account_risk (account_id TEXT PRIMARY KEY, decision TEXT);
                            INSERT INTO accounts VALUES ('acct_77', 'active'), ('acct_78', 'active'), ('acct_79', 'closed');
                            INSERT INTO account_risk VALUES ('acct_77', 'block'), ('acct_78', 'active');";

    fn run<R>(src: SourceConfig, db: &std::path::Path, f: impl FnOnce() -> R) -> R {
        let name = src.name.clone();
        with_test_sources(vec![src], vec![(name, conn(db))], f)
    }

    fn assertions(crm_rank: u64, risk_rank: u64) -> J {
        json!([
            {"from": "crm.accounts.id", "class": "Account", "properties": {"status": "status"}, "rank": crm_rank},
            {"from": "crm.account_risk.account_id", "class": "Account", "properties": {"decision": "status"}, "rank": risk_rank},
        ])
    }

    fn publish(k: &Kernel, tenant: Option<&str>, asserts: J) {
        let mut args = json!({"sources": ["crm"], "preview": true, "assertions": asserts});
        if let Some(t) = tenant {
            args["tenant"] = json!(t);
        }
        let p = tool_sources_ontology(k, &args, "x").unwrap();
        args["preview"] = json!(false);
        args["fingerprints"] = p["fingerprints"].clone();
        if !p["active_version"].is_null() {
            args["expected_version"] = p["active_version"].clone();
        }
        let r = tool_sources_ontology(k, &args, "x").unwrap();
        assert_eq!(r["saved"], true, "{r}");
        assert!(
            r["warnings"]
                .to_string()
                .find("assertion ignored")
                .is_none(),
            "{r}"
        );
    }

    fn import(k: &Kernel, names: &[&str], tenant: Option<&str>) {
        let mut args = json!({"source": "crm", "containers": names});
        if let Some(t) = tenant {
            args["tenant"] = json!(t);
        }
        tool_sources_import(k, &args, "x").unwrap();
    }

    fn resolve(k: &Kernel, tenant: Option<&str>) -> J {
        let mut args = json!({"class": "Account"});
        if let Some(t) = tenant {
            args["tenant"] = json!(t);
        }
        tool_sources_resolve(k, &args, "x").unwrap()
    }

    fn live(k: &Kernel, ty: &str, tenant: Option<&str>) -> Vec<KnowledgeObject> {
        let s = crate::Subject::with_roles("test", &["admin"]);
        let s = match tenant {
            Some(t) => s.in_tenant(t),
            None => s,
        };
        k.scan_by_type(&s, ty)
            .unwrap()
            .into_iter()
            .filter(|ko| ko.metadata.tenant.as_deref() == tenant)
            .collect()
    }

    fn text(ko: &KnowledgeObject, p: &str) -> String {
        match ko.properties.get(p) {
            Some(Value::Text(t)) => t.clone(),
            other => panic!("{p}: {other:?}"),
        }
    }

    fn setup(tag: &str, tenant: Option<&str>) -> (std::sync::Arc<Kernel>, std::path::PathBuf) {
        let (k, db) = (kernel(), tmp_db(tag));
        make(&db, ACCOUNTS);
        let _ = tenant;
        (k, db)
    }

    #[test]
    fn two_sources_that_disagree_about_one_account_leave_a_contradiction_the_authority_decides() {
        let (k, db) = setup("c1", None);
        run(sqlite_source("crm", None), &db, || {
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            publish(&k, None, assertions(10, 20));
            import(&k, &["accounts", "account_risk"], None);
            let r = resolve(&k, None);
            assert_eq!(
                (r["entities"].clone(), r["claims"].clone()),
                (json!(3), json!(5)),
                "{r}"
            );
            assert_eq!(r["contradictions"]["open"], 0, "{r}");
            assert_eq!(r["contradictions"]["resolved"], 1, "{r}");

            let cs = live(&k, "aikoql:contradiction", None);
            assert_eq!(
                cs.len(),
                1,
                "only acct_77 disagrees (acct_78 agrees, acct_79 has one source)"
            );
            let c = &cs[0];
            assert_eq!(
                (
                    text(c, "key").as_str(),
                    text(c, "property").as_str(),
                    text(c, "class").as_str()
                ),
                ("acct_77", "status", "Account")
            );
            assert_eq!(text(c, "status"), "resolved");
            assert_eq!(text(c, "winner"), "crm.accounts", "the lower rank wins");
            assert!(text(c, "rule").contains("rank"), "{}", text(c, "rule"));
            let Some(Value::List(values)) = c.properties.get("values") else {
                panic!("values")
            };
            let mut seen: Vec<(String, String)> = values
                .iter()
                .map(|v| {
                    let Value::Map(m) = v else { panic!() };
                    let t = |k: &str| match m.get(k) {
                        Some(Value::Text(t)) => t.clone(),
                        o => panic!("{k}: {o:?}"),
                    };
                    (t("source"), t("value"))
                })
                .collect();
            seen.sort();
            assert_eq!(
                seen,
                [
                    ("crm.account_risk".into(), "block".into()),
                    ("crm.accounts".into(), "active".into())
                ]
            );

            // the canonical entity carries the winner; every claim resolves to it
            let canon = live(&k, "aikoql:canonical", None);
            assert_eq!(canon.len(), 3);
            let a77 = canon.iter().find(|e| text(e, "key") == "acct_77").unwrap();
            let Some(Value::Map(vals)) = a77.properties.get("values") else {
                panic!("values")
            };
            assert_eq!(vals.get("status"), Some(&Value::Text("active".into())));
            let claims = live(&k, "aikoql:source-identity", None);
            assert_eq!(claims.len(), 5);
            let mine: Vec<_> = claims
                .iter()
                .filter(|c| text(c, "key") == "acct_77")
                .collect();
            assert_eq!(mine.len(), 2);
            for c in mine {
                assert_eq!(
                    (text(c, "rule").as_str(), c.properties.get("confidence")),
                    ("exact-key", Some(&Value::Float(1.0)))
                );
                assert!(
                    c.relationships
                        .iter()
                        .any(|r| r.rel_type == "RESOLVES_TO" && r.target == a77.koid),
                    "{:?}",
                    c.relationships
                );
            }
        });
    }

    #[test]
    fn resolving_again_changes_nothing_and_the_import_order_does_not_matter() {
        let (k, db) = setup("c2", None);
        run(sqlite_source("crm", None), &db, || {
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            publish(&k, None, assertions(10, 20));
            import(&k, &["account_risk"], None); // the risk source first this time
            import(&k, &["accounts"], None);
            let first = resolve(&k, None);
            let ids = |t: &str| {
                let mut v: Vec<_> = live(&k, t, None)
                    .into_iter()
                    .map(|ko| (ko.koid, ko.version))
                    .collect();
                v.sort();
                v
            };
            let before: Vec<_> = [
                "aikoql:canonical",
                "aikoql:source-identity",
                "aikoql:contradiction",
            ]
            .iter()
            .map(|t| ids(t))
            .collect();
            let again = resolve(&k, None);
            assert_eq!(
                again["written"], 0,
                "an identical run writes nothing: {again}"
            );
            assert_eq!(
                first["written"], 9,
                "3 entities + 5 claims + 1 contradiction: {first}"
            );
            let after: Vec<_> = [
                "aikoql:canonical",
                "aikoql:source-identity",
                "aikoql:contradiction",
            ]
            .iter()
            .map(|t| ids(t))
            .collect();
            assert_eq!(before, after, "same objects, same versions");
            // the imported containers can still be re-imported: resolution never takes their types
            let r = tool_sources_import(
                &k,
                &json!({"source": "crm", "containers": ["accounts", "account_risk"]}),
                "x",
            )
            .unwrap();
            assert_eq!(r["skipped"], json!([]), "{r}");
        });
    }

    #[test]
    fn a_contradiction_that_the_sources_stop_having_is_retired() {
        let (k, db) = setup("c3", None);
        run(sqlite_source("crm", None), &db, || {
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            publish(&k, None, assertions(10, 20));
            import(&k, &["accounts", "account_risk"], None);
            resolve(&k, None);
            assert_eq!(live(&k, "aikoql:contradiction", None).len(), 1);
            make(
                &db,
                "UPDATE account_risk SET decision = 'active' WHERE account_id = 'acct_77';",
            );
            import(&k, &["account_risk"], None);
            let r = resolve(&k, None);
            assert_eq!(
                live(&k, "aikoql:contradiction", None).len(),
                0,
                "the sources agree now: {r}"
            );
            assert_eq!(r["pruned"]["contradictions"], 1, "{r}");
            // and it comes back when they disagree again (same deterministic id, once tombstoned)
            make(
                &db,
                "UPDATE account_risk SET decision = 'block' WHERE account_id = 'acct_77';",
            );
            import(&k, &["account_risk"], None);
            let r = resolve(&k, None);
            assert_eq!(
                live(&k, "aikoql:contradiction", None).len(),
                1,
                "the disagreement is back: {r}"
            );
            assert_eq!(r["contradictions"]["resolved"], 1, "{r}");
        });
    }

    #[test]
    fn equal_authority_leaves_the_disagreement_open_and_picks_no_winner() {
        let (k, db) = setup("c4", None);
        run(sqlite_source("crm", None), &db, || {
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            publish(&k, None, assertions(10, 10));
            import(&k, &["accounts", "account_risk"], None);
            let r = resolve(&k, None);
            assert_eq!(
                (
                    r["contradictions"]["open"].clone(),
                    r["contradictions"]["resolved"].clone()
                ),
                (json!(1), json!(0)),
                "{r}"
            );
            let c = &live(&k, "aikoql:contradiction", None)[0];
            assert_eq!(text(c, "status"), "open");
            assert!(matches!(
                c.properties.get("winner"),
                None | Some(Value::Null)
            ));
            let canon = live(&k, "aikoql:canonical", None)
                .into_iter()
                .find(|e| text(e, "key") == "acct_77")
                .unwrap();
            let Some(Value::Map(vals)) = canon.properties.get("values") else {
                panic!()
            };
            assert!(
                vals.get("status").is_none(),
                "no value is claimed when nobody outranks: {vals:?}"
            );
        });
    }

    #[test]
    fn only_an_exactly_equal_key_merges_a_near_match_is_a_proposal() {
        let (k, db) = (kernel(), tmp_db("c5"));
        make(
            &db,
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, status TEXT);
             CREATE TABLE account_risk (account_id TEXT PRIMARY KEY, decision TEXT);
             INSERT INTO accounts VALUES ('ACCT_1', 'active');
             INSERT INTO account_risk VALUES (' acct_1', 'block');",
        );
        run(sqlite_source("crm", None), &db, || {
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            publish(&k, None, assertions(10, 20));
            import(&k, &["accounts", "account_risk"], None);
            let r = resolve(&k, None);
            assert_eq!(
                r["entities"], 2,
                "different spellings are different entities: {r}"
            );
            assert_eq!(
                live(&k, "aikoql:contradiction", None).len(),
                0,
                "nothing merged, so nothing contradicts"
            );
            let p = &r["proposals"][0];
            assert_eq!(p["keys"].as_array().unwrap().len(), 2, "{r}");
            assert!(
                p["confidence"].as_f64().unwrap() < 1.0
                    && p["rule"].as_str().unwrap().contains("case"),
                "{p}"
            );
            assert!(
                live(&k, "aikoql:source-identity", None)
                    .iter()
                    .all(|c| c.relationships.len() == 1),
                "each claim resolves only to its own entity"
            );
        });
    }

    #[test]
    fn a_key_two_rows_of_one_source_share_is_ambiguous_and_never_guessed() {
        let (k, db) = (kernel(), tmp_db("c6"));
        make(
            &db,
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, status TEXT);
             CREATE TABLE account_risk (account_id TEXT, decision TEXT);
             INSERT INTO accounts VALUES ('a1', 'active');
             INSERT INTO account_risk VALUES ('a1', 'allow'), ('a1', 'block'), (NULL, 'x');",
        );
        run(sqlite_source("crm", None), &db, || {
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            publish(&k, None, assertions(10, 20));
            import(&k, &["accounts", "account_risk"], None);
            let r = resolve(&k, None);
            assert_eq!(
                (r["ambiguous"].clone(), r["no_key"].clone()),
                (json!(1), json!(1)),
                "{r}"
            );
            assert_eq!(
                live(&k, "aikoql:contradiction", None).len(),
                0,
                "the risk source says two things, so it says nothing: {r}"
            );
            assert_eq!(
                live(&k, "aikoql:source-identity", None).len(),
                1,
                "only the unambiguous claim"
            );
        });
    }

    #[test]
    fn resolution_stays_inside_its_tenant() {
        // publishes tenant ontologies, which refresh the process-wide tenant registries
        let _serial = crate::http::ontology_serial();
        let (k, db) = setup("c7", Some("t1"));
        run(sqlite_source("crm", Some("t1")), &db, || {
            tool_sources_discover(&k, &json!({"source": "crm", "tenant": "t1"}), "x").unwrap();
            publish(&k, Some("t1"), assertions(10, 20));
            import(&k, &["accounts", "account_risk"], Some("t1"));
            let r = resolve(&k, Some("t1"));
            assert_eq!(r["entities"], 3, "{r}");
            assert_eq!(live(&k, "aikoql:canonical", Some("t1")).len(), 3);
            assert!(
                live(&k, "aikoql:canonical", None).is_empty(),
                "nothing leaks to the no-tenant space"
            );
            let other = tool_sources_resolve(&k, &json!({"class": "Account", "tenant": "t2"}), "x");
            assert!(
                other.is_err() || other.as_ref().unwrap()["entities"] == 0,
                "{other:?}"
            );
            assert!(live(&k, "aikoql:canonical", Some("t2")).is_empty());
        });
    }

    #[test]
    fn a_preview_after_publishing_reports_what_is_already_published() {
        let (k, db) = setup("c9", None);
        run(sqlite_source("crm", None), &db, || {
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            let body = |preview: bool, fp: &J| {
                json!({"sources": ["crm"], "preview": preview, "fingerprints": fp,
                       "identities": {"crm.accounts": ["id"]}, "assertions": assertions(10, 20),
                       "relationships": [{"name": "scored_by", "from": "crm.account_risk.account_id", "to": "crm.accounts.id"}]})
            };
            let p = tool_sources_ontology(&k, &body(true, &json!({})), "x").unwrap();
            assert_eq!(
                p["published"]["assertions"],
                json!([]),
                "nothing is published before the first publish: {p}"
            );
            tool_sources_ontology(&k, &body(false, &p["fingerprints"]), "x").unwrap();
            // a fresh preview that declares nothing still knows what the ontology holds
            let q = tool_sources_ontology(&k, &json!({"sources": ["crm"], "preview": true}), "x")
                .unwrap();
            assert_eq!(
                q["published"]["identities"]["crm.accounts"],
                json!(["id"]),
                "{q}"
            );
            let a = q["published"]["assertions"].as_array().unwrap();
            assert_eq!(a.len(), 2, "{q}");
            assert!(
                a.iter().any(|x| x["from"] == "crm.accounts.id"
                    && x["class"] == "Account"
                    && x["rank"] == 10),
                "{a:?}"
            );
            assert_eq!(q["published"]["links"][0]["name"], "scored_by", "{q}");
            assert_eq!(q["published"]["links"][0]["to"], "crm.accounts.id", "{q}");
            // published links are not proposed again; published keys are marked
            assert!(
                q["links"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|l| l["name"] != "scored_by"),
                "{q}"
            );
            let key = q["identities"]
                .as_array()
                .unwrap()
                .iter()
                .find(|i| i["container"] == "crm.accounts")
                .unwrap();
            assert_eq!(key["published"], true, "{key}");
        });
    }

    #[test]
    fn two_tenants_with_identical_data_get_independent_objects() {
        // publishes tenant ontologies, which refresh the process-wide tenant registries
        let _serial = crate::http::ontology_serial();
        let (k, db) = setup("c10", None);
        with_test_sources(
            vec![
                sqlite_source("crm", Some("t1")),
                sqlite_source("crm", Some("t2")),
            ],
            vec![("crm".to_string(), conn(&db))],
            || {
                for t in ["t1", "t2"] {
                    tool_sources_discover(&k, &json!({"source": "crm", "tenant": t}), "x").unwrap();
                    publish(&k, Some(t), assertions(10, 20));
                    import(&k, &["accounts", "account_risk"], Some(t));
                }
                for t in ["t1", "t2"] {
                    let r = resolve(&k, Some(t));
                    assert_eq!(
                        (r["entities"].clone(), r["written"].clone()),
                        (json!(3), json!(9)),
                        "{t}: {r}"
                    );
                }
                for t in ["t1", "t2"] {
                    assert_eq!(
                        live(&k, "aikoql:canonical", Some(t)).len(),
                        3,
                        "{t} keeps its own entities"
                    );
                    assert_eq!(live(&k, "aikoql:contradiction", Some(t)).len(), 1, "{t}");
                    assert_eq!(
                        live(&k, "crm:accounts", Some(t)).len(),
                        3,
                        "{t} keeps its own imported rows"
                    );
                }
                let ids = |t: &str| -> std::collections::BTreeSet<_> {
                    live(&k, "aikoql:canonical", Some(t))
                        .into_iter()
                        .map(|e| e.koid)
                        .collect()
                };
                assert!(
                    ids("t1").is_disjoint(&ids("t2")),
                    "no object is shared between tenants"
                );
            },
        );
    }

    /// Keys and values are compared with their type: the number 1 and the text "1" are two
    /// entities (offered as a near match, never merged), and a source saying 1 where another
    /// says "1" disagrees.
    #[test]
    fn a_number_and_its_text_are_two_entities_and_a_disagreement() {
        let (k, db) = (kernel(), tmp_db("typedresolve"));
        make(
            &db,
            "CREATE TABLE accounts (id PRIMARY KEY, status);
             CREATE TABLE account_risk (account_id PRIMARY KEY, decision);
             INSERT INTO accounts VALUES (1, 'active'), ('acct_2', 1);
             INSERT INTO account_risk VALUES ('1', 'active'), ('acct_2', '1');",
        );
        run(sqlite_source("crm", None), &db, || {
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            publish(&k, None, assertions(10, 20));
            import(&k, &["accounts", "account_risk"], None);
            let r = resolve(&k, None);
            assert_eq!(r["entities"], 3, "1, '1' and acct_2: {r}");
            assert_eq!(r["contradictions"]["resolved"], 1, "1 against '1': {r}");
            let near = r["proposals"].as_array().unwrap();
            assert_eq!(near.len(), 1, "{r}");
            assert!(near[0]["rule"].as_str().unwrap().contains("type"), "{r}");
            assert_eq!(resolve(&k, None)["written"], 0, "a repeat changes nothing");
        });
    }

    const THREE: &str = "CREATE TABLE accounts (id TEXT PRIMARY KEY, status TEXT);
         CREATE TABLE account_risk (account_id TEXT PRIMARY KEY, decision TEXT);
         CREATE TABLE account_flags (account_id TEXT PRIMARY KEY, flag TEXT);
         INSERT INTO accounts VALUES ('a1', 'active'), ('a2', 'active'), ('a3', NULL);
         INSERT INTO account_risk VALUES ('a1', 'block'), ('a2', 'review'), ('a3', 'review');
         INSERT INTO account_flags VALUES ('a1', 'watch'), ('a2', 'hold'), ('a3', 'watch');";

    fn three(crm: u64, risk: u64, flags: u64) -> J {
        json!([
            {"from": "crm.accounts.id", "class": "Account", "properties": {"status": "status"}, "rank": crm},
            {"from": "crm.account_risk.account_id", "class": "Account", "properties": {"decision": "status"}, "rank": risk},
            {"from": "crm.account_flags.account_id", "class": "Account", "properties": {"flag": "status"}, "rank": flags},
        ])
    }

    fn entity(k: &Kernel, key: &str) -> KnowledgeObject {
        live(k, "aikoql:canonical", None)
            .into_iter()
            .find(|e| text(e, "key") == key)
            .unwrap()
    }

    fn contradiction(k: &Kernel, key: &str) -> KnowledgeObject {
        live(k, "aikoql:contradiction", None)
            .into_iter()
            .find(|c| text(c, "key") == key)
            .unwrap()
    }

    /// The value a canonical entity holds for `prop`, and the claim it says chose it.
    fn chosen(e: &KnowledgeObject, prop: &str) -> (Option<Value>, Option<Value>) {
        let value = match e.properties.get("values") {
            Some(Value::Map(m)) => m.get(prop).cloned(),
            _ => None,
        };
        let by = match e.properties.get("chosen") {
            Some(Value::Map(m)) => m.get(prop).cloned(),
            _ => None,
        };
        (value, by)
    }

    /// Three sources disagree: the lowest rank wins per property; every claim records its rank,
    /// and the entity names the claim each value came from. Two at the top rank disagreeing
    /// leave it open, never falling through to a lower rank; a top rank with no value leaves it
    /// to the next. Swapping ranks keeps the contradiction and flips its winner.
    #[test]
    fn three_sources_the_lowest_rank_wins_and_every_value_names_its_claim() {
        let (k, db) = (kernel(), tmp_db("three"));
        make(&db, THREE);
        run(sqlite_source("crm", None), &db, || {
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            publish(&k, None, three(20, 5, 10));
            import(&k, &["accounts", "account_risk", "account_flags"], None);
            resolve(&k, None);
            // a1: 20 says active, 5 says block, 10 says watch -> block
            let a1 = entity(&k, "a1");
            let (v, by) = chosen(&a1, "status");
            assert_eq!(v, Some(Value::Text("block".into())));
            let Some(Value::Map(by)) = by else {
                panic!("no provenance: {a1:?}")
            };
            assert_eq!(
                by.get("source"),
                Some(&Value::Text("crm.account_risk".into()))
            );
            assert_eq!(by.get("rank"), Some(&Value::Int(5)));
            let claim = match by.get("claim") {
                Some(Value::Text(h)) => KOID::from_hex(h).unwrap(),
                o => panic!("claim: {o:?}"),
            };
            let claims = live(&k, "aikoql:source-identity", None);
            let c = claims
                .iter()
                .find(|c| c.koid == claim)
                .expect("the chosen claim exists");
            assert_eq!(c.properties.get("rank"), Some(&Value::Int(5)), "{c:?}");
            assert!(claims
                .iter()
                .all(|c| matches!(c.properties.get("rank"), Some(Value::Int(_)))));
            let before = contradiction(&k, "a1");
            assert_eq!(text(&before, "winner"), "crm.account_risk");
            // a3: the rank-5 source has a value, the rank-20 one has none -> review
            assert_eq!(
                chosen(&entity(&k, "a3"), "status").0,
                Some(Value::Text("review".into()))
            );

            // risk and flags share the top rank and disagree about a1 and a2: open, no value,
            // although rank 20 has one
            publish(&k, None, three(20, 5, 5));
            resolve(&k, None);
            let a1 = entity(&k, "a1");
            assert_eq!(chosen(&a1, "status"), (None, None), "{a1:?}");
            assert_eq!(text(&contradiction(&k, "a1"), "status"), "open");

            // swapped: the same contradiction, a new winner
            publish(&k, None, three(5, 20, 10));
            resolve(&k, None);
            let after = contradiction(&k, "a1");
            assert_eq!(after.koid, before.koid, "one disagreement, one id");
            assert_eq!(text(&after, "winner"), "crm.accounts");
            assert_eq!(
                chosen(&entity(&k, "a1"), "status").0,
                Some(Value::Text("active".into()))
            );
            assert_eq!(resolve(&k, None)["written"], 0, "a repeat changes nothing");
        });
    }

    #[test]
    fn a_class_nobody_asserts_is_a_clear_refusal() {
        let (k, db) = setup("c8", None);
        run(sqlite_source("crm", None), &db, || {
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            publish(&k, None, assertions(10, 20));
            let e = tool_sources_resolve(&k, &json!({"class": "Ghost"}), "x").unwrap_err();
            assert!(
                e.starts_with(crate::sources::INVALID) && e.contains("Ghost"),
                "{e}"
            );
            let e = tool_sources_resolve(&k, &json!({}), "x").unwrap_err();
            assert!(e.starts_with(crate::sources::INVALID), "{e}");
        });
    }

    #[test]
    fn entity_claims_reads_entities_claims_and_contradictions_without_writing() {
        let (k, db) = setup("claims", None);
        run(sqlite_source("crm", None), &db, || {
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            publish(&k, None, assertions(20, 5));
            import(&k, &["accounts", "account_risk"], None);
            let before = resolve(&k, None);
            assert!(before["entities"].as_u64().unwrap_or(0) > 0, "{before}");
            let out = tool_entity_claims(&k, &json!({"class": "Account"})).unwrap();
            assert!(out["count"].as_u64().unwrap_or(0) > 0, "{out}");
            assert!(!out["claims"].as_array().unwrap().is_empty(), "{out}");
            assert!(
                !out["contradictions"].as_array().unwrap().is_empty(),
                "{out}"
            );
            let one =
                tool_entity_claims(&k, &json!({"class": "Account", "key": "acct_77"})).unwrap();
            assert_eq!(one["count"].as_u64().unwrap_or(0), 1, "{one}");
        });
    }

    #[test]
    fn entity_related_docs_retrieves_matching_documents_with_provenance_and_tenant_isolation() {
        let (k, _db) = setup("related_docs", None);
        let put = |who: &str, tenant: &str, type_name: &str, props: aikoql_kernel::PropertyMap| {
            let subject = Subject::with_roles(who, &["admin"]).in_tenant(tenant);
            let mut req = aikoql_kernel::RememberRequest::create(
                subject,
                aikoql_kernel::Metadata {
                    type_name: type_name.into(),
                    tenant: Some(tenant.into()),
                    schema_version: 1,
                    tags: vec![],
                },
            );
            req.properties = props;
            k.remember(req).unwrap().koid
        };
        let mut eprops = aikoql_kernel::PropertyMap::new();
        eprops.insert("dba".into(), Value::Text("Happy Cake Bakery".into()));
        eprops.insert("bbl".into(), Value::Text("2031170001".into()));
        let entity_a = put("alice", "tenant-a", "restaurant_inspection", eprops);

        let mut dprops_a = aikoql_kernel::PropertyMap::new();
        dprops_a.insert(
            "body".into(),
            Value::Text("Audit note for Happy Cake Bakery at parcel 2031170001".into()),
        );
        let doc_a = put("alice", "tenant-a", "audit_doc", dprops_a);

        let mut dprops_b = aikoql_kernel::PropertyMap::new();
        dprops_b.insert(
            "body".into(),
            Value::Text("Tenant B confidential note mentioning Happy Cake Bakery".into()),
        );
        let _doc_b = put("bob", "tenant-b", "audit_doc", dprops_b);

        // Wait briefly for text index maintenance.
        crate::tools::wait_fresh(&k, 2_000);

        let res = tool_entity_related_docs(
            &k,
            &json!({
                "entity_koid": entity_a.to_hex(),
                "document_type": "audit_doc",
                "fields": ["dba", "bbl"],
                "subject": "alice",
                "roles": ["admin"],
                "tenant": "tenant-a",
                "k": 5,
            }),
        )
        .unwrap();
        assert_eq!(res["mode"], "bm25");
        assert_eq!(res["provenance_boundary"], "entity_to_document_similarity");
        assert_eq!(res["entity"]["matched_via_fields"], json!(["dba", "bbl"]));
        let hits = res["results"].as_array().unwrap();
        assert!(!hits.is_empty(), "{res}");
        assert!(hits.iter().all(|h| h["koid"] == doc_a.to_hex()), "{res}");

        // Cross-tenant and nonexistent KOID return the same opaque error (no existence oracle).
        let denied = tool_entity_related_docs(
            &k,
            &json!({
                "entity_koid": entity_a.to_hex(),
                "document_type": "audit_doc",
                "subject": "bob",
                "roles": ["admin"],
                "tenant": "tenant-b",
            }),
        )
        .unwrap_err();
        let mut fake_koid = entity_a.to_hex();
        let last = fake_koid.pop().unwrap();
        fake_koid.push(if last == '0' { '1' } else { '0' });
        let missing = tool_entity_related_docs(
            &k,
            &json!({
                "entity_koid": fake_koid,
                "document_type": "audit_doc",
                "subject": "bob",
                "roles": ["admin"],
                "tenant": "tenant-b",
            }),
        )
        .unwrap_err();
        assert_eq!(denied, "ACCESS_DENIED: entity is not accessible");
        assert_eq!(missing, denied);

        // Reserved types, unbounded wait_for_freshness_ms, duplicates, bad KOID, and bad k fail closed.
        for bad in [
            json!({"entity_koid": entity_a.to_hex(), "document_type": "aikoql:canonical"}),
            json!({"entity_koid": entity_a.to_hex(), "document_type": "audit_doc", "wait_for_freshness_ms": 60_000}),
            json!({"entity_koid": entity_a.to_hex(), "document_type": "audit_doc", "fields": ["dba", "dba"]}),
            json!({"entity_koid": entity_a.to_hex(), "document_type": "audit_doc", "fields": [" dba "]}),
            json!({"entity_koid": "not-a-koid", "document_type": "audit_doc"}),
            json!({"entity_koid": entity_a.to_hex(), "document_type": "audit_doc", "k": 999}),
        ] {
            assert!(tool_entity_related_docs(&k, &bad).is_err(), "{bad}");
        }
    }
}
