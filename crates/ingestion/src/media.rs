//! Lightweight audio/video transcript ingestion IR, parsers, and unified
//! multimodal citation provenance.
//!
//! Mirrors `aikoql-ocr`'s pluggable trait design: zero heavy codecs (`ffmpeg`),
//! ML runtimes (`whisper`), or network clients live here. Callers plug in any
//! [`TranscriptionProvider`] or feed existing WebVTT (`.vtt`), SubRip (`.srt`),
//! or Whisper-style JSON transcripts into the unified knowledge-object pipeline.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Hard upper bounds preventing memory exhaustion on adversarial transcripts.
pub const MAX_TRANSCRIPT_BYTES: usize = 8 * 1024 * 1024; // 8 MiB
pub const MAX_TRANSCRIPT_SEGMENTS: usize = 20_000;
pub const MAX_SEGMENT_TEXT_CHARS: usize = 4_000;
pub const MAX_SPEAKER_CHARS: usize = 128;
pub const MAX_CHUNK_CHARS: usize = 900;
pub const MAX_CHUNKS_PER_MEDIA: usize = 512;

/// One timestamped utterance from an audio or video transcript.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptSegment {
    pub start_ms: u64,
    pub end_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker: Option<String>,
    pub text: String,
}

/// Merged, bounded retrieval chunk preserving media timestamp provenance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaChunk {
    pub chunk_index: usize,
    pub start_ms: u64,
    pub end_ms: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub speakers: Vec<String>,
    pub text: String,
}

/// Unified citation provenance across databases, documents, images, and media.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CitationProvenance {
    Document {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        page: Option<u32>,
        line_start: u32,
        line_end: u32,
    },
    Image {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        region: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ocr_confidence: Option<f32>,
    },
    Media {
        start_ms: u64,
        end_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        speaker: Option<String>,
    },
    DatabaseRow {
        source: String,
        table: String,
        primary_key: String,
    },
}

impl CitationProvenance {
    /// Formats a compact human-readable citation label (e.g., `"p. 4 · lines 12–18"` or `"14:22–15:10"`).
    pub fn format_label(&self) -> String {
        match self {
            Self::Document {
                page: Some(p),
                line_start,
                line_end,
            } => format!("p. {p} · lines {line_start}–{line_end}"),
            Self::Document {
                page: None,
                line_start,
                line_end,
            } => format!("lines {line_start}–{line_end}"),
            Self::Image {
                region: Some(r), ..
            } => format!("image ({r})"),
            Self::Image { region: None, .. } => "image OCR".to_string(),
            Self::Media {
                start_ms,
                end_ms,
                speaker: Some(sp),
            } => format!("{}–{} · {sp}", format_ms(*start_ms), format_ms(*end_ms)),
            Self::Media {
                start_ms,
                end_ms,
                speaker: None,
            } => format!("{}–{}", format_ms(*start_ms), format_ms(*end_ms)),
            Self::DatabaseRow {
                source,
                table,
                primary_key,
            } => format!("{source}.{table}[{primary_key}]"),
        }
    }
}

/// Pluggable ASR/transcription boundary (external Whisper, cloud API, or on-device engine).
pub trait TranscriptionProvider: Send + Sync {
    fn provider_name(&self) -> &str;
    fn transcribe(&self, media_path: &str) -> Result<Vec<TranscriptSegment>, String>;
}

