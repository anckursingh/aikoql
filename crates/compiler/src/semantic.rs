//! Semantic Analyzer — MRFC-0010 §3.
//!
//! Sits between AST and KIR. Validates entity names, property names, and
//! (when Schema carries types) predicate types against the SchemaRegistry.
//! When an ontology is configured, also validates relationship names and
//! resolves class inheritance.
//!
//! Error codes: AIKOQL1030 (unknown type), AIKOQL1031 (unknown property),
//! AIKOQL1032 (type mismatch), AIKOQL1033 (unknown relationship).

use aikoql_kernel::knowledge::kom::Schema;
use aikoql_kernel::knowledge::ontology::OntologyRegistry;
use aikoql_kernel::lifecycle::schema::SchemaRegistry;

use super::parser::ast::*;
use super::parser::diagnostics::{self, Diagnostic};

pub struct SemanticAnalyzer<'a> {
    registry: &'a SchemaRegistry,
    ontology: Option<&'a OntologyRegistry>,
}

impl<'a> SemanticAnalyzer<'a> {
    pub fn new(registry: &'a SchemaRegistry) -> Self {
        SemanticAnalyzer {
            registry,
            ontology: None,
        }
    }

    /// Enable ontology-aware validation (class inheritance, relationship names).
    pub fn with_ontology(mut self, ontology: &'a OntologyRegistry) -> Self {
        self.ontology = Some(ontology);
        self
    }

    /// Validate a parsed statement. Returns the statement unchanged on success
    /// (the analyzer only checks correctness — it doesn't rewrite the AST).
    pub fn analyze(&self, stmt: &Statement) -> Result<(), Diagnostic> {
        match stmt {
            Statement::Match(m) => self.analyze_match(m),
            Statement::Create(c) => self.analyze_create(c),
            Statement::Update(u) => self.analyze_update(u),
            Statement::Delete(d) => self.analyze_delete(d),
            Statement::Ingest(_) => Ok(()), // no entity references to validate
        }
    }

    // ---- per-statement analyzers ----

    fn analyze_match(&self, m: &MatchStatement) -> Result<(), Diagnostic> {
        // kq009 (ND-02): security objects fail closed BEFORE entity
        // resolution — aikoql: names otherwise always pass. Checked on both
        // sides of a JOIN.
        if is_security_type(&m.entity) {
            return Err(diagnostics::security_violation(&m.entity, 0, 0));
        }
        if let Some(ref j) = m.join {
            if is_security_type(&j.right_type) {
                return Err(diagnostics::security_violation(&j.right_type, 0, 0));
            }
        }
        let schema = self.resolve_entity(&m.entity)?;
        if let Some(schema) = schema {
            for pred in &m.predicates {
                self.check_predicate_properties(pred, schema)?;
            }
            // P5-M2 (ND-02): precise errors for the new clauses — ORDER BY
            // and GROUP BY fields, and aggregate arguments, must exist on a
            // closed schema.
            if let Some(ref ob) = m.order_by {
                for key in &ob.keys {
                    self.check_property(&key.field, schema)?;
                }
            }
            if let Some(ref gb) = m.group_by {
                for key in &gb.keys {
                    self.check_property(key, schema)?;
                }
                for agg in &gb.aggs {
                    if let Some(ref field) = agg.field {
                        self.check_property(field, schema)?;
                    }
                }
            }
        }
        // P5-M2 (ND-02): JOIN — the right side must resolve to a type, and
        // both ON fields must exist on their sides.
        if let Some(ref j) = m.join {
            let right_schema = self.resolve_entity(&j.right_type)?;
            if let Some(right) = right_schema {
                self.check_property(&j.on.right, right)?;
                if let Some(left) = schema {
                    self.check_property(&j.on.left, left)?;
                }
            }
        }
        // Validate TRAVERSE relationship against ontology.
        if let Some(ref trav) = m.traverse {
            // only what the ontology describes is checked: a class, a term naming one, or a
            // mapped physical type; any other type traverses its edges as stored
            let domain = self.ontology.and_then(|ont| {
                ont.resolve_class_name(&m.entity)
                    .map(|c| c.class)
                    .or_else(|| ont.class_for_physical(&m.entity))
                    .map(|class| (ont, class))
            });
            if let Some((ont, domain_class)) = domain {
                if ont
                    .resolve_relationship(domain_class, &trav.relation)
                    .is_none()
                {
                    return Err(diagnostics::unknown_relationship(
                        &trav.relation,
                        &m.entity,
                        0,
                        0,
                    ));
                }
            }
        }
        Ok(())
    }

    fn analyze_create(&self, c: &CreateStatement) -> Result<(), Diagnostic> {
        let schema = self.resolve_entity(&c.entity)?;
        if let Some(schema) = schema {
            for (prop, _val) in &c.properties {
                self.check_property(prop, schema)?;
            }
        }
        Ok(())
    }

