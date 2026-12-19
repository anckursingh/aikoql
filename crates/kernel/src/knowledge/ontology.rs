//! Ontology — semantic model above the physical schema (MRFC-0041).
//!
//! An Ontology defines classes (with single inheritance), typed properties,
//! named relationships (domain→range, cardinality), and connector-source
//! mappings that link physical table/collection/label names to ontology classes.
//!
//! Ontologies are stored as regular Knowledge Objects with
//! `metadata.type_name == "Ontology"`.  The definition is encoded as a nested
//! `Value::Map` in the KO's `properties` block — hand-rolled to keep the
//! kernel free of serde_json.
//!
//! This module is std-only and free of I/O (same policy as `kom`).

use crate::knowledge::definitions::{ConstraintDef, DimensionDef, MetricDef, RuleDef, TermDef};
use crate::knowledge::diagnostics::Diagnostic;
use crate::knowledge::kom::*;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// Type name used for ontology Knowledge Objects.
pub const ONTOLOGY_TYPE: &str = "Ontology";

/// The highest stored-ontology `schema_version` this server reads and writes. An absent version
/// means 1. A newer version is read (its known sections), but never written.
/// Version 2 adds the `crosswalks` section (PR 12).
pub const SCHEMA_VERSION: u32 = 2;

/// Whether a save may define one relationship name on two domains: a relationship is identified
/// by its name and its domain. A server may switch it off (`with_shared_relationship_names_writable`).
pub const SHARED_RELATIONSHIP_NAMES_WRITABLE: bool = true;

/// Where an ontology came from. Set by the operation that saves it; see [`origin_of`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OntologyOrigin {
    /// Written by a person.
    Manual,
    /// Written by discovery from stored objects.
    Discovered,
    /// Imported from another format.
    Imported,
    /// Both: discovered or source-derived content a person reviewed or edited.
    Hybrid,
    /// A value a newer server wrote, kept exactly as stored.
    Other(String),
}

impl OntologyOrigin {
    pub fn from_text(s: &str) -> Self {
        match s {
            "manual" => Self::Manual,
            "discovered" => Self::Discovered,
            "imported" => Self::Imported,
            "hybrid" => Self::Hybrid,
            other => Self::Other(other.to_string()),
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Manual => "manual",
            Self::Discovered => "discovered",
            Self::Imported => "imported",
            Self::Hybrid => "hybrid",
            Self::Other(s) => s,
        }
    }
}

/// An ontology KO's origin and whether it was inferred: the stored `origin` (with its stored
/// `origin_inferred`, absent meaning `false`), else, for an ontology stored before origins were
/// recorded, inferred from the `auto-discovered` tag alone. Text such as a description is never read.
pub fn origin_of(ko: &KnowledgeObject) -> KResult<(OntologyOrigin, bool)> {
    let p = &ko.properties;
    let inferred = opt_bool(p, "origin_inferred", "ontology")?;
    match stored_origin(p)? {
        Some(o) => Ok((o, inferred.unwrap_or(false))),
        None if ko.metadata.tags.iter().any(|t| t == "auto-discovered") => {
            Ok((OntologyOrigin::Discovered, true))
        }
        None => Ok((OntologyOrigin::Manual, true)),
    }
}

fn stored_origin(p: &PropertyMap) -> KResult<Option<OntologyOrigin>> {
    Ok(opt_text(p, "origin", "ontology")?.map(|s| OntologyOrigin::from_text(&s)))
}

/// A relationship's identity: its name and its domain (`None` matches any class).
pub type RelKey = (String, Option<String>);

// ---------------------------------------------------------------------------
// Ontology definition types
// ---------------------------------------------------------------------------

/// Cardinality of an ontology relationship.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cardinality {
    OneToOne,
    OneToMany,
    /// Each source has at most one target; many sources may share it (a reference).
    ManyToOne,
    ManyToMany,
}

impl Cardinality {
    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "1:1" => Some(Cardinality::OneToOne),
            "1:N" => Some(Cardinality::OneToMany),
            "N:1" => Some(Cardinality::ManyToOne),
            "N:M" => Some(Cardinality::ManyToMany),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Cardinality::OneToOne => "1:1",
            Cardinality::OneToMany => "1:N",
            Cardinality::ManyToOne => "N:1",
            Cardinality::ManyToMany => "N:M",
        }
    }
}

/// A class in the ontology hierarchy.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClassDef {
    pub name: String,
    /// Parent class for single inheritance (e.g. `Employee` → parent = `Person`).
    pub parent: Option<String>,
    pub description: Option<String>,
    /// Names of the `property_defs` this class declares (own properties; a
    /// subclass also carries its ancestors'). Empty for every class in a
    /// legacy ontology — see [`OntologyRegistry::class_properties`].
    pub properties: Vec<String>,
    /// Optional vocabulary-neutral policy domain identifier (P1-5 / ADR-0009).
    pub domain: Option<String>,
    /// Optional vocabulary-neutral classification hint (e.g. `"public"`, `"restricted"`).
    pub classification: Option<String>,
    /// Optional vocabulary-neutral sensitivity marker (e.g. `"pii"`, `"confidential"`).
    pub sensitivity: Option<String>,
    /// Keys this server does not know, kept as stored so a save never drops them.
    pub extra: Extra,
}

/// A named relationship between two ontology classes.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RelDef {
    pub name: String,
    /// Source class (domain).
    pub domain: Option<String>,
    /// Target class (range).
    pub range: Option<String>,
    pub cardinality: Option<Cardinality>,
    /// Maximum outbound relationships allowed from source (MRFC-0060 Phase C3).
    /// `None` = unlimited. Enforced alongside cardinality at write time.
    pub max_count: Option<u32>,
    /// Dangling target policy (P1-2): `ignore`, `warn`, `reject`, or `defer`.
    pub dangling_policy: Option<String>,
    /// Keys this server does not know, kept as stored so a save never drops them.
    pub extra: Extra,
}

/// A typed property definition within an ontology class.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PropertyDef {
    pub name: String,
    /// aikoql value type: "Text", "Int", "Float", "Bool", "DateTime", "Date", "Json".
    pub value_type: String,
    pub required: bool,
    /// When `true`, a Null value is accepted for this property.
    /// When `false`, any write must provide a non-Null value of `value_type`.
    pub nullable: bool,
    /// The unit a numeric value is measured in (`kg`, `ms`); values of two units never mix.
    pub unit: Option<String>,
    /// The ISO 4217 code of a money amount; amounts in two currencies never mix.
    pub currency: Option<String>,
    /// A sibling Text property holding each row's ISO 4217 code, for a table of amounts in
    /// several currencies. Never set together with `currency`.
    pub currency_property: Option<String>,
    /// `(precision, scale)` when the value is a decimal of that exact shape.
    pub decimal: Option<(u32, u32)>,
    /// Optional vocabulary-neutral classification hint (P1-5 / ADR-0009).
    pub classification: Option<String>,
    /// Optional vocabulary-neutral sensitivity marker (e.g. `"pii"`, `"confidential"`).
    pub sensitivity: Option<String>,
    /// Keys this server does not know, kept as stored so a save never drops them.
    pub extra: Extra,
}

/// Maps a physical data source element to an ontology class with property
/// renaming rules.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MappingEntry {
    /// Source identifier: `"postgres"`, `"neo4j"`, `"mongodb"`, `"sqlite"`.
    pub source: String,
    /// Physical type name in the source: PG table, Neo4j label, Mongo collection.
    pub physical_type: String,
    /// Target ontology class.
    pub class: String,
    /// Physical property name → canonical ontology property name.
    /// Keys not listed here are passed through unchanged.
    pub property_map: BTreeMap<String, String>,
    /// Physical columns that identify one row of the source (its key), in order.
    /// Declared by the owner or proposed from the source's own keys; an import
    /// derives an object's identity from these values, so a re-imported row
    /// updates in place instead of becoming a new object. Empty: the source's
    /// own primary key (or, failing that, the row content) decides.
    pub identity: Vec<String>,
    /// Per-container storage/execution mode (AIKOQL P1-1): `materialized`
    /// (rows copied into the KB — the current default), `federated` (rows stay
    /// at the source; the plan is pushed down), or `cached` (federated with a
    /// TTL/watermark). Empty means the default `materialized`.
    pub storage: String,
    /// For a `cached` mapping: how long (seconds) a cached snapshot stays valid
    /// before it is reported stale. `None`/`0` means it never expires.
    pub ttl_secs: Option<u64>,
    /// For a `cached` mapping: the physical column whose value marks the source's
    /// recency (a high-water mark), e.g. an `inspection_date`. Surfaced so an
    /// agent knows what drives recency; the value itself is computed at import.
    pub watermark: Option<String>,
    /// AIKOQL P1-4: when true, the container holds keyless events, so two rows
    /// with identical content are distinct occurrences and import as separate
    /// objects, not refused. Default false: duplicate keyless content is refused
    /// loudly, never silently collapsed. Cannot be combined with a declared
    /// `identity` key.
    pub allow_duplicates: bool,
    /// Relationships this container's rows have to rows of another container,
    /// declared by column values rather than by a source foreign key.
    pub links: Vec<LinkDef>,
    /// Properties of a canonical entity that this container's rows assert, so
    /// rows of different sources about one thing can be reconciled.
    pub asserts: Vec<AssertDef>,
    /// Optional vocabulary-neutral policy domain identifier (P1-5 / ADR-0009).
    pub domain: Option<String>,
    /// Optional vocabulary-neutral classification hint (overrides class hint on import/plan).
    pub classification: Option<String>,
    /// Optional vocabulary-neutral sensitivity marker (P1-5 / ADR-0009).
    pub sensitivity: Option<String>,
    /// Optional vocabulary-neutral authority/trust label (independent of `asserts[].rank`).
    pub authority: Option<String>,
    /// Keys this server does not know, kept as stored so a save never drops them.
    pub extra: Extra,
}

impl MappingEntry {
    /// Canonical property → the stored column it is read from, for the properties this mapping
    /// renames. Several columns may map to one name: the first in column order is read.
    pub fn physical_columns(&self) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        for (physical, canonical) in &self.property_map {
            out.entry(canonical.clone())
                .or_insert_with(|| physical.clone());
        }
        out
    }

    /// The effective storage mode: empty means the `materialized` default.
    pub fn storage(&self) -> &str {
        if self.storage.is_empty() {
            "materialized"
        } else {
            &self.storage
        }
    }

    /// The cache TTL in seconds when this mapping is `cached` and declares a
    /// positive one; `None` otherwise. A `0`/absent TTL means "never expires".
    pub fn cached_ttl_secs(&self) -> Option<u64> {
        if self.storage() == "cached" {
            self.ttl_secs.filter(|t| *t > 0)
        } else {
            None
        }
    }
}

/// "Each row of this container is a claim about the `class` entity named by
/// `key_column`; these columns assert these canonical properties."
#[derive(Clone, Debug, PartialEq)]
pub struct AssertDef {
    /// Canonical class the claims are about (`"Account"`).
    pub class: String,
    /// Physical column holding the canonical entity's key. Rows of any container
    /// with the same key value (as text) are about the same entity.
    pub key_column: String,
    /// Physical column -> canonical property it asserts.
    pub properties: BTreeMap<String, String>,
    /// Source authority for these properties: when sources disagree, the lowest
    /// rank wins; equal ranks leave the disagreement open.
    pub rank: u32,
    /// Keys this server does not know, kept as stored so a save never drops them.
    pub extra: Extra,
}

impl AssertDef {
    pub const DEFAULT_RANK: u32 = 100;
}

impl Default for AssertDef {
    fn default() -> Self {
        AssertDef {
            class: String::new(),
            key_column: String::new(),
            properties: BTreeMap::new(),
            rank: Self::DEFAULT_RANK,
            extra: Extra::default(),
        }
    }
}

/// "`column` of this container references `target_column` of `target_type`":
/// at import each row gets a relationship named `name` to the target row whose
/// `target_column` equals its `column` (Phase B of docs/ONTOLOGY-IN-PRACTICE.md).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LinkDef {
    /// The relationship type (what a TRAVERSE names).
    pub name: String,
    /// Physical column of this container holding the reference.
    pub column: String,
    /// Configured name of the source the target container belongs to.
    pub target_source: String,
    /// Physical type name of the target container (`<source>:<container>`).
    pub target_type: String,
    /// Physical column of the target holding the referenced value (its key).
    pub target_column: String,
    /// Optional dangling target policy override (P1-2): `ignore`, `warn`, `reject`, or `defer`.
    pub dangling_policy: Option<String>,
    /// Keys this server does not know, kept as stored so a save never drops them.
    pub extra: Extra,
}

/// A complete ontology definition — the typed in-memory representation of an
/// Ontology Knowledge Object.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OntologyDef {
    pub namespace: String,
    /// The owner's version label. The server never sets it.
    pub version: String,
    /// The stored format's version, as stored; `None` when absent, which means 1.
    pub schema_version: Option<u32>,
    /// The stored origin; `None` when absent. Decoding never infers it: see [`origin_of`].
    pub origin: Option<OntologyOrigin>,
    /// The stored `origin_inferred`; `None` when absent.
    pub origin_inferred: Option<bool>,
    pub classes: BTreeMap<String, ClassDef>,
    /// Keyed by `(name, domain)`; the key always equals the definition's own name and domain.
    pub relationships: BTreeMap<RelKey, RelDef>,
    pub property_defs: BTreeMap<String, PropertyDef>,
    pub mappings: Vec<MappingEntry>,
    pub terms: Vec<TermDef>,
    pub metrics: Vec<MetricDef>,
    pub dimensions: Vec<DimensionDef>,
    pub rules: Vec<RuleDef>,
    pub constraints: Vec<ConstraintDef>,
    pub crosswalks: Vec<CrosswalkDef>,
    /// Keys this server does not know, kept as stored so a save never drops them.
    pub extra: Extra,
}

/// The keys of a stored map that this server does not know, kept exactly as stored.
///
/// A newer server may store keys an older one has never seen; keeping them means a save by the
/// older server does not drop them. Only the decoder fills it, and never with a key it knows, so
/// the encoder can never write one key twice.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Extra(BTreeMap<String, Value>);

impl Extra {
    /// The entries of `m` whose keys are not in `known`.
    pub(crate) fn unknown(m: &BTreeMap<String, Value>, known: &[&str]) -> Extra {
        Extra(
            m.iter()
                .filter(|(k, _)| !known.contains(&k.as_str()))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        )
    }

    /// The start of an encoded map: the kept keys, which the known keys are written over.
    pub(crate) fn base(&self) -> BTreeMap<String, Value> {
        self.0.clone()
    }

    /// Both sets of kept keys; where both hold a key, `later`'s value.
    pub(crate) fn merged_under(&self, later: &Extra) -> Extra {
        let mut m = self.0.clone();
        m.extend(later.0.iter().map(|(k, v)| (k.clone(), v.clone())));
        Extra(m)
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        self.0.get(key)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &Value)> {
        self.0.iter()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// The keys each level of a stored ontology knows; every other key is kept in that level's [`Extra`].
/// `x_` is reserved for inert imported metadata and must never gain active ontology semantics.
pub(crate) const TOP_KEYS: &[&str] = &[
    "schema_version",
    "origin",
    "origin_inferred",
    "namespace",
    "version",
    "classes",
    "relationships",
    "property_defs",
    "mappings",
    "terms",
    "metrics",
    "dimensions",
    "rules",
    "constraints",
    "crosswalks",
];
const CLASS_KEYS: &[&str] = &[
    "name",
    "parent",
    "description",
    "properties",
    "domain",
    "classification",
    "sensitivity",
];
const REL_KEYS: &[&str] = &[
    "name",
    "domain",
    "range",
    "cardinality",
    "max_count",
    "dangling_policy",
];
const PROP_KEYS: &[&str] = &[
    "name",
    "type",
    "required",
    "nullable",
    "unit",
    "currency",
    "currency_property",
    "precision",
    "scale",
    "classification",
    "sensitivity",
];
const CROSSWALK_KEYS: &[&str] = &["a", "b"];
const CROSSWALK_ENDPOINT_KEYS: &[&str] = &["class", "source", "container", "field"];

/// One endpoint of a cross-source identity: the field of one source, named by the class it
/// resolves to in this ontology.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CrosswalkEndpoint {
    pub class: String,
    pub source: String,
    pub container: String,
    pub field: String,
    pub extra: Extra,
}

/// A cross-source identity pair (PR 12): two endpoints whose code lists name the same entities.
/// The pair is unordered — `a` and `b` may swap without changing its meaning.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CrosswalkDef {
    pub a: CrosswalkEndpoint,
    pub b: CrosswalkEndpoint,
    pub extra: Extra,
}

