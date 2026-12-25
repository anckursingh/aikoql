//! Embedding providers: OpenAI-compatible (Ollama, OpenAI) and Candle (local).
//!
//! Implements `aikoql_kernel::EmbeddingProvider` so the kernel can generate
//! query-time vectors for `MATCH ... USING EMBEDDING`.
//!
//! ponytail: one trait, two impls. Candle behind `embedding-candle` feature.

use aikoql_kernel::knowledge::kom::{KnowledgeObject, Value};
use aikoql_kernel::EmbeddingProvider;
use aikoql_kernel::{KError, KResult};

// ---------------------------------------------------------------------------
// EmbeddingEnricher — wraps an EmbeddingProvider as an AiProvider
// ---------------------------------------------------------------------------

/// Adapts an `EmbeddingProvider` into the `AiProvider` interface so one
/// config flag drives both query-time ANN and background KO enrichment.
///
/// Extracts text from KO properties, calls `EmbeddingProvider::embed()`,
/// and returns an `EnrichmentResult` with the embedding vector.
pub struct EmbeddingEnricher {
    provider: std::sync::Arc<dyn EmbeddingProvider>,
    model: String,
}

impl EmbeddingEnricher {
    pub fn new(provider: std::sync::Arc<dyn EmbeddingProvider>, model: &str) -> Self {
        EmbeddingEnricher {
            provider,
            model: model.to_string(),
        }
    }
}

impl crate::AiProvider for EmbeddingEnricher {
    fn default_model(&self) -> Option<String> {
        Some(self.model.clone())
    }

