//! Every discovery output as proposals in the one envelope (`knowledge::proposal`).
//!
//! Each adapter maps its input one-to-one: one suggestion, draft definition, document candidate
//! or resolution becomes one proposal, with the input's confidence carried over bit-for-bit as a
//! `score` labelled with the policy that computed it. None of these numbers is calibrated, so none
//! is stored as a confidence. Every proposal brings the evidence it points at, and evidence holds
//! names, categories and counts only, never a value read from a source.

use crate::{
    DefinitionDraft, Evidence, IdentitySuggestion, LinkSuggestion, MergeSuggestion,
    OntologyProposal, ResolutionCandidate, SourceInput,
};
use aikoql_kernel::knowledge::proposal::{
    Basis, EvidenceDef, EvidenceKind, ProposalDef, ProposalKind, Signal, SourceRef,
};
use aikoql_kernel::{KError, KResult, Value, KOID};
use std::collections::{BTreeMap, BTreeSet};

/// The warning on everything the document path proposes: its extractors are not evaluated.
pub const EXPERIMENTAL: &str = "ONT-GOV-001";

/// What every proposal of one run shares.
pub struct ProposalContext<'a> {
    pub tenant: Option<&'a str>,
    /// The ontology namespace the proposals target.
    pub namespace: &'a str,
    pub run: KOID,
    pub created_at: u64,
    /// The sources the suggestions were computed from; references resolve against these.
    pub sources: &'a [SourceInput<'a>],
    /// Source name -> the schema fingerprint the run saw.
    pub snapshots: &'a BTreeMap<String, String>,
}

/// One proposal and the evidence it points at.
#[derive(Clone, Debug)]
pub struct Proposed {
    pub proposal: ProposalDef,
    pub evidence: Vec<EvidenceDef>,
}

/// Who proposed something, and how.
struct Method<'m> {
    name: &'m str,
    basis: Basis,
    warnings: &'m [&'m str],
}

const VERSION: &str = "1";
/// A name-only link changed its target-selection and identity direction rules.
const NAME_LINKS_VERSION: &str = "3";
/// The version of a link checked against its source's values (`LINKS_POLICY`).
const LINKS_VERSION: &str = "2";

impl Method<'_> {
    fn version(&self) -> &'static str {
        if self.name == "suggest_links" {
            NAME_LINKS_VERSION
        } else {
            VERSION
        }
    }
}

