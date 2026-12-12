//! The optional type model: asked only about the columns the deterministic detectors left without a type,
//! and told only their names, declared types, masked value shapes and counts, never a value. Its reply is
//! checked against what was asked; a slow, failing or wrong reply drops every suggestion of the run and
//! leaves a warning, so the deterministic result never depends on the model.
//!
//! Shapes are the profile's `patterns` (see `profile::shape`). A value written only in shape characters
//! (`a`, `A`, `9`, punctuation) is its own shape, so a shape holds no more than such a value already shows.

use crate::{SemanticType, SourceInput};
use std::collections::BTreeSet;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

/// The version of what a model is asked and how its reply is read; recorded with every suggestion.
pub const TYPE_PROMPT_VERSION: &str = "1";
/// Most columns in one request.
pub const MODEL_BATCH: usize = 50;
/// Most columns one run asks about; the rest are counted in a warning.
pub const MODEL_MAX_COLUMNS: usize = 1000;
/// Longest table or column name sent, in characters.
const NAME_CHARS: usize = 64;
/// Longest declared type sent, in characters.
const DECLARED_CHARS: usize = 32;
/// Most shapes sent per column.
const MAX_PATTERNS: usize = 5;
/// Longest error text kept from a failed request, in characters.
const ERROR_CHARS: usize = 200;

/// Who answered: recorded with every suggestion. Never an endpoint or a key.
#[derive(Clone, Debug, PartialEq)]
pub struct ModelIdentity {
    pub provider: String,
    pub model: String,
}

/// What a model is told about one column.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct ModelColumn {
    pub id: usize,
    pub name: String,
    pub table: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub declared: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub patterns: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub samples: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub distinct: Option<u64>,
}

/// One type a model names for one column it was asked about.
#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
pub struct ModelSuggestion {
    pub id: usize,
    #[serde(rename = "type")]
    pub semantic_type: String,
}

/// A model that names semantic types. `suggest` may block; the caller bounds it with a deadline.
pub trait TypeModel: Send + Sync {
    fn identity(&self) -> ModelIdentity;
    fn suggest(&self, columns: &[ModelColumn]) -> Result<Vec<ModelSuggestion>, String>;
}

/// A column the model may be asked about: where it is (kept here, never sent) and what is sent.
#[derive(Clone, Debug, PartialEq)]
pub struct GapColumn {
    pub source: String,
    pub container: String,
    pub field: String,
    pub sent: ModelColumn,
}

fn cut(s: &str, n: usize) -> String {
    s.chars().filter(|c| !c.is_control()).take(n).collect()
}

/// The columns without a deterministic type, in source, container and field order. A column whose
/// values were never read (excluded, or not permitted) is sent by name only.
pub fn model_columns(sources: &[SourceInput]) -> Vec<GapColumn> {
    let view = crate::system_columns::Business::of(sources);
    let business = view.inputs(sources);
    let sources = &business[..];
    let mut out = Vec::new();
    for s in sources {
        for c in &s.meta.containers {
            for f in &c.fields {
                let unread = c
                    .profile
                    .as_ref()
                    .is_some_and(|p| p.unprofiled.contains_key(&f.name));
                let profile = f.profile.as_ref().filter(|_| !unread);
                if profile
                    .and_then(|p| p.semantic_types.as_ref())
                    .is_some_and(|t| !t.is_empty())
                {
                    continue;
                }
                let mut sent = ModelColumn {
                    id: out.len(),
                    name: cut(&f.name, NAME_CHARS),
                    table: cut(&c.name, NAME_CHARS),
                    declared: None,
                    patterns: Vec::new(),
                    samples: None,
                    distinct: None,
                };
                if !unread {
                    sent.declared =
                        Some(cut(&f.data_type, DECLARED_CHARS)).filter(|d| !d.is_empty());
                    if let Some(p) = profile {
                        sent.samples = Some(p.samples);
                        sent.distinct = p.distinct;
                        // punctuation alone could be the value itself, and a bare "?" (what the profile
                        // stores for one) says nothing: neither is sent
                        sent.patterns = p
                            .patterns
                            .iter()
                            .flatten()
                            .map(|v| v.value.clone())
                            .filter(|v| v.contains(['A', 'a', '9', '?']) && v != "?")
                            .take(MAX_PATTERNS)
                            .collect();
                    }
                }
                out.push(GapColumn {
                    source: s.name.to_string(),
                    container: c.name.clone(),
                    field: f.name.clone(),
                    sent,
                });
            }
        }
    }
    out
}

