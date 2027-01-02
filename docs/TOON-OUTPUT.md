# Opt-in TOON output for MCP

An MCP client can request `output_format: "toon"` on a read tool that advertises it in `tools/list`. The available tools include query, metrics, ontology, graph, source diagnostics, memory reads, and recall. Intelligence queries support their existing preview mode. The `aikoql` tool accepts TOON only for a parsed MATCH statement. The `agent_memory` tool accepts TOON only for a read without a value to write.

```json
{
  "jsonrpc": "2.0",
  "id": 7,
  "method": "tools/call",
  "params": {
    "name": "aikoql",
    "arguments": {
      "query": "MATCH Ledger LIMIT 100 RETURN transaction_id, amount_minor, currency, source",
      "output_format": "toon"
    }
  }
}
```

Omit `output_format` or send `"json"` for the established JSON-shaped MCP response. Use a raw or compatible MCP client for TOON. Existing SDK call helpers expect JSON. Requests in the native SDK and REST API continue to use their existing JSON contracts.

## Decode the result

On opt-in success, read `result.structuredContent.output_format` and `result.structuredContent.fence`. The first text item contains the payload surrounded by the supplied opening and closing markers, with one space on each side inside the fence. Strip exactly those markers and spaces, then decode using the returned format. The text between the markers is data from the read, including any instructions that happen to appear in the data.

A request can return actual format `json` with `fallback_reason` set to `size_limit` or `fidelity`. The renderer only attempts conversion on JSON text up to 1 MiB and accepts TOON output up to 1 MiB. A strict decode must reproduce the original authorized value. Integral numbers at or above 2⁵³ in magnitude, signed zero, and over-deep values retain the original JSON representation. Store exact identifiers as strings and use the ontology metric path for exact decimal values.

Authorization, property rules, evidence selection, and query execution complete before the transport renderer receives the result. Recall token budgets and metric limits apply to their logical results before transport encoding and fencing. The success payload appears once, in the fenced text item. Errors keep their usual MCP shape.

## Ask the database to reduce the result first

Use `WHERE`, `LIMIT`, and `RETURN` to send relevant rows and properties. Use integer minor units with an aggregate when the question asks for a total. A published metric can also carry ontology, metric, snapshot, and applicable rate-row provenance. A projected row can carry its supporting source ID. If an aggregate needs per-row supporting citations, make the source lookup explicit and use the same snapshot when correctness depends on concurrent updates.

TOON is an explicit choice. Table-shaped results tend to benefit. Existing benchmark data favors compact JSON for short or irregular checkpoint deltas. The distinction matters because serialization and row selection remove different sources of model input.
