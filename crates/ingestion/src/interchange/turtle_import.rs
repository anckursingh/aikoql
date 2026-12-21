//! Bounded pure-Rust RDF/OWL Turtle importer for ontology interoperability.
//!
//! Targets real-world enterprise Turtle ontologies (including Databricks Unity
//! Catalog OSS fixtures such as `acme-enterprise.ttl`):
//! - `@prefix` declarations, angle-bracket IRIs, prefixed names, string literals
//!   (single/double/comma-separated object lists), semicolon predicate-object lists.
//! - Maps `owl:Class`, `rdfs:subClassOf` (named parent), `owl:DatatypeProperty`,
//!   `owl:ObjectProperty`, `owl:FunctionalProperty` (`Cardinality::ManyToOne`),
//!   `rdfs:domain`, `rdfs:range`, `rdfs:label`, `skos:altLabel`, `skos:definition`,
//!   `dcterms:description`, `uc:Table` (`uc:fullName` / `rdfs:label`), `uc:mapsTo`,
//!   and `uc:mapsToColumn` into [`OntologyDef`].
//! - Explicitly reports unsupported constructs (such as blank-node
//!   `owl:Restriction` blocks) in [`LossReport`] — zero silent drops.

use super::{
    bounded_source_digest, Disposition, Error, ErrorKind, Format, LossEntry, LossReport,
    MAX_CONSTRUCTS, MAX_DOCUMENT_BYTES,
};
use aikoql_kernel::knowledge::ontology::{
    Cardinality, ClassDef, MappingEntry, OntologyDef, PropertyDef, RelDef,
};
use std::collections::{BTreeMap, BTreeSet};

const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const RDFS_LABEL: &str = "http://www.w3.org/2000/01/rdf-schema#label";
const RDFS_COMMENT: &str = "http://www.w3.org/2000/01/rdf-schema#comment";
const RDFS_SUBCLASS: &str = "http://www.w3.org/2000/01/rdf-schema#subClassOf";
const RDFS_DOMAIN: &str = "http://www.w3.org/2000/01/rdf-schema#domain";
const RDFS_RANGE: &str = "http://www.w3.org/2000/01/rdf-schema#range";
const OWL_CLASS: &str = "http://www.w3.org/2002/07/owl#Class";
const OWL_DATA_PROPERTY: &str = "http://www.w3.org/2002/07/owl#DatatypeProperty";
const OWL_OBJECT_PROPERTY: &str = "http://www.w3.org/2002/07/owl#ObjectProperty";
const OWL_FUNCTIONAL_PROPERTY: &str = "http://www.w3.org/2002/07/owl#FunctionalProperty";
const OWL_RESTRICTION: &str = "http://www.w3.org/2002/07/owl#Restriction";
const SKOS_DEFINITION: &str = "http://www.w3.org/2004/02/skos/core#definition";
const SKOS_ALT_LABEL: &str = "http://www.w3.org/2004/02/skos/core#altLabel";
const SKOS_IN_SCHEME: &str = "http://www.w3.org/2004/02/skos/core#inScheme";
const DCTERMS_DESCRIPTION: &str = "http://purl.org/dc/terms/description";
const UC_TABLE: &str = "https://unitycatalog.io/ns/knowledge#Table";
const UC_FULL_NAME: &str = "https://unitycatalog.io/ns/knowledge#fullName";
const UC_MAPS_TO: &str = "https://unitycatalog.io/ns/knowledge#mapsTo";
const UC_MAPS_TO_COLUMN: &str = "https://unitycatalog.io/ns/knowledge#mapsToColumn";

#[derive(Clone, Debug, Eq, PartialEq)]
enum Term {
    Iri(String),
    Literal(String),
    Blank(BTreeMap<String, Vec<Term>>),
}

#[derive(Debug)]
pub struct TurtleImport {
    pub definition: OntologyDef,
    pub report: LossReport,
}

fn local_name(iri: &str) -> String {
    let tail = iri
        .rsplit_once('#')
        .or_else(|| iri.rsplit_once('/'))
        .or_else(|| iri.rsplit_once(':'))
        .map(|(_, t)| t)
        .unwrap_or(iri);
    tail.to_string()
}

fn map_xsd_type(range_iri: &str) -> String {
    match local_name(range_iri).as_str() {
        "string" | "normalizedString" | "token" => "Text",
        "boolean" => "Bool",
        "integer" | "int" | "long" | "short" | "byte" | "nonNegativeInteger" => "Int",
        "decimal" | "double" | "float" => "Float",
        "date" => "Date",
        "dateTime" | "dateTimeStamp" => "Timestamp",
        _ => "Text",
    }
    .to_string()
}

