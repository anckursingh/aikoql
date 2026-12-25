//! Aikoql Semantic Engine — AI-powered knowledge enrichment.
//!
//! Consumes Knowledge Events, calls pluggable AI providers, and writes back
//! provenance-tagged `SemanticBlock` enrichments with `origin=SemanticEnrichment`.
//! Implements `SchedulerJob` so it plugs into the Scheduler's event loop.
//!
//! MRFC-0005 §Knowledge Services: Embedding generation, summarization,
//! classification, NER. All work is async, off the commit path, and writes
//! back versioned claims — never silent mutation (Determinism Law).

use aikoql_kernel::knowledge::governance::is_governed_type;
use aikoql_kernel::knowledge::kom::*;
use aikoql_kernel::knowledge::notify::EventFilter;
use aikoql_kernel::transaction::kernel::{Kernel, Subject};
use aikoql_kernel::KError;
use aikoql_scheduler::SchedulerJob;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

// ---------------------------------------------------------------------------
// Embedding providers
// ---------------------------------------------------------------------------

#[cfg(feature = "embedding-candle")]
pub mod device;
pub mod entities;
pub mod provider;
pub mod rerank;

#[cfg(feature = "embedding-candle")]
pub use entities::CandleEntityExtractor;
pub use entities::{normalize_entity, EntityExtractor, MockEntityExtractor};
#[cfg(feature = "embedding-candle")]
pub use provider::CandleEmbedding;
pub use provider::EmbeddingEnricher;
pub use provider::MockEmbeddingProvider;
#[cfg(feature = "embedding-openai")]
pub use provider::OpenAiEmbeddingProvider;
#[cfg(feature = "embedding-candle")]
pub use rerank::CandleCrossEncoder;
pub use rerank::{MockReranker, Reranker};

// ---------------------------------------------------------------------------
// AI Provider plugin interface
// ---------------------------------------------------------------------------

/// Result from an AI provider for a single KO enrichment.
#[derive(Clone, Debug)]
pub struct EnrichmentResult {
    pub embedding_model: Option<String>,
    pub embedding: Option<Vec<f32>>,
    pub summary: Option<String>,
    pub confidence: Option<f32>,
}

/// Pluggable AI provider. Implementations can be local (ONNX, candle) or
/// remote (OpenAI-compatible endpoints). The engine calls `enrich` once per
/// KO that needs enrichment, passing the collection's bound embedding model
/// when the catalog binds one.
pub trait AiProvider: Send + Sync {
    /// Generate embeddings, summary, or classification for a KO's text
    /// content. `model` is the requested model (the catalog binding) —
    /// providers holding a single configured model may ignore it.
    fn enrich(&self, ko: &KnowledgeObject, model: Option<&str>) -> KResult<EnrichmentResult>;

    /// Enrich a batch of KOs using the same target model, preserving input order.
    fn enrich_batch(
        &self,
        kos: &[&KnowledgeObject],
        model: Option<&str>,
    ) -> KResult<Vec<EnrichmentResult>> {
        let mut out = Vec::with_capacity(kos.len());
        for ko in kos {
            out.push(self.enrich(ko, model)?);
        }
        Ok(out)
    }

    /// The model this provider embeds with when no type is bound to one. When it is known, an
    /// entry made by any other model is re-embedded, so a server whose model changed never
    /// serves a mix. `None` (the default): any existing enrichment stays.
    fn default_model(&self) -> Option<String> {
        None
    }
}

// ---------------------------------------------------------------------------
// SemanticEngine
// ---------------------------------------------------------------------------

/// Inner state shared with the background enrichment thread.
struct SemanticInner {
    water: AtomicU64,
    stop: AtomicBool,
    handle: Mutex<Option<JoinHandle<()>>>,
}

/// Background service that enriches KOs with semantic metadata.
/// Uses a pluggable `AiProvider`; the default no-op provider enriches nothing.
pub struct SemanticEngine {
    provider: Arc<dyn AiProvider>,
    inner: Arc<SemanticInner>,
}

impl SemanticEngine {
    pub fn new(provider: Arc<dyn AiProvider>) -> Self {
        SemanticEngine {
            provider,
            inner: Arc::new(SemanticInner {
                water: AtomicU64::new(0),
                stop: AtomicBool::new(false),
                handle: Mutex::new(None),
            }),
        }
    }