const MAPPING_KEYS: &[&str] = &[
    "source",
    "physical_type",
    "class",
    "property_map",
    "identity",
    "storage",
    "ttl_secs",
    "watermark",
    "allow_duplicates",
    "links",
    "asserts",
    "domain",
    "classification",
    "sensitivity",
    "authority",
];
const LINK_KEYS: &[&str] = &[
    "name",
    "column",
    "target_source",
    "target_type",
    "target_column",
    "dangling_policy",
];
const ASSERT_KEYS: &[&str] = &["class", "key_column", "properties", "rank"];

// ---------------------------------------------------------------------------
// Value::Map encoding — hand-rolled, no serde_json
// ---------------------------------------------------------------------------

/// The type name of a stored value, for errors.
pub(crate) fn kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Int(_) => "an integer",
        Value::Float(_) => "a float",
        Value::Text(_) => "text",
        Value::Bytes(_) => "bytes",
        Value::List(_) => "a list",
        Value::Map(_) => "a map",
    }
}

pub(crate) fn wrong(what: &str, key: &str, want: &str, got: &Value) -> KError {
    KError::InvalidObject(format!("{what} {key}: expected {want}, got {}", kind(got)))
}

/// A key that is absent or null is `None`; present, it must be text.
pub(crate) fn opt_text(
    m: &BTreeMap<String, Value>,
    key: &str,
    what: &str,
) -> KResult<Option<String>> {
    match m.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Text(s)) => Ok(Some(s.clone())),
        Some(v) => Err(wrong(what, key, "text", v)),
    }
}

pub(crate) fn opt_nonempty_text(
    m: &BTreeMap<String, Value>,
    key: &str,
    what: &str,
) -> KResult<Option<String>> {
    match opt_text(m, key, what)? {
        Some(s) if s.trim().is_empty() => Err(KError::InvalidObject(format!(
            "{what} {key} must not be empty"
        ))),
        Some(s) if s.chars().count() > 128 => Err(KError::InvalidObject(format!(
            "{what} {key} must be at most 128 characters"
        ))),
        Some(s) if s.chars().any(char::is_control) => Err(KError::InvalidObject(format!(
            "{what} {key} must not contain control characters"
        ))),
        other => Ok(other),
    }
}

fn opt_dangling_policy(
    m: &BTreeMap<String, Value>,
    what: &str,
) -> KResult<Option<String>> {
    match opt_text(m, "dangling_policy", what)? {
        None => Ok(None),
        Some(p) if matches!(p.as_str(), "ignore" | "warn" | "reject" | "defer") => Ok(Some(p)),
        Some(p) => Err(KError::InvalidObject(format!(
            "{what} dangling_policy must be ignore, warn, reject or defer, not '{p}'"
        ))),
    }
}

pub(crate) fn opt_bool(
    m: &BTreeMap<String, Value>,
    key: &str,
    what: &str,
) -> KResult<Option<bool>> {
    match m.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(v) => Err(wrong(what, key, "a boolean", v)),
    }
}

/// Exactly an integer in `0..=u32::MAX`: never truncated, saturated or read as absent.
pub(crate) fn opt_u32(m: &BTreeMap<String, Value>, key: &str, what: &str) -> KResult<Option<u32>> {
    match m.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Int(n)) => u32::try_from(*n).map(Some).map_err(|_| {
            KError::InvalidObject(format!(
                "{what} {key}: expected an integer in 0..={}",
                u32::MAX
            ))
        }),
        Some(v) => Err(wrong(what, key, "an integer", v)),
    }
}

pub(crate) fn opt_list<'a>(
    m: &'a BTreeMap<String, Value>,
    key: &str,
    what: &str,
) -> KResult<&'a [Value]> {
    match m.get(key) {
        None | Some(Value::Null) => Ok(&[]),
        Some(Value::List(l)) => Ok(l),
        Some(v) => Err(wrong(what, key, "a list", v)),
    }
}

pub(crate) fn item_map<'a>(
    v: &'a Value,
    list: &str,
    i: usize,
) -> KResult<&'a BTreeMap<String, Value>> {
    match v {
        Value::Map(m) => Ok(m),
        other => Err(KError::InvalidObject(format!(
            "ontology {list} item {i}: expected a map, got {}",
            kind(other)
        ))),
    }
}

pub(crate) fn text_list(
    m: &BTreeMap<String, Value>,
    key: &str,
    what: &str,
) -> KResult<Vec<String>> {
    opt_list(m, key, what)?
        .iter()
        .map(|v| match v {
            Value::Text(t) => Ok(t.clone()),
            other => Err(wrong(what, key, "a list of text", other)),
        })
        .collect()
}

fn text_map(
    m: &BTreeMap<String, Value>,
    key: &str,
    what: &str,
) -> KResult<BTreeMap<String, String>> {
    match m.get(key) {
        None | Some(Value::Null) => Ok(BTreeMap::new()),
        Some(Value::Map(pm)) => pm
            .iter()
            .map(|(k, v)| match v {
                Value::Text(t) => Ok((k.clone(), t.clone())),
                other => Err(wrong(what, &format!("{key}.{k}"), "text", other)),
            })
            .collect(),
        Some(v) => Err(wrong(what, key, "a map of text", v)),
    }
}

fn diagnostic(code: &str, koid: Option<&KOID>) -> KError {
    diagnostic_at(code, koid, "schema_version")
}

pub(crate) fn diagnostic_at(code: &str, koid: Option<&KOID>, section: &str) -> KError {
    let d = Diagnostic::new(code, koid, section).expect("a code and section in the table");
    KError::InvalidObject(d.to_string())
}

/// Whether a stored relationship list defines one name on two domains (no domain counts as one).
/// Copies with the same domain are one definition here; the decoder decides if they agree.
fn shares_a_relationship_name(props: &PropertyMap) -> bool {
    let Some(Value::List(items)) = props.get("relationships") else {
        return false;
    };
    let mut domains: BTreeMap<&str, Option<&Value>> = BTreeMap::new();
    for it in items {
        let Value::Map(m) = it else { continue };
        let Some(Value::Text(name)) = m.get("name") else {
            continue;
        };
        let domain = m.get("domain").filter(|d| !matches!(d, Value::Null));
        match domains.get(name.as_str()) {
            Some(seen) if *seen != domain => return true,
            Some(_) => {}
            None => {
                domains.insert(name, domain);
            }
        }
    }
    false
}

/// The stored `schema_version`: `None` when absent, else a positive integer that fits a `u32`.
/// Anything else (zero, negative, too large, null or another type) is refused as `ONT-CODEC-002`,
/// without echoing the value.
pub(crate) fn stored_schema_version(
    props: &PropertyMap,
    koid: Option<&KOID>,
) -> KResult<Option<u32>> {
    match props.get("schema_version") {
        None => Ok(None),
        Some(Value::Int(n)) if *n >= 1 => u32::try_from(*n)
            .map(Some)
            .map_err(|_| diagnostic("ONT-CODEC-002", koid)),
        Some(_) => Err(diagnostic("ONT-CODEC-002", koid)),
    }
}

/// Refuses `ko` when it is an ontology stored with a valid `schema_version` above `known`
/// (`ONT-CODEC-001`). A stored version that can't be read is not "newer": overwriting it is a
/// repair, and the decoder reports it on read.
pub fn refuse_newer_ontology(ko: &KnowledgeObject, known: u32) -> KResult<()> {
    if ko.metadata.type_name != ONTOLOGY_TYPE {
        return Ok(());
    }
    match stored_schema_version(&ko.properties, Some(&ko.koid)) {
        Ok(Some(v)) if v > known => Err(diagnostic("ONT-CODEC-001", Some(&ko.koid))),
        _ => Ok(()),
    }
}

/// The write gate for one object, run on every kernel write before anything is stored.
///
/// An incoming ontology must carry no `schema_version`, or one in `1..=known`, and unless
/// `shared_relationship_names`, no relationship name on two domains; when `validate`, it must
/// decode and validate. A stored head that is a newer
/// ontology may only be written again with identical properties and its type unchanged, so nothing
/// a newer server stored is lost.
pub fn check_ontology_write(
    incoming: &KnowledgeObject,
    head: Option<&KnowledgeObject>,
    known: u32,
    shared_relationship_names: bool,
    validate: bool,
) -> KResult<()> {
    if let Some(h) = head {
        // the same stored content written again (a tag change, an evidence append) loses nothing
        if incoming.metadata.type_name == h.metadata.type_name
            && incoming.properties == h.properties
        {
            return Ok(());
        }
        refuse_newer_ontology(h, known)?;
    }
    if incoming.metadata.type_name == ONTOLOGY_TYPE {
        if let Some(v) = stored_schema_version(&incoming.properties, Some(&incoming.koid))? {
            if v > known {
                return Err(diagnostic("ONT-CODEC-001", Some(&incoming.koid)));
            }
        }
        if !shared_relationship_names && shares_a_relationship_name(&incoming.properties) {
            return Err(diagnostic_at(
                "ONT-REL-001",
                Some(&incoming.koid),
                "relationships",
            ));
        }
        // whichever tool writes it: an ontology that does not decode or validate would break
        // every later load of its scope
        if validate {
            OntologyDef::from_property_map(&incoming.properties)?;
        }
    }
    Ok(())
}

/// The namespace of an ontology stored without one.
pub const DEFAULT_NAMESPACE: &str = "default";

impl OntologyDef {
    /// The relationship `name` defined on exactly `domain`.
    pub fn relationship(&self, name: &str, domain: Option<&str>) -> Option<&RelDef> {
        self.relationships
            .get(&(name.to_string(), domain.map(str::to_string)))
    }

    /// Every definition of relationship `name`: the one with no domain first, then by domain.
    pub fn relationships_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a RelDef> {
        self.relationships
            .range((name.to_string(), None)..)
            .take_while(move |((n, _), _)| n == name)
            .map(|(_, rd)| rd)
    }

    /// Adds `rd` under its own name and domain, replacing a definition with the same pair.
    pub fn insert_relationship(&mut self, rd: RelDef) -> Option<RelDef> {
        self.relationships
            .insert((rd.name.clone(), rd.domain.clone()), rd)
    }

    /// The stored format's version; absent means 1.
    pub fn effective_schema_version(&self) -> u32 {
        self.schema_version.unwrap_or(1)
    }

    /// Encode this ontology definition into a `PropertyMap` suitable for
    /// storage in a Knowledge Object's `properties` block.
    pub fn to_property_map(&self) -> PropertyMap {
        let mut m: PropertyMap = self.extra.base();

        m.insert("namespace".into(), Value::Text(self.namespace.clone()));
        m.insert("version".into(), Value::Text(self.version.clone()));
        if let Some(v) = self.schema_version {
            m.insert("schema_version".into(), Value::Int(i64::from(v)));
        }
        if let Some(o) = &self.origin {
            m.insert("origin".into(), Value::Text(o.as_str().into()));
        }
        if let Some(b) = self.origin_inferred {
            m.insert("origin_inferred".into(), Value::Bool(b));
        }

        // Classes
        let mut classes_list = Vec::new();
        for (name, cd) in &self.classes {
            let mut cm = cd.extra.base();
            cm.insert("name".into(), Value::Text(name.clone()));
            if let Some(ref parent) = cd.parent {
                cm.insert("parent".into(), Value::Text(parent.clone()));
            }
            if let Some(ref desc) = cd.description {
                cm.insert("description".into(), Value::Text(desc.clone()));
            }
            if !cd.properties.is_empty() {
                cm.insert(
                    "properties".into(),
                    Value::List(cd.properties.iter().cloned().map(Value::Text).collect()),
                );
            }
            if let Some(d) = &cd.domain {
                cm.insert("domain".into(), Value::Text(d.clone()));
            }
            if let Some(c) = &cd.classification {
                cm.insert("classification".into(), Value::Text(c.clone()));
            }
            if let Some(s) = &cd.sensitivity {
                cm.insert("sensitivity".into(), Value::Text(s.clone()));
            }
            classes_list.push(Value::Map(cm));
        }
        m.insert("classes".into(), Value::List(classes_list));

        // Relationships
        let mut rels_list = Vec::new();
        // map order: name, then domain (no domain first)
        for rd in self.relationships.values() {
            let mut rm = rd.extra.base();
            rm.insert("name".into(), Value::Text(rd.name.clone()));
            if let Some(ref domain) = rd.domain {
                rm.insert("domain".into(), Value::Text(domain.clone()));
            }
            if let Some(ref range) = rd.range {
                rm.insert("range".into(), Value::Text(range.clone()));
            }
            if let Some(ref card) = rd.cardinality {
                rm.insert("cardinality".into(), Value::Text(card.as_str().into()));
            }
            if let Some(max) = rd.max_count {
                rm.insert("max_count".into(), Value::Int(max as i64));
            }
            if let Some(dp) = &rd.dangling_policy {
                rm.insert("dangling_policy".into(), Value::Text(dp.clone()));
            }
            rels_list.push(Value::Map(rm));
        }
        m.insert("relationships".into(), Value::List(rels_list));

        // Property defs
        let mut props_list = Vec::new();
        for (name, pd) in &self.property_defs {
            let mut pm = pd.extra.base();
            pm.insert("name".into(), Value::Text(name.clone()));
            pm.insert("type".into(), Value::Text(pd.value_type.clone()));
            pm.insert("required".into(), Value::Bool(pd.required));
            if pd.nullable {
                pm.insert("nullable".into(), Value::Bool(true));
            }
            if let Some(u) = &pd.unit {
                pm.insert("unit".into(), Value::Text(u.clone()));
            }
            if let Some(c) = &pd.currency {
                pm.insert("currency".into(), Value::Text(c.clone()));
            }
            if let Some(c) = &pd.currency_property {
                pm.insert("currency_property".into(), Value::Text(c.clone()));
            }
            if let Some((p, sc)) = pd.decimal {
                pm.insert("precision".into(), Value::Int(i64::from(p)));
                pm.insert("scale".into(), Value::Int(i64::from(sc)));
            }
            if let Some(c) = &pd.classification {
                pm.insert("classification".into(), Value::Text(c.clone()));
            }
            if let Some(s) = &pd.sensitivity {
                pm.insert("sensitivity".into(), Value::Text(s.clone()));
            }
            props_list.push(Value::Map(pm));
        }
        m.insert("property_defs".into(), Value::List(props_list));

        // Mappings
        let mut map_list = Vec::new();
        for me in &self.mappings {
            let mut mm = me.extra.base();
            mm.insert("source".into(), Value::Text(me.source.clone()));
            mm.insert(
                "physical_type".into(),
                Value::Text(me.physical_type.clone()),
            );
            mm.insert("class".into(), Value::Text(me.class.clone()));
            let mut pm_map = BTreeMap::new();
            for (k, v) in &me.property_map {
                pm_map.insert(k.clone(), Value::Text(v.clone()));
            }
            mm.insert("property_map".into(), Value::Map(pm_map));
            if !me.identity.is_empty() {
                mm.insert(
                    "identity".into(),
                    Value::List(me.identity.iter().cloned().map(Value::Text).collect()),
                );
            }
            if !me.storage.is_empty() {
                mm.insert("storage".into(), Value::Text(me.storage.clone()));
            }
            if let Some(ttl) = me.ttl_secs {
                mm.insert("ttl_secs".into(), Value::Int(ttl as i64));
            }
            if let Some(w) = &me.watermark {
                mm.insert("watermark".into(), Value::Text(w.clone()));
            }
            if me.allow_duplicates {
                mm.insert("allow_duplicates".into(), Value::Bool(true));
            }
            if let Some(d) = &me.domain {
                mm.insert("domain".into(), Value::Text(d.clone()));
            }
            if let Some(c) = &me.classification {
                mm.insert("classification".into(), Value::Text(c.clone()));
            }
            if let Some(s) = &me.sensitivity {
                mm.insert("sensitivity".into(), Value::Text(s.clone()));
            }
            if let Some(a) = &me.authority {
                mm.insert("authority".into(), Value::Text(a.clone()));
            }
            if !me.links.is_empty() {
                let list = me
                    .links
                    .iter()
                    .map(|l| {
                        let mut lm = l.extra.base();
                        for (k, v) in [
                            ("name", &l.name),
                            ("column", &l.column),
                            ("target_source", &l.target_source),
                            ("target_type", &l.target_type),
                            ("target_column", &l.target_column),
                        ] {
                            lm.insert(k.to_string(), Value::Text(v.clone()));
                        }
                        if let Some(dp) = &l.dangling_policy {
                            lm.insert("dangling_policy".to_string(), Value::Text(dp.clone()));
                        }
                        Value::Map(lm)
                    })
                    .collect();
                mm.insert("links".into(), Value::List(list));
            }
            if !me.asserts.is_empty() {
                let list = me
                    .asserts
                    .iter()
                    .map(|a| {
                        let mut am = a.extra.base();
                        am.insert("class".to_string(), Value::Text(a.class.clone()));
                        am.insert("key_column".to_string(), Value::Text(a.key_column.clone()));
                        am.insert("rank".to_string(), Value::Int(i64::from(a.rank)));
                        let props = a
                            .properties
                            .iter()
                            .map(|(k, v)| (k.clone(), Value::Text(v.clone())))
                            .collect();
                        am.insert("properties".to_string(), Value::Map(props));
                        Value::Map(am)
                    })
                    .collect();
                mm.insert("asserts".into(), Value::List(list));
            }
            map_list.push(Value::Map(mm));
        }
        m.insert("mappings".into(), Value::List(map_list));

        crate::knowledge::definitions::encode_sections(
            &mut m,
            &self.terms,
            &self.metrics,
            &self.dimensions,
            &self.rules,
            &self.constraints,
        );
        let endpoint = |e: &CrosswalkEndpoint| {
            let mut em = e.extra.base();
            em.insert("class".into(), Value::Text(e.class.clone()));
            em.insert("source".into(), Value::Text(e.source.clone()));
            em.insert("container".into(), Value::Text(e.container.clone()));
            em.insert("field".into(), Value::Text(e.field.clone()));
            Value::Map(em)
        };
        if !self.crosswalks.is_empty() {
            let crosswalks = self
                .crosswalks
                .iter()
                .map(|c| {
                    let mut cm = c.extra.base();
                    cm.insert("a".into(), endpoint(&c.a));
                    cm.insert("b".into(), endpoint(&c.b));
                    Value::Map(cm)
                })
                .collect();
            m.insert("crosswalks".into(), Value::List(crosswalks));
        }
        m
    }

