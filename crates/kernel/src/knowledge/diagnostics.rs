//! Stable ontology diagnostic codes (`ONT-<AREA>-<NNN>`).
//!
//! Every code lives in [`DIAGNOSTIC_CODES`], with its severity and a remediation. Codes are
//! append-only: a shipped code is never removed, renumbered or given a new meaning.
//!
//! A [`Diagnostic`] names its object by KOID and a schema section from [`SECTIONS`], and its text
//! comes only from the table. It has no field that can hold a stored value, so a diagnostic can be
//! logged or returned to any caller.
//!
//! This module is std-only and free of I/O (same policy as `kom`).

use crate::knowledge::kom::KOID;
use std::fmt;

/// How serious a diagnostic is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    /// Informational: something was inferred or adjusted, nothing was refused.
    Info,
    /// The operation went ahead, but the result may not be what the caller meant.
    Warning,
    /// The operation was refused.
    Error,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Severity::Info => "info",
            Severity::Warning => "warning",
            Severity::Error => "error",
        }
    }
}

/// The areas a code may belong to.
pub const AREAS: &[&str] = &[
    "CODEC", "MIGRATE", "STRUCT", "TYPE", "GRAPH", "MAP", "REL", "METRIC", "GOV", "SEC", "COMPAT",
];

/// The schema sections a diagnostic may point at: top-level keys of a stored ontology, or `record`
/// for a whole proposal, evidence or discovery run record.
pub const SECTIONS: &[&str] = &[
    "record",
    "schema_version",
    "semantic_version",
    "namespace",
    "version",
    "origin",
    "classes",
    "relationships",
    "property_defs",
    "mappings",
    "terms",
    "metrics",
    "dimensions",
    "rules",
    "constraints",
];

/// One row of the code table.
#[derive(Debug)]
pub struct DiagnosticCode {
    pub code: &'static str,
    pub area: &'static str,
    pub severity: Severity,
    pub summary: &'static str,
    pub remediation: &'static str,
}

