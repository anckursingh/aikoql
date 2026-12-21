use crate::chat::context::{context_row, facts_from_rows};
use crate::tools::doc_graph::{T_CHUNK, T_ENTITY, T_FRAGMENT, T_PAGE};
use crate::{json, Kernel, Subject, J};
use aikoql_ingestion::detect_instruction_injection;
use aikoql_kernel::{
    Direction, EpistemicStatus, Fusion, KnowledgeObject, LifecycleState, PropertyFilter,
    SimilarityQuery, Value, KOID,
};
use aikoql_semantic::{normalize_entity, EntityExtractor};
use std::collections::BTreeSet;

const MAX_NAMES: usize = 2;
const MAX_ENTITY_HITS: usize = 4;
const MAX_EDGES: usize = 6;
const MAX_LINKED_EXCERPTS: usize = 2;

/// Supplement an already qualified passage through visible `mentioned_in` edges.
/// Keep these excerpts separate from the primary budget and preserve its order.
pub(super) fn expand(
    kernel: &Kernel,
    caller: &Subject,
    primary: &[J],
    extractor: &dyn EntityExtractor,
    document: Option<&str>,
    include: impl Fn(&KnowledgeObject) -> bool,
) -> Result<Vec<J>, String> {
    let Some((anchor, excerpt)) = primary.iter().find_map(|row| anchor(kernel, caller, row)) else {
        return Ok(Vec::new());
    };
    let names = match extractor.extract(excerpt) {
        Ok(names) => names,
        Err(error) => {
            tracing::debug!(error = %error, "Studio entity expansion unavailable");
            return Err("The local entity model could not tag the document evidence.".into());
        }
    };
    let mut seen: BTreeSet<_> = primary.iter().filter_map(source_id).collect();
    let mut linked = Vec::new();
    for name in anchor_names(excerpt, names) {
        for entity in entities(kernel, caller, &anchor, &name, document)? {
            for chunk in passages(kernel, caller, &entity) {
                if linked.len() == MAX_LINKED_EXCERPTS {
                    return Ok(linked);
                }
                if !seen.contains(&chunk.koid)
                    && include(&chunk)
                    && document.is_none_or(|id| matches!(chunk.properties.get("document"), Some(Value::Text(source)) if source == id)) {
                    if let Some(excerpt) = linked_excerpt(&chunk, &name, anchor.koid) {
                        seen.insert(chunk.koid);
                        linked.push(excerpt);
                    }
                }
            }
        }
    }
    Ok(linked)
}

fn source_id(row: &J) -> Option<KOID> {
    KOID::from_hex(row["koid"].as_str()?).ok()
}

fn anchor<'a>(kernel: &Kernel, caller: &Subject, row: &'a J) -> Option<(KnowledgeObject, &'a str)> {
    let ko = kernel.get(caller, &source_id(row)?).ok()?;
    if !matches!(
        ko.metadata.type_name.as_str(),
        T_CHUNK | T_PAGE | T_FRAGMENT
    ) || !current(&ko, kernel.clock_now())
        || !readable_document(kernel, caller, &ko)
    {
        return None;
    }
    let excerpt = row["properties"]["excerpt"].as_str()?;
    let text = without_type_label(excerpt, &ko.metadata.type_name);
    Some((ko, text))
}

fn without_type_label<'a>(excerpt: &'a str, type_name: &str) -> &'a str {
    excerpt
        .strip_prefix(type_name)
        .and_then(|rest| rest.strip_prefix(": "))
        .unwrap_or(excerpt)
}

fn anchor_names(excerpt: &str, names: Vec<String>) -> Vec<String> {
    let excerpt = normalize_entity(excerpt);
    let mut seen = BTreeSet::new();
    names
        .into_iter()
        .map(|name| normalize_entity(&name))
        .filter(|name| (3..=100).contains(&name.len()) && has_name(&excerpt, name))
        .filter(|name| seen.insert(name.clone()))
        .take(MAX_NAMES)
        .collect()
}

