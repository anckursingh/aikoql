#!/usr/bin/env python3
"""Distil the LLM's entity labels into a small local token classifier (one label: any named entity), 2-fold cross-fit.

  ner_distill.py HOTPOT.parquet LLM_ENTS.json --out ents/distil.json [--base distilbert-base-cased] [--epochs 3]
Teacher = the DeepSeek entities from `graph_ppr.py --dump-entities`. Paragraph i is labelled by the model trained on the OTHER
half (i % 2), so no paragraph is scored by a model that saw its own labels. Questions use the average of nothing: model 0 is used.
Teacher entities that do not occur literally in the text are dropped from the training labels.
"""
import argparse, json, random, re, time
import numpy as np, pyarrow.parquet as pq, torch
from transformers import AutoModelForTokenClassification, AutoTokenizer


def spans(text, ents):
    out = []
    for e in sorted({e for e in ents if isinstance(e, str) and len(e) > 1}, key=len, reverse=True):
        for m in re.finditer(r"(?<!\w)" + re.escape(e) + r"(?!\w)", text, re.I):
            out.append((m.start(), m.end()))
    return out


def encode(tok, text, sp, maxlen):
    enc = tok(text, truncation=True, max_length=maxlen, return_offsets_mapping=True)
    lab, prev = [], -1
    for (s, e) in enc["offset_mapping"]:
        if s == e:
            lab.append(-100); continue
        hit = next((k for k, (a, b) in enumerate(sp) if a <= s < b), None)
        lab.append(0 if hit is None else (1 if hit != prev or s == sp[hit][0] else 2))
        prev = -1 if hit is None else hit
    return enc, lab


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("data"); ap.add_argument("ents"); ap.add_argument("--out")
    ap.add_argument("--base", default="distilbert-base-cased"); ap.add_argument("--epochs", type=int, default=3)
    ap.add_argument("--n", type=int, default=500); ap.add_argument("--maxlen", type=int, default=320)
    ap.add_argument("--save", help="train ONE model on all labelled paragraphs and save it (HF format, safetensors) to this directory")
    ap.add_argument("--predict-split", type=int, help="train ONE model on all labelled paragraphs, then write entities for questions [S, S+n) (held-out)")
    a = ap.parse_args()
    rows = pq.read_table(a.data).to_pylist(); random.Random(0).shuffle(rows); qs = rows[:a.n]
    idx, texts = {}, []
    for q in qs:
        for t, s in zip(q["context"]["title"], q["context"]["sentences"]):
            if t not in idx:
                idx[t] = len(texts); texts.append(f"{t}. " + " ".join(s))
    d = json.load(open(a.ents)); assert len(d["paragraphs"]) == len(texts)
    tok = AutoTokenizer.from_pretrained(a.base)
    dev = "mps" if torch.backends.mps.is_available() else "cpu"
    data = [encode(tok, t, spans(t, e), a.maxlen) for t, e in zip(texts, d["paragraphs"])]

    def train(ids):
        torch.manual_seed(0)
        m = AutoModelForTokenClassification.from_pretrained(a.base, num_labels=3).to(dev)
        opt = torch.optim.AdamW(m.parameters(), lr=5e-5)
        m.train()
        for ep in range(a.epochs):
            random.Random(ep).shuffle(ids)
            for b in range(0, len(ids), 16):
                batch = [data[i] for i in ids[b:b + 16]]
                L = max(len(l) for _, l in batch)
                x = torch.tensor([e["input_ids"] + [tok.pad_token_id] * (L - len(l)) for e, l in batch]).to(dev)
                y = torch.tensor([l + [-100] * (L - len(l)) for _, l in batch]).to(dev)
                att = (torch.arange(L)[None, :] < torch.tensor([len(l) for _, l in batch])[:, None]).long().to(dev)
                loss = m(input_ids=x, attention_mask=att, labels=y).loss
                loss.backward(); opt.step(); opt.zero_grad()
        return m.eval()

    @torch.no_grad()
    def predict(m, text):
        enc = tok(text, truncation=True, max_length=a.maxlen, return_offsets_mapping=True, return_tensors="pt")
        off = enc.pop("offset_mapping")[0].tolist()
        pred = m(**{k: v.to(dev) for k, v in enc.items()}).logits[0].argmax(-1).tolist()
        out, cur = [], None
        for (s, e), p in zip(off, pred):
            if s == e: continue
            if p == 1 or (p == 2 and cur is None): 
                if cur: out.append(cur)
                cur = [s, e]
            elif p == 2: cur[1] = e
            else:
                if cur: out.append(cur); cur = None
        if cur: out.append(cur)
        return sorted({text[s:e].strip() for s, e in out if e - s > 1})

    if a.save:
        m = train(list(range(len(texts))))
        m.save_pretrained(a.save, safe_serialization=True); tok.save_pretrained(a.save)
        print(f"saved to {a.save}")
        return
    if a.predict_split is not None:
        m = train(list(range(len(texts))))
        hq = rows[a.predict_split:a.predict_split + a.n]
        hi, ht = {}, []
        for q in hq:
            for t, s_ in zip(q["context"]["title"], q["context"]["sentences"]):
                if t not in hi:
                    hi[t] = len(ht); ht.append(f"{t}. " + " ".join(s_))
        json.dump({"paragraphs": [predict(m, t) for t in ht], "queries": [predict(m, q["question"]) for q in hq]}, open(a.out, "w"))
        print(f"held-out: {len(ht)} paragraphs, {len(hq)} questions")
        return
    t0 = time.time()
    models = [train([i for i in range(len(texts)) if i % 2 != f]) for f in (0, 1)]  # model f is trained WITHOUT fold f
    print(f"trained 2 models in {time.time() - t0:.0f}s on {dev}")
    t0 = time.time()
    paras = [predict(models[i % 2], t) for i, t in enumerate(texts)]
    print(f"{1000 * (time.time() - t0) / len(texts):.0f} ms per paragraph; mean {np.mean([len(p) for p in paras]):.1f} entities")
    json.dump({"paragraphs": paras, "queries": [predict(models[0], q["question"]) for q in qs]}, open(a.out, "w"))


if __name__ == "__main__":
    main()
