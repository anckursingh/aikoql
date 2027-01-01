//! Saving an ingested document into the knowledge base, whole and provably complete.
//!
//! Compile is a dry-run preview. Saving writes every page (the text itself), fragment, chunk,
//! entity, relation and fact of the document as objects tagged with the document, then reads
//! them back from the kernel and records a manifest (`planned` against `stored`, per kind) on the
//! document. `complete` is true only when every count matches; any gap is named, never hidden.
//! Ids are deterministic and tenant-scoped, so saving again updates in place and removal then
//! re-saving shows the objects again (see `derived_ids`).

use crate::derived_ids::{identity_koid, live_koid};
use crate::imports::{fresh_run_id, ImportSink};
use crate::{
    json, ExtensionMap, ForgetMode, Kernel, KnowledgeContext, Lifecycle, LifecycleState, Metadata,
    Origin, RelationshipRef, Subject, J,
};
use aikoql_ingestion::{CommitAction, CompilationResult, DocumentModel, FragmentContent};
use aikoql_kernel::{Direction, KnowledgeObject, Value, KOID};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

pub(crate) const T_PAGE: &str = "DocumentPage";
pub(crate) const T_CHUNK: &str = "DocumentChunk";
pub(crate) const T_FRAGMENT: &str = "DocumentFragment";
pub(crate) const T_FACT: &str = "DocumentFact";
pub(crate) const T_ENTITY: &str = "DocumentEntity";
pub(crate) const DOC_TYPES: [&str; 5] = [T_PAGE, T_FRAGMENT, T_CHUNK, T_ENTITY, T_FACT];

/// Edge types the structure itself uses; a document's own relations are everything else.
const RESERVED: [&str; 5] = [
    "part_of",
    "on_page",
    "about",
    "extracted_from",
    "mentioned_in",
];

/// One object to save, with the edges it carries.
struct Obj {
    ty: &'static str,
    koid: KOID,
    props: BTreeMap<String, Value>,
    edges: Vec<(String, KOID)>,
}

/// What saving the document means: every object, and the counts the result must match.
struct Plan {
    objects: Vec<Obj>,
    pages: usize,
    page_chars: usize,
    chunks: usize,
    fragments: usize,
    entities: usize,
    facts: usize,
    relations: usize,
    pages_without_chunks: usize,
    supplemented_pages: Vec<u32>,
    merged: J,
}

fn text(s: &str) -> Value {
    Value::Text(s.to_string())
}

fn int(n: usize) -> Value {
    Value::Int(n as i64)
}

/// The tag every saved object carries, so a document's knowledge can be found and removed.
fn doc_tag(sha: &str) -> String {
    format!("doc:{}", &sha[..sha.len().min(16)])
}

/// `relates to` -> `relates_to`; an empty predicate is `related_to`; a structural name is kept apart.
fn predicate(p: &str) -> String {
    let mut out: String = p
        .trim()
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '_' })
        .collect();
    out = out.trim_matches('_').to_string();
    if out.is_empty() {
        out = "related_to".into();
    }
    if RESERVED.contains(&out.as_str()) {
        out.push_str("_rel");
    }
    out
}

