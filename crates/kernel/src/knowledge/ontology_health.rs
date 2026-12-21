//! Pure, deterministic Ontology Health Engine.
//!
//! Directly addresses the Ontology Manager health/quality gap identified in
//! `docs/COMPETITIVE-ONTOLOGY-BENCHMARK-PLAN.md`: computes a structured,
//! reproducible 0–100 health score across four pillars:
//! - **Documentation** (25 pts): class & glossary-term descriptions.
//! - **Mapping coverage** (30 pts): classes backed by at least one `MappingEntry`.
//! - **Governance & safety** (25 pts): `domain`, `classification`/`sensitivity`
//!   markers on classes, `sensitivity` on property defs, `dangling_policy` on
//!   relationships.
//! - **Schema rigor** (20 pts): explicit relationship `cardinality` and
//!   declared `property_defs` coverage for class properties.
//!
//! Zero I/O, zero wall-clock reads, deterministic ordering (BTreeSet/BTreeMap).

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::knowledge::definitions::DefinitionStatus;
use crate::knowledge::ontology::OntologyDef;

/// Severity of a single health finding.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthSeverity {
    Error,
    Warn,
    Info,
}

/// One actionable health finding against an ontology element.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HealthIssue {
    pub severity: HealthSeverity,
    pub code: String,
    pub element: String,
    pub message: String,
}

/// Pillar-level score breakdown (sums to `overall_score`, 0..=100).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HealthPillars {
    pub documentation: u8,
    pub mapping: u8,
    pub governance: u8,
    pub schema_rigor: u8,
}

/// Complete deterministic health report for an [`OntologyDef`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct OntologyHealthReport {
    pub namespace: String,
    pub version: String,
    pub overall_score: u8,
    pub grade: String,
    pub pillars: HealthPillars,
    pub total_classes: usize,
    pub classes_with_descriptions: usize,
    pub classes_with_domain: usize,
    pub classes_with_governance: usize,
    pub mapped_classes: usize,
    pub unmapped_classes: Vec<String>,
    pub total_relationships: usize,
    pub relationships_with_cardinality: usize,
    pub relationships_with_dangling_policy: usize,
    pub total_properties: usize,
    pub properties_with_sensitivity: usize,
    pub total_terms: usize,
    pub total_metrics: usize,
    pub draft_definitions: usize,
    pub issues: Vec<HealthIssue>,
}

fn ratio_points(numerator: usize, denominator: usize, max_points: u8) -> u8 {
    if denominator == 0 {
        return 0;
    }
    let scaled =
        (numerator as u64 * max_points as u64 + (denominator as u64 / 2)) / (denominator as u64);
    scaled.min(max_points as u64) as u8
}

fn grade_for(score: u8) -> &'static str {
    match score {
        90..=100 => "A",
        75..=89 => "B",
        60..=74 => "C",
        40..=59 => "D",
        _ => "F",
    }
}

fn has_text(opt: &Option<String>) -> bool {
    opt.as_deref().is_some_and(|s| !s.trim().is_empty())
}

