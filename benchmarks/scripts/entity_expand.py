import sys,random
import os; sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import rag_baselines as rb
import pyarrow.parquet as pq
from sentence_transformers import CrossEncoder
rows=pq.read_table(sys.argv[1]).to_pylist(); random.Random(0).shuffle(rows); qs=rows[:500]
idx,texts={}, []
for q in qs:
    for t,s in zip(q["context"]["title"],q["context"]["sentences"]):
        if t not in idx: idx[t]=len(texts); texts.append(f"{t}. "+" ".join(s))
ix=rb.Index(texts)
ce=CrossEncoder("cross-encoder/ms-marco-MiniLM-L-6-v2",device="cpu",max_length=256)
HUB=15
def expand(q,base,seeds,extra):
    have=set(base); cand={}
    for i in base[:seeds]:
        for e in ix.ents[i]:
            ps=ix.by_ent.get(e,[])
            if len(ps)>HUB: continue
            for j in ps:
                if j not in have: cand[j]=cand.get(j,0)+1
    if not cand: return base
    # rank the new candidates by their own relevance to the question (hybrid-style: dense score)
    ds=ix.dense_scores(q)
    new=sorted(cand,key=lambda j:-ds[j])[:extra]
    return base+new
def run(name,make):
    r5=r10=g_in=0; b5=b10=nb=0
    for q in qs:
        g={idx[t] for t in set(q["supporting_facts"]["title"])}
        base=ix.hybrid(q["question"],30); c=make(q["question"],base)
        sc=ce.predict([(q["question"],texts[i]) for i in c],batch_size=50,show_progress_bar=False)
        order=[c[j] for j in sorted(range(len(c)),key=lambda j:-sc[j])]
        a5=g<=set(order[:5]); a10=g<=set(order[:10]); r5+=a5; r10+=a10; g_in+=g<=set(c)
        if q["type"]=="bridge": nb+=1; b5+=a5; b10+=a10
    print(f"{name:34} pool-has-both {100*g_in/500:5.1f} | all@5 {100*r5/500:5.1f} all@10 {100*r10/500:5.1f} | bridge all@5 {100*b5/nb:5.1f} all@10 {100*b10/nb:5.1f}",flush=True)
run("pool 30 (no expansion)",lambda q,b:b)
run("+ entities of top-3, add 10",lambda q,b:expand(q,b,3,10))
run("+ entities of top-5, add 10",lambda q,b:expand(q,b,5,10))
run("+ entities of top-5, add 20",lambda q,b:expand(q,b,5,20))