fn name_key(name: &str) -> String {
    name.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Cut long evidence text for display fields; the full text lives in the page and chunk objects.
fn cut(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// The first `n` characters of `s` on one line, with an ellipsis when cut: what a person sees as a name.
fn excerpt(s: &str, n: usize) -> String {
    let one_line = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() > n {
        format!("{}…", cut(&one_line, n))
    } else {
        one_line
    }
}

/// "page 5" or "pages 12–13".
fn page_range(start: u32, end: u32) -> String {
    if end <= start {
        format!("page {start}")
    } else {
        format!("pages {start}–{end}")
    }
}

/// entity name -> (ontology class, attributes) from the compiler's commit plan
type ClassOf = HashMap<String, (Option<String>, Vec<(String, String)>)>;

/// What `ensure_entity` needs to name and describe an entity object.
struct EntityCtx<'a> {
    class_of: &'a ClassOf,
    doc_koid: KOID,
    doc_hex: &'a str,
    id: &'a dyn Fn(&str, &str) -> KOID,
}

/// The entity object for `name`, created on first sight (`implicit` when only a relation, fact or
/// chunk mentioned it, so that no relation ever loses an endpoint).
fn ensure_entity(
    entities: &mut Vec<Obj>,
    idx: &mut HashMap<String, usize>,
    c: &EntityCtx,
    name: &str,
    implicit: bool,
    e: Option<&aikoql_ingestion::EntityCandidate>,
) -> usize {
    let key = name_key(name);
    if let Some(&i) = idx.get(&key) {
        return i;
    }
    let koid = (c.id)("entity", &key);
    let (class, attrs) = c.class_of.get(&key).cloned().unwrap_or((None, vec![]));
    let mut props = BTreeMap::new();
    props.insert("document".into(), text(c.doc_hex));
    props.insert("ordinal".into(), int(entities.len()));
    props.insert("name".into(), text(name.trim()));
    let kind = class
        .or_else(|| e.and_then(|e| e.type_hint.clone()))
        .unwrap_or_else(|| "Entity".into());
    props.insert("entity_type".into(), text(&kind));
    props.insert("implicit".into(), Value::Bool(implicit));
    if let Some(e) = e {
        props.insert("confidence".into(), Value::Float(f64::from(e.confidence)));
        props.insert("mention_count".into(), int(e.mentions.len()));
        props.insert(
            "mentions".into(),
            Value::List(
                e.mentions
                    .iter()
                    .take(3)
                    .map(|m| text(&cut(m, 300)))
                    .collect(),
            ),
        );
        if let Some(pg) = e.evidence.page {
            props.insert("page".into(), int(pg as usize));
        }
    }
    for (a, v) in attrs.iter().take(30) {
        props.insert(format!("attr.{a}"), text(&cut(v, 500)));
    }
    entities.push(Obj {
        ty: T_ENTITY,
        koid,
        props,
        edges: vec![("extracted_from".into(), c.doc_koid)],
    });
    idx.insert(key, entities.len() - 1);
    entities.len() - 1
}

fn graph_scope(tenant: Option<&str>, sha: &str) -> String {
    match tenant {
        Some(t) => format!("{t}\u{1f}{sha}"),
        None => sha.to_string(),
    }
}

fn graph_object_id(k: &Kernel, scope: &str, kind: &str, key: &str) -> KOID {
    live_koid(k, |generation| {
        graph_generation_id(scope, kind, key, generation)
    })
}

fn graph_generation_id(scope: &str, kind: &str, key: &str, generation: u32) -> KOID {
    let mut parts = vec![kind.to_string(), key.to_string()];
    if generation > 0 {
        parts.push(format!("generation {generation}"));
    }
    identity_koid("aikoql:doc-graph", scope, &parts)
}

fn read_chunk_at(
    k: &Kernel,
    subject: &Subject,
    doc: &KnowledgeObject,
    scope: &str,
    ordinal: u64,
) -> Option<KnowledgeObject> {
    // A resaved chunk can have retired generations. Keep the discovery
    // work small and stop on any authorization or lookup failure.
    for generation in 0..4 {
        let id = graph_generation_id(scope, "chunk", &ordinal.to_string(), generation);
        let chunk = k.get(KnowledgeContext::from(subject), &id).ok()?;
        if chunk.lifecycle.state == LifecycleState::Deleted {
            continue;
        }
        let same_document = matches!(
            chunk.properties.get("document"), Some(Value::Text(id)) if id == &doc.koid.to_hex()
        );
        let same_ordinal = matches!(
            chunk.properties.get("ordinal"), Some(Value::Int(i)) if u64::try_from(*i).ok() == Some(ordinal)
        );
        return (chunk.metadata.type_name == T_CHUNK
            && chunk.metadata.tenant == doc.metadata.tenant
            && same_document
            && same_ordinal)
            .then_some(chunk);
    }
    None
}

fn readable_document(
    k: &Kernel,
    subject: &Subject,
    document: &str,
    tenant: Option<&str>,
) -> Option<KnowledgeObject> {
    let id = KOID::from_hex(document).ok()?;
    let doc = k.get(KnowledgeContext::from(subject), &id).ok()?;
    (doc.lifecycle.state != LifecycleState::Deleted
        && doc.metadata.type_name == "aikoql:document"
        && doc.metadata.tenant.as_deref() == tenant)
        .then_some(doc)
}

pub(crate) fn first_chunk_for_document(
    k: &Kernel,
    subject: &Subject,
    document: &str,
    tenant: Option<&str>,
) -> Option<KnowledgeObject> {
    let doc = readable_document(k, subject, document, tenant)?;
    let scope = graph_scope(tenant, &sha_of(&doc).ok()?);
    read_chunk_at(k, subject, &doc, &scope, 0)
}

/// Fetch a readable neighbor of a regular embedded chunk. OCR page
/// supplements have a different identity scheme.
pub(crate) fn adjacent_chunk(
    k: &Kernel,
    subject: &Subject,
    document: &str,
    seed: &str,
    ordinal: u64,
    tenant: Option<&str>,
) -> Option<KnowledgeObject> {
    let doc = readable_document(k, subject, document, tenant)?;
    let scope = graph_scope(tenant, &sha_of(&doc).ok()?);
    if read_chunk_at(k, subject, &doc, &scope, ordinal)?.koid != KOID::from_hex(seed).ok()? {
        return None;
    }
    [ordinal.checked_add(1), ordinal.checked_sub(1)]
        .into_iter()
        .flatten()
        .find_map(|index| read_chunk_at(k, subject, &doc, &scope, index))
}

fn plan_objects(
    k: &Kernel,
    doc: &DocumentModel,
    cr: &CompilationResult,
    doc_koid: KOID,
    sha: &str,
    tenant: Option<&str>,
) -> Plan {
    let scope = graph_scope(tenant, sha);
    let id = |kind: &str, key: &str| graph_object_id(k, &scope, kind, key);
    let doc_hex = doc_koid.to_hex();
    let mut objects: Vec<Obj> = Vec::new();
    let base = |props: &mut BTreeMap<String, Value>, ordinal: usize| {
        props.insert("document".into(), text(&doc_hex));
        props.insert("ordinal".into(), int(ordinal));
    };

    // pages: the text itself, in full
    let mut page_ids: HashMap<u32, KOID> = HashMap::new();
    for (i, p) in doc.pages.iter().enumerate() {
        let koid = id("page", &format!("{i}:{}", p.page_number));
        page_ids.insert(p.page_number, koid);
        let mut props = BTreeMap::new();
        base(&mut props, i);
        props.insert("page".into(), int(p.page_number as usize));
        props.insert("name".into(), text(&format!("Page {}", p.page_number)));
        props.insert("text".into(), text(&p.text));
        props.insert("char_count".into(), int(p.text.chars().count()));
        props.insert("source".into(), text(&p.source));
        if let Some(c) = p.ocr_confidence {
            props.insert("ocr_confidence".into(), Value::Float(f64::from(c)));
        }
        objects.push(Obj {
            ty: T_PAGE,
            koid,
            props,
            edges: vec![("part_of".into(), doc_koid)],
        });
    }
    let page_chars: usize = doc.pages.iter().map(|p| p.text.chars().count()).sum();

    // entities: from the compiler's plan (class, attributes) and the IR (mentions, confidence)
    let mut class_of: ClassOf = HashMap::new();
    for a in &cr.commit_plan.actions {
        if let CommitAction::CreateKO {
            entity_name,
            class_name,
            properties,
            ..
        } = a
        {
            if !entity_name.starts_with("rel:") {
                class_of.insert(
                    name_key(entity_name),
                    (class_name.clone(), properties.clone()),
                );
            }
        }
    }
    let ctx = EntityCtx {
        class_of: &class_of,
        doc_koid,
        doc_hex: &doc_hex,
        id: &id,
    };
    let mut entity_idx: HashMap<String, usize> = HashMap::new();
    let mut entities: Vec<Obj> = Vec::new();
    for e in &cr.ir.entities {
        ensure_entity(
            &mut entities,
            &mut entity_idx,
            &ctx,
            &e.name,
            false,
            Some(e),
        );
    }

    // chunks: the retrieval units, each tied to its pages and to the entities it mentions
    let mut mentioned: HashMap<usize, Vec<KOID>> = HashMap::new();
    let mut covered: BTreeSet<u32> = BTreeSet::new();
    for (i, ec) in cr.embedded_chunks.iter().enumerate() {
        let c = &ec.chunk;
        let koid = id("chunk", &i.to_string());
        let mut props = BTreeMap::new();
        base(&mut props, i);
        props.insert(
            "name".into(),
            text(&format!(
                "Chunk {} · {}: {}",
                i + 1,
                page_range(c.position.start_page, c.position.end_page),
                excerpt(&c.text, 60)
            )),
        );
        props.insert("chunk_id".into(), text(&c.chunk_id));
        props.insert("chunk_index".into(), int(c.position.chunk_index));
        props.insert("start_page".into(), int(c.position.start_page as usize));
        props.insert("end_page".into(), int(c.position.end_page as usize));
        props.insert("char_offset".into(), int(c.position.char_offset));
        props.insert("text".into(), text(&c.text));
        props.insert("char_count".into(), int(c.text.chars().count()));
        props.insert(
            "heading_path".into(),
            text(&c.structure.heading_path.join(" > ")),
        );
        props.insert("source_type".into(), text(&c.structure.source_type));
        if let Some(t) = &c.structure.section_title {
            props.insert("section_title".into(), text(t));
        }
        let mut edges = vec![("part_of".to_string(), doc_koid)];
        for pg in c.position.start_page..=c.position.end_page.max(c.position.start_page) {
            covered.insert(pg);
            if let Some(p) = page_ids.get(&pg) {
                edges.push(("on_page".into(), *p));
            }
        }
        for name in &c.entity_mentions {
            let ei = ensure_entity(&mut entities, &mut entity_idx, &ctx, name, true, None);
            mentioned.entry(ei).or_default().push(koid);
        }
        objects.push(Obj {
            ty: T_CHUNK,
            koid,
            props,
            edges,
        });
    }
    // A page with text that no chunk covers (an OCR'd image page, say) would be stored but could never
    // be found by a chunk search: give it a chunk of its own, and say so in the manifest.
    let mut supplemented: Vec<u32> = Vec::new();
    for (i, p) in doc.pages.iter().enumerate() {
        if p.text.chars().all(char::is_whitespace) || covered.contains(&p.page_number) {
            continue;
        }
        let n = cr.embedded_chunks.len() + supplemented.len();
        let koid = id("chunk", &format!("page-text:{i}:{}", p.page_number));
        let mut props = BTreeMap::new();
        base(&mut props, n);
        props.insert(
            "name".into(),
            text(&format!(
                "Chunk · page {}: {}",
                p.page_number,
                excerpt(&p.text, 60)
            )),
        );
        props.insert(
            "chunk_id".into(),
            text(&format!("page-text/{}", p.page_number)),
        );
        props.insert("chunk_index".into(), int(n));
        props.insert("start_page".into(), int(p.page_number as usize));
        props.insert("end_page".into(), int(p.page_number as usize));
        props.insert("char_offset".into(), int(0));
        props.insert("text".into(), text(&p.text));
        props.insert("char_count".into(), int(p.text.chars().count()));
        props.insert("heading_path".into(), text(""));
        props.insert("source_type".into(), text("page-text"));
        let mut edges = vec![("part_of".to_string(), doc_koid)];
        if let Some(pg) = page_ids.get(&p.page_number) {
            edges.push(("on_page".into(), *pg));
        }
        objects.push(Obj {
            ty: T_CHUNK,
            koid,
            props,
            edges,
        });
        supplemented.push(p.page_number);
        covered.insert(p.page_number);
    }
    let pages_without_chunks = doc
        .pages
        .iter()
        .filter(|p| p.text.chars().any(|c| !c.is_whitespace()) && !covered.contains(&p.page_number))
        .count();

    // fragments: the compiler's canonical segmentation, tables and images included
    for (i, f) in cr.fragments.iter().enumerate() {
        let koid = id("fragment", &i.to_string());
        let mut props = BTreeMap::new();
        base(&mut props, i);
        let frag_page = f.context.page.or_else(|| f.source.as_ref().map(|s| s.page));
        let frag_what = match &f.content {
            FragmentContent::Text(t) | FragmentContent::Code(t) => excerpt(t, 60),
            _ => "(non-text content)".to_string(),
        };
        props.insert(
            "name".into(),
            text(&format!(
                "{:?} fragment{}: {frag_what}",
                f.modality,
                frag_page.map_or(String::new(), |p| format!(" · page {p}"))
            )),
        );
        props.insert("fragment_id".into(), text(&f.fragment_id));
        props.insert("modality".into(), text(&format!("{:?}", f.modality)));
        props.insert("confidence".into(), Value::Float(f64::from(f.confidence)));
        let page = f.context.page.or_else(|| f.source.as_ref().map(|s| s.page));
        if let Some(pg) = page {
            props.insert("page".into(), int(pg as usize));
        }
        props.insert(
            "heading_path".into(),
            text(&f.context.heading_path.join(" > ")),
        );
        match &f.content {
            FragmentContent::Text(t) | FragmentContent::Code(t) => {
                props.insert("text".into(), text(t));
            }
            other => {
                props.insert(
                    "content".into(),
                    text(&serde_json::to_string(other).unwrap_or_default()),
                );
            }
        }
        let mut edges = vec![("part_of".to_string(), doc_koid)];
        if let Some(p) = page.and_then(|pg| page_ids.get(&pg)) {
            edges.push(("on_page".into(), *p));
        }
        objects.push(Obj {
            ty: T_FRAGMENT,
            koid,
            props,
            edges,
        });
    }

    // relations: real edges between entity objects, deduplicated on (subject, predicate, object)
    let mut seen: HashSet<(usize, String, usize)> = HashSet::new();
    for r in &cr.ir.relations {
        let s_i = ensure_entity(&mut entities, &mut entity_idx, &ctx, &r.subject, true, None);
        let o_i = ensure_entity(&mut entities, &mut entity_idx, &ctx, &r.object, true, None);
        let pred = predicate(&r.predicate);
        if seen.insert((s_i, pred.clone(), o_i)) {
            let target = entities[o_i].koid;
            entities[s_i].edges.push((pred, target));
        }
    }
    let relations = seen.len();

    // facts: the statements, with the source text they were read from, linked to their entities
    let mut fact_objs: Vec<Obj> = Vec::new();
    for (i, f) in cr.ir.facts.iter().enumerate() {
        let koid = id("fact", &i.to_string());
        let mut props = BTreeMap::new();
        base(&mut props, i);
        props.insert("name".into(), text(&excerpt(&f.statement, 80)));
        props.insert("statement".into(), text(&f.statement));
        props.insert("confidence".into(), Value::Float(f64::from(f.confidence)));
        props.insert("entities".into(), text(&f.entities.join("; ")));
        if let Some(src) = &f.snippet {
            props.insert("source_text".into(), text(src));
        }
        if let Some(pg) = f.evidence.page {
            props.insert("page".into(), int(pg as usize));
        }
        let mut edges = vec![("part_of".to_string(), doc_koid)];
        for n in &f.entities {
            let ei = ensure_entity(&mut entities, &mut entity_idx, &ctx, n, true, None);
            edges.push(("about".into(), entities[ei].koid));
        }
        fact_objs.push(Obj {
            ty: T_FACT,
            koid,
            props,
            edges,
        });
    }
    for (ei, chunks) in mentioned {
        for c in chunks {
            entities[ei].edges.push(("mentioned_in".into(), c));
        }
    }
    let planned_entities = entities.len();
    let merged = json!({
        "entities": cr.ir.entities.len().saturating_sub(entities.iter().filter(|e| e.props.get("implicit") == Some(&Value::Bool(false))).count()),
        "relations": cr.ir.relations.len().saturating_sub(relations),
        "implicit_entities": entities.iter().filter(|e| e.props.get("implicit") == Some(&Value::Bool(true))).count(),
    });
    objects.extend(entities);
    objects.extend(fact_objs);
    Plan {
        pages: doc.pages.len(),
        page_chars,
        chunks: cr.embedded_chunks.len() + supplemented.len(),
        fragments: cr.fragments.len(),
        entities: planned_entities,
        facts: cr.ir.facts.len(),
        relations,
        pages_without_chunks,
        supplemented_pages: supplemented,
        merged,
        objects,
    }
}

fn tenant_of(ko: &KnowledgeObject) -> Option<String> {
    ko.metadata.tenant.clone()
}

fn admin(tenant: Option<&str>) -> Subject {
    let s = Subject::with_roles("system", &["admin"]).internal();
    match tenant {
        Some(t) => s.in_tenant(t),
        None => s,
    }
}

/// The saved objects of `ty` that belong to this document and tenant (live ones only).
/// Does `o` belong to this document? It carries the document's tag, or it names the document in its
/// `document` property. The second test matters: a leftover of an earlier save that lost its tag would
/// otherwise be invisible to the count, to pruning and to removal.
fn belongs(o: &KnowledgeObject, tag: &str, doc_hex: &str) -> bool {
    o.metadata.tags.iter().any(|t| t == tag)
        || matches!(o.properties.get("document"), Some(Value::Text(d)) if d == doc_hex)
}

/// The saved objects of `ty` that belong to this document and tenant (live ones only).
fn saved(k: &Kernel, ty: &str, doc_ko: &KnowledgeObject) -> Vec<KnowledgeObject> {
    let tenant = tenant_of(doc_ko);
    let tag = sha_of(doc_ko).map(|s| doc_tag(&s)).unwrap_or_default();
    let hex = doc_ko.koid.to_hex();
    k.scan_by_type(&admin(tenant.as_deref()), ty)
        .unwrap_or_default()
        .into_iter()
        .filter(|o| o.metadata.tenant.as_deref() == tenant.as_deref() && belongs(o, &tag, &hex))
        .collect()
}

fn readable_document_objects(
    k: &Kernel,
    ty: &str,
    doc: &KnowledgeObject,
    subject: &Subject,
) -> Result<Vec<KnowledgeObject>, String> {
    let tenant = tenant_of(doc);
    let ctx = match &tenant {
        Some(name) => subject.clone().in_tenant(name),
        None => subject.clone(),
    };
    let tag = doc_tag(&sha_of(doc)?);
    let hex = doc.koid.to_hex();
    let rows = k
        .scan_by_type(&ctx, ty)
        .map_err(|error| error.to_string())?;
    Ok(rows
        .into_iter()
        .filter(|o| o.metadata.tenant == tenant && belongs(o, &tag, &hex))
        .collect())
}

/// AK-7: every live object saved from this document (pages, fragments, chunks, entities, facts).
pub(crate) fn saved_koids(k: &Kernel, doc_ko: &KnowledgeObject) -> Vec<KOID> {
    DOC_TYPES
        .iter()
        .flat_map(|ty| saved(k, ty, doc_ko))
        .map(|o| o.koid)
        .collect()
}

/// AK-7: remove an erased document's uploaded bytes and their derived files (`{db}.artifacts/{sha}*`) unless a live
/// or soft-deleted document, in any tenant and whatever its access rules, still has the same content (artifacts are shared by
/// hash). Returns how many were removed.
pub(crate) fn remove_artifacts(k: &Kernel, db_path: &str, sha: &str) -> Result<usize, String> {
    if sha.is_empty() {
        return Ok(0);
    }
    // unfiltered by access rules: only when no document at all still has this content
    if k.document_sha_in_use(sha).map_err(|e| e.to_string())? {
        return Ok(0);
    }
    let dir = std::path::PathBuf::from(format!("{db_path}.artifacts"));
    let mut removed = 0;
    for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        // the artifact itself, or a file derived from it (`{sha}.batches.json`, `{sha}.batch-…`): never another hash
        let name = e.file_name().to_string_lossy().into_owned();
        if name == sha
            || name
                .strip_prefix(sha)
                .is_some_and(|rest| rest.starts_with('.'))
        {
            let p = e.path();
            let r = if p.is_dir() {
                std::fs::remove_dir_all(&p)
            } else {
                std::fs::remove_file(&p)
            };
            r.map_err(|e| format!("{}: {e}", p.display()))?;
            removed += 1;
        }
    }
    Ok(removed)
}

