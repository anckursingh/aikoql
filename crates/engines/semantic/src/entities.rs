//! Named-entity extraction: the entities a passage mentions, so passages that share one can be linked. A small
//! token classifier (DistilBERT, one label: "any named entity") runs on the CPU, locally; no text leaves the machine.
//! It was trained on an LLM's entity labels, so it finds works, events and products as well as people and places.

use aikoql_kernel::KResult;

/// Entities in a text, in the order they first appear, each once. Names are as written; `normalize_entity` makes two
/// spellings of one name equal.
pub trait EntityExtractor: Send + Sync {
    /// The model's identity, recorded with what it extracted so a model change re-extracts.
    fn model_id(&self) -> String;
    fn extract(&self, text: &str) -> KResult<Vec<String>>;
}

/// The key two spellings of one entity share: lower case, punctuation turned into spaces, spaces collapsed.
pub fn normalize_entity(name: &str) -> String {
    let mapped: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '_' {
                c.to_lowercase().next().unwrap_or(c)
            } else {
                ' '
            }
        })
        .collect();
    mapped.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Token labels of the entity classifier: outside, first token of an entity, inside an entity.
const OUTSIDE: usize = 0;
const BEGIN: usize = 1;

/// Joins per-token labels into entity spans: a `BEGIN` token starts an entity, an `INSIDE` token extends the open one
/// (or starts one if none is open), anything else closes it. `offsets` are each token's byte range in the text;
/// special tokens (an empty range) are skipped and do not close an entity.
pub(crate) fn entities_from_labels(
    text: &str,
    offsets: &[(usize, usize)],
    labels: &[usize],
) -> Vec<String> {
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut open = false;
    for (&(s, e), &label) in offsets.iter().zip(labels) {
        if s == e {
            continue;
        }
        match (label, open) {
            (OUTSIDE, _) => open = false,
            (BEGIN, _) | (_, false) => {
                spans.push((s, e));
                open = true;
            }
            (_, true) => {
                if let Some(last) = spans.last_mut() {
                    last.1 = e;
                }
            }
        }
    }
    let mut seen = std::collections::BTreeSet::new();
    spans
        .into_iter()
        .filter_map(|(s, e)| text.get(s..e))
        .map(str::trim)
        .filter(|t| t.chars().count() > 1 && seen.insert(t.to_string()))
        .map(String::from)
        .collect()
}

/// A long text is read in pieces of about this many characters (about 250 tokens: the classifier was trained on at most
/// 320), cut at a space, so no part of a long memory goes unread.
const PIECE_CHARS: usize = 1000;
/// Cost bound: a text is read to this many pieces (about 24,000 characters).
const MAX_PIECES: usize = 24;

/// The text cut into pieces, each with its byte offset in the text. Cuts fall at whitespace when there is any.
pub(crate) fn pieces(text: &str) -> Vec<(usize, &str)> {
    let mut out = Vec::new();
    let mut start = 0;
    while start < text.len() && out.len() < MAX_PIECES {
        let mut end = (start + PIECE_CHARS).min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        if end < text.len() {
            if let Some(sp) = text[start..end].rfind(char::is_whitespace) {
                if sp > 0 {
                    end = start + sp;
                }
            }
        }
        out.push((start, &text[start..end]));
        start = end;
    }
    out
}

/// The DistilBERT entity classifier on the CPU: the encoder plus one linear head over each token (what
/// `DistilBertForTokenClassification` is). Loaded from the same checksummed model store as the embedder.
#[cfg(feature = "embedding-candle")]
pub struct CandleEntityExtractor {
    model: std::sync::Mutex<candle_transformers::models::distilbert::DistilBertModel>,
    classifier: candle_nn::Linear,
    tokenizer: tokenizers::Tokenizer,
    device: candle_core::Device,
    identity: String,
}

#[cfg(feature = "embedding-candle")]
impl CandleEntityExtractor {
    /// A piece is cut to this many tokens, the length the classifier was trained at.
    pub const MAX_TOKENS: usize = 320;
    const LABELS: usize = 3;

