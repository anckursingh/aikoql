use crate::{Kernel, Subject};
use aikoql_compiler::parser::ast::{MatchStatement, Predicate, Projection};
use aikoql_kernel::knowledge::definitions::{DefinitionStatus, SemanticRef};
use aikoql_kernel::knowledge::ontology::OntologyRegistry;
use serde::Serialize;
use sha2::Digest;
use std::collections::BTreeSet;

pub(crate) const MAX_CONTEXT_BYTES: usize = 64 * 1024;
const MAX_CONTEXT_CLASSES: usize = 256;
const MAX_CONTEXT_PROPERTIES: usize = 2_048;

#[derive(Clone, Debug, Serialize)]
pub(crate) struct ContextSnapshot {
    pub(crate) snapshot_id: String,
    pub(crate) grammar_version: String,
    pub(crate) ontology_version: Option<String>,
    pub(crate) features: Vec<&'static str>,
    pub(crate) omitted_classes: usize,
    pub(crate) classes: Vec<ClassContext>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct ClassContext {
    pub(crate) name: String,
    pub(crate) aliases: Vec<String>,
    pub(crate) properties: Vec<PropertyContext>,
    pub(crate) relationships: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct PropertyContext {
    pub(crate) name: String,
    pub(crate) value_type: String,
}

#[derive(Serialize)]
struct ContextPayload {
    grammar_version: String,
    ontology_version: Option<String>,
    features: Vec<&'static str>,
    omitted_classes: usize,
    classes: Vec<ClassContext>,
}

/// Build deterministic caller-visible schema context without reading result rows into it.
pub(crate) fn build_context(
    kernel: &Kernel,
    caller: &Subject,
    ontology: &OntologyRegistry,
) -> Result<ContextSnapshot, String> {
    let identity = ontology.identity().ok_or_else(|| {
        "ONTOLOGY_SNAPSHOT_UNAVAILABLE: active ontology has no version identity".to_string()
    })?;
    let mut classes = Vec::new();
    let mut property_count = 0usize;
    for (name, class) in &ontology.definition().classes {
        let readable_types = readable_types(kernel, caller, ontology, name)?;
        if readable_types.is_empty() {
            continue;
        }
        let properties = visible_properties(kernel, caller, ontology, name, &readable_types)?;
        property_count = property_count
            .checked_add(properties.len())
            .ok_or_else(|| "CONTEXT_TOO_LARGE: property count overflow".to_string())?;
        if property_count > MAX_CONTEXT_PROPERTIES {
            return Err("CONTEXT_TOO_LARGE: property metadata exceeds the configured cap".into());
        }
        let relationships = visible_relationships(kernel, caller, ontology, name, &readable_types)?;
        classes.push(ClassContext {
            name: class.name.clone(),
            aliases: visible_aliases(ontology, name),
            properties,
            relationships,
        });
        if classes.len() > MAX_CONTEXT_CLASSES {
            return Err("CONTEXT_TOO_LARGE: class metadata exceeds the configured cap".into());
        }
    }
    let visible_classes: BTreeSet<String> =
        classes.iter().map(|class| class.name.clone()).collect();
    for class in &mut classes {
        class.relationships.retain(|name| {
            relationship_targets_visible(ontology, name, &class.name, &visible_classes)
        });
    }
    let ontology_version = Some(format!("{}:{}", identity.koid.to_hex(), identity.version));
    let payload = bounded_payload(
        format!("ast-{}", aikoql_compiler::parser::ast::AST_VERSION),
        ontology_version,
        classes,
        MAX_CONTEXT_BYTES,
    )?;
    let serialized = serde_json::to_vec(&payload)
        .map_err(|error| format!("serialize context snapshot: {error}"))?;
    let digest = sha2::Sha256::digest(&serialized);
    let snapshot_id = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(ContextSnapshot {
        snapshot_id,
        grammar_version: payload.grammar_version,
        ontology_version: payload.ontology_version,
        features: payload.features,
        omitted_classes: payload.omitted_classes,
        classes: payload.classes,
    })
}

fn bounded_payload(
    grammar_version: String,
    ontology_version: Option<String>,
    classes: Vec<ClassContext>,
    max_bytes: usize,
) -> Result<ContextPayload, String> {
    let total_classes = classes.len();
    let mut lower = 0;
    let mut upper = total_classes + 1;
    while upper - lower > 1 {
        let included = lower + (upper - lower) / 2;
        let candidate = context_payload(&grammar_version, &ontology_version, &classes, included);
        let size = serde_json::to_vec(&candidate)
            .map_err(|error| format!("serialize context snapshot: {error}"))?
            .len();
        if size <= max_bytes {
            lower = included;
        } else {
            upper = included;
        }
    }
    let payload = context_payload(&grammar_version, &ontology_version, &classes, lower);
    if serde_json::to_vec(&payload)
        .map_err(|error| format!("serialize context snapshot: {error}"))?
        .len()
        > max_bytes
    {
        return Err(format!(
            "CONTEXT_TOO_LARGE: required grammar and ontology metadata exceed {max_bytes} bytes"
        ));
    }
    Ok(payload)
}

fn context_payload(
    grammar_version: &str,
    ontology_version: &Option<String>,
    classes: &[ClassContext],
    included: usize,
) -> ContextPayload {
    ContextPayload {
        grammar_version: grammar_version.to_string(),
        ontology_version: ontology_version.clone(),
        features: supported_features(),
        omitted_classes: classes.len() - included,
        classes: classes[..included].to_vec(),
    }
}

fn readable_types(
    kernel: &Kernel,
    caller: &Subject,
    ontology: &OntologyRegistry,
    class: &str,
) -> Result<Vec<String>, String> {
    let mut types = BTreeSet::new();
    for mapping in ontology
        .definition()
        .mappings
        .iter()
        .filter(|mapping| mapping.class == class)
    {
        if kernel
            .type_known_to(caller, &mapping.physical_type)
            .map_err(|error| format!("check visible type: {error}"))?
        {
            types.insert(mapping.physical_type.clone());
        }
    }
    if types.is_empty()
        && kernel
            .type_known_to(caller, class)
            .map_err(|error| format!("check visible class: {error}"))?
    {
        types.insert(class.to_string());
    }
    Ok(types.into_iter().collect())
}

fn visible_properties(
    kernel: &Kernel,
    caller: &Subject,
    ontology: &OntologyRegistry,
    class: &str,
    readable_types: &[String],
) -> Result<Vec<PropertyContext>, String> {
    let mut out = Vec::new();
    for property in ontology.class_properties(class) {
        let visible_everywhere =
            readable_types
                .iter()
                .try_fold(true, |visible, physical_type| {
                    let physical_name = ontology
                        .definition()
                        .mappings
                        .iter()
                        .filter(|mapping| {
                            mapping.class == class && mapping.physical_type == *physical_type
                        })
                        .filter_map(|mapping| {
                            mapping
                                .property_map
                                .iter()
                                .find(|(_, canonical)| *canonical == &property.name)
                                .map(|(physical, _)| physical.as_str())
                        })
                        .min()
                        .unwrap_or(property.name.as_str());
                    let mask = kernel
                        .property_mask(caller, caller.tenant.as_deref(), physical_type)
                        .map_err(|error| format!("read visible property mask: {error}"))?;
                    Ok::<bool, String>(visible && !mask.hides(physical_name))
                })?;
        if visible_everywhere {
            out.push(PropertyContext {
                name: property.name.clone(),
                value_type: property.value_type.clone(),
            });
        }
    }
    out.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(out)
}

fn visible_relationships(
    kernel: &Kernel,
    caller: &Subject,
    ontology: &OntologyRegistry,
    class: &str,
    readable_types: &[String],
) -> Result<Vec<String>, String> {
    let mut out = BTreeSet::new();
    for relationship in ontology
        .definition()
        .relationships
        .values()
        .filter(|relationship| {
            relationship
                .domain
                .as_deref()
                .is_none_or(|domain| domain == class)
        })
    {
        let mut visible = true;
        for physical_type in readable_types {
            let mask = kernel
                .property_mask(caller, caller.tenant.as_deref(), physical_type)
                .map_err(|error| format!("read visible relationship mask: {error}"))?;
            visible &= !mask.hides(&relationship.name);
        }
        if visible {
            out.insert(relationship.name.clone());
        }
    }
    Ok(out.into_iter().collect())
}

fn visible_aliases(ontology: &OntologyRegistry, class: &str) -> Vec<String> {
    let mut out = BTreeSet::new();
    for term in ontology.definition().terms.iter().filter(|term| {
        matches!(&term.refers_to, SemanticRef::Class(name) if name == class)
            && matches!(
                term.status,
                DefinitionStatus::Certified | DefinitionStatus::Published
            )
    }) {
        out.insert(term.label.clone());
        out.extend(term.aliases.iter().map(|alias| alias.text.clone()));
    }
    out.into_iter().collect()
}

pub(crate) fn supported_features() -> Vec<&'static str> {
    vec!["match", "where", "projection", "limit"]
}

pub(crate) fn validate_visible_references(
    kernel: &Kernel,
    caller: &Subject,
    ontology: &OntologyRegistry,
    query: &MatchStatement,
) -> Result<(), String> {
    let snapshot = build_context(kernel, caller, ontology)?;
    let Some(class_name) = visible_class_name(ontology, query) else {
        return validate_visible_raw_type(kernel, caller, query);
    };
    let visible_class = snapshot
        .classes
        .iter()
        .find(|candidate| candidate.name == class_name)
        .ok_or_else(unavailable_reference)?;
    validate_class_fields(ontology, query, visible_class)?;
    let visible_classes = snapshot
        .classes
        .iter()
        .map(|class| class.name.clone())
        .collect();
    validate_class_relationship(ontology, query, class_name, visible_class, &visible_classes)
}

fn visible_class_name<'a>(
    ontology: &'a OntologyRegistry,
    query: &'a MatchStatement,
) -> Option<&'a str> {
    ontology
        .resolve_class_name(&query.entity)
        .map(|name| name.class)
        .or_else(|| ontology.class_for_physical(&query.entity))
}