/// AK-7: remove the uploads of erased documents (the kernel records each erased document's content hash, whichever path
/// erased it), unless a live or soft-deleted document still has the same content; each recorded hash is then cleared.
/// Only recorded hashes are touched: an upload in progress, or a document access rules hide, is never at risk.
pub(crate) fn sweep_erased_artifacts(k: &Kernel, db_path: &str) -> Result<usize, String> {
    let mut removed = 0;
    for sha in k.erased_document_shas().map_err(|e| e.to_string())? {
        removed += remove_artifacts(k, db_path, &sha)?;
        // a standby refuses writes: its row is cleared when the leader's clear replicates
        let _ = k.clear_erased_document_sha(&sha);
    }
    Ok(removed)
}

fn sha_of(ko: &KnowledgeObject) -> Result<String, String> {
    match ko.properties.get("sha256") {
        Some(Value::Text(s)) if !s.is_empty() => Ok(s.clone()),
        _ => Err("document missing sha256 property".into()),
    }
}

/// Write the document's whole knowledge and return the verified manifest.
pub(crate) fn commit_knowledge(
    k: &Kernel,
    doc_ko: &KnowledgeObject,
    doc: &DocumentModel,
    cr: &CompilationResult,
    failed_batches: usize,
    writer: &Subject,
    progress: &dyn Fn(usize, usize),
) -> Result<J, String> {
    let sha = sha_of(doc_ko)?;
    let tenant = tenant_of(doc_ko);
    let tag = doc_tag(&sha);
    let plan = plan_objects(k, doc, cr, doc_ko.koid, &sha, tenant.as_deref());

    // written as the caller: the kernel authorizes every object, not a privileged system identity
    let sink = ImportSink::new(k, fresh_run_id(), writer.clone(), vec![]);
    let total = plan.objects.len();
    let (mut written, mut present): (usize, BTreeMap<&str, HashSet<KOID>>) = (0, BTreeMap::new());
    for (n, o) in plan.objects.iter().enumerate() {
        let ko = KnowledgeObject {
            koid: o.koid,
            version: 0,
            commit_ts: 0,
            metadata: Metadata {
                type_name: o.ty.into(),
                tenant: tenant.clone(),
                schema_version: 1,
                tags: vec!["document-graph".into(), tag.clone()],
            },
            properties: o.props.clone(),
            semantic: None,
            relationships: o
                .edges
                .iter()
                .map(|(rel, to)| RelationshipRef {
                    rel_type: rel.clone(),
                    target: *to,
                    direction: Direction::Outbound,
                })
                .collect(),
            event_refs: vec![],
            // whoever may read the document may read what was read out of it, and no one else
            security: doc_ko.security.clone(),
            lifecycle: Lifecycle {
                state: LifecycleState::Draft,
                origin: Origin::Human,
            },
            extensions: ExtensionMap::new(),
        };
        present.entry(o.ty).or_default().insert(o.koid);
        written += usize::from(
            sink.put(ko, "document-graph", "saved from a document")
                .map_err(|e| e.to_string())?,
        );
        if n % 250 == 0 {
            progress(n, total);
        }
    }
    progress(total, total);
    // what an earlier save wrote and this one no longer contains, or a leftover that names this
    // document: removed as the writer. One the writer may not remove does not fail the save: it is
    // counted and named in the manifest (it is still stored, so the n-of-n will not match).
    let ctx = KnowledgeContext::from(writer.clone());
    let (mut pruned, mut unremovable) = (0usize, 0usize);
    for ty in DOC_TYPES {
        let keep = present.get(ty);
        for ko in saved(k, ty, doc_ko) {
            if keep.is_some_and(|set| set.contains(&ko.koid)) {
                continue;
            }
            match k.forget(
                ctx.clone(),
                &ko.koid,
                ForgetMode::Tombstone,
                None,
                Some("no longer part of the saved document".into()),
            ) {
                Ok(_) => pruned += 1,
                Err(aikoql_kernel::KError::AccessDenied { .. }) => unremovable += 1,
                Err(e) => return Err(e.to_string()),
            }
        }
    }

    // read it all back: a count is only believed when the kernel gives the objects back
    let by_type: HashMap<&str, Vec<KnowledgeObject>> = DOC_TYPES
        .iter()
        .map(|ty| (*ty, saved(k, ty, doc_ko)))
        .collect();
    let stored_page_chars: usize = by_type[T_PAGE]
        .iter()
        .map(|p| match p.properties.get("text") {
            Some(Value::Text(t)) => t.chars().count(),
            _ => 0,
        })
        .sum();
    let stored_relations: usize = by_type[T_ENTITY]
        .iter()
        .flat_map(|e| e.relationships.iter())
        .filter(|r| !RESERVED.contains(&r.rel_type.as_str()))
        .count();
    let kinds = [
        ("pages", plan.pages, by_type[T_PAGE].len()),
        ("fragments", plan.fragments, by_type[T_FRAGMENT].len()),
        ("chunks", plan.chunks, by_type[T_CHUNK].len()),
        ("entities", plan.entities, by_type[T_ENTITY].len()),
        ("relations", plan.relations, stored_relations),
        ("facts", plan.facts, by_type[T_FACT].len()),
    ];
    let mut gaps: Vec<String> = kinds
        .iter()
        .filter(|(_, p, s)| p != s)
        .map(|(n, p, s)| {
            if s > p {
                format!("{n}: {s} stored, {p} planned: {} leftover object(s) naming this document could not be removed with your permissions", s - p)
            } else {
                format!("{n}: {s} stored of {p} planned")
            }
        })
        .collect();
    if stored_page_chars != plan.page_chars {
        gaps.push(format!(
            "page text: {stored_page_chars} characters stored of {}",
            plan.page_chars
        ));
    }
    if failed_batches > 0 {
        gaps.push(format!(
            "{failed_batches} batch(es) of the document failed: their pages are missing"
        ));
    }
    if plan.pages_without_chunks > 0 {
        gaps.push(format!(
            "{} page(s) with text are in no chunk",
            plan.pages_without_chunks
        ));
    }
    Ok(json!({
        "complete": gaps.is_empty(),
        "gaps": gaps,
        "kinds": kinds.iter().map(|(n, p, s)| (n.to_string(), json!({"planned": p, "stored": s}))).collect::<serde_json::Map<_, _>>(),
        "page_chars": {"planned": plan.page_chars, "stored": stored_page_chars},
        "pages_without_chunks": plan.pages_without_chunks,
        "supplemented_pages": plan.supplemented_pages,
        "failed_batches": failed_batches,
        "merged": plan.merged,
        "written": written,
        "pruned": pruned,
        "unremovable": unremovable,
    }))
}

/// Tombstone everything saved for this document.
pub(crate) fn remove_knowledge(
    k: &Kernel,
    doc_ko: &KnowledgeObject,
    caller: &Subject,
) -> Result<J, String> {
    // as the caller, like a save: an object someone else owns stays and is counted
    let ctx = KnowledgeContext::from(caller.clone());
    let (mut removed, mut unremovable) = (0usize, 0usize);
    for ty in DOC_TYPES {
        for ko in saved(k, ty, doc_ko) {
            match k.forget(
                ctx.clone(),
                &ko.koid,
                ForgetMode::Tombstone,
                None,
                Some("removed from the knowledge base".into()),
            ) {
                Ok(_) => removed += 1,
                Err(aikoql_kernel::KError::AccessDenied { .. }) => unremovable += 1,
                Err(e) => return Err(e.to_string()),
            }
        }
    }
    Ok(json!({"removed": removed, "unremovable": unremovable}))
}

