//! Cross-encoder reranking: a query and each candidate passage are read together, so the score can use word
//! order and context that the separate vectors of an embedding model cannot. It re-scores a short list from the
//! first-stage retrieval; it never searches by itself.

use aikoql_kernel::KResult;

/// Scores candidate passages against a query, higher is more relevant. Scores have no fixed scale (a cross-encoder
/// returns raw logits, often negative): callers compare them with each other only.
pub trait Reranker: Send + Sync {
    /// The model's identity, recorded with what it ranked.
    fn model_id(&self) -> String;
    /// One score per `docs` entry, in order.
    fn score(&self, query: &str, docs: &[&str]) -> KResult<Vec<f32>>;
}

/// Counts the query words each passage contains. For tests that need a deterministic reranker.
pub struct MockReranker;

impl Reranker for MockReranker {
    fn model_id(&self) -> String {
        "mock-overlap".into()
    }

    fn score(&self, query: &str, docs: &[&str]) -> KResult<Vec<f32>> {
        let q: std::collections::BTreeSet<String> =
            query.split_whitespace().map(|w| w.to_lowercase()).collect();
        Ok(docs
            .iter()
            .map(|d| {
                let d = d.to_lowercase();
                q.iter().filter(|w| d.contains(w.as_str())).count() as f32
            })
            .collect())
    }
}

/// A BERT cross-encoder run on the CPU: the model, a pooler over the first token, and a one-output classifier head
/// (what `BertForSequenceClassification` is). Loaded from the same checksummed model store as the embedder.
#[cfg(feature = "embedding-candle")]
pub struct CandleCrossEncoder {
    model: std::sync::Mutex<candle_transformers::models::bert::BertModel>,
    pooler: candle_nn::Linear,
    classifier: candle_nn::Linear,
    tokenizer: tokenizers::Tokenizer,
    device: candle_core::Device,
    identity: String,
}

#[cfg(feature = "embedding-candle")]
impl CandleCrossEncoder {
    /// Passages are cut to this many tokens (query and passage together): the cost is quadratic in length, and the
    /// answer to a question is almost always in the first part of a passage.
    pub const MAX_TOKENS: usize = 256;

    /// Load an installed model (`aikoql model install cross-encoder/ms-marco-MiniLM-L-6-v2`). No network.
    pub fn from_local(dir: &std::path::Path) -> KResult<Self> {
        Self::from_local_on(dir, &crate::device::current())
    }

    /// `from_local` on a chosen device (the CPU, or a GPU in a build that has one).
    pub fn from_local_on(dir: &std::path::Path, device: &candle_core::Device) -> KResult<Self> {
        use aikoql_kernel::KError;
        crate::provider::verify_install(dir)?;
        let identity = crate::provider::manifest_model_id(dir);
        if identity.is_empty() {
            return Err(KError::Store(format!(
                "model at {} has no model_id in its manifest.json: reinstall it",
                dir.display()
            )));
        }
        let config_raw = std::fs::read_to_string(dir.join("config.json"))
            .map_err(|e| KError::Store(format!("read config: {e}")))?;
        let config: candle_transformers::models::bert::Config =
            serde_json::from_str(&config_raw)
                .map_err(|e| KError::Store(format!("parse config: {e}")))?;
        let mut tokenizer = tokenizers::Tokenizer::from_file(dir.join("tokenizer.json"))
            .map_err(|e| KError::Store(format!("load tokenizer: {e}")))?;
        tokenizer
            .with_truncation(Some(tokenizers::TruncationParams {
                max_length: Self::MAX_TOKENS,
                strategy: tokenizers::TruncationStrategy::OnlySecond,
                ..Default::default()
            }))
            .map_err(|e| KError::Store(format!("tokenizer truncation: {e}")))?;
        tokenizer.with_padding(Some(tokenizers::PaddingParams {
            strategy: tokenizers::PaddingStrategy::BatchLongest,
            ..Default::default()
        }));
        let device = device.clone();
        let vb = unsafe {
            candle_nn::VarBuilder::from_mmaped_safetensors(
                &[dir.join("model.safetensors")],
                candle_core::DType::F32,
                &device,
            )
        }
        .map_err(|e| KError::Store(format!("load weights: {e}")))?;
        let h = config.hidden_size;
        let load = |what: &str, r: candle_core::Result<candle_nn::Linear>| {
            r.map_err(|e| KError::Store(format!("{what}: {e} (not a cross-encoder checkpoint?)")))
        };
        let pooler = load(
            "pooler",
            candle_nn::linear(h, h, vb.pp("bert.pooler.dense")),
        )?;
        let classifier = load(
            "classifier head",
            candle_nn::linear(h, 1, vb.pp("classifier")),
        )?;
        let model = candle_transformers::models::bert::BertModel::load(vb, &config)
            .map_err(|e| KError::Store(format!("init model: {e}")))?;
        Ok(Self {
            model: std::sync::Mutex::new(model),
            pooler,
            classifier,
            tokenizer,
            device,
            identity,
        })
    }
}