impl ProposalContext<'_> {
    fn snapshot(&self, source: &str) -> Option<String> {
        self.snapshots.get(source).cloned()
    }

    /// `"<source>.<container>"`, or with `field` also `".<column>"`, matched against the actual
    /// source and container names (longest match first), because either name may hold a dot.
    fn resolve(&self, reference: &str, field: bool) -> KResult<SourceRef> {
        let mut best: Option<SourceRef> = None;
        for s in self.sources {
            let Some(rest) = reference
                .strip_prefix(s.name)
                .and_then(|r| r.strip_prefix('.'))
            else {
                continue;
            };
            for c in &s.meta.containers {
                let Some(tail) = rest.strip_prefix(c.name.as_str()) else {
                    continue;
                };
                let column = match (field, tail.strip_prefix('.')) {
                    (false, _) if tail.is_empty() => None,
                    (true, Some(col)) if c.fields.iter().any(|f| f.name == col) => Some(col),
                    _ => continue,
                };
                let longer = best.as_ref().is_none_or(|b| {
                    (s.name.len(), c.name.len())
                        > (b.source.len(), b.container.as_deref().map_or(0, str::len))
                });
                if longer {
                    best = Some(SourceRef {
                        source: s.name.to_string(),
                        container: Some(c.name.clone()),
                        field: column.map(String::from),
                        snapshot: self.snapshot(s.name),
                        ..Default::default()
                    });
                }
            }
        }
        best.ok_or_else(|| {
            KError::InvalidObject("a suggestion names a container no given source has".into())
        })
    }

    fn propose(
        &self,
        m: &Method,
        kind: ProposalKind,
        candidate: Value,
        source_refs: Vec<SourceRef>,
        score: Option<f64>,
        evidence: Vec<EvidenceDef>,
    ) -> KResult<Proposed> {
        let mut ids = BTreeMap::new();
        for e in evidence {
            ids.entry(e.id(self.tenant)?).or_insert(e);
        }
        let proposal = ProposalDef {
            namespace: self.namespace.to_string(),
            kind,
            candidate,
            source_refs,
            evidence_refs: ids.keys().copied().collect(),
            method: m.name.to_string(),
            method_version: m.version().into(),
            basis: m.basis.clone(),
            score,
            policy_version: format!("{}/{}", m.name, m.version()),
            signals: score
                .map(|s| signal(m.name, m.version(), s))
                .into_iter()
                .collect(),
            created_at: self.created_at,
            run: self.run,
            warnings: m.warnings.iter().map(|w| w.to_string()).collect(),
            ..Default::default()
        };
        // fail here, not at record time, on a candidate that can't name a proposal
        proposal.id(self.tenant)?;
        Ok(Proposed {
            proposal,
            evidence: ids.into_values().collect(),
        })
    }

    fn evidence(
        &self,
        m: &Method,
        subject: &str,
        kind: EvidenceKind,
        source_ref: Option<SourceRef>,
        summary: BTreeMap<String, Value>,
        signals: Vec<Signal>,
    ) -> EvidenceDef {
        EvidenceDef {
            subject: subject.to_string(),
            kind,
            source_ref,
            method: m.name.to_string(),
            method_version: m.version().into(),
            observed_at: self.created_at,
            summary,
            signals,
            ..Default::default()
        }
    }

    /// One evidence per legacy reason; a suggestion that gave none still says who suggested it.
    fn reasons(
        &self,
        m: &Method,
        subject: &str,
        kind: EvidenceKind,
        at: &SourceRef,
        reasons: &[String],
    ) -> Vec<EvidenceDef> {
        let summaries: Vec<BTreeMap<String, Value>> = if reasons.is_empty() {
            vec![text_map([("suggester", m.name)])]
        } else {
            reasons
                .iter()
                .map(|r| text_map([("reason", r.as_str())]))
                .collect()
        };
        summaries
            .into_iter()
            .map(|s| self.evidence(m, subject, kind.clone(), Some(at.clone()), s, Vec::new()))
            .collect()
    }
}

fn signal(name: &str, version: &str, score: f64) -> Signal {
    Signal {
        name: name.into(),
        version: version.into(),
        score,
        ..Default::default()
    }
}

fn count(n: u64) -> Value {
    Value::Int(i64::try_from(n).unwrap_or(i64::MAX))
}

fn text(s: &str) -> Value {
    Value::Text(s.to_string())
}

fn text_map<'k, const N: usize>(pairs: [(&'k str, &'k str); N]) -> BTreeMap<String, Value> {
    pairs
        .into_iter()
        .map(|(k, v)| (k.to_string(), text(v)))
        .collect()
}

fn texts(items: &[String]) -> Value {
    Value::List(items.iter().map(|s| text(s)).collect())
}

/// Keys of one container: declared ones are observed facts, guessed ones inferences.
pub fn identity_proposals(
    keys: &[IdentitySuggestion],
    ctx: &ProposalContext,
) -> KResult<Vec<Proposed>> {
    keys.iter()
        .map(|k| {
            let (basis, kind) = if k.declared {
                (Basis::ObservedFact, EvidenceKind::DeclaredSchema)
            } else {
                (Basis::DeterministicInference, EvidenceKind::NamingMatch)
            };
            let m = Method {
                name: "suggest_identities",
                basis,
                warnings: &[],
            };
            let at = ctx.resolve(&k.container, false)?;
            let candidate = Value::Map(BTreeMap::from([
                ("container".to_string(), text(&k.container)),
                ("columns".to_string(), texts(&k.columns)),
            ]));
            let evidence = ctx.reasons(&m, &k.container, kind, &at, &k.evidence);
            let score = Some(f64::from(k.confidence));
            ctx.propose(
                &m,
                ProposalKind::Identity,
                candidate,
                vec![at],
                score,
                evidence,
            )
        })
        .collect()
}

