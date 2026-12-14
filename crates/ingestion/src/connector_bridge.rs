//! MRFC-0070 Phase A9: Connector Bridge.
//!
//! Converts connector metadata into KnowledgeIr so database schemas,
//! graph models, and document collections participate in the
//! knowledge graph alongside code and documentation.
//!
//! Strategy: each connector produces a flat metadata struct, then
//! `connector_metadata_to_ir()` normalizes it into KnowledgeIr.

use crate::ir::{EntityCandidate, Evidence, FactCandidate, KnowledgeIr, RelationCandidate};

/// Generic connector metadata — what any connector can report about itself.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct ConnectorMetadata {
    /// Connector type: "postgres", "neo4j", "mongodb", "sqlite", etc.
    pub connector_type: String,
    /// Connection label (e.g. database name, cluster name).
    pub label: String,
    /// Tables, collections, or node labels.
    pub containers: Vec<ContainerInfo>,
    /// Foreign keys, graph relationships, or document references.
    pub references: Vec<ReferenceInfo>,
    /// Server version, if known.
    pub version: Option<String>,
    /// The container list, or some container's field list (`fields_truncated`), was cut at a maximum.
    #[serde(default)]
    pub truncated: bool,
}

/// A table, collection, or node label.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct ContainerInfo {
    /// Container name (table name, collection name, node label).
    pub name: String,
    /// Columns, fields, or properties.
    pub fields: Vec<FieldInfo>,
    /// Approximate row count, if known.
    pub row_count: Option<u64>,
    /// Namespace inside the source (Postgres schema), if it has one.
    #[serde(default)]
    pub schema: Option<String>,
    /// Column groups with a unique constraint (single and composite).
    #[serde(default)]
    pub unique_groups: Vec<Vec<String>>,
    /// Secondary indexes (and unique indexes), in key-column order.
    #[serde(default)]
    pub indexes: Vec<IndexInfo>,
    /// Why the indexes could not be read (`"not permitted"`); `indexes` is then empty and means
    /// unknown, not none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub indexes_unknown: Option<String>,
    /// The field list was cut to the first fields by name: the fields after the last one kept are unknown,
    /// not absent.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fields_truncated: bool,
    /// CHECK constraints, as the source reports their definition.
    #[serde(default)]
    pub checks: Vec<CheckInfo>,
    /// `None` for a plain table / collection / label; `"view"`,
    /// `"materialized_view"` otherwise.
    #[serde(default)]
    pub kind: Option<String>,
    /// Source-specific storage facts (ClickHouse engine, sorting / partition /
    /// primary key, a view's defining query). Declared by the source, so part
    /// of the schema's identity.
    #[serde(default)]
    pub properties: std::collections::BTreeMap<String, String>,
    /// How the rows were profiled; absent when they were not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<ContainerProfile>,
}

/// A secondary index. `unique` is a guarantee the source enforces.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct IndexInfo {
    pub name: String,
    pub columns: Vec<String>,
    pub unique: bool,
    /// btree / hash / gin / range / text / vector, as the source names it.
    #[serde(default)]
    pub method: Option<String>,
    /// A partial index's WHERE: it constrains / covers only the rows matching it.
    #[serde(default)]
    pub predicate: Option<String>,
}

/// A CHECK constraint.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CheckInfo {
    pub name: String,
    pub expression: String,
}

/// Whether a field's type was declared by the source or only observed in a sample.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Provenance {
    #[default]
    Declared,
    Observed,
}

/// Why a statistic, or a whole field's profile, is absent. A statistic is reported only when it was
/// measured; anything else names its reason, never a guessed number.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Unknown {
    /// The connector cannot measure it.
    Unsupported,
    /// A row, byte or time budget ran out first.
    Budget,
    /// The column is excluded by configuration and was never read.
    Excluded,
    /// The source refused to let the caller read the rows.
    NotPermitted,
    /// Measuring it would store raw values, and the column is not revealed.
    Privacy,
    /// Measuring it would store more than the profile keeps.
    TooLarge,
}

