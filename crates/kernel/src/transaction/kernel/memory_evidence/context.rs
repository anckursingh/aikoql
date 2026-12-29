//! Bounded chronology and explicit entity bridges over current owner-visible evidence.
use super::*;

#[derive(Clone, Debug, serde::Deserialize)]
#[serde(default)]
pub struct MemoryContextQuery {
    pub anchor_koid: String,
    pub max_hops: usize,
    pub max_nodes: usize,
    pub entity_branches: usize,
    pub observed_from_ms: Option<u64>,
    pub observed_before_ms: Option<u64>,
}

impl Default for MemoryContextQuery {
    fn default() -> Self {
        Self {
            anchor_koid: String::new(),
            max_hops: 2,
            max_nodes: 16,
            entity_branches: 2,
            observed_from_ms: None,
            observed_before_ms: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryContextRelation {
    Anchor,
    Previous,
    Next,
    SameTime,
    SharedEntity,
}

#[derive(Clone, Debug)]
pub struct MemoryContextNode {
    pub evidence: KnowledgeObject,
    pub source_key: String,
    pub parent_koid: Option<KOID>,
    pub relation: MemoryContextRelation,
    pub hop: usize,
    pub shared_entities: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct MemoryContextResult {
    pub nodes: Vec<MemoryContextNode>,
}

struct TemporalRecord {
    ko: KnowledgeObject,
    source: String,
    observed: u64,
    entities: BTreeMap<String, String>,
}

impl TemporalRecord {
    fn from_object(ko: KnowledgeObject, query: &MemoryContextQuery) -> Option<Self> {
        let observed = int_value(&ko.properties, "observed_at_ms")?;
        if query.observed_from_ms.is_some_and(|at| observed < at)
            || query.observed_before_ms.is_some_and(|at| observed >= at)
        {
            return None;
        }
        text_value(&ko.properties, "content")?;
        let source = text_value(&ko.properties, "source_id")?.to_owned();
        let entities = match ko.properties.get("entities") {
            Some(Value::List(values)) => values
                .iter()
                .filter_map(|value| match value {
                    Value::Text(label) if label.trim().chars().count() >= 3 => {
                        Some((label.trim().to_lowercase(), label.clone()))
                    }
                    _ => None,
                })
                .collect(),
            _ => BTreeMap::new(),
        };
        Some(Self {
            ko,
            source,
            observed,
            entities,
        })
    }
}

struct TemporalGraph {
    records: Vec<TemporalRecord>,
    sources: BTreeMap<String, Vec<usize>>,
    by_entity: BTreeMap<String, Vec<usize>>,
    positions: Vec<usize>,
}

struct Link {
    target: usize,
    relation: MemoryContextRelation,
    entities: Vec<String>,
}

impl TemporalGraph {
    fn new(mut records: Vec<TemporalRecord>) -> Self {
        records.sort_by(|a, b| a.observed.cmp(&b.observed).then(a.ko.koid.cmp(&b.ko.koid)));
        let mut sources: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        let mut by_entity: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        let mut positions = Vec::new();
        for (i, record) in records.iter().enumerate() {
            let chain = sources.entry(record.source.clone()).or_default();
            positions.push(chain.len());
            chain.push(i);
            for key in record.entities.keys() {
                by_entity.entry(key.clone()).or_default().push(i);
            }
        }
        Self {
            records,
            sources,
            by_entity,
            positions,
        }
    }

    fn chronological_links(&self, index: usize) -> Vec<Link> {
        let chain = &self.sources[&self.records[index].source];
        let pos = self.positions[index];
        let mut links = Vec::new();
        if pos > 0 {
            links.push(Link {
                target: chain[pos - 1],
                relation: if self.records[chain[pos - 1]].observed == self.records[index].observed {
                    MemoryContextRelation::SameTime
                } else {
                    MemoryContextRelation::Previous
                },
                entities: vec![],
            });
        }
        if pos + 1 < chain.len() {
            links.push(Link {
                target: chain[pos + 1],
                relation: if self.records[chain[pos + 1]].observed == self.records[index].observed {
                    MemoryContextRelation::SameTime
                } else {
                    MemoryContextRelation::Next
                },
                entities: vec![],
            });
        }
        links
    }

    fn entity_links(
        &self,
        index: usize,
        limit: usize,
        visited: &HashSet<usize>,
        budget: &mut usize,
    ) -> KResult<Vec<Link>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let origin = &self.records[index];
        let mut shared: BTreeMap<usize, usize> = BTreeMap::new();
        for key in origin.entities.keys() {
            if let Some(matches) = self.by_entity.get(key) {
                for &target in matches {
                    if *budget == 0 {
                        return Err(invalid("memory entity bridge budget exceeded; narrow the time window or disable bridges"));
                    }
                    *budget -= 1;
                    if !visited.contains(&target) && self.records[target].source != origin.source {
                        *shared.entry(target).or_default() += 1;
                    }
                }
            }
        }
        let mut ranked: Vec<_> = shared.into_iter().collect();
        ranked.sort_by(|(a, aa), (b, bb)| {
            bb.cmp(aa)
                .then(
                    self.records[*a]
                        .observed
                        .abs_diff(origin.observed)
                        .cmp(&self.records[*b].observed.abs_diff(origin.observed)),
                )
                .then(self.records[*a].ko.koid.cmp(&self.records[*b].ko.koid))
        });
        let mut sources = HashSet::new();
        Ok(ranked
            .into_iter()
            .filter(|(target, _)| sources.insert(self.records[*target].source.clone()))
            .take(limit)
            .map(|(target, _)| Link {
                target,
                relation: MemoryContextRelation::SharedEntity,
                entities: origin
                    .entities
                    .iter()
                    .filter(|(key, _)| self.records[target].entities.contains_key(*key))
                    .map(|(_, label)| label.clone())
                    .collect(),
            })
            .collect())
    }

    fn walk(&self, anchor: usize, query: &MemoryContextQuery) -> KResult<MemoryContextResult> {
        let make_node =
            |target: usize, parent_koid: Option<KOID>, relation, hop, shared_entities| {
                MemoryContextNode {
                    evidence: self.records[target].ko.clone(),
                    source_key: source_identity(&self.records[target].source),
                    parent_koid,
                    relation,
                    hop,
                    shared_entities,
                }
            };
        let mut nodes = vec![make_node(
            anchor,
            None,
            MemoryContextRelation::Anchor,
            0,
            vec![],
        )];
        let mut visited = HashSet::from([anchor]);
        let mut queue = VecDeque::from([(anchor, 0)]);
        let mut bridge_budget = 250_000usize;
        while let Some((index, hop)) = queue.pop_front() {
            if hop >= query.max_hops || nodes.len() >= query.max_nodes {
                continue;
            }
            let mut links = self.chronological_links(index);
            links.extend(self.entity_links(
                index,
                query.entity_branches,
                &visited,
                &mut bridge_budget,
            )?);
            for link in links {
                if nodes.len() >= query.max_nodes {
                    break;
                }
                if !visited.insert(link.target) {
                    continue;
                }
                nodes.push(make_node(
                    link.target,
                    Some(self.records[index].ko.koid),
                    link.relation,
                    hop + 1,
                    link.entities,
                ));
                queue.push_back((link.target, hop + 1));
            }
        }
        Ok(MemoryContextResult { nodes })
    }
}

impl Kernel {
    fn collect_temporal_records(
        &self,
        subject: &Subject,
        query: &MemoryContextQuery,
    ) -> KResult<Vec<TemporalRecord>> {
        let mut records = Vec::new();
        let mut bytes = 0usize;
        let now = self.clock.millis();
        let fresh = AuthManager::load(&self.repo)?;
        let mut fresh_masker = fresh.masker(subject);
        let mut masker = self.masker(subject);
        for id in self
            .repo
            .scan_tenant_type(subject.tenant.as_deref(), MEMORY_EVIDENCE_TYPE)?
        {
            let Some(mut ko) =
                self.readable_object(subject, &mut masker, MEMORY_EVIDENCE_TYPE, &id)?
            else {
                continue;
            };
            if ko.security.owner != subject.name
                || ko.metadata.tenant != subject.tenant
                || !ko.valid_at(now)
                || !self.memory_writer_recorded(&id)?
                || fresh.authorize(subject, &ko, Action::Read).is_err()
            {
                continue;
            }
            fresh_masker.apply(&mut ko);
            let size = codec::encode_ko(&ko).len();
            if let Some(record) = TemporalRecord::from_object(ko, query) {
                bytes = bytes.saturating_add(size);
                if records.len() >= MAX_RECORDS || bytes > MAX_SCAN_BYTES {
                    return Err(invalid("memory chronology exceeds scan capacity"));
                }
                records.push(record);
            }
        }
        Ok(records)
    }

    /// Walk observed temporal neighbors and exact, explicit entity labels. Links are retrieval
    /// context and do not infer causal relationships or independently verify evidence.
    pub fn walk_memory_context(
        &self,
        subject: Subject,
        query: &MemoryContextQuery,
    ) -> KResult<MemoryContextResult> {
        if query.max_hops > 4
            || query.max_nodes == 0
            || query.max_nodes > 100
            || query.entity_branches > 4
            || query
                .observed_from_ms
                .zip(query.observed_before_ms)
                .is_some_and(|(a, b)| a >= b)
        {
            return Err(invalid("invalid memory context bounds"));
        }
        let anchor = KOID::from_hex(&query.anchor_koid)?;
        for _ in 0..4 {
            let head = self.journal_head()?;
            let generation = self.memory_auth_generation.load(Ordering::Acquire);
            let graph = TemporalGraph::new(self.collect_temporal_records(&subject, query)?);
            let result = graph
                .records
                .iter()
                .position(|record| record.ko.koid == anchor)
                .map(|index| graph.walk(index, query));
            if self.journal_head()? == head
                && self.memory_auth_generation.load(Ordering::Acquire) == generation
            {
                return result.ok_or(KError::NotFound(anchor))?;
            }
        }
        Err(KError::Retryable(
            "memory chronology changed during lookup".into(),
        ))
    }
}

#[cfg(test)]
pub(super) fn oracle_entity_links_for_test(
    objects: Vec<KnowledgeObject>,
    query: &MemoryContextQuery,
    anchor: KOID,
    limit: usize,
) -> KResult<Vec<KOID>> {
    let records: Vec<TemporalRecord> = objects
        .into_iter()
        .filter_map(|ko| TemporalRecord::from_object(ko, query))
        .collect();
    let graph = TemporalGraph::new(records);
    let anchor_idx = graph
        .records
        .iter()
        .position(|r| r.ko.koid == anchor)
        .ok_or(KError::NotFound(anchor))?;
    let visited = HashSet::from([anchor_idx]);
    let mut budget = 250_000usize;
    let links = graph.entity_links(anchor_idx, limit, &visited, &mut budget)?;
    Ok(links
        .into_iter()
        .map(|l| graph.records[l.target].ko.koid)
        .collect())
}
