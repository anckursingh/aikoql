# AikoQL Plugin / Compute Plane (Niche #3)

Out-of-process, sandboxed compute plane complementing:
- **Control Plane:** `india-gov-data-fabric` (`internal/insights`, HMAC-SHA256 evidence ingestion & promotion gates)
- **Data Plane:** `aikoql` (Rust kernel, Golden/Silver KOs, KOID lineage, ACLs, audit chain)

## Included Components
- [`sdk/aikoql_plugin.py`](sdk/aikoql_plugin.py) — zero-dependency SDK, strict output validator, and byte-exact `X-Fabric-Plugin-Signature` signer.
- [`runner.py`](runner.py) — isolated subprocess runner with scrubbed environment (never leaks `FABRIC_PLUGIN_KEY` or host secrets), wall-clock timeout, and 1 MiB stdout cap.
- [`anomaly_isolation_forest/plugin.py`](anomaly_isolation_forest/plugin.py) — Isolation Forest + Modified Z-Score (MAD) + Benford's Law fraud/anomaly detector.
- [`pii_dpdp_triage/plugin.py`](pii_dpdp_triage/plugin.py) — PII/DPDP scanner emitting masked previews only.
- [`tests/test_plugin_plane.py`](tests/test_plugin_plane.py) — unit, 500-case deterministic fuzz, and red-team security suite.

## Usage

```bash
# Run locally (dry run)
python3 plugins/runner.py \
  --plugin plugins/anomaly_isolation_forest/plugin.py \
  --input slice.json

# Sign & submit evidence to Fabric Control Plane
FABRIC_PLUGIN_KEY="..." AIKOQL_FABRIC_TOKEN="..." \
python3 plugins/runner.py \
  --plugin plugins/anomaly_isolation_forest/plugin.py \
  --input slice.json \
  --submit-fabric \
  --fabric-url http://127.0.0.1:8088 \
  --resource-id split_orders.Invoice
```