/// A value (a masked shape, or a value of a revealed column) and how many sampled rows had it.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ValueCount {
    pub value: String,
    pub count: u64,
}

/// What a sample of values showed about a field. Every statistic past the first four is optional and is
/// written only when measured, so a profile stored before they existed keeps its exact form.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FieldProfile {
    pub types: Vec<String>,
    /// Share of sampled records holding the field; absent when not measured (see `unknown`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presence_ratio: Option<f64>,
    /// Share of sampled records holding the field as null; absent when not measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub null_ratio: Option<f64>,
    pub samples: u64,
    /// How the rows were chosen (`first_rows`, `key_order`, `mongo_sample`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    /// Distinct non-null values among the sampled rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub distinct: Option<u64>,
    /// Distinct non-null values over non-null sampled values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uniqueness: Option<f64>,
    /// Raw values: present only for a revealed column.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quantiles: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_k: Option<Vec<ValueCount>>,
    /// Masked value shapes; never a character of a source value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patterns: Option<Vec<ValueCount>>,
    /// The distinct non-null values of a qualifying low-cardinality column, sorted: the
    /// cross-source identity measurement's code-list evidence. Present only for a revealed
    /// column whose set fits the profile's bounds; otherwise `unknown` says why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_list: Option<Vec<String>>,
    /// Sampled values far outside the rest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outliers: Option<u64>,
    /// Statistics left out, by name, with the reason.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub unknown: std::collections::BTreeMap<String, Unknown>,
    /// What kinds of value the field may hold, as candidates for review. Absent: not measured (`unknown`
    /// says why); empty: measured, and nothing matched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic_types: Option<Vec<TypeCandidate>>,
    /// Personal-data classes the field may hold: classification only, never a reason to read or reveal it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pii: Option<Vec<PiiCandidate>>,
}

/// A closed vocabulary that still reads a name a newer server wrote: kept as `Other`, written back as is.
macro_rules! open_vocabulary {
    ($(#[$m:meta])* $name:ident { $($v:ident => $s:literal),+ $(,)? }) => {
        $(#[$m])*
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum $name {
            $($v,)+
            /// A name this server does not know.
            Other(String),
        }

        impl $name {
            /// Every name this server knows.
            pub const ALL: &'static [$name] = &[$($name::$v),+];

            pub fn as_str(&self) -> &str {
                match self {
                    $($name::$v => $s,)+
                    $name::Other(s) => s,
                }
            }

            pub fn parse(s: &str) -> Self {
                match s {
                    $($s => $name::$v,)+
                    other => $name::Other(other.to_string()),
                }
            }
        }

        impl serde::Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.serialize_str(self.as_str())
            }
        }

        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                Ok($name::parse(&String::deserialize(d)?))
            }
        }
    };
}

open_vocabulary!(
    /// What kind of value a field holds.
    SemanticType {
        Email => "email",
        Phone => "phone",
        Url => "url",
        Country => "country",
        Region => "region",
        Currency => "currency",
        Unit => "unit",
        Date => "date",
        Timestamp => "timestamp",
        Identifier => "identifier",
        Uuid => "uuid",
        Enumeration => "enumeration",
        Boolean => "boolean",
        PostalCode => "postal_code",
        Address => "address",
    }
);

open_vocabulary!(
    /// A class of personal data.
    PiiClass {
        Email => "email",
        Phone => "phone",
        PersonName => "person_name",
        Address => "address",
        DateOfBirth => "date_of_birth",
        GovernmentId => "government_id",
        PaymentCard => "payment_card",
        IpAddress => "ip_address",
    }
);

open_vocabulary!(
    /// What a PII candidate rests on: the field's name alone, or the values sampled from it.
    PiiBasis {
        Name => "name",
        Values => "values",
    }
);