    /// Decode an OntologyDef from a Knowledge Object's properties block.
    ///
    /// Reads exactly what is stored or refuses it by name: an absent (or null)
    /// optional key takes its documented default, and a key that is present
    /// with the wrong type or an out-of-range value is an `InvalidObject`
    /// error, never dropped, defaulted, truncated or saturated in silence. The
    /// one designed exception: a link or an assertion missing one of its
    /// fields is dropped whole, never half-applied.
    pub fn from_property_map(props: &PropertyMap) -> KResult<OntologyDef> {
        let def = Self::decode(props)?;
        def.validate()?;
        Ok(def)
    }

    /// The crosswalks section alone, read without touching any other key: a publication's
    /// adoption gate reads the previous head's crosswalks, and the rest of that head may hold
    /// fields only the migration's reader can open.
    pub(crate) fn decode_crosswalks(props: &PropertyMap) -> KResult<Vec<CrosswalkDef>> {
        let mut crosswalks = Vec::new();
        for (i, item) in opt_list(props, "crosswalks", "ontology")?
            .iter()
            .enumerate()
        {
            let cm = item_map(item, "crosswalks", i)?;
            let cw = format!("ontology crosswalk {i}");
            let endpoint = |key: &str| -> KResult<CrosswalkEndpoint> {
                let em = match cm.get(key) {
                    Some(Value::Map(e)) => e,
                    _ => return Err(diagnostic_at("ONT-CODEC-002", None, "crosswalks")),
                };
                Ok(CrosswalkEndpoint {
                    class: opt_text(em, "class", &cw)?.ok_or_else(|| {
                        KError::InvalidObject(format!("{cw} {key}: missing class"))
                    })?,
                    source: opt_text(em, "source", &cw)?.ok_or_else(|| {
                        KError::InvalidObject(format!("{cw} {key}: missing source"))
                    })?,
                    container: opt_text(em, "container", &cw)?.ok_or_else(|| {
                        KError::InvalidObject(format!("{cw} {key}: missing container"))
                    })?,
                    field: opt_text(em, "field", &cw)?.ok_or_else(|| {
                        KError::InvalidObject(format!("{cw} {key}: missing field"))
                    })?,
                    extra: Extra::unknown(em, CROSSWALK_ENDPOINT_KEYS),
                })
            };
            crosswalks.push(CrosswalkDef {
                a: endpoint("a")?,
                b: endpoint("b")?,
                extra: Extra::unknown(cm, CROSSWALK_KEYS),
            });
        }
        Ok(crosswalks)
    }

    /// Decode exactly what is stored, without checking that its parts agree (see [`Self::validate`]).
    pub fn decode(props: &PropertyMap) -> KResult<OntologyDef> {
        let namespace =
            opt_text(props, "namespace", "ontology")?.unwrap_or_else(|| DEFAULT_NAMESPACE.into());
        let version = opt_text(props, "version", "ontology")?.unwrap_or_else(|| "1.0".into());
        let schema_version = stored_schema_version(props, None)?;
        let origin = stored_origin(props)?;
        let origin_inferred = opt_bool(props, "origin_inferred", "ontology")?;

        let mut classes: BTreeMap<String, ClassDef> = BTreeMap::new();
        for (i, item) in opt_list(props, "classes", "ontology")?.iter().enumerate() {
            let cm = item_map(item, "classes", i)?;
            let name = opt_text(cm, "name", "ontology class")?
                .ok_or_else(|| KError::InvalidObject("ontology class missing name".into()))?;
            let what = format!("ontology class '{name}'");
            let parent = opt_text(cm, "parent", &what)?;
            let description = opt_text(cm, "description", &what)?;
            let properties = text_list(cm, "properties", &what)?;
            let domain = opt_nonempty_text(cm, "domain", &what)?;
            let classification = opt_nonempty_text(cm, "classification", &what)?;
            let sensitivity = opt_nonempty_text(cm, "sensitivity", &what)?;
            classes.insert(
                name.clone(),
                ClassDef {
                    name,
                    parent,
                    description,
                    properties,
                    domain,
                    classification,
                    sensitivity,
                    extra: Extra::unknown(cm, CLASS_KEYS),
                },
            );
        }

        let mut relationships: BTreeMap<RelKey, RelDef> = BTreeMap::new();
        for (i, item) in opt_list(props, "relationships", "ontology")?
            .iter()
            .enumerate()
        {
            let rm = item_map(item, "relationships", i)?;
            let name = opt_text(rm, "name", "ontology relationship")?.ok_or_else(|| {
                KError::InvalidObject("ontology relationship missing name".into())
            })?;
            let what = format!("ontology relationship '{name}'");
            let domain = opt_text(rm, "domain", &what)?;
            let range = opt_text(rm, "range", &what)?;
            let cardinality = match opt_text(rm, "cardinality", &what)? {
                None => None,
                Some(c) => Some(Cardinality::from_str(&c).ok_or_else(|| {
                    KError::InvalidObject(format!(
                        "{what} cardinality: expected one of 1:1, 1:N, N:1, N:M"
                    ))
                })?),
            };
            let max_count = opt_u32(rm, "max_count", &what)?;
            let dangling_policy = opt_dangling_policy(rm, &what)?;
            let rd = RelDef {
                name,
                domain,
                range,
                cardinality,
                max_count,
                dangling_policy,
                extra: Extra::unknown(rm, REL_KEYS),
            };
            match relationships.entry((rd.name.clone(), rd.domain.clone())) {
                std::collections::btree_map::Entry::Vacant(e) => {
                    e.insert(rd);
                }
                // an identical copy is the same definition; a different one is ambiguous
                std::collections::btree_map::Entry::Occupied(e) if *e.get() == rd => {}
                std::collections::btree_map::Entry::Occupied(_) => {
                    return Err(diagnostic_at("ONT-REL-002", None, "relationships"));
                }
            }
        }

        let mut property_defs: BTreeMap<String, PropertyDef> = BTreeMap::new();
        for (i, item) in opt_list(props, "property_defs", "ontology")?
            .iter()
            .enumerate()
        {
            let pm = item_map(item, "property_defs", i)?;
            let name = opt_text(pm, "name", "ontology property_def")?.ok_or_else(|| {
                KError::InvalidObject("ontology property_def missing name".into())
            })?;
            let what = format!("ontology property_def '{name}'");
            let value_type = opt_text(pm, "type", &what)?.unwrap_or_else(|| "Text".into());
            let required = opt_bool(pm, "required", &what)?.unwrap_or(false);
            // absent in ontologies stored before the field was encoded
            let nullable = opt_bool(pm, "nullable", &what)?.unwrap_or(false);
            let unit = opt_text(pm, "unit", &what)?;
            let currency = opt_text(pm, "currency", &what)?;
            let currency_property = opt_text(pm, "currency_property", &what)?;
            if currency.is_some() && currency_property.is_some() {
                return Err(KError::InvalidObject(format!(
                    "{what}: an amount has either a fixed currency or a currency_property, not both"
                )));
            }
            let decimal = match (
                opt_u32(pm, "precision", &what)?,
                opt_u32(pm, "scale", &what)?,
            ) {
                (None, None) => None,
                (Some(p), Some(sc)) if (1..=38).contains(&p) && sc <= p => Some((p, sc)),
                (Some(_), Some(_)) => {
                    return Err(KError::InvalidObject(format!(
                        "{what}: precision must be 1..=38 and scale at most the precision"
                    )))
                }
                _ => {
                    return Err(KError::InvalidObject(format!(
                        "{what}: a decimal needs both precision and scale"
                    )))
                }
            };
            let classification = opt_nonempty_text(pm, "classification", &what)?;
            let sensitivity = opt_nonempty_text(pm, "sensitivity", &what)?;
            property_defs.insert(
                name.clone(),
                PropertyDef {
                    name,
                    value_type,
                    required,
                    nullable,
                    unit,
                    currency,
                    currency_property,
                    decimal,
                    classification,
                    sensitivity,
                    extra: Extra::unknown(pm, PROP_KEYS),
                },
            );
        }

        let mut mappings: Vec<MappingEntry> = Vec::new();
        for (i, item) in opt_list(props, "mappings", "ontology")?.iter().enumerate() {
            let mm = item_map(item, "mappings", i)?;
            let what = format!("ontology mapping {i}");
            let required = |key: &str| -> KResult<String> {
                opt_text(mm, key, &what)?
                    .ok_or_else(|| KError::InvalidObject(format!("{what} missing {key}")))
            };
            let source = required("source")?;
            let physical_type = required("physical_type")?;
            let class = required("class")?;
            let what = format!("ontology mapping '{source}.{physical_type}'");
            let property_map = text_map(mm, "property_map", &what)?;
            let identity = text_list(mm, "identity", &what)?;
            let storage = opt_text(mm, "storage", &what)?.unwrap_or_default();
            if !storage.is_empty()
                && !matches!(storage.as_str(), "materialized" | "federated" | "cached")
            {
                return Err(KError::InvalidObject(format!(
                    "{what} storage must be materialized, federated or cached, not '{storage}'"
                )));
            }
            let ttl_secs = opt_u32(mm, "ttl_secs", &what)?.map(u64::from);
            let watermark = match opt_text(mm, "watermark", &what)? {
                Some(w) if w.trim().is_empty() => {
                    return Err(KError::InvalidObject(format!(
                        "{what} watermark must not be empty"
                    )));
                }
                other => other,
            };
            let allow_duplicates = opt_bool(mm, "allow_duplicates", &what)?.unwrap_or(false);
            let mut links = Vec::new();
            for (j, it) in opt_list(mm, "links", &what)?.iter().enumerate() {
                let lm = item_map(it, "links", j)?;
                let lw = format!("{what} link {j}");
                // a link with any field missing is dropped whole, never half-applied
                let fields = [
                    "name",
                    "column",
                    "target_source",
                    "target_type",
                    "target_column",
                ]
                .map(|k| opt_text(lm, k, &lw));
                let [name, column, target_source, target_type, target_column] = fields;
                if let (
                    Some(name),
                    Some(column),
                    Some(target_source),
                    Some(target_type),
                    Some(target_column),
                ) = (name?, column?, target_source?, target_type?, target_column?)
                {
                    let dangling_policy = opt_dangling_policy(lm, &lw)?;
                    links.push(LinkDef {
                        name,
                        column,
                        target_source,
                        target_type,
                        target_column,
                        dangling_policy,
                        extra: Extra::unknown(lm, LINK_KEYS),
                    });
                }
            }
            let mut asserts = Vec::new();
            for (j, it) in opt_list(mm, "asserts", &what)?.iter().enumerate() {
                let am = item_map(it, "asserts", j)?;
                let aw = format!("{what} assertion {j}");
                let properties = text_map(am, "properties", &aw)?;
                let rank = opt_u32(am, "rank", &aw)?.unwrap_or(AssertDef::DEFAULT_RANK);
                // like a link: an assertion missing its class or key column is dropped whole
                if let (Some(class), Some(key_column)) = (
                    opt_text(am, "class", &aw)?,
                    opt_text(am, "key_column", &aw)?,
                ) {
                    asserts.push(AssertDef {
                        class,
                        key_column,
                        properties,
                        rank,
                        extra: Extra::unknown(am, ASSERT_KEYS),
                    });
                }
            }
            let domain = opt_nonempty_text(mm, "domain", &what)?;
            let classification = opt_nonempty_text(mm, "classification", &what)?;
            let sensitivity = opt_nonempty_text(mm, "sensitivity", &what)?;
            let authority = opt_nonempty_text(mm, "authority", &what)?;
            mappings.push(MappingEntry {
                source,
                physical_type,
                class,
                property_map,
                identity,
                storage,
                ttl_secs,
                watermark,
                allow_duplicates,
                links,
                asserts,
                domain,
                classification,
                sensitivity,
                authority,
                extra: Extra::unknown(mm, MAPPING_KEYS),
            });
        }

        let crosswalks = Self::decode_crosswalks(props)?;

        let sections = crate::knowledge::definitions::decode_sections(props)?;
        let def = OntologyDef {
            terms: sections.terms,
            metrics: sections.metrics,
            dimensions: sections.dimensions,
            rules: sections.rules,
            constraints: sections.constraints,
            crosswalks,
            namespace,
            version,
            classes,
            relationships,
            property_defs,
            mappings,
            schema_version,
            origin,
            origin_inferred,
            extra: Extra::unknown(props, TOP_KEYS),
        };
        Ok(def)
    }

    /// Decode from a full Knowledge Object. Validates type_name == "Ontology".
    pub fn from_ko(ko: &KnowledgeObject) -> KResult<OntologyDef> {
        if ko.metadata.type_name != ONTOLOGY_TYPE {
            return Err(KError::InvalidObject(format!(
                "expected type_name '{}', got '{}'",
                ONTOLOGY_TYPE, ko.metadata.type_name
            )));
        }
        Self::from_property_map(&ko.properties)
    }

    /// Every finding about the terms, metrics, dimensions, rules and constraints, in a fixed order.
    pub fn diagnostics(&self) -> Vec<Diagnostic> {
        crate::knowledge::validate::diagnostics(self)
    }

    /// The result type of every metric that type-checks, by id.
    pub fn metric_types(&self) -> BTreeMap<String, crate::knowledge::metric::SemType> {
        crate::knowledge::metric_check::check(self).types
    }

    /// What each metric reads, down to properties, through every metric it refers to.
    pub fn lineage(&self, metric: &str) -> Option<crate::knowledge::metric::Lineage> {
        crate::knowledge::metric_check::lineage(self, metric)
    }

    /// The positions in `metrics` of every metric whose lineage reads a property `hit` accepts.
    pub fn metrics_reading<E>(
        &self,
        hit: impl FnMut(&str, &str) -> Result<bool, E>,
    ) -> Result<std::collections::BTreeSet<usize>, E> {
        crate::knowledge::metric_check::metrics_reading(self, hit)
    }

