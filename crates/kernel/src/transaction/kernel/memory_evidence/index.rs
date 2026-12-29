//! Bounded, store-local inverted index for stable, authorized memory snapshots.
use super::*;

const MAX_INDEX_BYTES: usize = 128 * 1024 * 1024;
const MAX_LEXICAL_ROW_BYTES: usize = 1024 * 1024;

#[derive(serde::Serialize, serde::Deserialize)]
struct PersistedLexical {
    version: u64,
    segments: Vec<String>,
}

fn normalized_segments(ko: &KnowledgeObject, lexicon: &mut MemoryLexicon) -> Vec<Vec<String>> {
    let normalize = |text: &str, lexicon: &mut MemoryLexicon| {
        lexical_words(text)
            .map(|word| lexicon.normalize(word))
            .collect()
    };
    let mut segments = Vec::new();
    if let Some(content) = text_value(&ko.properties, "content") {
        segments.push(normalize(content, lexicon));
    }
    if let Some(Value::List(entities)) = ko.properties.get("entities") {
        for entity in entities {
            if let Value::Text(content) = entity {
                segments.push(normalize(content, lexicon));
            }
        }
    }
    segments
}

/// A versioned derived row committed with the immutable evidence and removed on erasure.
pub(in crate::transaction::kernel) fn encode_memory_lexical(
    ko: &KnowledgeObject,
) -> KResult<Option<Vec<u8>>> {
    let row = PersistedLexical {
        version: ko.version,
        segments: normalized_segments(ko, &mut MemoryLexicon::new())
            .into_iter()
            .map(|segment| segment.join(" "))
            .collect(),
    };
    let bytes = serde_json::to_vec(&row).map_err(|e| KError::Codec(e.to_string()))?;
    Ok((bytes.len() <= MAX_LEXICAL_ROW_BYTES).then_some(bytes))
}

pub(super) fn valid_memory_lexical(bytes: &[u8], version: u64) -> bool {
    bytes.len() <= MAX_LEXICAL_ROW_BYTES
        && serde_json::from_slice::<PersistedLexical>(bytes).is_ok_and(|row| row.version == version)
}

const MAX_CACHE_ENTRIES: usize = 64;

#[derive(Default)]
pub(crate) struct MemoryIndexCache {
    entries: Vec<Arc<MemoryIndex>>,
    total_bytes: usize,
}

impl MemoryIndexCache {
    fn get_hit(
        &mut self,
        subject: &Subject,
        head: (u64, [u8; 32]),
        auth_generation: u64,
    ) -> Option<Arc<MemoryIndex>> {
        let pos = self.entries.iter().position(|entry| {
            entry.subject == *subject
                && entry.head == head
                && entry.auth_generation == auth_generation
        })?;
        // Move hit to the back (most recently used).
        let entry = self.entries.remove(pos);
        let cloned = entry.clone();
        self.entries.push(entry);
        Some(cloned)
    }

    fn remove_subject(&mut self, subject: &Subject) {
        if let Some(pos) = self.entries.iter().position(|e| e.subject == *subject) {
            let old = self.entries.remove(pos);
            self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
        }
    }