/// A column that references another container's key.
pub fn link_proposals(links: &[LinkSuggestion], ctx: &ProposalContext) -> KResult<Vec<Proposed>> {
    let m = Method {
        name: "suggest_links",
        basis: Basis::DeterministicInference,
        warnings: &[],
    };
    links
        .iter()
        .map(|l| {
            let from = ctx.resolve(&l.from, true)?;
            let to = ctx.resolve(&l.to, true)?;
            let mut candidate = BTreeMap::from([
                ("from".to_string(), text(&l.from)),
                ("to".to_string(), text(&l.to)),
                ("name".to_string(), text(&l.name)),
            ]);
            let mut evidence =
                ctx.reasons(&m, &l.from, EvidenceKind::NamingMatch, &from, &l.evidence);
            let Some(d) = &l.detail else {
                // nothing was measured, and the reviewer reads why (not checked, or incompatible)
                let why = l.unchecked.as_deref().unwrap_or("not_checked");
                let mut said = ctx.evidence(
                    &m,
                    &l.from,
                    EvidenceKind::NamingMatch,
                    Some(from.clone()),
                    text_map([("status", "unchecked"), ("reason", why)]),
                    Vec::new(),
                );
                said.verification = Some("unchecked".into());
                evidence.push(said);
                let score = Some(f64::from(l.confidence));
                return ctx.propose(
                    &m,
                    ProposalKind::Relationship,
                    Value::Map(candidate),
                    vec![from, to],
                    score,
                    evidence,
                );
            };
            // what names the join goes in the candidate; what was measured goes in the evidence,
            // so the same join read again with other counts is the same proposal
            let list = |refs: &[String]| Value::List(refs.iter().map(|r| text(r)).collect());
            candidate.insert("predicate".into(), text(&d.predicate));
            candidate.insert("join_from".into(), list(&d.join_from));
            candidate.insert("join_to".into(), list(&d.join_to));
            if let Some(c) = d.cardinality {
                candidate.insert("cardinality".into(), text(c.as_str()));
            }
            let mut summary = BTreeMap::from([
                ("status".to_string(), text(d.status.as_str())),
                ("method".to_string(), text(&d.method)),
                ("checked".to_string(), count(d.checked)),
            ]);
            if let Some(f) = d.found {
                summary.insert("found".into(), count(f));
            }
            if let Some(r) = &d.reason {
                summary.insert("reason".into(), text(r));
            }
            let mut overlap = ctx.evidence(
                &m,
                &l.from,
                EvidenceKind::ValueOverlap,
                Some(from.clone()),
                summary,
                Vec::new(),
            );
            overlap.verification = Some(d.status.as_str().into());
            overlap.observed_at = d.observed_at;
            evidence.push(overlap);
            let version = LINKS_VERSION;
            for e in &mut evidence {
                e.method_version = version.into();
            }
            let mut p = ctx.propose(
                &m,
                ProposalKind::Relationship,
                Value::Map(candidate),
                vec![from, to],
                Some(d.score),
                evidence,
            )?;
            p.proposal.method_version = version.into();
            p.proposal.policy_version = crate::LINKS_POLICY.into();
            p.proposal.signals = d
                .signals
                .iter()
                .map(|(name, score)| signal(name, version, *score))
                .collect();
            p.proposal.id(ctx.tenant)?;
            Ok(p)
        })
        .collect()
}

/// Two containers that look like one class. The pair is unordered: `(a, b)` and `(b, a)`, with
/// their field pairs swapped, name the same proposal.
pub fn class_merge_proposals(
    merges: &[MergeSuggestion],
    ctx: &ProposalContext,
) -> KResult<Vec<Proposed>> {
    let m = Method {
        name: "suggest_merges",
        basis: Basis::DeterministicInference,
        warnings: &[],
    };
    merges
        .iter()
        .map(|s| {
            let swap = s.b < s.a;
            let (first, second) = if swap { (&s.b, &s.a) } else { (&s.a, &s.b) };
            let mut pairs: Vec<(String, String)> = s
                .properties
                .iter()
                .map(|p| {
                    if swap {
                        (p.b_field.clone(), p.a_field.clone())
                    } else {
                        (p.a_field.clone(), p.b_field.clone())
                    }
                })
                .collect();
            pairs.sort();
            pairs.dedup();
            let candidate = Value::Map(BTreeMap::from([
                (
                    "same_as".to_string(),
                    Value::List(vec![text(first), text(second)]),
                ),
                (
                    "properties".to_string(),
                    Value::List(
                        pairs
                            .iter()
                            .map(|(x, y)| Value::List(vec![text(x), text(y)]))
                            .collect(),
                    ),
                ),
            ]));
            let a = ctx.resolve(first, false)?;
            let b = ctx.resolve(second, false)?;
            let mut evidence = ctx.reasons(&m, first, EvidenceKind::NamingMatch, &a, &s.evidence);
            for p in &s.properties {
                evidence.extend(ctx.reasons(&m, first, EvidenceKind::NamingMatch, &a, &p.evidence));
            }
            let score = Some(f64::from(s.confidence));
            ctx.propose(
                &m,
                ProposalKind::Class,
                candidate,
                vec![a, b],
                score,
                evidence,
            )
        })
        .collect()
}