fn validate_class_fields(
    ontology: &OntologyRegistry,
    query: &MatchStatement,
    visible_class: &ClassContext,
) -> Result<(), String> {
    let physical_type = ontology
        .class_for_physical(&query.entity)
        .map(|_| query.entity.as_str());
    let mut fields = Vec::new();
    collect_query_fields(query, &mut fields);
    for field in fields {
        let canonical = physical_type
            .and_then(|physical| ontology.mapping_for_physical(physical))
            .and_then(|mapping| {
                mapping
                    .property_map
                    .iter()
                    .find(|(name, _)| name.as_str() == field)
                    .map(|(_, canonical)| canonical.as_str())
            })
            .unwrap_or(field);
        if !visible_class
            .properties
            .iter()
            .any(|property| property.name == canonical)
        {
            return Err(unavailable_reference());
        }
    }
    Ok(())
}

fn validate_class_relationship(
    ontology: &OntologyRegistry,
    query: &MatchStatement,
    class_name: &str,
    visible_class: &ClassContext,
    visible_classes: &BTreeSet<String>,
) -> Result<(), String> {
    if let Some(traverse) = &query.traverse {
        if !visible_class
            .relationships
            .iter()
            .any(|name| name == &traverse.relation)
            || !relationship_targets_visible(
                ontology,
                &traverse.relation,
                class_name,
                visible_classes,
            )
        {
            return Err(unavailable_reference());
        }
    }
    Ok(())
}