    fn enrich(
        &self,
        ko: &KnowledgeObject,
        model: Option<&str>,
    ) -> KResult<crate::EnrichmentResult> {
        let text: String = ko
            .properties
            .values()
            .filter_map(|v| match v {
                Value::Text(s) => Some(s.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(" ");
        if text.is_empty() {
            return Ok(crate::EnrichmentResult {
                embedding_model: None,
                embedding: None,
                summary: None,
                confidence: None,
            });
        }
        // The catalog binding wins over the configured default model.
        let model_id = model.unwrap_or(&self.model);
        let embedding = self.provider.embed(&text, Some(model_id))?;
        Ok(crate::EnrichmentResult {
            embedding_model: Some(model_id.to_string()),
            embedding: Some(embedding),
            summary: None,
            confidence: None,
        })
    }

    fn enrich_batch(
        &self,
        kos: &[&KnowledgeObject],
        model: Option<&str>,
    ) -> KResult<Vec<crate::EnrichmentResult>> {
        let model_id = model.unwrap_or(&self.model);
        let mut results: Vec<crate::EnrichmentResult> = (0..kos.len())
            .map(|_| crate::EnrichmentResult {
                embedding_model: None,
                embedding: None,
                summary: None,
                confidence: None,
            })
            .collect();
        let mut texts: Vec<String> = Vec::new();
        let mut idxs: Vec<usize> = Vec::new();
        for (i, ko) in kos.iter().enumerate() {
            let text: String = ko
                .properties
                .values()
                .filter_map(|v| match v {
                    Value::Text(s) => Some(s.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join(" ");
            if !text.is_empty() {
                texts.push(text);
                idxs.push(i);
            }
        }
        if texts.is_empty() {
            return Ok(results);
        }
        let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
        let vecs = self.provider.embed_batch(&refs, Some(model_id))?;
        if vecs.len() != idxs.len() {
            return Err(KError::Store(format!(
                "embed_batch returned {} vectors for {} inputs",
                vecs.len(),
                idxs.len()
            )));
        }
        for (i, emb) in idxs.into_iter().zip(vecs) {
            results[i] = crate::EnrichmentResult {
                embedding_model: Some(model_id.to_string()),
                embedding: Some(emb),
                summary: None,
                confidence: None,
            };
        }
        Ok(results)
    }
}

// ---------------------------------------------------------------------------
// MockEmbeddingProvider — for tests
// ---------------------------------------------------------------------------

/// Fixed-vector provider for testing. Returns `[0.1; DIM]`.
pub struct MockEmbeddingProvider {
    dim: usize,
}

impl Default for MockEmbeddingProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl MockEmbeddingProvider {
    pub fn new() -> Self {
        MockEmbeddingProvider { dim: 384 }
    }

    pub fn with_dim(dim: usize) -> Self {
        MockEmbeddingProvider { dim }
    }
}

impl EmbeddingProvider for MockEmbeddingProvider {
    fn embed(&self, _text: &str, _model: Option<&str>) -> KResult<Vec<f32>> {
        Ok(vec![0.1; self.dim])
    }

    fn embed_batch(&self, texts: &[&str], _model: Option<&str>) -> KResult<Vec<Vec<f32>>> {
        Ok(vec![vec![0.1; self.dim]; texts.len()])
    }
}

// ---------------------------------------------------------------------------
// OpenAiCompatible — Ollama, OpenAI, Gemini OpenAI-compat, any /v1/embeddings
// ---------------------------------------------------------------------------

#[cfg(feature = "embedding-openai")]
pub const OPENAI_API_BASE: &str = "https://api.openai.com";

#[cfg(feature = "embedding-openai")]
pub const GEMINI_OPENAI_BASE: &str = "https://generativelanguage.googleapis.com/v1beta/openai";

#[cfg(feature = "embedding-openai")]
pub struct OpenAiEmbeddingProvider {
    base_url: String, // e.g. "http://localhost:11434" (no /v1 suffix)
    model: String,    // e.g. "nomic-embed-text"
    api_key: Option<String>,
}

#[cfg(feature = "embedding-openai")]
impl OpenAiEmbeddingProvider {
    /// `base_url` without `/v1` — we append `/v1/embeddings` (unless the URL
    /// already ends with `/openai`, where Gemini serves `/embeddings`).
    pub fn new(base_url: &str, model: &str, api_key: Option<&str>) -> Self {
        OpenAiEmbeddingProvider {
            base_url: base_url.trim_end_matches('/').to_string(),
            model: model.to_string(),
            api_key: api_key.map(|s| s.to_string()),
        }
    }

    /// OpenAI `/v1/embeddings` endpoint (e.g. `text-embedding-3-small`).
    pub fn openai(model: &str, api_key: &str) -> Self {
        Self::new(OPENAI_API_BASE, model, Some(api_key))
    }

    /// Gemini OpenAI-compatible embeddings endpoint (e.g. `gemini-embedding-001`).
    pub fn gemini(model: &str, api_key: &str) -> Self {
        Self::new(GEMINI_OPENAI_BASE, model, Some(api_key))
    }

    fn embeddings_url(&self) -> String {
        if self.base_url.ends_with("/openai") {
            format!("{}/embeddings", self.base_url)
        } else {
            format!("{}/v1/embeddings", self.base_url)
        }
    }
}

#[cfg(feature = "embedding-openai")]
impl EmbeddingProvider for OpenAiEmbeddingProvider {
    fn identity(&self) -> String {
        // the model, never the URL: it can carry credentials, and the same model behind another
        // address (a container, a service name) is still the same model
        format!("http:{}", self.model)
    }

    fn embed(&self, text: &str, model: Option<&str>) -> KResult<Vec<f32>> {
        let mut out = self.embed_batch(&[text], model)?;
        out.pop()
            .ok_or_else(|| KError::Store("embedding response missing data[0].embedding".into()))
    }

    fn embed_batch(&self, texts: &[&str], model: Option<&str>) -> KResult<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let body = serde_json::json!({
            "model": model.unwrap_or(&self.model),
            "input": texts,
        });
        let body_str = serde_json::to_string(&body)
            .map_err(|e| KError::Store(format!("json serialize: {e}")))?;
        let url = self.embeddings_url();
        let mut req = ureq::post(&url).set("Content-Type", "application/json");
        if let Some(ref key) = self.api_key {
            req = req.set("Authorization", &format!("Bearer {key}"));
        }
        let resp = req
            .send_string(&body_str)
            .map_err(|e| KError::Store(format!("embedding request failed: {e}")))?;
        let resp_str = resp
            .into_string()
            .map_err(|e| KError::Store(format!("embedding read response: {e}")))?;
        let json: serde_json::Value = serde_json::from_str(&resp_str)
            .map_err(|e| KError::Store(format!("embedding parse error: {e}")))?;
        let data = json["data"]
            .as_array()
            .ok_or_else(|| KError::Store("embedding response missing data array".into()))?;
        if data.len() != texts.len() {
            return Err(KError::Store(format!(
                "embedding batch length mismatch: expected {}, got {}",
                texts.len(),
                data.len()
            )));
        }
        let mut indexed: Vec<(usize, Vec<f32>)> = Vec::with_capacity(data.len());
        for (fallback_idx, item) in data.iter().enumerate() {
            let idx = item["index"]
                .as_u64()
                .map(|n| n as usize)
                .unwrap_or(fallback_idx);
            let vec: Vec<f32> = item["embedding"]
                .as_array()
                .ok_or_else(|| {
                    KError::Store(format!(
                        "embedding response missing data[{fallback_idx}].embedding"
                    ))
                })?
                .iter()
                .map(|v| v.as_f64().unwrap_or(0.0) as f32)
                .collect();
            indexed.push((idx, vec));
        }
        indexed.sort_by_key(|(idx, _)| *idx);
        Ok(indexed.into_iter().map(|(_, v)| v).collect())
    }
}

// ---------------------------------------------------------------------------
// CandleEmbedding — local BERT inference, no network at query time
// ---------------------------------------------------------------------------

#[cfg(feature = "embedding-candle")]
pub struct CandleEmbedding {
    model: std::sync::Mutex<candle_transformers::models::bert::BertModel>,
    tokenizer: tokenizers::Tokenizer,
    device: candle_core::Device,
    pooling: Pooling,
    // Test hook (P5-M11 park pattern): when `AIKOQL_EMBED_PARK_AT` names
    // this instance's Nth embed, that embed parks holding the model lock so
    // a deterministic pin can prove callers fail fast instead of queueing.
    // Instance-scoped on purpose — the ingest path builds its own embedder
    // and must never park.
    park_at: Option<usize>,
    park_count: std::sync::atomic::AtomicUsize,
    /// The model id recorded in the install's manifest (empty if unknown).
    identity: String,
}

/// How a sentence-embedding model turns its per-token outputs into one vector: the mean over the real tokens (MiniLM, gte,
/// e5) or the first token (bge). Read from the model's own `1_Pooling/config.json` at install time and recorded in its
/// manifest; an install without the record is the mean, which is what every earlier install used.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Pooling {
    #[default]
    Mean,
    Cls,
}

impl Pooling {
    /// A sentence-transformers `1_Pooling/config.json`. Strict: exactly one supported mode must be on. A mode the engine does not
    /// implement (max, last token, weighted mean ...), several modes at once, none, or a file that is not JSON is an error,
    /// because reading any of them as the mean would give wrong vectors that pass every integrity check.
    pub fn parse(json: &str) -> Result<Pooling, String> {
        let v: serde_json::Value = serde_json::from_str(json)
            .map_err(|e| format!("the pooling config is not JSON: {e}"))?;
        let on = |k: &str| v.get(k).and_then(|b| b.as_bool()).unwrap_or(false);
        let modes: Vec<&str> = v
            .as_object()
            .map(|o| {
                o.keys()
                    .map(String::as_str)
                    .filter(|k| k.starts_with("pooling_mode_") && on(k))
                    .collect()
            })
            .unwrap_or_default();
        match modes.as_slice() {
            ["pooling_mode_cls_token"] => Ok(Pooling::Cls),
            ["pooling_mode_mean_tokens"] => Ok(Pooling::Mean),
            [] => Err("the pooling config turns no pooling mode on".into()),
            other => Err(format!(
                "unsupported pooling ({}): only cls_token or mean_tokens alone are implemented",
                other.join(", ")
            )),
        }
    }

    pub fn from_name(name: &str) -> Pooling {
        if name == "cls" {
            Pooling::Cls
        } else {
            Pooling::Mean
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Pooling::Mean => "mean",
            Pooling::Cls => "cls",
        }
    }
}

/// Whether a sentence-transformers `modules.json` includes a Pooling module (so the model's `1_Pooling/config.json` matters).
fn lists_pooling_module(modules_json: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(modules_json)
        .ok()
        .and_then(|v| v.as_array().cloned())
        .is_some_and(|mods| {
            mods.iter().any(|m| {
                m.get("type")
                    .and_then(|t| t.as_str())
                    .is_some_and(|t| t.ends_with(".Pooling"))
            })
        })
}

/// The identity vectors are filed under. A first-token-pooled install carries `@cls`, so its vectors can never share a shard
/// with mean-pooled vectors of the same model (they live in different vector spaces). An empty id stays empty: such an install
/// is refused elsewhere.
fn pooled_identity(model_id: &str, pooling: Pooling) -> String {
    match (model_id.is_empty(), pooling) {
        (false, Pooling::Cls) => format!("{model_id}@cls"),
        _ => model_id.to_string(),
    }
}

/// Model id of the bundled offline embedding model (PRR-3).
pub const DEFAULT_MODEL_ID: &str = "sentence-transformers/all-MiniLM-L6-v2";

/// The cross-encoder `memory_search` and `recall` rerank with when it is installed.
pub const DEFAULT_RERANK_MODEL_ID: &str = "cross-encoder/ms-marco-MiniLM-L-6-v2";
/// The entity tagger `memory_store` and `memory_search` link memories with when it is installed.
pub const DEFAULT_ENTITY_MODEL_ID: &str = "anckursingh/aikoql";
/// What a bare `aikoql model install` installs: the embedder, the reranker and the entity tagger (the entity walk needs
/// the reranker). `model install <id>` installs only that one, and `--rerank-model` / `--entity-model` choose or turn off
/// each at run time.
pub const DEFAULT_MODEL_SET: [&str; 3] = [
    DEFAULT_MODEL_ID,
    DEFAULT_RERANK_MODEL_ID,
    DEFAULT_ENTITY_MODEL_ID,
];

/// Local-store directory name for a model id (its last path segment).
pub fn model_slug(model_id: &str) -> &str {
    model_id.rsplit('/').next().unwrap_or(model_id)
}

/// hf-hub download of the three files a Bert model needs. The ONLY network
/// path (PRR-3) — used by `install` and `new`, never by the runtime.
#[cfg(feature = "embedding-candle")]
fn hf_download(
    model_id: &str,
) -> KResult<(
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
    Option<String>,
)> {
    // hf-hub 0.4 tokio API (rustls) — the sync API pulls native-tls/openssl.
    let rt =
        tokio::runtime::Runtime::new().map_err(|e| KError::Store(format!("tokio-runtime: {e}")))?;
    rt.block_on(async {
        // from_env: HF_HOME (cache) and HF_ENDPOINT (a mirror) are honoured
        let api = hf_hub::api::tokio::ApiBuilder::from_env()
            .build()
            .map_err(|e| KError::Store(format!("hf-api: {e}")))?;
        let repo = api.model(model_id.into());
        Ok::<_, KError>((
            repo.get("config.json")
                .await
                .map_err(|e| KError::Store(format!("hf-config: {e}")))?,
            repo.get("tokenizer.json")
                .await
                .map_err(|e| KError::Store(format!("hf-tokenizer: {e}")))?,
            repo.get("model.safetensors")
                .await
                .map_err(|e| KError::Store(format!("hf-weights: {e}")))?,
            // sentence-transformers repos list their modules; one that includes a Pooling module must have a readable
            // pooling config, or the install fails (a CLS model silently mean-pooled gives wrong vectors). A repo with no
            // modules.json (a cross-encoder, the entity tagger) has no pooling to read and is mean-pooled.
            match fetch_optional(&repo, "modules.json").await? {
                Some(m) if lists_pooling_module(&m) => Some(
                    fetch_optional(&repo, "1_Pooling/config.json")
                        .await?
                        .ok_or_else(|| KError::Store(format!("{model_id} lists a Pooling module but has no 1_Pooling/config.json")))?,
                ),
                _ => None,
            },
        ))
    })
}

/// A repo file's text, `None` when the Hub confirms it is not there (404), an error for any other failure: a flaky network must
/// never read as "this file does not exist".
#[cfg(feature = "embedding-candle")]
async fn fetch_optional(repo: &hf_hub::api::tokio::ApiRepo, name: &str) -> KResult<Option<String>> {
    match repo.get(name).await {
        Ok(path) => std::fs::read_to_string(&path)
            .map(Some)
            .map_err(|e| KError::Store(format!("read {name}: {e}"))),
        Err(e) if e.to_string().contains("404") => Ok(None),
        Err(e) => Err(KError::Store(format!("hf-{name}: {e}"))),
    }
}

#[cfg(feature = "embedding-candle")]
fn sha256_hex(path: &std::path::Path) -> KResult<String> {
    use sha2::Digest;
    let bytes =
        std::fs::read(path).map_err(|e| KError::Store(format!("read {}: {e}", path.display())))?;
    Ok(format!("{:x}", sha2::Sha256::digest(&bytes)))
}

/// R6 (review round 3): install-time integrity record — model id, embedding
/// dimension (from config.json `hidden_size`), and sha256 per model file.
/// The model id an install's manifest records; empty if there is no readable manifest.
#[cfg(feature = "embedding-candle")]
pub(crate) fn manifest_model_id(dir: &std::path::Path) -> String {
    std::fs::read_to_string(dir.join("manifest.json"))
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|m| m.get("model_id").and_then(|v| v.as_str()).map(String::from))
        .unwrap_or_default()
}

/// The pooling an install's manifest records; the mean if it records none (an install from before pooling was recorded).
#[cfg(feature = "embedding-candle")]
pub(crate) fn manifest_pooling(dir: &std::path::Path) -> Pooling {
    std::fs::read_to_string(dir.join("manifest.json"))
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|m| {
            m.get("pooling")
                .and_then(|v| v.as_str())
                .map(Pooling::from_name)
        })
        .unwrap_or_default()
}

#[cfg(feature = "embedding-candle")]
fn write_manifest(dir: &std::path::Path, model_id: &str, pooling: Pooling) -> KResult<()> {
    let config_raw = std::fs::read_to_string(dir.join("config.json"))
        .map_err(|e| KError::Store(format!("read config.json: {e}")))?;
    let config: serde_json::Value = serde_json::from_str(&config_raw)
        .map_err(|e| KError::Store(format!("parse config.json: {e}")))?;
    // DistilBERT calls its width `dim`
    let hidden_size = config
        .get("hidden_size")
        .or_else(|| config.get("dim"))
        .and_then(|v| v.as_u64())
        .ok_or_else(|| KError::Store("config.json has no hidden_size".into()))?;
    let mut files = serde_json::Map::new();
    for name in ["config.json", "tokenizer.json", "model.safetensors"] {
        files.insert(
            name.to_string(),
            serde_json::json!(sha256_hex(&dir.join(name))?),
        );
    }
    let manifest = serde_json::json!({
        "format": 1,
        "model_id": model_id,
        "embedding_dimension": hidden_size,
        "pooling": pooling.name(),
        "files": files,
    });
    let pretty = serde_json::to_string_pretty(&manifest)
        .map_err(|e| KError::Store(format!("serialize manifest: {e}")))?;
    std::fs::write(dir.join("manifest.json"), pretty)
        .map_err(|e| KError::Store(format!("write manifest.json: {e}")))
}

/// R6: verify an installed model against its manifest before loading.
/// Only the three known file names are ever checked (whitelist, not the
/// manifest's own keys) — a crafted manifest cannot point the hash check at
/// arbitrary paths.
#[cfg(feature = "embedding-candle")]
pub(crate) fn verify_install(dir: &std::path::Path) -> KResult<()> {
    let manifest_path = dir.join("manifest.json");
    let raw = std::fs::read_to_string(&manifest_path).map_err(|e| {
        KError::Store(format!(
            "model at {} has no readable manifest.json ({e}) — reinstall with `aikoql model install`",
            dir.display()
        ))
    })?;
    let m: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|e| KError::Store(format!("parse {}: {e}", manifest_path.display())))?;
    let files = m.get("files").and_then(|f| f.as_object()).ok_or_else(|| {
        KError::Store(format!(
            "manifest {} is missing the files map — reinstall with `aikoql model install`",
            manifest_path.display()
        ))
    })?;
    for name in ["config.json", "tokenizer.json", "model.safetensors"] {
        let expected = files.get(name).and_then(|v| v.as_str()).ok_or_else(|| {
            KError::Store(format!(
                "manifest {} is missing {name} — reinstall with `aikoql model install`",
                manifest_path.display()
            ))
        })?;
        let actual = sha256_hex(&dir.join(name))?;
        if actual != expected {
            return Err(KError::Store(format!(
                "model file {name} checksum mismatch (installed file differs from the install-time record) — reinstall with `aikoql model install`"
            )));
        }
    }
    let config_raw = std::fs::read_to_string(dir.join("config.json"))
        .map_err(|e| KError::Store(format!("read config.json: {e}")))?;
    let config: serde_json::Value = serde_json::from_str(&config_raw)
        .map_err(|e| KError::Store(format!("parse config.json: {e}")))?;
    let hidden_size = config
        .get("hidden_size")
        .or_else(|| config.get("dim")) // DistilBERT
        .and_then(|v| v.as_u64())
        .ok_or_else(|| KError::Store("config.json has no hidden_size".into()))?;
    let recorded = m.get("embedding_dimension").and_then(|v| v.as_u64());
    if recorded != Some(hidden_size) {
        return Err(KError::Store(format!(
            "model embedding dimension changed ({hidden_size} != {}) — reinstall with `aikoql model install`",
            recorded.map(|r| r.to_string()).unwrap_or_else(|| "unrecorded".into())
        )));
    }
    Ok(())
}

#[cfg(feature = "embedding-candle")]
impl CandleEmbedding {
    /// Download `sentence-transformers/all-MiniLM-L6-v2` from HF Hub and load
    /// it. Explicit install/test path only — the runtime must use
    /// `from_local` and never downloads (PRR-3).
    pub fn new() -> KResult<Self> {
        let (config_path, tokenizer_path, weights_path, _) = hf_download(DEFAULT_MODEL_ID)?;
        let mut p = Self::from_files(
            &config_path,
            &tokenizer_path,
            &weights_path,
            &crate::device::current(),
        )?;
        p.identity = pooled_identity(DEFAULT_MODEL_ID, p.pooling);
        Ok(p)
    }

