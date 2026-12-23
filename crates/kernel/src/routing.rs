//! Deterministic retrieval intent selection, independent of model inference.
use crate::KOID;
use aho_corasick::AhoCorasick;
use std::collections::{BTreeMap, BTreeSet};

pub const MAX_ROUTE_SEEDS: usize = 16;
const MAX_ALIASES: usize = 1024;
const MAX_ALIAS_BYTES: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteMode {
    Auto,
    Exact,
    Vector,
    Hybrid,
    Graph,
    HybridPlusGraph,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Route {
    Exact { seed: KOID },
    VectorOnly,
    Hybrid,
    GraphOnly { seed_ids: Vec<KOID>, max_hops: u8 },
    HybridPlusGraph { seed_ids: Vec<KOID>, max_hops: u8 },
}

pub struct QueryHint<'a> {
    pub raw_query: &'a str,
    pub requested: RouteMode,
    /// Exact IDs resolved against current readable objects.
    pub exact_ids: &'a [KOID],
    /// Resolved, unambiguous aliases or explicit caller-selected seeds.
    pub linked_entities: &'a [KOID],
    pub relation: Option<&'a str>,
}

impl Route {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Exact { .. } => "exact",
            Self::VectorOnly => "vector",
            Self::Hybrid => "hybrid",
            Self::GraphOnly { .. } => "graph",
            Self::HybridPlusGraph { .. } => "hybrid_plus_graph",
        }
    }
}

fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase)
        .collect()
}

fn structural_cue(text: &str) -> bool {
    let tokens = words(text);
    tokens.iter().any(|word| {
        matches!(
            word.as_str(),
            "lineage"
                | "superseded"
                | "supersedes"
                | "replaced"
                | "replacement"
                | "predecessor"
                | "successor"
        )
    }) || tokens.windows(2).any(|pair| {
        matches!(
            (pair[0].as_str(), pair[1].as_str()),
            ("linked", "to") | ("owned", "by")
        )
    })
}

fn relational_cue(text: &str) -> bool {
    words(text).iter().any(|word| {
        matches!(
            word.as_str(),
            "relationship"
                | "relationships"
                | "related"
                | "connected"
                | "depends"
                | "dependency"
                | "dependencies"
                | "parent"
                | "child"
                | "children"
                | "linked"
                | "owned"
                | "owns"
                | "reports"
                | "neighbor"
                | "neighbors"
                | "both"
                | "same"
                | "compare"
                | "compared"
                | "comparison"
                | "earlier"
                | "later"
                | "older"
                | "younger"
                | "longer"
                | "mother"
                | "father"
                | "grandmother"
                | "grandfather"
                | "spouse"
                | "husband"
                | "wife"
                | "sibling"
                | "brother"
                | "sister"
                | "director"
                | "performer"
                | "producer"
                | "composer"
                | "author"
                | "creator"
                | "founder"
                | "inventor"
                | "born"
                | "died"
                | "paternal"
                | "maternal"
                | "superseded"
                | "supersedes"
                | "lineage"
                | "replaced"
        )
    })
}

fn unique_seeds<'a>(ids: impl IntoIterator<Item = &'a KOID>) -> Vec<KOID> {
    let mut seen = BTreeSet::new();
    ids.into_iter()
        .copied()
        .filter(|id| seen.insert(*id))
        .take(MAX_ROUTE_SEEDS)
        .collect()
}

fn exact_lookup(text: &str, seed: KOID) -> bool {
    let id = seed.to_hex();
    let tokens = words(text);
    tokens == [id.clone()]
        || matches!(tokens.as_slice(), [verb, value] if ["get", "lookup", "show"].contains(&verb.as_str()) && value == &id)
}

