"""LoRA / QLoRA fine-tune + prediction for AikoQL's open-weight NLP router.

Supports upgrading beyond the 0.5B POC to `Qwen/Qwen2.5-1.5B-Instruct`,
`Qwen/Qwen2.5-3B-Instruct`, or larger open-weight models via `--model-id`,
with CUDA, Apple Silicon (MPS), and CPU device selection, optional
`bf16`/`fp16`/4-bit `qlora` precision, cosine LR schedule with warmup, and
`--skill both|query|answer` specialization (training a dedicated
Schema -> AikoQL query router dedicates 100% of LoRA capacity to routing).

`train` instruction-tunes on the corpus split with completion-only labels
in the T-20 JSON protocol (`query` / `answer+claims+refusal_reason` fields).
The design law (plan §3, line 64) is enforced: training refuses to start
until a scorecard artifact exists.

`predict` runs over a split (batched, greedy) and writes predictions.jsonl
for the scorecard; with --db/--token each query is compiled and executed
live and its retrieved koids recorded, so ko_recall/ko_precision measure
the real pipeline.
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path
from typing import Any, Dict, List, Tuple

from aikoql_training.dataset.writer import read_dataset
from aikoql_training.errors import ModelOutputError
from aikoql_training.inference import (
    build_answer_prompt,
    build_query_prompt,
    parse_answer_reply,
    parse_query_reply,
)
from aikoql_training.scenarios.answer_formats import UNKNOWN_PREFIX
from aikoql_training.validation.grounding import evidence_id

DEFAULT_MODEL_ID = "Qwen/Qwen2.5-1.5B-Instruct"
MODEL_ID = DEFAULT_MODEL_ID  # backwards-compatible alias
_SCORECARDS = Path(__file__).parents[1] / "artifacts" / "scorecards"


def _require_scorecard() -> None:
    """Design law (plan §3): no training run without a scorecard."""
    if not list(_SCORECARDS.glob("*.json")):
        sys.exit(
            "no scorecard artifact found under training/artifacts/"
            "scorecards — run a baseline scorecard first "
            "(design: no training run without one)"
        )


def _statements(ex: Dict[str, Any]) -> List[str]:
    return [
        f.get("statement")
        for f in (ex.get("context") or {}).get("facts") or []
        if isinstance(f.get("statement"), str)
    ]


def _claims(ex: Dict[str, Any]) -> List[dict]:
    """Grounding claims for a non-refusal completion: one per context
    fact with its evidence id (T-20: grounding is a FIELD, not prose)."""
    out = []
    for f in (ex.get("context") or {}).get("facts") or []:
        statement = f.get("statement")
        if not isinstance(statement, str):
            continue
        ev = f.get("evidence")
        out.append(
            {
                "statement": statement,
                "evidence_ids": ([evidence_id(ev)] if isinstance(ev, dict) else []),
            }
        )
    return out


def _answer_completion(ex: Dict[str, Any]) -> str:
    """The answer-step completion: refusal or grounded, as fields."""
    answer = str((ex.get("expected") or {}).get("answer") or "")
    if answer.startswith(UNKNOWN_PREFIX):
        reason = answer[len(UNKNOWN_PREFIX) :].strip() or "no answer"
        return json.dumps(
            {
                "answer": answer,
                "grounded": False,
                "claims": [],
                "refusal_reason": reason,
            }
        )
    return json.dumps(
        {
            "answer": answer,
            "grounded": True,
            "claims": _claims(ex),
            "refusal_reason": None,
        }
    )


def _rows(
    examples: List[dict], max_rows: int, skill: str = "both"
) -> List[Tuple[str, str]]:
    """Skill rows per example: `both`, `query`-only, or `answer`-only."""
    rows: List[Tuple[str, str]] = []
    for ex in examples:
        question = str((ex.get("input") or {}).get("question") or "")
        if skill in ("both", "query"):
            query = str((ex.get("query_target") or {}).get("query") or "")
            rows.append(
                (
                    build_query_prompt(question),
                    json.dumps({"query": query, "refusal_reason": None}),
                )
            )
        if skill in ("both", "answer"):
            rows.append(
                (
                    build_answer_prompt(question, _statements(ex)),
                    _answer_completion(ex),
                )
            )
    return rows[:max_rows] if max_rows else rows


def _load_tokenizer(model_id: str):
    from transformers import AutoTokenizer

    tok = AutoTokenizer.from_pretrained(model_id)
    tok.pad_token = tok.eos_token  # Qwen2 has no pad token
    return tok


def _encode_rows(tokenizer, rows: List[Tuple[str, str]], max_len: int):
    """Rows that fit the window whole, each ending in a labelled EOS (the
    model learns where a reply ends). A row that does not fit is dropped,
    never cut: a cut prompt has no labels, and a cut completion would end
    in an EOS mid-object — teaching the model to stop inside its JSON."""
    encs = []
    for prompt, completion in rows:
        full = tokenizer(prompt + completion, truncation=True, max_length=max_len)[
            "input_ids"
        ]
        if len(full) >= max_len:  # no room left for the EOS: it was cut
            continue
        full = full + [tokenizer.eos_token_id]
        n_prompt = len(tokenizer(prompt, truncation=True, max_length=max_len)["input_ids"])
        # ponytail: a BPE merge across the boundary mislabels one token
        labels = [-100] * n_prompt + full[n_prompt:]
        encs.append(
            {
                "input_ids": full,
                "labels": labels,
                "attention_mask": [1] * len(full),
            }
        )
    return encs


def _collate(batch: List[dict], pad_id: int) -> Dict[str, Any]:
    import torch

    max_len = max(len(b["input_ids"]) for b in batch)
    out: Dict[str, List[List[int]]] = {
        "input_ids": [],
        "attention_mask": [],
        "labels": [],
    }
    for b in batch:
        n = max_len - len(b["input_ids"])
        out["input_ids"].append(b["input_ids"] + [pad_id] * n)
        out["attention_mask"].append(b["attention_mask"] + [0] * n)
        out["labels"].append(b["labels"] + [-100] * n)
    return {k: torch.tensor(v) for k, v in out.items()}


def _resolve_device(device: str) -> str:
    """auto -> cuda when available, else mps (Apple Silicon), else cpu."""
    if device != "auto":
        return device
    import torch

    if torch.cuda.is_available():
        return "cuda"
    if hasattr(torch.backends, "mps") and torch.backends.mps.is_available():
        return "mps"
    return "cpu"


def _resolve_precision(precision: str, device: str) -> str:
    if precision != "auto":
        return precision
    if device == "cuda":
        import torch

        return "bf16" if torch.cuda.is_bf16_supported() else "fp16"
    return "fp32"


def _load_base_model(model_id: str, precision: str, device: str):
    import torch
    from transformers import AutoModelForCausalLM

    kwargs: Dict[str, Any] = {}
    if precision == "qlora":
        if device != "cuda":
            sys.exit("--precision qlora requires --device cuda (bitsandbytes 4-bit)")
        from transformers import BitsAndBytesConfig

        kwargs["quantization_config"] = BitsAndBytesConfig(
            load_in_4bit=True,
            bnb_4bit_quant_type="nf4",
            bnb_4bit_compute_dtype=torch.bfloat16,
            bnb_4bit_use_double_quant=True,
        )
        kwargs["device_map"] = "auto"
    elif precision == "bf16":
        kwargs["torch_dtype"] = torch.bfloat16
    elif precision == "fp16":
        kwargs["torch_dtype"] = torch.float16
    return AutoModelForCausalLM.from_pretrained(model_id, **kwargs)


def train(args) -> int:
    _require_scorecard()
    import torch
    from peft import LoraConfig, get_peft_model, prepare_model_for_kbit_training
    from transformers import Trainer, TrainingArguments

    device = _resolve_device(args.device)
    precision = _resolve_precision(args.precision, device)
    ds = read_dataset(args.dataset)
    rows = _rows(ds[args.split], args.max_rows, skill=args.skill)
    if not rows:
        sys.exit(f"split {args.split} carries no examples")
    tokenizer = _load_tokenizer(args.model_id)
    tokenizer.padding_side = "right"
    encs = _encode_rows(tokenizer, rows, args.seq_len)
    # a row that does not fit is dropped: say how many, never train on none
    print(f"rows kept {len(encs)}/{len(rows)} at seq-len {args.seq_len} (skill={args.skill})")
    if not encs:
        sys.exit(f"no row fits --seq-len {args.seq_len}: raise it")

    class Rows(torch.utils.data.Dataset):
        def __len__(self):
            return len(encs)

        def __getitem__(self, i):
            return encs[i]

    model = _load_base_model(args.model_id, precision, device)
    if precision == "qlora":
        model = prepare_model_for_kbit_training(model)
    model = get_peft_model(
        model,
        LoraConfig(
            r=args.lora_r,
            lora_alpha=args.lora_alpha,
            target_modules="all-linear",
            lora_dropout=0.05,
            bias="none",
            task_type="CAUSAL_LM",
        ),
    )
    model.print_trainable_parameters()
    trainer = Trainer(
        model=model,
        args=TrainingArguments(
            output_dir=str(args.out),
            per_device_train_batch_size=args.batch_size,
            gradient_accumulation_steps=args.grad_accum,
            num_train_epochs=args.epochs,
            learning_rate=args.lr,
            lr_scheduler_type="cosine",
            warmup_ratio=args.warmup_ratio,
            bf16=(precision == "bf16" and device == "cuda"),
            fp16=(precision == "fp16" and device == "cuda"),
            logging_steps=5,
            save_strategy="no",
            report_to=[],
            seed=args.seed,
            use_cpu=(device == "cpu"),
        ),
        train_dataset=Rows(),
        data_collator=lambda batch: _collate(batch, tokenizer.pad_token_id),
    )
    print(
        f"rows={len(encs)} split={args.split} model={args.model_id} "
        f"skill={args.skill} precision={precision} device={device}"
    )
    trainer.train()
    model.save_pretrained(args.out)  # the LoRA adapter
    tokenizer.save_pretrained(args.out)
    print(f"adapter saved to {args.out}")
    return 0


def _generate(
    model,
    tokenizer,
    prompts: List[str],
    batch_size: int,
    max_new_tokens: int,
) -> List[str]:
    import torch

    tokenizer.padding_side = "left"
    texts: List[str] = []
    for i in range(0, len(prompts), batch_size):
        chunk = prompts[i : i + batch_size]
        enc = tokenizer(chunk, padding=True, return_tensors="pt")
        enc = enc.to(model.device)
        prompt_lens = enc["attention_mask"].sum(dim=1)
        with torch.no_grad():
            gen = model.generate(
                **enc,
                max_new_tokens=max_new_tokens,
                do_sample=False,
                pad_token_id=tokenizer.pad_token_id,
            )
        texts += tokenizer.batch_decode(
            [gen[j, pl:].tolist() for j, pl in enumerate(prompt_lens)],
            skip_special_tokens=True,
        )
    return texts


def predict(args) -> int:
    device = _resolve_device(args.device)
    precision = _resolve_precision(args.precision, device)
    ds = read_dataset(args.dataset)
    examples = ds[args.split]
    if args.max_examples:
        examples = examples[: args.max_examples]
    tokenizer = _load_tokenizer(args.model_id)
    model = _load_base_model(args.model_id, precision, device)
    if args.adapter:
        from peft import PeftModel

        model = PeftModel.from_pretrained(model, args.adapter)
    if precision != "qlora":
        model = model.to(device)
    model.eval()

    questions = [str((e.get("input") or {}).get("question") or "") for e in examples]
    query_replies = (
        _generate(
            model,
            tokenizer,
            [build_query_prompt(q) for q in questions],
            args.batch_size,
            args.max_new_tokens,
        )
        if args.skill in ("both", "query")
        else [""] * len(examples)
    )
    answer_replies = (
        _generate(
            model,
            tokenizer,
            [build_answer_prompt(q, _statements(e)) for q, e in zip(questions, examples)],
            args.batch_size,
            args.max_new_tokens,
        )
        if args.skill in ("both", "answer")
        else [""] * len(examples)
    )

    live = args.db is not None
    predictions: List[dict] = []
    for e, q_reply, a_reply in zip(examples, query_replies, answer_replies):
        try:  # fail-closed: an unparseable reply predicts nothing
            query = (parse_query_reply(q_reply)["query"] or "") if q_reply else ""
        except ModelOutputError:
            query = ""
        try:
            answer = parse_answer_reply(a_reply)["answer"] if a_reply else ""
        except ModelOutputError:
            answer = ""
        predictions.append({"example_id": e["example_id"], "query": query, "answer": answer})

    if live:
        import aikoql

        # the corpus server right after seeding: tantivy churn makes the
        # default socket timeout flake (gates.py, T-14) — connect wide
        with aikoql.Agent.connect(args.db, token=args.token, timeout=60.0) as agent:
            for pred in predictions:
                if not pred["query"]:
                    pred["compiled"] = False
                    pred["retrieved"] = []
                    continue
                try:
                    env = agent.aikoql(pred["query"])
                    pred["compiled"] = True
                    pred["retrieved"] = [
                        r.get("koid") for r in env.get("results") or [] if r.get("koid")
                    ]
                except Exception:
                    pred["compiled"] = False
                    pred["retrieved"] = []

    with open(args.out, "w", encoding="utf-8", newline="\n") as f:
        for pred in predictions:
            f.write(json.dumps(pred, sort_keys=True) + "\n")
    print(
        json.dumps(
            {
                "predictions": len(predictions),
                "split": args.split,
                "live": live,
                "model": args.model_id,
                "skill": args.skill,
                "precision": precision,
                "device": device,
                "adapter": args.adapter,
            },
            sort_keys=True,
        )
    )
    return 0


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = parser.add_subparsers(dest="mode", required=True)
    t = sub.add_parser("train")
    t.add_argument("--dataset", required=True, help="dataset directory")
    t.add_argument("--split", default="train")
    t.add_argument("--out", required=True, help="adapter output directory")
    t.add_argument("--model-id", default=DEFAULT_MODEL_ID, help="HuggingFace model ID")
    t.add_argument(
        "--skill",
        default="both",
        choices=("both", "query", "answer"),
        help="train both skills or specialize as a query router",
    )
    t.add_argument(
        "--precision",
        default="auto",
        choices=("auto", "fp32", "bf16", "fp16", "qlora"),
        help="weight precision (auto: bf16/fp16 on CUDA, fp32 on MPS/CPU)",
    )
    t.add_argument("--max-rows", type=int, default=0, help="cap training rows (0 = all)")
    t.add_argument("--seq-len", type=int, default=1024)
    t.add_argument("--batch-size", type=int, default=2)
    t.add_argument("--grad-accum", type=int, default=4)
    t.add_argument("--epochs", type=float, default=3.0)
    t.add_argument("--lr", type=float, default=1.5e-4)
    t.add_argument("--warmup-ratio", type=float, default=0.05)
    t.add_argument("--lora-r", type=int, default=16)
    t.add_argument("--lora-alpha", type=int, default=32)
    t.add_argument("--seed", type=int, default=0)
    t.add_argument("--device", default="auto", choices=("auto", "cuda", "mps", "cpu"))

    p = sub.add_parser("predict")
    p.add_argument("--dataset", required=True, help="dataset directory")
    p.add_argument("--split", default="test")
    p.add_argument("--out", required=True, help="predictions.jsonl path")
    p.add_argument("--model-id", default=DEFAULT_MODEL_ID, help="HuggingFace model ID")
    p.add_argument("--skill", default="both", choices=("both", "query", "answer"))
    p.add_argument(
        "--precision",
        default="auto",
        choices=("auto", "fp32", "bf16", "fp16", "qlora"),
    )
    p.add_argument("--adapter", default=None, help="LoRA adapter directory")
    p.add_argument("--db", default=None, help="server host:port (live run)")
    p.add_argument("--token", default=None, help="client token (with --db)")
    p.add_argument("--batch-size", type=int, default=8)
    # 64 tokens silently truncated JSON answer completions with claims[]!
    p.add_argument("--max-new-tokens", type=int, default=256)
    p.add_argument("--max-examples", type=int, default=0, help="cap examples (0 = all)")
    p.add_argument("--device", default="auto", choices=("auto", "cuda", "mps", "cpu"))
    args = parser.parse_args(argv)
    if args.mode == "train":
        return train(args)
    return predict(args)


if __name__ == "__main__":
    sys.exit(main())