/// The source draft: one proposal per class, mapping, property definition and relationship. A
/// draft is derived, not scored.
pub fn draft_proposals(draft: &DefinitionDraft, ctx: &ProposalContext) -> KResult<Vec<Proposed>> {
    let m = Method {
        name: "definition_from_sources",
        basis: Basis::DeterministicInference,
        warnings: &[],
    };
    let mut out = Vec::new();
    for (kind, section) in [
        (ProposalKind::Class, "classes"),
        (ProposalKind::Relationship, "relationships"),
        (ProposalKind::Property, "property_defs"),
        (ProposalKind::Mapping, "mappings"),
    ] {
        let Some(items) = draft.definition[section].as_array() else {
            continue;
        };
        for item in items {
            let (subject, refs) = if section == "mappings" {
                let kind = item["source"].as_str().unwrap_or_default();
                let container = item["physical_type"].as_str().unwrap_or_default();
                let refs: Vec<SourceRef> = ctx
                    .sources
                    .iter()
                    .filter(|s| {
                        s.kind == kind && s.meta.containers.iter().any(|c| c.name == container)
                    })
                    .map(|s| SourceRef {
                        source: s.name.to_string(),
                        container: Some(container.to_string()),
                        snapshot: ctx.snapshot(s.name),
                        ..Default::default()
                    })
                    .collect();
                (format!("{kind}.{container}"), refs)
            } else {
                (
                    item["name"].as_str().unwrap_or_default().to_string(),
                    Vec::new(),
                )
            };
            let summary = text_map([("section", section)]);
            let evidence = vec![ctx.evidence(
                &m,
                &subject,
                EvidenceKind::DeclaredSchema,
                None,
                summary,
                Vec::new(),
            )];
            out.push(ctx.propose(&m, kind.clone(), from_json(item), refs, None, evidence)?);
        }
    }
    Ok(out)
}

/// The document path. Its extractors are not evaluated, so every proposal carries `ONT-GOV-001`.
/// A description is model-written text, so it is left out of the candidate.
pub fn ir_proposals(ir: &OntologyProposal, ctx: &ProposalContext) -> KResult<Vec<Proposed>> {
    let m = Method {
        name: &ir.method,
        basis: Basis::ModelAssisted,
        warnings: &[EXPERIMENTAL],
    };
    let opt = |v: &Option<String>| v.as_deref().map_or(Value::Null, text);
    let mut out = Vec::new();
    for c in &ir.classes {
        let candidate = Value::Map(BTreeMap::from([
            ("name".to_string(), text(&c.name)),
            ("parent".to_string(), opt(&c.parent)),
        ]));
        let ev = documents(ctx, &m, &c.name, &c.evidence);
        out.push(ctx.propose(
            &m,
            ProposalKind::Class,
            candidate,
            vec![],
            score(c.confidence),
            ev,
        )?);
    }
    for p in &ir.properties {
        let candidate = Value::Map(BTreeMap::from([
            ("name".to_string(), text(&p.name)),
            ("class".to_string(), text(&p.class_name)),
            ("value_type".to_string(), text(&p.value_type)),
            ("required".to_string(), Value::Bool(p.required)),
        ]));
        let ev = documents(ctx, &m, &p.name, &p.evidence);
        let s = score(p.confidence);
        out.push(ctx.propose(&m, ProposalKind::Property, candidate, vec![], s, ev)?);
    }
    for r in &ir.relationships {
        let candidate = Value::Map(BTreeMap::from([
            ("name".to_string(), text(&r.name)),
            ("domain".to_string(), opt(&r.domain)),
            ("range".to_string(), opt(&r.range)),
            ("cardinality".to_string(), opt(&r.cardinality)),
        ]));
        let ev = documents(ctx, &m, &r.name, &r.evidence);
        let s = score(r.confidence);
        out.push(ctx.propose(&m, ProposalKind::Relationship, candidate, vec![], s, ev)?);
    }
    Ok(out)
}