fn has_name(normalized: &str, name: &str) -> bool {
    format!(" {normalized} ").contains(&format!(" {name} "))
}

fn entities(
    kernel: &Kernel,
    caller: &Subject,
    anchor: &KnowledgeObject,
    name: &str,
    document: Option<&str>,
) -> Result<Vec<KnowledgeObject>, String> {
    let subject = match &anchor.metadata.tenant {
        Some(tenant) => caller.clone().in_tenant(tenant),
        None => caller.clone(),
    };
    let hits = kernel
        .find_similar(SimilarityQuery {
            context: (&subject).into(),
            filter: Some(PropertyFilter {
                type_name: Some(T_ENTITY.into()),
                required: document
                    .map(|id| ("document".into(), Value::Text(id.into())))
                    .into_iter()
                    .collect(),
            }),
            text: Some(name.into()),
            vector: None,
            embedding_model: None,
            k: MAX_ENTITY_HITS,
            fusion: Fusion::TextOnly,
        })
        .map_err(|error| {
            tracing::debug!(error = %error, "Studio entity lookup failed");
            "AikoQL could not retrieve linked document evidence".to_string()
        })?;
    Ok(hits.into_iter().filter(|hit| hit.score > 0.0).map(|hit| hit.ko).filter(|ko| {
        ko.metadata.type_name == T_ENTITY && ko.metadata.tenant == anchor.metadata.tenant
            && current(ko, kernel.clock_now())
            && matches!(ko.properties.get("name"), Some(Value::Text(text)) if normalize_entity(text) == name)
    }).collect())
}

fn passages<'a>(
    kernel: &'a Kernel,
    caller: &'a Subject,
    entity: &'a KnowledgeObject,
) -> impl Iterator<Item = KnowledgeObject> + 'a {
    let now = kernel.clock_now();
    entity
        .relationships
        .iter()
        .take(MAX_EDGES)
        .filter(|edge| edge.rel_type == "mentioned_in" && edge.direction == Direction::Outbound)
        .filter_map(move |edge| kernel.get(caller, &edge.target).ok())
        .filter(move |chunk| {
            same_document(entity, chunk)
                && current(chunk, now)
                && readable_document(kernel, caller, chunk)
        })
}

pub(super) fn current(ko: &KnowledgeObject, now: u64) -> bool {
    ko.lifecycle.state != LifecycleState::Deleted
        && ko.epistemic_status() != EpistemicStatus::Superseded
        && ko.valid_at(now)
}

fn same_document(entity: &KnowledgeObject, chunk: &KnowledgeObject) -> bool {
    chunk.metadata.type_name == T_CHUNK
        && chunk.metadata.tenant == entity.metadata.tenant
        && matches!((entity.properties.get("document"), chunk.properties.get("document")),
            (Some(Value::Text(left)), Some(Value::Text(right))) if left == right && !left.is_empty())
}

fn readable_document(kernel: &Kernel, caller: &Subject, passage: &KnowledgeObject) -> bool {
    document_for_passage(kernel, caller, passage).is_some()
}

pub(super) fn readable_saved_document(
    kernel: &Kernel,
    caller: &Subject,
    passage: &KnowledgeObject,
) -> bool {
    crate::tools::doc_graph::DOC_TYPES.contains(&passage.metadata.type_name.as_str())
        && document_for_passage(kernel, caller, passage)
            .is_some_and(|doc| crate::tools::doc_graph::graph_info(&doc)["status"] == "saved")
}

fn document_for_passage(
    kernel: &Kernel,
    caller: &Subject,
    passage: &KnowledgeObject,
) -> Option<KnowledgeObject> {
    let Value::Text(id) = passage.properties.get("document")? else {
        return None;
    };
    let id = KOID::from_hex(id).ok()?;
    kernel.get(caller, &id).ok().filter(|doc| {
        doc.metadata.type_name == "aikoql:document"
            && doc.metadata.tenant == passage.metadata.tenant
            && current(doc, kernel.clock_now())
    })
}