/// One semantic type a field may hold: `matched` of the `of` values a detector tried fit it.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TypeCandidate {
    #[serde(rename = "type")]
    pub semantic_type: SemanticType,
    pub matched: u64,
    pub of: u64,
    pub detector: String,
    pub version: String,
}

/// One personal-data class a field may hold, and what the guess rests on.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PiiCandidate {
    pub class: PiiClass,
    pub basis: PiiBasis,
    pub detector: String,
    pub version: String,
}

/// The limits a profile ran under.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ProfileBudget {
    pub rows: u64,
    pub bytes: u64,
    pub ms: u64,
}

/// How a container's rows were profiled: what was read, under which limits, and what the connector
/// can measure. Present only when the container was profiled.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ContainerProfile {
    pub method: String,
    pub rows_read: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_read: Option<u64>,
    pub budget: ProfileBudget,
    /// The budget that ran out (`rows`, `bytes`, `time`, `fields`), if one did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exhausted: Option<String>,
    /// The statistics this connector can measure.
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// Fields with no profile, and why.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub unprofiled: std::collections::BTreeMap<String, Unknown>,
    /// Personal-data classes of excluded fields, read from their names alone: those fields are never read.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub pii: std::collections::BTreeMap<String, Vec<PiiCandidate>>,
}

/// A column, field, or property within a container.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct FieldInfo {
    pub name: String,
    /// SQL type, GraphQL type, BSON type, etc.
    pub data_type: String,
    /// Whether this field is part of a primary key.
    pub is_primary_key: bool,
    /// Whether this field can be null.
    pub nullable: bool,
    /// Whether this field has a unique constraint.
    pub is_unique: bool,
    #[serde(default)]
    pub provenance: Provenance,
    #[serde(default)]
    pub profile: Option<FieldProfile>,
}

/// A foreign key, graph relationship, or document reference.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ReferenceInfo {
    /// Source container.
    pub from_container: String,
    /// Source field(s).
    pub from_fields: Vec<String>,
    /// Target container.
    pub to_container: String,
    /// Target field(s).
    pub to_fields: Vec<String>,
    /// Relationship name (FK constraint name, edge label, etc.).
    pub name: Option<String>,
}

/// A measured ratio with two decimals, or `unknown`.
fn ratio(r: Option<f64>) -> String {
    r.map_or_else(|| "unknown".to_string(), |r| format!("{r:.2}"))
}