#[cfg(feature = "embedding-candle")]
impl Reranker for CandleCrossEncoder {
    fn model_id(&self) -> String {
        self.identity.clone()
    }

    fn score(&self, query: &str, docs: &[&str]) -> KResult<Vec<f32>> {
        // A batch is padded to its longest passage, and the cost is linear in that length for every row. Passages
        // of similar length go together, in small chunks, so a short one is never padded to the longest of 50
        // (measured: 60 ms per pair in one batch of mixed lengths). Scores go back in the order given.
        const CHUNK: usize = 8;
        let mut by_len: Vec<usize> = (0..docs.len()).collect();
        by_len.sort_by_key(|&i| docs[i].len());
        let mut out = vec![0.0f32; docs.len()];
        for chunk in by_len.chunks(CHUNK) {
            let batch: Vec<&str> = chunk.iter().map(|&i| docs[i]).collect();
            for (&i, s) in chunk.iter().zip(self.score_batch(query, &batch)?) {
                out[i] = s;
            }
        }
        Ok(out)
    }
}

#[cfg(feature = "embedding-candle")]
impl CandleCrossEncoder {
    fn score_batch(&self, query: &str, docs: &[&str]) -> KResult<Vec<f32>> {
        use aikoql_kernel::KError;
        use candle_core::Tensor;
        use candle_nn::Module;
        if docs.is_empty() {
            return Ok(Vec::new());
        }
        let err = |what: &str| {
            let what = what.to_string();
            move |e: &dyn std::fmt::Display| KError::Store(format!("{what}: {e}"))
        };
        let _gpu = crate::device::exclusive(&self.device); // one model at a time on a GPU
        let pairs: Vec<tokenizers::EncodeInput> = docs
            .iter()
            .map(|d| tokenizers::EncodeInput::Dual(query.into(), (*d).into()))
            .collect();
        let enc = self
            .tokenizer
            .encode_batch(pairs, true)
            .map_err(|e| err("tokenize")(&e))?;
        let (n, len) = (enc.len(), enc[0].get_ids().len());
        let flat = |f: fn(&tokenizers::Encoding) -> &[u32]| -> Vec<u32> {
            enc.iter().flat_map(|e| f(e).iter().copied()).collect()
        };
        let tensor = |v: Vec<u32>| {
            Tensor::from_vec(v, (n, len), &self.device).map_err(|e| err("tensor")(&e))
        };
        let ids = tensor(flat(|e| e.get_ids()))?;
        let types = tensor(flat(|e| e.get_type_ids()))?;
        let mask = tensor(flat(|e| e.get_attention_mask()))?;
        // justified: Mutex poison is unrecoverable
        let out = self
            .model
            .lock()
            .unwrap()
            .forward(&ids, &types, Some(&mask))
            .map_err(|e| err("forward")(&e))?;
        let first = out
            .narrow(1, 0, 1)
            .and_then(|t| t.squeeze(1))
            .and_then(|t| t.contiguous()) // Accelerate's matmul requires a contiguous input
            .map_err(|e| err("first token")(&e))?;
        let logits = self
            .pooler
            .forward(&first)
            .and_then(|t| t.tanh())
            .and_then(|t| self.classifier.forward(&t))
            .and_then(|t| t.squeeze(1))
            .and_then(|t| t.to_vec1::<f32>())
            .map_err(|e| err("head")(&e))?;
        Ok(logits)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mock_prefers_the_passage_that_shares_more_query_words() {
        let s = MockReranker
            .score("quokka zoo", &["a quokka at the zoo", "weekly status"])
            .unwrap();
        assert!(s[0] > s[1]);
        assert_eq!(s.len(), 2);
    }

    /// The real model, when one is installed (`aikoql model install cross-encoder/ms-marco-MiniLM-L-6-v2`).
    #[cfg(feature = "embedding-candle")]
    #[test]
    fn the_cross_encoder_scores_an_answering_passage_above_an_unrelated_one() {
        let Some(dir) = installed() else {
            eprintln!("[SKIP] cross-encoder not installed");
            return;
        };
        let ce = super::CandleCrossEncoder::from_local(&dir).unwrap();
        let s = ce
            .score(
                "How many people live in Berlin?",
                &[
                    "Berlin has a population of about 3.7 million people.",
                    "The mitochondria is the organelle that produces most of a cell's energy.",
                    "Berlin is the capital of Germany.",
                ],
            )
            .unwrap();
        assert_eq!(s.len(), 3);
        assert!(
            s[0] > s[1] && s[0] > s[2],
            "the answering passage ranks first: {s:?}"
        );
        assert!(ce.model_id().contains("ms-marco"), "{}", ce.model_id());
        // golden: the reference implementation (sentence-transformers CrossEncoder, same checkpoint) gives these
        for (got, want) in s.iter().zip([9.372f32, -11.1881, -1.944]) {
            assert!(
                (got - want).abs() < 0.05,
                "logits match the reference: {s:?}"
            );
        }
    }

    #[cfg(feature = "embedding-candle")]
    #[test]
    fn scoring_does_not_depend_on_what_else_is_in_the_batch() {
        let Some(dir) = installed() else {
            return;
        };
        let ce = super::CandleCrossEncoder::from_local(&dir).unwrap();
        let q = "capital of France";
        let a = "Paris is the capital and largest city of France.";
        let alone = ce.score(q, &[a]).unwrap()[0];
        let batched = ce.score(q, &["a much longer passage about something else entirely, with many more words in it to force padding", a]).unwrap()[1];
        assert!(
            (alone - batched).abs() < 1e-2,
            "padding must not change a score: {alone} vs {batched}"
        );
    }

    #[cfg(feature = "embedding-candle")]
    #[test]
    fn scores_come_back_in_the_order_the_passages_were_given_whatever_their_lengths() {
        let Some(dir) = installed() else {
            return;
        };
        let ce = super::CandleCrossEncoder::from_local(&dir).unwrap();
        let q = "capital of France";
        let long = "Paris is the capital and largest city of France. ".repeat(12);
        let docs = [
            "Paris is the capital of France.",
            long.as_str(),
            "Bananas are yellow.",
            "France has Paris as its capital city and a large population.",
            long.as_str(),
            "Cats sleep a lot.",
            "Paris.",
        ];
        let together = ce.score(q, &docs).unwrap();
        assert_eq!(together.len(), docs.len());
        for (i, d) in docs.iter().enumerate() {
            let alone = ce.score(q, &[d]).unwrap()[0];
            assert!(
                (alone - together[i]).abs() < 1e-2,
                "passage {i} keeps its own score: {alone} vs {}",
                together[i]
            );
        }
    }

    /// Diagnostic, not a gate: `cargo test -p aikoql-semantic --release -- --ignored --nocapture rerank_speed`.
    #[cfg(feature = "embedding-candle")]
    #[test]
    #[ignore]
    fn rerank_speed() {
        let Some(dir) = installed() else {
            return;
        };
        let ce = super::CandleCrossEncoder::from_local(&dir).unwrap();
        let passage = "Scott Derrickson (born July 16, 1966) is an American director, screenwriter and producer. He lives in Los Angeles, California. He is best known for directing horror films such as Sinister, The Exorcism of Emily Rose, and Deliver Us From Evil, as well as the 2016 Marvel Cinematic Universe installment, Doctor Strange.";
        // passages of mixed length (about 60 to 300 tokens), as real ones are
        let long: Vec<String> = (0..30).map(|i| passage.repeat(1 + i % 5)).collect();
        let docs: Vec<&str> = long.iter().map(String::as_str).collect();
        ce.score(
            "Were Scott Derrickson and Ed Wood of the same nationality?",
            &docs,
        )
        .unwrap();
        let t = std::time::Instant::now();
        for _ in 0..3 {
            ce.score(
                "Were Scott Derrickson and Ed Wood of the same nationality?",
                &docs,
            )
            .unwrap();
        }
        eprintln!(
            "RERANK_SPEED: {:.1} ms per pair ({} pairs)",
            t.elapsed().as_secs_f64() * 1000.0 / 3.0 / 30.0,
            docs.len()
        );
    }

    #[cfg(feature = "embedding-candle")]
    fn installed() -> Option<std::path::PathBuf> {
        let home = std::env::var_os("HOME")?;
        let dir = std::path::PathBuf::from(home)
            .join(".aikoql")
            .join("models")
            .join(crate::provider::model_slug(
                "cross-encoder/ms-marco-MiniLM-L-6-v2",
            ));
        dir.is_dir().then_some(dir)
    }
}