/// Every ontology diagnostic code. Append only.
pub const DIAGNOSTIC_CODES: &[DiagnosticCode] = &[
    DiagnosticCode {
        code: "ONT-CODEC-001",
        area: "CODEC",
        severity: Severity::Error,
        summary: "it uses a newer schema version than this server can write",
        remediation: "upgrade the server before changing it; reading it still works",
    },
    DiagnosticCode {
        code: "ONT-CODEC-002",
        area: "CODEC",
        severity: Severity::Error,
        summary: "the schema version is not a positive integer",
        remediation: "set schema_version to a positive integer, or leave it out to mean version 1",
    },
    DiagnosticCode {
        code: "ONT-MIGRATE-001",
        area: "MIGRATE",
        severity: Severity::Info,
        summary: "the origin was inferred from a legacy marker and stays marked as inferred",
        remediation: "save the ontology through the operation that owns it to record its origin",
    },
    DiagnosticCode {
        code: "ONT-REL-001",
        area: "REL",
        severity: Severity::Error,
        summary: "one relationship name is used on two domains, which older servers misread",
        remediation: "give each domain's relationship its own name until every server reads both",
    },
    DiagnosticCode {
        code: "ONT-REL-002",
        area: "REL",
        severity: Severity::Error,
        summary: "two relationships share a name and domain but differ",
        remediation: "keep one definition per name and domain, or rename one of them",
    },
    DiagnosticCode {
        code: "ONT-REL-003",
        area: "REL",
        severity: Severity::Warning,
        summary: "a discovered relationship was not added because its name already connects other classes",
        remediation: "rename one of them in the published ontology, or publish the link under another name",
    },
    DiagnosticCode {
        code: "ONT-GOV-001",
        area: "GOV",
        severity: Severity::Warning,
        summary: "the proposal comes from an experimental extractor that has not been evaluated",
        remediation: "review it by hand before using it; it is not evidence on its own",
    },
    DiagnosticCode {
        code: "ONT-GOV-002",
        area: "GOV",
        severity: Severity::Error,
        summary: "a discovery run holds more proposals than one run may record",
        remediation: "discover fewer sources in one run",
    },
    DiagnosticCode {
        code: "ONT-GOV-003",
        area: "GOV",
        severity: Severity::Warning,
        summary: "more merge suggestions than one preview or run keeps; the best by score are kept",
        remediation: "discover fewer sources together to see the rest",
    },
    DiagnosticCode {
        code: "ONT-SEC-001",
        area: "SEC",
        severity: Severity::Error,
        summary: "proposal, evidence and discovery run records are written only by discovery",
        remediation: "record a discovery run instead of writing these records or their edges",
    },
    DiagnosticCode {
        code: "ONT-STRUCT-001",
        area: "STRUCT",
        severity: Severity::Error,
        summary: "a proposal, evidence or discovery run record does not decode",
        remediation: "write these records through discovery, which builds them whole",
    },
    DiagnosticCode {
        code: "ONT-STRUCT-002",
        area: "STRUCT",
        severity: Severity::Error,
        summary: "a proposal, evidence or discovery run record is not stored under its content id",
        remediation: "store each record under the id its content names, as discovery does",
    },
    DiagnosticCode {
        code: "ONT-STRUCT-003",
        area: "STRUCT",
        severity: Severity::Error,
        summary: "a term, metric, dimension, rule or constraint does not decode",
        remediation: "write each item with the keys and value kinds its section documents, and no others",
    },
    DiagnosticCode {
        code: "ONT-STRUCT-004",
        area: "STRUCT",
        severity: Severity::Error,
        summary: "a metric expression is nested too deeply or has too many nodes",
        remediation: "split it into smaller metrics that refer to each other",
    },
    DiagnosticCode {
        code: "ONT-STRUCT-005",
        area: "STRUCT",
        severity: Severity::Error,
        summary: "an id is not a letter followed by up to 127 letters, digits, '_', '.', ':' or '-'",
        remediation: "rename the item with an id of that form",
    },
    DiagnosticCode {
        code: "ONT-STRUCT-006",
        area: "STRUCT",
        severity: Severity::Error,
        summary: "two items of one section share an id",
        remediation: "give each item of the section its own id",
    },
    DiagnosticCode {
        code: "ONT-STRUCT-007",
        area: "STRUCT",
        severity: Severity::Error,
        summary: "an item refers to a class, property, relationship, metric, dimension or constraint the ontology does not define",
        remediation: "define what it refers to, or correct the reference",
    },
    DiagnosticCode {
        code: "ONT-STRUCT-008",
        area: "STRUCT",
        severity: Severity::Error,
        summary: "a name, label, statement, alias or list that must not be empty is empty",
        remediation: "fill it in",
    },
    DiagnosticCode {
        code: "ONT-STRUCT-009",
        area: "STRUCT",
        severity: Severity::Error,
        summary: "a term's label or alias names a different class than the class of that name, or than another term with the same text",
        remediation: "give the term a text no other class or class term uses",
    },
    DiagnosticCode {
        code: "ONT-STRUCT-010",
        area: "STRUCT",
        severity: Severity::Warning,
        summary: "a term's text means something else in another term of its domain and locale (case and spacing aside), or the term prefers two aliases in one locale",
        remediation: "give each meaning its own text, scope the terms to different domains or locales, or prefer one alias per locale",
    },
    DiagnosticCode {
        code: "ONT-STRUCT-011",
        area: "STRUCT",
        severity: Severity::Error,
        summary: "a property's currency_property is not a Text property its class lists, the property is not a number, or it also has a fixed currency",
        remediation: "point currency_property at a Text property of the same class holding each row's ISO 4217 code, on a numeric amount without a fixed currency",
    },
    DiagnosticCode {
        code: "ONT-METRIC-001",
        area: "METRIC",
        severity: Severity::Error,
        summary: "a metric does not declare its aggregation class or what it returns when nothing contributes",
        remediation: "set aggregation and on_empty",
    },
    DiagnosticCode {
        code: "ONT-TYPE-001",
        area: "TYPE",
        severity: Severity::Error,
        summary: "an operand's kind does not fit its operator, aggregate or function",
        remediation: "use operands of a kind the operation takes, or cast one explicitly",
    },
    DiagnosticCode {
        code: "ONT-TYPE-002",
        area: "TYPE",
        severity: Severity::Error,
        summary: "values in two units are combined, or a metric's declared unit is not the unit it gives",
        remediation: "convert to one unit first, or declare the unit the expression gives",
    },
    DiagnosticCode {
        code: "ONT-TYPE-003",
        area: "TYPE",
        severity: Severity::Error,
        summary: "amounts in two currencies are combined without a conversion",
        remediation: "convert one with convert_currency first",
    },
    DiagnosticCode {
        code: "ONT-TYPE-004",
        area: "TYPE",
        severity: Severity::Error,
        summary: "a float meets another numeric kind without an explicit cast",
        remediation: "cast one side so both are the same kind",
    },
    DiagnosticCode {
        code: "ONT-TYPE-005",
        area: "TYPE",
        severity: Severity::Error,
        summary: "a decimal's precision or scale is out of range, a product needs more than 38 decimal places, or an integer literal is beyond 2^53 either way",
        remediation: "use a precision of 1 to 38 and a scale at most the precision; write a larger integer as a decimal",
    },
    DiagnosticCode {
        code: "ONT-TYPE-006",
        area: "TYPE",
        severity: Severity::Error,
        summary: "a function is not one of cast, time_bucket and convert_currency, or its arguments do not fit it",
        remediation: "call an approved function with the arguments it takes",
    },
    DiagnosticCode {
        code: "ONT-TYPE-007",
        area: "TYPE",
        severity: Severity::Error,
        summary: "a currency conversion has no amount with a currency, no ISO 4217 target code or no declared rate table",
        remediation: "convert an amount with a currency, to a three-letter code, through a class with from_currency, to_currency and rate",
    },
    DiagnosticCode {
        code: "ONT-TYPE-008",
        area: "TYPE",
        severity: Severity::Error,
        summary: "a time bucket or a metric's time property is not a timestamp, the grain is unknown or the time zone is missing or malformed",
        remediation: "bucket a timestamp by hour, day, week, month, quarter or year, and declare the metric's time property and time zone",
    },
    DiagnosticCode {
        code: "ONT-TYPE-009",
        area: "TYPE",
        severity: Severity::Error,
        summary: "a condition or filter is not a boolean",
        remediation: "compare values to get a boolean",
    },
    DiagnosticCode {
        code: "ONT-TYPE-010",
        area: "TYPE",
        severity: Severity::Error,
        summary: "an aggregate is nested in another or in a filter, or a row value escapes every aggregate",
        remediation: "aggregate each row value once, and filter rows without aggregates",
    },
    DiagnosticCode {
        code: "ONT-TYPE-011",
        area: "TYPE",
        severity: Severity::Error,
        summary: "a metric that is not a number returns zero when nothing contributes",
        remediation: "set on_empty to null for a text, boolean, date or timestamp metric",
    },
    DiagnosticCode {
        code: "ONT-TYPE-012",
        area: "TYPE",
        severity: Severity::Error,
        summary: "an amount whose currency varies by row is summed, averaged, ranged, compared or combined with another currency before a conversion",
        remediation: "convert_currency each row first, then aggregate",
    },
    DiagnosticCode {
        code: "ONT-METRIC-002",
        area: "METRIC",
        severity: Severity::Warning,
        summary: "a metric divides by a literal zero, which always gives null",
        remediation: "divide by something that can be non-zero",
    },
    DiagnosticCode {
        code: "ONT-GRAPH-001",
        area: "GRAPH",
        severity: Severity::Error,
        summary: "a metric refers to itself through other metrics, or to a metric that does",
        remediation: "break the cycle so every metric rests on properties",
    },
    DiagnosticCode {
        code: "ONT-GRAPH-003",
        area: "GRAPH",
        severity: Severity::Error,
        summary: "a derived metric nests more than 64 metrics deep, or expands to more than 256 parts counting each use",
        remediation: "flatten the metric: refer to fewer metrics, or to each shared part fewer times",
    },
    DiagnosticCode {
        code: "ONT-GRAPH-002",
        area: "GRAPH",
        severity: Severity::Error,
        summary: "a dimension hierarchy repeats a level, names a parent level it does not have, or loops",
        remediation: "give each level one name and a parent that rolls up to a top level",
    },
    DiagnosticCode {
        code: "ONT-METRIC-003",
        area: "METRIC",
        severity: Severity::Error,
        summary: "a metric's grain is empty, or names a metric, a relationship or a dimension the metric is not sliced by",
        remediation: "make the grain the classes, properties or listed dimensions one value is about",
    },
    DiagnosticCode {
        code: "ONT-METRIC-004",
        area: "METRIC",
        severity: Severity::Error,
        summary: "a non-additive or derived metric is summed or averaged again",
        remediation: "aggregate the rows it is built from instead, or take its minimum or maximum",
    },
    DiagnosticCode {
        code: "ONT-METRIC-005",
        area: "METRIC",
        severity: Severity::Error,
        summary: "a semi-additive metric is summed across a dimension it cannot sum over, or cannot be sliced by it",
        remediation: "keep that dimension in the grain and in the metric's dimensions",
    },
    DiagnosticCode {
        code: "ONT-METRIC-006",
        area: "METRIC",
        severity: Severity::Error,
        summary: "a metric's aggregation class does not match its expression",
        remediation: "declare additive only for sums and counts, and derived only for expressions over metrics",
    },
    DiagnosticCode {
        code: "ONT-METRIC-007",
        area: "METRIC",
        severity: Severity::Error,
        summary: "a derived metric combines metrics of different grains",
        remediation: "combine metrics about the same thing, or restate one at the other's grain",
    },
    DiagnosticCode {
        code: "ONT-METRIC-008",
        area: "METRIC",
        severity: Severity::Error,
        summary: "a semi-additive metric over time has no time, or its entity is not a property of the one class in its grain",
        remediation: "declare the metric's time, one class in its grain, and an entity property of that class",
    },
    DiagnosticCode {
        code: "ONT-MAP-001",
        area: "MAP",
        severity: Severity::Error,
        summary: "a mapping names a container its source's recorded schema does not have",
        remediation: "map a container the source has, or discover the source again if it was added since",
    },
    DiagnosticCode {
        code: "ONT-MAP-002",
        area: "MAP",
        severity: Severity::Error,
        summary: "a mapping names a column its container does not have in the recorded schema",
        remediation: "name a column the container has, or discover the source again if it was added since",
    },
    DiagnosticCode {
        code: "ONT-MAP-004",
        area: "MAP",
        severity: Severity::Error,
        summary: "two mappings of one class read one physical type differently",
        remediation: "map the physical type to the class once, or make its mappings equal apart from their source",
    },
    DiagnosticCode {
        code: "ONT-MAP-005",
        area: "MAP",
        severity: Severity::Error,
        summary: "a mapped column's type cannot hold every value of its property's type exactly",
        remediation: "map a column of the property's type, or give the property the column's type",
    },
    DiagnosticCode {
        code: "ONT-MAP-006",
        area: "MAP",
        severity: Severity::Warning,
        summary: "a mapped column's recorded type does not say whether it holds its property's type",
        remediation: "check the column's values, or give the column a single declared type in its source",
    },
    DiagnosticCode {
        code: "ONT-MAP-003",
        area: "MAP",
        severity: Severity::Warning,
        summary: "a mapping could not be checked: its source's schema is not recorded or was cut short",
        remediation: "configure and discover the source in this scope so its mappings can be checked",
    },
    DiagnosticCode {
        code: "ONT-REL-004",
        area: "REL",
        severity: Severity::Error,
        summary: "a link names a target container or column its source's recorded schema does not have",
        remediation: "link to a container and column the target source has",
    },
    DiagnosticCode {
        code: "ONT-REL-005",
        area: "REL",
        severity: Severity::Warning,
        summary: "a one-to-one or many-to-one link's target column is not unique, so one row may link to several",
        remediation: "link by a unique column of the target, or declare the relationship one-to-many",
    },
    DiagnosticCode {
        code: "ONT-REL-006",
        area: "REL",
        severity: Severity::Error,
        summary: "the relationship cardinality contradicts max_count",
        remediation: "set max_count to a positive integer consistent with the cardinality (1 for 1:1 or N:1)",
    },
    DiagnosticCode {
        code: "ONT-REL-007",
        area: "REL",
        severity: Severity::Error,
        summary: "a mapping link is duplicated on one mapping or disagrees with its declared relationship range",
        remediation: "deduplicate link names per mapping and align target_type with the declared relationship range class",
    },
    DiagnosticCode {
        code: "ONT-REL-008",
        area: "REL",
        severity: Severity::Warning,
        summary: "the relationship graph contains a cycle or self-loop",
        remediation: "confirm the cycle is intentional and bound traversal depth when querying",
    },
    DiagnosticCode {
        code: "ONT-REL-009",
        area: "REL",
        severity: Severity::Warning,
        summary: "a relationship is missing domain or range, mixes scoped and unscoped definitions, or a mapping link has no declared relationship",
        remediation: "specify explicit domain and range classes and keep scoping consistent per name",
    },
    DiagnosticCode {
        code: "ONT-MAP-007",
        area: "MAP",
        severity: Severity::Error,
        summary: "mappings for the same physical container disagree on storage, TTL, watermark, or allow_duplicates, or set cache fields on a non-cached mapping",
        remediation: "keep storage settings consistent per (source, physical_type) and set ttl_secs/watermark only on cached mappings",
    },
    DiagnosticCode {
        code: "ONT-SEC-002",
        area: "SEC",
        severity: Severity::Warning,
        summary: "a metric reads a property a rule hides from you, so you cannot compute it in full",
        remediation: "ask an owner of the rule for access, or define the metric without that property",
    },
    DiagnosticCode {
        code: "ONT-GOV-004",
        area: "GOV",
        severity: Severity::Error,
        summary: "the decision names no reviewer, or a reviewer without the role its policy requires",
        remediation: "have a reviewer with the required role record the decision",
    },
    DiagnosticCode {
        code: "ONT-GOV-005",
        area: "GOV",
        severity: Severity::Error,
        summary: "the reviewer is the one who proposed or drafted the change, and may not approve it",
        remediation: "ask another reviewer to decide it",
    },
    DiagnosticCode {
        code: "ONT-GOV-006",
        area: "GOV",
        severity: Severity::Warning,
        summary: "the element's certification has expired and needs to be renewed",
        remediation: "have a reviewer renew or revoke the certification",
    },
    DiagnosticCode {
        code: "ONT-GOV-007",
        area: "GOV",
        severity: Severity::Error,
        summary: "a candidate from an agent or a model needs a person's review before it is approved",
        remediation: "have a person (not an agent) review and approve it",
    },
    DiagnosticCode {
        code: "ONT-GOV-008",
        area: "GOV",
        severity: Severity::Error,
        summary: "the decision does not follow from the element's current state",
        remediation: "read the element's current state and record a decision that follows from it",
    },
    DiagnosticCode {
        code: "ONT-GOV-009",
        area: "GOV",
        severity: Severity::Error,
        summary: "ontology versions, impact reports, decisions and certifications are written only by publication",
        remediation: "save or publish the ontology, which records its decision and impact report with it",
    },
    DiagnosticCode {
        code: "ONT-GOV-010",
        area: "GOV",
        severity: Severity::Error,
        summary: "a piece of evidence changed, was removed or left the tenant after it was checked",
        remediation: "read the evidence again and record the decision on its current version",
    },
    DiagnosticCode {
        code: "ONT-GOV-011",
        area: "GOV",
        severity: Severity::Error,
        summary: "the governance policy is not in force, or changed since the decision was validated",
        remediation: "read the policy now in force, validate the decision again under it, and retry",
    },
    DiagnosticCode {
        code: "ONT-GOV-012",
        area: "GOV",
        severity: Severity::Error,
        summary: "an ontology's namespace is part of its identity and does not change between versions",
        remediation: "publish the definition as a new ontology in the other namespace",
    },
    DiagnosticCode {
        code: "ONT-COMPAT-001",
        area: "COMPAT",
        severity: Severity::Warning,
        summary: "the change removes or changes something a reader may rely on, so it is a major version",
        remediation: "check the impact report before relying on the new version; roll back if it breaks a reader",
    },
    DiagnosticCode {
        code: "ONT-COMPAT-002",
        area: "COMPAT",
        severity: Severity::Warning,
        summary: "an alias was removed, so the old name no longer resolves",
        remediation: "keep the alias until no query, metric or agent uses the old name",
    },
    DiagnosticCode {
        code: "ONT-COMPAT-003",
        area: "COMPAT",
        severity: Severity::Warning,
        summary: "a saved query, view, metric or agent uses something this version removed or changed",
        remediation: "update the dependent the impact report names, or roll back",
    },
];

