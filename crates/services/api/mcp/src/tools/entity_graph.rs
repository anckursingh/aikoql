//! Memories linked by the entities they mention, and a personalised PageRank over those links. A bridge question needs
//! two memories that share no words with the question but share an entity with each other; starting from the best
//! memories and the question's own entities, the walk reaches the second one.
//!
//! An entity is its hash (`entity_key`): the graph needs equality, not names, and an integer property is invisible to
//! every text path (BM25, the embedder, the reranker) that a text property would feed.

use aikoql_kernel::{KnowledgeObject, Value, KOID};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

/// The id of an entity: the hash of its normalised name, or `None` for a name with nothing in it. 63 bits, so it fits
/// the signed integer property it is stored in.
pub(crate) fn entity_key(name: &str) -> Option<i64> {
    let n = aikoql_semantic::normalize_entity(name);
    (!n.is_empty()).then(|| fnv1a(&n))
}

/// The id of an extraction model, stored beside its entities so a model change re-extracts.
pub(crate) fn model_key(model_id: &str) -> i64 {
    fnv1a(model_id)
}

fn fnv1a(s: &str) -> i64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
    }
    (h & i64::MAX as u64) as i64
}

/// Property names the entities of a memory are stored under: the entity ids, and the extraction model they came from.
pub(crate) const ENTITIES: &str = "entities";
pub(crate) const ENTITIES_MODEL: &str = "entities_model";

/// The entity ids stored on a memory, if they came from the model `model`.
pub(crate) fn stored_entities(ko: &KnowledgeObject, model: i64) -> Option<Vec<i64>> {
    if ko.properties.get(ENTITIES_MODEL) != Some(&Value::Int(model)) {
        return None;
    }
    match ko.properties.get(ENTITIES) {
        Some(Value::List(xs)) => Some(
            xs.iter()
                .filter_map(|v| match v {
                    Value::Int(i) => Some(*i),
                    _ => None,
                })
                .collect(),
        ),
        _ => None,
    }
}

/// How far a walk restarts toward its seeds, and how many steps it takes: the values the benchmark was run with.
const ALPHA: f32 = 0.5;
const STEPS: usize = 20;
/// A memory seed counts half as much as a question entity, as in the benchmark.
const MEMORY_SEED: f32 = 0.5;

pub(crate) struct EntityGraph {
    memories: Vec<KOID>,
    at: HashMap<KOID, usize>,
    entities: HashMap<i64, usize>,
    /// Node ids: memories first, then entities. Undirected, one edge per (memory, entity).
    adj: Vec<Vec<usize>>,
}

impl EntityGraph {
    /// One memory per entry, with the entity ids it mentions.
    pub(crate) fn build(memories: impl IntoIterator<Item = (KOID, Vec<i64>)>) -> Self {
        let rows: Vec<(KOID, Vec<i64>)> = memories.into_iter().collect();
        let m = rows.len();
        let mut g = EntityGraph {
            memories: rows.iter().map(|(k, _)| *k).collect(),
            at: rows.iter().enumerate().map(|(i, (k, _))| (*k, i)).collect(),
            entities: HashMap::new(),
            adj: vec![Vec::new(); m],
        };
        for (i, (_, ents)) in rows.iter().enumerate() {
            for e in ents {
                let next = m + g.entities.len();
                let node = *g.entities.entry(*e).or_insert(next);
                if node == g.adj.len() {
                    g.adj.push(Vec::new());
                }
                if !g.adj[i].contains(&node) {
                    g.adj[i].push(node);
                    g.adj[node].push(i);
                }
            }
        }
        g
    }

    /// Memories ranked by personalised PageRank from `seeds` (memories) and `question_entities`, best first, the seeds
    /// themselves left out unless `keep_seeds`. A seed or entity the graph does not hold is ignored; with nothing to start from, nothing
    /// is returned.
    pub(crate) fn rank(
        &self,
        seeds: &[KOID],
        question_entities: &[i64],
        limit: usize,
        keep_seeds: bool,
    ) -> Vec<KOID> {
        let n = self.adj.len();
        let mut p0 = vec![0f32; n];
        for e in question_entities {
            if let Some(&node) = self.entities.get(e) {
                p0[node] += 1.0;
            }
        }
        for s in seeds {
            if let Some(&node) = self.at.get(s) {
                p0[node] += MEMORY_SEED;
            }
        }
        let total: f32 = p0.iter().sum();
        if total == 0.0 {
            return Vec::new();
        }
        p0.iter_mut().for_each(|x| *x /= total);
        let mut p = p0.clone();
        let mut next = vec![0.0; n];
        for _ in 0..STEPS {
            for (value, start) in next.iter_mut().zip(&p0) {
                *value = ALPHA * start;
            }
            for (i, nbrs) in self.adj.iter().enumerate() {
                if nbrs.is_empty() || p[i] == 0.0 {
                    continue;
                }
                let share = (1.0 - ALPHA) * p[i] / nbrs.len() as f32;
                for &j in nbrs {
                    next[j] += share;
                }
            }
            std::mem::swap(&mut p, &mut next);
        }
        let mut order: Vec<usize> = (0..self.memories.len())
            .filter(|&i| p[i] > 0.0 && (keep_seeds || !seeds.contains(&self.memories[i])))
            .collect();
        order.sort_by(|&a, &b| p[b].total_cmp(&p[a]).then(a.cmp(&b)));
        order
            .into_iter()
            .take(limit)
            .map(|i| self.memories[i])
            .collect()
    }
}