    /// Validate the ontology definition for internal consistency.
    pub fn validate(&self) -> KResult<()> {
        if self.namespace.trim().is_empty() {
            return Err(KError::InvalidObject(
                "ontology namespace must be non-empty".into(),
            ));
        }
        if self.classes.is_empty() {
            return Err(KError::InvalidObject(
                "ontology must define at least one class".into(),
            ));
        }

        // Every class referenced as a parent must exist.
        for (name, cd) in &self.classes {
            if let Some(ref parent) = cd.parent {
                if !self.classes.contains_key(parent) {
                    return Err(KError::InvalidObject(format!(
                        "ontology class '{}' has unknown parent '{}'",
                        name, parent
                    )));
                }
            }
        }

        // Crosswalks (PR 12): every endpoint names an existing class with every part non-empty,
        // no unordered duplicate pair, and the section requires schema_version 2 — an older
        // binary must never store a section it cannot read.
        if !self.crosswalks.is_empty() {
            if self.schema_version.unwrap_or(1) < 2 {
                return Err(KError::InvalidObject(
                    "an ontology with crosswalks must be stored at schema_version 2".into(),
                ));
            }
            let mut seen = std::collections::BTreeSet::new();
            for c in &self.crosswalks {
                for e in [&c.a, &c.b] {
                    if e.class.trim().is_empty()
                        || e.source.trim().is_empty()
                        || e.container.trim().is_empty()
                        || e.field.trim().is_empty()
                    {
                        return Err(KError::InvalidObject(
                            "a crosswalk endpoint must name a class, source, container and field"
                                .into(),
                        ));
                    }
                    if !self.classes.contains_key(&e.class) {
                        return Err(KError::InvalidObject(format!(
                            "crosswalk endpoint names unknown class '{}'",
                            e.class
                        )));
                    }
                }
                let key = {
                    let k = |e: &CrosswalkEndpoint| {
                        (e.source.clone(), e.container.clone(), e.field.clone())
                    };
                    let (a, b) = (k(&c.a), k(&c.b));
                    if a <= b {
                        (a, b)
                    } else {
                        (b, a)
                    }
                };
                if !seen.insert(key) {
                    return Err(KError::InvalidObject("duplicate crosswalk".into()));
                }
            }
        }

        // Inheritance must be a forest: walking up from any class must end.
        for name in self.classes.keys() {
            let mut seen = std::collections::BTreeSet::new();
            let mut cur = Some(name.as_str());
            while let Some(c) = cur {
                if !seen.insert(c) {
                    return Err(KError::InvalidObject(format!(
                        "ontology class '{}' has circular inheritance",
                        name
                    )));
                }
                cur = self.classes.get(c).and_then(|cd| cd.parent.as_deref());
            }
        }

        // A class may only declare properties the ontology defines.
        for (name, cd) in &self.classes {
            for p in &cd.properties {
                if !self.property_defs.contains_key(p) {
                    return Err(KError::InvalidObject(format!(
                        "ontology class '{}' declares unknown property '{}'",
                        name, p
                    )));
                }
            }
        }

        // Every relationship's domain and range must reference existing classes.
        for ((name, domain), rd) in &self.relationships {
            if *name != rd.name || *domain != rd.domain {
                return Err(KError::InvalidObject(format!(
                    "ontology relationship '{}' is keyed by another name or domain",
                    rd.name
                )));
            }
            if let Some(ref domain) = rd.domain {
                if !self.classes.contains_key(domain) {
                    return Err(KError::InvalidObject(format!(
                        "ontology relationship '{}' has unknown domain '{}'",
                        name, domain
                    )));
                }
            }
            if let Some(ref range) = rd.range {
                if !self.classes.contains_key(range) {
                    return Err(KError::InvalidObject(format!(
                        "ontology relationship '{}' has unknown range '{}'",
                        name, range
                    )));
                }
            }
        }

        // Every mapping must reference an existing class.
        for me in &self.mappings {
            if !self.classes.contains_key(&me.class) {
                return Err(KError::InvalidObject(format!(
                    "ontology mapping for '{}' references unknown class '{}'",
                    me.physical_type, me.class
                )));
            }
            if me.allow_duplicates && !me.identity.is_empty() {
                return Err(KError::InvalidObject(format!(
                    "ontology mapping for '{}' cannot set allow_duplicates with a declared identity key",
                    me.physical_type
                )));
            }
        }

        crate::knowledge::validate::refuse_errors(&self.diagnostics())
    }
}

/// The class a term means, when it means one, and the texts it is known by: its label, then its
/// aliases.
pub(crate) fn class_term(t: &TermDef) -> Option<(&str, impl Iterator<Item = &str>)> {
    match &t.refers_to {
        crate::knowledge::definitions::SemanticRef::Class(c) => Some((
            c.as_str(),
            std::iter::once(t.label.as_str()).chain(t.aliases.iter().map(|a| a.text.as_str())),
        )),
        _ => None,
    }
}

/// Every text a class term is known by that is not itself a class name, with the class and the
/// first term (in definition order) that means it. Validation refuses a text naming two classes,
/// so the first term's class is the class.
pub(crate) fn class_terms(def: &OntologyDef) -> HashMap<String, (String, String)> {
    let mut out = HashMap::new();
    for t in &def.terms {
        let Some((class, texts)) = class_term(t) else {
            continue;
        };
        for text in texts.filter(|x| !def.classes.contains_key(*x)) {
            out.entry(text.to_string())
                .or_insert_with(|| (class.to_string(), t.id.clone()));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// OntologyRegistry — in-memory, mirrors SchemaRegistry
// ---------------------------------------------------------------------------

/// Fast-lookup registry for ontology definitions.
#[derive(Clone, Debug)]
pub struct OntologyRegistry {
    def: OntologyDef,
    /// (source, physical_type) → index into def.mappings
    by_physical: HashMap<(String, String), usize>,
    /// physical_type → index of its FIRST mapping (first-wins, TDD-COMP-001)
    by_physical_type: HashMap<String, usize>,
    /// Audit counter: one increment per physical-type resolution. Pins O(1):
    /// K lookups must cost K probes, never a mapping-vector scan.
    /// Arc so the registry stays Clone (clones share the audit lineage).
    probes: Arc<AtomicU64>,
    /// The stored ontology version this registry was built from; None for one built from a bare
    /// definition.
    identity: Option<OntologyIdentity>,
    /// A term's label or alias → (class, term id).
    class_terms: HashMap<String, (String, String)>,
}

/// Which stored ontology version a registry was built from: what a query plan names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OntologyIdentity {
    pub koid: KOID,
    pub version: u64,
    /// The server-computed `MAJOR.MINOR.PATCH`, when the version was published with one.
    pub semantic_version: Option<String>,
}

impl OntologyIdentity {
    /// The stored ontology version `ko` is.
    pub fn of(ko: &KnowledgeObject) -> Self {
        OntologyIdentity {
            koid: ko.koid,
            version: ko.version,
            semantic_version: match ko.properties.get("semantic_version") {
                Some(Value::Text(t)) => Some(t.clone()),
                _ => None,
            },
        }
    }
}

/// A class a query named, and the term it was named through (None: by its own name).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClassName<'a> {
    pub class: &'a str,
    pub term: Option<&'a str>,
}

impl OntologyRegistry {
    /// Create an empty registry with no classes or mappings. Useful as a
    /// default when ontology is not configured.
    pub fn empty() -> Self {
        OntologyRegistry {
            def: OntologyDef {
                namespace: "empty".into(),
                version: "0".into(),
                classes: BTreeMap::new(),
                relationships: BTreeMap::new(),
                property_defs: BTreeMap::new(),
                mappings: Vec::new(),
                ..Default::default()
            },
            by_physical: HashMap::new(),
            by_physical_type: HashMap::new(),
            probes: Arc::new(AtomicU64::new(0)),
            identity: None,
            class_terms: HashMap::new(),
        }
    }

    /// The same registry, naming the stored version it was built from.
    pub fn with_identity(mut self, identity: OntologyIdentity) -> Self {
        self.identity = Some(identity);
        self
    }

    pub fn identity(&self) -> Option<&OntologyIdentity> {
        self.identity.as_ref()
    }

    /// The class `name` means: the class of that name, else the class a term names by that
    /// label or alias.
    pub fn resolve_class_name(&self, name: &str) -> Option<ClassName<'_>> {
        if let Some((class, _)) = self.def.classes.get_key_value(name) {
            return Some(ClassName { class, term: None });
        }
        let (class, term) = self.class_terms.get(name)?;
        Some(ClassName {
            class,
            term: Some(term),
        })
    }

    pub fn new(def: OntologyDef) -> Result<Self, String> {
        def.validate().map_err(|e| e.to_string())?;
        let mut by_physical = HashMap::new();
        let mut by_physical_type = HashMap::new();
        for (i, me) in def.mappings.iter().enumerate() {
            by_physical.insert((me.source.clone(), me.physical_type.clone()), i);
            by_physical_type
                .entry(me.physical_type.clone())
                .or_insert(i); // first mapping wins, matching the pre-index scan
        }
        Ok(OntologyRegistry {
            class_terms: class_terms(&def),
            def,
            by_physical,
            by_physical_type,
            probes: Arc::new(AtomicU64::new(0)),
            identity: None,
        })
    }

    /// Resolve a class by name.
    pub fn resolve_class(&self, name: &str) -> Option<&ClassDef> {
        self.def.classes.get(name)
    }

    /// Check if `a` is a (transitive) subclass of `b`.
    pub fn is_subclass_of(&self, a: &str, b: &str) -> bool {
        if a == b {
            return true;
        }
        let mut current = a;
        // Guard against cycles (shouldn't happen after validate, but be safe).
        let mut seen = std::collections::HashSet::new();
        seen.insert(current);
        while let Some(cd) = self.def.classes.get(current) {
            if let Some(ref parent) = cd.parent {
                if parent == b {
                    return true;
                }
                if !seen.insert(parent.as_str()) {
                    return false; // cycle detected
                }
                current = parent;
            } else {
                break;
            }
        }
        false
    }

    /// The property definitions that apply to `class_name`: those it declares
    /// plus its ancestors' (a subclass is-a its parents). A legacy ontology —
    /// no class declares any — keeps the old behavior: every property applies
    /// to every class.
    pub fn class_properties(&self, class_name: &str) -> Vec<&PropertyDef> {
        if self.def.classes.values().all(|c| c.properties.is_empty()) {
            return self.def.property_defs.values().collect();
        }
        let mut out: Vec<&PropertyDef> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        // validate() rejects cycles; the visited set keeps an unvalidated def finite
        let mut visited = std::collections::HashSet::new();
        let mut cur = Some(class_name);
        while let Some(c) = cur {
            if !visited.insert(c) {
                break;
            }
            let Some(cd) = self.def.classes.get(c) else {
                break;
            };
            for p in &cd.properties {
                if let Some(pd) = self.def.property_defs.get(p) {
                    if seen.insert(p.as_str()) {
                        out.push(pd);
                    }
                }
            }
            cur = cd.parent.as_deref();
        }
        out
    }

    /// Resolve a relationship by domain class and relationship name.
    /// Checks the exact domain class and its superclasses.
    pub fn resolve_relationship(&self, domain: &str, rel_name: &str) -> Option<&RelDef> {
        // the class itself, then each ancestor (validate rules out cycles; `seen` bounds the walk
        // for a registry built some other way), then the definition with no domain
        let mut seen = std::collections::HashSet::new();
        let mut cur = Some(domain);
        while let Some(c) = cur {
            if !seen.insert(c) {
                break;
            }
            if let Some(rd) = self.def.relationship(rel_name, Some(c)) {
                return Some(rd);
            }
            cur = self.def.classes.get(c).and_then(|cd| cd.parent.as_deref());
        }
        self.def.relationship(rel_name, None)
    }

    /// Map an external source+type to its ontology MappingEntry.
    pub fn map_external(&self, source: &str, physical_type: &str) -> Option<&MappingEntry> {
        let idx = self
            .by_physical
            .get(&(source.to_string(), physical_type.to_string()))?;
        self.def.mappings.get(*idx)
    }

    /// The FIRST mapping entry for a physical type name, regardless of source.
    /// TDD-COMP-001 (P4-M7): O(1) via the `by_physical_type` index — one hash
    /// probe per call, never a mapping-vector scan.
    pub fn mapping_for_physical(&self, physical_type: &str) -> Option<&MappingEntry> {
        self.probes.fetch_add(1, Ordering::Relaxed);
        let idx = self.by_physical_type.get(physical_type)?;
        self.def.mappings.get(*idx)
    }

    /// Find the ontology class for a physical type name, regardless of source.
    pub fn class_for_physical(&self, physical_type: &str) -> Option<&str> {
        self.mapping_for_physical(physical_type)
            .map(|me| me.class.as_str())
    }

    /// Total physical-type resolutions served (one probe each). The test pin
    /// for O(1) average resolution.
    pub fn resolution_probes(&self) -> u64 {
        self.probes.load(Ordering::Relaxed)
    }

    /// The mappings that apply to the given class, its superclasses
    /// (inherited) or its subclasses.
    pub fn mappings_for_class(&self, class: &str) -> Vec<&MappingEntry> {
        self.def
            .mappings
            .iter()
            .filter(|me| {
                me.class == class
                    || self.is_subclass_of(class, &me.class)  // query class IS_A mapping class (inherited up)
                    || self.is_subclass_of(&me.class, class) // mapping class IS_A query class (subclasses)
            })
            .collect()
    }

    /// Get all (source, physical_type) pairs that map to the given class,
    /// its superclasses (inherited), or its subclasses.
    pub fn physical_types_for_class(&self, class: &str) -> Vec<(String, String)> {
        self.mappings_for_class(class)
            .into_iter()
            .map(|me| (me.source.clone(), me.physical_type.clone()))
            .collect()
    }

    /// Access the underlying ontology definition.
    pub fn definition(&self) -> &OntologyDef {
        &self.def
    }

    /// Register (replace) from a KO. The KO must have type_name == "Ontology".
    pub fn register_from_ko(&mut self, ko: &KnowledgeObject) -> KResult<&OntologyDef> {
        let new_def = OntologyDef::from_ko(ko)?;
        *self = OntologyRegistry::new(new_def)
            .map_err(|e| KError::InvalidObject(format!("ontology reload failed: {}", e)))?
            .with_identity(OntologyIdentity::of(ko));
        Ok(&self.def)
    }
}

/// Discover an ontology from a set of Knowledge Objects.
///
/// Groups KOs by type_name, infers property names and value types, detects
/// relationships from RelationshipRefs, and generates an OntologyDef with
/// mappings for every non-system type.
///
/// Source is detected from KO tags (`source:postgres`, `source:neo4j`, etc.).
/// If no source tag is found, falls back to `"native"`.
///
/// Skip built-in types: "Ontology", "aikoql:*".
/// Idempotent: running multiple times (e.g. after adding more connectors)
/// produces a cumulative ontology including all types from all sources.
pub fn discover_ontology(kos: &[KnowledgeObject]) -> OntologyDef {
    discover_ontology_with(kos, &|_, _| false).0
}

