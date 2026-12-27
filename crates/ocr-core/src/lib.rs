//! Lightweight, mobile-compatible OCR boundary for AikoQL.
//!
//! Designed so Android (ML Kit), iOS (Apple Vision), Flutter FFI, and desktop
//! servers share the exact same [`OcrProvider`] trait and DTOs **without**
//! pulling `tesseract`, `pdftoppm`, `tree-sitter`, or ONNX models into mobile
//! binaries.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// A single recognized word with position and confidence.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OcrWord {
    pub text: String,
    pub confidence: f32,
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
    pub block_num: u32,
    pub line_num: u32,
}

/// Bounding box for a block of text, aggregated from word-level bboxes.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct BlockBbox {
    pub page: u32,
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
    /// Average word height in this block (proxy for font size).
    pub avg_word_height: f32,
    /// Average word confidence in this block.
    pub avg_confidence: f32,
}

/// Result of OCR on a single page image.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OcrPageResult {
    /// Recognized text.
    pub text: String,
    /// Average word-level confidence (0.0–100.0), or -1.0 if unavailable.
    pub confidence: f32,
    /// Per-word confidences from TSV or native OCR parsing.
    pub word_confidences: Vec<f32>,
    /// Number of words recognized.
    pub word_count: usize,
    /// Per-word details with bounding boxes.
    pub words: Vec<OcrWord>,
    /// Block-level bounding boxes aggregated from word data, keyed by block_num.
    pub block_bboxes: Vec<BlockBbox>,
}

/// Statistics for OCR processing across a document.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct OcrStats {
    /// How many pages were sent to OCR.
    pub pages_ocr_attempted: u32,
    /// How many pages OCR succeeded on.
    pub pages_ocr_succeeded: u32,
    /// How many pages OCR failed on.
    pub pages_ocr_failed: u32,
    /// Average confidence across all OCR'd pages (0.0–100.0).
    pub average_confidence: f32,
    /// OCR was needed but no OCR tool could run (e.g. tesseract not on PATH).
    /// Omitted when false, so existing payloads and goldens are unchanged.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ocr_unavailable: bool,
    /// OCR was needed but `ProcessingPolicy.enable_ocr` is off.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ocr_disabled: bool,
    /// Why pages failed (the first few: "page N: <reason>"), so a failure can be diagnosed
    /// without server logs. Omitted when there were none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failures: Vec<String>,
}

impl OcrStats {
    /// Reasons kept per document; every failure is still counted.
    pub const MAX_FAILURES: usize = 5;

    /// Count a failed page and keep the reason (the first few only).
    pub fn note_failure(&mut self, page: u32, reason: &str) {
        self.pages_ocr_failed += 1;
        if self.failures.len() < Self::MAX_FAILURES {
            self.failures.push(format!("page {page}: {reason}"));
        }
    }

    /// Derive the document-level status from OCR statistics.
    pub fn status(&self) -> &'static str {
        if self.ocr_disabled {
            return "ocr_disabled";
        }
        if self.ocr_unavailable {
            return "ocr_unavailable";
        }
        if self.pages_ocr_attempted == 0 {
            return "extracted";
        }
        if self.pages_ocr_failed > 0 {
            return "ocr_partial";
        }
        "ocr_complete"
    }
}

/// Abstraction for OCR backends (desktop CLI, Android ML Kit, iOS Vision, etc.).
pub trait OcrProvider: Send + Sync {
    /// Human-readable name (e.g. `"tesseract-cli"`, `"android-mlkit"`, `"ios-vision"`).
    fn name(&self) -> &str;

    /// Check whether this provider is available on the current device/host.
    fn available(&self) -> bool;

    /// OCR a single page image. Returns recognized text with confidence and bounding boxes.
    fn recognize(
        &self,
        image_path: &str,
        language: &str,
        work_dir: &str,
    ) -> Result<OcrPageResult, String>;
}

/// Host-callback implementation of [`OcrProvider`] for mobile/FFI runtimes.
///
/// Android (ML Kit Text Recognition) or iOS (`VNRecognizeTextRequest`) register
/// a lightweight callback with zero C++ or ML model bloat inside Rust.
pub struct CallbackOcrProvider<F> {
    name: String,
    callback: F,
}

impl<F> CallbackOcrProvider<F>
where
    F: Fn(&str, &str, &str) -> Result<OcrPageResult, String> + Send + Sync,
{
    pub fn new(name: impl Into<String>, callback: F) -> Self {
        Self {
            name: name.into(),
            callback,
        }
    }
}