/// A complete, paged listing of the document's saved objects of one kind.
pub(crate) fn list_objects(k: &Kernel, args: &J) -> Result<J, String> {
    let hex = args
        .get("koid")
        .and_then(J::as_str)
        .ok_or("missing: koid")?;
    let koid = KOID::from_hex(hex).map_err(|e| e.to_string())?;
    let subject = crate::session::subject_of(args);
    let doc_ko = k
        .get(KnowledgeContext::from(subject.clone()), &koid)
        .map_err(|e| e.to_string())?;
    sha_of(&doc_ko)?; // a document, not any object
    let ty = match args.get("kind").and_then(J::as_str).unwrap_or("entity") {
        "page" => T_PAGE,
        "chunk" => T_CHUNK,
        "fragment" => T_FRAGMENT,
        "entity" => T_ENTITY,
        "fact" => T_FACT,
        other => {
            return Err(format!(
                "invalid request: kind must be page, chunk, fragment, entity or fact (got {other})"
            ))
        }
    };
    // REST GET query arguments are folded into strings; MCP supplies integers.
    let page_number = |key| {
        args.get(key)
            .and_then(|value| value.as_u64().or_else(|| value.as_str()?.parse().ok()))
    };
    let offset = usize::try_from(page_number("offset").unwrap_or(0)).unwrap_or(usize::MAX);
    let limit = page_number("limit").unwrap_or(50).clamp(1, 1000) as usize;
    let q = args
        .get("q")
        .and_then(J::as_str)
        .map(str::to_lowercase)
        .filter(|q| !q.is_empty());
    let mut all = readable_document_objects(k, ty, &doc_ko, &subject)?;
    let get = |o: &KnowledgeObject, p: &str| match o.properties.get(p) {
        Some(Value::Text(t)) => t.clone(),
        Some(Value::Int(n)) => n.to_string(),
        _ => String::new(),
    };
    if let Some(q) = &q {
        all.retain(|o| {
            ["text", "name", "statement", "content"]
                .iter()
                .any(|p| get(o, p).to_lowercase().contains(q.as_str()))
        });
    }
    let ordinal = |o: &KnowledgeObject| match o.properties.get("ordinal") {
        Some(Value::Int(n)) => *n,
        _ => 0,
    };
    all.sort_by_key(|o| (ordinal(o), o.koid));
    let total = all.len();
    let rows: Vec<J> = all
        .iter()
        .skip(offset)
        .take(limit)
        .map(|o| {
            let label = ["statement", "text", "content", "name"]
                .iter()
                .map(|p| get(o, p))
                .find(|v| !v.is_empty())
                .unwrap_or_default();
            json!({
                "koid": o.koid.to_hex(), "ordinal": ordinal(o), "kind": ty,
                "label": cut(&label, 200), "page": get(o, "page"),
                "entity_type": get(o, "entity_type"), "links": o.relationships.len(),
            })
        })
        .collect();
    let next = (offset + rows.len() < total).then_some(offset + rows.len());
    Ok(
        json!({"koid": hex, "kind": ty, "total": total, "offset": offset, "rows": rows, "next_offset": next}),
    )
}

/// The graph of one saved document: the document as the hub plus one page of its objects of one
/// kind. A browser cannot draw tens of thousands of nodes, so the view pages (entities most
/// connected first); `view` carries exact totals and `next_offset`, so nothing is ever a sample
/// that looks like the whole, and the saved objects are all reachable by paging or `document_objects`.
pub(crate) fn document_graph(
    k: &Kernel,
    subject: &Subject,
    doc_hex: &str,
    expected_tenant: Option<&str>,
    kind: &str,
    offset: usize,
    limit: usize,
) -> Result<String, String> {
    let koid = KOID::from_hex(doc_hex).map_err(|e| format!("bad koid: {e}"))?;
    let ctx = KnowledgeContext::from(subject.clone());
    let doc_ko = k.get(ctx, &koid).map_err(|e| match e {
        aikoql_kernel::KError::NotFound(_) | aikoql_kernel::KError::AccessDenied { .. } => {
            "document not found in selected tenant".to_string()
        }
        other => other.to_string(),
    })?;
    if expected_tenant.is_some_and(|tenant| doc_ko.metadata.tenant.as_deref() != Some(tenant)) {
        return Err("document not found in selected tenant".into());
    }
    sha_of(&doc_ko)?; // a document, not any object
    let tenant = tenant_of(&doc_ko);
    let ty = match kind {
        "page" => T_PAGE,
        "chunk" => T_CHUNK,
        "fragment" => T_FRAGMENT,
        "entity" => T_ENTITY,
        "fact" => T_FACT,
        other => {
            return Err(format!(
                "invalid request: kind must be page, chunk, fragment, entity or fact (got {other})"
            ))
        }
    };
    let limit = limit.clamp(1, 2000);
    let by_ty: Vec<(&str, Vec<KnowledgeObject>)> = DOC_TYPES
        .iter()
        .map(|t| readable_document_objects(k, t, &doc_ko, subject).map(|rows| (*t, rows)))
        .collect::<Result<_, _>>()?;
    let totals: serde_json::Map<String, J> = [
        ("page", T_PAGE),
        ("fragment", T_FRAGMENT),
        ("chunk", T_CHUNK),
        ("entity", T_ENTITY),
        ("fact", T_FACT),
    ]
    .iter()
    .map(|(n, t)| {
        (
            n.to_string(),
            json!(by_ty
                .iter()
                .find(|(x, _)| x == t)
                .map_or(0, |(_, v)| v.len())),
        )
    })
    .collect();
    let mut objs: Vec<&KnowledgeObject> = by_ty
        .iter()
        .find(|(t, _)| *t == ty)
        .map(|(_, v)| v.iter().collect())
        .unwrap_or_default();
    let ordinal = |o: &KnowledgeObject| match o.properties.get("ordinal") {
        Some(Value::Int(n)) => *n,
        _ => 0,
    };
    // entities: the most connected first, so a page of the view is the page worth drawing
    if ty == T_ENTITY {
        objs.sort_by_key(|o| (std::cmp::Reverse(o.relationships.len()), ordinal(o), o.koid));
    } else {
        objs.sort_by_key(|o| (ordinal(o), o.koid));
    }
    let total = objs.len();
    let page: Vec<&KnowledgeObject> = objs.into_iter().skip(offset).take(limit).collect();
    let mut nodes: Vec<J> = Vec::new();
    let mut added: HashSet<String> = HashSet::new();
    crate::http::add_node_api(&mut nodes, &mut added, &doc_ko, true);
    for o in &page {
        crate::http::add_node_api(&mut nodes, &mut added, o, true);
    }
    let mut edges: Vec<J> = Vec::new();
    let mut degree: HashMap<String, usize> = HashMap::new();
    for o in &page {
        for r in &o.relationships {
            let target = r.target.to_hex();
            if added.contains(&target) {
                *degree.entry(o.koid.to_hex()).or_insert(0) += 1;
                *degree.entry(target.clone()).or_insert(0) += 1;
                edges.push(
                    json!({"source": o.koid.to_hex(), "target": target, "rel_type": r.rel_type}),
                );
            }
        }
    }
    for n in &mut nodes {
        let c = degree
            .get(n["koid"].as_str().unwrap_or(""))
            .copied()
            .unwrap_or(0);
        n["size"] = json!((18 + c * 3).min(42));
        n["edge_count"] = json!(c);
    }
    let next = (offset + page.len() < total).then_some(offset + page.len());
    Ok(json!({
        "nodes": nodes, "edges": edges, "tenants": [], "tenant_filter": tenant,
        "document": doc_hex,
        "manifest": graph_info(&doc_ko)["manifest"],
        "view": {"kind": kind, "total": total, "offset": offset, "shown": page.len(), "next_offset": next, "totals": totals},
    })
    .to_string())
}

/// Documents being saved right now (a restart leaves `saving` with nothing running: reported as interrupted).
static SAVING: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

struct Saving(String);
impl Saving {
    fn reserve(koid: &KOID) -> Result<Self, String> {
        let id = koid.to_hex();
        let mut active = SAVING.lock().map_err(|_| "saving lock poisoned")?;
        if active.contains(&id) {
            return Err("document knowledge operation already in progress".into());
        }
        active.push(id.clone());
        Ok(Self(id))
    }
}

impl Drop for Saving {
    fn drop(&mut self) {
        if let Ok(mut r) = SAVING.lock() {
            r.retain(|k| k != &self.0);
        }
    }
}

/// How a document stands in the knowledge base, for `document_list` / `document_status`.
pub(crate) fn graph_info(ko: &KnowledgeObject) -> J {
    let get = |p: &str| match ko.properties.get(p) {
        Some(Value::Text(t)) if !t.is_empty() => Some(t.clone()),
        _ => None,
    };
    let num = |p: &str| match ko.properties.get(p) {
        Some(Value::Int(n)) => *n,
        _ => 0,
    };
    let mut status = get("graph_status").unwrap_or_else(|| "not_saved".into());
    if status == "saving"
        && !SAVING
            .lock()
            .map(|r| r.contains(&ko.koid.to_hex()))
            .unwrap_or(false)
    {
        status = "interrupted".into();
    }
    json!({
        "status": status,
        "phase": get("graph_phase"),
        "progress": num("graph_progress"),
        "total": num("graph_total"),
        "message": get("graph_message"),
        "manifest": get("graph_manifest").and_then(|m| serde_json::from_str::<J>(&m).ok()),
    })
}

