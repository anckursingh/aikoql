//! Evidence delivery from already authorized recall hits.

use super::{
    append_handoff_line, count_tokens_approx, legacy_recall_excerpt, redacted_recall_body,
};
use super::{Fence, RecallOutcome};
use crate::{json, KnowledgeObject, J, KOID};
use aikoql_kernel::knowledge::scoring::tokenize;
use std::borrow::Cow;
use std::cell::OnceCell;
use std::cmp::Reverse;
use std::collections::BTreeSet;
use std::ops::Range;

pub(super) struct Row<'a> {
    id: KOID,
    metadata: J,
    label: Option<String>,
    body: String,
    query: &'a BTreeSet<String>,
    words: OnceCell<Vec<Word>>,
    legacy: OnceCell<String>,
}

#[derive(Clone)]
struct Passage<'a> {
    text: Cow<'a, str>,
    complete: bool,
}

impl<'a> Row<'a> {
    pub(super) fn new(
        ko: &KnowledgeObject,
        mut metadata: J,
        query: &'a BTreeSet<String>,
    ) -> Option<Self> {
        let body = redacted_recall_body(ko);
        if body.trim().is_empty() {
            return None;
        }
        // The metadata is outside the fence. Historical extension values may
        // predate the enumerated trust argument on the write path.
        if !matches!(
            metadata["trust"].as_str(),
            Some("user" | "system" | "tool_output" | "web" | "document" | "undeclared")
        ) {
            metadata["trust"] = json!("undeclared");
        }
        let label = ko.evidence().into_iter().next().and_then(|evidence| {
            let label = evidence.source_artifact;
            (!label.trim().is_empty()
                && !label.contains("[REDACTED:")
                && label == aikoql_ingestion::redact_text(&label))
            .then_some(label)
        });
        Some(Self {
            id: ko.koid,
            metadata,
            label,
            body,
            query,
            words: OnceCell::new(),
            legacy: OnceCell::new(),
        })
    }

    fn whole(&self) -> Passage<'_> {
        Passage {
            text: Cow::Borrowed(&self.body),
            complete: true,
        }
    }

    fn reserve(&self, cap: usize) -> Passage<'_> {
        let words = self
            .words
            .get_or_init(|| index_words(&self.body, self.query));
        let word = words
            .iter()
            .filter(|word| !word.terms.is_empty() && word.cost <= cap)
            .min_by_key(|word| (Reverse(word.terms.len()), word.cost, word.range.start))
            .or_else(|| {
                // A relevant word may fit once unused shares are pooled across rows.
                words
                    .iter()
                    .min_by_key(|word| (word.terms.is_empty(), word.cost, word.range.start))
            })
            .expect("a recall body has at least one word");
        if word.range.len() == self.body.len() {
            return self.whole();
        }
        Passage {
            text: Cow::Borrowed(&self.body[word.range.clone()]),
            complete: false,
        }
    }

    fn select(&self, cap: usize) -> Option<Passage<'_>> {
        if count_tokens_approx(&self.body) <= cap {
            return Some(self.whole());
        }
        if cap == 0 {
            return None;
        }
        let words = self
            .words
            .get_or_init(|| index_words(&self.body, self.query));
        let windows = windows(words, cap);
        let mut selected = Vec::new();
        let mut covered = BTreeSet::new();
        for _ in 0..3 {
            let winner = windows
                .iter()
                .filter(|window| !selected.contains(&window.range))
                .filter_map(|window| {
                    let adjacent = selected.iter().any(|range: &Range<usize>| {
                        window.range.start <= range.end.saturating_add(1)
                            && range.start <= window.range.end.saturating_add(1)
                    });
                    let gains = window.terms.difference(&covered).count();
                    if !selected.is_empty() && gains == 0 && !adjacent {
                        return None;
                    }
                    let mut group = selected.clone();
                    group.push(window.range.clone());
                    let text = join_ranges(&self.body, &group);
                    if count_tokens_approx(&text) > cap {
                        return None;
                    }
                    let key = (
                        gains,
                        window.terms.len(),
                        adjacent,
                        Reverse(window.range.start),
                    );
                    Some((key, window))
                })
                .max_by_key(|(key, _)| *key);
            let Some((_, winner)) = winner else { break };
            if selected
                .iter()
                .any(|range| range.start <= winner.range.start && range.end >= winner.range.end)
            {
                break;
            }
            selected.push(winner.range.clone());
            covered.extend(winner.terms.iter().copied());
        }
        let text = join_ranges(&self.body, &selected);
        let legacy = self
            .legacy
            .get_or_init(|| legacy_recall_excerpt(&self.body, self.query));
        // The legacy selector can find a useful short window when a fair share is small.
        // It returns body text only here. Source labels are handled independently.
        if !legacy.is_empty()
            && count_tokens_approx(legacy) <= cap
            && tokenize(legacy).intersection(self.query).count() > covered.len()
        {
            return Some(Passage {
                text: Cow::Borrowed(legacy),
                complete: false,
            });
        }
        if covered.is_empty() && words.iter().any(|word| !word.terms.is_empty()) {
            let passage = self.reserve(cap);
            return (count_tokens_approx(&passage.text) <= cap).then_some(passage);
        }
        if text.is_empty() {
            return (!legacy.is_empty() && count_tokens_approx(legacy) <= cap).then_some(Passage {
                text: Cow::Borrowed(legacy),
                complete: false,
            });
        }
        Some(Passage {
            text: Cow::Owned(text),
            complete: false,
        })
    }
}