/// Formats milliseconds as `MM:SS` or `HH:MM:SS`.
pub fn format_ms(ms: u64) -> String {
    let total_sec = ms / 1000;
    let h = total_sec / 3600;
    let m = (total_sec % 3600) / 60;
    let s = total_sec % 60;
    if h > 0 {
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

/// Hard cap for any single parsed timestamp (100 hours in ms).
pub const MAX_TIMESTAMP_MS: u64 = 360_000_000;

fn match_ascii_tag_start(bytes: &[u8], tag: &[u8]) -> Option<usize> {
    if bytes.len() <= tag.len() {
        return None;
    }
    if bytes[..tag.len()].eq_ignore_ascii_case(tag) {
        let next = bytes[tag.len()];
        if next.is_ascii_whitespace() || next == b'>' || next == b'/' {
            return Some(tag.len());
        }
    }
    None
}

fn match_ascii_closing_tag(bytes: &[u8], tag: &[u8]) -> Option<usize> {
    if bytes.len() < tag.len() + 1 {
        return None;
    }
    if !bytes[..tag.len()].eq_ignore_ascii_case(tag) {
        return None;
    }
    let mut pos = tag.len();
    while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
        pos += 1;
    }
    if pos < bytes.len() && bytes[pos] == b'>' {
        Some(pos + 1)
    } else {
        None
    }
}

/// Strips HTML/script/style markup and control characters (including NUL bytes)
/// from untrusted transcript text or speaker names. Safe on arbitrary Unicode
/// (never slices a lowercased copy by raw byte offsets). Bounded by `max_chars`.
pub fn sanitize_transcript_text(raw: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_chars));
    let mut in_tag = false;
    let mut skip_until_tag: Option<&[u8]> = None;
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    let mut chars_written = 0usize;

    while i < bytes.len() && chars_written < max_chars {
        let rest = &bytes[i..];
        if let Some(close_tag) = skip_until_tag {
            if let Some(consumed) = match_ascii_closing_tag(rest, close_tag) {
                i += consumed;
                skip_until_tag = None;
                in_tag = false;
            } else if let Some(ch) = raw[i..].chars().next() {
                i += ch.len_utf8();
            } else {
                break;
            }
            continue;
        }
        if let Some(consumed) = match_ascii_tag_start(rest, b"<script") {
            skip_until_tag = Some(b"</script");
            in_tag = true;
            i += consumed;
            continue;
        }
        if let Some(consumed) = match_ascii_tag_start(rest, b"<style") {
            skip_until_tag = Some(b"</style");
            in_tag = true;
            i += consumed;
            continue;
        }
        let Some(ch) = raw[i..].chars().next() else {
            break;
        };
        i += ch.len_utf8();
        if ch == '<' {
            in_tag = true;
            continue;
        }
        if ch == '>' {
            in_tag = false;
            continue;
        }
        if in_tag || ch == '\0' {
            continue;
        }
        let normalized = if ch.is_control() { ' ' } else { ch };
        out.push(normalized);
        chars_written += 1;
    }

    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn parse_ascii_digits(raw: &str, label: &str) -> Result<u64, String> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("invalid {label}: {raw:?}"));
    }
    raw.parse::<u64>()
        .map_err(|_| format!("{label} overflow: {raw:?}"))
}

/// Parses a single timestamp (`HH:MM:SS.mmm`, `HH:MM:SS,mmm`, or `MM:SS.mmm`).
/// Strictly accepts ASCII digits only (rejects `+`, `-`, trailing junk, empty ms).
pub fn parse_timestamp_ms(raw: &str) -> Result<u64, String> {
    let s = raw.trim().replace(',', ".");
    if s.is_empty() {
        return Err(format!("invalid timestamp: {raw:?}"));
    }
    let parts: Vec<&str> = s.split(':').collect();
    let (h, m, sec_part): (u64, u64, &str) = match parts.as_slice() {
        [mm, ss] => (0, parse_ascii_digits(mm, "minutes")?, ss),
        [hh, mm, ss] => (
            parse_ascii_digits(hh, "hours")?,
            parse_ascii_digits(mm, "minutes")?,
            ss,
        ),
        _ => return Err(format!("unsupported timestamp format: {raw:?}")),
    };
    if m >= 60 {
        return Err(format!("minutes out of range in {raw:?}"));
    }
    let (sec_str, ms_str) = match sec_part.split_once('.') {
        Some((a, b)) => (a, b),
        None => (sec_part, "0"),
    };
    if sec_part.contains('.') && ms_str.is_empty() {
        return Err(format!("empty fractional milliseconds in {raw:?}"));
    }
    let sec = parse_ascii_digits(sec_str, "seconds")?;
    if sec >= 60 {
        return Err(format!("seconds out of range in {raw:?}"));
    }
    if ms_str.len() > 3 || !ms_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("invalid milliseconds in {raw:?}"));
    }
    let ms_padded = format!("{ms_str:0<3}");
    let ms = ms_padded
        .parse::<u64>()
        .map_err(|_| format!("invalid milliseconds in {raw:?}"))?;
    let total = h
        .checked_mul(3_600_000)
        .and_then(|v| v.checked_add(m.checked_mul(60_000)?))
        .and_then(|v| v.checked_add(sec.checked_mul(1_000)?))
        .and_then(|v| v.checked_add(ms))
        .ok_or_else(|| format!("timestamp overflow in {raw:?}"))?;
    if total > MAX_TIMESTAMP_MS {
        return Err(format!("timestamp out of range in {raw:?}"));
    }
    Ok(total)
}