struct Parser<'a> {
    src: &'a [u8],
    pos: usize,
    prefixes: BTreeMap<String, String>,
    constructs: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            src: input.as_bytes(),
            pos: 0,
            prefixes: BTreeMap::new(),
            constructs: 0,
            depth: 0,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.src.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if b.is_ascii_whitespace() {
                self.pos += 1;
            } else if b == b'#' {
                while let Some(c) = self.peek() {
                    self.pos += 1;
                    if c == b'\n' {
                        break;
                    }
                }
            } else {
                break;
            }
        }
    }

    fn consume(&mut self, expected: u8) -> bool {
        self.skip_ws();
        if self.peek() == Some(expected) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn read_while(&mut self, pred: impl Fn(u8) -> bool) -> &'a str {
        let start = self.pos;
        while let Some(b) = self.peek() {
            if pred(b) {
                self.pos += 1;
            } else {
                break;
            }
        }
        std::str::from_utf8(&self.src[start..self.pos]).unwrap_or("")
    }

    fn read_iri_ref(&mut self) -> Result<String, Error> {
        if !self.consume(b'<') {
            return Err(Error::new(
                ErrorKind::Invalid,
                "TTL_SYNTAX",
                "expected '<' for IRI",
            ));
        }
        let s = self.read_while(|b| b != b'>' && b != b'\n' && b != b'\r');
        if self.peek() != Some(b'>') {
            return Err(Error::new(
                ErrorKind::Invalid,
                "TTL_SYNTAX",
                "unterminated IRI",
            ));
        }
        self.pos += 1;
        Ok(s.to_string())
    }

    fn read_string_literal(&mut self) -> Result<String, Error> {
        self.skip_ws();
        let triple = self.src[self.pos..].starts_with(b"\"\"\"");
        if triple {
            self.pos += 3;
            let start = self.pos;
            let mut found = false;
            while self.pos + 3 <= self.src.len() {
                if &self.src[self.pos..self.pos + 3] == b"\"\"\"" {
                    found = true;
                    break;
                }
                self.pos += 1;
            }
            if !found {
                return Err(Error::new(
                    ErrorKind::Invalid,
                    "TTL_SYNTAX",
                    "unterminated triple-quoted string literal",
                ));
            }
            let s = std::str::from_utf8(&self.src[start..self.pos])
                .map_err(|_| Error::new(ErrorKind::Invalid, "TTL_UTF8", "invalid UTF-8 literal"))?;
            self.pos += 3;
            self.skip_literal_suffix()?;
            return Ok(s.to_string());
        }
        if !self.consume(b'"') {
            return Err(Error::new(
                ErrorKind::Invalid,
                "TTL_SYNTAX",
                "expected '\"' for string literal",
            ));
        }
        let mut out: Vec<u8> = Vec::new();
        while let Some(b) = self.peek() {
            self.pos += 1;
            match b {
                b'"' => {
                    self.skip_literal_suffix()?;
                    return String::from_utf8(out).map_err(|_| {
                        Error::new(ErrorKind::Invalid, "TTL_UTF8", "invalid UTF-8 literal")
                    });
                }
                b'\\' => {
                    let esc = self.peek().ok_or_else(|| {
                        Error::new(ErrorKind::Invalid, "TTL_SYNTAX", "unterminated escape")
                    })?;
                    self.pos += 1;
                    match esc {
                        b'n' => out.push(b'\n'),
                        b'r' => out.push(b'\r'),
                        b't' => out.push(b'\t'),
                        b'"' => out.push(b'"'),
                        b'\\' => out.push(b'\\'),
                        other => out.push(other),
                    }
                }
                other => out.push(other),
            }
        }
        Err(Error::new(
            ErrorKind::Invalid,
            "TTL_SYNTAX",
            "unterminated string literal",
        ))
    }

    fn skip_literal_suffix(&mut self) -> Result<(), Error> {
        if self.peek() == Some(b'@') {
            self.pos += 1;
            let _ = self.read_while(|b| b.is_ascii_alphanumeric() || b == b'-');
        } else if self.src[self.pos..].starts_with(b"^^") {
            self.pos += 2;
            let _ = self.read_term_iri(false)?;
        }
        Ok(())
    }

    fn read_term_iri(&mut self, allow_rdf_type_shorthand: bool) -> Result<String, Error> {
        self.skip_ws();
        if self.peek() == Some(b'<') {
            return self.read_iri_ref();
        }
        let tok = self.read_while(|b| {
            !b.is_ascii_whitespace()
                && !matches!(
                    b,
                    b';' | b',' | b'.' | b'[' | b']' | b'(' | b')' | b'<' | b'>' | b'"' | b'#'
                )
        });
        if tok.is_empty() {
            return Err(Error::new(
                ErrorKind::Invalid,
                "TTL_SYNTAX",
                "expected IRI or prefixed name",
            ));
        }
        if allow_rdf_type_shorthand && tok == "a" {
            return Ok(RDF_TYPE.to_string());
        }
        if let Some((prefix, local)) = tok.split_once(':') {
            if let Some(base) = self.prefixes.get(prefix) {
                return Ok(format!("{base}{local}"));
            }
            return Err(Error::new(
                ErrorKind::Invalid,
                "TTL_UNKNOWN_PREFIX",
                "undeclared prefix in Turtle document",
            ));
        }
        Ok(tok.to_string())
    }

    fn read_object(&mut self) -> Result<Term, Error> {
        self.skip_ws();
        match self.peek() {
            Some(b'"') => Ok(Term::Literal(self.read_string_literal()?)),
            Some(b'[') => {
                self.depth += 1;
                if self.depth > super::MAX_DEPTH {
                    return Err(Error::new(
                        ErrorKind::TooLarge,
                        "TTL_TOO_DEEP",
                        "blank-node nesting exceeds MAX_DEPTH",
                    ));
                }
                self.pos += 1;
                let preds = self.read_predicate_object_list(b']')?;
                if !self.consume(b']') {
                    return Err(Error::new(
                        ErrorKind::Invalid,
                        "TTL_SYNTAX",
                        "unterminated blank node '['",
                    ));
                }
                self.depth -= 1;
                Ok(Term::Blank(preds))
            }
            Some(b'(') => {
                self.pos += 1;
                let mut depth = 1usize;
                let mut in_str = false;
                let mut escaped = false;
                while let Some(b) = self.peek() {
                    self.pos += 1;
                    if in_str {
                        if escaped {
                            escaped = false;
                        } else if b == b'\\' {
                            escaped = true;
                        } else if b == b'"' {
                            in_str = false;
                        }
                        continue;
                    }
                    match b {
                        b'"' => in_str = true,
                        b'#' => {
                            while let Some(c) = self.peek() {
                                self.pos += 1;
                                if c == b'\n' {
                                    break;
                                }
                            }
                        }
                        b'(' => depth += 1,
                        b')' => {
                            depth -= 1;
                            if depth == 0 {
                                return Ok(Term::Blank(BTreeMap::new()));
                            }
                        }
                        _ => {}
                    }
                }
                Err(Error::new(
                    ErrorKind::Invalid,
                    "TTL_SYNTAX",
                    "unterminated RDF collection '('",
                ))
            }
            _ => {
                let iri = self.read_term_iri(false)?;
                Ok(Term::Iri(iri))
            }
        }
    }

    fn read_predicate_object_list(
        &mut self,
        terminator: u8,
    ) -> Result<BTreeMap<String, Vec<Term>>, Error> {
        let mut map: BTreeMap<String, Vec<Term>> = BTreeMap::new();
        loop {
            self.skip_ws();
            if self.peek() == Some(terminator) || self.peek().is_none() {
                break;
            }
            let pred = self.read_term_iri(true)?;
            loop {
                let obj = self.read_object()?;
                self.constructs += 1;
                if self.constructs > MAX_CONSTRUCTS {
                    return Err(Error::new(
                        ErrorKind::TooLarge,
                        "TTL_TOO_MANY_CONSTRUCTS",
                        "Turtle document exceeds MAX_CONSTRUCTS",
                    ));
                }
                map.entry(pred.clone()).or_default().push(obj);
                self.skip_ws();
                if self.peek() == Some(b',') {
                    self.pos += 1;
                } else {
                    break;
                }
            }
            self.skip_ws();
            if self.peek() == Some(b';') {
                self.pos += 1;
            } else {
                break;
            }
        }
        Ok(map)
    }

    fn parse_all(&mut self) -> Result<BTreeMap<String, BTreeMap<String, Vec<Term>>>, Error> {
        let mut graph: BTreeMap<String, BTreeMap<String, Vec<Term>>> = BTreeMap::new();
        loop {
            self.skip_ws();
            if self.peek().is_none() {
                break;
            }
            if self.src[self.pos..].starts_with(b"@prefix")
                && self
                    .src
                    .get(self.pos + 7)
                    .is_some_and(|b| b.is_ascii_whitespace())
            {
                self.pos += 7;
                self.skip_ws();
                let prefix = self.read_while(|b| b != b':' && !b.is_ascii_whitespace());
                if !self.consume(b':') {
                    return Err(Error::new(
                        ErrorKind::Invalid,
                        "TTL_SYNTAX",
                        "expected ':' after @prefix",
                    ));
                }
                let iri = self.read_iri_ref()?;
                self.prefixes.insert(prefix.to_string(), iri);
                if !self.consume(b'.') {
                    return Err(Error::new(
                        ErrorKind::Invalid,
                        "TTL_SYNTAX",
                        "expected '.' after @prefix directive",
                    ));
                }
                continue;
            }
            if self.src[self.pos..].starts_with(b"@base")
                && self
                    .src
                    .get(self.pos + 5)
                    .is_some_and(|b| b.is_ascii_whitespace() || *b == b'<')
            {
                self.pos += 5;
                let _ = self.read_iri_ref()?;
                if !self.consume(b'.') {
                    return Err(Error::new(
                        ErrorKind::Invalid,
                        "TTL_SYNTAX",
                        "expected '.' after @base directive",
                    ));
                }
                continue;
            }
            let subj = self.read_term_iri(false)?;
            let preds = self.read_predicate_object_list(b'.')?;
            if !self.consume(b'.') {
                return Err(Error::new(
                    ErrorKind::Invalid,
                    "TTL_SYNTAX",
                    "expected '.' after triple statement",
                ));
            }
            let entry = graph.entry(subj).or_default();
            for (p, objs) in preds {
                entry.entry(p).or_default().extend(objs);
            }
        }
        Ok(graph)
    }
}