    fn insert(&mut self, index: Arc<MemoryIndex>) {
        // Never retain a single index larger than the shared cache budget.
        if index.bytes > MAX_INDEX_BYTES {
            return;
        }
        self.remove_subject(&index.subject);
        while !self.entries.is_empty()
            && (self.total_bytes.saturating_add(index.bytes) > MAX_INDEX_BYTES
                || self.entries.len() >= MAX_CACHE_ENTRIES)
        {
            let evicted = self.entries.remove(0);
            self.total_bytes = self.total_bytes.saturating_sub(evicted.bytes);
        }
        self.total_bytes = self.total_bytes.saturating_add(index.bytes);
        self.entries.push(index);
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct MemorySearchDiagnostics {
    pub cache_hit: bool,
    pub indexed: bool,
    pub records_indexed: usize,
    pub postings_examined: usize,
    pub vectors_scored: usize,
    pub materialized: usize,
    pub persisted_lexical_rows: usize,
}

#[derive(Clone, Debug)]
pub struct MemorySearchResult {
    pub sources: Vec<MemorySourceHit>,
    pub diagnostics: MemorySearchDiagnostics,
}

struct Passage {
    id: KOID,
    version: u64,
    observed: Option<u64>,
    valid_from: Option<u64>,
    valid_to: Option<u64>,
    segments: Vec<Vec<u32>>,
    length: usize,
    vector: Option<MemoryVector>,
}

struct Source {
    id: String,
    key: String,
    start: usize,
    end: usize,
}

struct MemoryIndex {
    subject: Subject,
    head: (u64, [u8; 32]),
    auth_generation: u64,
    dictionary: HashMap<String, u32>,
    postings: Vec<Vec<(usize, usize)>>,
    passages: Vec<Passage>,
    sources: Vec<Source>,
    models: HashMap<(String, usize), Vec<usize>>,
    bytes: usize,
    persisted_lexical_rows: usize,
}

#[derive(Default)]
struct Selected {
    source_ids: Vec<usize>,
    records: Vec<usize>,
    offsets: Vec<usize>,
    positions: Vec<Option<usize>>,
}

struct RankedSource {
    source: usize,
    score: f32,
    passages: Vec<usize>,
}

impl MemoryIndex {
    fn new(subject: Subject, head: (u64, [u8; 32]), auth_generation: u64) -> Self {
        Self {
            subject,
            head,
            auth_generation,
            dictionary: HashMap::new(),
            postings: Vec::new(),
            passages: Vec::new(),
            sources: Vec::new(),
            models: HashMap::new(),
            bytes: 0,
            persisted_lexical_rows: 0,
        }
    }

    fn intern(&mut self, text: &str) -> u32 {
        if let Some(id) = self.dictionary.get(text) {
            return *id;
        }
        let id = self.postings.len() as u32;
        self.bytes = self.bytes.saturating_add(text.len() + 96);
        self.dictionary.insert(text.to_owned(), id);
        self.postings.push(Vec::new());
        id
    }

    fn append_passage(
        &mut self,
        ko: KnowledgeObject,
        persisted: Option<Vec<u8>>,
        lexicon: &mut MemoryLexicon,
    ) {
        let id = self.passages.len();
        let cached = persisted
            .filter(|bytes| bytes.len() <= MAX_LEXICAL_ROW_BYTES)
            .and_then(|bytes| serde_json::from_slice::<PersistedLexical>(&bytes).ok())
            .filter(|row| row.version == ko.version);
        let segments: Vec<Vec<u32>> = match cached {
            Some(row) => {
                self.persisted_lexical_rows += 1;
                row.segments
                    .iter()
                    .map(|segment| {
                        segment
                            .split_ascii_whitespace()
                            .map(|word| self.intern(word))
                            .collect()
                    })
                    .collect()
            }
            None => normalized_segments(&ko, lexicon)
                .iter()
                .map(|segment| segment.iter().map(|word| self.intern(word)).collect())
                .collect(),
        };
        let mut counts = HashMap::new();
        for token in segments.iter().flatten() {
            *counts.entry(*token).or_insert(0usize) += 1;
        }
        for (term, tf) in counts {
            self.postings[term as usize].push((id, tf));
            // Include allocator growth headroom for postings.
            self.bytes = self.bytes.saturating_add(32);
        }
        let length = segments.iter().map(Vec::len).sum::<usize>();
        self.bytes = self
            .bytes
            .saturating_add(length.saturating_mul(8) + segments.len().saturating_mul(48) + 256);
        let observed = int_value(&ko.properties, "observed_at_ms");
        let (valid_from, valid_to) = (ko.valid_from(), ko.valid_to());
        let vector = match ko.semantic {
            Some(semantic) => semantic
                .embedding_model
                .zip(semantic.embedding)
                .map(|(model, values)| MemoryVector { model, values }),
            None => None,
        };
        if let Some(v) = &vector {
            self.models
                .entry((v.model.clone(), v.values.len()))
                .or_default()
                .push(id);
            self.bytes = self
                .bytes
                .saturating_add(v.model.len() * 2 + v.values.len() * 4 + 128);
        }
        self.passages.push(Passage {
            id: ko.koid,
            version: ko.version,
            observed,
            valid_from,
            valid_to,
            segments,
            length,
            vector,
        });
    }

    fn add_source(
        &mut self,
        source_id: String,
        records: Vec<(KnowledgeObject, Option<Vec<u8>>)>,
        lexicon: &mut MemoryLexicon,
    ) -> bool {
        let start = self.passages.len();
        self.bytes = self.bytes.saturating_add(source_id.len() + 192);
        for (ko, persisted) in records {
            self.append_passage(ko, persisted, lexicon);
            if self.bytes > MAX_INDEX_BYTES {
                return false;
            }
        }
        self.sources.push(Source {
            key: source_identity(&source_id),
            id: source_id,
            start,
            end: self.passages.len(),
        });
        self.bytes <= MAX_INDEX_BYTES
    }

    fn select(&self, query: &MemoryEvidenceQuery, now: u64) -> Selected {
        let mut result = Selected {
            positions: vec![None; self.passages.len()],
            offsets: vec![0],
            ..Default::default()
        };
        for (s, source) in self.sources.iter().enumerate() {
            if query.source_id.as_ref().is_some_and(|id| id != &source.id)
                || query
                    .source_key
                    .as_ref()
                    .is_some_and(|key| key != &source.key)
            {
                continue;
            }
            let start = result.records.len();
            for i in source.start..source.end {
                let p = &self.passages[i];
                if p.valid_from.is_some_and(|at| at > now) || p.valid_to.is_some_and(|at| at <= now)
                {
                    continue;
                }
                if query
                    .observed_from_ms
                    .is_some_and(|at| p.observed.is_none_or(|t| t < at))
                    || query
                        .observed_before_ms
                        .is_some_and(|at| p.observed.is_none_or(|t| t >= at))
                {
                    continue;
                }
                result.positions[i] = Some(result.records.len());
                result.records.push(i);
            }
            if result.records.len() > start {
                result.source_ids.push(s);
                result.offsets.push(result.records.len());
            }
        }
        result
    }

    fn passage_terms(
        &self,
        selected: &Selected,
        terms: &BTreeSet<String>,
        diagnostics: &mut MemorySearchDiagnostics,
    ) -> Vec<Terms> {
        let mut docs: Vec<_> = selected
            .records
            .iter()
            .map(|&i| Terms {
                length: self.passages[i].length,
                ..Default::default()
            })
            .collect();
        for term in terms {
            let Some(ids) = term
                .split(PHRASE_SEPARATOR)
                .map(|word| self.dictionary.get(word).copied())
                .collect::<Option<Vec<_>>>()
            else {
                continue;
            };
            for &(record, tf) in &self.postings[ids[0] as usize] {
                diagnostics.postings_examined += 1;
                let Some(pos) = selected.positions[record] else {
                    continue;
                };
                let count = if ids.len() == 1 {
                    tf
                } else {
                    self.passages[record]
                        .segments
                        .iter()
                        .map(|tokens| {
                            tokens
                                .windows(ids.len())
                                .filter(|window| *window == ids.as_slice())
                                .count()
                        })
                        .sum()
                };
                if count > 0 {
                    docs[pos].frequencies.insert(term.clone(), count);
                }
            }
        }
        docs
    }

    fn dense_channels(
        &self,
        selected: &Selected,
        query: &MemoryEvidenceQuery,
        diagnostics: &mut MemorySearchDiagnostics,
    ) -> Vec<Vec<f32>> {
        let mut channels = Vec::new();
        for vector in &query.vectors {
            let mut scores = vec![0.0; selected.records.len()];
            if let Some(records) = self
                .models
                .get(&(vector.model.clone(), vector.values.len()))
            {
                for &record in records {
                    if let (Some(pos), Some(v)) =
                        (selected.positions[record], &self.passages[record].vector)
                    {
                        diagnostics.vectors_scored += 1;
                        scores[pos] = cosine(&v.values, &vector.values).max(0.0);
                    }
                }
            }
            channels.push(scores);
        }
        channels
    }

    fn rank(
        &self,
        query: &MemoryEvidenceQuery,
        now: u64,
        diagnostics: &mut MemorySearchDiagnostics,
    ) -> Vec<RankedSource> {
        let selected = self.select(query, now);
        let terms = memory_query_terms(&query.text, &mut MemoryLexicon::new());
        let passages = self.passage_terms(&selected, &terms, diagnostics);
        let sources = selected
            .offsets
            .windows(2)
            .map(|range| {
                let mut source = Terms::default();
                for doc in &passages[range[0]..range[1]] {
                    source.add(doc);
                }
                source
            })
            .collect::<Vec<_>>();
        let lexical = bm25(&sources, &terms);
        let passage_scores = bm25(&passages, &terms);
        let dense = self.dense_channels(&selected, query, diagnostics);
        let (fused, passage_ranks) =
            fuse_memory_channels(&lexical, &passage_scores, &selected.offsets, dense);
        let filter_only = memory_filter_only(query);
        let cmp_passage = |(a, sa): (usize, f32), (b, sb): (usize, f32)| {
            sb.total_cmp(&sa)
                .then_with(|| {
                    if filter_only {
                        self.passages[b].observed.cmp(&self.passages[a].observed)
                    } else {
                        std::cmp::Ordering::Equal
                    }
                })
                .then(self.passages[a].id.cmp(&self.passages[b].id))
        };
        let mut ranked = Vec::new();
        for (i, &source) in selected.source_ids.iter().enumerate() {
            let score = if filter_only { 1.0 } else { fused[i] };
            if score <= 0.0 {
                continue;
            }
            // Fixed top-3 selection: avoids allocating and sorting every passage per source.
            let mut top3: Vec<(usize, f32)> = Vec::with_capacity(3);
            for (&record, &pscore) in selected.records[selected.offsets[i]..selected.offsets[i + 1]]
                .iter()
                .zip(&passage_ranks[i])
            {
                let cand = (record, pscore);
                if top3.len() < 3 {
                    let pos = top3
                        .iter()
                        .position(|&existing| cmp_passage(cand, existing).is_lt())
                        .unwrap_or(top3.len());
                    top3.insert(pos, cand);
                } else if cmp_passage(cand, top3[2]).is_lt() {
                    let pos = top3
                        .iter()
                        .position(|&existing| cmp_passage(cand, existing).is_lt())
                        .unwrap_or(2);
                    top3.pop();
                    top3.insert(pos, cand);
                }
            }
            ranked.push(RankedSource {
                source,
                score,
                passages: top3.into_iter().map(|(record, _)| record).collect(),
            });
        }
        let cmp_source = |a: &RankedSource, b: &RankedSource| {
            b.score
                .total_cmp(&a.score)
                .then(self.sources[a.source].id.cmp(&self.sources[b.source].id))
        };
        if query.limit == 0 {
            ranked.clear();
        } else if ranked.len() > query.limit.saturating_mul(2) {
            let k = query.limit;
            ranked.select_nth_unstable_by(k - 1, cmp_source);
            ranked.truncate(k);
            ranked.sort_by(cmp_source);
        } else {
            ranked.sort_by(cmp_source);
            ranked.truncate(query.limit);
        }
        ranked
    }
}

impl Kernel {
    fn memory_index_matches(&self, index: &MemoryIndex, subject: &Subject) -> KResult<bool> {
        Ok(index.subject == *subject
            && self.journal_head()? == index.head
            && self.memory_auth_generation.load(Ordering::Acquire) == index.auth_generation)
    }

    /// Build from the authoritative persisted rules as well as the live ACL. A journal advance that
    /// races a policy cache refresh cannot populate the index with a stale authorization view.
    fn build_memory_index(
        &self,
        subject: &Subject,
        head: (u64, [u8; 32]),
        auth_generation: u64,
    ) -> KResult<Option<MemoryIndex>> {
        let fresh = AuthManager::load(&self.repo)?;
        if fresh.masker(subject).binds() {
            return Ok(None);
        }
        let ids = self
            .repo
            .scan_tenant_type(subject.tenant.as_deref(), MEMORY_EVIDENCE_TYPE)?;
        let mut sources: BTreeMap<String, Vec<(KnowledgeObject, Option<Vec<u8>>)>> =
            BTreeMap::new();
        let mut owned_count = 0usize;
        let mut bytes = 0usize;
        let mut persisted_bytes = 0usize;
        let mut masker = self.masker(subject);
        for chunk in ids.chunks(128) {
            for (ko, wire_size, row) in self.repo.memory_index_records(chunk)? {
                let Some(ko) =
                    self.readable_checks(subject, &mut masker, MEMORY_EVIDENCE_TYPE, ko, false)?
                else {
                    continue;
                };
                if ko.security.owner != subject.name
                    || ko.metadata.tenant != subject.tenant
                    || fresh.authorize(subject, &ko, Action::Read).is_err()
                {
                    continue;
                }
                owned_count += 1;
                if owned_count > MAX_RECORDS {
                    return Ok(None);
                }
                let Some(source) = text_value(&ko.properties, "source_id") else {
                    continue;
                };
                if text_value(&ko.properties, "content").is_none() {
                    continue;
                }
                bytes = bytes.saturating_add(wire_size);
                if bytes > MAX_SCAN_BYTES {
                    return Ok(None);
                }
                persisted_bytes = persisted_bytes.saturating_add(row.as_ref().map_or(0, Vec::len));
                if persisted_bytes > MAX_INDEX_BYTES {
                    return Ok(None);
                }
                sources
                    .entry(source.to_owned())
                    .or_default()
                    .push((ko, row));
            }
        }
        let mut index = MemoryIndex::new(subject.clone(), head, auth_generation);
        let mut lexicon = MemoryLexicon::new();
        for (source, mut records) in sources {
            records.sort_by_key(|(ko, _)| ko.koid);
            if !index.add_source(source, records, &mut lexicon) {
                return Ok(None);
            }
        }
        Ok(Some(index))
    }

    pub(super) fn indexed_memory_search(
        &self,
        subject: &Subject,
        query: &MemoryEvidenceQuery,
    ) -> KResult<Option<MemorySearchResult>> {
        if self.field_crypto.is_some() || self.reader_bound(subject) {
            return Ok(None);
        }
        for _ in 0..4 {
            let head = self.journal_head()?;
            let generation = self.memory_auth_generation.load(Ordering::Acquire);
            // A lagging standby has not refreshed its live ACL yet.
            if self.pipe.lock().unwrap().seq != head.0 {
                return Ok(None);
            }
            let hit = {
                let mut cache = self.memory_index_cache.lock().unwrap();
                cache.get_hit(subject, head, generation)
            };
            let (index, cache_hit) = if let Some(entry) = hit {
                (entry, true)
            } else {
                // Build outside the cache mutex so one user's miss never blocks another's hit.
                let Some(index) = self.build_memory_index(subject, head, generation)? else {
                    return Ok(None);
                };
                if !self.memory_index_matches(&index, subject)? {
                    continue;
                }
                let index = Arc::new(index);
                let mut cache = self.memory_index_cache.lock().unwrap();
                // Do not let a slower older build overwrite a newer head/generation for this subject.
                let stale = cache.entries.iter().any(|existing| {
                    existing.subject == *subject
                        && (existing.head.0 > index.head.0
                            || existing.auth_generation > index.auth_generation)
                });
                if !stale {
                    cache.insert(index.clone());
                }
                (index, false)
            };
            let now = self.clock.millis();
            let mut diagnostics = MemorySearchDiagnostics {
                indexed: true,
                cache_hit,
                records_indexed: index.passages.len(),
                persisted_lexical_rows: index.persisted_lexical_rows,
                ..Default::default()
            };
            let ranked = index.rank(query, now, &mut diagnostics);
            if !self.memory_index_matches(&index, subject)? {
                continue;
            }
            let mut masker = self.masker(subject);
            if masker.binds() {
                return Ok(None);
            }
            let mut sources = Vec::new();
            let mut changed = false;
            for row in ranked {
                let source = &index.sources[row.source];
                let mut passages = Vec::new();
                for record in row.passages {
                    let p = &index.passages[record];
                    diagnostics.materialized += 1;
                    let Some(ko) =
                        self.readable_object(subject, &mut masker, MEMORY_EVIDENCE_TYPE, &p.id)?
                    else {
                        changed = true;
                        break;
                    };
                    if ko.version != p.version
                        || ko.security.owner != subject.name
                        || ko.metadata.tenant != subject.tenant
                        || !ko.valid_at(now)
                        || !matches_query(&ko, query)
                        || !self.memory_writer_recorded(&p.id)?
                    {
                        changed = true;
                        break;
                    }
                    passages.push(ko);
                }
                if changed {
                    break;
                }
                sources.push(MemorySourceHit {
                    source_id: source.id.clone(),
                    source_key: source.key.clone(),
                    score: row.score,
                    passages,
                });
            }
            if !changed && self.memory_index_matches(&index, subject)? {
                return Ok(Some(MemorySearchResult {
                    sources,
                    diagnostics,
                }));
            }
            self.memory_index_cache
                .lock()
                .unwrap()
                .remove_subject(subject);
        }
        Err(KError::Retryable(
            "memory index changed during lookup".into(),
        ))
    }
}