fn relationship_targets_visible(
    ontology: &OntologyRegistry,
    relationship_name: &str,
    class_name: &str,
    visible_classes: &BTreeSet<String>,
) -> bool {
    let mut matching = ontology
        .definition()
        .relationships
        .values()
        .filter(|relationship| {
            relationship.name == relationship_name
                && relationship
                    .domain
                    .as_deref()
                    .is_none_or(|domain| domain == class_name)
        })
        .peekable();
    matching.peek().is_some()
        && matching.all(|relationship| {
            relationship
                .range
                .as_deref()
                .is_some_and(|range| visible_classes.contains(range))
        })
}

fn validate_visible_raw_type(
    kernel: &Kernel,
    caller: &Subject,
    query: &MatchStatement,
) -> Result<(), String> {
    if query.traverse.is_some() {
        return Err(unavailable_reference());
    }
    if !kernel
        .type_known_to(caller, &query.entity)
        .map_err(|_| unavailable_reference())?
    {
        return Err(unavailable_reference());
    }
    let mask = kernel
        .property_mask(caller, caller.tenant.as_deref(), &query.entity)
        .map_err(|_| unavailable_reference())?;
    let mut fields = Vec::new();
    collect_query_fields(query, &mut fields);
    if fields.iter().any(|field| mask.hides(field)) {
        return Err(unavailable_reference());
    }
    Ok(())
}

fn collect_query_fields<'a>(query: &'a MatchStatement, fields: &mut Vec<&'a str>) {
    for predicate in &query.predicates {
        collect_predicate_fields(predicate, fields);
    }
    if let Projection::Fields(projected) = &query.projection {
        fields.extend(projected.iter().map(String::as_str));
    }
    if let Some(order) = &query.order_by {
        fields.extend(order.keys.iter().map(|key| key.field.as_str()));
    }
    if let Some(group) = &query.group_by {
        fields.extend(group.keys.iter().map(String::as_str));
        fields.extend(group.aggs.iter().filter_map(|agg| agg.field.as_deref()));
    }
}