/// [`discover_ontology`], reporting the system, ingestion and provenance properties it leaves
/// out (`knowledge::system_columns`, AIKOQL-005). `admit(object metadata, property)` re-admits a
/// reserved property the operator named; it sees the object's type and tenant, so a re-admission
/// can be confined to the tenant that owns it.
pub fn discover_ontology_with(
    kos: &[KnowledgeObject],
    admit: &dyn Fn(&Metadata, &str) -> bool,
) -> (
    OntologyDef,
    Vec<crate::knowledge::system_columns::ExcludedColumn>,
) {
    use crate::knowledge::system_columns::{importer_added, reserved, ExcludedColumn};
    use std::collections::{BTreeMap, BTreeSet};
    let mut excluded: BTreeSet<ExcludedColumn> = BTreeSet::new();

    let mut type_props: BTreeMap<String, (String, BTreeMap<String, String>)> = BTreeMap::new(); // type → (source, prop → value_type)
    let mut rel_pairs: BTreeSet<(String, String)> = BTreeSet::new(); // (source_type, rel_type)

    for ko in kos {
        if ko.metadata.type_name == ONTOLOGY_TYPE || ko.metadata.type_name.starts_with("aikoql:") {
            continue;
        }
        // Detect source from tags: "source:postgres", "source:neo4j", "source:mongodb", "source:sqlite"
        let source = ko
            .metadata
            .tags
            .iter()
            .find(|t| t.starts_with("source:"))
            .map(|t| t.trim_start_matches("source:").to_string())
            .unwrap_or_else(|| "native".to_string());

        let entry = &mut type_props
            .entry(ko.metadata.type_name.clone())
            .or_insert_with(|| (source, BTreeMap::new()))
            .1;
        let kind = ko
            .metadata
            .tags
            .iter()
            .find_map(|t| t.strip_prefix("source:"))
            .unwrap_or("native");
        // the prefix rule is about what a loader put into a source: a property the owner wrote
        // themselves is their data, whatever its name
        let imported = ko.metadata.tags.iter().any(|t| t == "imported");
        // the configured source the server imported it through, else (a CLI import) the kind
        let reported_source = ko
            .metadata
            .tags
            .iter()
            .find_map(|t| t.strip_prefix("src:"))
            .unwrap_or(kind);
        for (k, v) in &ko.properties {
            let left_out = importer_added(&ko.metadata.tags, k)
                .or_else(|| reserved(k, kind).filter(|_| imported && !admit(&ko.metadata, k)));
            if let Some(reason) = left_out {
                excluded.insert(ExcludedColumn {
                    source: reported_source.to_string(),
                    container: ko.metadata.type_name.clone(),
                    field: k.clone(),
                    reason,
                });
                continue;
            }
            let vt = match v {
                Value::Null => "Text",
                Value::Bool(_) => "Bool",
                Value::Int(_) => "Int",
                Value::Float(_) => "Float",
                Value::Text(_) => "Text",
                Value::Bytes(_) => "Text",
                Value::List(_) => "Json",
                Value::Map(_) => "Json",
            };
            entry.entry(k.clone()).or_insert(vt.to_string());
        }
        for rel in &ko.relationships {
            rel_pairs.insert((ko.metadata.type_name.clone(), rel.rel_type.clone()));
        }
    }

    // S-11 (POC-4): temporal relationships from the S-2 heuristic — a
    // superseded row with valid_to_asserted matches its successor by tenant
    // + case_id + kind, with the successor's valid_from == valid_to_asserted.
    // Type-level lift: retracts (old type → new type), supersedes (reverse).
    let mut retract_pairs: BTreeSet<(String, String)> = BTreeSet::new();
    for p in kos {
        if p.epistemic_status() != EpistemicStatus::Superseded {
            continue;
        }
        let Some(Value::Int(v_to)) = p.extensions.get(KnowledgeObject::EXT_VALID_TO_ASSERTED)
        else {
            continue;
        };
        let (Some(p_case), Some(p_kind)) = (p.properties.get("case_id"), p.properties.get("kind"))
        else {
            continue;
        };
        for s in kos {
            if s.metadata.tenant != p.metadata.tenant {
                continue;
            }
            let Some(Value::Int(v_from)) = s.extensions.get(KnowledgeObject::EXT_VALID_FROM) else {
                continue;
            };
            if v_from != v_to {
                continue;
            }
            if s.properties.get("case_id") != Some(p_case)
                || s.properties.get("kind") != Some(p_kind)
            {
                continue;
            }
            retract_pairs.insert((p.metadata.type_name.clone(), s.metadata.type_name.clone()));
        }
    }

    let mut classes: BTreeMap<String, ClassDef> = BTreeMap::new();
    let mut property_defs: BTreeMap<String, PropertyDef> = BTreeMap::new();
    let mut mappings: Vec<MappingEntry> = Vec::new();

    for (type_name, (source, props)) in &type_props {
        classes.insert(
            type_name.clone(),
            ClassDef {
                name: type_name.clone(),
                parent: None,
                description: Some(format!(
                    "Auto-discovered from {} (source: {})",
                    type_name, source
                )),
                properties: Vec::new(),
                ..Default::default()
            },
        );
        for (prop_name, vt) in props {
            property_defs
                .entry(prop_name.clone())
                .or_insert_with(|| PropertyDef {
                    name: prop_name.clone(),
                    value_type: vt.clone(),
                    required: false,
                    nullable: false,
                    ..Default::default()
                });
        }
        mappings.push(MappingEntry {
            source: source.clone(),
            physical_type: type_name.clone(),
            class: type_name.clone(),
            property_map: BTreeMap::new(),
            identity: Vec::new(),
            links: Vec::new(),
            asserts: Vec::new(),
            ..Default::default()
        });
    }

    // one definition per name and domain: each type that uses a name has it
    let mut relationships: BTreeMap<(String, Option<String>), RelDef> = BTreeMap::new();
    for (src_type, rel_name) in &rel_pairs {
        relationships
            .entry((rel_name.clone(), Some(src_type.clone())))
            .or_insert_with(|| RelDef {
                name: rel_name.clone(),
                domain: Some(src_type.clone()),
                range: None,
                cardinality: Some(Cardinality::OneToMany),
                max_count: None,
                ..Default::default()
            });
    }
    // S-11 (POC-4): the inferred temporal relationships join the explicit
    // RelationshipRef ones; the first range wins per (name, domain).
    for (old_type, new_type) in &retract_pairs {
        relationships
            .entry(("retracts".into(), Some(old_type.clone())))
            .or_insert_with(|| RelDef {
                name: "retracts".into(),
                domain: Some(old_type.clone()),
                range: Some(new_type.clone()),
                cardinality: Some(Cardinality::OneToMany),
                max_count: None,
                ..Default::default()
            });
        relationships
            .entry(("supersedes".into(), Some(new_type.clone())))
            .or_insert_with(|| RelDef {
                name: "supersedes".into(),
                domain: Some(new_type.clone()),
                range: Some(old_type.clone()),
                cardinality: Some(Cardinality::OneToMany),
                max_count: None,
                ..Default::default()
            });
    }

    (
        OntologyDef {
            namespace: "discovered".into(),
            version: "1.0".into(),
            classes,
            relationships,
            property_defs,
            mappings,
            ..Default::default()
        },
        excluded.into_iter().collect(),
    )
}