fn split_speaker_prefix(text: &str) -> (Option<String>, String) {
    if let Some((cand, rest)) = text.split_once(':') {
        let sp = cand.trim();
        let body = rest.trim();
        if !sp.is_empty()
            && sp.chars().count() <= 40
            && !body.is_empty()
            && sp
                .chars()
                .all(|c| c.is_alphanumeric() || c == ' ' || c == '_' || c == '-' || c == '.')
            && !sp.to_lowercase().starts_with("http")
        {
            return (
                Some(sanitize_transcript_text(sp, MAX_SPEAKER_CHARS)),
                body.to_string(),
            );
        }
    }
    (None, text.to_string())
}

fn extract_vtt_voice_speaker(raw: &str) -> (Option<String>, String) {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("<v ") {
        if let Some((sp_raw, text_raw)) = rest.split_once('>') {
            let sp = sanitize_transcript_text(sp_raw, MAX_SPEAKER_CHARS);
            let txt = sanitize_transcript_text(text_raw, MAX_SEGMENT_TEXT_CHARS);
            return (if sp.is_empty() { None } else { Some(sp) }, txt);
        }
    }
    let clean = sanitize_transcript_text(trimmed, MAX_SEGMENT_TEXT_CHARS);
    split_speaker_prefix(&clean)
}

fn parse_cue_based(input: &str) -> Result<Vec<TranscriptSegment>, String> {
    if input.len() > MAX_TRANSCRIPT_BYTES {
        return Err(format!(
            "transcript exceeds {} byte limit",
            MAX_TRANSCRIPT_BYTES
        ));
    }
    let content = input.trim_start_matches('\u{feff}');
    let mut out = Vec::new();
    let mut lines = content.lines();
    while let Some(raw_line) = lines.next() {
        let line = raw_line.trim();
        if let Some((lhs, rhs)) = line.split_once("-->") {
            let start_ms = parse_timestamp_ms(lhs.trim())?;
            let end_token = rhs.split_whitespace().next().unwrap_or("");
            let end_ms = parse_timestamp_ms(end_token)?;
            if end_ms < start_ms {
                return Err(format!(
                    "segment end_ms ({end_ms}) precedes start_ms ({start_ms})"
                ));
            }
            let mut body_parts = Vec::new();
            let mut body_len = 0usize;
            for next_raw in lines.by_ref() {
                let nt = next_raw.trim();
                if nt.is_empty() {
                    break;
                }
                if body_len < MAX_SEGMENT_TEXT_CHARS * 2 {
                    body_len += nt.len();
                    body_parts.push(nt);
                }
            }
            let raw_body = body_parts.join(" ");
            let (speaker, text) = extract_vtt_voice_speaker(&raw_body);
            if !text.is_empty() {
                if out.len() >= MAX_TRANSCRIPT_SEGMENTS {
                    return Err(format!(
                        "transcript exceeds {} segment limit",
                        MAX_TRANSCRIPT_SEGMENTS
                    ));
                }
                out.push(TranscriptSegment {
                    start_ms,
                    end_ms,
                    speaker,
                    text,
                });
            }
        }
    }
    Ok(out)
}

/// Parses a SubRip (`.srt`) transcript into validated [`TranscriptSegment`]s.
pub fn parse_srt(input: &str) -> Result<Vec<TranscriptSegment>, String> {
    parse_cue_based(input)
}

/// Parses a WebVTT (`.vtt`) transcript into validated [`TranscriptSegment`]s.
pub fn parse_vtt(input: &str) -> Result<Vec<TranscriptSegment>, String> {
    if input.len() > MAX_TRANSCRIPT_BYTES {
        return Err(format!(
            "transcript exceeds {} byte limit",
            MAX_TRANSCRIPT_BYTES
        ));
    }
    let trimmed = input.trim_start_matches('\u{feff}').trim_start();
    if !trimmed.starts_with("WEBVTT") {
        return Err("invalid WebVTT: missing WEBVTT header".to_string());
    }
    parse_cue_based(trimmed)
}