    /// Load an installed model from a local directory containing
    /// config.json, tokenizer.json, and model.safetensors. No network.
    /// R6 (review round 3): the manifest.json written at install time is
    /// verified first — a tampered or half-written install fails here with a
    /// remediation message instead of loading silently.
    pub fn from_local(dir: &std::path::Path) -> KResult<Self> {
        Self::from_local_on(dir, &crate::device::current())
    }

    /// `from_local` on a chosen device (the CPU, or a GPU in a build that has one).
    pub fn from_local_on(dir: &std::path::Path, device: &candle_core::Device) -> KResult<Self> {
        verify_install(dir)?;
        // fail closed: a model that cannot name itself could not be told apart from another
        let identity = manifest_model_id(dir);
        if identity.is_empty() {
            return Err(KError::Store(format!(
                "model at {} has no model_id in its manifest.json — reinstall with `aikoql model install`",
                dir.display()
            )));
        }
        let mut p = Self::from_files(
            &dir.join("config.json"),
            &dir.join("tokenizer.json"),
            &dir.join("model.safetensors"),
            device,
        )?;
        p.pooling = manifest_pooling(dir);
        p.identity = pooled_identity(&identity, p.pooling);
        Ok(p)
    }

    /// Install a model into the local store (`store/<slug>/`). Returns the
    /// installed directory. R6: staged + atomic — files land in a `.tmp-`
    /// sibling first (with a manifest.json recording model id, embedding
    /// dimension, and per-file sha256), then the swap renames the old install
    /// aside only for the instant the rename runs; a crash mid-install leaves
    /// the previous install intact.
    pub fn install(model_id: &str, store: &std::path::Path) -> KResult<std::path::PathBuf> {
        let (config_path, tokenizer_path, weights_path, pooling_config) = hf_download(model_id)?;
        let slug = model_slug(model_id);
        let dir = store.join(slug);
        let tmp = store.join(format!(".tmp-{slug}"));
        let old = store.join(format!(".old-{slug}"));
        let _ = std::fs::remove_dir_all(&tmp); // stale stage from a crashed install
        std::fs::create_dir_all(&tmp)
            .map_err(|e| KError::Store(format!("create model stage dir: {e}")))?;
        for (src, name) in [
            (&config_path, "config.json"),
            (&tokenizer_path, "tokenizer.json"),
            (&weights_path, "model.safetensors"),
        ] {
            std::fs::copy(src, tmp.join(name))
                .map_err(|e| KError::Store(format!("install {name}: {e}")))?;
        }
        let pooling = match pooling_config.as_deref() {
            Some(cfg) => {
                Pooling::parse(cfg).map_err(|e| KError::Store(format!("{model_id}: {e}")))?
            }
            None => Pooling::Mean,
        };
        write_manifest(&tmp, model_id, pooling)?;
        if dir.exists() {
            let _ = std::fs::remove_dir_all(&old);
            std::fs::rename(&dir, &old)
                .map_err(|e| KError::Store(format!("stage old install: {e}")))?;
        }
        std::fs::rename(&tmp, &dir).map_err(|e| KError::Store(format!("commit install: {e}")))?;
        // ponytail: cleanup is best-effort — a leftover .old-* is inert
        // (from_local only reads the canonical dir) and the next install
        // removes it.
        let _ = std::fs::remove_dir_all(&old);
        Ok(dir)
    }