/// Rename physical properties to canonical ontology names per MappingEntry.
/// Tags the KO with `class:<class>`.
/// Pure function — no I/O, no side effects. Idempotent (rename only).
pub fn conform(ko: &mut KnowledgeObject, registry: &OntologyRegistry) {
    // TDD-COMP-001: indexed lookup — per-KO conformance is one hash probe.
    if let Some(me) = registry.mapping_for_physical(&ko.metadata.type_name) {
        // Tag with the ontology class.
        let tag = format!("class:{}", me.class);
        if !ko.metadata.tags.contains(&tag) {
            ko.metadata.tags.push(tag);
        }
        // Rename properties per the mapping.
        let mut renamed = PropertyMap::new();
        for (k, v) in std::mem::take(&mut ko.properties) {
            let new_key = me.property_map.get(&k).cloned().unwrap_or(k);
            renamed.insert(new_key, v);
        }
        ko.properties = renamed;
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imported_extension_namespace_remains_inert() {
        assert!(TOP_KEYS.iter().all(|key| !key.starts_with("x_")));
    }

    fn sample_ontology() -> OntologyDef {
        let mut classes = BTreeMap::new();
        classes.insert(
            "Person".into(),
            ClassDef {
                name: "Person".into(),
                parent: None,
                description: Some("A human being".into()),
                properties: Vec::new(),
                ..Default::default()
            },
        );
        classes.insert(
            "Employee".into(),
            ClassDef {
                name: "Employee".into(),
                parent: Some("Person".into()),
                description: Some("A person employed by a company".into()),
                properties: Vec::new(),
                ..Default::default()
            },
        );
        classes.insert(
            "Manager".into(),
            ClassDef {
                name: "Manager".into(),
                parent: Some("Employee".into()),
                description: Some("An employee who manages others".into()),
                properties: Vec::new(),
                ..Default::default()
            },
        );
        classes.insert(
            "Department".into(),
            ClassDef {
                name: "Department".into(),
                parent: None,
                description: Some("An organizational unit".into()),
                properties: Vec::new(),
                ..Default::default()
            },
        );

        let mut relationships = BTreeMap::new();
        relationships.insert(
            ("belongsTo".into(), Some("Employee".into())),
            RelDef {
                name: "belongsTo".into(),
                domain: Some("Employee".into()),
                range: Some("Department".into()),
                cardinality: Some(Cardinality::OneToMany),
                max_count: None,
                ..Default::default()
            },
        );

        let mut property_defs = BTreeMap::new();
        property_defs.insert(
            "id".into(),
            PropertyDef {
                name: "id".into(),
                value_type: "Text".into(),
                required: true,
                nullable: false,
                ..Default::default()
            },
        );
        property_defs.insert(
            "dept".into(),
            PropertyDef {
                name: "dept".into(),
                value_type: "Text".into(),
                required: false,
                nullable: false,
                ..Default::default()
            },
        );

        let mut property_map = BTreeMap::new();
        property_map.insert("employee_id".into(), "id".into());
        property_map.insert("department_id".into(), "dept".into());

        let mappings = vec![
            MappingEntry {
                source: "postgres".into(),
                physical_type: "employees".into(),
                class: "Employee".into(),
                property_map: property_map.clone(),
                identity: Vec::new(),
                links: Vec::new(),
                asserts: Vec::new(),
                ..Default::default()
            },
            MappingEntry {
                source: "mongodb".into(),
                physical_type: "employee".into(),
                class: "Employee".into(),
                property_map: property_map.clone(),
                identity: Vec::new(),
                links: Vec::new(),
                asserts: Vec::new(),
                ..Default::default()
            },
        ];

        OntologyDef {
            namespace: "enterprise".into(),
            version: "1.0".into(),
            classes,
            relationships,
            property_defs,
            mappings,
            ..Default::default()
        }
    }

    #[test]
    fn round_trip_through_property_map() {
        let def = sample_ontology();
        let props = def.to_property_map();
        let def2 = OntologyDef::from_property_map(&props).unwrap();
        assert_eq!(def, def2);
    }

    #[test]
    fn round_trip_through_ko() {
        let def = sample_ontology();
        let props = def.to_property_map();
        let ko = KnowledgeObject::new(
            KOID::ZERO,
            Metadata {
                type_name: ONTOLOGY_TYPE.into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
            SecurityDescriptor {
                owner: "system".into(),
                acl: vec![],
                classification: None,
            },
        );
        let mut ko = ko;
        ko.properties = props.clone();
        let def2 = OntologyDef::from_ko(&ko).unwrap();
        assert_eq!(def, def2);
    }

    #[test]
    fn max_count_round_trips_through_property_map() {
        // Prove max_count survives serialization round-trip.
        let mut classes = std::collections::BTreeMap::new();
        classes.insert(
            "A".into(),
            ClassDef {
                name: "A".into(),
                parent: None,
                description: None,
                properties: Vec::new(),
                ..Default::default()
            },
        );
        let mut relationships = std::collections::BTreeMap::new();
        relationships.insert(
            ("r".into(), None),
            RelDef {
                name: "r".into(),
                domain: None,
                range: None,
                cardinality: Some(Cardinality::ManyToMany),
                max_count: Some(5),
                ..Default::default()
            },
        );
        let def = OntologyDef {
            namespace: "test".into(),
            version: "1".into(),
            classes,
            relationships,
            property_defs: std::collections::BTreeMap::new(),
            mappings: vec![],
            ..Default::default()
        };
        let props = def.to_property_map();
        let def2 = OntologyDef::from_property_map(&props).unwrap();
        assert_eq!(def, def2);
    }

    #[test]
    fn rejects_wrong_type_name() {
        let def = sample_ontology();
        let props = def.to_property_map();
        let ko = KnowledgeObject::new(
            KOID::ZERO,
            Metadata {
                type_name: "NotOntology".into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
            SecurityDescriptor {
                owner: "system".into(),
                acl: vec![],
                classification: None,
            },
        );
        let mut ko = ko;
        ko.properties = props;
        assert!(OntologyDef::from_ko(&ko).is_err());
    }

    #[test]
    fn validate_rejects_unknown_parent() {
        let mut def = sample_ontology();
        def.classes.get_mut("Manager").unwrap().parent = Some("NonExistent".into());
        assert!(def.validate().is_err());
    }

    #[test]
    fn validate_rejects_unknown_relationship_domain() {
        let mut def = sample_ontology();
        // the key is the name and domain, so a new domain is a remove and a re-insert
        let mut rd = def
            .relationships
            .remove(&("belongsTo".into(), Some("Employee".into())))
            .unwrap();
        rd.domain = Some("NonExistent".into());
        def.insert_relationship(rd);
        assert!(def.validate().is_err());
    }

    #[test]
    fn validate_rejects_mapping_unknown_class() {
        let mut def = sample_ontology();
        def.mappings[0].class = "NonExistent".into();
        assert!(def.validate().is_err());
    }

    #[test]
    fn round_trip_through_binary_codec() {
        // Prove the ontology survives the binary codec — critical for persistence.
        let def = sample_ontology();
        let ko = KnowledgeObject::new(
            KOID::ZERO,
            Metadata {
                type_name: ONTOLOGY_TYPE.into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
            SecurityDescriptor {
                owner: "system".into(),
                acl: vec![],
                classification: None,
            },
        );
        let mut ko = ko;
        ko.properties = def.to_property_map();

        let buf = crate::knowledge::codec::encode_ko(&ko);
        let decoded = crate::knowledge::codec::decode_ko(&buf).unwrap();

        assert_eq!(decoded.metadata.type_name, ONTOLOGY_TYPE);
        let def2 = OntologyDef::from_ko(&decoded).unwrap();
        assert_eq!(def, def2);
    }

    // ------------------------------------------------------------------
    // OntologyRegistry tests
    // ------------------------------------------------------------------

    fn sample_registry() -> OntologyRegistry {
        OntologyRegistry::new(sample_ontology()).unwrap()
    }

    #[test]
    fn registry_resolve_class() {
        let r = sample_registry();
        assert!(r.resolve_class("Person").is_some());
        assert!(r.resolve_class("NonExistent").is_none());
    }

    #[test]
    fn registry_inheritance_chain() {
        let r = sample_registry();
        // Manager → Employee → Person
        assert!(r.is_subclass_of("Manager", "Employee"));
        assert!(r.is_subclass_of("Manager", "Person"));
        assert!(r.is_subclass_of("Employee", "Person"));
        assert!(!r.is_subclass_of("Person", "Manager"));
        assert!(!r.is_subclass_of("Department", "Person"));
    }

    #[test]
    fn registry_resolve_relationship() {
        let r = sample_registry();
        // belongsTo: domain=Employee, range=Department
        let rel = r.resolve_relationship("Employee", "belongsTo");
        assert!(rel.is_some());
        assert_eq!(rel.unwrap().range.as_deref(), Some("Department"));

        // Manager is subclass of Employee → should also resolve
        let rel = r.resolve_relationship("Manager", "belongsTo");
        assert!(rel.is_some());

        // Department is NOT a subclass of Employee
        assert!(r.resolve_relationship("Department", "belongsTo").is_none());
    }

    #[test]
    fn registry_map_external() {
        let r = sample_registry();
        let m = r.map_external("postgres", "employees");
        assert!(m.is_some());
        assert_eq!(m.unwrap().class, "Employee");

        let m = r.map_external("mongodb", "employee");
        assert!(m.is_some());
        assert_eq!(m.unwrap().class, "Employee");

        assert!(r.map_external("postgres", "nonexistent").is_none());
    }

    #[test]
    fn registry_physical_types_for_class() {
        let r = sample_registry();
        // Employee has 2 mappings (postgres, mongodb)
        let pts = r.physical_types_for_class("Employee");
        assert_eq!(pts.len(), 2);

        // Person has 0 direct mappings, but Employee extends Person → 2 inherited
        let pts = r.physical_types_for_class("Person");
        assert_eq!(pts.len(), 2);
    }

    #[test]
    fn conform_renames_properties() {
        let r = sample_registry();
        let mut ko = KnowledgeObject::new(
            KOID::ZERO,
            Metadata {
                type_name: "employees".into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
            SecurityDescriptor {
                owner: "system".into(),
                acl: vec![],
                classification: None,
            },
        );
        ko.properties
            .insert("employee_id".into(), Value::Text("E123".into()));
        ko.properties
            .insert("department_id".into(), Value::Text("D10".into()));
        ko.properties
            .insert("name".into(), Value::Text("Alice".into()));

        conform(&mut ko, &r);

        // employee_id → id, department_id → dept, name unchanged
        assert_eq!(
            ko.properties.get("id").and_then(|v| match v {
                Value::Text(s) => Some(s.as_str()),
                _ => None,
            }),
            Some("E123")
        );
        assert_eq!(
            ko.properties.get("dept").and_then(|v| match v {
                Value::Text(s) => Some(s.as_str()),
                _ => None,
            }),
            Some("D10")
        );
        assert_eq!(
            ko.properties.get("name").and_then(|v| match v {
                Value::Text(s) => Some(s.as_str()),
                _ => None,
            }),
            Some("Alice")
        );
        // Original keys are gone
        assert!(!ko.properties.contains_key("employee_id"));
        assert!(!ko.properties.contains_key("department_id"));
        // Class tag added
        assert!(ko.metadata.tags.contains(&"class:Employee".to_string()));
    }

    #[test]
    fn conform_untouched_for_unmapped_type() {
        let r = sample_registry();
        let mut ko = KnowledgeObject::new(
            KOID::ZERO,
            Metadata {
                type_name: "some_unknown_table".into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
            SecurityDescriptor {
                owner: "system".into(),
                acl: vec![],
                classification: None,
            },
        );
        ko.properties
            .insert("foo".into(), Value::Text("bar".into()));
        let orig = ko.properties.clone();

        conform(&mut ko, &r);
        assert_eq!(ko.properties, orig); // untouched
    }

    #[test]
    fn conform_idempotent() {
        let r = sample_registry();
        let mut ko = KnowledgeObject::new(
            KOID::ZERO,
            Metadata {
                type_name: "employees".into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
            SecurityDescriptor {
                owner: "system".into(),
                acl: vec![],
                classification: None,
            },
        );
        ko.properties
            .insert("employee_id".into(), Value::Text("E123".into()));

        conform(&mut ko, &r);
        let after_first = ko.properties.clone();
        let tags_after_first = ko.metadata.tags.clone();

        conform(&mut ko, &r);
        assert_eq!(ko.properties, after_first); // properties unchanged
        assert_eq!(ko.metadata.tags, tags_after_first); // tag not duplicated
    }

    // ------------------------------------------------------------------
    // Edge case tests — comprehensive QA
    // ------------------------------------------------------------------

    #[test]
    fn edge_empty_ontology_rejected_by_validate() {
        // Empty classes should be rejected by validate().
        let def = OntologyDef {
            namespace: "empty".into(),
            version: "0".into(),
            classes: BTreeMap::new(),
            relationships: BTreeMap::new(),
            property_defs: BTreeMap::new(),
            mappings: vec![],
            ..Default::default()
        };
        assert!(def.validate().is_err());
        let props = def.to_property_map();
        assert!(OntologyDef::from_property_map(&props).is_err());
    }

    #[test]
    fn edge_ontology_defaults_missing_fields() {
        // from_property_map should use defaults for missing optional fields.
        let mut classes: BTreeMap<String, ClassDef> = BTreeMap::new();
        classes.insert(
            "A".into(),
            ClassDef {
                name: "A".into(),
                parent: None,
                description: None,
                properties: Vec::new(),
                ..Default::default()
            },
        );
        let mut props = PropertyMap::new();
        props.insert("namespace".into(), Value::Text("test".into()));
        props.insert("version".into(), Value::Text("1".into()));
        props.insert(
            "classes".into(),
            Value::List(vec![Value::Map({
                let mut m = BTreeMap::new();
                m.insert("name".into(), Value::Text("A".into()));
                m
            })]),
        );
        // No relationships, property_defs, mappings — should default to empty.
        let def = OntologyDef::from_property_map(&props).unwrap();
        assert_eq!(def.classes.len(), 1);
        assert_eq!(def.relationships.len(), 0);
        assert_eq!(def.property_defs.len(), 0);
        assert_eq!(def.mappings.len(), 0);
    }

    #[test]
    fn edge_validate_rejects_empty_namespace() {
        let def = OntologyDef {
            namespace: "  ".into(),
            version: "1".into(),
            classes: {
                let mut m = BTreeMap::new();
                m.insert(
                    "A".into(),
                    ClassDef {
                        name: "A".into(),
                        parent: None,
                        description: None,
                        properties: Vec::new(),
                        ..Default::default()
                    },
                );
                m
            },
            relationships: BTreeMap::new(),
            property_defs: BTreeMap::new(),
            mappings: vec![],
            ..Default::default()
        };
        assert!(def.validate().is_err());
    }

    #[test]
    fn edge_validate_rejects_empty_classes() {
        let def = OntologyDef {
            namespace: "test".into(),
            version: "1".into(),
            classes: BTreeMap::new(),
            relationships: BTreeMap::new(),
            property_defs: BTreeMap::new(),
            mappings: vec![],
            ..Default::default()
        };
        assert!(def.validate().is_err());
    }

    #[test]
    fn edge_validate_rejects_unknown_relationship_range() {
        let mut def = sample_ontology();
        def.relationships
            .get_mut(&("belongsTo".into(), Some("Employee".into())))
            .unwrap()
            .range = Some("NonExistent".into());
        assert!(def.validate().is_err());
    }

    #[test]
    fn edge_validate_allows_wildcard_domain_and_range() {
        // Relationships with no domain/range should be allowed (wildcard).
        let mut classes = BTreeMap::new();
        classes.insert(
            "Thing".into(),
            ClassDef {
                name: "Thing".into(),
                parent: None,
                description: None,
                properties: Vec::new(),
                ..Default::default()
            },
        );
        let mut rels = BTreeMap::new();
        rels.insert(
            ("relatedTo".into(), None),
            RelDef {
                name: "relatedTo".into(),
                domain: None,
                range: None,
                cardinality: None,
                max_count: None,
                ..Default::default()
            },
        );
        let def = OntologyDef {
            namespace: "test".into(),
            version: "1".into(),
            classes,
            relationships: rels,
            property_defs: BTreeMap::new(),
            mappings: vec![],
            ..Default::default()
        };
        assert!(def.validate().is_ok());
    }

    #[test]
    fn edge_cardinality_all_variants() {
        assert_eq!(Cardinality::from_str("1:1"), Some(Cardinality::OneToOne));
        assert_eq!(Cardinality::from_str("1:N"), Some(Cardinality::OneToMany));
        assert_eq!(Cardinality::from_str("N:M"), Some(Cardinality::ManyToMany));
        assert_eq!(Cardinality::from_str("invalid"), None);
        assert_eq!(Cardinality::OneToOne.as_str(), "1:1");
        assert_eq!(Cardinality::OneToMany.as_str(), "1:N");
        assert_eq!(Cardinality::ManyToMany.as_str(), "N:M");
    }

    /// PR 11: a reference (many sources, one target each) is `N:1`, and it round-trips through
    /// the stored form.
    #[test]
    fn edge_cardinality_many_to_one_round_trips() {
        assert_eq!(Cardinality::from_str("N:1"), Some(Cardinality::ManyToOne));
        assert_eq!(Cardinality::ManyToOne.as_str(), "N:1");
        let mut def = OntologyDef {
            namespace: "t".into(),
            version: "1".into(),
            ..Default::default()
        };
        def.insert_relationship(RelDef {
            name: "placed_by".into(),
            domain: Some("Order".into()),
            range: Some("Customer".into()),
            cardinality: Some(Cardinality::ManyToOne),
            ..Default::default()
        });
        let back = OntologyDef::decode(&def.to_property_map()).expect("decodes");
        assert_eq!(back.relationships, def.relationships);
    }

    #[test]
    fn edge_class_for_physical_multiple_sources() {
        let r = sample_registry();
        // "employees" maps to Employee via postgres source.
        assert_eq!(r.class_for_physical("employees"), Some("Employee"));
        assert_eq!(r.class_for_physical("employee"), Some("Employee"));
        assert_eq!(r.class_for_physical("nonexistent"), None);
    }

    #[test]
    fn edge_is_subclass_of_self() {
        let r = sample_registry();
        assert!(r.is_subclass_of("Person", "Person"));
        assert!(r.is_subclass_of("Employee", "Employee"));
    }

    #[test]
    fn edge_deep_inheritance_multiple_levels() {
        let r = sample_registry();
        // Manager → Employee → Person (3 levels)
        // Person: Employee is subclass → 2 mappings inherited
        let pts = r.physical_types_for_class("Person");
        assert_eq!(pts.len(), 2);
        // Manager IS_A Employee → inherits Employee's 2 mappings
        let pts = r.physical_types_for_class("Manager");
        assert_eq!(pts.len(), 2);
        // Employee: exact match + subclasses (Manager has no additional mappings)
        let pts = r.physical_types_for_class("Employee");
        assert_eq!(pts.len(), 2);
    }

    #[test]
    fn edge_class_with_no_mappings() {
        let r = sample_registry();
        // Department has no mappings in the fixture.
        let pts = r.physical_types_for_class("Department");
        assert_eq!(pts.len(), 0);
        // But Department should still resolve.
        assert!(r.resolve_class("Department").is_some());
    }

    #[test]
    fn edge_registry_empty_always_returns_none() {
        let r = OntologyRegistry::empty();
        assert!(r.resolve_class("Anything").is_none());
        assert!(r.class_for_physical("anything").is_none());
        assert!(r.map_external("any", "thing").is_none());
        assert_eq!(r.physical_types_for_class("Anything").len(), 0);
        assert!(!r.is_subclass_of("A", "B"));
    }

    // ------------------------------------------------------------------
    // TDD-COMP-001 (P4-M7): physical-type index — O(1) resolution
    // ------------------------------------------------------------------

    #[test]
    fn comp001_physical_type_index_answers_in_one_probe() {
        // The probe counter pins O(1) average: each lookup costs exactly ONE
        // indexed probe, hit or miss, independent of the mapping count.
        let mut classes = BTreeMap::new();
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
        let mappings: Vec<MappingEntry> = (0..400)
            .map(|i| MappingEntry {
                source: "pg".into(),
                physical_type: format!("emp_{i}"),
                class: "C".into(),
                property_map: BTreeMap::new(),
                identity: Vec::new(),
                links: Vec::new(),
                asserts: Vec::new(),
                ..Default::default()
            })
            .collect();
        let r = OntologyRegistry::new(OntologyDef {
            namespace: "t".into(),
            version: "1".into(),
            classes,
            relationships: BTreeMap::new(),
            property_defs: BTreeMap::new(),
            mappings,
            ..Default::default()
        })
        .unwrap();

        for i in 0..400 {
            let me = r
                .mapping_for_physical(&format!("emp_{i}"))
                .expect("indexed hit");
            assert_eq!(me.class, "C");
        }
        for i in 0..400 {
            assert!(r.mapping_for_physical(&format!("nope_{i}")).is_none());
        }
        assert_eq!(
            r.resolution_probes(),
            800,
            "800 lookups = 800 probes — O(1) average, never a mapping scan"
        );

        assert_eq!(r.class_for_physical("emp_7"), Some("C"));
        assert_eq!(r.class_for_physical("nope_7"), None);
        assert_eq!(r.resolution_probes(), 802);
    }

    #[test]
    fn comp001_physical_type_index_first_mapping_wins() {
        // Duplicate physical_type across sources: the index keeps the FIRST
        // entry, matching the pre-index `.find()`/break-on-first semantics.
        let mut classes = BTreeMap::new();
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
        let r = OntologyRegistry::new(OntologyDef {
            namespace: "t".into(),
            version: "1".into(),
            classes,
            relationships: BTreeMap::new(),
            property_defs: BTreeMap::new(),
            mappings: vec![
                MappingEntry {
                    source: "pg".into(),
                    physical_type: "dup".into(),
                    class: "C".into(),
                    property_map: BTreeMap::new(),
                    identity: Vec::new(),
                    links: Vec::new(),
                    asserts: Vec::new(),
                    ..Default::default()
                },
                MappingEntry {
                    source: "mongo".into(),
                    physical_type: "dup".into(),
                    class: "C".into(),
                    property_map: BTreeMap::new(),
                    identity: Vec::new(),
                    links: Vec::new(),
                    asserts: Vec::new(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        })
        .unwrap();
        assert_eq!(r.mapping_for_physical("dup").unwrap().source, "pg");
        assert_eq!(r.class_for_physical("dup"), Some("C"));
    }

    #[test]
    fn edge_discover_ontology_empty_input() {
        let def = discover_ontology(&[]);
        assert_eq!(def.classes.len(), 0);
        assert_eq!(def.mappings.len(), 0);
        assert_eq!(def.relationships.len(), 0);
    }

    #[test]
    fn edge_discover_ontology_skips_builtin_types() {
        let mut kos = vec![];
        // Ontology type should be skipped.
        kos.push(KnowledgeObject::new(
            KOID::ZERO,
            Metadata {
                type_name: ONTOLOGY_TYPE.into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
            SecurityDescriptor {
                owner: "s".into(),
                acl: vec![],
                classification: None,
            },
        ));
        // aikoql:* types should be skipped.
        kos.push(KnowledgeObject::new(
            KOID::ZERO,
            Metadata {
                type_name: "aikoql:role".into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
            SecurityDescriptor {
                owner: "s".into(),
                acl: vec![],
                classification: None,
            },
        ));
        // Regular type should be included.
        let mut ko = KnowledgeObject::new(
            KOID::ZERO,
            Metadata {
                type_name: "Widget".into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
            SecurityDescriptor {
                owner: "s".into(),
                acl: vec![],
                classification: None,
            },
        );
        ko.properties
            .insert("color".into(), Value::Text("red".into()));
        kos.push(ko);

        let def = discover_ontology(&kos);
        assert_eq!(def.classes.len(), 1);
        assert!(def.classes.contains_key("Widget"));
    }

    #[test]
    fn edge_discover_ontology_detects_source_from_tags() {
        let mut kos = vec![];
        let mut ko1 = KnowledgeObject::new(
            KOID::ZERO,
            Metadata {
                type_name: "t1".into(),
                tenant: None,
                schema_version: 1,
                tags: vec!["source:postgres".into()],
            },
            SecurityDescriptor {
                owner: "s".into(),
                acl: vec![],
                classification: None,
            },
        );
        ko1.properties.insert("a".into(), Value::Text("x".into()));
        kos.push(ko1);

        let mut ko2 = KnowledgeObject::new(
            KOID::ZERO,
            Metadata {
                type_name: "t2".into(),
                tenant: None,
                schema_version: 1,
                tags: vec!["source:mongodb".into()],
            },
            SecurityDescriptor {
                owner: "s".into(),
                acl: vec![],
                classification: None,
            },
        );
        ko2.properties.insert("b".into(), Value::Int(42));
        kos.push(ko2);

        // No source tag — should fall back to "native".
        let mut ko3 = KnowledgeObject::new(
            KOID::ZERO,
            Metadata {
                type_name: "t3".into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
            SecurityDescriptor {
                owner: "s".into(),
                acl: vec![],
                classification: None,
            },
        );
        ko3.properties
            .insert("c".into(), Value::Float(std::f64::consts::PI));
        kos.push(ko3);

        let def = discover_ontology(&kos);
        assert_eq!(def.mappings.len(), 3);
        let pg = def
            .mappings
            .iter()
            .find(|m| m.physical_type == "t1")
            .unwrap();
        assert_eq!(pg.source, "postgres");
        let mongo = def
            .mappings
            .iter()
            .find(|m| m.physical_type == "t2")
            .unwrap();
        assert_eq!(mongo.source, "mongodb");
        let native = def
            .mappings
            .iter()
            .find(|m| m.physical_type == "t3")
            .unwrap();
        assert_eq!(native.source, "native");
    }

    #[test]
    fn edge_discover_ontology_infers_property_types() {
        let mut ko = KnowledgeObject::new(
            KOID::ZERO,
            Metadata {
                type_name: "Test".into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
            SecurityDescriptor {
                owner: "s".into(),
                acl: vec![],
                classification: None,
            },
        );
        ko.properties.insert("bool_prop".into(), Value::Bool(true));
        ko.properties.insert("int_prop".into(), Value::Int(42));
        ko.properties
            .insert("float_prop".into(), Value::Float(std::f64::consts::PI));
        ko.properties
            .insert("text_prop".into(), Value::Text("hello".into()));
        ko.properties.insert("null_prop".into(), Value::Null);
        ko.properties
            .insert("list_prop".into(), Value::List(vec![]));
        ko.properties
            .insert("map_prop".into(), Value::Map(BTreeMap::new()));

        let def = discover_ontology(&[ko]);
        let pd = &def.property_defs;
        assert_eq!(pd.get("bool_prop").unwrap().value_type, "Bool");
        assert_eq!(pd.get("int_prop").unwrap().value_type, "Int");
        assert_eq!(pd.get("float_prop").unwrap().value_type, "Float");
        assert_eq!(pd.get("text_prop").unwrap().value_type, "Text");
        assert_eq!(pd.get("null_prop").unwrap().value_type, "Text");
        assert_eq!(pd.get("list_prop").unwrap().value_type, "Json");
        assert_eq!(pd.get("map_prop").unwrap().value_type, "Json");
    }

    #[test]
    fn edge_discover_ontology_detects_relationships() {
        let mut ko = KnowledgeObject::new(
            KOID::ZERO,
            Metadata {
                type_name: "Employee".into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
            SecurityDescriptor {
                owner: "s".into(),
                acl: vec![],
                classification: None,
            },
        );
        ko.relationships.push(RelationshipRef {
            rel_type: "worksFor".into(),
            target: KOID::ZERO,
            direction: crate::knowledge::kom::Direction::Outbound,
        });
        ko.relationships.push(RelationshipRef {
            rel_type: "manages".into(),
            target: KOID::ZERO,
            direction: crate::knowledge::kom::Direction::Outbound,
        });
        ko.properties
            .insert("name".into(), Value::Text("Alice".into()));

        let def = discover_ontology(&[ko]);
        assert!(def.relationships_named("worksFor").next().is_some());
        assert!(def.relationships_named("manages").next().is_some());
        let works_for = def.relationships_named("worksFor").next().unwrap();
        assert_eq!(works_for.domain.as_deref(), Some("Employee"));
    }

    #[test]
    fn edge_discover_ontology_cumulative_across_sources() {
        // Simulate PG import then Neo4j import — should be cumulative.
        let mut ko_pg = KnowledgeObject::new(
            KOID::ZERO,
            Metadata {
                type_name: "pg_emp".into(),
                tenant: None,
                schema_version: 1,
                tags: vec!["source:postgres".into()],
            },
            SecurityDescriptor {
                owner: "s".into(),
                acl: vec![],
                classification: None,
            },
        );
        ko_pg
            .properties
            .insert("emp_id".into(), Value::Text("E1".into()));

        let mut ko_neo = KnowledgeObject::new(
            KOID::ZERO,
            Metadata {
                type_name: "neo_emp".into(),
                tenant: None,
                schema_version: 1,
                tags: vec!["source:neo4j".into()],
            },
            SecurityDescriptor {
                owner: "s".into(),
                acl: vec![],
                classification: None,
            },
        );
        ko_neo
            .properties
            .insert("employeeId".into(), Value::Text("N1".into()));
        ko_neo.relationships.push(RelationshipRef {
            rel_type: "WORKS_FOR".into(),
            target: KOID::ZERO,
            direction: crate::knowledge::kom::Direction::Outbound,
        });

        // First discovery (PG only)
        let def1 = discover_ontology(&[ko_pg.clone()]);
        assert_eq!(def1.classes.len(), 1);
        assert_eq!(def1.mappings[0].source, "postgres");

        // Second discovery (PG + Neo4j)
        let def2 = discover_ontology(&[ko_pg, ko_neo]);
        assert_eq!(def2.classes.len(), 2);
        assert_eq!(def2.relationships.len(), 1);
        let sources: Vec<&str> = def2.mappings.iter().map(|m| m.source.as_str()).collect();
        assert!(sources.contains(&"postgres"));
        assert!(sources.contains(&"neo4j"));
    }

    #[test]
    fn edge_conform_preserves_unmapped_properties() {
        let r = sample_registry();
        let mut ko = KnowledgeObject::new(
            KOID::ZERO,
            Metadata {
                type_name: "employees".into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
            SecurityDescriptor {
                owner: "s".into(),
                acl: vec![],
                classification: None,
            },
        );
        ko.properties
            .insert("employee_id".into(), Value::Text("E1".into()));
        ko.properties
            .insert("extra_field".into(), Value::Text("keep_me".into())); // no mapping
        ko.properties
            .insert("department_id".into(), Value::Text("D1".into()));

        conform(&mut ko, &r);

        // employee_id → id, department_id → dept, extra_field → extra_field (preserved)
        assert_eq!(ko.properties.get("id").and_then(text_val), Some("E1"));
        assert_eq!(ko.properties.get("dept").and_then(text_val), Some("D1"));
        assert_eq!(
            ko.properties.get("extra_field").and_then(text_val),
            Some("keep_me")
        );
    }

    #[test]
    fn edge_round_trip_all_cardinality_values() {
        let def = sample_ontology();
        let props = def.to_property_map();
        let def2 = OntologyDef::from_property_map(&props).unwrap();
        let rel = def2.relationships_named("belongsTo").next().unwrap();
        assert_eq!(rel.cardinality, Some(Cardinality::OneToMany));
    }

    #[test]
    fn edge_round_trip_optional_description_fields() {
        // ClassDef with and without description.
        let mut classes = BTreeMap::new();
        classes.insert(
            "A".into(),
            ClassDef {
                name: "A".into(),
                parent: None,
                description: Some("has desc".into()),
                properties: Vec::new(),
                ..Default::default()
            },
        );
        classes.insert(
            "B".into(),
            ClassDef {
                name: "B".into(),
                parent: Some("A".into()),
                description: None,
                properties: Vec::new(),
                ..Default::default()
            },
        );

        let def = OntologyDef {
            namespace: "t".into(),
            version: "1".into(),
            classes,
            relationships: BTreeMap::new(),
            property_defs: BTreeMap::new(),
            mappings: vec![],
            ..Default::default()
        };
        let props = def.to_property_map();
        let def2 = OntologyDef::from_property_map(&props).unwrap();
        assert_eq!(
            def2.classes.get("A").unwrap().description.as_deref(),
            Some("has desc")
        );
        assert_eq!(def2.classes.get("B").unwrap().description, None);
    }

    #[test]
    fn a_declared_identity_key_round_trips_and_old_ontologies_still_load() {
        let mut def = sample_ontology();
        assert!(!def.mappings.is_empty(), "the sample has a mapping");
        def.mappings[0].identity = vec!["visitor_id".into(), "tenant".into()];
        let props = def.to_property_map();
        let back = OntologyDef::from_property_map(&props).unwrap();
        assert_eq!(
            back.mappings[0].identity,
            ["visitor_id", "tenant"],
            "order is kept"
        );
        assert_eq!(back, def, "nothing else moved");
        // a mapping with no declared key writes no `identity` at all: stored ontologies are unchanged
        let mut plain = sample_ontology();
        plain.mappings[0].identity = Vec::new();
        let props = plain.to_property_map();
        if let Some(Value::List(ml)) = props.get("mappings") {
            for m in ml {
                if let Value::Map(mm) = m {
                    assert!(!mm.contains_key("identity"), "no empty identity written");
                }
            }
        }
        // ...and an ontology saved before this field existed parses with an empty key
        assert!(OntologyDef::from_property_map(&props).unwrap().mappings[0]
            .identity
            .is_empty());
        // a junk identity (not a list of text) is refused by name: dropping it would
        // silently change which rows are one object (strict decoder)
        let mut junk = def.to_property_map();
        if let Some(Value::List(ml)) = junk.get_mut("mappings") {
            if let Value::Map(mm) = &mut ml[0] {
                mm.insert("identity".into(), Value::Int(7));
            }
        }
        let err = OntologyDef::from_property_map(&junk).unwrap_err();
        assert!(format!("{err:?}").contains("identity"), "{err:?}");
    }

    #[test]
    fn a_mapping_storage_mode_defaults_materialized_and_round_trips() {
        let mut def = sample_ontology();
        assert!(!def.mappings.is_empty(), "the sample has a mapping");
        // empty means the materialized default, but is not stored as such
        assert_eq!(def.mappings[0].storage, "");
        assert_eq!(def.mappings[0].storage(), "materialized");
        // a declared mode round-trips and is surfaced through the accessor
        def.mappings[0].storage = "federated".into();
        let props = def.to_property_map();
        if let Some(Value::List(ml)) = props.get("mappings") {
            if let Value::Map(mm) = &ml[0] {
                assert_eq!(
                    mm.get("storage"),
                    Some(&Value::Text("federated".into())),
                    "a non-default storage is written"
                );
            }
        }
        let back = OntologyDef::from_property_map(&props).unwrap();
        assert_eq!(back.mappings[0].storage, "federated");
        assert_eq!(back.mappings[0].storage(), "federated");
        // an unknown mode is refused by name, never silently coerced
        let mut junk = def.to_property_map();
        if let Some(Value::List(ml)) = junk.get_mut("mappings") {
            if let Value::Map(mm) = &mut ml[0] {
                mm.insert("storage".into(), Value::Text("cloud".into()));
            }
        }
        let err = OntologyDef::from_property_map(&junk).unwrap_err();
        assert!(format!("{err:?}").contains("storage"), "{err:?}");
    }

    #[test]
    fn a_cached_ttl_and_watermark_round_trip_and_junk_is_refused() {
        let mut def = sample_ontology();
        assert!(!def.mappings.is_empty());
        // ttl/watermark are absent by default and not written when absent
        assert_eq!(def.mappings[0].ttl_secs, None);
        assert_eq!(def.mappings[0].watermark, None);
        def.mappings[0].storage = "cached".into();
        def.mappings[0].ttl_secs = Some(300);
        def.mappings[0].watermark = Some("inspection_date".into());
        assert_eq!(def.mappings[0].cached_ttl_secs(), Some(300));
        let props = def.to_property_map();
        if let Some(Value::List(ml)) = props.get("mappings") {
            if let Value::Map(mm) = &ml[0] {
                assert_eq!(mm.get("ttl_secs"), Some(&Value::Int(300)));
                assert_eq!(
                    mm.get("watermark"),
                    Some(&Value::Text("inspection_date".into()))
                );
            }
        }
        let mut back = OntologyDef::from_property_map(&props).unwrap();
        assert_eq!(back.mappings[0].ttl_secs, Some(300));
        assert_eq!(back.mappings[0].watermark, Some("inspection_date".into()));
        // a `materialized` mapping with a TTL declares no effective TTL (cache-only)
        back.mappings[0].storage = "materialized".into();
        assert_eq!(back.mappings[0].cached_ttl_secs(), None);

        // a negative TTL and an empty watermark are refused by name, never coerced
        for (key, val) in [
            ("ttl_secs", Value::Int(-1)),
            ("watermark", Value::Text(String::new())),
        ] {
            let mut junk = def.to_property_map();
            if let Some(Value::List(ml)) = junk.get_mut("mappings") {
                if let Value::Map(mm) = &mut ml[0] {
                    mm.insert(key.into(), val);
                }
            }
            let err = OntologyDef::from_property_map(&junk).unwrap_err();
            assert!(format!("{err:?}").contains(key), "{err:?}");
        }
    }

    #[test]
    fn allow_duplicates_round_trips_and_defaults_false() {
        let mut def = sample_ontology();
        assert!(!def.mappings.is_empty());
        assert!(!def.mappings[0].allow_duplicates, "default is false");
        // absent is not written
        let plain = def.to_property_map();
        if let Some(Value::List(ml)) = plain.get("mappings") {
            if let Value::Map(mm) = &ml[0] {
                assert!(!mm.contains_key("allow_duplicates"));
            }
        }
        def.mappings[0].allow_duplicates = true;
        let props = def.to_property_map();
        if let Some(Value::List(ml)) = props.get("mappings") {
            if let Value::Map(mm) = &ml[0] {
                assert_eq!(mm.get("allow_duplicates"), Some(&Value::Bool(true)));
            }
        }
        let back = OntologyDef::from_property_map(&props).unwrap();
        assert!(back.mappings[0].allow_duplicates);
        // a non-boolean is refused by name
        let mut junk = def.to_property_map();
        if let Some(Value::List(ml)) = junk.get_mut("mappings") {
            if let Value::Map(mm) = &mut ml[0] {
                mm.insert("allow_duplicates".into(), Value::Text("yes".into()));
            }
        }
        let err = OntologyDef::from_property_map(&junk).unwrap_err();
        assert!(format!("{err:?}").contains("allow_duplicates"), "{err:?}");
    }

    #[test]
    fn allow_duplicates_with_identity_is_rejected_by_validate() {
        let mut def = sample_ontology();
        def.mappings[0].allow_duplicates = true;
        def.mappings[0].identity = vec!["id".into()];
        let err = def.validate().expect_err("identity + allow_duplicates");
        assert!(err.to_string().contains("allow_duplicates"), "{err}");
        def.mappings[0].identity.clear();
        assert!(def.validate().is_ok(), "keyless allow_duplicates is valid");
    }

    #[test]
    fn policy_metadata_round_trips_and_omits_when_absent() {
        let mut def = sample_ontology();
        // absent fields are not encoded (byte-compat)
        let plain = def.to_property_map();
        if let Some(Value::List(cs)) = plain.get("classes") {
            if let Value::Map(cm) = &cs[0] {
                assert!(!cm.contains_key("domain"));
                assert!(!cm.contains_key("classification"));
                assert!(!cm.contains_key("sensitivity"));
            }
        }
        // set fields round-trip cleanly
        let cname = def.classes.keys().next().unwrap().clone();
        let cd = def.classes.get_mut(&cname).unwrap();
        cd.domain = Some("finance".into());
        cd.classification = Some("restricted".into());
        cd.sensitivity = Some("pii".into());
        let pname = def.property_defs.keys().next().unwrap().clone();
        let pd = def.property_defs.get_mut(&pname).unwrap();
        pd.classification = Some("internal".into());
        pd.sensitivity = Some("confidential".into());
        def.mappings[0].domain = Some("ledger".into());
        def.mappings[0].classification = Some("restricted".into());
        def.mappings[0].sensitivity = Some("pii".into());
        def.mappings[0].authority = Some("system_of_record".into());

        let encoded = def.to_property_map();
        let back = OntologyDef::from_property_map(&encoded).unwrap();
        assert_eq!(back.classes[&cname].domain.as_deref(), Some("finance"));
        assert_eq!(
            back.classes[&cname].classification.as_deref(),
            Some("restricted")
        );
        assert_eq!(back.classes[&cname].sensitivity.as_deref(), Some("pii"));
        assert_eq!(
            back.property_defs[&pname].classification.as_deref(),
            Some("internal")
        );
        assert_eq!(
            back.property_defs[&pname].sensitivity.as_deref(),
            Some("confidential")
        );
        assert_eq!(back.mappings[0].domain.as_deref(), Some("ledger"));
        assert_eq!(
            back.mappings[0].classification.as_deref(),
            Some("restricted")
        );
        assert_eq!(back.mappings[0].sensitivity.as_deref(), Some("pii"));
        assert_eq!(
            back.mappings[0].authority.as_deref(),
            Some("system_of_record")
        );

        // blank and non-string values are refused strictly
        let mut bad_empty = encoded.clone();
        if let Some(Value::List(ms)) = bad_empty.get_mut("mappings") {
            if let Value::Map(mm) = &mut ms[0] {
                mm.insert("classification".into(), Value::Text("  ".into()));
            }
        }
        assert!(OntologyDef::from_property_map(&bad_empty)
            .unwrap_err()
            .to_string()
            .contains("classification"));

        let mut bad_type = encoded;
        if let Some(Value::List(ms)) = bad_type.get_mut("mappings") {
            if let Value::Map(mm) = &mut ms[0] {
                mm.insert("sensitivity".into(), Value::Int(1));
            }
        }
        assert!(OntologyDef::from_property_map(&bad_type)
            .unwrap_err()
            .to_string()
            .contains("sensitivity"));

        let mut bad_ctrl = def.to_property_map();
        if let Some(Value::List(ms)) = bad_ctrl.get_mut("mappings") {
            if let Value::Map(mm) = &mut ms[0] {
                mm.insert("domain".into(), Value::Text("bad\ndomain".into()));
            }
        }
        assert!(OntologyDef::from_property_map(&bad_ctrl)
            .unwrap_err()
            .to_string()
            .contains("control"));

        let mut bad_len = def.to_property_map();
        if let Some(Value::List(ms)) = bad_len.get_mut("mappings") {
            if let Value::Map(mm) = &mut ms[0] {
                mm.insert("authority".into(), Value::Text("a".repeat(129)));
            }
        }
        assert!(OntologyDef::from_property_map(&bad_len)
            .unwrap_err()
            .to_string()
            .contains("128"));
    }

    #[test]
    fn a_declared_assertion_round_trips_and_old_ontologies_still_load() {
        let mut def = sample_ontology();
        def.mappings[0].asserts = vec![AssertDef {
            class: "Account".into(),
            key_column: "account_id".into(),
            properties: [("decision".to_string(), "status".to_string())].into(),
            rank: 20,
            ..Default::default()
        }];
        let back = OntologyDef::from_property_map(&def.to_property_map()).unwrap();
        assert_eq!(back.mappings[0].asserts, def.mappings[0].asserts);
        assert_eq!(back, def, "nothing else moved");
        // none declared: nothing written
        let props = sample_ontology().to_property_map();
        if let Some(Value::List(ml)) = props.get("mappings") {
            for m in ml {
                if let Value::Map(mm) = m {
                    assert!(!mm.contains_key("asserts"));
                }
            }
        }
        // a missing rank means the default; a half-written assertion is dropped
        let mut junk = def.to_property_map();
        if let Some(Value::List(ml)) = junk.get_mut("mappings") {
            if let Value::Map(mm) = &mut ml[0] {
                let bad: BTreeMap<String, Value> =
                    [("class".to_string(), Value::Text("A".into()))].into();
                let norank: BTreeMap<String, Value> = [
                    ("class".to_string(), Value::Text("A".into())),
                    ("key_column".to_string(), Value::Text("k".into())),
                ]
                .into();
                mm.insert(
                    "asserts".into(),
                    Value::List(vec![Value::Map(bad), Value::Map(norank)]),
                );
            }
        }
        let got = OntologyDef::from_property_map(&junk).unwrap().mappings[0]
            .asserts
            .clone();
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(
            (got[0].class.as_str(), got[0].rank),
            ("A", AssertDef::DEFAULT_RANK)
        );
        // an item that is not an assertion at all is refused by name, not skipped
        if let Some(Value::List(ml)) = junk.get_mut("mappings") {
            if let Value::Map(mm) = &mut ml[0] {
                if let Some(Value::List(items)) = mm.get_mut("asserts") {
                    items.push(Value::Int(3));
                }
            }
        }
        let err = OntologyDef::from_property_map(&junk).unwrap_err();
        assert!(format!("{err:?}").contains("asserts"), "{err:?}");
    }

    #[test]
    fn a_declared_link_round_trips_and_old_ontologies_still_load() {
        let mut def = sample_ontology();
        def.mappings[0].links = vec![LinkDef {
            name: "for_account".into(),
            column: "account_id".into(),
            target_source: "postgres".into(),
            target_type: "accounts".into(),
            target_column: "id".into(),
            ..Default::default()
        }];
        let back = OntologyDef::from_property_map(&def.to_property_map()).unwrap();
        assert_eq!(back.mappings[0].links, def.mappings[0].links);
        assert_eq!(back, def, "nothing else moved");
        // none declared: nothing written, so stored ontologies are unchanged
        let mut plain = sample_ontology();
        plain.mappings[0].links = Vec::new();
        let props = plain.to_property_map();
        if let Some(Value::List(ml)) = props.get("mappings") {
            for m in ml {
                if let Value::Map(mm) = m {
                    assert!(!mm.contains_key("links"));
                }
            }
        }
        assert!(OntologyDef::from_property_map(&props).unwrap().mappings[0]
            .links
            .is_empty());
        // a half-written link (a field missing) is dropped, never half-applied
        let mut junk = def.to_property_map();
        if let Some(Value::List(ml)) = junk.get_mut("mappings") {
            if let Value::Map(mm) = &mut ml[0] {
                mm.insert(
                    "links".into(),
                    Value::List(vec![Value::Map(
                        [("name".to_string(), Value::Text("x".into()))].into(),
                    )]),
                );
            }
        }
        assert!(OntologyDef::from_property_map(&junk).unwrap().mappings[0]
            .links
            .is_empty());
        // an item that is not a link at all is refused by name, not skipped
        if let Some(Value::List(ml)) = junk.get_mut("mappings") {
            if let Value::Map(mm) = &mut ml[0] {
                if let Some(Value::List(items)) = mm.get_mut("links") {
                    items.push(Value::Int(3));
                }
            }
        }
        let err = OntologyDef::from_property_map(&junk).unwrap_err();
        assert!(format!("{err:?}").contains("links"), "{err:?}");
    }

    #[test]
    fn edge_property_def_without_type_defaults_to_text() {
        let def = sample_ontology();
        let mut props = def.to_property_map();
        // Manually remove the "type" field from one property_def.
        if let Value::List(ref mut pl) = props.get_mut("property_defs").unwrap() {
            if let Value::Map(ref mut pm) = pl[0] {
                pm.remove("type");
            }
        }
        let def2 = OntologyDef::from_property_map(&props).unwrap();
        // Should default to "Text"
        let pd = def2.property_defs.values().next().unwrap();
        assert_eq!(pd.value_type, "Text");
    }

    #[test]
    fn edge_conform_empty_property_map_no_rename() {
        let r = OntologyRegistry::new(OntologyDef {
            namespace: "t".into(),
            version: "1".into(),
            classes: {
                let mut m = BTreeMap::new();
                m.insert(
                    "E".into(),
                    ClassDef {
                        name: "E".into(),
                        parent: None,
                        description: None,
                        properties: Vec::new(),
                        ..Default::default()
                    },
                );
                m
            },
            relationships: BTreeMap::new(),
            property_defs: BTreeMap::new(),
            mappings: vec![MappingEntry {
                source: "pg".into(),
                physical_type: "emp".into(),
                class: "E".into(),
                property_map: BTreeMap::new(),
                identity: Vec::new(),
                links: Vec::new(),
                asserts: Vec::new(),
                ..Default::default()
            }],
            ..Default::default()
        })
        .unwrap();

        let mut ko = KnowledgeObject::new(
            KOID::ZERO,
            Metadata {
                type_name: "emp".into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
            SecurityDescriptor {
                owner: "s".into(),
                acl: vec![],
                classification: None,
            },
        );
        ko.properties
            .insert("foo".into(), Value::Text("bar".into()));
        let orig = ko.properties.clone();

        conform(&mut ko, &r);
        // No rename — empty property_map. But class tag should still be added.
        assert_eq!(ko.properties, orig);
        assert!(ko.metadata.tags.contains(&"class:E".to_string()));
    }

    fn text_val(v: &Value) -> Option<&str> {
        match v {
            Value::Text(s) => Some(s.as_str()),
            _ => None,
        }
    }

    // POC-4 S-11: discovery derived relationships only from ko.relationships
    // (empty for the device-identity corpus), so the ontology reported
    // Relationships (0) and the supersession chain was inexpressible. The
    // S-2 instance heuristic (superseded row with valid_to_asserted matches
    // its successor by tenant + case_id + kind with valid_from ==
    // valid_to_asserted) must surface as type-level temporal relationships.
    #[test]
    fn s11_discover_infers_temporal_relationships() {
        let mut old = KnowledgeObject::new(
            KOID::ZERO,
            Metadata {
                type_name: "identity_link".into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
            SecurityDescriptor {
                owner: "system".into(),
                acl: vec![],
                classification: None,
            },
        );
        old.set_epistemic_status(EpistemicStatus::Superseded);
        old.extensions.insert(
            KnowledgeObject::EXT_VALID_TO_ASSERTED.into(),
            Value::Int(1699996400000),
        );
        old.properties
            .insert("case_id".into(), Value::Text("c-77".into()));
        old.properties
            .insert("kind".into(), Value::Text("link".into()));

        let mut succ = KnowledgeObject::new(
            KOID::ZERO,
            Metadata {
                type_name: "identity_link".into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
            SecurityDescriptor {
                owner: "system".into(),
                acl: vec![],
                classification: None,
            },
        );
        succ.extensions.insert(
            KnowledgeObject::EXT_VALID_FROM.into(),
            Value::Int(1699996400000),
        );
        succ.properties
            .insert("case_id".into(), Value::Text("c-77".into()));
        succ.properties
            .insert("kind".into(), Value::Text("link".into()));

        let def = discover_ontology(&[old, succ]);
        let retracts = def
            .relationships_named("retracts")
            .next()
            .expect("discovery must infer a retracts relationship");
        assert_eq!(retracts.domain.as_deref(), Some("identity_link"));
        assert_eq!(retracts.range.as_deref(), Some("identity_link"));
        let supersedes = def
            .relationships_named("supersedes")
            .next()
            .expect("discovery must infer a supersedes relationship");
        assert_eq!(supersedes.domain.as_deref(), Some("identity_link"));
        assert_eq!(supersedes.range.as_deref(), Some("identity_link"));
    }

    // ---- Studio hardening M4: ontology correctness ------------------------

    fn names(defs: Vec<&PropertyDef>) -> Vec<String> {
        let mut v: Vec<String> = defs.into_iter().map(|d| d.name.clone()).collect();
        v.sort();
        v
    }

    fn scoped() -> OntologyDef {
        let mut o = sample_ontology();
        o.property_defs.clear();
        for n in ["name", "salary", "budget"] {
            o.property_defs.insert(
                n.into(),
                PropertyDef {
                    name: n.into(),
                    value_type: "Text".into(),
                    required: false,
                    nullable: false,
                    ..Default::default()
                },
            );
        }
        o.classes.get_mut("Person").unwrap().properties = vec!["name".into()];
        o.classes.get_mut("Employee").unwrap().properties = vec!["salary".into()];
        o.classes.get_mut("Department").unwrap().properties = vec!["budget".into()];
        o
    }

    #[test]
    fn m4_class_properties_are_scoped_to_the_class_and_its_ancestors() {
        let reg = OntologyRegistry::new(scoped()).unwrap();
        assert_eq!(names(reg.class_properties("Person")), ["name"]);
        // Employee inherits Person's; Manager inherits both
        assert_eq!(names(reg.class_properties("Employee")), ["name", "salary"]);
        assert_eq!(names(reg.class_properties("Manager")), ["name", "salary"]);
        assert_eq!(names(reg.class_properties("Department")), ["budget"]);
    }

    #[test]
    fn m4_a_legacy_ontology_without_class_properties_still_returns_every_property() {
        let mut o = scoped();
        for c in o.classes.values_mut() {
            c.properties.clear();
        }
        let reg = OntologyRegistry::new(o).unwrap();
        assert_eq!(
            names(reg.class_properties("Person")),
            ["budget", "name", "salary"]
        );
    }

    #[test]
    fn m4_class_properties_round_trip_and_an_empty_list_is_not_emitted() {
        let o = scoped();
        let back = OntologyDef::from_property_map(&o.to_property_map()).unwrap();
        assert_eq!(
            back.classes["Employee"].properties,
            vec!["salary".to_string()]
        );
        assert_eq!(back, o);
        // byte-compat: a class with no declared properties encodes exactly as before
        let legacy = sample_ontology().to_property_map();
        let Value::List(classes) = &legacy["classes"] else {
            panic!()
        };
        for c in classes {
            let Value::Map(cm) = c else { panic!() };
            assert!(!cm.contains_key("properties"), "{cm:?}");
        }
    }

    #[test]
    fn m4_nullable_survives_encode_and_decode() {
        let mut o = scoped();
        o.property_defs.get_mut("name").unwrap().nullable = true;
        let back = OntologyDef::from_property_map(&o.to_property_map()).unwrap();
        assert!(back.property_defs["name"].nullable, "nullable was dropped");
        assert!(!back.property_defs["salary"].nullable);
        // an ontology stored before the field existed decodes as non-nullable
        let mut pm = o.to_property_map();
        if let Some(Value::List(pl)) = pm.get_mut("property_defs") {
            for p in pl {
                if let Value::Map(m) = p {
                    m.remove("nullable");
                }
            }
        }
        let legacy = OntologyDef::from_property_map(&pm).unwrap();
        assert!(!legacy.property_defs["name"].nullable);
    }

    #[test]
    fn m4_validate_rejects_circular_inheritance() {
        let mut o = sample_ontology();
        o.classes.get_mut("Person").unwrap().parent = Some("Manager".into());
        let err = o
            .validate()
            .expect_err("Person -> Manager -> Employee -> Person");
        assert!(err.to_string().contains("circular"), "{err}");
        let mut own = sample_ontology();
        own.classes.get_mut("Department").unwrap().parent = Some("Department".into());
        assert!(own
            .validate()
            .expect_err("self parent")
            .to_string()
            .contains("circular"));
    }

    #[test]
    fn m4_validate_rejects_a_class_declaring_an_unknown_property() {
        let mut o = scoped();
        o.classes.get_mut("Person").unwrap().properties = vec!["ghost".into()];
        let err = o.validate().expect_err("unknown property");
        assert!(err.to_string().contains("ghost"), "{err}");
    }

    #[test]
    fn p12_dangling_policy_round_trips_and_rejects_unknown_values() {
        let mut o = sample_ontology();
        let rel = RelDef {
            name: "in_dept".into(),
            domain: Some("Employee".into()),
            range: Some("Department".into()),
            cardinality: Some(Cardinality::ManyToOne),
            max_count: Some(1),
            dangling_policy: Some("reject".into()),
            extra: Default::default(),
        };
        o.insert_relationship(rel);
        o.mappings[0].links = vec![LinkDef {
            name: "in_dept".into(),
            column: "dept_id".into(),
            target_source: "postgres".into(),
            target_type: "departments".into(),
            target_column: "id".into(),
            dangling_policy: Some("defer".into()),
            extra: Default::default(),
        }];
        let props = o.to_property_map();
        let back = OntologyDef::from_property_map(&props).unwrap();
        assert_eq!(
            back.relationship("in_dept", Some("Employee"))
                .unwrap()
                .dangling_policy
                .as_deref(),
            Some("reject")
        );
        assert_eq!(
            back.mappings[0].links[0].dangling_policy.as_deref(),
            Some("defer")
        );

        let mut bad = o.to_property_map();
        if let Some(Value::List(rels)) = bad.get_mut("relationships") {
            if let Some(Value::Map(m)) = rels.iter_mut().find(|v| {
                matches!(v, Value::Map(mm) if mm.get("name") == Some(&Value::Text("in_dept".into())))
            }) {
                m.insert("dangling_policy".into(), Value::Text("explode".into()));
            }
        }
        assert!(OntologyDef::from_property_map(&bad).is_err());
    }

    #[test]
    fn p12_validation_emits_rel_006_007_008_009_and_map_007() {
        let mut o = sample_ontology();
        // ONT-REL-006: ManyToOne with max_count=2
        o.insert_relationship(RelDef {
            name: "bad_max".into(),
            domain: Some("Employee".into()),
            range: Some("Department".into()),
            cardinality: Some(Cardinality::ManyToOne),
            max_count: Some(2),
            dangling_policy: None,
            extra: Default::default(),
        });
        // ONT-REL-008: self-loop cycle
        o.insert_relationship(RelDef {
            name: "reports_to".into(),
            domain: Some("Employee".into()),
            range: Some("Employee".into()),
            cardinality: Some(Cardinality::ManyToOne),
            max_count: Some(1),
            dangling_policy: None,
            extra: Default::default(),
        });
        // ONT-REL-009: missing domain/range
        o.insert_relationship(RelDef {
            name: "unscoped_rel".into(),
            domain: None,
            range: None,
            cardinality: None,
            max_count: None,
            dangling_policy: None,
            extra: Default::default(),
        });
        // ONT-REL-007: duplicate link name on same mapping
        o.mappings[0].links = vec![
            LinkDef {
                name: "reports_to".into(),
                column: "mgr_id".into(),
                target_source: "postgres".into(),
                target_type: "employees".into(),
                target_column: "id".into(),
                dangling_policy: None,
                extra: Default::default(),
            },
            LinkDef {
                name: "reports_to".into(),
                column: "alt_mgr_id".into(),
                target_source: "postgres".into(),
                target_type: "employees".into(),
                target_column: "id".into(),
                dangling_policy: None,
                extra: Default::default(),
            },
        ];
        // ONT-MAP-007 (RG-P11-01): ttl_secs on non-cached mapping
        o.mappings[0].storage = "stored".into();
        o.mappings[0].ttl_secs = Some(60);

        let codes: Vec<&str> = o.diagnostics().iter().map(|d| d.code()).collect();
        for expected in [
            "ONT-REL-006",
            "ONT-REL-007",
            "ONT-REL-008",
            "ONT-REL-009",
            "ONT-MAP-007",
        ] {
            assert!(
                codes.contains(&expected),
                "missing {expected} in {codes:?}"
            );
        }
    }
}