pub fn exact_ids(text: &str) -> Vec<KOID> {
    words(text)
        .into_iter()
        .filter(|word| word.len() == 32 && word.bytes().all(|b| b.is_ascii_hexdigit()))
        .filter_map(|word| KOID::from_hex(&word).ok())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// The default is hybrid. Exact lookup and graph-only require stronger evidence
/// than alias co-occurrence; explicit overrides require resolved seeds.
pub fn decide(hint: &QueryHint<'_>) -> Route {
    let seeds = unique_seeds(hint.exact_ids.iter().chain(hint.linked_entities));
    match hint.requested {
        RouteMode::Vector => return Route::VectorOnly,
        RouteMode::Hybrid => return Route::Hybrid,
        RouteMode::Exact if seeds.len() == 1 => return Route::Exact { seed: seeds[0] },
        RouteMode::Graph if !seeds.is_empty() => {
            return Route::GraphOnly {
                seed_ids: seeds,
                max_hops: 1,
            }
        }
        RouteMode::HybridPlusGraph if !seeds.is_empty() => {
            return Route::HybridPlusGraph {
                seed_ids: seeds,
                max_hops: 1,
            }
        }
        RouteMode::Auto => {}
        _ => return Route::Hybrid,
    }
    if hint.exact_ids.len() == 1 && seeds.len() == 1 {
        if hint.relation.is_some() {
            return Route::GraphOnly {
                seed_ids: seeds,
                max_hops: 1,
            };
        }
        if exact_lookup(hint.raw_query, seeds[0]) {
            return Route::Exact { seed: seeds[0] };
        }
    }
    if seeds.len() == 1 && structural_cue(hint.raw_query) {
        return Route::GraphOnly {
            seed_ids: seeds,
            max_hops: 1,
        };
    }
    // Automatic semantic and natural-language retrieval starts with hybrid.
    Route::Hybrid
}

/// Refine an automatic Hybrid decision after the first retrieval. Top-hit seeds
/// must be distinct, current caller-visible objects with readable graph edges.
/// The result preserves query seed order, then retrieval order, and bounds expansion.
pub fn refine_after_hybrid(hint: &QueryHint<'_>, graph_backed_hits: &[KOID]) -> Route {
    let initial = decide(hint);
    if hint.requested != RouteMode::Auto || initial != Route::Hybrid {
        return initial;
    }
    let query_seeds = unique_seeds(hint.exact_ids.iter().chain(hint.linked_entities));
    let hit_seeds = unique_seeds(graph_backed_hits.iter());
    let seeds = unique_seeds(query_seeds.iter().chain(hit_seeds.iter()));
    let linked_evidence = query_seeds.len() >= 2 || hit_seeds.len() >= 2;
    let relationship_intent =
        hint.relation.is_some() || relational_cue(hint.raw_query) || structural_cue(hint.raw_query);
    if !seeds.is_empty() && (linked_evidence || relationship_intent) {
        Route::HybridPlusGraph {
            seed_ids: seeds,
            max_hops: 1,
        }
    } else {
        Route::Hybrid
    }
}

/// A bounded Aho-Corasick index of caller-visible object names and aliases.
/// Ambiguous labels never resolve; whole-word matching avoids substring links.
pub struct AliasIndex {
    matcher: Option<AhoCorasick>,
    ids: Vec<Option<KOID>>,
}

impl AliasIndex {
    pub fn new<'a>(aliases: impl IntoIterator<Item = (KOID, &'a str)>) -> Result<Self, String> {
        let mut patterns: BTreeMap<String, Option<KOID>> = BTreeMap::new();
        for (i, (id, label)) in aliases.into_iter().enumerate() {
            if i >= MAX_ALIASES {
                return Err("too many route aliases".into());
            }
            let label = label.trim().to_lowercase();
            if label.is_empty() || label.len() > MAX_ALIAS_BYTES {
                continue;
            }
            patterns
                .entry(label)
                .and_modify(|previous| {
                    if *previous != Some(id) {
                        *previous = None;
                    }
                })
                .or_insert(Some(id));
        }
        let matcher = if patterns.is_empty() {
            None
        } else {
            Some(AhoCorasick::new(patterns.keys()).map_err(|e| format!("route alias index: {e}"))?)
        };
        Ok(Self {
            matcher,
            ids: patterns.into_values().collect(),
        })
    }

    pub fn resolve(&self, query: &str) -> Vec<KOID> {
        let text = query.to_lowercase();
        let Some(matcher) = &self.matcher else {
            return Vec::new();
        };
        let mut matches: Vec<_> = matcher
            .find_overlapping_iter(&text)
            .filter(|m| {
                let before = text[..m.start()].chars().next_back();
                let after = text[m.end()..].chars().next();
                !before.is_some_and(|c| c.is_alphanumeric() || c == '_')
                    && !after.is_some_and(|c| c.is_alphanumeric() || c == '_')
            })
            .collect();
        matches.sort_by_key(|m| (m.start(), std::cmp::Reverse(m.end())));
        let mut end = 0;
        let mut ids = BTreeSet::new();
        for matched in matches {
            if matched.start() < end {
                continue;
            }
            end = matched.end();
            if let Some(id) = self.ids[matched.pattern().as_usize()] {
                ids.insert(id);
            }
        }
        ids.into_iter().collect()
    }
}
