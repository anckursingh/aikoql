//! `aikoql-guard` (Niche #9): local-first AI codebase governance engine over `Embedded`.
//!
//! Indexes `AGENTS.md`, `CLAUDE.md`, ADRs, and security review rules as `guard.invariant`
//! Knowledge Objects with deterministic offline embeddings so coding agents can:
//! 1. Query applicable rules in one hybrid `find_similar(include_properties: true)` call.
//! 2. Detect contradicting enforcement policies (`deny` vs `allow`) via `list_contradictions()`.
//! 3. Track full lineage (`trace` / `explain` / `get_version`) when invariants evolve.

use crate::embedded::{ContradictionRecord, Embedded};
use crate::error::Error;
use crate::tools::{FindSimilarParams, RememberParams, ScoredKO};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::path::Path;

pub const INVARIANT_TYPE: &str = "guard:invariant";
pub const EMBED_DIM: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvariantDraft {
    pub rule_id: String,
    pub section: String,
    pub source_path: String,
    pub severity: String,
    pub enforcement: String,
    pub text: String,
}

/// Deterministic, offline 64-dim L2-normalized feature-hashing vector over lowercased tokens.
/// Enables hybrid vector+text recall and semantic contradiction detection with zero external models.
pub fn offline_embedding(text: &str) -> Vec<f32> {
    let mut vec = vec![0.0f32; EMBED_DIM];
    for raw in text.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-') {
        let tok = raw.trim().to_ascii_lowercase();
        if tok.len() < 2 {
            continue;
        }
        // FNV-1a 64-bit hash
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in tok.bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        let idx = (h as usize) % EMBED_DIM;
        let sign = if (h >> 63) == 0 { 1.0f32 } else { -1.0f32 };
        vec[idx] += sign;
    }
    let norm = vec.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        for x in &mut vec {
            *x /= norm;
        }
    }
    vec
}

fn classify_severity_and_enforcement(text: &str) -> (&'static str, &'static str) {
    let lower = text.to_ascii_lowercase();
    let severity = if lower.contains("never")
        || lower.contains("must not")
        || lower.contains("blocker")
        || lower.contains("forbidden")
        || lower.contains("fail closed")
    {
        "blocker"
    } else if lower.contains("must") || lower.contains("always") || lower.contains("required") {
        "high"
    } else {
        "normal"
    };
    let enforcement = if lower.contains("never ")
        || lower.contains("must not")
        || lower.contains("do not ")
        || lower.contains("forbidden")
        || lower.contains("reject")
        || lower.contains("refuse")
    {
        "deny"
    } else if lower.contains("must ") || lower.contains("always ") || lower.contains("require") {
        "require"
    } else {
        "note"
    };
    (severity, enforcement)
}

/// Extracts candidate governance invariants from a Markdown policy file (`AGENTS.md`, ADRs, etc.).
pub fn extract_invariants_from_markdown(source_path: &str, content: &str) -> Vec<InvariantDraft> {
    let mut section = "root".to_string();
    let mut out = Vec::new();
    let mut counter = 0usize;

    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(h) = trimmed.strip_prefix('#') {
            let heading = h.trim_start_matches('#').trim();
            if !heading.is_empty() {
                section = heading.to_string();
            }
            continue;
        }
        let bullet = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .map(str::trim);
        let Some(text) = bullet else {
            continue;
        };
        if text.len() < 20 {
            continue;
        }
        counter += 1;
        let (severity, enforcement) = classify_severity_and_enforcement(text);
        let stem = Path::new(source_path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("DOC")
            .to_ascii_uppercase();
        out.push(InvariantDraft {
            rule_id: format!("{stem}-{counter:03}"),
            section: section.clone(),
            source_path: source_path.to_string(),
            severity: severity.to_string(),
            enforcement: enforcement.to_string(),
            text: text.to_string(),
        });
    }
    out
}

pub struct GuardStore {
    emb: Embedded,
}

impl GuardStore {
    pub fn open(db_path: &str) -> Result<Self, Error> {
        Ok(Self {
            emb: Embedded::open(db_path)?,
        })
    }

    pub fn embedded(&self) -> &Embedded {
        &self.emb
    }

    pub async fn add_rule(&self, draft: &InvariantDraft) -> Result<String, Error> {
        let mut props: Map<String, Value> = Map::new();
        props.insert("rule_id".into(), json!(draft.rule_id));
        props.insert("section".into(), json!(draft.section));
        props.insert("source_path".into(), json!(draft.source_path));
        props.insert("severity".into(), json!(draft.severity));
        props.insert("enforcement".into(), json!(draft.enforcement));
        props.insert("text".into(), json!(draft.text));

        let rem = self
            .emb
            .remember(RememberParams {
                type_name: INVARIANT_TYPE.into(),
                properties: Some(props),
                tags: Some(vec![
                    format!("severity:{}", draft.severity),
                    format!("enforcement:{}", draft.enforcement),
                ]),
                embedding: Some(offline_embedding(&draft.text)),
                ..Default::default()
            })
            .await?;
        Ok(rem.koid)
    }

    pub async fn index_markdown_file(&self, path: &Path) -> Result<usize, Error> {
        let content = std::fs::read_to_string(path)
            .map_err(|e| Error::Kernel(format!("read {}: {e}", path.display())))?;
        let display = path.to_string_lossy().to_string();
        let drafts = extract_invariants_from_markdown(&display, &content);
        let mut count = 0usize;
        for d in &drafts {
            self.add_rule(d).await?;
            count += 1;
        }
        Ok(count)
    }

    /// Hybrid vector + text lookup returning matching invariants with inline properties.
    pub async fn check(&self, query: &str, k: usize) -> Result<Vec<ScoredKO>, Error> {
        let vec_f64: Vec<f64> = offline_embedding(query)
            .into_iter()
            .map(|x| x as f64)
            .collect();
        self.emb
            .find_similar(FindSimilarParams {
                text: Some(query.to_string()),
                vector: Some(vec_f64),
                type_name: Some(INVARIANT_TYPE.into()),
                k: Some(k.max(1)),
                include_properties: Some(true),
                ..Default::default()
            })
            .await
    }

    /// Detects pairs of semantically similar invariants whose `enforcement` policy disagrees.
    pub async fn conflicts(&self, threshold: f32) -> Result<Vec<ContradictionRecord>, Error> {
        self.emb
            .list_contradictions(INVARIANT_TYPE, "enforcement", threshold, 50, None)
            .await
    }
}