fn linked_excerpt(chunk: &KnowledgeObject, name: &str, anchor: KOID) -> Option<J> {
    let fact = facts_from_rows(&json!([context_row(chunk)]), name)
        .into_iter()
        .next()?;
    let text = without_type_label(&fact.statement, &chunk.metadata.type_name);
    (has_name(&normalize_entity(text), name)
        && detect_instruction_injection(&fact.statement).is_none())
        .then(|| json!({"koid": fact.koid, "properties": {"excerpt": fact.statement}, "linked_from": anchor.to_hex()}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::stub::{kernel, seed};

    struct KnownEntity;

    impl EntityExtractor for KnownEntity {
        fn model_id(&self) -> String {
            "fixture-entity-tagger".into()
        }

        fn extract(&self, _: &str) -> aikoql_kernel::KResult<Vec<String>> {
            Ok(vec!["Harbor Lab".into(), "Harbor".into()])
        }
    }

    #[test]
    fn entity_linked_evidence_cites_the_bridge_and_respects_anchor_tenant() {
        let k = kernel();
        let tenant = Some("lab");
        let intro = seed(&k, tenant, "aikoql:document", &[]);
        let project = seed(&k, tenant, "aikoql:document", &[]);
        let other_project = seed(&k, Some("other"), "aikoql:document", &[]);
        let anchor = seed(
            &k,
            tenant,
            T_PAGE,
            &[
                ("document", &intro),
                ("text", "The winning project came from Harbor Lab."),
            ],
        );
        let bridge = seed(
            &k,
            tenant,
            T_CHUNK,
            &[
                ("document", &project),
                ("text", "Harbor Lab was led by Dana Rivers."),
            ],
        );
        let entity = seed(
            &k,
            tenant,
            T_ENTITY,
            &[("document", &project), ("name", "Harbor Lab")],
        );
        let other_bridge = seed(
            &k,
            Some("other"),
            T_CHUNK,
            &[
                ("document", &other_project),
                ("text", "Harbor Lab was led by a different team."),
            ],
        );
        let other_entity = seed(
            &k,
            Some("other"),
            T_ENTITY,
            &[("document", &other_project), ("name", "Harbor Lab")],
        );
        for (tenant, from, to) in [
            ("lab", &entity, &bridge),
            ("other", &other_entity, &other_bridge),
        ] {
            crate::tools::knowledge::tool_relate(&k, &json!({"subject":"alice", "tenant":tenant, "from":from, "to":to, "rel_type":"mentioned_in"})).unwrap();
        }
        crate::tools::query::wait_fresh(&k, 5000);
        let caller = Subject::with_roles("alice", &["admin"]);
        let primary = [
            json!({"koid":anchor, "properties":{"excerpt":"DocumentPage: The winning project came from Harbor Lab."}}),
        ];
        let evidence = expand(&k, &caller, &primary, &KnownEntity, None, |_| true).unwrap();
        assert_eq!(evidence.len(), 1);
        assert_eq!(evidence[0]["koid"], bridge);
        assert_eq!(evidence[0]["linked_from"], anchor);
        assert!(evidence[0]["properties"]["excerpt"]
            .as_str()
            .unwrap()
            .contains("Dana Rivers"));
        assert!(expand(&k, &caller, &[], &KnownEntity, None, |_| true)
            .unwrap()
            .is_empty());
        assert!(
            expand(&k, &caller, &primary, &KnownEntity, Some(&intro), |_| true)
                .unwrap()
                .is_empty()
        );
        assert!(expand(&k, &caller, &primary, &KnownEntity, None, |ko| {
            readable_saved_document(&k, &caller, ko)
        })
        .unwrap()
        .is_empty());
    }
}