fn collect_predicate_fields<'a>(predicate: &'a Predicate, fields: &mut Vec<&'a str>) {
    match predicate {
        Predicate::Eq { property, .. }
        | Predicate::Neq { property, .. }
        | Predicate::Gt { property, .. }
        | Predicate::Lt { property, .. }
        | Predicate::Gte { property, .. }
        | Predicate::Lte { property, .. } => fields.push(property),
        Predicate::And { left, right } | Predicate::Or { left, right } => {
            collect_predicate_fields(left, fields);
            collect_predicate_fields(right, fields);
        }
    }
}

fn unavailable_reference() -> String {
    "generated query references an unsupported or unavailable concept".into()
}

#[cfg(test)]
mod tests {
    use super::{build_context, supported_features, validate_visible_references};
    use crate::chat::stub::{kernel, seed};
    use crate::{OntologyRegistry, Subject, Value};

    fn ontology() -> OntologyRegistry {
        let mut def = aikoql_kernel::knowledge::ontology::OntologyDef {
            namespace: "crm".into(),
            version: "1.0.0".into(),
            ..Default::default()
        };
        def.classes.insert(
            "Customer".into(),
            aikoql_kernel::knowledge::ontology::ClassDef {
                name: "Customer".into(),
                properties: vec!["city".into(), "name".into()],
                ..Default::default()
            },
        );
        for (name, value_type) in [("city", "Text"), ("name", "Text")] {
            def.property_defs.insert(
                name.into(),
                aikoql_kernel::knowledge::ontology::PropertyDef {
                    name: name.into(),
                    value_type: value_type.into(),
                    ..Default::default()
                },
            );
        }
        let property_map = [
            ("city".to_string(), "city".to_string()),
            ("full_name".to_string(), "name".to_string()),
        ]
        .into_iter()
        .collect();
        def.mappings
            .push(aikoql_kernel::knowledge::ontology::MappingEntry {
                source: "crm_source".into(),
                physical_type: "crm_customer".into(),
                class: "Customer".into(),
                property_map,
                ..Default::default()
            });
        OntologyRegistry::new(def).unwrap().with_identity(
            aikoql_kernel::knowledge::ontology::OntologyIdentity {
                koid: crate::KOID::from_bytes([1; 16]),
                version: 1,
                semantic_version: Some("1.0.0".into()),
            },
        )
    }

    #[test]
    fn ac020_context_is_tenant_scoped_masks_hidden_fields_and_contains_no_rows() {
        let k = kernel();
        seed(
            &k,
            Some("acme"),
            "crm_customer",
            &[("city", "Amsterdam"), ("full_name", "PRIVATE_CANARY")],
        );
        seed(
            &k,
            Some("globex"),
            "crm_customer",
            &[("city", "Rotterdam"), ("full_name", "FOREIGN_CANARY")],
        );
        let admin = Subject::scoped("admin".into(), vec!["admin".into()], Some("acme".into()));
        k.deploy_property_policy(
            "hide_customer_name",
            "deny",
            "alice",
            "read",
            "crm_customer",
            "properties",
            &Value::List(vec![Value::Text("full_name".into())]),
            &admin,
        )
        .unwrap();
        let alice = Subject::scoped("alice".into(), vec![], Some("acme".into()));
        let context = build_context(&k, &alice, &ontology()).unwrap();
        assert_eq!(context.omitted_classes, 0);
        let json = serde_json::to_string(&context).unwrap();
        assert!(json.contains("Customer"), "{json}");
        assert!(json.contains("city"), "{json}");
        assert!(
            !context.classes[0]
                .properties
                .iter()
                .any(|property| property.name == "name"),
            "hidden field appears: {json}"
        );
        assert!(!json.contains("PRIVATE_CANARY"), "row data appears: {json}");
        assert!(
            !json.contains("FOREIGN_CANARY"),
            "foreign row appears: {json}"
        );
        assert!(!json.contains("globex"), "foreign tenant appears: {json}");
        assert!(
            !json.contains("crm_source"),
            "physical source identifier appears: {json}"
        );
    }

    #[test]
    fn ac022_snapshot_id_is_stable_for_identical_visible_context() {
        let k = kernel();
        seed(&k, Some("acme"), "crm_customer", &[("city", "Amsterdam")]);
        let caller = Subject::scoped("alice".into(), vec![], Some("acme".into()));
        let first = build_context(&k, &caller, &ontology()).unwrap();
        let second = build_context(&k, &caller, &ontology()).unwrap();
        assert_eq!(first.snapshot_id, second.snapshot_id);
    }