    fn from_files(
        config_path: &std::path::Path,
        tokenizer_path: &std::path::Path,
        weights_path: &std::path::Path,
        device: &candle_core::Device,
    ) -> KResult<Self> {
        let config_raw = std::fs::read_to_string(config_path)
            .map_err(|e| KError::Store(format!("read config: {e}")))?;
        let config: candle_transformers::models::bert::Config =
            serde_json::from_str(&config_raw)
                .map_err(|e| KError::Store(format!("parse config: {e}")))?;
        let mut tokenizer = tokenizers::Tokenizer::from_file(tokenizer_path)
            .map_err(|e| KError::Store(format!("load tokenizer: {e}")))?;
        // Cap input to all-MiniLM's 512-token window — enrichment text (e.g. an
        // ingested directory's ir_json) can be MBs and would blow up the tensor.
        let tp = tokenizers::TruncationParams {
            max_length: 512,
            ..Default::default()
        };
        tokenizer
            .with_truncation(Some(tp))
            .map_err(|e| KError::Store(format!("tokenizer truncation: {e}")))?;

        let device = device.clone();
        let vb = unsafe {
            candle_nn::VarBuilder::from_mmaped_safetensors(
                &[weights_path],
                candle_core::DType::F32,
                &device,
            )
        }
        .map_err(|e| KError::Store(format!("load weights: {e}")))?;
        let model = candle_transformers::models::bert::BertModel::load(vb, &config)
            .map_err(|e| KError::Store(format!("init model: {e}")))?;

        Ok(CandleEmbedding {
            model: std::sync::Mutex::new(model),
            tokenizer,
            device,
            pooling: Pooling::Mean,
            park_at: None,
            park_count: std::sync::atomic::AtomicUsize::new(0),
            identity: String::new(),
        })
    }
}

#[cfg(feature = "embedding-candle")]
impl CandleEmbedding {
    /// Arm the test park on this instance: the `n`th embed parks while
    /// holding the model lock (writes `AIKOQL_EMBED_PARK_MARKER` first).
    /// Inert without the env marker; never armed on ingest's own embedder.
    pub fn with_park_at(mut self, n: usize) -> Self {
        self.park_at = Some(n);
        self
    }
}

#[cfg(feature = "embedding-candle")]
impl EmbeddingProvider for CandleEmbedding {
    fn identity(&self) -> String {
        self.identity.clone()
    }

