"""Opt-in procedural answerability gate for retrieved observations.

Calibrate the decision threshold on independent development data. The margin
measures extractive answerability and should be used to decide whether to abstain.
"""

from __future__ import annotations

import math
import threading
from typing import NamedTuple, Sequence

MODEL_ID = 'deepset/roberta-base-squad2'
MODEL_REVISION = 'adc3b06f79f797d1c575d5479d6f5efe54a9e3b4'


class SufficiencyDecision(NamedTuple):
    margin: float | None
    threshold: float
    should_abstain: bool


def decide_sufficiency(margin: float | None, threshold: float) -> SufficiencyDecision:
    """Abstain on missing or non-finite evidence scores and scores below the threshold."""
    if not math.isfinite(threshold):
        raise ValueError('sufficiency threshold must be finite')
    if margin is None or not math.isfinite(margin):
        return SufficiencyDecision(None, threshold, True)
    return SufficiencyDecision(margin, threshold, margin < threshold)


class ProcedureAnswerabilityGate:
    """Pinned extractive-QA answerability scorer with explicit policy threshold."""

    def __init__(self, threshold: float, device: str = 'cpu', *, local_files_only: bool = True):
        if not math.isfinite(threshold):
            raise ValueError('sufficiency threshold must be finite')
        import torch
        from transformers import AutoModelForQuestionAnswering, AutoTokenizer

        self.threshold = threshold
        self.device = device
        self.torch = torch
        self.tokenizer = AutoTokenizer.from_pretrained(
            MODEL_ID, revision=MODEL_REVISION, use_fast=True, local_files_only=local_files_only
        )
        self.model = AutoModelForQuestionAnswering.from_pretrained(
            MODEL_ID, revision=MODEL_REVISION, local_files_only=local_files_only
        ).to(device).eval()
        self.lock = threading.Lock()

    @staticmethod
    def _span_margin(start, end, sequence_ids, cls):
        allowed = [i for i, sequence in enumerate(sequence_ids) if sequence == 1]
        best = max(
            (start[a] + end[b] for a in allowed
             for b in range(a, min(a + 30, len(sequence_ids))) if sequence_ids[b] == 1),
            default=-math.inf,
        )
        return best - start[cls] - end[cls]

    def score_questions(self, items: Sequence[tuple[str, str]]) -> list[float | None]:
        """Return best non-null span minus null score, in the input order."""
        output = []
        for offset in range(0, len(items), 16):
            batch = items[offset:offset + 16]
            with self.lock:
                tokens = self.tokenizer(
                    [question for question, _ in batch], [context for _, context in batch],
                    truncation='only_second', max_length=384, stride=128, padding=True,
                    return_overflowing_tokens=True, return_tensors='pt',
                )
                mapping = tokens.pop('overflow_to_sample_mapping').tolist()
                sequence_ids = [tokens.sequence_ids(i) for i in range(len(mapping))]
                input_ids = tokens['input_ids'].tolist()
                with self.torch.inference_mode():
                    result = self.model(**tokens.to(self.device))
                starts = result.start_logits.float().cpu().tolist()
                ends = result.end_logits.float().cpu().tolist()
            margins = [-math.inf] * len(batch)
            for i, sample in enumerate(mapping):
                cls = input_ids[i].index(self.tokenizer.cls_token_id)
                margin = self._span_margin(starts[i], ends[i], sequence_ids[i], cls)
                margins[sample] = max(margins[sample], margin)
            output.extend(margin if math.isfinite(margin) else None for margin in margins)
        return output

    def evaluate(self, question: str, observations: Sequence[str]) -> SufficiencyDecision:
        context = '\n'.join(text for text in observations if text.strip())
        if not question.strip() or not context:
            return decide_sufficiency(None, self.threshold)
        # A long question with no valid context token cannot establish extractive support.
        try:
            margin = self.score_questions([(question, context)])[0]
        except ValueError:
            margin = None
        return decide_sufficiency(margin, self.threshold)