    /// Load an installed model (`aikoql model install anckursingh/aikoql`). No network.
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
        let config: candle_transformers::models::distilbert::Config =
            serde_json::from_str(&config_raw)
                .map_err(|e| KError::Store(format!("parse config: {e}")))?;
        let mut tokenizer = tokenizers::Tokenizer::from_file(dir.join("tokenizer.json"))
            .map_err(|e| KError::Store(format!("load tokenizer: {e}")))?;
        tokenizer
            .with_truncation(Some(tokenizers::TruncationParams {
                max_length: Self::MAX_TOKENS,
                ..Default::default()
            }))
            .map_err(|e| KError::Store(format!("tokenizer truncation: {e}")))?;
        let device = device.clone();
        let vb = unsafe {
            candle_nn::VarBuilder::from_mmaped_safetensors(
                &[dir.join("model.safetensors")],
                candle_core::DType::F32,
                &device,
            )
        }
        .map_err(|e| KError::Store(format!("load weights: {e}")))?;
        let classifier =
            candle_nn::linear(config.dim, Self::LABELS, vb.pp("classifier")).map_err(|e| {
                KError::Store(format!(
                    "classifier head: {e} (not an entity-tagging checkpoint?)"
                ))
            })?;
        let model = candle_transformers::models::distilbert::DistilBertModel::load(
            vb.pp("distilbert"),
            &config,
        )
        .map_err(|e| KError::Store(format!("init model: {e}")))?;
        Ok(Self {
            model: std::sync::Mutex::new(model),
            classifier,
            tokenizer,
            device,
            identity,
        })
    }

    /// Entities of one piece (at most `MAX_TOKENS` tokens).
    fn extract_piece(&self, piece: &str) -> KResult<Vec<String>> {
        use aikoql_kernel::KError;
        use candle_core::{DType, Tensor, D};
        use candle_nn::Module;
        let err = |what: &'static str| {
            move |e: &dyn std::fmt::Display| KError::Store(format!("{what}: {e}"))
        };
        let _gpu = crate::device::exclusive(&self.device); // one model at a time on a GPU
        let enc = self
            .tokenizer
            .encode(piece, true)
            .map_err(|e| err("tokenize")(&e))?;
        let len = enc.get_ids().len();
        if len == 0 {
            return Ok(Vec::new());
        }
        let ids = Tensor::from_vec(enc.get_ids().to_vec(), (1, len), &self.device)
            .map_err(|e| err("tensor")(&e))?;
        // a single sequence has no padding: nothing is masked (the model masks where the mask is set)
        let mask =
            Tensor::zeros((1, 1, 1, len), DType::U8, &self.device).map_err(|e| err("mask")(&e))?;
        let hidden = self
            .model
            .lock()
            // justified: Mutex poison is unrecoverable
            .unwrap()
            .forward(&ids, &mask)
            .map_err(|e| err("forward")(&e))?;
        let labels = hidden
            .contiguous() // Accelerate's matmul requires a contiguous input
            .and_then(|h| self.classifier.forward(&h))
            .and_then(|l| l.argmax(D::Minus1))
            .and_then(|l| l.squeeze(0))
            .and_then(|l| l.to_vec1::<u32>())
            .map_err(|e| err("head")(&e))?;
        let labels: Vec<usize> = labels.into_iter().map(|l| l as usize).collect();
        Ok(entities_from_labels(piece, enc.get_offsets(), &labels))
    }
}

#[cfg(feature = "embedding-candle")]
impl EntityExtractor for CandleEntityExtractor {
    fn model_id(&self) -> String {
        self.identity.clone()
    }

    fn extract(&self, text: &str) -> KResult<Vec<String>> {
        let mut seen = std::collections::BTreeSet::new();
        let mut out = Vec::new();
        for (_, piece) in pieces(text) {
            for e in self.extract_piece(piece)? {
                if seen.insert(e.clone()) {
                    out.push(e);
                }
            }
        }
        Ok(out)
    }
}

/// Capitalised-word runs. For tests that need a deterministic extractor with no model.
pub struct MockEntityExtractor;

