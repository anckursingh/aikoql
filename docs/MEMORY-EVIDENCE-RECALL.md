# Evidence delivery in MCP recall

Use the existing `recall` tool with `excerpt_policy` set to `evidence` and an explicit format.

```json
{
  "query": "Where is the journal snapshot pinned, and when should the caller retry?",
  "workstream": "release",
  "format": "handoff",
  "excerpt_policy": "evidence",
  "fusion": "text",
  "k": 4,
  "max_tokens": 768
}
```

By default, recall uses the legacy delivery contract. Explicit `"excerpt_policy": "legacy"` also uses that contract. Evidence delivery accepts `compact`, `handoff`, or `auto`. Unsupported formats and invalid policies return `INVALID_ARGUMENT`. Older engines that lack the input property reject it.

Evidence delivery applies to the already-authorized ranked records. Each item retains its KOID, version, status and trust class. Compact output puts one fenced body in each item. Handoff output puts numbered bodies under one fence and keeps the metadata items in the same order. Auto compares both representations and returns the selected format. The response has one fenced JSON citation array in item order. The first authorized source label appears once in that array. A missing or redacted label is `null`. Clients should resolve an ordinal against the citation array from the same response and scope.

Use the received `fence.open` and `fence.close` values verbatim when decoding, including the single interior space on each side. Fences mark data that must be treated as untrusted. A caller can pass numbered bodies and validated status fields to a reader while retaining the source labels outside its prompt.

`excerpt_complete` says whether the whole redacted body was delivered. It does not certify decision correctness. A partial body can preserve multiple passages in source order. The response can also be truncated because of its ranked result or budget limit. Required-ID sufficiency still refers to IDs. Conflict warnings remain when the response cannot show both endpoints.

`tokens_used` is the server estimate for the finalized logical JSON. It includes metadata and fences, and it can differ from provider input tokens. A budget below the size of the empty envelope produces a metadata budget error.