    /// Enrich a single KO: call the provider, build a `SemanticBlock`, and
    /// write it back via `kernel.remember()`.
    fn enrich_one(&self, kernel: &Kernel, ko: &KnowledgeObject) -> KResult<()> {
        // A governed record (an ontology, the impact report, decision and active-version record
        // its publication stores, a certification, a governance policy) is not content to embed,
        // and the kernel refuses to version it outside publication: an enrichment write would
        // move the version its editors' compare-and-swap names.
        if is_governed_type(&ko.metadata.type_name)
            || ko.metadata.type_name == "aikoql:source"
            || ko.metadata.type_name.starts_with("aikoql:source-")
            || ko.metadata.type_name == "aikoql:schema-run"
        {
            return Ok(());
        }
        // AG-23b2: the bound model is the enrichment target — skip only when
        // the KO already carries it (that skip IS the migration: a KO under
        // any other model, or none, gets re-embedded). An unbound collection's
        // target is the model this server embeds with, when the provider says
        // which; a provider that cannot say keeps the old rule: any existing
        // enrichment stays.
        let bound = kernel.catalog_type_model(&ko.metadata.type_name)?;
        let target = bound.clone().or_else(|| self.provider.default_model());
        if let Some(s) = &ko.semantic {
            let matches = match &target {
                Some(m) => s.embedding_model.as_deref() == Some(m.as_str()),
                None => true,
            };
            if matches {
                return Ok(());
            }
        }

        let enrichment = self.provider.enrich(ko, bound.as_deref())?;
        if enrichment.embedding.is_none() && enrichment.summary.is_none() {
            return Ok(()); // provider chose not to enrich
        }

        let semantic = SemanticBlock {
            embedding_model: enrichment.embedding_model,
            embedding: enrichment.embedding,
            confidence: enrichment.confidence,
            source: Some("semantic-engine".into()),
            summary: enrichment.summary,
        };

        // Dedicated kernel path (device-eval N2): mutates ONLY the semantic
        // field. A remember-update would replace caller-created relationship
        // edges wholesale — the catch-up used to destroy the graph.
        kernel.attach_semantic(
            // System service: admin role so ACL-filtered scans see every KO
            // and the enrichment write is authorized (dogfood ingest found
            // plain "semantic-engine" was silently denied read on owned KOs).
            Subject::with_roles("semantic-engine", &["admin"]),
            ko.koid,
            semantic,
            Some(ko.version),
        )?;
        Ok(())
    }

    /// Enrich a batch of KOs sharing the same type/model, falling back to
    /// per-item `enrich_retrying` if the batch call fails.
    fn enrich_batch_retrying(&self, k: &Kernel, kos: &[KnowledgeObject]) -> usize {
        let mut todo: Vec<&KnowledgeObject> = Vec::new();
        let mut bound_model: Option<String> = None;
        for ko in kos {
            if is_governed_type(&ko.metadata.type_name)
                || ko.metadata.type_name == "aikoql:source"
                || ko.metadata.type_name.starts_with("aikoql:source-")
                || ko.metadata.type_name == "aikoql:schema-run"
            {
                continue;
            }
            let bound = match k.catalog_type_model(&ko.metadata.type_name) {
                Ok(b) => b,
                Err(_) => {
                    todo.push(ko);
                    continue;
                }
            };
            let target = bound.clone().or_else(|| self.provider.default_model());
            if let Some(s) = &ko.semantic {
                let matches = match &target {
                    Some(m) => s.embedding_model.as_deref() == Some(m.as_str()),
                    None => true,
                };
                if matches {
                    continue;
                }
            }
            if todo.is_empty() {
                bound_model = bound;
            }
            todo.push(ko);
        }
        if todo.is_empty() {
            return 0;
        }
        let mut results = None;
        for _ in 0..40 {
            match self.provider.enrich_batch(&todo, bound_model.as_deref()) {
                Ok(r) => {
                    results = Some(r);
                    break;
                }
                Err(KError::Retryable(_)) => std::thread::sleep(Duration::from_millis(250)),
                Err(_) => break,
            }
        }
        let Some(enrichments) = results else {
            return todo
                .iter()
                .filter(|ko| !self.enrich_retrying(k, ko))
                .count();
        };
        let mut failed = 0usize;
        for (ko, enrichment) in todo.into_iter().zip(enrichments) {
            if enrichment.embedding.is_none() && enrichment.summary.is_none() {
                continue;
            }
            let semantic = SemanticBlock {
                embedding_model: enrichment.embedding_model,
                embedding: enrichment.embedding,
                confidence: enrichment.confidence,
                source: Some("semantic-engine".into()),
                summary: enrichment.summary,
            };
            if k.attach_semantic(
                Subject::with_roles("semantic-engine", &["admin"]),
                ko.koid,
                semantic,
                Some(ko.version),
            )
            .is_err()
            {
                failed += 1;
            }
        }
        failed
    }