impl EntityExtractor for MockEntityExtractor {
    fn model_id(&self) -> String {
        "mock-capitalised".into()
    }

    fn extract(&self, text: &str) -> KResult<Vec<String>> {
        let mut out: Vec<String> = Vec::new();
        let mut run: Vec<&str> = Vec::new();
        let words = text
            .split_whitespace()
            .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()));
        for w in words.chain(std::iter::once("")) {
            if w.chars().next().is_some_and(char::is_uppercase) {
                run.push(w);
            } else if !run.is_empty() {
                let e = run.join(" ");
                if e.chars().count() > 1 && !out.contains(&e) {
                    out.push(e);
                }
                run.clear();
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // "Ed Wood was a film director": tokens [CLS] Ed Wood was a film director [SEP]
    const TEXT: &str = "Ed Wood was a film director";
    const OFFSETS: [(usize, usize); 8] = [
        (0, 0),
        (0, 2),
        (3, 7),
        (8, 11),
        (12, 13),
        (14, 18),
        (19, 27),
        (0, 0),
    ];

    #[test]
    fn a_begin_then_inside_token_make_one_entity() {
        assert_eq!(
            entities_from_labels(TEXT, &OFFSETS, &[0, 1, 2, 0, 0, 0, 0, 0]),
            ["Ed Wood"]
        );
    }

    #[test]
    fn two_begin_tokens_make_two_entities() {
        assert_eq!(
            entities_from_labels(TEXT, &OFFSETS, &[0, 1, 1, 0, 0, 0, 0, 0]),
            ["Ed", "Wood"]
        );
    }

    #[test]
    fn an_inside_token_with_nothing_open_starts_an_entity() {
        assert_eq!(
            entities_from_labels(TEXT, &OFFSETS, &[0, 0, 0, 0, 0, 2, 2, 0]),
            ["film director"]
        );
    }

    #[test]
    fn a_special_token_inside_an_entity_does_not_close_it() {
        // the [SEP] (empty range) between two tokens of one entity
        let offsets = [(0, 0), (0, 2), (0, 0), (3, 7), (0, 0)];
        assert_eq!(
            entities_from_labels(TEXT, &offsets, &[0, 1, 0, 2, 0]),
            ["Ed Wood"]
        );
    }

    #[test]
    fn a_repeated_entity_is_listed_once_and_a_single_character_is_dropped() {
        let text = "Wood met Wood and X";
        let offsets = [(0, 4), (5, 8), (9, 13), (14, 17), (18, 19)];
        assert_eq!(
            entities_from_labels(text, &offsets, &[1, 0, 1, 0, 1]),
            ["Wood"]
        );
    }

    #[test]
    fn an_offset_off_a_character_boundary_or_past_the_text_is_skipped_not_a_panic() {
        let text = "Zoë Kravitz";
        assert!(entities_from_labels(text, &[(0, 3), (0, 99)], &[1, 1]).len() <= 2);
        assert!(entities_from_labels(text, &[(2, 3)], &[1]).is_empty()); // inside the two-byte ë
    }

    #[test]
    fn labels_shorter_than_offsets_are_ignored_beyond_the_shorter() {
        assert_eq!(entities_from_labels(TEXT, &OFFSETS, &[0, 1]), ["Ed"]);
    }

    #[test]
    fn a_short_text_is_one_piece_and_a_long_one_is_cut_at_spaces_and_covers_every_word() {
        assert_eq!(pieces("Ed Wood"), [(0, "Ed Wood")]);
        assert!(pieces("").is_empty());
        let long = "word ".repeat(500);
        let ps = pieces(&long);
        assert!(ps.len() > 1);
        assert!(ps
            .iter()
            .all(|(_, p)| p.len() <= PIECE_CHARS && !p.ends_with("wor")));
        let words: usize = ps.iter().map(|(_, p)| p.split_whitespace().count()).sum();
        assert_eq!(words, 500);
        for (off, p) in &ps {
            assert_eq!(&long[*off..*off + p.len()], *p);
        }
    }

    #[test]
    fn a_text_with_no_spaces_and_multibyte_characters_is_cut_on_a_character_boundary_and_capped() {
        let text = "ë".repeat(100_000);
        let ps = pieces(&text);
        assert_eq!(ps.len(), MAX_PIECES);
        assert!(ps.iter().all(|(_, p)| !p.is_empty()));
    }

    #[test]
    fn two_spellings_of_one_name_share_a_key() {
        assert_eq!(
            normalize_entity("Ed Wood"),
            normalize_entity("  ed   WOOD. ")
        );
        assert_ne!(normalize_entity("Ed Wood"), normalize_entity("Wood"));
        assert_eq!(normalize_entity("!!"), "");
    }

    #[test]
    fn the_mock_finds_capitalised_runs() {
        let got = MockEntityExtractor
            .extract("Yesterday Ed Wood met Bela Lugosi in Hollywood.")
            .unwrap();
        assert_eq!(got, ["Yesterday Ed Wood", "Bela Lugosi", "Hollywood"]);
    }

    /// A tiny deterministic generator: the tests below are seeded, so a failure reproduces.
    fn lcg(seed: &mut u64) -> u64 {
        *seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        *seed >> 33
    }

    #[test]
    fn fuzz_any_offsets_and_labels_on_any_text_never_panic_and_only_return_text_that_is_in_it() {
        let texts = [
            "",
            "Ed Wood",
            "Zoë Kravitz and 日本語 テキスト",
            "a\u{0}b\u{1F600}c",
            "   ",
        ];
        let mut seed = 7;
        for _ in 0..2000 {
            let text = texts[lcg(&mut seed) as usize % texts.len()];
            let n = lcg(&mut seed) as usize % 12;
            let offsets: Vec<(usize, usize)> = (0..n)
                .map(|_| {
                    let a = lcg(&mut seed) as usize % (text.len() + 4);
                    (a, a + lcg(&mut seed) as usize % 6)
                })
                .collect();
            let labels: Vec<usize> = (0..n + 2).map(|_| lcg(&mut seed) as usize % 5).collect();
            for e in entities_from_labels(text, &offsets, &labels) {
                assert!(text.contains(e.as_str()), "{e:?} is not in {text:?}");
                assert!(e.chars().count() > 1 && e == e.trim());
            }
        }
    }

    #[test]
    fn fuzz_pieces_cover_the_text_in_order_without_overlap_on_any_input() {
        let mut seed = 11;
        for _ in 0..200 {
            let len = lcg(&mut seed) as usize % 5000;
            let text: String = (0..len)
                .map(|_| match lcg(&mut seed) % 6 {
                    0 => ' ',
                    1 => 'ë',
                    2 => '日',
                    3 => '\n',
                    _ => 'a',
                })
                .collect();
            let ps = pieces(&text);
            assert!(ps.len() <= MAX_PIECES);
            let mut at = 0;
            for (off, p) in &ps {
                assert!(
                    *off >= at
                        && text.is_char_boundary(*off)
                        && text.get(*off..*off + p.len()) == Some(*p)
                );
                assert!(!p.is_empty() && p.len() <= PIECE_CHARS + 3);
                at = off + p.len();
            }
        }
    }

    /// The real model, when one is installed (`aikoql model install anckursingh/aikoql`), or the directory in
    /// `AIKOQL_ENTITY_TEST_MODEL`.
    #[cfg(feature = "embedding-candle")]
    fn installed() -> Option<std::path::PathBuf> {
        let dir = std::env::var_os("AIKOQL_ENTITY_TEST_MODEL")
            .map(std::path::PathBuf::from)
            .or_else(|| {
                let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
                Some(std::path::PathBuf::from(home).join(".aikoql/models/aikoql"))
            })?;
        dir.is_dir().then_some(dir)
    }

    #[cfg(feature = "embedding-candle")]
    #[test]
    fn the_model_finds_people_and_works_and_a_long_text_is_read_to_its_end() {
        let Some(dir) = installed() else {
            eprintln!("[SKIP] entity model not installed");
            return;
        };
        let ex = CandleEntityExtractor::from_local(&dir).unwrap();
        let got = ex
            .extract("Ed Wood directed Plan 9 from Outer Space, starring Bela Lugosi.")
            .unwrap();
        assert!(got.iter().any(|e| e == "Ed Wood"), "{got:?}");
        assert!(got.iter().any(|e| e == "Bela Lugosi"), "{got:?}");
        assert!(ex.extract("").unwrap().is_empty());
        assert!(ex.extract("   \n ").unwrap().is_empty());
        // an entity far past the first 320 tokens is still found, and an extraction is repeatable
        let long = format!(
            "{} Marie Curie won the prize.",
            "the weather was mild and nothing happened. ".repeat(120)
        );
        let found = ex.extract(&long).unwrap();
        assert!(found.iter().any(|e| e == "Marie Curie"), "{found:?}");
        assert_eq!(found, ex.extract(&long).unwrap());
        assert!(!ex.model_id().is_empty());
    }

    /// A GPU must give the CPU's entities for any text, every time: short texts, long ones, repeated. Runs only in a GPU build
    /// (`--features metal` or `cuda`) with a model installed or named in `AIKOQL_ENTITY_TEST_MODEL`.
    #[cfg(all(feature = "embedding-candle", any(feature = "metal", feature = "cuda")))]
    #[test]
    fn a_gpu_gives_the_cpus_entities_for_short_and_long_texts_every_time() {
        use crate::device::{select, DevicePref};
        let Some(dir) = installed() else {
            eprintln!("[SKIP] entity model not installed");
            return;
        };
        let gpu = match select(DevicePref::Auto) {
            Ok(d) if d.is_cpu() => {
                eprintln!("[SKIP] no GPU on this machine");
                return;
            }
            Ok(d) => d,
            Err(e) => panic!("{e}"),
        };
        let cpu = CandleEntityExtractor::from_local_on(&dir, &candle_core::Device::Cpu).unwrap();
        let on_gpu = CandleEntityExtractor::from_local_on(&dir, &gpu).unwrap();
        let long = format!(
            "{} Marie Curie won the prize.",
            "the weather was mild and nothing happened. ".repeat(60)
        );
        let texts = [
            "Bela Lugosi was born in Lugos, Hungary.",
            "Paris is the capital of France.",
            "Ed Wood directed Plan 9 from Outer Space, starring Bela Lugosi.",
            "a",
            "Zoë Kravitz met 日本語 speakers in Zürich.",
            long.as_str(),
        ];
        for t in texts {
            let want = cpu.extract(t).unwrap();
            for run in 0..6 {
                assert_eq!(
                    on_gpu.extract(t).unwrap(),
                    want,
                    "run {run} on {:?}",
                    t.chars().take(40).collect::<String>()
                );
            }
        }
    }

    /// The server uses all three models on one GPU from several threads (a background embedder, request-path tagging and
    /// reranking). Run them at once and check every model's output against the CPU, not just one model's.
    #[cfg(all(feature = "embedding-candle", any(feature = "metal", feature = "cuda")))]
    #[test]
    fn all_three_models_at_once_on_a_gpu_each_give_the_cpus_answer() {
        use crate::device::{select, DevicePref};
        use crate::provider::CandleEmbedding;
        use crate::{CandleCrossEncoder, Reranker};
        use aikoql_kernel::embedding::EmbeddingProvider;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
        use std::sync::Arc;
        let (Some(dir), Ok(gpu)) = (installed(), select(DevicePref::Auto)) else {
            eprintln!("[SKIP] no entity model or no GPU");
            return;
        };
        let store = dir.parent().unwrap();
        let (emb_dir, rr_dir) = (
            store.join("all-MiniLM-L6-v2"),
            store.join("ms-marco-MiniLM-L-6-v2"),
        );
        if gpu.is_cpu() || !emb_dir.is_dir() || !rr_dir.is_dir() {
            eprintln!("[SKIP] needs a GPU and the embedder and reranker installed beside the entity model");
            return;
        }
        let cpu_dev = candle_core::Device::Cpu;
        let tagger_cpu = CandleEntityExtractor::from_local_on(&dir, &cpu_dev).unwrap();
        let tagger = CandleEntityExtractor::from_local_on(&dir, &gpu).unwrap();
        let embed_text = "Ed Wood directed Plan 9 from Outer Space, starring Bela Lugosi.";
        let embed_ref = CandleEmbedding::from_local_on(&emb_dir, &cpu_dev)
            .unwrap()
            .embed(embed_text, None)
            .unwrap();
        let embedder = Arc::new(CandleEmbedding::from_local_on(&emb_dir, &gpu).unwrap());
        let docs: Vec<String> = (0..12).map(|i| format!("Passage {i}: Paris is the capital of France and Bela Lugosi was born in Lugos.")).collect();
        let docs: Vec<&str> = docs.iter().map(String::as_str).collect();
        let query = "Where was Bela Lugosi born?";
        let rerank_ref = CandleCrossEncoder::from_local_on(&rr_dir, &cpu_dev)
            .unwrap()
            .score(query, &docs)
            .unwrap();
        let reranker = Arc::new(CandleCrossEncoder::from_local_on(&rr_dir, &gpu).unwrap());
        let (stop, bad, embedded, reranked) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
        );
        let t_embed = {
            let (e, r, stop, bad, n) = (
                embedder.clone(),
                embed_ref.clone(),
                stop.clone(),
                bad.clone(),
                embedded.clone(),
            );
            std::thread::spawn(move || {
                while !stop.load(Relaxed) {
                    match e.embed(embed_text, None) {
                        Ok(v) => {
                            let dot: f32 = v.iter().zip(&r).map(|(x, y)| x * y).sum();
                            let norm = |a: &[f32]| a.iter().map(|x| x * x).sum::<f32>().sqrt();
                            if dot / (norm(&v) * norm(&r)) < 0.999 {
                                bad.fetch_add(1, Relaxed);
                            }
                            n.fetch_add(1, Relaxed);
                        }
                        Err(_) => std::thread::sleep(std::time::Duration::from_millis(1)), // the GPU was busy: the caller falls back to keywords, as designed
                    }
                }
            })
        };
        let t_rerank = {
            let (rr, reference, stop, bad, n) = (
                reranker.clone(),
                rerank_ref.clone(),
                stop.clone(),
                bad.clone(),
                reranked.clone(),
            );
            let docs: Vec<String> = docs.iter().map(|d| d.to_string()).collect();
            std::thread::spawn(move || {
                let docs: Vec<&str> = docs.iter().map(String::as_str).collect();
                while !stop.load(Relaxed) {
                    let got = rr.score(query, &docs).unwrap();
                    if got
                        .iter()
                        .zip(&reference)
                        .any(|(a, b)| (a - b).abs() > 0.05)
                    {
                        bad.fetch_add(1, Relaxed);
                    }
                    n.fetch_add(1, Relaxed);
                    std::thread::sleep(std::time::Duration::from_millis(3)); // leave the embedder a turn
                }
            })
        };
        let texts = [
            "Bela Lugosi was born in Lugos, Hungary.",
            "Paris is the capital of France.",
            "Ed Wood directed Plan 9 from Outer Space.",
        ];
        for t in texts {
            let want = tagger_cpu.extract(t).unwrap();
            for run in 0..8 {
                assert_eq!(
                    tagger.extract(t).unwrap(),
                    want,
                    "tagger, run {run} on {t:?}"
                );
            }
        }
        stop.store(true, Relaxed);
        t_embed.join().unwrap();
        t_rerank.join().unwrap();
        assert_eq!(
            bad.load(Relaxed),
            0,
            "an embedding or a rerank under overlap differed from the CPU's"
        );
        assert!(
            reranked.load(Relaxed) > 0,
            "the reranker thread never completed a call: the check proved nothing"
        );
        eprintln!(
            "overlap: {} embeds and {} reranks agreed with the CPU while the tagger ran",
            embedded.load(Relaxed),
            reranked.load(Relaxed)
        );
    }
}