struct Word {
    range: Range<usize>,
    cost: usize,
    terms: Vec<usize>,
    sentence_end: bool,
}

fn index_words(body: &str, query: &BTreeSet<String>) -> Vec<Word> {
    let ids: std::collections::BTreeMap<&str, usize> = query
        .iter()
        .enumerate()
        .map(|(index, token)| (token.as_str(), index))
        .collect();
    let mut previous_end = 0;
    let mut words = Vec::new();
    for word in body.split_whitespace() {
        let suffix = &body[previous_end..];
        let offset = suffix.len() - suffix.trim_start().len();
        let start = previous_end + offset;
        if suffix[..offset].contains('\n') {
            if let Some(previous) = words.last_mut() {
                let previous: &mut Word = previous;
                previous.sentence_end = true;
            }
        }
        previous_end = start + word.len();
        let terms = tokenize(word)
            .iter()
            .filter_map(|token| ids.get(token.as_str()).copied())
            .collect();
        words.push(Word {
            range: start..previous_end,
            cost: count_tokens_approx(word),
            terms,
            sentence_end: word.ends_with(['.', '!', '?']),
        });
    }
    words
}

struct Window {
    range: Range<usize>,
    terms: BTreeSet<usize>,
}

fn windows(words: &[Word], cap: usize) -> Vec<Window> {
    let mut result = Vec::new();
    for sentence in words.split_inclusive(|word| word.sentence_end) {
        let mut start = 0;
        while start < sentence.len() {
            let mut end = start;
            let mut cost = 0;
            while end < sentence.len() && sentence[end].cost <= cap - cost {
                cost += sentence[end].cost;
                end += 1;
            }
            if start == end {
                // An indivisible token may be larger than the available budget.
                start += 1;
                continue;
            }
            result.push(Window {
                range: sentence[start].range.start..sentence[end - 1].range.end,
                terms: sentence[start..end]
                    .iter()
                    .flat_map(|word| word.terms.iter().copied())
                    .collect(),
            });
            if end == sentence.len() {
                break;
            }
            start += ((end - start) / 2).max(1);
        }
    }
    result
}

fn join_ranges(body: &str, ranges: &[Range<usize>]) -> String {
    let mut sorted = ranges.to_vec();
    sorted.sort_by_key(|range| range.start);
    let mut merged: Vec<Range<usize>> = Vec::new();
    for range in sorted {
        if let Some(last) = merged.last_mut().filter(|last| range.start <= last.end) {
            last.end = last.end.max(range.end);
        } else {
            merged.push(range);
        }
    }
    merged
        .into_iter()
        .map(|range| &body[range])
        .collect::<Vec<_>>()
        .join(" … ")
}

struct Packing<'a> {
    base: &'a J,
    fence: &'a Fence,
    outcome: &'a RecallOutcome<'a>,
    format: &'a str,
    budget: usize,
}