    fn analyze_update(&self, u: &UpdateStatement) -> Result<(), Diagnostic> {
        let schema = self.resolve_entity(&u.entity)?;
        if let Some(schema) = schema {
            for (prop, _val) in &u.properties {
                self.check_property(prop, schema)?;
            }
        }
        Ok(())
    }

    fn analyze_delete(&self, d: &DeleteStatement) -> Result<(), Diagnostic> {
        self.resolve_entity(&d.entity)?;
        Ok(())
    }

    // ---- helpers ----

    fn resolve_entity(&self, name: &str) -> Result<Option<&Schema>, Diagnostic> {
        // Built-in types always pass validation.
        if name == aikoql_kernel::knowledge::ontology::ONTOLOGY_TYPE || name.starts_with("aikoql:")
        {
            return Ok(None);
        }
        // Ontology class or physical mapping takes priority.
        if let Some(ont) = self.ontology {
            // a class, or a term that names one
            if ont.resolve_class_name(name).is_some() {
                return Ok(None);
            }
            // Also accept any physical type that appears in an ontology mapping.
            // TDD-COMP-001: O(1) via the registry's physical-type index.
            if ont.mapping_for_physical(name).is_some() {
                return Ok(None);
            }
        }
        // Fallback: must be registered in SchemaRegistry.
        self.registry
            .get(name)
            .map(Some)
            .ok_or_else(|| diagnostics::unknown_type(name, 0, 0))
    }

    fn check_predicate_properties(
        &self,
        pred: &Predicate,
        schema: &Schema,
    ) -> Result<(), Diagnostic> {
        match pred {
            Predicate::Eq { property, .. }
            | Predicate::Neq { property, .. }
            | Predicate::Gt { property, .. }
            | Predicate::Lt { property, .. }
            | Predicate::Gte { property, .. }
            | Predicate::Lte { property, .. } => self.check_property(property, schema)?,
            Predicate::And { left, right } | Predicate::Or { left, right } => {
                self.check_predicate_properties(left, schema)?;
                self.check_predicate_properties(right, schema)?;
            }
        }
        Ok(())
    }

    fn check_property(&self, name: &str, schema: &Schema) -> Result<(), Diagnostic> {
        // If schema is closed (allowed_properties is Some), check membership.
        if let Some(ref allowed) = schema.allowed_properties {
            if !allowed.contains(name) {
                return Err(diagnostics::unknown_property(name, &schema.type_name, 0, 0));
            }
        }
        // Open-world schemas allow any property — skip.
        Ok(())
    }
}

/// kq009 (ND-02): the kernel's security-object types (role/policy) are
/// managed through their own APIs, never queryable. Kept as one helper so
/// both sides of a JOIN and both compile paths share the same set.
fn is_security_type(name: &str) -> bool {
    name == aikoql_kernel::security::auth::ROLE_TYPE
        || name == aikoql_kernel::security::auth::POLICY_TYPE
}

#[cfg(test)]
mod tests {
    use super::*;
    use aikoql_kernel::knowledge::kom::Schema;

    fn registry_with_person() -> SchemaRegistry {
        let mut r = SchemaRegistry::new();
        let mut schema = Schema::new("Person", 1);
        let mut allowed = std::collections::HashSet::new();
        allowed.insert("name".into());
        allowed.insert("company".into());
        allowed.insert("city".into());
        schema.allowed_properties = Some(allowed);
        r.register(schema);
        r
    }

    #[test]
    fn valid_match() {
        let r = registry_with_person();
        let a = SemanticAnalyzer::new(&r);
        let stmt = crate::parser::parse("MATCH Person WHERE company == \"Visa\" RETURN *").unwrap();
        assert!(a.analyze(&stmt).is_ok());
    }

    #[test]
    fn unknown_entity() {
        let r = registry_with_person();
        let a = SemanticAnalyzer::new(&r);
        let stmt = crate::parser::parse("MATCH Bogus RETURN *").unwrap();
        let err = a.analyze(&stmt).unwrap_err();
        assert_eq!(err.code, diagnostics::Code::UnknownType);
        assert!(err.format().starts_with("AIKOQL1030"));
    }