/// Document entities matched (or not) to stored objects: what each one would be identified as.
pub fn resolution_proposals(
    found: &[ResolutionCandidate],
    ctx: &ProposalContext,
) -> KResult<Vec<Proposed>> {
    let m = Method {
        name: "entity_resolution",
        basis: Basis::DeterministicInference,
        warnings: &[],
    };
    found
        .iter()
        .map(|c| {
            let mut candidate = BTreeMap::from([("entity".to_string(), text(&c.entity_name))]);
            if let Some(t) = &c.entity_type {
                candidate.insert("type".into(), text(t));
            }
            let target = c.matched_koid.as_deref().map_or(Value::Null, text);
            candidate.insert("resolves_to".into(), target);
            let mut ev = documents(ctx, &m, &c.entity_name, &c.evidence);
            for s in &c.candidates {
                // the matched object's name is stored data, so only its id and the method are kept
                let summary = text_map([("koid", s.koid.as_str()), ("match", s.method.as_str())]);
                let sig = vec![signal(&s.method, VERSION, f64::from(s.score))];
                ev.push(ctx.evidence(
                    &m,
                    &c.entity_name,
                    EvidenceKind::NamingMatch,
                    None,
                    summary,
                    sig,
                ));
            }
            let s = score(c.confidence);
            ctx.propose(
                &m,
                ProposalKind::Identity,
                Value::Map(candidate),
                vec![],
                s,
                ev,
            )
        })
        .collect()
}

/// Most places one term's evidence names; the candidate still counts them all.
const TERM_EVIDENCE: usize = 50;

/// One Term proposal per term that some source or field name reaches through an abbreviation (cust_id ->
/// customer id), with every spelling of it across the sources; names that are only formatted differently
/// (Name, name, OrderDate, order_date) propose nothing. Each place the term was seen is a naming-match evidence,
/// at most `TERM_EVIDENCE` of them.
pub fn term_proposals(ctx: &ProposalContext) -> KResult<Vec<Proposed>> {
    type Place = (String, String, Option<String>);
    let m = Method {
        name: "terms",
        basis: Basis::DeterministicInference,
        warnings: &[],
    };
    let mut terms: BTreeMap<String, (BTreeSet<String>, bool, BTreeSet<Place>)> = BTreeMap::new();
    let view = crate::system_columns::Business::of(ctx.sources);
    for s in &view.inputs(ctx.sources) {
        for c in &s.meta.containers {
            let names = std::iter::once((c.name.as_str(), None)).chain(
                c.fields
                    .iter()
                    .map(|f| (f.name.as_str(), Some(f.name.clone()))),
            );
            for (name, field) in names {
                let t = crate::normalize_term(name);
                if t.text.is_empty() {
                    continue;
                }
                let e = terms.entry(t.text).or_default();
                e.0.insert(name.to_string());
                e.1 |= t.expanded;
                e.2.insert((s.name.to_string(), c.name.clone(), field));
            }
        }
    }
    let mut out = Vec::new();
    for (term, (spellings, expanded, places)) in terms {
        // spellings grouped here differ only in formatting; only an expanded abbreviation is worth a review
        if !expanded {
            continue;
        }
        let spellings: Vec<String> = spellings.into_iter().collect();
        let refs: Vec<SourceRef> = places
            .iter()
            .take(TERM_EVIDENCE)
            .map(|(source, container, field)| SourceRef {
                source: source.clone(),
                container: Some(container.clone()),
                field: field.clone(),
                snapshot: ctx.snapshot(source),
                ..Default::default()
            })
            .collect();
        let evidence = refs
            .iter()
            .map(|at| {
                let name = at
                    .field
                    .as_deref()
                    .or(at.container.as_deref())
                    .unwrap_or("");
                ctx.evidence(
                    &m,
                    &term,
                    EvidenceKind::NamingMatch,
                    Some(at.clone()),
                    text_map([("name", name), ("term", term.as_str())]),
                    Vec::new(),
                )
            })
            .collect();
        let candidate = Value::Map(BTreeMap::from([
            ("term".to_string(), text(&term)),
            ("spellings".to_string(), texts(&spellings)),
            ("expanded".to_string(), Value::Bool(expanded)),
            (
                "occurrences".to_string(),
                Value::Int(i64::try_from(places.len()).unwrap_or(i64::MAX)),
            ),
            ("dictionary_version".to_string(), text(crate::TERMS_VERSION)),
        ]));
        out.push(ctx.propose(&m, ProposalKind::Term, candidate, refs, None, evidence)?);
    }
    Ok(out)
}