impl<F> OcrProvider for CallbackOcrProvider<F>
where
    F: Fn(&str, &str, &str) -> Result<OcrPageResult, String> + Send + Sync,
{
    fn name(&self) -> &str {
        &self.name
    }

    fn available(&self) -> bool {
        true
    }

    fn recognize(
        &self,
        image_path: &str,
        language: &str,
        work_dir: &str,
    ) -> Result<OcrPageResult, String> {
        (self.callback)(image_path, language, work_dir)
    }
}

/// Aggregates word-level bounding boxes into block-level boxes (useful for
/// native ML Kit / Vision adapters that return word boxes).
pub fn aggregate_block_bboxes(page: u32, words: &[OcrWord]) -> Vec<BlockBbox> {
    struct BlockAcc {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
        height_sum: f32,
        conf_sum: f32,
        count: u32,
    }
    let mut blocks: BTreeMap<u32, BlockAcc> = BTreeMap::new();
    for w in words {
        let right = w.left.saturating_add(w.width);
        let bottom = w.top.saturating_add(w.height);
        let entry = blocks.entry(w.block_num).or_insert(BlockAcc {
            left: w.left,
            top: w.top,
            right,
            bottom,
            height_sum: 0.0,
            conf_sum: 0.0,
            count: 0,
        });
        entry.left = entry.left.min(w.left);
        entry.top = entry.top.min(w.top);
        entry.right = entry.right.max(right);
        entry.bottom = entry.bottom.max(bottom);
        entry.height_sum += w.height as f32;
        if w.confidence >= 0.0 {
            entry.conf_sum += w.confidence;
        }
        entry.count += 1;
    }
    blocks
        .into_values()
        .map(|b| BlockBbox {
            page,
            left: b.left,
            top: b.top,
            width: b.right.saturating_sub(b.left),
            height: b.bottom.saturating_sub(b.top),
            avg_word_height: if b.count > 0 {
                b.height_sum / b.count as f32
            } else {
                0.0
            },
            avg_confidence: if b.count > 0 {
                b.conf_sum / b.count as f32
            } else {
                -1.0
            },
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callback_provider_round_trips_and_serializes() {
        let p = CallbackOcrProvider::new("android-mlkit", |img, lang, _| {
            let words = vec![
                OcrWord {
                    text: "Hello".into(),
                    confidence: 95.0,
                    left: 10,
                    top: 20,
                    width: 40,
                    height: 12,
                    block_num: 1,
                    line_num: 1,
                },
                OcrWord {
                    text: format!("{lang}:{img}"),
                    confidence: 85.0,
                    left: 55,
                    top: 20,
                    width: 60,
                    height: 14,
                    block_num: 1,
                    line_num: 1,
                },
            ];
            let block_bboxes = aggregate_block_bboxes(1, &words);
            Ok(OcrPageResult {
                text: "Hello en:page.png".into(),
                confidence: 90.0,
                word_confidences: vec![95.0, 85.0],
                word_count: 2,
                words,
                block_bboxes,
            })
        });
        assert_eq!(p.name(), "android-mlkit");
        assert!(p.available());
        let res = p.recognize("page.png", "en", "/tmp").unwrap();
        assert_eq!(res.word_count, 2);
        assert_eq!(res.block_bboxes.len(), 1);
        assert_eq!(res.block_bboxes[0].left, 10);
        assert_eq!(res.block_bboxes[0].width, 105);
        assert!((res.block_bboxes[0].avg_confidence - 90.0).abs() < 1e-4);
    }

    #[test]
    fn ocr_stats_status_and_failure_cap() {
        let mut s = OcrStats::default();
        assert_eq!(s.status(), "extracted");
        s.pages_ocr_attempted = 2;
        assert_eq!(s.status(), "ocr_complete");
        for i in 0..8 {
            s.note_failure(i, "timeout");
        }
        assert_eq!(s.pages_ocr_failed, 8);
        assert_eq!(s.failures.len(), OcrStats::MAX_FAILURES);
        assert_eq!(s.status(), "ocr_partial");
        s.ocr_unavailable = true;
        assert_eq!(s.status(), "ocr_unavailable");
        s.ocr_disabled = true;
        assert_eq!(s.status(), "ocr_disabled");
    }
}