    #[test]
    fn ac023_context_advertises_only_the_conservative_read_surface() {
        assert_eq!(
            supported_features(),
            vec!["match", "where", "projection", "limit"]
        );
    }

    #[test]
    fn ac024_context_budget_truncation_is_deterministic_and_explicit() {
        let classes: Vec<super::ClassContext> = (0..20)
            .map(|index| super::ClassContext {
                name: format!("Class{index:02}"),
                aliases: Vec::new(),
                properties: vec![super::PropertyContext {
                    name: "property_with_a_long_name_that_uses_context_budget".repeat(4),
                    value_type: "Text".into(),
                }],
                relationships: Vec::new(),
            })
            .collect();
        let first = super::bounded_payload(
            "ast-test".into(),
            Some("version".into()),
            classes.clone(),
            900,
        )
        .expect("fixed metadata fits the chosen budget");
        let second =
            super::bounded_payload("ast-test".into(), Some("version".into()), classes, 900)
                .expect("same context fits deterministically");
        assert!(first.omitted_classes > 0);
        assert_eq!(first.omitted_classes, second.omitted_classes);
        assert_eq!(first.classes, second.classes);
        assert_eq!(first.omitted_classes, 20 - first.classes.len());
        assert!(serde_json::to_vec(&first).unwrap().len() <= 900);
    }

    #[test]
    fn ac044_mapped_physical_source_and_property_resolve_to_visible_class() {
        let k = kernel();
        seed(
            &k,
            Some("ac044-source"),
            "crm_customer",
            &[("full_name", "Ada")],
        );
        let caller = Subject::scoped("alice".into(), vec![], Some("ac044-source".into()));
        let query =
            match aikoql_compiler::parser::parse("MATCH crm_customer RETURN full_name").unwrap() {
                aikoql_compiler::parser::ast::Statement::Match(query) => query,
                _ => panic!("expected a MATCH query"),
            };

        assert!(validate_visible_references(&k, &caller, &ontology(), &query).is_ok());
    }

    #[test]
    fn ac044_relationship_target_must_be_caller_visible() {
        use aikoql_kernel::knowledge::ontology::RelDef;

        let k = kernel();
        seed(
            &k,
            Some("ac044-relationship"),
            "crm_customer",
            &[("city", "Amsterdam")],
        );
        let caller = Subject::scoped("alice".into(), vec![], Some("ac044-relationship".into()));
        let mut def = aikoql_kernel::knowledge::ontology::OntologyDef {
            namespace: "crm".into(),
            version: "1.0.0".into(),
            ..Default::default()
        };
        def.classes.insert(
            "Customer".into(),
            aikoql_kernel::knowledge::ontology::ClassDef {
                name: "Customer".into(),
                properties: vec!["city".into()],
                ..Default::default()
            },
        );
        def.classes.insert(
            "Contact".into(),
            aikoql_kernel::knowledge::ontology::ClassDef {
                name: "Contact".into(),
                ..Default::default()
            },
        );
        def.property_defs.insert(
            "city".into(),
            aikoql_kernel::knowledge::ontology::PropertyDef {
                name: "city".into(),
                value_type: "Text".into(),
                ..Default::default()
            },
        );
        def.mappings
            .push(aikoql_kernel::knowledge::ontology::MappingEntry {
                source: "crm_source".into(),
                physical_type: "crm_customer".into(),
                class: "Customer".into(),
                property_map: [("city".into(), "city".into())].into_iter().collect(),
                ..Default::default()
            });
        def.insert_relationship(RelDef {
            name: "knows".into(),
            domain: Some("Customer".into()),
            range: Some("Contact".into()),
            ..Default::default()
        });
        let ontology = OntologyRegistry::new(def).unwrap().with_identity(
            aikoql_kernel::knowledge::ontology::OntologyIdentity {
                koid: crate::KOID::from_bytes([4; 16]),
                version: 1,
                semantic_version: Some("1.0.0".into()),
            },
        );
        let query = match aikoql_compiler::parser::parse("MATCH Customer TRAVERSE knows RETURN *")
            .unwrap()
        {
            aikoql_compiler::parser::ast::Statement::Match(query) => query,
            _ => panic!("expected a MATCH query"),
        };

        assert!(validate_visible_references(&k, &caller, &ontology, &query).is_err());

        seed(&k, Some("ac044-relationship"), "Contact", &[]);
        assert!(validate_visible_references(&k, &caller, &ontology, &query).is_ok());
    }
}