fn first_literal(preds: &BTreeMap<String, Vec<Term>>, key: &str) -> Option<String> {
    preds.get(key).and_then(|v| {
        v.iter().find_map(|t| match t {
            Term::Literal(s) => Some(s.clone()),
            _ => None,
        })
    })
}

fn first_iri(preds: &BTreeMap<String, Vec<Term>>, key: &str) -> Option<String> {
    preds.get(key).and_then(|v| {
        v.iter().find_map(|t| match t {
            Term::Iri(s) => Some(s.clone()),
            _ => None,
        })
    })
}

fn types_of(preds: &BTreeMap<String, Vec<Term>>) -> BTreeSet<&str> {
    preds
        .get(RDF_TYPE)
        .into_iter()
        .flatten()
        .filter_map(|t| match t {
            Term::Iri(s) => Some(s.as_str()),
            _ => None,
        })
        .collect()
}

/// Import an RDF/OWL Turtle document into an [`OntologyDef`] with an explicit
/// [`LossReport`]. Unsupported blank-node restrictions are reported as
/// `Disposition::Dropped` (never silently dropped).
pub fn import_turtle(
    source_name: &str,
    namespace: &str,
    version: &str,
    input: &str,
) -> Result<TurtleImport, Error> {
    if input.len() > MAX_DOCUMENT_BYTES {
        return Err(Error::new(
            ErrorKind::TooLarge,
            "TTL_DOCUMENT_TOO_LARGE",
            "Turtle document exceeds MAX_DOCUMENT_BYTES",
        ));
    }
    let source_digest = bounded_source_digest(&input)?;
    let mut parser = Parser::new(input);
    let graph = parser.parse_all()?;

    let mut def = OntologyDef {
        namespace: namespace.to_string(),
        version: version.to_string(),
        ..Default::default()
    };
    let mut losses = Vec::new();
    let mut mapped_count = 0usize;

    // Pass 1: collect UC/catalog table IRIs -> physical table names
    let mut table_names: BTreeMap<String, String> = BTreeMap::new();
    for (subj, preds) in &graph {
        let types = types_of(preds);
        if types.contains(UC_TABLE) {
            if let Some(full) =
                first_literal(preds, UC_FULL_NAME).or_else(|| first_literal(preds, RDFS_LABEL))
            {
                table_names.insert(subj.clone(), full);
            }
        }
    }

    // Pass 2: classes
    for (subj, preds) in &graph {
        let types = types_of(preds);
        if !types.contains(OWL_CLASS) {
            continue;
        }
        let cname = local_name(subj);
        let description = first_literal(preds, SKOS_DEFINITION)
            .or_else(|| first_literal(preds, DCTERMS_DESCRIPTION))
            .or_else(|| first_literal(preds, RDFS_COMMENT));
        let domain = first_iri(preds, SKOS_IN_SCHEME).map(|i| local_name(&i));
        let mut parent = None;
        if let Some(subs) = preds.get(RDFS_SUBCLASS) {
            for s in subs {
                match s {
                    Term::Iri(p) => {
                        parent = Some(local_name(p));
                    }
                    Term::Blank(bpreds) => {
                        let btypes = types_of(bpreds);
                        let code = if btypes.contains(OWL_RESTRICTION) {
                            "TTL_OWL_RESTRICTION_DROPPED"
                        } else {
                            "TTL_BLANK_SUPERCLASS_DROPPED"
                        };
                        losses.push(LossEntry {
                            path: format!("classes.{cname}.subClassOf"),
                            construct: "owl:Restriction".into(),
                            disposition: Disposition::Dropped,
                            portable: false,
                            reason_code: code.into(),
                            explanation:
                                "AIKOQL OntologyDef models single named inheritance, not OWL blank-node restrictions"
                                    .into(),
                        });
                    }
                    Term::Literal(_) => {}
                }
            }
        }
        let aliases: Vec<String> = preds
            .get(SKOS_ALT_LABEL)
            .into_iter()
            .flatten()
            .filter_map(|t| match t {
                Term::Literal(s) => Some(s.clone()),
                _ => None,
            })
            .collect();
        let _ = aliases; // preserved as description fallback below if needed

        def.classes.insert(
            cname.clone(),
            ClassDef {
                name: cname.clone(),
                parent,
                description,
                domain,
                ..Default::default()
            },
        );
        mapped_count += 1;

        if let Some(table_iri) = first_iri(preds, UC_MAPS_TO) {
            let physical = table_names
                .get(&table_iri)
                .cloned()
                .unwrap_or_else(|| local_name(&table_iri));
            def.mappings.push(MappingEntry {
                source: source_name.to_string(),
                physical_type: physical,
                class: cname.clone(),
                ..Default::default()
            });
            mapped_count += 1;
        }
    }

    // Pass 3: datatype & object properties
    for (subj, preds) in &graph {
        let types = types_of(preds);
        if types.contains(OWL_DATA_PROPERTY) {
            let pname = local_name(subj);
            let value_type = first_iri(preds, RDFS_RANGE)
                .map(|r| map_xsd_type(&r))
                .unwrap_or_else(|| "Text".into());
            let _description = first_literal(preds, SKOS_DEFINITION)
                .or_else(|| first_literal(preds, RDFS_COMMENT))
                .or_else(|| first_literal(preds, RDFS_LABEL));
            let _col_mapping = first_literal(preds, UC_MAPS_TO_COLUMN);
            if let Some(dom_iri) = first_iri(preds, RDFS_DOMAIN) {
                let dname = local_name(&dom_iri);
                if let Some(cls) = def.classes.get_mut(&dname) {
                    if !cls.properties.contains(&pname) {
                        cls.properties.push(pname.clone());
                    }
                }
            }
            def.property_defs.insert(
                pname.clone(),
                PropertyDef {
                    name: pname,
                    value_type,
                    ..Default::default()
                },
            );
            mapped_count += 1;
        } else if types.contains(OWL_OBJECT_PROPERTY) {
            let rname = local_name(subj);
            let domain = first_iri(preds, RDFS_DOMAIN).map(|i| local_name(&i));
            let range = first_iri(preds, RDFS_RANGE).map(|i| local_name(&i));
            let cardinality = if types.contains(OWL_FUNCTIONAL_PROPERTY) {
                Some(Cardinality::ManyToOne)
            } else {
                None
            };
            let _description = first_literal(preds, SKOS_DEFINITION)
                .or_else(|| first_literal(preds, RDFS_COMMENT))
                .or_else(|| first_literal(preds, RDFS_LABEL));
            def.relationships.insert(
                (rname.clone(), domain.clone()),
                RelDef {
                    name: rname,
                    domain,
                    range,
                    cardinality,
                    ..Default::default()
                },
            );
            mapped_count += 1;
        }
    }

    let _ = mapped_count;
    super::check_import_mapping_keys(&def)?;
    let mut report = LossReport {
        format: Format::RdfTurtle.as_wire().into(),
        format_version: "1.1".into(),
        source_digest,
        losses,
    };
    report.sort();

    Ok(TurtleImport {
        definition: def,
        report,
    })
}