impl Packing<'_> {
    /// Compare representations only for the same ordered rows and passage bodies.
    fn payload(&self, rows: &[Row<'_>], passages: &[Passage<'_>], omitted: bool) -> (J, usize) {
        let formats: &[bool] = match self.format {
            "handoff" => &[true],
            "auto" => &[false, true],
            _ => &[false],
        };
        formats
            .iter()
            .map(|&handoff| {
                let mut response = self.base.clone();
                let mut items = Vec::with_capacity(rows.len());
                let mut labels = Vec::with_capacity(rows.len());
                let mut seen = Vec::with_capacity(rows.len());
                let mut lines = String::new();
                for (index, (row, passage)) in rows.iter().zip(passages).enumerate() {
                    let mut item = row.metadata.clone();
                    item["excerpt_complete"] = json!(passage.complete);
                    if handoff {
                        append_handoff_line(&mut lines, index, &passage.text);
                    } else {
                        item["snippet"] = json!(self.fence.wrap(&passage.text));
                    }
                    items.push(item);
                    labels.push(row.label.as_deref());
                    seen.push(row.id);
                }
                response["format"] = json!(if handoff { "handoff" } else { "compact" });
                response["excerpt_policy"] = json!("evidence");
                response["token_budget"] = json!(self.budget);
                response["citations"] = json!(self
                    .fence
                    .wrap(&serde_json::to_string(&labels).expect("JSON source labels serialize")));
                if handoff && !lines.is_empty() {
                    response["handoff"] = json!(self.fence.wrap(lines.trim_end_matches('\n')));
                }
                self.outcome
                    .finalize(&mut response, &items, &seen, omitted, true);
                if passages.iter().any(|passage| !passage.complete) {
                    response["truncated"] = json!(true);
                }
                response["items"] = json!(items);
                // Count the finalized logical JSON, including the digits of its own count.
                loop {
                    let cost = count_tokens_approx(&response.to_string());
                    if response["tokens_used"] == json!(cost) {
                        return (response, cost);
                    }
                    response["tokens_used"] = json!(cost);
                }
            })
            .min_by_key(|(_, cost)| *cost)
            .expect("validated recall has at least one representation")
    }
}