fn score(confidence: f32) -> Option<f64> {
    Some(f64::from(confidence))
}

/// Where in which document a candidate was seen. The extractor's own number is a signal, not part
/// of the summary.
fn documents(
    ctx: &ProposalContext,
    m: &Method,
    subject: &str,
    ev: &[Evidence],
) -> Vec<EvidenceDef> {
    if ev.is_empty() {
        let summary = text_map([("extractor", m.name)]);
        return vec![ctx.evidence(
            m,
            subject,
            EvidenceKind::Documentation,
            None,
            summary,
            vec![],
        )];
    }
    ev.iter()
        .map(|e| {
            let mut summary = text_map([("extractor", e.extractor.as_str())]);
            if let Some(d) = &e.document_id {
                summary.insert("document".into(), text(d));
            }
            if let Some(p) = e.page {
                summary.insert("page".into(), Value::Int(i64::from(p)));
            }
            if let Some(model) = &e.model {
                summary.insert("model".into(), text(model));
            }
            let version = e.model.as_deref().unwrap_or(VERSION);
            let sig = vec![signal(&e.extractor, version, f64::from(e.confidence))];
            ctx.evidence(m, subject, EvidenceKind::Documentation, None, summary, sig)
        })
        .collect()
}

/// A draft definition as a stored value. Integers stay integers; a float stays a float, which
/// the proposal id then refuses.
fn from_json(j: &serde_json::Value) -> Value {
    use serde_json::Value as J;
    match j {
        J::Null => Value::Null,
        J::Bool(b) => Value::Bool(*b),
        J::Number(n) => n
            .as_i64()
            .map_or_else(|| Value::Float(n.as_f64().unwrap_or(f64::NAN)), Value::Int),
        J::String(s) => text(s),
        J::Array(a) => Value::List(a.iter().map(from_json).collect()),
        J::Object(o) => Value::Map(o.iter().map(|(k, v)| (k.clone(), from_json(v))).collect()),
    }
}

/// One semantic-type proposal per type a completed model run named for a column, resting on the model
/// (`model_assisted`) with one model-output evidence that records who answered and under which prompt
/// version. Nothing when the run did not complete: its suggestions were dropped. No score: a model's
/// own number is not calibrated.
pub fn type_model_proposals(
    ctx: &ProposalContext,
    columns: &[crate::GapColumn],
    run: &crate::TypeModelRun,
    who: &crate::ModelIdentity,
) -> KResult<Vec<Proposed>> {
    let m = Method {
        name: "type_model",
        basis: Basis::ModelAssisted,
        warnings: &[],
    };
    let mut out = Vec::new();
    if !run.completed() {
        return Ok(out);
    }
    for (i, t) in &run.accepted {
        let c = columns.get(*i).ok_or_else(|| {
            KError::InvalidObject(
                "a model suggestion names a column that was not asked about".into(),
            )
        })?;
        let at = SourceRef {
            source: c.source.clone(),
            container: Some(c.container.clone()),
            field: Some(c.field.clone()),
            snapshot: ctx.snapshot(&c.source),
            ..Default::default()
        };
        let ty = t.as_str();
        let about = [
            ("type", ty),
            ("provider", who.provider.as_str()),
            ("model", who.model.as_str()),
            ("prompt_version", crate::TYPE_PROMPT_VERSION),
        ];
        let evidence = ctx.evidence(
            &m,
            &format!("{}.{}.{}", c.source, c.container, c.field),
            EvidenceKind::ModelOutput,
            Some(at.clone()),
            text_map(about),
            Vec::new(),
        );
        let mut candidate = text_map(about);
        for (k, v) in [
            ("source", &c.source),
            ("container", &c.container),
            ("field", &c.field),
        ] {
            candidate.insert(k.to_string(), text(v));
        }
        out.push(ctx.propose(
            &m,
            ProposalKind::SemanticType,
            Value::Map(candidate),
            vec![at],
            None,
            vec![evidence],
        )?);
    }
    Ok(out)
}

