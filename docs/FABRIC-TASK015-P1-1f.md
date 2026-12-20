# TASK-015 P1-1f milestone — `cached` TTL/watermark + staleness

**Date:** 19 December 2026
**Branch:** `feat/ontology-studio-integration` (PR #90)
**Scope:** the TTL/watermark half of the P1-1 materialisation/federation/freshness
contract. A `cached` mapping now declares a cache TTL and a watermark column;
both are surfaced in `describe_class` and the query-provenance block, and a
`cached` mapping whose recorded freshness is older than its TTL is reported
`stale` — never silently presented as current.

## What changed

- `crates/kernel/src/knowledge/ontology.rs`
  - `MappingEntry` gains `ttl_secs: Option<u64>` and `watermark: Option<String>`,
    decoded (strict: non-negative integer, non-empty column) and encoded, and a
    `cached_ttl_secs()` accessor that only returns the TTL for a `cached` mapping.
- `crates/compiler/src/resolve.rs`
  - `MappingUsed` carries `ttl_secs`/`watermark` from the mapping.
- `crates/services/api/mcp/src/sources/import.rs`
  - `now_ms()` and `freshness_is_stale(freshness, ttl_secs, now)` helpers.
- `crates/services/api/mcp/src/tools/agent_knowledge.rs`
  - `describe_class` surfaces `ttl_secs`/`watermark` and marks `freshness.stale`
    when the mapping is `cached` and past its TTL.
- `crates/services/api/mcp/src/semantic_query.rs`
  - the row-set provenance `mappings`/`joined` entries surface `ttl_secs`/
    `watermark` and mark `freshness.stale` the same way.

## Tests

- `a_cached_ttl_and_watermark_round_trip_and_junk_is_refused` (kernel).
- `describe_class_surfaces_cached_ttl_and_reports_stale_when_expired` (MCP).
- `a_cached_mapping_past_its_ttl_is_stale_in_provenance` (MCP).
- `cargo check -p aikoql` and `cargo fmt --check` green.

## Remaining (not claimed)

- source pushdown/federation execution; schema-drift preview; P1-2..P1-6; P2.
