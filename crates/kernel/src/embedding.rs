//! Embedding provider plugin interface — query-time text→vector.
//!
//! Like `IndexMaintainerApi`: trait lives in the kernel, implementations live
//! in engine crates with their own deps (HTTP clients, ML runtimes).
//! ponytail: trait-only module, impls in aikoql-semantic.

use crate::knowledge::kom::KResult;

/// Minimal trait for text → vector embedding at query time.
/// Separate from the semantic crate's `AiProvider` (which enriches whole KOs) —
/// this is the query-time interface.
pub trait EmbeddingProvider: Send + Sync {
    /// Embed `text` as a float vector. `model` optionally overrides the
    /// provider's configured default model.
    fn embed(&self, text: &str, model: Option<&str>) -> KResult<Vec<f32>>;

    /// Embed a batch of texts in one call, preserving input order.
    /// Providers that support native batching (OpenAI/Gemini HTTP, Candle)
    /// override this to avoid per-item round-trips or scalar forward passes.
    fn embed_batch(&self, texts: &[&str], model: Option<&str>) -> KResult<Vec<Vec<f32>>> {
        let mut out = Vec::with_capacity(texts.len());
        for t in texts {
            out.push(self.embed(t, model)?);
        }
        Ok(out)
    }

    /// Which model this is, e.g. `sentence-transformers/all-MiniLM-L6-v2` or
    /// `http:<url>|<model>`. Recorded with the embeddings an ingest produces so a
    /// later query is never scored against vectors from a different model.
    /// Empty = unknown (the check is then skipped).
    fn identity(&self) -> String {
        String::new()
    }
}