/// PR 12 C3 (AIKOQL-007): the cross-source identity proposals — every pair of columns of two
/// DIFFERENT sources whose profiles keep a code list, measured with the coincidence gates and
/// capped before any comparison. The candidate names only the unordered endpoint pair (the
/// measurement's stats live in the evidence), so a re-measurement mints the same proposal id and
/// cannot evade a rejection. Skipped columns and pairs are reported in `warnings` (bounded),
/// never silently.
pub fn identity_overlap_proposals(
    ctx: &ProposalContext,
    profiled: &[(&str, &crate::connector_bridge::ConnectorMetadata)],
    warnings: &mut Vec<String>,
) -> KResult<Vec<Proposed>> {
    use crate::connector_bridge::FieldProfile;
    use crate::identity_overlap::{self, ColumnSummary};

    const COLUMNS_PER_SOURCE: usize = 64;
    const PAIRS_MAX: usize = 10_000;
    const CODE_LIST_MAX: usize = 200;
    const CODE_LIST_VALUE_BYTES: usize = 64;
    const CODE_LIST_BYTES: usize = 64 * 1024;

    struct Col<'a> {
        src: &'a str,
        container: &'a str,
        field: &'a str,
        profile: &'a FieldProfile,
    }
    let within_bounds = |p: &FieldProfile| {
        let Some(l) = p.code_list.as_ref() else {
            return false;
        };
        l.len() <= CODE_LIST_MAX
            && l.iter().all(|v| v.len() <= CODE_LIST_VALUE_BYTES)
            && l.iter().map(|v| v.len()).sum::<usize>() <= CODE_LIST_BYTES
    };
    // candidate columns, capped per source before any comparison, every bound re-validated and
    // out-of-bounds columns warned once, before any pair consumes a slot
    let mut cols: Vec<Col> = Vec::new();
    for (src, meta) in profiled {
        let mut here: Vec<Col> = Vec::new();
        for c in &meta.containers {
            for f in &c.fields {
                let Some(p) = f.profile.as_ref() else {
                    continue;
                };
                if p.code_list.is_none() {
                    continue;
                }
                if !within_bounds(p) {
                    warnings.push(format!(
                        "identity_overlap: {}.{}.{} code list is past the profile's bounds; not compared",
                        src, c.name, f.name
                    ));
                    continue;
                }
                here.push(Col {
                    src,
                    container: &c.name,
                    field: &f.name,
                    profile: p,
                });
            }
        }
        here.sort_by(|a, b| (a.container, a.field).cmp(&(b.container, b.field)));
        if here.len() > COLUMNS_PER_SOURCE {
            warnings.push(format!(
                "identity_overlap: source {src} has {} code-list columns; the first {COLUMNS_PER_SOURCE} are compared",
                here.len()
            ));
        }
        here.truncate(COLUMNS_PER_SOURCE);
        cols.extend(here);
    }
    cols.sort_by(|a, b| (a.src, a.container, a.field).cmp(&(b.src, b.container, b.field)));
    // pairs across different sources only, prefiltered, enumerated lazily and deterministically
    // capped: the loops emit pairs in sorted order, and the cap stops the enumeration itself
    let mut pairs: Vec<(&Col, &Col)> = Vec::new();
    let mut examined = 0usize;
    'outer: for i in 0..cols.len() {
        for j in i + 1..cols.len() {
            // the iteration itself is bounded, whatever the prefilters reject
            if examined == PAIRS_MAX {
                warnings.push(format!(
                    "identity_overlap: more than {PAIRS_MAX} column pairs examined; the last pairs are not compared"
                ));
                break 'outer;
            }
            examined += 1;
            let (a, b) = (&cols[i], &cols[j]);
            if a.src == b.src {
                continue;
            }
            let card_ok = match (a.profile.distinct, b.profile.distinct) {
                (Some(x), Some(y)) if x > 0 && y > 0 => Some(x as f64 / y as f64),
                _ => None,
            };
            if let Some(r) = card_ok {
                if !(0.0625..=16.0).contains(&r) {
                    // cardinality prefilter: beyond 16x the lists cannot meaningfully overlap
                    continue;
                }
            }
            pairs.push((a, b));
        }
    }

    let m = Method {
        name: "identity_overlap",
        basis: Basis::DeterministicInference,
        warnings: &[],
    };
    let mut out = Vec::new();
    for (a, b) in pairs {
        let Some(ca) = a.profile.code_list.as_ref() else {
            continue;
        };
        let Some(cb) = b.profile.code_list.as_ref() else {
            continue;
        };
        let o = identity_overlap::overlap(
            &ColumnSummary {
                code_list: ca,
                null_ratio: a.profile.null_ratio.unwrap_or(1.0),
                distinct: a.profile.distinct.unwrap_or(0),
                uniqueness: a.profile.uniqueness,
            },
            &ColumnSummary {
                code_list: cb,
                null_ratio: b.profile.null_ratio.unwrap_or(1.0),
                distinct: b.profile.distinct.unwrap_or(0),
                uniqueness: b.profile.uniqueness,
            },
        );
        if o.score < identity_overlap::SCORE_MIN {
            continue;
        }
        let endpoint = |c: &Col| {
            Value::Map(BTreeMap::from([
                ("source".to_string(), Value::Text(c.src.to_string())),
                (
                    "container".to_string(),
                    Value::Text(c.container.to_string()),
                ),
                ("field".to_string(), Value::Text(c.field.to_string())),
            ]))
        };
        // unordered: the keys sort the pair, so the same two columns name the same candidate
        let candidate = Value::Map(BTreeMap::from([
            ("a".to_string(), endpoint(a)),
            ("b".to_string(), endpoint(b)),
        ]));
        let aref = ctx.resolve(&format!("{}.{}.{}", a.src, a.container, a.field), true)?;
        let bref = ctx.resolve(&format!("{}.{}.{}", b.src, b.container, b.field), true)?;
        // counts and ratios only — the evidence holds no source value (ratios as text, the
        // evidence codec's convention)
        let ratio = |r: f64| Value::Text(format!("{r:.4}"));
        let summary = {
            let mut s = BTreeMap::new();
            s.insert("shared".to_string(), Value::Int(o.shared as i64));
            s.insert("jaccard".to_string(), ratio(o.jaccard));
            s.insert(
                "a_distinct".to_string(),
                Value::Int(a.profile.distinct.unwrap_or(0) as i64),
            );
            s.insert(
                "b_distinct".to_string(),
                Value::Int(b.profile.distinct.unwrap_or(0) as i64),
            );
            s.insert(
                "a_null_ratio".to_string(),
                ratio(a.profile.null_ratio.unwrap_or(1.0)),
            );
            s.insert(
                "b_null_ratio".to_string(),
                ratio(b.profile.null_ratio.unwrap_or(1.0)),
            );
            if let Some(u) = a.profile.uniqueness {
                s.insert("a_uniqueness".to_string(), ratio(u));
            }
            if let Some(u) = b.profile.uniqueness {
                s.insert("b_uniqueness".to_string(), ratio(u));
            }
            s
        };
        let sig = vec![signal(m.name, VERSION, o.score)];
        let evidence = ctx.evidence(
            &m,
            &format!(
                "{}.{}.{} ~ {}.{}.{}",
                a.src, a.container, a.field, b.src, b.container, b.field
            ),
            EvidenceKind::ValueOverlap,
            Some(aref.clone()),
            summary,
            sig,
        );
        out.push(ctx.propose(
            &m,
            ProposalKind::Identity,
            candidate,
            vec![aref, bref],
            Some(o.score),
            vec![evidence],
        )?);
    }
    Ok(out)
}
