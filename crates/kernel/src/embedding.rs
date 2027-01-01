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

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const RECALL_CACHE_CAPACITY: usize = 64;
const RECALL_CACHE_TTL: Duration = Duration::from_secs(30);

#[derive(PartialEq, Eq)]
pub(crate) struct RecallEmbeddingKey {
    pub tenant: Option<String>,
    pub subject: String,
    pub run: String,
    pub model: String,
    pub query: [u8; 32],
}

struct RecallEmbedding {
    key: RecallEmbeddingKey,
    expires: Instant,
    vector: Vec<f32>,
}

#[derive(Default)]
pub(crate) struct RecallEmbeddingCache(Mutex<VecDeque<RecallEmbedding>>);

impl RecallEmbeddingCache {
    pub(crate) fn get(&self, key: &RecallEmbeddingKey) -> Option<Vec<f32>> {
        let now = Instant::now();
        let mut entries = self.0.lock().ok()?;
        entries.retain(|entry| entry.expires > now);
        let index = entries.iter().position(|entry| &entry.key == key)?;
        let hit = entries.remove(index)?;
        let vector = hit.vector.clone();
        entries.push_back(hit);
        Some(vector)
    }

    pub(crate) fn insert(&self, key: RecallEmbeddingKey, vector: &[f32]) {
        if vector.is_empty() || vector.len() > 4096 || vector.iter().any(|v| !v.is_finite()) {
            return;
        }
        let Ok(mut entries) = self.0.lock() else {
            return;
        };
        let now = Instant::now();
        entries.retain(|entry| entry.expires > now && entry.key != key);
        if entries.len() == RECALL_CACHE_CAPACITY {
            entries.pop_front();
        }
        entries.push_back(RecallEmbedding {
            key,
            expires: now + RECALL_CACHE_TTL,
            vector: vector.to_vec(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recall_cache_drops_expired_entries_and_does_not_keep_invalid_vectors() {
        let key = || RecallEmbeddingKey {
            tenant: None,
            subject: "alice".into(),
            run: "one".into(),
            model: "test".into(),
            query: [42; 32],
        };
        let cache = RecallEmbeddingCache::default();
        cache.insert(key(), &[f32::NAN]);
        assert!(cache.get(&key()).is_none());
        cache.insert(key(), &[1.0]);
        assert_eq!(cache.get(&key()), Some(vec![1.0]));
        cache.0.lock().unwrap()[0].expires = Instant::now();
        assert!(cache.get(&key()).is_none());
    }
}