    fn embed(&self, text: &str, model: Option<&str>) -> KResult<Vec<f32>> {
        // Candle provider ignores model override — we only have one loaded.
        let _ = model;

        let tokens = self
            .tokenizer
            .encode(text, true)
            .map_err(|e| KError::Store(format!("tokenize: {e}")))?;

        // NB: forward(input_ids, token_type_ids, attention_mask) — swapping
        // mask and type_ids feeds an all-zero attention mask, making every
        // token attend to all [PAD] positions and collapsing every text onto
        // the pad vector (measured: cosine 0.93-0.95 between unrelated texts).
        // T-44: fail fast when the enrichment worker holds the model —
        // a queueing caller degrades to lexical instead of blocking for
        // one scalar-CPU forward pass (~seconds) inside its socket budget.
        let guard = match self.model.try_lock() {
            Ok(g) => g,
            Err(std::sync::TryLockError::WouldBlock) => {
                return Err(KError::Retryable("embedding model busy".into()));
            }
            // justified: Mutex poison is unrecoverable
            Err(std::sync::TryLockError::Poisoned(_)) => {
                panic!("embedding model mutex poisoned")
            }
        };
        // on a GPU the models take turns (see `device::exclusive`); a busy GPU degrades a query to keywords, as a busy model does
        let _gpu = crate::device::try_exclusive(&self.device)
            .map_err(|_| KError::Retryable("embedding model busy".into()))?;
        // the input tensors are made on the device, so inside the GPU lock too
        let ids = candle_core::Tensor::new(tokens.get_ids(), &self.device)
            .map_err(|e| KError::Store(format!("ids tensor: {e}")))?
            .unsqueeze(0)
            .map_err(|e| KError::Store(format!("ids batch: {e}")))?;
        let mask = candle_core::Tensor::new(tokens.get_attention_mask(), &self.device)
            .map_err(|e| KError::Store(format!("mask tensor: {e}")))?
            .unsqueeze(0)
            .map_err(|e| KError::Store(format!("mask batch: {e}")))?;
        let type_ids = candle_core::Tensor::new(tokens.get_type_ids(), &self.device)
            .map_err(|e| KError::Store(format!("typeids tensor: {e}")))?
            .unsqueeze(0)
            .map_err(|e| KError::Store(format!("typeids batch: {e}")))?;
        if let Some(n) = self.park_at {
            let seen = self
                .park_count
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                + 1;
            if seen == n {
                // Test park: hold the model lock so a bounded-call pin can
                // prove queueing callers degrade instead of blocking behind
                // the enrichment worker.
                if let Ok(m) = std::env::var("AIKOQL_EMBED_PARK_MARKER") {
                    let _ = std::fs::write(&m, b"parked");
                }
                std::thread::sleep(std::time::Duration::from_secs(60));
            }
        }
        let output = guard
            .forward(&ids, &type_ids, Some(&mask))
            .map_err(|e| KError::Store(format!("forward: {e}")))?;
        let pooled = match self.pooling {
            // the first token ([CLS]) carries the sentence for models trained that way (bge)
            Pooling::Cls => output
                .narrow(1, 0, 1)
                .and_then(|t| t.squeeze(1))
                .and_then(|t| t.contiguous())
                .map_err(|e| KError::Store(format!("cls pool: {e}")))?,
            Pooling::Mean => {
                let mask_f32 = mask
                    .to_dtype(candle_core::DType::F32)
                    .map_err(|e| KError::Store(format!("mask cast: {e}")))?;
                let mask_expanded = mask_f32
                    .unsqueeze(2)
                    .map_err(|e| KError::Store(format!("mask unsq: {e}")))?;
                let masked = output
                    .broadcast_mul(&mask_expanded)
                    .map_err(|e| KError::Store(format!("mask mul: {e}")))?;
                let sum = masked
                    .sum(1)
                    .map_err(|e| KError::Store(format!("sum: {e}")))?;
                let count = mask_f32
                    .sum(1)
                    .map_err(|e| KError::Store(format!("count: {e}")))?;
                let pooled = sum
                    .broadcast_div(&count)
                    .map_err(|e| KError::Store(format!("div: {e}")))?;
                pooled
            }
        };

        // L2 normalize.
        let sqr = pooled
            .sqr()
            .map_err(|e| KError::Store(format!("sqr: {e}")))?;
        let norm_sum = sqr
            .sum(1)
            .map_err(|e| KError::Store(format!("norm sum: {e}")))?;
        let norm = norm_sum
            .sqrt()
            .map_err(|e| KError::Store(format!("sqrt: {e}")))?;
        let normalized = pooled
            .broadcast_div(&norm)
            .map_err(|e| KError::Store(format!("norm div: {e}")))?;

        let vec = normalized
            .squeeze(0)
            .map_err(|e| KError::Store(format!("squeeze: {e}")))?
            .to_vec1()
            .map_err(|e| KError::Store(format!("to_vec: {e}")))?;
        Ok(vec)
    }

