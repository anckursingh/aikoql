# rig-aikoql

A Rig 0.46 vector store backed by an authenticated AIKOQL Rust SDK connection. The AIKOQL server must support routing on `find_similar`. By default the store writes and searches records of type `rig_document`; override it with `.with_type_name("phone_file")` (must be non-empty) for domain-specific record types.

Use the same model name for the supplied document embeddings and the server's
query embedding configuration. Insert one embedding per document. Each
document, embedding and any links passed through `insert_with_links` commit
together. Link inserts require the server to accept `relationships` on
`remember`. Use the server’s dedicated operations to create derivation,
supersession, and contradiction lineage. A multi-document Rig insert validates all inputs first and commits
documents separately. On token-authenticated MCP connections that report a
session identity, retries use a key scoped to the tenant and principal. The
native protocol currently omits session identity, so repeated inserts there
can create new records.

The default request uses AIKOQL's deterministic auto router. Typed reads use
`AikoqlDocument<T>`; the first ranked document carries the authorized,
query-level `graph_context` when present. Flat results retain server rank
order. The adapter fetches ranked records through the authenticated SDK to
check their current version and apply property access policies. Tenant hints
must match the store's configured tenant; the server's
authenticated session enforces access. Tag conjunctions filter up to 100
server-ranked, authorized candidates and can return fewer than requested.
Other filter expressions return an error. The requested result limit is 1–100.

The Rig tool is named `search_vector_store`. The lineage tool traverses one
hop from an exact ID (matching the server's routed graph traversal contract of
`max_hops=1`). Register the destructive erase tool separately if your
agent needs it. The example uses only the read tools. For retrieval ahead of
every prompt, Rig also accepts the store through
`.dynamic_context(samples, store)`.

Add the crate to a Rig project with `cargo add --path /path/to/rig-aikoql`.

From the AIKOQL checkout, set `AIKOQL_ADDR` (for example
`127.0.0.1:9090`), `AIKOQL_TCP_TOKEN` (the client token), `AIKOQL_EMBEDDING_MODEL`,
`OPENAI_API_KEY`, and `RIG_COMPLETION_MODEL`. Run the example after loading documents into the store.

```sh
cargo run --manifest-path rig-aikoql/Cargo.toml --example rag_agent -- "Which policy superseded v2?"
```