/// Parses a Whisper-style JSON transcript (`{"segments": [{"start": 0.0, "end": 4.2, "text": "...", "speaker": "..."}]}`
/// or a bare JSON array of segments). Accepts either `start_ms`/`end_ms` (integer ms)
/// or `start`/`end` (seconds).
pub fn parse_whisper_json(input: &str) -> Result<Vec<TranscriptSegment>, String> {
    if input.len() > MAX_TRANSCRIPT_BYTES {
        return Err(format!(
            "transcript exceeds {} byte limit",
            MAX_TRANSCRIPT_BYTES
        ));
    }
    let val: Value =
        serde_json::from_str(input).map_err(|e| format!("invalid transcript JSON: {e}"))?;
    let arr = if let Some(list) = val.as_array() {
        list
    } else if let Some(list) = val.get("segments").and_then(|v| v.as_array()) {
        list
    } else {
        return Err("transcript JSON must be an array or object with 'segments'".to_string());
    };
    if arr.len() > MAX_TRANSCRIPT_SEGMENTS {
        return Err(format!(
            "transcript exceeds {} segment limit",
            MAX_TRANSCRIPT_SEGMENTS
        ));
    }
    let mut out = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let start_ms = parse_json_time_ms(item, "start_ms", "start", idx)?;
        let end_ms = parse_json_time_ms(item, "end_ms", "end", idx)?;
        if end_ms < start_ms {
            return Err(format!(
                "segment {idx}: end_ms ({end_ms}) precedes start_ms ({start_ms})"
            ));
        }
        let raw_text = item
            .get("text")
            .and_then(|v| v.as_str())
            .ok_or_else(|| format!("segment {idx}: missing string 'text'"))?;
        let text = sanitize_transcript_text(raw_text, MAX_SEGMENT_TEXT_CHARS);
        if text.is_empty() {
            continue;
        }
        let speaker = item
            .get("speaker")
            .and_then(|v| v.as_str())
            .map(|s| sanitize_transcript_text(s, MAX_SPEAKER_CHARS))
            .filter(|s| !s.is_empty());
        out.push(TranscriptSegment {
            start_ms,
            end_ms,
            speaker,
            text,
        });
    }
    Ok(out)
}

fn parse_json_time_ms(
    item: &Value,
    ms_key: &str,
    sec_key: &str,
    idx: usize,
) -> Result<u64, String> {
    if let Some(ms_val) = item.get(ms_key) {
        let ms = ms_val
            .as_u64()
            .ok_or_else(|| format!("segment {idx}: invalid unsigned '{ms_key}'"))?;
        if ms > MAX_TIMESTAMP_MS {
            return Err(format!("segment {idx}: '{ms_key}' out of valid range"));
        }
        return Ok(ms);
    }
    let sec = item
        .get(sec_key)
        .and_then(|v| v.as_f64())
        .ok_or_else(|| format!("segment {idx}: missing '{ms_key}' or '{sec_key}'"))?;
    if !sec.is_finite() || sec < 0.0 || sec > (MAX_TIMESTAMP_MS as f64 / 1000.0) {
        return Err(format!("segment {idx}: '{sec_key}' out of valid range"));
    }
    Ok((sec * 1000.0).round() as u64)
}