    fn embed_batch(&self, texts: &[&str], model: Option<&str>) -> KResult<Vec<Vec<f32>>> {
        let _ = model;
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        if texts.len() == 1 {
            return Ok(vec![self.embed(texts[0], model)?]);
        }

        // Tokenize all inputs, then sort by token length so short sequences
        // only pad to similar-length neighbors instead of the batch maximum.
        let mut encoded: Vec<(usize, tokenizers::Encoding)> = Vec::with_capacity(texts.len());
        for (idx, t) in texts.iter().enumerate() {
            let enc = self
                .tokenizer
                .encode(*t, true)
                .map_err(|e| KError::Store(format!("tokenize: {e}")))?;
            encoded.push((idx, enc));
        }
        encoded.sort_by_key(|(_, enc)| enc.get_ids().len());

        let guard = match self.model.try_lock() {
            Ok(g) => g,
            Err(std::sync::TryLockError::WouldBlock) => {
                return Err(KError::Retryable("embedding model busy".into()));
            }
            // justified: Mutex poison is unrecoverable
            Err(std::sync::TryLockError::Poisoned(_)) => {
                panic!("embedding model mutex poisoned")
            }
        };
        let _gpu = crate::device::try_exclusive(&self.device)
            .map_err(|_| KError::Retryable("embedding model busy".into()))?;

        // Process in length-homogeneous sub-batches (sweet spot on CPU without
        // large padding matrices) while holding the model lock once.
        const SUB_BATCH: usize = 16;
        let mut out: Vec<Vec<f32>> = vec![Vec::new(); texts.len()];
        for chunk in encoded.chunks(SUB_BATCH) {
            let batch = chunk.len();
            let max_len = chunk
                .iter()
                .map(|(_, enc)| enc.get_ids().len())
                .max()
                .unwrap_or(1)
                .max(1);
            let mut flat_ids = vec![0u32; batch * max_len];
            let mut flat_mask = vec![0u32; batch * max_len];
            let mut flat_types = vec![0u32; batch * max_len];
            for (row, (_, enc)) in chunk.iter().enumerate() {
                let off = row * max_len;
                let ids = enc.get_ids();
                let mask = enc.get_attention_mask();
                let types = enc.get_type_ids();
                flat_ids[off..off + ids.len()].copy_from_slice(ids);
                flat_mask[off..off + mask.len()].copy_from_slice(mask);
                flat_types[off..off + types.len()].copy_from_slice(types);
            }

            let ids = candle_core::Tensor::from_vec(flat_ids, (batch, max_len), &self.device)
                .map_err(|e| KError::Store(format!("ids tensor: {e}")))?;
            let mask = candle_core::Tensor::from_vec(flat_mask, (batch, max_len), &self.device)
                .map_err(|e| KError::Store(format!("mask tensor: {e}")))?;
            let type_ids =
                candle_core::Tensor::from_vec(flat_types, (batch, max_len), &self.device)
                    .map_err(|e| KError::Store(format!("typeids tensor: {e}")))?;

            let output = guard
                .forward(&ids, &type_ids, Some(&mask))
                .map_err(|e| KError::Store(format!("forward: {e}")))?;
            let pooled = match self.pooling {
                Pooling::Cls => output
                    .narrow(1, 0, 1)
                    .and_then(|t| t.squeeze(1))
                    .and_then(|t| t.contiguous())
                    .map_err(|e| KError::Store(format!("cls pool: {e}")))?,
                Pooling::Mean => {
                    let mask_f32 = mask
                        .to_dtype(candle_core::DType::F32)
                        .map_err(|e| KError::Store(format!("mask cast: {e}")))?;
                    let mask_expanded = mask_f32
                        .unsqueeze(2)
                        .map_err(|e| KError::Store(format!("mask unsq: {e}")))?;
                    let sum = output
                        .broadcast_mul(&mask_expanded)
                        .and_then(|m| m.sum(1))
                        .map_err(|e| KError::Store(format!("sum: {e}")))?;
                    let count = mask_f32
                        .sum_keepdim(1)
                        .and_then(|c| c.clamp(1e-12, f64::INFINITY))
                        .map_err(|e| KError::Store(format!("count: {e}")))?;
                    sum.broadcast_div(&count)
                        .map_err(|e| KError::Store(format!("div: {e}")))?
                }
            };

            let norm = pooled
                .sqr()
                .and_then(|s| s.sum_keepdim(1))
                .and_then(|s| s.sqrt())
                .and_then(|s| s.clamp(1e-12, f64::INFINITY))
                .map_err(|e| KError::Store(format!("norm: {e}")))?;
            let normalized = pooled
                .broadcast_div(&norm)
                .map_err(|e| KError::Store(format!("norm div: {e}")))?;
            let vecs: Vec<Vec<f32>> = normalized
                .to_vec2()
                .map_err(|e| KError::Store(format!("to_vec2: {e}")))?;
            for ((orig_idx, _), vec) in chunk.iter().zip(vecs.into_iter()) {
                out[*orig_idx] = vec;
            }
        }
        Ok(out)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AiProvider;
    use aikoql_kernel::{
        ExtensionMap, Lifecycle, LifecycleState, Metadata, Origin, PropertyMap, SecurityDescriptor,
        KOID,
    };
    use std::sync::Arc;

    #[test]
    fn mock_returns_fixed_vector() {
        let p = MockEmbeddingProvider::with_dim(3);
        let v = p.embed("anything", None).unwrap();
        assert_eq!(v, vec![0.1, 0.1, 0.1]);
    }

    fn cos(a: &[f32], b: &[f32]) -> f32 {
        let (mut d, mut na, mut nb) = (0.0f32, 0.0f32, 0.0f32);
        for (x, y) in a.iter().zip(b) {
            d += x * y;
            na += x * x;
            nb += y * y;
        }
        d / (na.sqrt() * nb.sqrt())
    }

    #[test]
    fn model_slug_strips_repo_prefix() {
        assert_eq!(
            model_slug("sentence-transformers/all-MiniLM-L6-v2"),
            "all-MiniLM-L6-v2"
        );
        assert_eq!(model_slug("plainname"), "plainname");
    }

    #[test]
    #[cfg(feature = "embedding-candle")]
    fn from_local_missing_dir_is_clear_error() {
        // PRR-3: from_local must never download — a missing install errors
        // immediately instead of hitting the network.
        let tmp = std::env::temp_dir().join(format!(
            "aikoql-semantic-missing-model-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        let err = match CandleEmbedding::from_local(&tmp) {
            Ok(_) => panic!("from_local must fail on a missing install"),
            Err(e) => e,
        };
        let msg = format!("{err}");
        assert!(
            msg.contains("manifest") || msg.contains("NotFound"),
            "error should name the missing manifest, got: {msg}"
        );
    }

    // R6 (review round 3): install-time integrity — manifest + per-file
    // sha256, verified before every load. No network: fake files, only the
    // verification seam is exercised.

    fn write_fake_install(dir: &std::path::Path, hidden_size: u64) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            dir.join("config.json"),
            format!(r#"{{"hidden_size":{hidden_size}}}"#),
        )
        .unwrap();
        std::fs::write(dir.join("tokenizer.json"), "{}").unwrap();
        std::fs::write(dir.join("model.safetensors"), b"fake-weights").unwrap();
        write_manifest(dir, "test-model", Pooling::Mean).unwrap();
    }

    fn temp_install_dir(tag: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("aikoql-semantic-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        p
    }

    #[test]
    #[cfg(feature = "embedding-candle")]
    fn a_distilbert_config_installs_its_width_is_called_dim() {
        // DistilBERT names its width `dim`, not `hidden_size`: an entity-tagging model built on it must install
        let dir = temp_install_dir("distilbert");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.json"), r#"{"dim":768}"#).unwrap();
        std::fs::write(dir.join("tokenizer.json"), "{}").unwrap();
        std::fs::write(dir.join("model.safetensors"), b"fake-weights").unwrap();
        write_manifest(&dir, "test-ner", Pooling::Mean).unwrap();
        let m: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("manifest.json")).unwrap())
                .unwrap();
        assert_eq!(m["embedding_dimension"], 768);
        verify_install(&dir).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(feature = "embedding-candle")]
    fn an_installed_model_reports_the_id_its_manifest_records() {
        let dir = temp_install_dir("identity");
        write_fake_install(&dir, 384);
        assert_eq!(manifest_model_id(&dir), "test-model");
        assert_eq!(manifest_model_id(&dir.join("nowhere")), "");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(feature = "embedding-candle")]
    fn a_local_model_that_cannot_name_itself_is_refused() {
        // Without an identity an index could not tell which model made its vectors, and the query
        // check would let a different model score them. A manifest with no model_id fails closed.
        let dir = temp_install_dir("no-identity");
        write_fake_install(&dir, 384);
        let mut m: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("manifest.json")).unwrap())
                .unwrap();
        m.as_object_mut().unwrap().remove("model_id");
        std::fs::write(dir.join("manifest.json"), m.to_string()).unwrap();
        let msg = match CandleEmbedding::from_local(&dir) {
            Ok(_) => panic!("must not load a model with no identity"),
            Err(e) => e.to_string(),
        };
        assert!(msg.contains("model_id"), "says what is missing: {msg}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(feature = "embedding-openai")]
    fn a_remote_endpoint_names_itself_by_model_never_by_its_url() {
        let p = OpenAiEmbeddingProvider::new(
            "http://user:secret@localhost:11434/?key=abc",
            "nomic-embed-text",
            None,
        );
        assert_eq!(p.identity(), "http:nomic-embed-text");
        let same_model_elsewhere =
            OpenAiEmbeddingProvider::new("http://ollama.svc:80", "nomic-embed-text", None);
        assert_eq!(p.identity(), same_model_elsewhere.identity());
    }

    #[test]
    #[cfg(feature = "embedding-candle")]
    fn verify_install_accepts_untampered_dir() {
        let dir = temp_install_dir("verify-ok");
        write_fake_install(&dir, 384);
        verify_install(&dir).expect("untampered install must verify");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(feature = "embedding-candle")]
    fn verify_install_rejects_tampered_file() {
        let dir = temp_install_dir("verify-tamper");
        write_fake_install(&dir, 384);
        // Tamper AFTER the manifest was written.
        std::fs::write(dir.join("tokenizer.json"), b"tampered").unwrap();
        let err = verify_install(&dir).unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("checksum mismatch"), "got: {msg}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(feature = "embedding-candle")]
    fn verify_install_rejects_missing_manifest() {
        let dir = temp_install_dir("verify-nomanifest");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.json"), r#"{"hidden_size":384}"#).unwrap();
        std::fs::write(dir.join("tokenizer.json"), "{}").unwrap();
        std::fs::write(dir.join("model.safetensors"), b"fake-weights").unwrap();
        let err = verify_install(&dir).unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("manifest"), "got: {msg}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(feature = "embedding-candle")]
    fn verify_install_rejects_dimension_change() {
        let dir = temp_install_dir("verify-dim");
        write_fake_install(&dir, 384);
        // Swap in a config with a different hidden_size and rewrite the
        // manifest so its file hashes still match — the tamper here is the
        // dimension, which the hash check cannot see (belt+braces: a plain
        // byte tamper of config.json is already caught by the hash check).
        std::fs::write(dir.join("config.json"), r#"{"hidden_size":768}"#).unwrap();
        let manifest = serde_json::json!({
            "format": 1,
            "model_id": "test-model",
            "embedding_dimension": 384,
            "files": {
                "config.json": sha256_hex(&dir.join("config.json")).unwrap(),
                "tokenizer.json": sha256_hex(&dir.join("tokenizer.json")).unwrap(),
                "model.safetensors": sha256_hex(&dir.join("model.safetensors")).unwrap(),
            },
        });
        std::fs::write(
            dir.join("manifest.json"),
            serde_json::to_string(&manifest).unwrap(),
        )
        .unwrap();
        let err = verify_install(&dir).unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("dimension changed"), "got: {msg}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(feature = "embedding-candle")]
    fn candle_embeddings_distinguish_texts() {
        // Sanity gate for the model path: unrelated English texts must not
        // collapse onto the same vector (degenerate pooling shows up as
        // cosines ≥0.9 for everything, which silently wrecks semantic recall).
        let p = CandleEmbedding::new().expect("load model");
        let gibberish = p.embed("quadruple zulu wendigo galvanize", None).unwrap();
        let chunker = p
            .embed("MockDocumentChunker splits documents into chunks", None)
            .unwrap();
        let graph = p
            .embed(
                "the graph API panics when it truncates a multibyte string property",
                None,
            )
            .unwrap();
        let graph2 = p
            .embed(
                "the graph API panics when it truncates a multibyte string property",
                None,
            )
            .unwrap();
        let g_g = cos(&graph, &graph2);
        let g_c = cos(&graph, &chunker);
        let g_gib = cos(&graph, &gibberish);
        println!("same-text cosine: {g_g:.3}, unrelated: {g_c:.3}, gibberish: {g_gib:.3}");
        assert!(g_g > 0.99, "embedding must be deterministic");
        assert!(
            g_c < 0.8,
            "unrelated texts collapse (cosine {g_c:.3}) — pooling is degenerate"
        );
        assert!(g_gib < 0.8, "gibberish collapses (cosine {g_gib:.3})");
    }

    #[test]
    #[cfg(feature = "embedding-openai")]
    fn openai_config_validation() {
        let p = OpenAiEmbeddingProvider::new("http://localhost:99999", "test-model", None);
        // Should fail to connect — not a real server at that point.
        let result = p.embed("test", None);
        assert!(result.is_err());
    }

    // ---- EmbeddingEnricher tests ----

    fn test_ko(props: PropertyMap) -> KnowledgeObject {
        KnowledgeObject {
            koid: KOID::from_bytes([0u8; 16]),
            version: 1,
            commit_ts: 0,
            metadata: Metadata {
                type_name: "note".into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
            properties: props,
            semantic: None,
            relationships: vec![],
            event_refs: vec![],
            security: SecurityDescriptor {
                owner: "test".into(),
                acl: vec![],
                classification: None,
            },
            lifecycle: Lifecycle {
                state: LifecycleState::Draft,
                origin: Origin::Human,
            },
            extensions: ExtensionMap::new(),
        }
    }

    #[test]
    fn enricher_extracts_text_and_embeds() {
        let mock = Arc::new(MockEmbeddingProvider::with_dim(3));
        let enricher = EmbeddingEnricher::new(mock, "mock-model");

        let mut props = PropertyMap::new();
        props.insert("body".into(), Value::Text("hello world".into()));
        let ko = test_ko(props);

        let result = enricher.enrich(&ko, None).unwrap();
        assert_eq!(result.embedding_model.as_deref(), Some("mock-model"));
        assert_eq!(result.embedding, Some(vec![0.1, 0.1, 0.1]));
        assert!(result.summary.is_none());
    }

    #[test]
    fn enricher_skips_empty_ko() {
        let mock = Arc::new(MockEmbeddingProvider::new());
        let enricher = EmbeddingEnricher::new(mock, "mock-model");

        let ko = test_ko(PropertyMap::new());

        let result = enricher.enrich(&ko, None).unwrap();
        // No text properties → no embedding.
        assert!(result.embedding.is_none());
        assert!(result.embedding_model.is_none());
    }

    #[test]
    fn pooling_is_read_strictly_from_a_sentence_transformers_pooling_config() {
        let cfg = |cls: bool, mean: bool, extra: &str| {
            format!(
                r#"{{"pooling_mode_cls_token": {cls}, "pooling_mode_mean_tokens": {mean}{extra}}}"#
            )
        };
        assert_eq!(Pooling::parse(&cfg(true, false, "")), Ok(Pooling::Cls));
        assert_eq!(Pooling::parse(&cfg(false, true, "")), Ok(Pooling::Mean));
        // a mode the engine does not implement is refused, never read as the mean
        for mode in [
            "pooling_mode_max_tokens",
            "pooling_mode_lasttoken",
            "pooling_mode_weightedmean_tokens",
            "pooling_mode_mean_sqrt_len_tokens",
        ] {
            let e =
                Pooling::parse(&cfg(false, false, &format!(r#", "{mode}": true"#))).unwrap_err();
            assert!(e.contains(mode), "{e}");
        }
        // two modes at once (concatenated vectors) is not supported either
        assert!(Pooling::parse(&cfg(true, true, "")).is_err());
        // silent, empty or unreadable is an error too: the caller decides what an absent file means
        assert!(Pooling::parse(&cfg(false, false, "")).is_err());
        assert!(Pooling::parse("{}").is_err());
        assert!(Pooling::parse("not json").is_err());
        assert!(Pooling::parse("").is_err());
        assert_eq!(Pooling::from_name("cls"), Pooling::Cls);
        assert_eq!(Pooling::from_name("mean"), Pooling::Mean);
        assert_eq!(Pooling::from_name("something else"), Pooling::Mean);
    }

    #[test]
    fn a_repo_declares_a_pooling_module_in_modules_json() {
        let st = r#"[{"idx":0,"name":"0","path":"","type":"sentence_transformers.models.Transformer"},
                     {"idx":1,"name":"1","path":"1_Pooling","type":"sentence_transformers.models.Pooling"}]"#;
        assert!(lists_pooling_module(st));
        assert!(!lists_pooling_module(
            r#"[{"idx":0,"path":"","type":"sentence_transformers.models.Transformer"}]"#
        ));
        assert!(!lists_pooling_module("not json"));
        assert!(!lists_pooling_module("[]"));
    }

    #[test]
    fn a_cls_pooled_install_has_its_own_identity_so_it_never_shares_vectors_with_a_mean_pooled_one()
    {
        assert_eq!(
            pooled_identity("BAAI/bge-small-en-v1.5", Pooling::Mean),
            "BAAI/bge-small-en-v1.5"
        );
        assert_eq!(
            pooled_identity("BAAI/bge-small-en-v1.5", Pooling::Cls),
            "BAAI/bge-small-en-v1.5@cls"
        );
        assert_eq!(
            pooled_identity("", Pooling::Cls),
            "",
            "an install that cannot name itself stays refused"
        );
    }

    #[test]
    #[cfg(feature = "embedding-candle")]
    fn the_manifest_records_the_pooling_and_an_old_manifest_without_one_is_the_mean() {
        let dir = temp_install_dir("pooling");
        write_fake_install(&dir, 384);
        assert_eq!(
            manifest_pooling(&dir),
            Pooling::Mean,
            "a manifest from before pooling existed"
        );
        write_manifest(&dir, "test-model", Pooling::Cls).unwrap();
        assert_eq!(manifest_pooling(&dir), Pooling::Cls);
        verify_install(&dir).unwrap(); // the extra key does not disturb the integrity check
        assert_eq!(manifest_pooling(&dir.join("nowhere")), Pooling::Mean);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A CLS-pooled model (bge) must give sentence-transformers' vectors, not mean-pooled ones. Needs `BAAI/bge-small-en-v1.5`
    /// installed (`aikoql model install BAAI/bge-small-en-v1.5`); `AIKOQL_BGE_TEST_MODEL` names its directory.
    #[test]
    #[cfg(feature = "embedding-candle")]
    fn a_cls_pooled_model_gives_the_reference_vectors() {
        let Some(dir) = std::env::var_os("AIKOQL_BGE_TEST_MODEL")
            .map(std::path::PathBuf::from)
            .filter(|d| d.is_dir())
        else {
            eprintln!("[SKIP] AIKOQL_BGE_TEST_MODEL not set");
            return;
        };
        let m = CandleEmbedding::from_local(&dir).unwrap();
        // sentence-transformers 5.x, normalize_embeddings=True, first 8 of 384 dimensions
        let golden: [(&str, [f32; 8]); 3] = [
            (
                "Ed Wood directed Plan 9 from Outer Space, starring Bela Lugosi.",
                [
                    -0.05614, 0.00841, -0.04225, -0.05015, -0.0045, 0.03153, -0.0238, -0.03612,
                ],
            ),
            (
                "Paris is the capital of France.",
                [
                    0.00052, -0.00788, 0.00754, 0.00417, 0.01519, 0.03933, 0.02387, 0.04403,
                ],
            ),
            (
                "Who directed Plan 9 from Outer Space?",
                [
                    -0.05115, 0.01343, -0.05782, -0.05984, -0.00564, 0.03835, -0.07031, -0.01113,
                ],
            ),
        ];
        for (text, want) in golden {
            let v = m.embed(text, None).unwrap();
            assert_eq!(v.len(), 384);
            assert!(
                (v.iter().map(|x| x * x).sum::<f32>().sqrt() - 1.0).abs() < 1e-4,
                "unit length"
            );
            for (got, want) in v.iter().zip(want) {
                assert!(
                    (got - want).abs() < 2e-3,
                    "{text:?}: {got} vs the reference {want}"
                );
            }
        }
    }

    /// Any embedding model on a GPU must agree with the CPU, not only the default one (a larger model, CLS pooling). Runs in a GPU
    /// build (`--features metal` or `cuda`) when `AIKOQL_EMBED_TEST_MODEL` names an installed model's directory.
    #[test]
    #[cfg(all(feature = "embedding-candle", any(feature = "metal", feature = "cuda")))]
    fn an_embedding_model_on_a_gpu_agrees_with_the_cpu() {
        use crate::device::{select, DevicePref};
        let Some(dir) = std::env::var_os("AIKOQL_EMBED_TEST_MODEL")
            .map(std::path::PathBuf::from)
            .filter(|d| d.is_dir())
        else {
            eprintln!("[SKIP] AIKOQL_EMBED_TEST_MODEL not set");
            return;
        };
        let gpu = match select(DevicePref::Auto) {
            Ok(d) if !d.is_cpu() => d,
            _ => {
                eprintln!("[SKIP] no GPU on this machine");
                return;
            }
        };
        let cpu = CandleEmbedding::from_local_on(&dir, &candle_core::Device::Cpu).unwrap();
        let on_gpu = CandleEmbedding::from_local_on(&dir, &gpu).unwrap();
        let long = "the weather was mild and nothing happened. ".repeat(40);
        for text in [
            "Ed Wood directed Plan 9 from Outer Space, starring Bela Lugosi.",
            "Paris is the capital of France.",
            "a",
            "Zoë Kravitz met 日本語 speakers in Zürich.",
            long.as_str(),
        ] {
            let (a, b) = (
                cpu.embed(text, None).unwrap(),
                on_gpu.embed(text, None).unwrap(),
            );
            assert_eq!(a.len(), b.len());
            let dot: f32 = a.iter().zip(&b).map(|(x, y)| x * y).sum();
            assert!(
                dot > 0.9995,
                "cosine {dot} on {:?}",
                text.chars().take(30).collect::<String>()
            );
        }
    }

    #[test]
    fn mock_embed_batch_preserves_count_and_dim() {
        let p = MockEmbeddingProvider::with_dim(4);
        let out = p.embed_batch(&["a", "b", "c"], None).unwrap();
        assert_eq!(out.len(), 3);
        assert!(out.iter().all(|v| v.len() == 4));
        assert!(p.embed_batch(&[], None).unwrap().is_empty());
    }

    #[cfg(feature = "embedding-openai")]
    #[test]
    fn openai_and_gemini_embedding_urls_and_identities() {
        let oa = OpenAiEmbeddingProvider::openai("text-embedding-3-small", "k");
        assert_eq!(oa.embeddings_url(), "https://api.openai.com/v1/embeddings");
        assert_eq!(oa.identity(), "http:text-embedding-3-small");

        let gm = OpenAiEmbeddingProvider::gemini("gemini-embedding-001", "k");
        assert_eq!(
            gm.embeddings_url(),
            "https://generativelanguage.googleapis.com/v1beta/openai/embeddings"
        );
        assert_eq!(gm.identity(), "http:gemini-embedding-001");

        let ollama =
            OpenAiEmbeddingProvider::new("http://localhost:11434/", "nomic-embed-text", None);
        assert_eq!(
            ollama.embeddings_url(),
            "http://localhost:11434/v1/embeddings"
        );
    }
}