/// The domain class a container proposes: singular PascalCase.
pub fn class_name_for_container(container: &str) -> String {
    let mut words: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut prev_lower = false;
    for c in container.chars() {
        if !c.is_alphanumeric() {
            if !cur.is_empty() {
                words.push(std::mem::take(&mut cur));
            }
            prev_lower = false;
            continue;
        }
        if c.is_uppercase() && prev_lower {
            words.push(std::mem::take(&mut cur));
        }
        cur.push(c);
        prev_lower = c.is_lowercase();
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    let Some(last) = words.last_mut() else {
        return "Thing".into();
    };
    *last = singular(last);
    let name: String = words
        .iter()
        .map(|w| {
            let mut cs = w.chars();
            cs.next()
                .map(|f| f.to_uppercase().chain(cs).collect::<String>())
                .unwrap_or_default()
        })
        .collect();
    if name.starts_with(|c: char| c.is_ascii_digit()) {
        format!("T{name}")
    } else {
        name
    }
}

/// Heuristic singular of a table-ish word: `ies→y`, `sses→ss`, a lone
/// trailing `s` (not `ss`/`us`/`is`). Irregular plurals are left alone.
fn singular(w: &str) -> String {
    let lower = w.to_ascii_lowercase();
    let n = w.len();
    if lower.ends_with("ies") && n > 4 {
        format!("{}y", &w[..n - 3])
    } else if lower.ends_with("sses") {
        w[..n - 2].to_string()
    } else if lower.ends_with('s')
        && !lower.ends_with("ss")
        && !lower.ends_with("us")
        && !lower.ends_with("is")
        && n > 3
    {
        w[..n - 1].to_string()
    } else {
        w.to_string()
    }
}

/// Convert connector metadata into KnowledgeIr.
///
/// - Containers → Entities (type = connector_type + "Table"/"Collection"/"NodeLabel")
/// - Fields → Facts (claims about column names and types)
/// - References → Relations (foreign keys, graph edges)
/// - Primary keys → Facts (claims about identity columns)
pub fn connector_metadata_to_ir(meta: &ConnectorMetadata) -> KnowledgeIr {
    let source_id = format!("connector://{}/{}", meta.connector_type, meta.label);
    let container_type = container_type_label(&meta.connector_type);

    let mut entities = Vec::new();
    let mut facts = Vec::new();
    let mut relations = Vec::new();

    for container in &meta.containers {
        // Container → Entity
        let entity_name = format!("{}.{}", meta.label, container.name);
        let evidence = connector_evidence(&source_id, &meta.connector_type);

        entities.push(EntityCandidate {
            name: entity_name.clone(),
            type_hint: Some(class_name_for_container(&container.name)),
            mentions: vec![format!(
                "{} '{}' with {} fields (approx {} rows)",
                container_type,
                container.name,
                container.fields.len(),
                container.row_count.unwrap_or(0)
            )],
            confidence: 1.0,
            evidence,
        });

        // Primary key columns → Facts
        for field in &container.fields {
            if field.is_primary_key {
                facts.push(FactCandidate {
                    snippet: None,
                    statement: format!(
                        "{}.{}.{} is the primary key (type: {}, nullable: {})",
                        meta.label, container.name, field.name, field.data_type, field.nullable
                    ),
                    entities: vec![entity_name.clone()],
                    confidence: 1.0,
                    evidence: connector_evidence(&source_id, &meta.connector_type),
                });
            }
            if field.is_unique && !field.is_primary_key {
                facts.push(FactCandidate {
                    snippet: None,
                    statement: format!(
                        "{}.{}.{} has a unique constraint (type: {})",
                        meta.label, container.name, field.name, field.data_type
                    ),
                    entities: vec![entity_name.clone()],
                    confidence: 1.0,
                    evidence: connector_evidence(&source_id, &meta.connector_type),
                });
            }
            // Schema facts: every column
            facts.push(FactCandidate {
                snippet: None,
                statement: format!(
                    "{}.{}.{} : {} {} {}",
                    meta.label,
                    container.name,
                    field.name,
                    field.data_type,
                    if field.nullable {
                        "nullable"
                    } else {
                        "NOT NULL"
                    },
                    if field.is_primary_key { "PK" } else { "" },
                ),
                entities: vec![entity_name.clone()],
                confidence: 1.0,
                evidence: connector_evidence(&source_id, &meta.connector_type),
            });
            if let Some(p) = &field.profile {
                facts.push(FactCandidate {
                    snippet: None,
                    statement: format!(
                        "{}.{}.{} observed: types=[{}] presence={} null={} samples={}",
                        meta.label,
                        container.name,
                        field.name,
                        p.types.join(", "),
                        ratio(p.presence_ratio),
                        ratio(p.null_ratio),
                        p.samples
                    ),
                    entities: vec![entity_name.clone()],
                    confidence: 0.8,
                    evidence: connector_evidence(&source_id, &meta.connector_type),
                });
            }
        }
    }

    // Container-level schema facts: indexes, CHECK constraints, view kind and
    // storage properties, each a statement about the container's entity.
    for container in &meta.containers {
        let entity_name = format!("{}.{}", meta.label, container.name);
        let mut statements: Vec<String> = Vec::new();
        for i in &container.indexes {
            statements.push(format!(
                "{entity_name} has {}index {} on ({}){}{}",
                if i.unique { "unique " } else { "" },
                i.name,
                i.columns.join(", "),
                i.method
                    .as_ref()
                    .map_or(String::new(), |m| format!(" [{m}]")),
                i.predicate
                    .as_ref()
                    .map_or(String::new(), |p| format!(" where {p}"))
            ));
        }
        for k in &container.checks {
            statements.push(format!(
                "{entity_name} has check constraint {}: {}",
                k.name, k.expression
            ));
        }
        if let Some(kind) = &container.kind {
            statements.push(format!("{entity_name} is a {}", kind.replace('_', " ")));
        }
        for (key, value) in &container.properties {
            statements.push(format!("{entity_name} {key} = {value}"));
        }
        for statement in statements {
            facts.push(FactCandidate {
                snippet: None,
                statement,
                entities: vec![entity_name.clone()],
                confidence: 1.0,
                evidence: connector_evidence(&source_id, &meta.connector_type),
            });
        }
    }

    // References → Relations
    for r in &meta.references {
        let subj = format!("{}.{}", meta.label, r.from_container);
        let obj = format!("{}.{}", meta.label, r.to_container);
        let pred = r
            .name
            .clone()
            .unwrap_or_else(|| format!("references_{}", r.to_container));

        relations.push(RelationCandidate {
            subject: subj,
            predicate: pred,
            object: obj,
            confidence: 1.0,
            evidence: connector_evidence(&source_id, &meta.connector_type),
        });
    }

    KnowledgeIr {
        document_id: Some(source_id.clone()),
        entities,
        facts,
        relations,
        extractor: format!("connector-bridge/{}", meta.connector_type),
        ..Default::default()
    }
}

/// Discover connector metadata from a live database schema.
///
/// This is a stub for when a connector is active and we can introspect.
/// In practice, this would use the connector's schema discovery API.
pub fn discover_connector_schema(
    connector_type: &str,
    label: &str,
    tables: &[(&str, &[(&str, &str, bool, bool, bool)])],
    foreign_keys: &[(&str, &[&str], &str, &[&str], Option<&str>)],
) -> ConnectorMetadata {
    let containers: Vec<ContainerInfo> = tables
        .iter()
        .map(|(name, cols)| ContainerInfo {
            name: name.to_string(),
            fields: cols
                .iter()
                .map(|(col_name, col_type, pk, nullable, unique)| FieldInfo {
                    name: col_name.to_string(),
                    data_type: col_type.to_string(),
                    is_primary_key: *pk,
                    nullable: *nullable,
                    is_unique: *unique,
                    ..Default::default()
                })
                .collect(),
            row_count: None,
            ..Default::default()
        })
        .collect();

    let references: Vec<ReferenceInfo> = foreign_keys
        .iter()
        .map(
            |(from_container, from_fields, to_container, to_fields, name)| ReferenceInfo {
                from_container: from_container.to_string(),
                from_fields: from_fields.iter().map(|s| s.to_string()).collect(),
                to_container: to_container.to_string(),
                to_fields: to_fields.iter().map(|s| s.to_string()).collect(),
                name: name.map(|n| n.to_string()),
            },
        )
        .collect();

    ConnectorMetadata {
        connector_type: connector_type.to_string(),
        label: label.to_string(),
        containers,
        references,
        version: None,
        ..Default::default()
    }
}

fn container_type_label(connector_type: &str) -> &str {
    match connector_type {
        "postgres" | "sqlite" | "mysql" => "Table",
        "mongodb" => "Collection",
        "neo4j" => "NodeLabel",
        _ => "Container",
    }
}

fn connector_evidence(source_id: &str, connector_type: &str) -> Evidence {
    Evidence {
        document_id: Some(source_id.to_string()),
        extractor: format!("connector-bridge/{}", connector_type),
        confidence: 1.0,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn postgres_schema_to_ir() {
        let meta = discover_connector_schema(
            "postgres",
            "mydb",
            &[
                (
                    "users",
                    &[
                        ("id", "integer", true, false, true),
                        ("email", "varchar", false, false, true),
                        ("name", "varchar", false, true, false),
                    ],
                ),
                (
                    "orders",
                    &[
                        ("id", "integer", true, false, true),
                        ("user_id", "integer", false, false, false),
                        ("total", "numeric", false, false, false),
                    ],
                ),
            ],
            &[(
                "orders",
                &["user_id"],
                "users",
                &["id"],
                Some("fk_orders_users"),
            )],
        );

        let ir = connector_metadata_to_ir(&meta);

        // 2 tables → 2 entities
        assert_eq!(ir.entities.len(), 2);
        assert!(ir.entities.iter().any(|e| e.name == "mydb.users"));
        assert!(ir.entities.iter().any(|e| e.name == "mydb.orders"));

        // 6 columns → 6 column facts + 2 PK facts + 1 unique fact = 9 facts
        assert!(ir.facts.len() >= 6);

        // 1 foreign key → 1 relation
        assert_eq!(ir.relations.len(), 1);
        let rel = &ir.relations[0];
        assert_eq!(rel.subject, "mydb.orders");
        assert_eq!(rel.object, "mydb.users");
        assert_eq!(rel.predicate, "fk_orders_users");
    }

    #[test]
    fn mongodb_collections_to_ir() {
        let meta = discover_connector_schema(
            "mongodb",
            "analytics",
            &[("events", &[("_id", "objectid", true, false, true)])],
            &[],
        );

        let ir = connector_metadata_to_ir(&meta);
        assert_eq!(ir.entities.len(), 1);
        assert_eq!(ir.entities[0].name, "analytics.events");
        assert_eq!(ir.entities[0].type_hint.as_deref(), Some("Event"));
    }

    #[test]
    fn class_name_for_container_is_singular_pascal_case() {
        for (input, want) in [
            ("customers", "Customer"),
            ("order_items", "OrderItem"),
            ("OrderItems", "OrderItem"),
            ("Categories", "Category"),
            ("addresses", "Address"),
            ("address", "Address"),
            ("status", "Status"),
            ("people", "People"),
            ("2024_sales", "T2024Sale"),
            ("user data", "UserData"),
            ("a-b", "AB"),
            ("cert_ont001_people", "CertOnt001People"),
            ("P_Ont001", "POnt001"),
            ("", "Thing"),
            ("___", "Thing"),
        ] {
            assert_eq!(class_name_for_container(input), want, "input {input:?}");
        }
    }

    #[test]
    fn each_container_gets_its_own_class() {
        let meta = discover_connector_schema(
            "postgres",
            "shop",
            &[
                ("customers", &[("id", "int", true, false, true)]),
                ("orders", &[("id", "int", true, false, true)]),
                ("products", &[("id", "int", true, false, true)]),
            ],
            &[],
        );
        let proposal = crate::discover_ontology_from_ir(&connector_metadata_to_ir(&meta));
        let mut names: Vec<&str> = proposal.classes.iter().map(|c| c.name.as_str()).collect();
        names.sort();
        assert_eq!(names, ["Customer", "Order", "Product"]);
        assert!(
            names
                .iter()
                .all(|n| !n.contains("Table") && !n.contains("postgres")),
            "the source kind is not a class: {names:?}"
        );
    }

    #[test]
    fn observed_fields_add_a_profile_fact_and_no_property_noise() {
        let mut meta = discover_connector_schema(
            "mongodb",
            "crm",
            &[("people", &[("age", "bson", false, true, false)])],
            &[],
        );
        let plain = crate::discover_ontology_from_ir(&connector_metadata_to_ir(&meta));
        meta.containers[0].fields[0].provenance = Provenance::Observed;
        meta.containers[0].fields[0].profile = Some(FieldProfile {
            types: vec!["Int".into(), "Null".into()],
            presence_ratio: Some(0.91),
            null_ratio: Some(0.04),
            samples: 1000,
            ..Default::default()
        });
        let ir = connector_metadata_to_ir(&meta);
        let fact = ir
            .facts
            .iter()
            .find(|f| f.statement.contains("observed"))
            .expect("an observed-profile fact");
        assert!(fact.statement.contains("Int, Null") && fact.statement.contains("0.91"));
        assert_eq!(
            crate::discover_ontology_from_ir(&ir).properties.len(),
            plain.properties.len(),
            "the profile fact must not invent properties"
        );
    }

    #[test]
    fn physical_container_stays_in_the_entity_mention() {
        let meta = discover_connector_schema(
            "postgres",
            "shop",
            &[("customers", &[("id", "int", true, false, true)])],
            &[],
        );
        let ir = connector_metadata_to_ir(&meta);
        assert_eq!(ir.entities[0].name, "shop.customers");
        assert!(ir.entities[0].mentions[0].contains("Table 'customers'"));
    }

    #[test]
    fn empty_schema_produces_empty_ir() {
        let meta = ConnectorMetadata::default();
        let ir = connector_metadata_to_ir(&meta);
        assert!(ir.entities.is_empty());
        assert!(ir.facts.is_empty());
        assert!(ir.relations.is_empty());
    }

    #[test]
    fn pk_facts_include_column_type() {
        let meta = discover_connector_schema(
            "postgres",
            "db",
            &[("items", &[("id", "uuid", true, false, true)])],
            &[],
        );

        let ir = connector_metadata_to_ir(&meta);
        let pk_fact = ir
            .facts
            .iter()
            .find(|f| f.statement.contains("primary key"))
            .unwrap();
        assert!(pk_fact.statement.contains("uuid"));
        assert!(pk_fact.statement.contains("db.items.id"));
    }

    #[test]
    fn indexes_checks_kinds_and_storage_properties_become_facts() {
        let meta = ConnectorMetadata {
            connector_type: "clickhouse".into(),
            label: "analytics".into(),
            containers: vec![ContainerInfo {
                name: "orders".into(),
                fields: vec![FieldInfo {
                    name: "id".into(),
                    data_type: "UInt64".into(),
                    ..Default::default()
                }],
                indexes: vec![
                    IndexInfo {
                        name: "orders_customer_idx".into(),
                        columns: vec!["customer_id".into()],
                        unique: false,
                        method: Some("btree".into()),
                        predicate: None,
                    },
                    IndexInfo {
                        name: "orders_email_key".into(),
                        columns: vec!["email".into(), "tenant".into()],
                        unique: true,
                        method: None,
                        predicate: Some("deleted_at IS NULL".into()),
                    },
                ],
                checks: vec![CheckInfo {
                    name: "pos".into(),
                    expression: "total > 0".into(),
                }],
                kind: Some("materialized_view".into()),
                properties: [("engine".to_string(), "ReplacingMergeTree".to_string())].into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let ir = connector_metadata_to_ir(&meta);
        let facts: Vec<&str> = ir.facts.iter().map(|f| f.statement.as_str()).collect();
        let has = |needle: &str| facts.iter().any(|f| f.contains(needle));
        assert!(
            has("analytics.orders has index orders_customer_idx on (customer_id) [btree]"),
            "{facts:?}"
        );
        assert!(
            has("analytics.orders has unique index orders_email_key on (email, tenant) where deleted_at IS NULL"),
            "{facts:?}"
        );
        assert!(
            has("analytics.orders has check constraint pos: total > 0"),
            "{facts:?}"
        );
        assert!(has("analytics.orders is a materialized view"), "{facts:?}");
        assert!(
            has("analytics.orders engine = ReplacingMergeTree"),
            "{facts:?}"
        );
        // all of it hangs off the container's entity
        for f in ir
            .facts
            .iter()
            .filter(|f| f.statement.contains("index") || f.statement.contains("check"))
        {
            assert_eq!(f.entities, vec!["analytics.orders".to_string()]);
        }
        // a plain table says none of it
        let plain = connector_metadata_to_ir(&ConnectorMetadata {
            containers: vec![ContainerInfo {
                name: "t".into(),
                ..Default::default()
            }],
            ..Default::default()
        });
        assert!(plain.facts.iter().all(|f| !f.statement.contains("index")
            && !f.statement.contains("check")
            && !f.statement.contains(" is a ")));
    }
}