/// Merges adjacent short [`TranscriptSegment`]s into retrieval chunks strictly
/// bounded by `MAX_CHUNK_CHARS` while preserving `[start_ms, end_ms]` and
/// distinct speaker provenance. Overlong single segments are split safely.
pub fn chunk_transcript_segments(segments: &[TranscriptSegment]) -> Vec<MediaChunk> {
    let mut chunks = Vec::new();
    let mut buf = String::new();
    let mut speakers: Vec<String> = Vec::new();
    let mut start_ms = 0u64;
    let mut end_ms = 0u64;

    for seg in segments {
        if chunks.len() >= MAX_CHUNKS_PER_MEDIA {
            break;
        }
        let clean = sanitize_transcript_text(&seg.text, MAX_SEGMENT_TEXT_CHARS);
        if clean.is_empty() {
            continue;
        }
        let mut rest = clean.as_str();
        while !rest.is_empty() && chunks.len() < MAX_CHUNKS_PER_MEDIA {
            let char_count = rest.chars().count();
            let piece_end = if char_count <= MAX_CHUNK_CHARS {
                rest.len()
            } else {
                let hard_end = rest
                    .char_indices()
                    .nth(MAX_CHUNK_CHARS)
                    .map(|(i, _)| i)
                    .unwrap_or(rest.len());
                rest[..hard_end]
                    .rfind(char::is_whitespace)
                    .filter(|&ws| ws > 0)
                    .unwrap_or(hard_end)
            };
            let piece = rest[..piece_end].trim();
            rest = rest[piece_end..].trim_start();
            if piece.is_empty() {
                continue;
            }
            let add_len = piece.chars().count() + usize::from(!buf.is_empty());
            if !buf.is_empty() && buf.chars().count() + add_len > MAX_CHUNK_CHARS {
                chunks.push(MediaChunk {
                    chunk_index: chunks.len(),
                    start_ms,
                    end_ms,
                    speakers: std::mem::take(&mut speakers),
                    text: std::mem::take(&mut buf),
                });
                if chunks.len() >= MAX_CHUNKS_PER_MEDIA {
                    break;
                }
            }
            if buf.is_empty() {
                start_ms = seg.start_ms;
            }
            end_ms = end_ms.max(seg.end_ms).max(seg.start_ms);
            if !buf.is_empty() {
                buf.push(' ');
            }
            buf.push_str(piece);
            if let Some(sp) = &seg.speaker {
                if !speakers.iter().any(|existing| existing == sp) {
                    speakers.push(sp.clone());
                }
            }
        }
    }

    if !buf.is_empty() && chunks.len() < MAX_CHUNKS_PER_MEDIA {
        chunks.push(MediaChunk {
            chunk_index: chunks.len(),
            start_ms,
            end_ms,
            speakers,
            text: buf,
        });
    }
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_vtt_srt_and_whisper_json_with_citations() {
        let vtt = "WEBVTT\n\n00:00:01.000 --> 00:00:05.500\n<v Prof. Ada>Welcome to CS101.\n\n00:00:06.000 --> 00:00:12.250\nMidterm covers graphs and hashing.\n";
        let segs = parse_vtt(vtt).expect("parse vtt");
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].speaker.as_deref(), Some("Prof. Ada"));
        assert_eq!(segs[0].start_ms, 1000);
        assert_eq!(segs[0].end_ms, 5500);

        let srt = "1\n00:01:02,500 --> 00:01:10,000\nTA: Office hours are Tuesday.\n";
        let srt_segs = parse_srt(srt).expect("parse srt");
        assert_eq!(srt_segs.len(), 1);
        assert_eq!(srt_segs[0].speaker.as_deref(), Some("TA"));
        assert_eq!(srt_segs[0].start_ms, 62_500);

        let js = r#"{"segments":[{"start":14.5,"end":22.0,"speaker":"Prof. Ada","text":"Binary search runs in O(log n)."}]}"#;
        let js_segs = parse_whisper_json(js).expect("parse json");
        assert_eq!(js_segs.len(), 1);
        assert_eq!(js_segs[0].start_ms, 14_500);
        assert_eq!(js_segs[0].end_ms, 22_000);

        let cit = CitationProvenance::Media {
            start_ms: 862_000,
            end_ms: 910_000,
            speaker: Some("Prof. Ada".into()),
        };
        assert_eq!(cit.format_label(), "14:22–15:10 · Prof. Ada");
        assert_eq!(
            CitationProvenance::DatabaseRow {
                source: "lms_pg".into(),
                table: "courses".into(),
                primary_key: "cs101".into(),
            }
            .format_label(),
            "lms_pg.courses[cs101]"
        );
    }

    #[test]
    fn red_team_rejects_malformed_or_adversarial_transcripts() {
        // Missing WebVTT header.
        assert!(parse_vtt("00:00:01.000 --> 00:00:02.000\nhello").is_err());
        // Reversed timestamps.
        assert!(parse_srt("1\n00:00:10,000 --> 00:00:05,000\nbad\n").is_err());
        assert!(parse_whisper_json(r#"[{"start": 10.0, "end": 2.0, "text": "bad"}]"#).is_err());
        // Negative / non-finite / out-of-range timestamps.
        assert!(parse_whisper_json(r#"[{"start": -1.0, "end": 2.0, "text": "bad"}]"#).is_err());
        assert!(parse_whisper_json(r#"[{"start": 1e12, "end": 2e12, "text": "bad"}]"#).is_err());
        // XSS / script tags / NUL bytes sanitized out.
        let dirty =
            "WEBVTT\n\n00:00:00.000 --> 00:00:03.000\n<script>alert('xss')</script>Safe\0 text\n";
        let segs = parse_vtt(dirty).expect("sanitize dirty vtt");
        assert_eq!(segs.len(), 1);
        assert!(!segs[0].text.contains("script"));
        assert!(!segs[0].text.contains("alert"));
        assert!(!segs[0].text.contains('\0'));
        assert_eq!(segs[0].text, "Safe text");
        // Oversized payload rejected before parsing (including whitespace-padded VTT).
        let huge = "a".repeat(MAX_TRANSCRIPT_BYTES + 1);
        assert!(parse_srt(&huge).is_err());
        assert!(parse_whisper_json(&huge).is_err());
        let padded_vtt = format!("{}WEBVTT\n", " ".repeat(MAX_TRANSCRIPT_BYTES));
        assert!(parse_vtt(&padded_vtt).is_err());

        // Unicode case-folding length changes must NEVER panic!
        assert!(!sanitize_transcript_text("İx test", 100).is_empty());
        assert!(!sanitize_transcript_text("Kabc test", 100).is_empty());

        // Script/style boundary matching: `<scripted>` preserved, `</script >` closes cleanly.
        assert_eq!(
            sanitize_transcript_text("<scripted>ok</scripted>", 100),
            "ok"
        );
        assert_eq!(
            sanitize_transcript_text("<SCRIPT>bad()</SCRIPT >After", 100),
            "After"
        );

        // Strict timestamp validation rejects `+`, empty fractional ms, junk suffixes, and >100h ms.
        assert!(parse_timestamp_ms("+00:+01:+02.000").is_err());
        assert!(parse_timestamp_ms("00:00:01.").is_err());
        assert!(parse_timestamp_ms("00:00:01.123xyz").is_err());
        assert!(parse_whisper_json(&format!(
            r#"[{{"start_ms":{},"end_ms":{},"text":"hi"}}]"#,
            u64::MAX - 1,
            u64::MAX
        ))
        .is_err());
    }

    #[test]
    fn chunking_merges_short_segments_and_caps_count() {
        let segs: Vec<TranscriptSegment> = (0..1_000)
            .map(|i| TranscriptSegment {
                start_ms: i * 5_000,
                end_ms: i * 5_000 + 4_000,
                speaker: Some(if i % 2 == 0 {
                    "Alice".into()
                } else {
                    "Bob".into()
                }),
                text: format!("Sentence {i} explaining graph traversal and dynamic programming."),
            })
            .collect();
        let chunks = chunk_transcript_segments(&segs);
        assert!(!chunks.is_empty() && chunks.len() <= MAX_CHUNKS_PER_MEDIA);
        assert_eq!(chunks[0].start_ms, 0);
        assert!(chunks[0].end_ms > chunks[0].start_ms);
        assert!(chunks[0].speakers.contains(&"Alice".to_string()));
        assert!(chunks[0].speakers.contains(&"Bob".to_string()));

        // Single overlong segment (> MAX_CHUNK_CHARS) must split cleanly without exceeding cap.
        let long_seg = vec![TranscriptSegment {
            start_ms: 0,
            end_ms: 60_000,
            speaker: Some("Prof".into()),
            text: "algorithm ".repeat(350),
        }];
        let split = chunk_transcript_segments(&long_seg);
        assert!(split.len() >= 3);
        assert!(split
            .iter()
            .all(|c| c.text.chars().count() <= MAX_CHUNK_CHARS));
    }
}