    #[test]
    fn s09_unknown_type_hint_names_the_real_registration_paths() {
        // POC-4 S-9: the AIKOQL1030 hint said "register it with CREATE TYPE"
        // — CREATE is insert-form in AikoQL and the statement does not exist,
        // so following the hint changes nothing. Types enter via a
        // SchemaRegistry or an Ontology KO (Studio: Ontology → Auto-Discover).
        let r = registry_with_person();
        let a = SemanticAnalyzer::new(&r);
        let stmt = crate::parser::parse("MATCH p4d_fact RETURN *").unwrap();
        let err = a.analyze(&stmt).unwrap_err();
        let hint = err.hint.as_deref().expect("unknown-type must carry a hint");
        assert!(
            !hint.contains("CREATE TYPE"),
            "the hint must not reference a nonexistent statement: {hint}"
        );
        assert!(
            hint.contains("SchemaRegistry") && hint.contains("Ontology"),
            "the hint must name the real registration paths: {hint}"
        );
        assert!(
            hint.contains("Auto-Discover"),
            "the hint must point at the studio discovery flow: {hint}"
        );
    }

    #[test]
    fn unknown_property() {
        let r = registry_with_person();
        let a = SemanticAnalyzer::new(&r);
        let stmt = crate::parser::parse("MATCH Person WHERE bogus == \"x\" RETURN *").unwrap();
        let err = a.analyze(&stmt).unwrap_err();
        assert_eq!(err.code, diagnostics::Code::UnknownProperty);
        assert!(err.format().starts_with("AIKOQL1031"));
    }

    #[test]
    fn valid_create() {
        let r = registry_with_person();
        let a = SemanticAnalyzer::new(&r);
        let stmt = crate::parser::parse("CREATE Person name == \"Alice\"").unwrap();
        assert!(a.analyze(&stmt).is_ok());
    }

    #[test]
    fn create_unknown_entity() {
        let r = registry_with_person();
        let a = SemanticAnalyzer::new(&r);
        let stmt = crate::parser::parse("CREATE Bogus name == \"x\"").unwrap();
        let err = a.analyze(&stmt).unwrap_err();
        assert_eq!(err.code, diagnostics::Code::UnknownType);
    }

    #[test]
    fn open_world_accepts_any_property() {
        let mut r = SchemaRegistry::new();
        let schema = Schema::new("Open", 1); // allowed_properties = None
        r.register(schema);
        let a = SemanticAnalyzer::new(&r);
        let stmt = crate::parser::parse("MATCH Open WHERE anything == \"x\" RETURN *").unwrap();
        assert!(a.analyze(&stmt).is_ok());
    }

    #[test]
    fn valid_delete() {
        let r = registry_with_person();
        let a = SemanticAnalyzer::new(&r);
        let stmt = crate::parser::parse("DELETE Person \"abc\"").unwrap();
        assert!(a.analyze(&stmt).is_ok());
    }

    #[test]
    fn delete_unknown_entity() {
        let r = registry_with_person();
        let a = SemanticAnalyzer::new(&r);
        let stmt = crate::parser::parse("DELETE Bogus \"abc\"").unwrap();
        let err = a.analyze(&stmt).unwrap_err();
        assert_eq!(err.code, diagnostics::Code::UnknownType);
    }

    #[test]
    fn comp001_entity_resolution_uses_the_physical_type_index() {
        // TDD-COMP-001 (P4-M7): resolving a physical type against the ontology
        // is ONE indexed probe, not an O(n) mapping scan. The registry's probe
        // counter pins it: 300 physical resolutions = 300 probes, regardless of
        // ontology size.
        use aikoql_kernel::knowledge::ontology::{
            ClassDef, MappingEntry, OntologyDef, OntologyRegistry,
        };
        let mut classes = std::collections::BTreeMap::new();
        classes.insert(
            "C".into(),
            ClassDef {
                name: "C".into(),
                parent: None,
                description: None,
                properties: Vec::new(),
                ..Default::default()
            },
        );
        let mappings: Vec<MappingEntry> = (0..300)
            .map(|i| MappingEntry {
                source: "pg".into(),
                physical_type: format!("emp_{i}"),
                class: "C".into(),
                property_map: std::collections::BTreeMap::new(),
                identity: Vec::new(),
                links: Vec::new(),
                asserts: Vec::new(),
                ..Default::default()
            })
            .collect();
        let ont = OntologyRegistry::new(OntologyDef {
            namespace: "t".into(),
            version: "1".into(),
            classes,
            relationships: std::collections::BTreeMap::new(),
            property_defs: std::collections::BTreeMap::new(),
            mappings,
            ..Default::default()
        })
        .unwrap();

        let regs = SchemaRegistry::new(); // no schemas — the ontology must carry every resolution
        let a = SemanticAnalyzer::new(&regs).with_ontology(&ont);
        for i in 0..300 {
            let stmt = crate::parser::parse(&format!("MATCH emp_{} RETURN *", i)).unwrap();
            assert!(
                a.analyze(&stmt).is_ok(),
                "physical type emp_{i} resolves via the ontology"
            );
        }
        assert_eq!(
            ont.resolution_probes(),
            300,
            "300 resolutions = 300 probes — indexed, not scanned"
        );
    }
}