/// What asking the model gave: the accepted types by index into the columns asked about, how many
/// requests were made, how many columns were left out by the bound, and the warnings.
#[derive(Clone, Debug, Default)]
pub struct TypeModelRun {
    pub accepted: Vec<(usize, SemanticType)>,
    pub calls: usize,
    pub skipped: usize,
    pub warnings: Vec<String>,
    failed: bool,
}

impl TypeModelRun {
    /// Every request answered in time and every reply was valid.
    pub fn completed(&self) -> bool {
        !self.failed
    }

    fn fail(&mut self, why: String) {
        self.accepted.clear();
        self.failed = true;
        self.warnings.push(format!(
            "the type model's suggestions were dropped: {why}; the deterministic result stands"
        ));
    }
}

/// The reply's suggestions, or why the whole reply is refused: it may only name columns it was asked
/// about, types in the vocabulary, and at most one type per column, as the model is told.
/// A column's id is its index in the columns asked about.
fn check(
    batch: &[ModelColumn],
    reply: Vec<ModelSuggestion>,
) -> Result<Vec<(usize, SemanticType)>, String> {
    if reply.len() > batch.len() {
        return Err(format!(
            "{} suggestions for {} columns",
            reply.len(),
            batch.len()
        ));
    }
    let asked: BTreeSet<usize> = batch.iter().map(|c| c.id).collect();
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for s in reply {
        if !asked.contains(&s.id) {
            return Err("a suggestion names a column that was not asked about".into());
        }
        let t = SemanticType::parse(&s.semantic_type);
        if matches!(t, SemanticType::Other(_)) {
            return Err("a suggestion names a type outside the vocabulary".into());
        }
        if !seen.insert(s.id) {
            return Err("a column was given more than one type".into());
        }
        out.push((s.id, t));
    }
    Ok(out)
}

/// Ask `model` about `columns` in batches, within `budget` in all. Any request that fails, times out or
/// answers outside what was asked drops every suggestion of the run. A request still running at the
/// deadline is left to finish on its own thread; its answer is discarded, and it ends when the
/// provider's own timeout does.
pub fn run_type_model(
    model: Arc<dyn TypeModel>,
    columns: &[GapColumn],
    budget: Duration,
) -> TypeModelRun {
    let deadline = Instant::now() + budget;
    let mut run = TypeModelRun::default();
    let asked = &columns[..columns.len().min(MODEL_MAX_COLUMNS)];
    run.skipped = columns.len() - asked.len();
    if run.skipped > 0 {
        run.warnings.push(format!(
            "{} columns were not sent to the type model: one run asks about at most {MODEL_MAX_COLUMNS}",
            run.skipped
        ));
    }
    for chunk in asked.chunks(MODEL_BATCH) {
        let batch: Vec<ModelColumn> = chunk.iter().map(|c| c.sent.clone()).collect();
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            run.fail("the time budget ran out".into());
            return run;
        };
        let (tx, rx) = mpsc::channel();
        let m = Arc::clone(&model);
        let ask = batch.clone();
        std::thread::spawn(move || {
            // the caller may have stopped waiting; then the answer has nowhere to go
            tx.send(m.suggest(&ask)).ok();
        });
        run.calls += 1;
        let reply = match rx.recv_timeout(left) {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                run.fail(format!("a request failed: {}", cut(&e, ERROR_CHARS)));
                return run;
            }
            Err(_) => {
                run.fail("a request ran past the time budget".into());
                return run;
            }
        };
        match check(&batch, reply) {
            Ok(mut got) => run.accepted.append(&mut got),
            Err(why) => {
                run.fail(why);
                return run;
            }
        }
    }
    run
}