/// Evaluate an [`OntologyDef`] and produce a deterministic [`OntologyHealthReport`].
pub fn evaluate_ontology_health(def: &OntologyDef) -> OntologyHealthReport {
    let mut issues = Vec::new();

    let total_classes = def.classes.len();
    let mut classes_with_descriptions = 0usize;
    let mut classes_with_domain = 0usize;
    let mut classes_with_governance = 0usize;

    let mapped_set: BTreeSet<&str> = def
        .mappings
        .iter()
        .filter(|m| !m.physical_type.trim().is_empty())
        .map(|m| m.class.as_str())
        .collect();
    for m in &def.mappings {
        if m.physical_type.trim().is_empty() {
            issues.push(HealthIssue {
                severity: HealthSeverity::Warn,
                code: "HEALTH-MAP-EMPTY".into(),
                element: format!("mapping:{}", m.class),
                message: format!(
                    "Mapping for class '{}' has an empty physical_type.",
                    m.class
                ),
            });
        } else if !def.classes.contains_key(&m.class) {
            issues.push(HealthIssue {
                severity: HealthSeverity::Warn,
                code: "HEALTH-MAP-DANGLING".into(),
                element: format!("mapping:{}", m.class),
                message: format!(
                    "Mapping references unknown class '{}' (physical_type '{}').",
                    m.class, m.physical_type
                ),
            });
        }
    }
    let mut unmapped_classes = Vec::new();
    let mut mapped_classes = 0usize;

    let mut declared_class_props = 0usize;
    let mut typed_class_props = 0usize;

    for (name, cls) in &def.classes {
        if has_text(&cls.description) {
            classes_with_descriptions += 1;
        } else {
            issues.push(HealthIssue {
                severity: HealthSeverity::Info,
                code: "HEALTH-DOC-CLASS".into(),
                element: format!("class:{name}"),
                message: format!("Class '{name}' has no description."),
            });
        }
        if has_text(&cls.domain) {
            classes_with_domain += 1;
        } else {
            issues.push(HealthIssue {
                severity: HealthSeverity::Warn,
                code: "HEALTH-GOV-DOMAIN".into(),
                element: format!("class:{name}"),
                message: format!("Class '{name}' has no domain owner marker."),
            });
        }
        if has_text(&cls.classification) || has_text(&cls.sensitivity) {
            classes_with_governance += 1;
        } else {
            issues.push(HealthIssue {
                severity: HealthSeverity::Warn,
                code: "HEALTH-GOV-CLASSIFICATION".into(),
                element: format!("class:{name}"),
                message: format!("Class '{name}' has no classification or sensitivity marker."),
            });
        }
        if mapped_set.contains(name.as_str()) {
            mapped_classes += 1;
        } else {
            unmapped_classes.push(name.clone());
            issues.push(HealthIssue {
                severity: HealthSeverity::Warn,
                code: "HEALTH-MAP-UNMAPPED".into(),
                element: format!("class:{name}"),
                message: format!("Class '{name}' is not backed by any source mapping."),
            });
        }
        for prop in cls.properties.iter().collect::<BTreeSet<_>>() {
            declared_class_props += 1;
            if def.property_defs.contains_key(prop) {
                typed_class_props += 1;
            }
        }
    }

    let total_relationships = def.relationships.len();
    let mut relationships_with_cardinality = 0usize;
    let mut relationships_with_dangling_policy = 0usize;
    for ((rname, rdomain), rel) in &def.relationships {
        if rel.cardinality.is_some() {
            relationships_with_cardinality += 1;
        } else {
            let domain_label = rdomain.as_deref().unwrap_or("*");
            issues.push(HealthIssue {
                severity: HealthSeverity::Info,
                code: "HEALTH-REL-CARDINALITY".into(),
                element: format!("rel:{domain_label}.{rname}"),
                message: format!("Relationship '{rname}' has no explicit cardinality."),
            });
        }
        if has_text(&rel.dangling_policy) {
            relationships_with_dangling_policy += 1;
        } else {
            let domain_label = rdomain.as_deref().unwrap_or("*");
            issues.push(HealthIssue {
                severity: HealthSeverity::Info,
                code: "HEALTH-GOV-DANGLING-POLICY".into(),
                element: format!("rel:{domain_label}.{rname}"),
                message: format!("Relationship '{rname}' has no dangling_policy."),
            });
        }
    }

    let total_properties = def.property_defs.len();
    let properties_with_sensitivity = def
        .property_defs
        .values()
        .filter(|p| has_text(&p.sensitivity))
        .count();

    let total_terms = def.terms.len();
    let terms_with_desc = def
        .terms
        .iter()
        .filter(|t| has_text(&t.description))
        .count();

    let total_metrics = def.metrics.len();
    let mut draft_definitions = 0usize;
    for t in &def.terms {
        if t.status == DefinitionStatus::Draft {
            draft_definitions += 1;
        }
    }
    for m in &def.metrics {
        if m.status == DefinitionStatus::Draft {
            draft_definitions += 1;
        }
        if !has_text(&m.unit) {
            issues.push(HealthIssue {
                severity: HealthSeverity::Info,
                code: "HEALTH-METRIC-UNIT".into(),
                element: format!("metric:{}", m.name),
                message: format!("Metric '{}' has no unit specified.", m.name),
            });
        }
    }
    for d in &def.dimensions {
        if d.status == DefinitionStatus::Draft {
            draft_definitions += 1;
        }
    }
    for r in &def.rules {
        if r.status == DefinitionStatus::Draft {
            draft_definitions += 1;
        }
    }
    for c in &def.constraints {
        if c.status == DefinitionStatus::Draft {
            draft_definitions += 1;
        }
    }

    if total_classes == 0 {
        issues.push(HealthIssue {
            severity: HealthSeverity::Error,
            code: "HEALTH-EMPTY".into(),
            element: "ontology".into(),
            message: "Ontology defines zero classes.".into(),
        });
    }

    // Pillar 1: Documentation (25 pts)
    let doc_num = classes_with_descriptions + terms_with_desc;
    let doc_den = total_classes + total_terms;
    let documentation = ratio_points(doc_num, doc_den, 25);

    // Pillar 2: Mapping coverage (30 pts)
    let mapping = ratio_points(mapped_classes, total_classes, 30);

    // Pillar 3: Governance & safety (25 pts)
    let gov_num =
        classes_with_domain + classes_with_governance + relationships_with_dangling_policy;
    let gov_den = (total_classes * 2) + total_relationships;
    let governance = ratio_points(gov_num, gov_den, 25);

    // Pillar 4: Schema rigor (20 pts)
    let rigor_num = relationships_with_cardinality + typed_class_props;
    let rigor_den = total_relationships + declared_class_props;
    let schema_rigor = if rigor_den == 0 && total_classes > 0 {
        // Classes exist with no relationships or declared properties: zero rigor score.
        0
    } else {
        ratio_points(rigor_num, rigor_den, 20)
    };

    let overall_score = documentation
        .saturating_add(mapping)
        .saturating_add(governance)
        .saturating_add(schema_rigor)
        .min(100);

    OntologyHealthReport {
        namespace: def.namespace.clone(),
        version: def.version.clone(),
        overall_score,
        grade: grade_for(overall_score).to_string(),
        pillars: HealthPillars {
            documentation,
            mapping,
            governance,
            schema_rigor,
        },
        total_classes,
        classes_with_descriptions,
        classes_with_domain,
        classes_with_governance,
        mapped_classes,
        unmapped_classes,
        total_relationships,
        relationships_with_cardinality,
        relationships_with_dangling_policy,
        total_properties,
        properties_with_sensitivity,
        total_terms,
        total_metrics,
        draft_definitions,
        issues,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::knowledge::ontology::{Cardinality, ClassDef, MappingEntry, PropertyDef, RelDef};

    #[test]
    fn empty_ontology_scores_zero_grade_f_without_nan() {
        let def = OntologyDef {
            namespace: "empty".into(),
            version: "0.1".into(),
            ..Default::default()
        };
        let r = evaluate_ontology_health(&def);
        assert_eq!(r.overall_score, 0);
        assert_eq!(r.grade, "F");
        assert!(r.issues.iter().any(|i| i.code == "HEALTH-EMPTY"));
    }

    #[test]
    fn fully_governed_mapped_documented_ontology_scores_100() {
        let mut def = OntologyDef {
            namespace: "fin".into(),
            version: "1.0".into(),
            ..Default::default()
        };
        def.classes.insert(
            "Account".into(),
            ClassDef {
                name: "Account".into(),
                description: Some("Bank account".into()),
                properties: vec!["balance".into()],
                domain: Some("finance".into()),
                classification: Some("restricted".into()),
                sensitivity: Some("pii".into()),
                ..Default::default()
            },
        );
        def.property_defs.insert(
            "balance".into(),
            PropertyDef {
                name: "balance".into(),
                value_type: "Float".into(),
                sensitivity: Some("confidential".into()),
                ..Default::default()
            },
        );
        def.relationships.insert(
            ("owns".into(), Some("Account".into())),
            RelDef {
                name: "owns".into(),
                domain: Some("Account".into()),
                range: Some("Account".into()),
                cardinality: Some(Cardinality::OneToMany),
                dangling_policy: Some("reject".into()),
                ..Default::default()
            },
        );
        def.mappings.push(MappingEntry {
            source: "pg".into(),
            physical_type: "accounts".into(),
            class: "Account".into(),
            ..Default::default()
        });

        let r = evaluate_ontology_health(&def);
        assert_eq!(r.overall_score, 100);
        assert_eq!(r.grade, "A");
        assert!(r.unmapped_classes.is_empty());
        assert!(r.issues.is_empty());
    }

    #[test]
    fn partial_ontology_reports_unmapped_and_missing_governance() {
        let mut def = OntologyDef {
            namespace: "crm".into(),
            version: "0.2".into(),
            ..Default::default()
        };
        def.classes.insert(
            "Lead".into(),
            ClassDef {
                name: "Lead".into(),
                properties: vec!["email".into()],
                ..Default::default()
            },
        );
        let r1 = evaluate_ontology_health(&def);
        let r2 = evaluate_ontology_health(&def);
        assert_eq!(r1, r2, "health evaluation must be deterministic");
        assert_eq!(r1.unmapped_classes, vec!["Lead".to_string()]);
        assert!(r1.issues.iter().any(|i| i.code == "HEALTH-MAP-UNMAPPED"));
        assert!(r1.issues.iter().any(|i| i.code == "HEALTH-GOV-DOMAIN"));
        assert!(r1
            .issues
            .iter()
            .any(|i| i.code == "HEALTH-GOV-CLASSIFICATION"));
        assert!(r1.overall_score < 50);
    }
}