/// The graph over the memories one caller may read, for one question: the memories themselves (so a memory the walk
/// reaches can be returned), the question's entities, and how many memories carry entities at all.
pub(crate) struct EntityLeg {
    graph: Arc<EntityGraph>,
    kos: HashMap<KOID, KnowledgeObject>,
    question: Vec<i64>,
    pub(crate) with_entities: usize,
    pub(crate) total: usize,
}

/// Cache topology only, keyed by the exact authorized, masked graph inputs.
/// Every call still performs the current access-checked scan and keeps only
/// its own knowledge objects. A policy, expiry or entity change therefore
/// cannot reuse an obsolete topology containing unreadable memories.
#[derive(Default)]
struct TopologyCache {
    entry: Mutex<Option<([u8; 32], Arc<EntityGraph>)>>,
}

impl TopologyCache {
    fn graph(&self, rows: Vec<(KOID, Vec<i64>)>, model: i64) -> Arc<EntityGraph> {
        const MAX_MEMORIES: usize = 50_000;
        const MAX_EDGES: usize = 500_000;
        if rows.len() > MAX_MEMORIES
            || rows
                .iter()
                .map(|(_, entities)| entities.len())
                .sum::<usize>()
                > MAX_EDGES
        {
            return Arc::new(EntityGraph::build(rows));
        }
        let mut digest = Sha256::new();
        digest.update(model.to_le_bytes());
        for (koid, entities) in &rows {
            digest.update(koid.as_bytes());
            digest.update((entities.len() as u64).to_le_bytes());
            for entity in entities {
                digest.update(entity.to_le_bytes());
            }
        }
        let key: [u8; 32] = digest.finalize().into();
        if let Ok(entry) = self.entry.lock() {
            if let Some((cached_key, graph)) = &*entry {
                if *cached_key == key {
                    return Arc::clone(graph);
                }
            }
        }
        let graph = Arc::new(EntityGraph::build(rows));
        if let Ok(mut entry) = self.entry.lock() {
            *entry = Some((key, Arc::clone(&graph)));
        }
        graph
    }
}

impl EntityLeg {
    /// `memories` are what the caller may read (already masked for access, session and trust): only these carry the walk.
    pub(crate) fn new(memories: Vec<KnowledgeObject>, model: i64, question: Vec<i64>) -> Self {
        let total = memories.len();
        let mut with_entities = 0;
        let rows: Vec<(KOID, Vec<i64>)> = memories
            .iter()
            .map(|ko| {
                let ents = stored_entities(ko, model).unwrap_or_default();
                with_entities += usize::from(!ents.is_empty());
                (ko.koid, ents)
            })
            .collect();
        static CACHE: OnceLock<TopologyCache> = OnceLock::new();
        EntityLeg {
            graph: CACHE.get_or_init(TopologyCache::default).graph(rows, model),
            kos: memories.into_iter().map(|ko| (ko.koid, ko)).collect(),
            question,
            with_entities,
            total,
        }
    }

    /// Up to `limit` memories by walk score from `seeds` and the question's entities, best first.
    pub(crate) fn ranked(&self, seeds: &[KOID], limit: usize, keep_seeds: bool) -> Vec<KOID> {
        self.graph.rank(seeds, &self.question, limit, keep_seeds)
    }