/// A diagnostic about one stored ontology, or one proposal, evidence or run record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    code: &'static DiagnosticCode,
    object: Option<KOID>,
    section: &'static str,
    /// What the object is: "ontology", or "record".
    noun: &'static str,
    /// The position of the item within its section, when it names one.
    element: Option<usize>,
}

impl PartialEq for DiagnosticCode {
    fn eq(&self, other: &Self) -> bool {
        self.code == other.code
    }
}
impl Eq for DiagnosticCode {}

impl Diagnostic {
    /// The table row for `code`, if there is one.
    pub fn lookup(code: &str) -> Option<&'static DiagnosticCode> {
        DIAGNOSTIC_CODES.iter().find(|c| c.code == code)
    }

    /// A diagnostic for a code in the table and a section in [`SECTIONS`]; `None` otherwise.
    pub fn new(code: &str, object: Option<&KOID>, section: &str) -> Option<Self> {
        let code = Self::lookup(code)?;
        let section = *SECTIONS.iter().find(|s| **s == section)?;
        Some(Diagnostic {
            code,
            object: object.copied(),
            section,
            noun: "ontology",
            element: None,
        })
    }

    /// The same diagnostic, about item `i` of its section.
    pub fn at(mut self, i: usize) -> Self {
        self.element = Some(i);
        self
    }

    pub fn element(&self) -> Option<usize> {
        self.element
    }

    /// The same diagnostic, about a proposal, evidence or run record.
    pub fn on_record(mut self) -> Self {
        self.noun = "record";
        self
    }

    pub fn code(&self) -> &'static str {
        self.code.code
    }

    pub fn severity(&self) -> Severity {
        self.code.severity
    }

    pub fn remediation(&self) -> &'static str {
        self.code.remediation
    }

    pub fn object(&self) -> Option<&KOID> {
        self.object.as_ref()
    }

    pub fn section(&self) -> &'static str {
        self.section
    }
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} ({}) {}",
            self.code.code,
            self.code.severity.as_str(),
            self.noun
        )?;
        if let Some(k) = &self.object {
            write!(f, " {k}")?;
        }
        if self.section != self.noun {
            write!(f, " {}", self.section)?;
        }
        if let Some(i) = self.element {
            write!(f, " item {i}")?;
        }
        write!(f, ": {}; {}", self.code.summary, self.code.remediation)
    }
}
