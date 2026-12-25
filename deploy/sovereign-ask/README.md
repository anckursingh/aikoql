# Sovereign Ask Deployment Blueprint (Zero-Row-Exfiltration)

Run AikoQL Ask completely offline with a local **Tier 1 query router** (`qwen2.5:1.5b`) and optional **BYO-LLM** configured from Studio Next (`Ask` → `Configure LLM`).

## Quickstart

```bash
cd deploy/sovereign-ask
export AIKOQL_ADMIN_PASSWORD="your-strong-password"
docker compose up -d
docker compose exec ollama ollama create aikoql-router -f /Modelfile
```

Open Studio Next at `http://localhost:8080/studio-next/`, go to **Ask → Configure LLM**, pick **Local Ollama**, enter model `aikoql-router`, and click **Test & Connect**.

## Constrained Decoding (llama.cpp)

To guarantee syntactically valid JSON output from small (`1.5B–3B`) routers:

```bash
llama-server -m aikoql-router-1.5b.gguf \
  --grammar-file ../../training/grammars/intelligence-query.gbnf
```

## Embeddable Widget

Drop the Sovereign Ask widget into any internal portal:

```html
<script
  src="http://localhost:8080/studio-next/ask-widget.js"
  data-endpoint="http://localhost:8080/api/v1/intelligence/ask"
  data-mode="fusion"
  data-title="Ask Enterprise KB"
></script>
```

## Per-Tenant Policy & Spend Ceiling

Lock a tenant to local-only models or cap monthly prompt bytes (admin role required):

```bash
curl -X PUT http://localhost:8080/api/v1/intelligence/policy \
  -H "Authorization: Bearer $ADMIN_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"mode":"local_only","monthly_prompt_bytes_cap":5000000}'
```

## Training & Sovereign Ask Benchmark

Upgrade the router checkpoint on CUDA or Apple Silicon MPS:

```bash
python training/scripts/finetune.py \
  --model-id Qwen/Qwen2.5-1.5B-Instruct \
  --skill query \
  --precision auto
```