/// Record status on the document as `subject`. The kernel authorizes this write, so succeeding is the
/// proof that the caller may change the document: saving and removing do it before any system write.
fn set_graph_checked(
    k: &Kernel,
    koid: &KOID,
    subject: &Subject,
    pairs: &[(&str, Value)],
) -> Result<(), String> {
    let props: BTreeMap<String, Value> = pairs
        .iter()
        .map(|(a, b)| (a.to_string(), b.clone()))
        .collect();
    k.set_document_properties(koid, props, subject)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn set_graph(k: &Kernel, koid: &KOID, subject: &Subject, pairs: &[(&str, Value)]) {
    if let Err(e) = set_graph_checked(k, koid, subject, pairs) {
        tracing::warn!(
            "document {}: could not record its knowledge-base status: {e}",
            koid.to_hex()
        );
    }
}

/// `document_commit`: save the document into the knowledge base. Runs in the background (compiling a
/// large book alone takes minutes); poll `document_status` for `graph.status`, `phase` and `progress`.
pub(crate) fn tool_document_commit(k: &Kernel, args: &J, db_path: &str) -> Result<J, String> {
    let hex = args
        .get("koid")
        .and_then(J::as_str)
        .ok_or("missing: koid")?;
    let koid = KOID::from_hex(hex).map_err(|e| e.to_string())?;
    let subject = crate::session::subject_of(args);
    let ko = k
        .get(KnowledgeContext::from(subject.clone()), &koid)
        .map_err(|e| e.to_string())?;
    let status = match ko.properties.get("status") {
        Some(Value::Text(t)) => t.clone(),
        _ => String::new(),
    };
    if status == "partial" {
        return Err("some batches of this document failed, so it is missing pages: upload the file again to finish it before saving it (a document is only saved whole)".into());
    }
    if status == "processing" || status == "interrupted" {
        return Err(format!("the document is {status}: wait for ingestion to finish (or upload it again) before saving it"));
    }
    let mime = match ko.properties.get("mime_type") {
        Some(Value::Text(t)) => t.clone(),
        _ => String::new(),
    };
    let sha = sha_of(&ko)?;
    let artifact = format!("{db_path}.artifacts/{sha}");
    let is_markdown = mime.contains("markdown") || mime == "text/md" || artifact.ends_with(".md");
    if mime.contains("rust") || artifact.ends_with(".rs") {
        return Err("saving Rust sources into the knowledge graph is not supported yet (their compiler produces a different shape); ingest them as plain text instead".into());
    }
    let commit_mime = if is_markdown {
        "text/plain".to_string()
    } else {
        mime.clone()
    };
    if !std::path::Path::new(&artifact).exists() {
        return Err(format!("artifact not found: {artifact}"));
    }
    let guard = Saving::reserve(&koid)?;
    // the caller must be able to change this document (the kernel checks) before anything is written for it
    set_graph_checked(
        k,
        &koid,
        &subject,
        &[
            ("graph_status", text("saving")),
            ("graph_phase", text("compiling")),
            ("graph_progress", Value::Int(0)),
            ("graph_total", Value::Int(0)),
            ("graph_message", text("")),
            ("graph_manifest", text("")),
        ],
    )?;
    let batches_total = match ko.properties.get("batches_total") {
        Some(Value::Int(n)) => *n,
        _ => 0,
    };
    let (k2, db_path) = (k.clone(), db_path.to_string());
    std::thread::spawn(move || {
        let _guard = guard;
        let result = (|| -> Result<J, String> {
            let (doc, cr, batches) = crate::tools::ingestion::compile_document_pipeline(
                &db_path,
                &sha,
                &commit_mime,
                &artifact,
                batches_total,
                &sha, // the content hash: unambiguous across documents (a KOID minted a minute apart shares its first characters)
            )?;
            let failed =
                batches.map_or(0, |b| b.iter().filter(|x| x["status"] == "failed").count());
            if failed > 0 {
                // a document is only ever saved whole: a partial one must not look like saved knowledge
                return Err(format!("{failed} batch(es) of this document failed, so pages are missing: upload the file again to finish it, then save it"));
            }
            let ko = k2
                .get(KnowledgeContext::from(subject.clone()), &koid)
                .map_err(|e| e.to_string())?;
            set_graph(&k2, &koid, &subject, &[("graph_phase", text("writing"))]);
            commit_knowledge(&k2, &ko, &doc, &cr, failed, &subject, &|done, total| {
                set_graph(
                    &k2,
                    &koid,
                    &subject,
                    &[
                        ("graph_progress", Value::Int(done as i64)),
                        ("graph_total", Value::Int(total as i64)),
                    ],
                );
            })
        })();
        match result {
            Ok(m) => {
                tracing::info!(
                    "document {} saved to the knowledge base: complete={}",
                    koid.to_hex(),
                    m["complete"]
                );
                set_graph(
                    &k2,
                    &koid,
                    &subject,
                    &[
                        ("graph_status", text("saved")),
                        ("graph_phase", text("done")),
                        ("graph_manifest", text(&m.to_string())),
                    ],
                );
            }
            Err(e) => {
                tracing::warn!(
                    "document {} could not be saved to the knowledge base: {e}",
                    koid.to_hex()
                );
                set_graph(
                    &k2,
                    &koid,
                    &subject,
                    &[
                        ("graph_status", text("failed")),
                        ("graph_message", text(&cut(&e, 500))),
                    ],
                );
            }
        }
    });
    Ok(json!({"koid": hex, "graph": {"status": "saving", "phase": "compiling"}}))
}

/// `document_uncommit`: take the document's knowledge out of the knowledge base (the document stays ingested).
pub(crate) fn tool_document_uncommit(k: &Kernel, args: &J) -> Result<J, String> {
    let hex = args
        .get("koid")
        .and_then(J::as_str)
        .ok_or("missing: koid")?;
    let koid = KOID::from_hex(hex).map_err(|e| e.to_string())?;
    let subject = crate::session::subject_of(args);
    let ko = k
        .get(KnowledgeContext::from(subject.clone()), &koid)
        .map_err(|e| e.to_string())?;
    sha_of(&ko)?; // a document: nothing is written onto any other object
    let _guard = Saving::reserve(&koid)?;
    // the caller must be able to change this document (the kernel checks) before anything is removed
    set_graph_checked(k, &koid, &subject, &[("graph_message", text(""))])?;
    let r = remove_knowledge(k, &ko, &subject)?;
    let left = r["unremovable"].as_u64().unwrap_or(0);
    let message = if left > 0 {
        format!("{left} saved object(s) owned by someone else could not be removed with your permissions")
    } else {
        String::new()
    };
    set_graph(
        k,
        &koid,
        &subject,
        &[
            ("graph_status", text("not_saved")),
            ("graph_manifest", text("")),
            ("graph_message", text(&message)),
        ],
    );
    Ok(
        json!({"koid": hex, "removed": r["removed"], "unremovable": r["unremovable"], "graph": {"status": "not_saved"}}),
    )
}

/// `document_objects`: the document's saved objects of one kind, paged; never a sample.
pub(crate) fn tool_document_objects(k: &Kernel, args: &J) -> Result<J, String> {
    list_objects(k, args)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::testkit::{kernel, tmp_db};
    use crate::tools::ingestion::tool_document_ingest;
    use aikoql_ingestion::PageModel;
    use aikoql_kernel::Value;
    use std::sync::Arc;

    const PAGES: usize = 12;

    /// A document of 12 pages with people, places and a marker on the last page.
    fn document() -> DocumentModel {
        let pages: Vec<PageModel> = (1..=PAGES)
            .map(|n| {
                let mut text = format!(
                    "Page {n}. Alice Johnson works at Acme Corporation in Paris. \
                     Acme Corporation acquired Beta Labs in Berlin. Bob Smith leads Beta Labs. \
                     Section {n} describes the Acme Corporation roadmap in detail for the board."
                );
                if n == PAGES {
                    text.push_str(" ZEBRA-END marks the last sentence of the document.");
                }
                PageModel {
                    page_number: n as u32,
                    char_count: text.chars().count(),
                    text,
                    source: "native".into(),
                    ocr_confidence: None,
                    images: vec![],
                }
            })
            .collect();
        let total_chars = pages.iter().map(|p| p.char_count).sum();
        DocumentModel {
            page_count: PAGES as u32,
            pages,
            total_chars,
            ocr_stats: None,
        }
    }

    fn compiled(doc: &DocumentModel) -> CompilationResult {
        aikoql_ingestion::compile_document_mock_with_policy(doc, &[], None, &Default::default())
    }

    /// An ingested document KO (the commit needs one to hang the manifest on).
    fn ingest(k: &Kernel, tenant: Option<&str>, tag: &str) -> KnowledgeObject {
        use base64::Engine;
        let db = tmp_db(tag);
        let mut args = json!({
            "filename": "book.txt", "mime_type": "text/plain",
            "content_base64": base64::engine::general_purpose::STANDARD.encode("placeholder text for the document object"),
        });
        if let Some(t) = tenant {
            args["tenant"] = json!(t);
        }
        let r = tool_document_ingest(k, &args, db.to_str().unwrap()).unwrap();
        let koid = aikoql_kernel::KOID::from_hex(r["koid"].as_str().unwrap()).unwrap();
        k.get(
            crate::KnowledgeContext::from(crate::Subject::with_roles("t", &["admin"])),
            &koid,
        )
        .unwrap()
    }

    fn live(k: &Kernel, ty: &str, tenant: Option<&str>) -> Vec<KnowledgeObject> {
        let s = crate::Subject::with_roles("t", &["admin"]);
        let s = match tenant {
            Some(t) => s.in_tenant(t),
            None => s,
        };
        k.scan_by_type(&s, ty)
            .unwrap()
            .into_iter()
            .filter(|o| o.metadata.tenant.as_deref() == tenant)
            .collect()
    }

    /// The caller that saves: an admin in the document's tenant.
    fn writer_for(ko: &KnowledgeObject) -> crate::Subject {
        let s = crate::Subject::with_roles("t", &["admin"]);
        match &ko.metadata.tenant {
            Some(t) => s.in_tenant(t),
            None => s,
        }
    }

    fn save(
        k: &Arc<Kernel>,
        ko: &KnowledgeObject,
        doc: &DocumentModel,
        cr: &CompilationResult,
    ) -> J {
        commit_knowledge(k, ko, doc, cr, 0, &writer_for(ko), &|_, _| {}).unwrap()
    }

    #[test]
    fn adjacent_chunks_require_access_to_the_document_and_its_tenant() {
        let (k, doc) = (kernel(), document());
        let ko = ingest(&k, Some("acme"), "adjacent-chunk");
        save(&k, &ko, &doc, &compiled(&doc));
        let target = ko.koid.to_hex();
        let writer = writer_for(&ko);
        let scope = graph_scope(Some("acme"), &sha_of(&ko).unwrap());
        let seed = graph_object_id(&k, &scope, "chunk", "0").to_hex();
        assert_eq!(
            first_chunk_for_document(&k, &writer, &target, Some("acme"))
                .unwrap()
                .koid
                .to_hex(),
            seed
        );
        let found = adjacent_chunk(&k, &writer, &target, &seed, 0, Some("acme")).unwrap();
        assert_eq!(found.properties.get("ordinal"), Some(&Value::Int(1)));
        assert!(adjacent_chunk(&k, &writer, &target, &seed, 0, Some("other")).is_none());
        let outsider = crate::Subject::with_roles("t", &["admin"]).in_tenant("other");
        assert!(adjacent_chunk(&k, &outsider, &target, &seed, 0, Some("acme")).is_none());
        assert!(first_chunk_for_document(&k, &outsider, &target, Some("acme")).is_none());
        assert!(adjacent_chunk(&k, &writer, &target, &target, 0, Some("acme")).is_none());
    }

    #[test]
    fn saving_stores_every_page_chunk_fragment_entity_and_fact_and_proves_it() {
        let (k, doc) = (kernel(), document());
        let cr = compiled(&doc);
        assert!(
            !cr.ir.entities.is_empty()
                && !cr.embedded_chunks.is_empty()
                && !cr.fragments.is_empty(),
            "the fixture must exercise every kind"
        );
        let ko = ingest(&k, None, "d1");
        let m = save(&k, &ko, &doc, &cr);
        assert_eq!(m["complete"], true, "{m}");
        assert_eq!(m["gaps"], json!([]), "{m}");
        for (kind, ty, planned) in [
            ("pages", T_PAGE, doc.pages.len()),
            ("chunks", T_CHUNK, cr.embedded_chunks.len()),
            ("fragments", T_FRAGMENT, cr.fragments.len()),
        ] {
            assert_eq!(
                m["kinds"][kind],
                json!({"planned": planned, "stored": planned}),
                "{kind}: {m}"
            );
            assert_eq!(
                live(&k, ty, None).len(),
                planned,
                "{kind} are really in the kernel"
            );
        }
        let stored_entities = live(&k, T_ENTITY, None).len();
        assert_eq!(m["kinds"]["entities"]["stored"], stored_entities);
        assert_eq!(m["kinds"]["entities"]["planned"], stored_entities, "{m}");
        assert_eq!(m["kinds"]["facts"]["planned"], cr.ir.facts.len());
        assert_eq!(live(&k, T_FACT, None).len(), cr.ir.facts.len());
        // the text itself is stored: every character of every page, the last page included
        assert_eq!(
            m["page_chars"],
            json!({"planned": doc.total_chars, "stored": doc.total_chars}),
            "{m}"
        );
        let last = live(&k, T_PAGE, None)
            .into_iter()
            .find(|p| p.properties.get("page") == Some(&Value::Int(PAGES as i64)))
            .unwrap();
        assert!(
            matches!(last.properties.get("text"), Some(Value::Text(t)) if t.contains("ZEBRA-END"))
        );
        // every object points back at the document
        assert!(live(&k, T_CHUNK, None).iter().all(|c| c
            .relationships
            .iter()
            .any(|r| r.rel_type == "part_of" && r.target == ko.koid)));
        assert_eq!(m["pages_without_chunks"], 0, "{m}");
        // relations are real edges between entity objects, and entities point back at their text
        assert!(
            m["kinds"]["relations"]["planned"].as_u64().unwrap() > 0,
            "the fixture must have relations: {m}"
        );
        let entities = live(&k, T_ENTITY, None);
        let own = |r: &aikoql_kernel::RelationshipRef| {
            ![
                "part_of",
                "on_page",
                "about",
                "extracted_from",
                "mentioned_in",
            ]
            .contains(&r.rel_type.as_str())
        };
        let ids: std::collections::HashSet<_> = entities.iter().map(|e| e.koid).collect();
        assert!(
            entities
                .iter()
                .flat_map(|e| &e.relationships)
                .filter(|r| own(r))
                .all(|r| ids.contains(&r.target)),
            "every relation ends at a stored entity"
        );
        assert!(
            entities
                .iter()
                .any(|e| e.relationships.iter().any(|r| r.rel_type == "mentioned_in")),
            "entities link to the chunks that mention them"
        );
        assert!(entities.iter().all(|e| e
            .relationships
            .iter()
            .any(|r| r.rel_type == "extracted_from" && r.target == ko.koid)));
    }

    #[test]
    fn saving_again_writes_nothing_and_removing_leaves_nothing_and_saving_after_removal_shows_it_again(
    ) {
        let (k, doc) = (kernel(), document());
        let cr = compiled(&doc);
        let ko = ingest(&k, None, "d2");
        let first = save(&k, &ko, &doc, &cr);
        assert!(first["written"].as_u64().unwrap() > 0);
        let again = save(&k, &ko, &doc, &cr);
        assert_eq!(
            again["written"], 0,
            "an identical save writes nothing: {again}"
        );
        assert_eq!(again["complete"], true);
        let removed = remove_knowledge(&k, &ko, &writer_for(&ko)).unwrap();
        assert!(removed["removed"].as_u64().unwrap() > 0, "{removed}");
        for ty in DOC_TYPES {
            assert!(
                live(&k, ty, None).is_empty(),
                "{ty} must be gone after removal"
            );
        }
        let back = save(&k, &ko, &doc, &cr);
        assert_eq!(back["complete"], true, "{back}");
        assert_eq!(
            live(&k, T_PAGE, None).len(),
            PAGES,
            "removed then saved: visible again"
        );
    }

    #[test]
    fn two_tenants_with_the_same_document_stay_independent() {
        let (k, doc) = (kernel(), document());
        let cr = compiled(&doc);
        let (a, b) = (ingest(&k, Some("t1"), "d3a"), ingest(&k, Some("t2"), "d3b"));
        assert!(
            save(&k, &a, &doc, &cr)["complete"] == true
                && save(&k, &b, &doc, &cr)["complete"] == true
        );
        assert_eq!(live(&k, T_PAGE, Some("t1")).len(), PAGES);
        assert_eq!(live(&k, T_PAGE, Some("t2")).len(), PAGES);
        assert!(live(&k, T_PAGE, None).is_empty());
        remove_knowledge(&k, &a, &writer_for(&a)).unwrap();
        assert!(live(&k, T_PAGE, Some("t1")).is_empty());
        assert_eq!(
            live(&k, T_PAGE, Some("t2")).len(),
            PAGES,
            "removing one tenant's copy leaves the other's"
        );
    }

    #[test]
    fn missing_batches_make_the_manifest_incomplete_and_say_so() {
        let (k, doc) = (kernel(), document());
        let cr = compiled(&doc);
        let ko = ingest(&k, None, "d4");
        let m = commit_knowledge(&k, &ko, &doc, &cr, 2, &writer_for(&ko), &|_, _| {}).unwrap();
        assert_eq!(m["complete"], false, "{m}");
        assert!(
            m["gaps"].to_string().contains("2 batch"),
            "the gap is named: {m}"
        );
    }

    #[test]
    fn the_listing_pages_through_every_object_exactly_once() {
        let (k, doc) = (kernel(), document());
        let cr = compiled(&doc);
        let ko = ingest(&k, None, "d5");
        save(&k, &ko, &doc, &cr);
        let mut seen = std::collections::BTreeSet::new();
        let mut offset = 0u64;
        loop {
            let r = list_objects(
                &k,
                &json!({"koid": ko.koid.to_hex(), "kind": "chunk", "offset": offset, "limit": 5}),
            )
            .unwrap();
            assert_eq!(
                r["total"],
                cr.embedded_chunks.len(),
                "the total is exact: {r}"
            );
            for row in r["rows"].as_array().unwrap() {
                assert!(
                    seen.insert(row["koid"].as_str().unwrap().to_string()),
                    "no repeats"
                );
            }
            match r["next_offset"].as_u64() {
                Some(n) => offset = n,
                None => break,
            }
        }
        assert_eq!(
            seen.len(),
            cr.embedded_chunks.len(),
            "every chunk was reachable"
        );
        let q = list_objects(
            &k,
            &json!({"koid": ko.koid.to_hex(), "kind": "page", "q": "ZEBRA-END"}),
        )
        .unwrap();
        assert_eq!(q["total"], 1, "{q}");

        let page = list_objects(
            &k,
            &json!({"koid": ko.koid.to_hex(), "kind": "page", "limit": "1", "offset": "1"}),
        )
        .unwrap();
        assert_eq!(page["rows"].as_array().unwrap().len(), 1);
        assert_eq!(page["offset"], 1);
        assert_eq!(page["next_offset"], 2);
    }

    #[test]
    fn the_tool_saves_a_real_ingested_text_in_the_background_and_reports_a_complete_manifest() {
        use base64::Engine;
        let k = kernel();
        let db = tmp_db("tool");
        let body = (1..=40).map(|i| format!("Chapter {i}. Alice Johnson met Bob Smith at Acme Corporation in Paris. They discussed the Beta Labs merger. ")).collect::<String>();
        let r = tool_document_ingest(
            &k,
            &json!({"filename": "story.txt", "mime_type": "text/plain",
            "content_base64": base64::engine::general_purpose::STANDARD.encode(&body)}),
            db.to_str().unwrap(),
        )
        .unwrap();
        let koid = r["koid"].as_str().unwrap().to_string();
        let sha_hex = r["sha256"].as_str().unwrap().to_string();
        let started =
            tool_document_commit(&k, &json!({"koid": koid}), db.to_str().unwrap()).unwrap();
        assert_eq!(started["graph"]["status"], "saving");
        let mut info = J::Null;
        for _ in 0..200 {
            let ko = k
                .get(
                    crate::KnowledgeContext::from(crate::Subject::with_roles("t", &["admin"])),
                    &aikoql_kernel::KOID::from_hex(&koid).unwrap(),
                )
                .unwrap();
            info = graph_info(&ko);
            if info["status"] != "saving" {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert_eq!(info["status"], "saved", "{info}");
        assert_eq!(info["manifest"]["complete"], true, "{info}");
        assert!(
            info["manifest"]["kinds"]["pages"]["stored"]
                .as_u64()
                .unwrap()
                >= 1,
            "{info}"
        );
        assert!(
            info["manifest"]["kinds"]["chunks"]["stored"]
                .as_u64()
                .unwrap()
                >= 1,
            "{info}"
        );
        let first_chunk = live(&k, T_CHUNK, None).into_iter().next().unwrap();
        assert!(
            matches!(first_chunk.properties.get("chunk_id"), Some(Value::Text(t)) if t.starts_with(&sha_hex)),
            "chunks are named after the document: {:?}",
            first_chunk.properties.get("chunk_id")
        );
        // removal takes it all out and says so
        let gone = tool_document_uncommit(&k, &json!({"koid": koid})).unwrap();
        assert!(gone["removed"].as_u64().unwrap() > 0, "{gone}");
        assert!(live(&k, T_PAGE, None).is_empty() && live(&k, T_CHUNK, None).is_empty());
        let ko = k
            .get(
                crate::KnowledgeContext::from(crate::Subject::with_roles("t", &["admin"])),
                &aikoql_kernel::KOID::from_hex(&koid).unwrap(),
            )
            .unwrap();
        assert_eq!(graph_info(&ko)["status"], "not_saved");
        // markdown commits cleanly via the text/plain DocumentModel pipeline
        let md = tool_document_ingest(
            &k,
            &json!({"filename": "n.md", "mime_type": "text/markdown",
            "content_base64": base64::engine::general_purpose::STANDARD.encode("# Title\n\nPolicy body with SLA 99.95% uptime.")}),
            db.to_str().unwrap(),
        )
        .unwrap();
        let md_koid = md["koid"].as_str().unwrap().to_string();
        let started = tool_document_commit(&k, &json!({"koid": md_koid}), db.to_str().unwrap())
            .expect("markdown commit should succeed");
        assert_eq!(started["graph"]["status"], "saving");
        let mut md_ko = None;
        for _ in 0..100 {
            let ko = k
                .get(
                    crate::KnowledgeContext::from(crate::Subject::with_roles("t", &["admin"])),
                    &aikoql_kernel::KOID::from_hex(&md_koid).unwrap(),
                )
                .unwrap();
            if graph_info(&ko)["status"] == "saved" {
                md_ko = Some(ko);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let md_ko = md_ko.expect("markdown commit did not reach saved state");
        assert_eq!(graph_info(&md_ko)["status"], "saved");
        assert!(!live(&k, T_PAGE, None).is_empty());

        // rust source is still refused loudly, not half-saved
        let rs = tool_document_ingest(
            &k,
            &json!({"filename": "lib.rs", "mime_type": "text/x-rust",
            "content_base64": base64::engine::general_purpose::STANDARD.encode("fn main() {}")}),
            db.to_str().unwrap(),
        )
        .unwrap();
        let e = tool_document_commit(&k, &json!({"koid": rs["koid"]}), db.to_str().unwrap())
            .unwrap_err();
        assert!(e.contains("not supported yet"), "{e}");
    }

    #[test]
    fn the_default_graph_hides_saved_objects_and_says_how_many_while_the_document_view_pages_through_all(
    ) {
        let (k, doc) = (kernel(), document());
        let cr = compiled(&doc);
        let ko = ingest(&k, None, "g1");
        let manifest = save(&k, &ko, &doc, &cr);
        let admin = crate::Subject::with_roles("t", &["admin"]);
        // the tool layer records the manifest on the document; do the same here
        set_graph(
            &k,
            &ko.koid,
            &admin,
            &[
                ("graph_status", text("saved")),
                ("graph_manifest", text(&manifest.to_string())),
            ],
        );
        // the global view stays small: one node for the document, the rest counted as hidden
        let g: J = serde_json::from_str(
            &crate::http::graph_api(&k, "/api/graph?detail=1", &admin).unwrap(),
        )
        .unwrap();
        let types: Vec<&str> = g["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|n| n["type_name"].as_str())
            .collect();
        assert!(DOC_TYPES.iter().all(|t| !types.contains(t)), "{types:?}");
        assert!(g["hidden"]["document_objects"].as_u64().unwrap() > 0, "{g}");
        // the document view: every entity is reachable by paging, none twice, with exact totals
        let total_entities = live(&k, T_ENTITY, None).len();
        let (mut seen, mut offset) = (std::collections::BTreeSet::new(), 0usize);
        loop {
            let v: J = serde_json::from_str(
                &document_graph(&k, &admin, &ko.koid.to_hex(), None, "entity", offset, 3).unwrap(),
            )
            .unwrap();
            assert_eq!(v["view"]["total"], total_entities, "{v}");
            let nodes = v["nodes"].as_array().unwrap();
            assert!(
                nodes.iter().any(|n| n["koid"] == ko.koid.to_hex()),
                "the document is the hub"
            );
            let shown: Vec<String> = nodes
                .iter()
                .filter(|n| n["type_name"] == T_ENTITY)
                .map(|n| n["koid"].as_str().unwrap().to_string())
                .collect();
            assert!(shown.len() <= 3);
            let ids: std::collections::HashSet<&str> =
                nodes.iter().map(|n| n["koid"].as_str().unwrap()).collect();
            assert!(
                v["edges"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|e| ids.contains(e["source"].as_str().unwrap())
                        && ids.contains(e["target"].as_str().unwrap())),
                "no dangling edges"
            );
            for s in shown {
                assert!(seen.insert(s), "no entity on two pages");
            }
            match v["view"]["next_offset"].as_u64() {
                Some(n) => offset = n as usize,
                None => break,
            }
        }
        assert_eq!(seen.len(), total_entities, "paging reaches every entity");
        assert!(
            document_graph(
                &k,
                &admin,
                &ko.koid.to_hex(),
                Some("different-tenant"),
                "entity",
                0,
                3
            )
            .is_err(),
            "a document view must honor the selected tenant before reading its graph"
        );
        let v: J = serde_json::from_str(
            &document_graph(&k, &admin, &ko.koid.to_hex(), None, "page", 0, 100).unwrap(),
        )
        .unwrap();
        assert_eq!(v["view"]["total"], PAGES);
        assert_eq!(
            v["view"]["totals"]["chunk"],
            cr.embedded_chunks.len(),
            "{v}"
        );
        assert_eq!(v["manifest"]["complete"], true);
    }

    #[test]
    fn a_page_the_compiler_left_out_of_every_chunk_gets_one_so_no_text_is_unreachable() {
        let (k, doc) = (kernel(), document());
        let mut cr = compiled(&doc);
        // the compiler produced no chunk for page 5 (as happens for OCR'd image pages)
        cr.embedded_chunks
            .retain(|c| !(c.chunk.position.start_page <= 5 && c.chunk.position.end_page >= 5));
        let ko = ingest(&k, None, "d6");
        let m = save(&k, &ko, &doc, &cr);
        assert_eq!(m["complete"], true, "{m}");
        assert_eq!(
            m["supplemented_pages"],
            json!([5]),
            "the gap is named, not hidden: {m}"
        );
        assert_eq!(m["pages_without_chunks"], 0, "{m}");
        let chunk = live(&k, T_CHUNK, None)
            .into_iter()
            .find(|c| c.properties.get("source_type") == Some(&Value::Text("page-text".into())))
            .expect("a supplemental chunk exists");
        assert!(
            matches!(chunk.properties.get("text"), Some(Value::Text(t)) if t.contains("Page 5.")),
            "it carries the page's text"
        );
        assert_eq!(chunk.properties.get("start_page"), Some(&Value::Int(5)));
        assert_eq!(
            m["kinds"]["chunks"]["planned"], m["kinds"]["chunks"]["stored"],
            "{m}"
        );
        // saving again is still a no-op
        assert_eq!(save(&k, &ko, &doc, &cr)["written"], 0);
    }

    #[test]
    fn saved_objects_carry_the_documents_own_ownership_and_acl() {
        let (k, doc) = (kernel(), document());
        let cr = compiled(&doc);
        let ko = ingest(&k, None, "sec");
        save(&k, &ko, &doc, &cr);
        for ty in DOC_TYPES {
            let objs = live(&k, ty, None);
            assert!(ty == T_FACT || !objs.is_empty(), "{ty}"); // this fixture has no facts
            assert!(
                objs.iter().all(|o| o.security == ko.security),
                "{ty}: whoever may read the document may read its knowledge, and no one else"
            );
        }
    }

    #[test]
    fn a_document_with_failed_batches_is_refused_not_saved_as_partial_knowledge() {
        use base64::Engine;
        let k = kernel();
        let db = tmp_db("partial");
        let r = tool_document_ingest(
            &k,
            &json!({"filename": "p.txt", "mime_type": "text/plain",
                "content_base64": base64::engine::general_purpose::STANDARD.encode("some text of a document")}),
            db.to_str().unwrap(),
        )
        .unwrap();
        let koid = aikoql_kernel::KOID::from_hex(r["koid"].as_str().unwrap()).unwrap();
        let s = crate::Subject::with_roles("t", &["admin"]);
        k.set_document_properties(
            &koid,
            [("status".to_string(), Value::Text("partial".into()))].into(),
            &s,
        )
        .unwrap();
        let e = tool_document_commit(&k, &json!({"koid": koid.to_hex()}), db.to_str().unwrap())
            .unwrap_err();
        assert!(e.contains("missing pages"), "{e}");
        assert!(live(&k, T_PAGE, None).is_empty(), "nothing was written");
    }

    #[test]
    fn every_saved_object_has_a_readable_name_not_just_an_id() {
        let (k, doc) = (kernel(), document());
        let cr = compiled(&doc);
        let ko = ingest(&k, None, "names");
        save(&k, &ko, &doc, &cr);
        for ty in DOC_TYPES {
            for o in live(&k, ty, None) {
                match o.properties.get("name") {
                    Some(Value::Text(n)) if !n.trim().is_empty() => {}
                    other => panic!("{ty} object has no readable name: {other:?}"),
                }
            }
        }
        let name_of = |ty: &str, want_page: i64| {
            live(&k, ty, None)
                .into_iter()
                .find(|o| {
                    o.properties.get("page") == Some(&Value::Int(want_page))
                        || o.properties.get("start_page") == Some(&Value::Int(want_page))
                })
                .and_then(|o| match o.properties.get("name") {
                    Some(Value::Text(n)) => Some(n.clone()),
                    _ => None,
                })
                .unwrap_or_default()
        };
        assert_eq!(name_of(T_PAGE, 5), "Page 5");
        let chunk = name_of(T_CHUNK, 5);
        assert!(
            chunk.contains("page 5") && chunk.contains("Alice"),
            "a chunk is named by its pages and its first words: {chunk}"
        );
        // the graph's label for a node is its name, not an identifier
        let c = live(&k, T_CHUNK, None).into_iter().next().unwrap();
        let label = crate::http::node_label(&c, 80);
        assert!(!label.contains("unknown/"), "{label}");
    }

    #[test]
    fn object_ids_do_not_depend_on_the_compilers_chunk_ids() {
        let (k, doc) = (kernel(), document());
        let ko = ingest(&k, None, "stable");
        let plain = compiled(&doc); // chunk ids read unknown/chunk-N
        save(&k, &ko, &doc, &plain);
        let ids = |t: &str| -> std::collections::BTreeSet<_> {
            live(&k, t, None).into_iter().map(|o| o.koid).collect()
        };
        let (chunks, frags) = (ids(T_CHUNK), ids(T_FRAGMENT));
        // the same document compiled with its identity: new chunk and fragment ids, same objects
        let named = aikoql_ingestion::compile_document_mock_with_policy_for(
            &doc,
            &[],
            None,
            &Default::default(),
            Some(&sha_of(&ko).unwrap()),
        );
        save(&k, &ko, &doc, &named);
        assert_eq!(
            ids(T_CHUNK),
            chunks,
            "re-saving after the id change updates in place"
        );
        assert_eq!(ids(T_FRAGMENT), frags);
        assert!(
            live(&k, T_CHUNK, None).iter().all(|c| matches!(
                c.properties.get("chunk_id"),
                Some(Value::Text(t)) if t.starts_with(&sha_of(&ko).unwrap())
            )),
            "and the stored chunk ids now name the document"
        );
    }

    #[test]
    fn an_untagged_leftover_that_points_at_the_document_is_counted_and_pruned() {
        let (k, doc) = (kernel(), document());
        let cr = compiled(&doc);
        let ko = ingest(&k, None, "stray");
        let writer = writer_for(&ko);
        // a leftover of some earlier save: it names the document but carries no tag
        let stray = KnowledgeObject {
            koid: crate::derived_ids::identity_koid("test", "stray", &["1".into()]),
            version: 0,
            commit_ts: 0,
            metadata: crate::Metadata {
                type_name: T_CHUNK.into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
            properties: [
                ("document".to_string(), Value::Text(ko.koid.to_hex())),
                ("text".to_string(), Value::Text("left behind".into())),
            ]
            .into(),
            semantic: None,
            relationships: vec![],
            event_refs: vec![],
            security: ko.security.clone(),
            lifecycle: crate::Lifecycle {
                state: crate::LifecycleState::Draft,
                origin: crate::Origin::Human,
            },
            extensions: crate::ExtensionMap::new(),
        };
        crate::imports::ImportSink::new(&k, "t".into(), writer, vec![])
            .put(stray, "t", "stray")
            .unwrap();
        assert_eq!(live(&k, T_CHUNK, None).len(), 1, "the leftover exists");
        let m = save(&k, &ko, &doc, &cr);
        assert_eq!(
            live(&k, T_CHUNK, None).len(),
            cr.embedded_chunks.len(),
            "the leftover is gone: {m}"
        );
        assert!(m["pruned"].as_u64().unwrap() >= 1, "{m}");
        assert_eq!(m["complete"], true, "{m}");
        // and removal takes everything that names the document
        let again = save(&k, &ko, &doc, &cr);
        assert_eq!(again["written"], 0, "{again}");
    }

    #[test]
    fn a_leftover_the_writer_may_not_remove_is_reported_not_a_failed_save() {
        let (k, doc) = (kernel(), document());
        let cr = compiled(&doc);
        let ko = ingest(&k, None, "foreign");
        // a non-admin writer: the document's own owner, no admin role
        let owner = crate::Subject::new(&ko.security.owner);
        plant_foreign_leftover(&k, &ko);
        let m = commit_knowledge(&k, &ko, &doc, &cr, 0, &owner, &|_, _| {})
            .expect("a leftover that cannot be removed must not fail the save");
        assert_eq!(m["complete"], false, "{m}");
        assert!(
            m["gaps"].to_string().contains("could not be removed"),
            "named, not hidden: {m}"
        );
        assert_eq!(
            live(&k, T_PAGE, None).len(),
            PAGES,
            "everything else was saved: {m}"
        );
    }

    /// A leftover naming the document, owned by someone else; returns its koid.
    fn plant_foreign_leftover(k: &Arc<Kernel>, ko: &KnowledgeObject) -> KOID {
        let mut foreign = ko.security.clone();
        foreign.owner = "someone-else".into();
        let stray = KnowledgeObject {
            koid: crate::derived_ids::identity_koid("test", "foreign", &["1".into()]),
            version: 0,
            commit_ts: 0,
            metadata: crate::Metadata {
                type_name: T_CHUNK.into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
            properties: [("document".to_string(), Value::Text(ko.koid.to_hex()))].into(),
            semantic: None,
            relationships: vec![],
            event_refs: vec![],
            security: foreign,
            lifecycle: crate::Lifecycle {
                state: crate::LifecycleState::Draft,
                origin: crate::Origin::Human,
            },
            extensions: crate::ExtensionMap::new(),
        };
        let koid = stray.koid;
        crate::imports::ImportSink::new(
            k,
            "t".into(),
            crate::Subject::with_roles("sys", &["admin"]),
            vec![],
        )
        .put(stray, "t", "stray")
        .unwrap();
        koid
    }

    #[test]
    fn removing_runs_as_the_caller_and_leaves_another_users_leftover() {
        let (k, doc) = (kernel(), document());
        let cr = compiled(&doc);
        let ko = ingest(&k, None, "remove-foreign");
        save(&k, &ko, &doc, &cr);
        let stray = plant_foreign_leftover(&k, &ko);
        let owner = crate::Subject::new(&ko.security.owner);
        let r = remove_knowledge(&k, &ko, &owner).unwrap();
        assert_eq!(r["unremovable"], 1, "{r}");
        assert!(
            live(&k, T_CHUNK, None).iter().any(|o| o.koid == stray),
            "the document owner removed an object someone else owns"
        );
        assert_eq!(
            live(&k, T_PAGE, None).len(),
            0,
            "the owner's own objects are removed"
        );
    }

    #[test]
    fn the_document_tools_refuse_an_object_that_is_not_a_document() {
        let k = kernel();
        let ko = ingest(&k, None, "not-a-doc");
        let stray = plant_foreign_leftover(&k, &ko).to_hex();
        let admin = crate::Subject::with_roles("t", &["admin"]);
        let refused = |r: Result<String, String>| r.is_err_and(|e| e.contains("sha256"));
        let args = json!({"koid": stray, "subject": "t", "roles": ["admin"]});
        let r = tool_document_uncommit(&k, &args).map(|j| j.to_string());
        assert!(refused(r.clone()), "{r:?}");
        assert!(refused(list_objects(&k, &args).map(|j| j.to_string())));
        assert!(refused(document_graph(
            &k, &admin, &stray, None, "page", 0, 10
        )));
        let after = k
            .get(
                KnowledgeContext::from(admin),
                &KOID::from_hex(&stray).unwrap(),
            )
            .unwrap();
        assert!(
            !after.properties.contains_key("graph_status")
                && !after.properties.contains_key("graph_message"),
            "document fields were written onto an object that is not a document"
        );
    }

    /// AK-7: erasing a document erases what was saved from it (pages, chunks, fragments, entities, facts hold its text)
    /// and removes its uploaded bytes from the artifact directory, unless another live document has the same content.
    #[test]
    fn erasing_a_document_erases_its_saved_objects_and_its_uploaded_bytes() {
        use base64::Engine;
        const CANARY: &str = "CANARY-document-bytes-77ab";
        let (k, doc) = (kernel(), document());
        let cr = compiled(&doc);
        let db = std::env::temp_dir().join(format!("ak7-doc-erase-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&db);
        let artifacts = std::path::PathBuf::from(format!("{}.artifacts", db.display()));
        let _ = std::fs::remove_dir_all(&artifacts);
        let args = json!({
            "filename": "secret.txt", "mime_type": "text/plain",
            "content_base64": base64::engine::general_purpose::STANDARD.encode(format!("the {CANARY} text")),
        });
        let r = tool_document_ingest(&k, &args, db.to_str().unwrap()).unwrap();
        let koid = aikoql_kernel::KOID::from_hex(r["koid"].as_str().unwrap()).unwrap();
        let admin = crate::Subject::with_roles("t", &["admin"]);
        let ko = k
            .get(crate::KnowledgeContext::from(admin.clone()), &koid)
            .unwrap();
        save(&k, &ko, &doc, &cr);
        let holding = || {
            std::fs::read_dir(&artifacts)
                .into_iter()
                .flatten()
                .flatten()
                .filter(|e| {
                    std::fs::read(e.path())
                        .is_ok_and(|b| b.windows(CANARY.len()).any(|w| w == CANARY.as_bytes()))
                })
                .count()
        };
        assert!(
            holding() > 0,
            "the upload is not in the artifact directory: the test shows nothing"
        );
        let pages: Vec<_> = live(&k, T_PAGE, None).into_iter().map(|o| o.koid).collect();
        assert!(!pages.is_empty());

        let out = crate::tools::knowledge::tool_forget_at(
            &k,
            &json!({"subject": "t", "roles": ["admin"], "koid": koid.to_hex(), "mode": "erase"}),
            Some(db.to_str().unwrap()),
        )
        .unwrap();
        assert_eq!(
            holding(),
            0,
            "the uploaded bytes stayed in the artifact directory: {out}"
        );
        let erased: Vec<_> = k.erasures().unwrap().into_iter().map(|e| e.0).collect();
        assert!(
            pages.iter().all(|p| erased.contains(p)),
            "a saved page was not erased: {out}"
        );
        for ty in DOC_TYPES {
            assert!(
                live(&k, ty, None).is_empty(),
                "{ty} objects of the erased document remain"
            );
        }
        let _ = std::fs::remove_dir_all(&artifacts);
    }

    /// Artifacts are shared by content hash: erasing one tenant's copy keeps the bytes another tenant's document needs.
    #[test]
    fn erasing_a_document_keeps_an_artifact_another_document_still_uses() {
        use base64::Engine;
        let k = kernel();
        let db = std::env::temp_dir().join(format!("ak7-doc-shared-{}", std::process::id()));
        let artifacts = std::path::PathBuf::from(format!("{}.artifacts", db.display()));
        let _ = std::fs::remove_dir_all(&artifacts);
        let body =
            base64::engine::general_purpose::STANDARD.encode("the same bytes in two tenants");
        let up = |tenant: &str| {
            let r = tool_document_ingest(
                &k,
                &json!({"filename": "a.txt", "mime_type": "text/plain", "content_base64": body, "tenant": tenant}),
                db.to_str().unwrap(),
            )
            .unwrap();
            (
                r["koid"].as_str().unwrap().to_string(),
                r["sha256"].as_str().unwrap().to_string(),
            )
        };
        let ((one, sha), (two, _)) = (up("t1"), up("t2"));
        assert_ne!(one, two, "two tenants, two documents");
        crate::tools::knowledge::tool_forget_at(
            &k,
            &json!({"subject": "t", "roles": ["admin"], "tenant": "t1", "koid": one, "mode": "erase"}),
            Some(db.to_str().unwrap()),
        )
        .unwrap();
        assert!(
            artifacts.join(&sha).exists(),
            "the other tenant's document lost its bytes"
        );
        let _ = std::fs::remove_dir_all(&artifacts);
    }

    /// Only the erased hash's own files go: another hash that merely starts with it stays.
    #[test]
    fn artifact_cleanup_removes_the_hashs_own_files_and_never_a_longer_hash() {
        let k = kernel();
        let db = std::env::temp_dir().join(format!("ak7-doc-prefix-{}", std::process::id()));
        let dir = std::path::PathBuf::from(format!("{}.artifacts", db.display()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sha = "abc123";
        for name in [sha, "abc123.batches.json", "abc123def456"] {
            std::fs::write(dir.join(name), b"x").unwrap();
        }
        let n = remove_artifacts(&k, db.to_str().unwrap(), sha).unwrap();
        assert_eq!(n, 2);
        assert!(
            dir.join("abc123def456").exists(),
            "a different hash sharing the prefix was removed"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A document soft-deleted and later erased by the scheduler (no cascade on that path) left its upload behind. The
    /// kernel records an erased document's hash on every path, and the purge's sweep removes the uploads of recorded hashes
    /// only: a live document's upload, and a file no document has claimed yet (an upload in progress), stay.
    #[test]
    fn the_sweep_removes_the_uploads_of_erased_documents_only() {
        use base64::Engine;
        let k = kernel();
        let db = std::env::temp_dir().join(format!("ak7-doc-sweep-{}", std::process::id()));
        let dir = std::path::PathBuf::from(format!("{}.artifacts", db.display()));
        let _ = std::fs::remove_dir_all(&dir);
        let up = |text: &str| {
            let r = tool_document_ingest(
                &k,
                &json!({"filename": "a.txt", "mime_type": "text/plain",
                        "content_base64": base64::engine::general_purpose::STANDARD.encode(text)}),
                db.to_str().unwrap(),
            )
            .unwrap();
            (
                aikoql_kernel::KOID::from_hex(r["koid"].as_str().unwrap()).unwrap(),
                r["sha256"].as_str().unwrap().to_string(),
            )
        };
        let ((gone, gone_sha), (_live, live_sha)) =
            (up("CANARY-soft-deleted upload"), up("a live upload"));
        std::fs::write(
            dir.join("f00d"),
            b"an upload whose record is not written yet",
        )
        .unwrap();
        let admin = crate::Subject::with_roles("t", &["admin"]);
        k.forget(
            crate::KnowledgeContext::from(admin.clone()),
            &gone,
            aikoql_kernel::ForgetMode::Tombstone,
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            sweep_erased_artifacts(&k, db.to_str().unwrap()).unwrap(),
            0,
            "a soft-deleted document keeps its upload"
        );
        assert!(dir.join(&gone_sha).exists());
        k.erase_many(crate::KnowledgeContext::from(admin), &[gone]); // the scheduler's path: no cascade
        assert_eq!(
            k.erased_document_shas().unwrap(),
            vec![gone_sha.clone()],
            "the erase recorded the hash"
        );
        assert!(sweep_erased_artifacts(&k, db.to_str().unwrap()).unwrap() >= 1);
        assert!(
            !dir.join(&gone_sha).exists(),
            "the erased document's upload stayed"
        );
        assert!(
            dir.join(&live_sha).exists(),
            "a live document lost its upload"
        );
        assert!(
            dir.join("f00d").exists(),
            "a file no document has claimed yet was removed"
        );
        assert!(
            k.erased_document_shas().unwrap().is_empty(),
            "the hash is cleared once dealt with"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