    /// T-44: a query's embed can hold the model for one forward pass
    /// (try_lock fail-fast). Retry in place — a KO that still fails is
    /// picked up by the next restart's catch-up (the migration resume path).
    fn enrich_retrying(&self, k: &Kernel, ko: &KnowledgeObject) -> bool {
        for _ in 0..40 {
            match self.enrich_one(k, ko) {
                Ok(()) => return true,
                Err(KError::Retryable(_)) => std::thread::sleep(Duration::from_millis(250)),
                Err(_) => break,
            }
        }
        false
    }
}

impl SchedulerJob for SemanticEngine {
    fn name(&self) -> &str {
        "semantic-engine"
    }

    fn start(&self, kernel: &Kernel) -> KResult<()> {
        let subject = Subject::with_roles("semantic-engine", &["admin"]);
        // Catch-up: enrich all existing KOs that lack semantic blocks in batches of 32.
        let mut left_for_next_start = 0usize;
        for type_name in kernel.list_types()? {
            let kos = kernel.scan_by_type(&subject, &type_name)?;
            for chunk in kos.chunks(32) {
                left_for_next_start += self.enrich_batch_retrying(kernel, chunk);
            }
        }
        if left_for_next_start > 0 {
            eprintln!(
                "semantic-engine: {left_for_next_start} entries could not be embedded now; the next start retries them"
            );
        }

        // Subscribe to live events so new remember+embed:true calls get processed.
        let rx = kernel.notify(EventFilter::default())?;
        let k = kernel.clone_handle();
        let provider = self.provider.clone();
        let inner = self.inner.clone();
        let subject = subject.clone();

        let handle = std::thread::spawn(move || loop {
            if inner.stop.load(Ordering::Relaxed) {
                break;
            }
            match rx.recv_timeout(Duration::from_millis(25)) {
                Ok(ke) => {
                    // Only process creates/updates/claims — skip audit, lifecycle, forget.
                    match ke.kind {
                        EventKind::Created | EventKind::Updated | EventKind::ClaimAsserted => {}
                        _ => {
                            inner.water.store(ke.seq, Ordering::Relaxed);
                            continue;
                        }
                    }
                    match k.raw_object_at(&ke.koid, ke.commit_ts) {
                        Ok(Some(ko)) if ko.lifecycle.state != LifecycleState::Deleted => {
                            // enrich_one is idempotent (skips a KO already on
                            // its bound model) — safe even if we see our own
                            // write-back events.
                            let engine = SemanticEngine {
                                provider: provider.clone(),
                                inner: inner.clone(),
                            };
                            // AG-23b2: a catalog "model" row write re-binds a
                            // collection — rescan it so the migration runs
                            // live; the restart catch-up stays the resume path.
                            let is_model_row =
                                aikoql_kernel::is_catalog_type(&ko.metadata.type_name)
                                    && ko.properties.get("kind")
                                        == Some(&Value::Text("model".into()));
                            if is_model_row {
                                if let Some(Value::Text(type_name)) = ko.properties.get("name") {
                                    let mut all_done = true;
                                    if let Ok(kos) = k.scan_by_type(&subject, type_name) {
                                        for cko in &kos {
                                            if !engine.enrich_retrying(&k, cko) {
                                                all_done = false;
                                            }
                                        }
                                    }
                                    if all_done {
                                        inner.water.store(ke.seq, Ordering::Relaxed);
                                    }
                                } else {
                                    inner.water.store(ke.seq, Ordering::Relaxed);
                                }
                            } else if engine.enrich_retrying(&k, &ko) {
                                inner.water.store(ke.seq, Ordering::Relaxed);
                            }
                        }
                        _ => {
                            inner.water.store(ke.seq, Ordering::Relaxed);
                        }
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        });

        // justified: Mutex poison is unrecoverable
        *self.inner.handle.lock().unwrap() = Some(handle);
        Ok(())
    }

    fn shutdown(&self) {
        self.inner.stop.store(true, Ordering::Relaxed);
        // justified: Mutex poison is unrecoverable
        if let Some(handle) = self.inner.handle.lock().unwrap().take() {
            let _ = handle.join();
        }
    }

    fn checkpoint(&self, _kernel: &Kernel, dir: &std::path::Path) -> KResult<()> {
        let tmp = dir.with_extension("tmp");
        if tmp.exists() {
            let _ = std::fs::remove_dir_all(&tmp);
        }
        std::fs::create_dir_all(&tmp)
            .map_err(|e| KError::Store(format!("checkpoint mkdir: {e}")))?;
        let water = self.inner.water.load(Ordering::Relaxed);
        std::fs::write(tmp.join("water.txt"), water.to_string())
            .map_err(|e| KError::Store(format!("checkpoint write: {e}")))?;
        std::fs::write(tmp.join("COMPLETE"), b"")
            .map_err(|e| KError::Store(format!("checkpoint complete: {e}")))?;
        if dir.exists() {
            std::fs::remove_dir_all(dir)
                .map_err(|e| KError::Store(format!("checkpoint rm old: {e}")))?;
        }
        std::fs::rename(&tmp, dir).map_err(|e| KError::Store(format!("checkpoint rename: {e}")))?;
        Ok(())
    }

    fn water(&self) -> u64 {
        self.inner.water.load(Ordering::Relaxed)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use aikoql_kernel::transaction::kernel::RememberRequest;
    use aikoql_kernel::{
        ManualClock, MemoryEngine, Metadata, SecurityDescriptor, SourceSchemaGrant,
    };
    use aikoql_scheduler::Scheduler;
    use std::sync::Arc;

    struct MockProvider;
    impl AiProvider for MockProvider {
        fn enrich(&self, ko: &KnowledgeObject, _model: Option<&str>) -> KResult<EnrichmentResult> {
            let body = ko
                .properties
                .get("body")
                .and_then(|v| match v {
                    Value::Text(s) => Some(s.clone()),
                    _ => None,
                })
                .unwrap_or_default();
            Ok(EnrichmentResult {
                embedding_model: Some("mock-model".into()),
                embedding: Some(vec![0.1, 0.2, 0.3]),
                summary: Some(format!("summary: {}", body)),
                confidence: Some(0.95),
            })
        }
    }

    fn mk() -> Kernel {
        let clock = Arc::new(ManualClock::new(20_000));
        Kernel::open(Arc::new(MemoryEngine::new()), clock, 0xB0CAFE).unwrap()
    }

    #[test]
    fn semantic_engine_enriches_ko() {
        let k = mk();
        let subj = Subject::new("semantic-engine");

        // Create a KO without semantic metadata.
        let mut props = PropertyMap::new();
        props.insert("body".into(), Value::Text("cats are great".into()));
        let r = k
            .remember(RememberRequest {
                context: (&subj).into(),
                koid: None,
                expected_version: Some(0),
                idempotency_key: None,
                metadata: Metadata {
                    type_name: "fact".into(),
                    tenant: None,
                    schema_version: 1,
                    tags: vec![],
                },
                properties: props,
                semantic: None,
                relationships: vec![],
                security: None,
                extensions: ExtensionMap::new(),
                origin: Origin::Human,
                note: None,
                referential_policy: ReferentialPolicy::default(),
            })
            .unwrap();

        let engine = Arc::new(SemanticEngine::new(Arc::new(MockProvider)));
        let sched = Scheduler::new();
        sched.register(engine);
        sched.start_all(&k).unwrap();

        // KO should now have semantic metadata.
        let koid = r.koid;
        let enriched = k.get(&subj, &koid).unwrap();
        assert!(enriched.semantic.is_some());
        let sem = enriched.semantic.as_ref().unwrap();
        assert_eq!(sem.embedding_model.as_deref(), Some("mock-model"));
        assert_eq!(sem.embedding.as_ref().unwrap().len(), 3);
        assert_eq!(sem.summary.as_deref(), Some("summary: cats are great"));
        assert_eq!(sem.source.as_deref(), Some("semantic-engine"));
        // Origin stays as Human — it reflects initial provenance.
        // SemanticBlock.source tracks who enriched it.
    }

    #[test]
    fn semantic_engine_skips_already_enriched() {
        let k = mk();
        let subj = Subject::new("semantic-engine");

        // Create a KO that already has semantic metadata.
        let mut props = PropertyMap::new();
        props.insert("body".into(), Value::Text("dogs are fine".into()));
        let r = k
            .remember(RememberRequest {
                context: (&subj).into(),
                koid: None,
                expected_version: Some(0),
                idempotency_key: None,
                metadata: Metadata {
                    type_name: "fact".into(),
                    tenant: None,
                    schema_version: 1,
                    tags: vec![],
                },
                properties: props,
                semantic: Some(SemanticBlock {
                    embedding_model: Some("existing-model".into()),
                    embedding: Some(vec![0.5; 128]),
                    confidence: Some(0.8),
                    source: Some("semantic-engine".into()),
                    summary: Some("existing summary".into()),
                }),
                relationships: vec![],
                security: None,
                extensions: ExtensionMap::new(),
                origin: Origin::SemanticEnrichment,
                note: None,
                referential_policy: ReferentialPolicy::default(),
            })
            .unwrap();

        let engine = Arc::new(SemanticEngine::new(Arc::new(MockProvider)));
        let sched = Scheduler::new();
        sched.register(engine);
        sched.start_all(&k).unwrap();

        // KO should NOT be re-enriched (version stays at 1).
        let koid2 = r.koid;
        let ko = k.get(&subj, &koid2).unwrap();
        assert_eq!(ko.version, 1);
        assert_eq!(
            ko.semantic.as_ref().unwrap().embedding_model.as_deref(),
            Some("existing-model")
        );
    }

    // Studio hardening: an Ontology definition is schema, not content. The
    // enricher re-versioned every saved ontology ~1s after the write, so an
    // editor's compare-and-swap (expected_version) lost to the engine and the
    // user's next save failed with VERSION_CONFLICT for no reason of their own.
    #[test]
    fn semantic_engine_does_not_re_version_ontology_definitions() {
        let k = mk();
        let subj = Subject::with_roles("admin", &["admin"]);
        let onto = remember_body(&k, &subj, "Ontology", "a definition");
        let fact = remember_body(&k, &subj, "fact", "cats are great");

        let engine = Arc::new(SemanticEngine::new(Arc::new(MockProvider)));
        let sched = Scheduler::new();
        sched.register(engine);
        sched.start_all(&k).unwrap();

        // control: ordinary content IS enriched, so the engine really ran
        let f = k.get(&subj, &fact).unwrap();
        assert!(f.semantic.is_some() && f.version == 2, "engine did not run");
        let o = k.get(&subj, &onto).unwrap();
        assert!(o.semantic.is_none(), "an Ontology definition was embedded");
        assert_eq!(o.version, 1, "an Ontology definition was re-versioned");
    }

    /// Every governed record (the ontology, and the impact report, decision and active-version
    /// record its publication stores with it) is skipped up front, at catch-up and live: the
    /// provider is never asked for one, none is re-versioned, and the live loop's watermark moves
    /// past their events (a refused write-back would stall it and print at every start).
    #[test]
    fn semantic_engine_skips_every_governed_record() {
        use aikoql_kernel::knowledge::governance::is_governed_type;
        let k = mk();
        let subj = Subject::with_roles("admin", &["admin"]);
        // published before the engine starts: the catch-up meets it
        remember_body(&k, &subj, "Ontology", "before the start");
        let provider = Arc::new(RecordingProvider::new());
        let engine = Arc::new(SemanticEngine::new(provider.clone()));
        let sched = Scheduler::new();
        sched.register(engine.clone());
        sched.start_all(&k).unwrap();
        assert!(
            provider.requested().is_empty(),
            "the catch-up asked the provider for a governed record"
        );
        // published while it runs: the live loop meets it, then an ordinary entry after it
        let p = aikoql_kernel::knowledge::governance::Publication::direct(
            subj.clone(),
            None,
            0,
            Metadata {
                type_name: aikoql_kernel::knowledge::ontology::ONTOLOGY_TYPE.into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
            aikoql_kernel::OntologyDef {
                namespace: "live".into(),
                version: "1".into(),
                classes: [(
                    "Thing".to_string(),
                    aikoql_kernel::ClassDef {
                        name: "Thing".into(),
                        ..Default::default()
                    },
                )]
                .into(),
                ..Default::default()
            }
            .to_property_map(),
        );
        k.publish_ontology(p).unwrap();
        let fact = remember_body(&k, &subj, "fact", "after the publication");
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while engine.water() < k.journal_head().unwrap().0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the live loop stalled at {} of {}",
                engine.water(),
                k.journal_head().unwrap().0
            );
            std::thread::yield_now();
        }
        sched.shutdown_all();
        assert_eq!(k.get(&subj, &fact).unwrap().version, 2, "control: it ran");
        assert_eq!(
            provider.requested().len(),
            1,
            "only the ordinary entry cost an embedding"
        );
        let mut seen = 0;
        for ty in k.list_types().unwrap() {
            if !is_governed_type(&ty) {
                continue;
            }
            for ko in k.scan_by_type(&subj, &ty).unwrap() {
                seen += 1;
                assert_eq!(ko.version, 1, "{ty} was re-versioned");
                assert!(ko.semantic.is_none(), "{ty} was embedded");
            }
        }
        // two publications × (ontology, impact, decision, active-version record)
        assert_eq!(seen, 8, "every governed record was checked");
    }

    // ---- AG-23b2: per-collection model bindings drive enrichment ----

    /// Records the model hints the engine passes to the provider, and echoes
    /// the requested model back as the stored `embedding_model` so tests can
    /// see which model was actually used.
    struct RecordingProvider {
        requested: std::sync::Mutex<Vec<Option<String>>>,
    }

    impl RecordingProvider {
        fn new() -> Self {
            RecordingProvider {
                requested: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn requested(&self) -> Vec<Option<String>> {
            // justified: Mutex poison is unrecoverable
            self.requested.lock().unwrap().clone()
        }
    }

    impl AiProvider for RecordingProvider {
        fn enrich(&self, ko: &KnowledgeObject, model: Option<&str>) -> KResult<EnrichmentResult> {
            // justified: Mutex poison is unrecoverable
            self.requested.lock().unwrap().push(model.map(String::from));
            let _ = ko;
            Ok(EnrichmentResult {
                embedding_model: Some(
                    model
                        .map(String::from)
                        .unwrap_or_else(|| "default-model".into()),
                ),
                embedding: Some(vec![0.1, 0.2, 0.3]),
                summary: None,
                confidence: None,
            })
        }
    }

    fn remember_body(k: &Kernel, subj: &Subject, type_name: &str, body: &str) -> KOID {
        let props = if type_name == "Ontology" {
            // the kernel refuses an ontology that does not decode, so write a one-class one
            aikoql_kernel::OntologyDef {
                namespace: "test".into(),
                version: "1".into(),
                classes: [(
                    "Thing".to_string(),
                    aikoql_kernel::ClassDef {
                        name: "Thing".into(),
                        description: Some(body.into()),
                        ..Default::default()
                    },
                )]
                .into(),
                ..Default::default()
            }
            .to_property_map()
        } else {
            let mut props = PropertyMap::new();
            props.insert("body".into(), Value::Text(body.into()));
            props
        };
        let metadata = Metadata {
            type_name: type_name.into(),
            tenant: None,
            schema_version: 1,
            tags: vec![],
        };
        if type_name == "Ontology" {
            // ontology versions are written only by publication
            let p = aikoql_kernel::knowledge::governance::Publication::direct(
                subj.clone(),
                None,
                0,
                metadata,
                props,
            );
            return k.publish_ontology(p).unwrap().koid;
        }
        k.remember(RememberRequest {
            context: subj.into(),
            koid: None,
            expected_version: Some(0),
            idempotency_key: None,
            metadata: Metadata {
                type_name: type_name.into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
            properties: props,
            semantic: None,
            relationships: vec![],
            security: None,
            extensions: ExtensionMap::new(),
            origin: Origin::Human,
            note: None,
            referential_policy: ReferentialPolicy::default(),
        })
        .unwrap()
        .koid
    }

    #[test]
    fn background_enrichment_skips_source_schema_records() {
        let k = mk();
        let admin = Subject::with_roles("admin", &["admin"]);
        let service = Subject::with_roles("source-discovery", &["admin"]).internal();
        let mut req = RememberRequest::create(
            service,
            Metadata {
                type_name: "aikoql:source-table".into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
        );
        req.properties
            .insert("source".into(), Value::Text("crm".into()));
        req.properties
            .insert("name".into(), Value::Text("customers".into()));
        req.properties
            .insert("body".into(), Value::Text("schema fields".into()));
        req.security = Some(SecurityDescriptor {
            owner: "system".into(),
            acl: vec![],
            classification: None,
        });
        let table = k
            .remember_source_schema(req, &SourceSchemaGrant::for_connector())
            .unwrap()
            .koid;
        let provider = Arc::new(RecordingProvider::new());
        let engine = Arc::new(SemanticEngine::new(provider.clone()));
        let sched = Scheduler::new();
        sched.register(engine.clone());
        sched.start_all(&k).unwrap();
        let control = remember_body(&k, &admin, "fact", "ordinary content");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while engine.water() < k.journal_head().unwrap().0 {
            assert!(
                std::time::Instant::now() < deadline,
                "enrichment watermark stalled"
            );
            std::thread::yield_now();
        }
        sched.shutdown_all();
        assert_eq!(
            provider.requested().len(),
            1,
            "only the ordinary control was embedded"
        );
        assert_eq!(k.get(&admin, &table).unwrap().version, 1);
        assert_eq!(k.get(&admin, &control).unwrap().version, 2);
    }

    /// A bound collection enriches with its bound model; an unbound one keeps
    /// the provider's default (hint None).
    #[test]
    fn ag23b2_bound_model_is_used_at_enrichment() {
        let k = mk();
        let subj = Subject::new("semantic-engine");
        k.catalog_set_type_model("fact", "big-model").unwrap();

        let bound_koid = remember_body(&k, &subj, "fact", "bound body");
        let unbound_koid = remember_body(&k, &subj, "note", "unbound body"); // "note" is unbound

        let provider = Arc::new(RecordingProvider::new());
        let engine = Arc::new(SemanticEngine::new(provider.clone()));
        let sched = Scheduler::new();
        sched.register(engine);
        sched.start_all(&k).unwrap(); // catch-up runs in start()

        let bound_ko = k.get(&subj, &bound_koid).unwrap();
        assert_eq!(
            bound_ko
                .semantic
                .as_ref()
                .and_then(|s| s.embedding_model.as_deref()),
            Some("big-model"),
            "a bound collection must be embedded with its bound model"
        );
        let unbound_ko = k.get(&subj, &unbound_koid).unwrap();
        assert_eq!(
            unbound_ko
                .semantic
                .as_ref()
                .and_then(|s| s.embedding_model.as_deref()),
            Some("default-model"),
            "an unbound collection keeps the provider's default"
        );
        assert!(
            provider.requested().contains(&Some("big-model".into())),
            "the provider must have been asked for the bound model: {:?}",
            provider.requested()
        );
    }

    /// A provider that embeds with one configured model, and says which.
    struct ServerModelProvider {
        model: String,
        asked: std::sync::Mutex<usize>,
    }

    impl AiProvider for ServerModelProvider {
        fn enrich(&self, _ko: &KnowledgeObject, _model: Option<&str>) -> KResult<EnrichmentResult> {
            // justified: Mutex poison is unrecoverable
            *self.asked.lock().unwrap() += 1;
            Ok(EnrichmentResult {
                embedding_model: Some(self.model.clone()),
                embedding: Some(vec![0.9; 8]),
                summary: None,
                confidence: None,
            })
        }
        fn default_model(&self) -> Option<String> {
            Some(self.model.clone())
        }
    }

    fn enriched_under(k: &Kernel, subj: &Subject, text: &str, model: &str) -> aikoql_kernel::KOID {
        let koid = remember_body(k, subj, "fact", text);
        k.attach_semantic(
            subj.clone(),
            koid,
            SemanticBlock {
                embedding_model: Some(model.into()),
                embedding: Some(vec![0.5; 8]),
                confidence: None,
                source: Some("test".into()),
                summary: None,
            },
            Some(1),
        )
        .unwrap();
        koid
    }

    /// The server's model changed (an operator chose another one): entries embedded by
    /// the previous model are re-embedded by the current one, so a search never mixes
    /// two models' vectors. Entries already under the current model are left alone.
    #[test]
    fn a_changed_server_model_reembeds_entries_made_by_the_old_one() {
        let k = mk();
        let subj = Subject::new("semantic-engine");
        let old = enriched_under(&k, &subj, "made by the old model", "old-model");
        let current = enriched_under(&k, &subj, "made by the current model", "new-model");

        let provider = Arc::new(ServerModelProvider {
            model: "new-model".into(),
            asked: std::sync::Mutex::new(0),
        });
        let sched = Scheduler::new();
        sched.register(Arc::new(SemanticEngine::new(provider.clone())));
        sched.start_all(&k).unwrap();

        let model_of = |id| {
            k.get(&subj, &id)
                .unwrap()
                .semantic
                .and_then(|s| s.embedding_model)
        };
        assert_eq!(model_of(old).as_deref(), Some("new-model"));
        assert_eq!(model_of(current).as_deref(), Some("new-model"));
        // only the entry from the old model cost an embedding
        assert_eq!(*provider.asked.lock().unwrap(), 1);
    }

    /// A provider whose model is busy for its first calls (a query holds it), then free.
    struct BusyThenFree {
        busy_for: std::sync::Mutex<usize>,
    }

    impl AiProvider for BusyThenFree {
        fn enrich(&self, _ko: &KnowledgeObject, _model: Option<&str>) -> KResult<EnrichmentResult> {
            // justified: Mutex poison is unrecoverable
            let mut left = self.busy_for.lock().unwrap();
            if *left > 0 {
                *left -= 1;
                return Err(KError::Retryable("embedding model busy".into()));
            }
            Ok(EnrichmentResult {
                embedding_model: Some("m".into()),
                embedding: Some(vec![0.7; 8]),
                summary: None,
                confidence: None,
            })
        }
        fn default_model(&self) -> Option<String> {
            Some("m".into())
        }
    }

    /// The startup catch-up must wait out a busy model, not give up the whole pass on the first
    /// "busy" (a query that arrives as the server starts holds the model for a moment).
    #[test]
    fn the_startup_catch_up_waits_out_a_busy_model() {
        let k = mk();
        let subj = Subject::new("semantic-engine");
        let a = remember_body(&k, &subj, "fact", "first entry to embed");
        let b = remember_body(&k, &subj, "fact", "second entry to embed");
        let engine = Arc::new(SemanticEngine::new(Arc::new(BusyThenFree {
            busy_for: std::sync::Mutex::new(2),
        })));
        let sched = Scheduler::new();
        sched.register(engine);
        sched
            .start_all(&k)
            .expect("a busy model must not fail the start");
        for id in [a, b] {
            assert!(
                k.get(&subj, &id).unwrap().semantic.is_some(),
                "every entry is embedded once the model frees up"
            );
        }
    }

    /// Binding (or re-binding) a type migrates its existing KOs: the catch-up
    /// re-embeds anything whose stored model is not the bound one.
    #[test]
    fn ag23b2_binding_change_reembeds_existing_kos() {
        let k = mk();
        let subj = Subject::new("semantic-engine");

        // Pre-existing KO enriched under the old model.
        let koid = remember_body(&k, &subj, "fact", "already there");
        k.attach_semantic(
            subj.clone(),
            koid,
            SemanticBlock {
                embedding_model: Some("old-model".into()),
                embedding: Some(vec![0.5; 8]),
                confidence: None,
                source: Some("test".into()),
                summary: None,
            },
            Some(1),
        )
        .unwrap();

        k.catalog_set_type_model("fact", "new-model").unwrap();
        let provider = Arc::new(RecordingProvider::new());
        let engine = Arc::new(SemanticEngine::new(provider.clone()));
        let sched = Scheduler::new();
        sched.register(engine);
        sched.start_all(&k).unwrap();

        let ko = k.get(&subj, &koid).unwrap();
        assert_eq!(
            ko.semantic
                .as_ref()
                .and_then(|s| s.embedding_model.as_deref()),
            Some("new-model"),
            "the catch-up must migrate a KO whose stored model is not the bound one"
        );
    }

    /// A binding change migrates live, without a restart: the catalog row's
    /// own event triggers a rescan of the bound collection.
    #[test]
    fn ag23b2_live_binding_change_migrates_without_restart() {
        let k = mk();
        let subj = Subject::new("semantic-engine");

        let provider = Arc::new(RecordingProvider::new());
        let engine = Arc::new(SemanticEngine::new(provider.clone()));
        let sched = Scheduler::new();
        sched.register(engine);
        sched.start_all(&k).unwrap();

        let koid = remember_body(&k, &subj, "fact", "live body"); // enriched under default
        k.catalog_set_type_model("fact", "live-model").unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let ko = k.get(&subj, &koid).unwrap();
            if ko
                .semantic
                .as_ref()
                .and_then(|s| s.embedding_model.as_deref())
                == Some("live-model")
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the live binding change must migrate the collection without a restart"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// Migration survives a kill: the catch-up re-runs on the next start and
    /// only finishes the remainder — already-migrated KOs stay untouched.
    #[test]
    fn ag23b2_migration_survives_a_kill() {
        let engine_handle: Arc<dyn aikoql_kernel::StorageEngine> = Arc::new(MemoryEngine::new());
        let k = Kernel::open(
            engine_handle.clone(),
            Arc::new(ManualClock::new(10_000)),
            0xC0FFEE,
        )
        .unwrap();
        let subj = Subject::new("semantic-engine");

        // Two KOs under the old model; the process "dies" before any
        // migration runs (no engine was ever started on this kernel).
        let koid_a = remember_body(&k, &subj, "fact", "a");
        let koid_b = remember_body(&k, &subj, "fact", "b");
        for koid in [koid_a, koid_b] {
            k.attach_semantic(
                subj.clone(),
                koid,
                SemanticBlock {
                    embedding_model: Some("old-model".into()),
                    embedding: Some(vec![0.5; 8]),
                    confidence: None,
                    source: Some("test".into()),
                    summary: None,
                },
                Some(1),
            )
            .unwrap();
        }
        k.catalog_set_type_model("fact", "new-model").unwrap();

        // Restart: a fresh kernel over the same engine + a fresh engine job.
        let k2 = Kernel::open(engine_handle, Arc::new(ManualClock::new(20_000)), 0xC0FFEE).unwrap();
        let provider = Arc::new(RecordingProvider::new());
        let sched = Scheduler::new();
        sched.register(Arc::new(SemanticEngine::new(provider.clone())));
        sched.start_all(&k2).unwrap();

        for koid in [koid_a, koid_b] {
            let ko = k2.get(&subj, &koid).unwrap();
            assert_eq!(
                ko.semantic
                    .as_ref()
                    .and_then(|s| s.embedding_model.as_deref()),
                Some("new-model"),
                "restart must finish the interrupted migration"
            );
        }

        // A second engine on the same kernel must not re-migrate: versions
        // stay put (idempotent skip).
        let sched2 = Scheduler::new();
        sched2.register(Arc::new(SemanticEngine::new(provider)));
        sched2.start_all(&k2).unwrap();
        let ko = k2.get(&subj, &koid_a).unwrap();
        assert_eq!(ko.version, 3, "migrated KOs must not be re-embedded");
    }
}