    pub(crate) fn ko(&self, koid: &KOID) -> Option<&KnowledgeObject> {
        self.kos.get(koid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k(n: u8) -> KOID {
        KOID([n; aikoql_kernel::knowledge::kom::KOID_LEN])
    }

    fn keys(names: &[&str]) -> Vec<i64> {
        names.iter().filter_map(|n| entity_key(n)).collect()
    }

    #[test]
    fn two_spellings_of_a_name_are_one_entity_and_an_empty_name_is_none() {
        assert_eq!(entity_key("Ed Wood"), entity_key("  ed   WOOD. "));
        assert_ne!(entity_key("Ed Wood"), entity_key("Wood"));
        assert_eq!(entity_key("!!"), None);
        assert!(entity_key("Ed Wood").unwrap() >= 0);
        assert_ne!(model_key("a"), model_key("b"));
    }

    #[test]
    fn identical_authorized_topology_is_reused_and_removed_members_are_not_reused() {
        let cache = TopologyCache::default();
        let rows = vec![
            (k(1), keys(&["shared entity"])),
            (k(2), keys(&["shared entity"])),
        ];
        let first = cache.graph(rows.clone(), 1);
        assert!(Arc::ptr_eq(&first, &cache.graph(rows.clone(), 1)));
        let restricted = cache.graph(vec![rows[0].clone()], 1);
        assert!(!Arc::ptr_eq(&first, &restricted));
        assert!(restricted.rank(&[k(1)], &[], 10, false).is_empty());
        let changed = cache.graph(vec![(k(1), keys(&["another entity"]))], 1);
        assert!(!Arc::ptr_eq(&restricted, &changed));
    }

    // a: "Ed Wood (film)" mentions Bela Lugosi; b: "Bela Lugosi" mentions Dracula; c: unrelated
    fn graph() -> EntityGraph {
        EntityGraph::build([
            (k(1), keys(&["Ed Wood", "Bela Lugosi"])),
            (k(2), keys(&["Bela Lugosi", "Dracula"])),
            (k(3), keys(&["Paris", "Eiffel Tower"])),
        ])
    }

    #[test]
    fn a_memory_that_shares_an_entity_with_the_seed_is_reached_and_an_unrelated_one_is_not() {
        assert_eq!(graph().rank(&[k(1)], &[], 10, false), [k(2)]);
    }

    #[test]
    fn a_question_entity_alone_starts_the_walk() {
        let got = graph().rank(&[], &keys(&["Dracula"]), 10, false);
        assert_eq!(got[0], k(2));
        assert!(!got.contains(&k(3)));
    }

    #[test]
    fn the_seed_is_never_returned_and_the_limit_holds() {
        let g = EntityGraph::build([
            (k(1), keys(&["A b"])),
            (k(2), keys(&["A b"])),
            (k(3), keys(&["A b"])),
        ]);
        let got = g.rank(&[k(1)], &[], 1, false);
        assert_eq!(got.len(), 1);
        assert_ne!(got[0], k(1));
    }

    #[test]
    fn nothing_to_start_from_returns_nothing() {
        assert!(graph().rank(&[], &[], 10, false).is_empty());
        assert!(graph()
            .rank(&[k(9)], &keys(&["Nobody Known"]), 10, false)
            .is_empty());
        assert!(EntityGraph::build([])
            .rank(&[k(1)], &[], 10, false)
            .is_empty());
    }

    #[test]
    fn a_memory_left_out_of_the_build_cannot_carry_the_walk() {
        // b is the bridge between a and c; without b (superseded, forgotten, or not readable by the caller) a reaches nothing
        let with = EntityGraph::build([
            (k(1), keys(&["Ann"])),
            (k(2), keys(&["Ann", "Bob"])),
            (k(3), keys(&["Bob"])),
        ]);
        assert_eq!(with.rank(&[k(1)], &[], 10, false)[0], k(2));
        assert!(with.rank(&[k(1)], &[], 10, false).contains(&k(3)));
        let without = EntityGraph::build([(k(1), keys(&["Ann"])), (k(3), keys(&["Bob"]))]);
        assert!(without.rank(&[k(1)], &[], 10, false).is_empty());
    }

    #[test]
    fn a_duplicate_entity_on_one_memory_and_a_memory_with_no_entities_do_not_break_the_build() {
        let g = EntityGraph::build([
            (k(1), keys(&["Ann", "ann", "ANN"])),
            (k(2), vec![]),
            (k(3), keys(&["Ann"])),
        ]);
        assert_eq!(g.rank(&[k(1)], &[], 10, false), [k(3)]);
    }

    #[test]
    fn fuzz_a_random_graph_never_panics_returns_bounded_distinct_memories_and_is_deterministic() {
        let mut seed = 3u64;
        let mut next = move || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as usize
        };
        for round in 0..30 {
            let m = 1 + next() % 300;
            let rows: Vec<(KOID, Vec<i64>)> = (0..m)
                .map(|i| {
                    let mut id = [0u8; aikoql_kernel::knowledge::kom::KOID_LEN];
                    id[0] = (i >> 8) as u8;
                    id[1] = i as u8;
                    (
                        KOID(id),
                        (0..next() % 8).map(|_| (next() % 60) as i64).collect(),
                    )
                })
                .collect();
            let g = EntityGraph::build(rows.clone());
            let seeds: Vec<KOID> = rows.iter().take(next() % 6).map(|(k, _)| *k).collect();
            let q: Vec<i64> = (0..next() % 4).map(|_| (next() % 80) as i64).collect();
            let limit = next() % 50;
            for keep in [false, true] {
                let a = g.rank(&seeds, &q, limit, keep);
                assert!(a.len() <= limit, "round {round}");
                let distinct: std::collections::HashSet<_> = a.iter().collect();
                assert_eq!(distinct.len(), a.len());
                assert!(keep || a.iter().all(|k| !seeds.contains(k)));
                assert!(
                    a.iter().all(|k| rows.iter().any(|(r, _)| r == k)),
                    "only memories of the graph"
                );
                assert_eq!(
                    a,
                    g.rank(&seeds, &q, limit, keep),
                    "same input, same answer"
                );
            }
        }
    }

    #[test]
    fn keeping_the_seeds_ranks_them_among_the_results() {
        let got = graph().rank(&[k(1)], &[], 10, true);
        assert_eq!(got[0], k(1));
        assert!(got.contains(&k(2)));
    }
}