pub(super) fn pack(
    base: &J,
    fence: &Fence,
    rows: &[Row<'_>],
    outcome: &RecallOutcome<'_>,
    budget: usize,
    format: &str,
    truncated: bool,
) -> Result<(J, Vec<KOID>), String> {
    let packing = Packing {
        base,
        fence,
        outcome,
        format,
        budget,
    };
    for count in (0..=rows.len()).rev() {
        let selected = &rows[..count];
        let omitted = truncated || count < rows.len();
        let mut passages: Vec<_> = selected.iter().map(Row::whole).collect();
        let (response, cost) = packing.payload(selected, &passages, omitted);
        if cost <= budget {
            return Ok((response, selected.iter().map(|row| row.id).collect()));
        }
        if count == 0 {
            break;
        }

        // Reserve all metadata and an envelope before shortening any body.
        let empty = Passage {
            text: Cow::Borrowed(""),
            complete: false,
        };
        let overhead = packing.payload(selected, &vec![empty; count], omitted).1;
        let mut cap = packing.budget.saturating_sub(overhead) / count;
        loop {
            let fit: Vec<_> = selected
                .iter()
                .map(|row| row.select(cap).unwrap_or_else(|| row.reserve(cap)))
                .collect();
            let (mut response, mut cost) = packing.payload(selected, &fit, omitted);
            if cost <= budget {
                passages = fit;
                for (index, row) in selected.iter().enumerate() {
                    if passages[index].complete {
                        continue;
                    }
                    let previous = passages[index].clone();
                    let room = budget - cost;
                    let current = count_tokens_approx(&previous.text);
                    let mut larger = [Some(row.whole()), row.select(current + room)]
                        .into_iter()
                        .flatten();
                    if !larger.any(|candidate| {
                        if candidate.text == previous.text
                            || (!candidate.complete
                                && tokenize(&candidate.text).intersection(row.query).count()
                                    < tokenize(&previous.text).intersection(row.query).count())
                        {
                            return false;
                        }
                        passages[index] = candidate;
                        let (projected, size) = packing.payload(selected, &passages, omitted);
                        if size <= budget {
                            response = projected;
                            cost = size;
                            true
                        } else {
                            false
                        }
                    }) {
                        passages[index] = previous;
                    }
                }
                return Ok((response, selected.iter().map(|row| row.id).collect()));
            }
            if cap == 0 {
                break;
            }
            cap /= 2;
        }
    }
    Err("recall metadata exceeds max_tokens".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scoped_row<'a>(id: u8, body: &str, query: &'a BTreeSet<String>) -> Row<'a> {
        Row {
            id: KOID([id; 16]),
            metadata: json!({"koid": KOID([id; 16]).to_hex(), "version": 1,
                "status": "observed", "trust": "user"}),
            label: Some(format!("source-{id}")),
            body: body.into(),
            query,
            words: OnceCell::new(),
            legacy: OnceCell::new(),
        }
    }

    #[test]
    fn distant_utf8_facts_and_technical_tokens_survive_windows() {
        let filler = " inconsequential digression".repeat(25);
        let body = format!(
            "Journaling pins snapshot v2.4.9.{filler} {}{filler} Retry records café and -91.25 at https://example.test/a.",
            "x".repeat(300)
        );
        let query = tokenize("Journaling pins snapshot v2.4.9. Retry records café and -91.25 at https://example.test/a.");
        let row = scoped_row(1, &body, &query);
        let partial = row.select(65).expect("two relevant passages");
        assert!(!partial.complete);
        for term in [
            "snapshot",
            "v2.4.9",
            "Retry",
            "café",
            "-91.25",
            "https://example.test/a",
        ] {
            assert!(
                partial.text.contains(term),
                "{term} missing from {}",
                partial.text
            );
        }
        assert!(!partial.text.contains("xxxxxxxx"));
        assert_eq!(row.select(count_tokens_approx(&body)).unwrap().text, body);
    }

    #[test]
    fn a_budget_that_only_fits_filler_reports_exhausted_evidence() {
        let term = "clearanceauthorization";
        let query = tokenize(term);
        let body = format!("a {term} {}", "incidental ".repeat(20));
        let rows = [scoped_row(1, &body, &query)];
        let required = [rows[0].id].into_iter().collect();
        let fence = Fence::for_evidence();
        let outcome = RecallOutcome {
            open: &[],
            required: Some(&required),
            candidate_limit_reached: false,
        };
        let base = json!({"fence":fence.json(),"items":[],"tokens_used":0,"truncated":false,"token_budget":512});
        let packing = Packing {
            base: &base,
            fence: &fence,
            outcome: &outcome,
            format: "handoff",
            budget: 512,
        };
        let filler = Passage {
            text: Cow::Borrowed("a"),
            complete: false,
        };
        let budget = packing.payload(&rows, &[filler], false).1;
        let (response, ids) =
            pack(&base, &fence, &rows, &outcome, budget, "handoff", false).unwrap();
        assert!(ids.is_empty(), "{response}");
        assert_eq!(response["evidence"]["status"], "budget_exhausted");
        assert_eq!(response["truncated"], true);
    }

    #[test]
    fn redistributed_slack_keeps_an_indivisible_relevant_word() {
        let query = tokenize("releasebuildreleasebuildreleasebuild");
        let body = format!(
            "a releasebuildreleasebuildreleasebuild {}",
            "oversized".repeat(26)
        );
        let rows = [scoped_row(1, &body, &query), scoped_row(2, "yes", &query)];
        let fence = Fence::for_evidence();
        let outcome = RecallOutcome {
            open: &[],
            required: None,
            candidate_limit_reached: false,
        };
        let empty = Passage {
            text: Cow::Borrowed(""),
            complete: false,
        };
        let base = json!({"fence":fence.json(),"items":[],"tokens_used":0,"truncated":false,"token_budget":512});
        let packing = Packing {
            base: &base,
            fence: &fence,
            outcome: &outcome,
            format: "handoff",
            budget: 512,
        };
        let corridor = packing
            .payload(&rows, &[rows[0].reserve(0), rows[1].whole()], false)
            .1;
        let empty_cost = packing.payload(&rows, &[empty.clone(), empty], false).1;
        assert!(rows[0].select((corridor - empty_cost) / 2).is_none());
        let (response, ids) =
            pack(&base, &fence, &rows, &outcome, corridor, "handoff", false).unwrap();
        assert_eq!(ids, vec![rows[0].id, rows[1].id], "{response}");
        assert_eq!(response["items"][0]["excerpt_complete"], false);
        assert!(response["handoff"]
            .as_str()
            .unwrap()
            .contains("releasebuildreleasebuildreleasebuild"));
    }

    #[test]
    fn omitted_conflict_endpoints_keep_the_existing_incomplete_warning() {
        let query = tokenize("approved");
        let body = "An approved decision is contested by another signed source.";
        let rows = [scoped_row(1, body, &query), scoped_row(2, body, &query)];
        let ids = [rows[0].id, rows[1].id];
        let open = [("open-conflict".into(), ids[0].to_hex(), ids[1].to_hex())];
        let required = ids.into_iter().collect();
        let outcome = RecallOutcome {
            open: &open,
            required: Some(&required),
            candidate_limit_reached: false,
        };
        let fence = Fence::for_evidence();
        let envelope = json!({"fence":fence.json(),"items":[],"tokens_used":0,"truncated":false,
            "conflict_evidence_incomplete":true});
        for (input, omitted, returned) in [
            (&rows[..], false, 2),
            (&rows[..1], true, 1),
            (&rows[..0], true, 0),
        ] {
            let (response, served) =
                pack(&envelope, &fence, input, &outcome, 768, "handoff", omitted).unwrap();
            assert_eq!(served.len(), returned);
            assert_eq!(response["evidence"]["returned"], returned);
            assert_eq!(response["evidence"]["status"], "conflicting");
            assert_eq!(
                response["conflict_evidence_incomplete"].as_bool(),
                (returned != 2).then_some(true)
            );
        }
        let packing = Packing {
            base: &envelope,
            fence: &fence,
            outcome: &outcome,
            format: "handoff",
            budget: 768,
        };
        let empty_budget = packing.payload(&[], &[], true).1;
        let (pressured, served) = pack(
            &envelope,
            &fence,
            &rows,
            &outcome,
            empty_budget,
            "handoff",
            false,
        )
        .unwrap();
        assert!(served.is_empty(), "{pressured}");
        assert_eq!(pressured["conflict_evidence_incomplete"], true);
        assert_eq!(pressured["evidence"]["status"], "conflicting");
        assert_eq!(pressured["evidence"]["returned"], 0);
    }

    #[test]
    fn exact_serialization_budget_and_rank_order_hold() {
        let query = tokenize("greenlight");
        let body = "The delivery greenlight requires a recorded approval";
        let rows: Vec<_> = (1..=4).map(|id| scoped_row(id, body, &query)).collect();
        let fence = Fence::new();
        let required = rows.iter().map(|row| row.id).collect();
        let outcome = RecallOutcome {
            open: &[],
            required: Some(&required),
            candidate_limit_reached: false,
        };
        let request = |rows: &[Row<'_>], budget| {
            let base = json!({"fence":fence.json(),"items":[],"tokens_used":0,"truncated":false,"token_budget":budget});
            pack(&base, &fence, rows, &outcome, budget, "handoff", false)
        };
        let (whole, ids) = request(&rows, 768).unwrap();
        assert_eq!(ids, rows.iter().map(|row| row.id).collect::<Vec<_>>());
        assert_eq!(whole["evidence"]["returned"], 4);
        let measured = whole["tokens_used"].as_u64().unwrap() as usize;
        assert_eq!(measured, count_tokens_approx(&whole.to_string()));
        let (exact, exact_ids) = request(&rows, measured).unwrap();
        assert_eq!(ids, exact_ids);
        assert!(exact["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["excerpt_complete"] == true));
        let (pressure, pressure_ids) = request(&rows, measured - 1).unwrap();
        assert!(ids.starts_with(&pressure_ids));
        assert_eq!(pressure["evidence"]["returned"], pressure_ids.len());
        assert!(count_tokens_approx(&pressure.to_string()) < measured);
        assert!(request(&rows, 1).is_err());
    }
}
